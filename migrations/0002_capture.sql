-- Writing the log: the trigger function every tracked table calls, and the two calls a product makes itself.

-- The marks live in the comment of a column. A comment is made of parts separated by "; ".
-- The part "log: safe" opens the values of the column to the log. A part that begins with "personal:" says the
-- column holds data of a person. A column that carries both stays closed.
CREATE FUNCTION action_log.mark_personal(p_comment text) RETURNS boolean
LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN coalesce(p_comment ~* '(^|[;\r\n])[[:space:]]*personal:', false);

CREATE FUNCTION action_log.mark_opens(p_comment text) RETURNS boolean
LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN coalesce(p_comment ~ '(^|; )log: safe($|; )', false);

CREATE FUNCTION action_log.mark_safe(p_comment text) RETURNS boolean
LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN action_log.mark_opens(p_comment) AND NOT action_log.mark_personal(p_comment);

-- A name inside an entry that a caller chooses: letters, digits and "_ . : -", so that no sentence fits.
CREATE FUNCTION action_log.is_name(p_text text, p_longest integer) RETURNS boolean
LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN p_text ~ '^[A-Za-z0-9_.:-]+$' AND length(p_text) <= p_longest;

-- Says why a transaction may not write, in one place for every function of the schema.
CREATE FUNCTION action_log.refuse_cause(p_what text, p_tenant_missing boolean, p_actor text, p_request text, p_action text)
RETURNS void LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF p_tenant_missing OR p_actor IS NULL OR p_request IS NULL OR p_action IS NULL THEN
    RAISE EXCEPTION USING ERRCODE = 'AL001',
      MESSAGE = format('action log: %s refused, the transaction does not name: %s', p_what,
        concat_ws(', ', CASE WHEN p_tenant_missing THEN 'app.tenant_id' END, CASE WHEN p_actor IS NULL THEN 'app.actor' END,
          CASE WHEN p_request IS NULL THEN 'app.request_id' END, CASE WHEN p_action IS NULL THEN 'app.action' END)),
      HINT = 'Set them for the transaction, for example with set_config(name, value, true).';
  END IF;
  RAISE EXCEPTION USING ERRCODE = 'AL004',
    MESSAGE = format('action log: %s refused, longer than %s characters: %s', p_what, action_log.cause_limit(),
      concat_ws(', ', CASE WHEN length(p_actor) > action_log.cause_limit() THEN 'app.actor' END,
        CASE WHEN length(p_request) > action_log.cause_limit() THEN 'app.request_id' END,
        CASE WHEN length(p_action) > action_log.cause_limit() THEN 'app.action' END));
END $$;

-- The cause of the running transaction, checked. This is the one place of the rule:
-- who, by which request and doing what is always required. With p_tenant a tenant is required too, unless the
-- transaction says app.scope = many-tenants and its role holds the right for it: then "many" is true and the
-- tenant may be missing. The setting says it on purpose, the right allows it, so a role that writes the setting
-- itself gains nothing, and the right is asked for only when the setting is there.
CREATE FUNCTION action_log.cause(p_what text, p_tenant boolean,
  OUT tenant_id uuid, OUT actor text, OUT request_id text, OUT action text, OUT db_role text, OUT many boolean)
LANGUAGE plpgsql STABLE SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  v_scope text := nullif(current_setting('app.scope', true), '');
BEGIN
  actor := nullif(current_setting('app.actor', true), '');
  request_id := nullif(current_setting('app.request_id', true), '');
  action := nullif(current_setting('app.action', true), '');
  -- Inside a function of the log current_user is the owner. The role of the statement is in the setting "role".
  db_role := CASE current_setting('role') WHEN 'none' THEN session_user::text ELSE current_setting('role') END;
  many := false;
  IF p_tenant THEN
    tenant_id := nullif(current_setting('app.tenant_id', true), '')::uuid;
    IF v_scope = 'many-tenants' THEN
      many := has_function_privilege(db_role::name, 'action_log.many_tenants()', 'EXECUTE');
    ELSIF v_scope IS NOT NULL THEN
      RAISE EXCEPTION USING ERRCODE = 'AL005', MESSAGE = format('action log: %s refused, app.scope has an unknown value', p_what);
    END IF;
  END IF;
  IF actor IS NULL OR request_id IS NULL OR action IS NULL OR (p_tenant AND tenant_id IS NULL AND NOT many)
    OR greatest(length(actor), length(request_id), length(action)) > action_log.cause_limit() THEN
    PERFORM action_log.refuse_cause(p_what, p_tenant AND tenant_id IS NULL AND NOT many, actor, request_id, action);
  END IF;
END $$;

-- Holds the right to change rows of several tenants in one transaction: a role that may execute this function
-- may, when its transaction also says app.scope = many-tenants. action_log.grant_many_tenants() gives it.
CREATE FUNCTION action_log.many_tenants() RETURNS boolean
LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN true;

-- Fires once for each statement that changes a tracked table, with the changed rows as transition tables.
-- It runs as the owner of the log, whatever role the statement has, and trusts no name it did not qualify:
-- pg_temp stands last in its search_path, or a temporary table could take the place of the log.
-- Arguments, written by action_log.track(): 'tenant' or 'shared'; 'pk' or 'key'; the key columns.
CREATE FUNCTION action_log.capture() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
#variable_conflict use_variable
DECLARE
  c_limit   CONSTANT bigint := 1000;   -- more rows of one kind of change in one statement give one summary for each tenant
  v_shared  CONSTANT boolean := TG_ARGV[0] = 'shared';
  v_keys    CONSTANT text[] := TG_ARGV[2:];
  v_key     CONSTANT text := CASE WHEN cardinality(v_keys) = 1 THEN v_keys[1] END;
  v_wide    CONSTANT boolean := cardinality(v_keys) > 1;
  v_subject CONSTANT text := format('%I.%I', TG_TABLE_SCHEMA, TG_TABLE_NAME);
  v_op      CONSTANT text := lower(TG_OP);
  v_what    CONSTANT text := TG_OP || ' on ' || v_subject;
  v_cause   record;
  v_tenant  uuid;
  v_many    boolean;
  v_shown        text[];
  v_personal_key text;
  v_rows         bigint;
  v_foreign boolean := false;
  v_tenants bigint;
BEGIN
  IF TG_OP = 'TRUNCATE' THEN
    RAISE EXCEPTION USING ERRCODE = 'AL002',
      MESSAGE = format('action log: TRUNCATE on %s refused, it names no rows and no tenants', v_subject),
      HINT = 'Delete the rows, so that the log can say whose they were.';
  END IF;
  IF coalesce(TG_ARGV[0], '') NOT IN ('tenant', 'shared') OR left(TG_TABLE_SCHEMA, 8) = 'pg_temp_' THEN
    RAISE EXCEPTION USING ERRCODE = 'AL006',
      MESSAGE = format('action log: %s refused, the trigger was not made by action_log.track()', v_what);
  END IF;

  -- For a table with a tenant all four settings are required; for one without, the tenant is not asked.
  -- The check stands before the count: a statement that hits no row is refused too.
  v_cause := action_log.cause(v_what, NOT v_shared);
  v_tenant := v_cause.tenant_id;
  v_many := v_cause.many;

  -- How many rows, and is one of them of another tenant. Looks at c_limit + 1 rows at most, so a large
  -- statement does not pay for the question. An UPDATE is asked for the rows as they were, too: a row may not
  -- leave its tenant unseen.
  IF v_shared THEN
    IF TG_OP = 'DELETE' THEN
      SELECT count(*) INTO v_rows FROM (SELECT FROM old_rows LIMIT c_limit + 1) s;
    ELSE
      SELECT count(*) INTO v_rows FROM (SELECT FROM new_rows LIMIT c_limit + 1) s;
    END IF;
  ELSIF TG_OP = 'INSERT' THEN
    SELECT count(*), coalesce(bool_or(s.tenant_id IS DISTINCT FROM v_tenant), false) INTO v_rows, v_foreign
    FROM (SELECT n.tenant_id FROM new_rows n LIMIT c_limit + 1) s;
  ELSIF TG_OP = 'DELETE' THEN
    SELECT count(*), coalesce(bool_or(s.tenant_id IS DISTINCT FROM v_tenant), false) INTO v_rows, v_foreign
    FROM (SELECT o.tenant_id FROM old_rows o LIMIT c_limit + 1) s;
  ELSE
    SELECT count(*), coalesce(bool_or(s.tenant_id IS DISTINCT FROM v_tenant), false)
      OR EXISTS (SELECT FROM (SELECT o.tenant_id FROM old_rows o LIMIT c_limit + 1) was WHERE was.tenant_id IS DISTINCT FROM v_tenant)
    INTO v_rows, v_foreign
    FROM (SELECT n.tenant_id FROM new_rows n LIMIT c_limit + 1) s;
  END IF;
  IF v_rows = 0 THEN
    RETURN NULL;
  END IF;

  IF v_rows > c_limit THEN
    -- One summary for each tenant: who, what, how many rows.
    IF v_shared THEN
      IF TG_OP = 'DELETE' THEN
        INSERT INTO action_log.entries (actor, request_id, action, db_role, op, subject, row_count)
        SELECT v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject, count(*) FROM old_rows;
      ELSE
        INSERT INTO action_log.entries (actor, request_id, action, db_role, op, subject, row_count)
        SELECT v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject, count(*) FROM new_rows;
      END IF;
    ELSE
      IF TG_OP = 'DELETE' THEN
        INSERT INTO action_log.entries (tenant_id, actor, request_id, action, db_role, op, subject, row_count)
        SELECT s.tenant_id, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject, count(*) FROM old_rows s GROUP BY s.tenant_id;
      ELSIF TG_OP = 'UPDATE' AND v_many THEN
        WITH paired AS (
          SELECT n.tenant_id AS new_t, o.tenant_id AS old_t
          FROM (SELECT tenant_id, row_number() OVER () AS rn FROM new_rows) n
          FULL JOIN (SELECT tenant_id, row_number() OVER () AS rn FROM old_rows) o ON o.rn = n.rn
        ), affected AS (
          SELECT new_t AS tenant_id FROM paired
          UNION ALL
          SELECT old_t AS tenant_id FROM paired WHERE old_t IS DISTINCT FROM new_t
        )
        INSERT INTO action_log.entries (tenant_id, actor, request_id, action, db_role, op, subject, row_count)
        SELECT a.tenant_id, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject, count(*) FROM affected a GROUP BY a.tenant_id;
      ELSE
        INSERT INTO action_log.entries (tenant_id, actor, request_id, action, db_role, op, subject, row_count)
        SELECT s.tenant_id, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject, count(*) FROM new_rows s GROUP BY s.tenant_id;
      END IF;
      GET DIAGNOSTICS v_tenants = ROW_COUNT;
      v_foreign := v_foreign OR v_tenants > 1;
      IF TG_OP = 'UPDATE' AND NOT v_foreign AND NOT v_many THEN
        v_foreign := EXISTS (SELECT FROM old_rows o WHERE o.tenant_id IS DISTINCT FROM v_tenant);
      END IF;
    END IF;
  END IF;
  IF v_foreign AND NOT v_many THEN
    RAISE EXCEPTION USING ERRCODE = 'AL003',
      MESSAGE = format('action log: %s refused, it touches rows of another tenant', v_what);
  END IF;
  IF v_rows > c_limit THEN
    RETURN NULL;
  END IF;

  -- One entry for each row. The names of all changed columns; values only of the columns whose comment opens
  -- them, read now, so that a new column is closed until somebody marks it and a dropped mark closes at once.
  -- A key column marked personal after track() refuses the write before any value can enter the log.
  -- The key and the tenant are shown as well: they stand in the entry anyway.
  SELECT coalesce(array_agg(a.attname::text) FILTER (WHERE action_log.mark_safe(d.description)), '{}') || v_keys || ARRAY['tenant_id'],
         min(a.attname::text) FILTER (WHERE a.attname = ANY (v_keys) AND action_log.mark_personal(d.description))
  INTO v_shown, v_personal_key
  FROM pg_description d
  JOIN pg_attribute a ON a.attrelid = d.objoid AND a.attnum = d.objsubid
  WHERE d.objoid = TG_RELID AND d.classoid = 'pg_class'::regclass AND d.objsubid > 0 AND NOT a.attisdropped;
  IF v_personal_key IS NOT NULL THEN
    RAISE EXCEPTION USING ERRCODE = 'AL020',
      MESSAGE = format('action log: %s refused, its key column %I is marked personal', v_what, v_personal_key);
  END IF;

  IF TG_OP = 'UPDATE' THEN
    -- A row is taken as "row__.*": a bare alias would be read as a column, if the table had one of that name.
    -- PostgreSQL fills the two transition tables in step, row by row, and the numbering pairs them. It shows
    -- this order and does not promise it; the tests of this crate check it on every run.
    -- FULL JOIN on purpose: it cannot become a nested loop. With a plain JOIN the plan that a connection kept
    -- from statements over one row took seconds for a thousand rows.
    -- When a row moves between tenants under many-tenants, each tenant gets its own isolated entry without
    -- disclosing the other tenant's identifier or values.
    WITH diffs AS (
      SELECT (n.j ->> 'tenant_id')::uuid AS new_tenant,
             (o.j ->> 'tenant_id')::uuid AS old_tenant,
             coalesce(n.j ->> v_key, CASE WHEN v_wide THEN (SELECT jsonb_object_agg(c, n.j -> c)::text FROM unnest(v_keys) AS c) END) AS new_subject_id,
             coalesce(o.j ->> v_key, CASE WHEN v_wide THEN (SELECT jsonb_object_agg(c, o.j -> c)::text FROM unnest(v_keys) AS c) END) AS old_subject_id,
             d.changed, d.old_values, d.new_values
      FROM (SELECT to_jsonb(row__.*) AS j, row_number() OVER () AS rn FROM new_rows row__) n
      FULL JOIN (SELECT to_jsonb(row__.*) AS j, row_number() OVER () AS rn FROM old_rows row__) o ON o.rn = n.rn
      CROSS JOIN LATERAL (
        SELECT array_agg(k.key ORDER BY k.key COLLATE "C") AS changed,
               jsonb_object_agg(k.key, o.j -> k.key) FILTER (WHERE k.key = ANY (v_shown)) AS old_values,
               jsonb_object_agg(k.key, k.value) FILTER (WHERE k.key = ANY (v_shown)) AS new_values
        FROM jsonb_each(n.j) k WHERE k.value IS DISTINCT FROM o.j -> k.key) d
      WHERE d.changed IS NOT NULL   -- a statement that changes nothing in a row leaves no entry for it
    )
    INSERT INTO action_log.entries (tenant_id, actor, request_id, action, db_role, op, subject, subject_id, changed, old_values, new_values)
    SELECT x.new_tenant, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject, x.new_subject_id,
           x.changed,
           CASE WHEN NOT v_shared AND x.old_tenant IS DISTINCT FROM x.new_tenant THEN NULL ELSE x.old_values END,
           x.new_values
    FROM diffs x
    UNION ALL
    SELECT x.old_tenant, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject, x.old_subject_id,
           x.changed,
           x.old_values,
           NULL::jsonb
    FROM diffs x
    WHERE NOT v_shared AND x.old_tenant IS DISTINCT FROM x.new_tenant;
  ELSIF TG_OP = 'INSERT' THEN
    INSERT INTO action_log.entries (tenant_id, actor, request_id, action, db_role, op, subject, subject_id, changed, new_values)
    SELECT (n.j ->> 'tenant_id')::uuid, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject,
      coalesce(n.j ->> v_key, CASE WHEN v_wide THEN (SELECT jsonb_object_agg(c, n.j -> c)::text FROM unnest(v_keys) AS c) END),
      d.changed, d.shown
    FROM (SELECT to_jsonb(row__.*) AS j FROM new_rows row__) n
    CROSS JOIN LATERAL (
      SELECT array_agg(k.key ORDER BY k.key COLLATE "C") AS changed, jsonb_object_agg(k.key, k.value) FILTER (WHERE k.key = ANY (v_shown)) AS shown
      FROM jsonb_each(n.j) k WHERE k.value <> 'null') d;
  ELSE
    INSERT INTO action_log.entries (tenant_id, actor, request_id, action, db_role, op, subject, subject_id, changed, old_values)
    SELECT (o.j ->> 'tenant_id')::uuid, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, v_op, v_subject,
      coalesce(o.j ->> v_key, CASE WHEN v_wide THEN (SELECT jsonb_object_agg(c, o.j -> c)::text FROM unnest(v_keys) AS c) END),
      d.changed, d.shown
    FROM (SELECT to_jsonb(row__.*) AS j FROM old_rows row__) o
    CROSS JOIN LATERAL (
      SELECT array_agg(k.key ORDER BY k.key COLLATE "C") AS changed, jsonb_object_agg(k.key, k.value) FILTER (WHERE k.key = ANY (v_shown)) AS shown
      FROM jsonb_each(o.j) k WHERE k.value <> 'null') d;
  END IF;
  RETURN NULL;
END $$;

-- One line in a migration for each table of the product. It runs with the rights of its caller, who owns the table.
--   SELECT action_log.track('orders.orders');                    the key is the primary key
--   SELECT action_log.track('orders.visits', key => '{id}');     the key is named
--   SELECT action_log.track('catalog.currencies', tenant => false);   a table that belongs to no tenant
-- A table with a tenant has a column tenant_id of type uuid.
CREATE FUNCTION action_log.track(p_table regclass, key text[] DEFAULT NULL, tenant boolean DEFAULT true) RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
#variable_conflict use_variable
DECLARE
  v_kind   "char";
  v_part   boolean;
  v_temp   boolean;
  v_uuid   boolean;
  v_keys   text[] := key;
  v_wrong  text;
  v_args   text;
BEGIN
  SELECT c.relkind, c.relispartition, c.relpersistence = 't' INTO v_kind, v_part, v_temp FROM pg_class c WHERE c.oid = p_table;
  v_wrong := CASE
    WHEN v_kind NOT IN ('r', 'p') THEN 'it is not a table'
    WHEN v_part THEN 'it is a partition; track its parent, the log sees a partition through it'
    WHEN v_temp THEN 'it is a temporary table'
    WHEN p_table = 'action_log.entries'::regclass THEN 'it is the log itself'
  END;
  IF v_wrong IS NULL THEN
    SELECT a.atttypid = 'uuid'::regtype INTO v_uuid FROM pg_attribute a
    WHERE a.attrelid = p_table AND a.attname = 'tenant_id' AND a.attnum > 0 AND NOT a.attisdropped;
    v_wrong := CASE
      WHEN tenant AND v_uuid IS DISTINCT FROM true THEN 'it has no column tenant_id of type uuid; a table that belongs to no tenant is tracked with tenant => false'
      WHEN NOT tenant AND v_uuid IS NOT NULL THEN 'it has a column tenant_id, so it is tracked with its tenant'
    END;
  END IF;
  IF v_wrong IS NULL AND v_keys IS NULL THEN
    v_keys := action_log.primary_key(p_table, tenant);
    IF v_keys IS NULL THEN
      v_wrong := 'it has no primary key; name the columns that tell one row from another with key => ''{...}'', or say key => ''{}'' on purpose';
    END IF;
  ELSIF v_wrong IS NULL THEN
    SELECT 'it has no column ' || quote_ident(k) INTO v_wrong FROM unnest(v_keys) k
    WHERE NOT EXISTS (SELECT FROM pg_attribute a WHERE a.attrelid = p_table AND a.attname = k AND a.attnum > 0 AND NOT a.attisdropped)
    LIMIT 1;
  END IF;
  IF v_wrong IS NULL THEN
    SELECT format('its key column %I is marked personal, and the key stands in every entry', a.attname) INTO v_wrong
    FROM pg_attribute a
    JOIN pg_description d ON d.objoid = a.attrelid AND d.classoid = 'pg_class'::regclass AND d.objsubid = a.attnum
    WHERE a.attrelid = p_table AND a.attname = ANY (v_keys) AND NOT a.attisdropped AND action_log.mark_personal(d.description)
    LIMIT 1;
  END IF;
  IF v_wrong IS NOT NULL THEN
    RAISE EXCEPTION USING ERRCODE = 'AL020', MESSAGE = format('action log: %s cannot be tracked: %s', p_table, v_wrong);
  END IF;

  SELECT string_agg(quote_literal(x), ', ' ORDER BY n) INTO v_args
  FROM unnest(ARRAY[CASE WHEN tenant THEN 'tenant' ELSE 'shared' END, CASE WHEN key IS NULL THEN 'pk' ELSE 'key' END] || v_keys) WITH ORDINALITY AS u(x, n);
  EXECUTE format('CREATE OR REPLACE TRIGGER action_log_insert AFTER INSERT ON %s REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION action_log.capture(%s)', p_table, v_args);
  EXECUTE format('CREATE OR REPLACE TRIGGER action_log_update AFTER UPDATE ON %s REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION action_log.capture(%s)', p_table, v_args);
  EXECUTE format('CREATE OR REPLACE TRIGGER action_log_delete AFTER DELETE ON %s REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION action_log.capture(%s)', p_table, v_args);
  EXECUTE format('CREATE OR REPLACE TRIGGER action_log_truncate BEFORE TRUNCATE ON %s FOR EACH STATEMENT EXECUTE FUNCTION action_log.capture(%s)', p_table, v_args);
END $$;

-- The key the log takes from a primary key: its columns in their order, without tenant_id when others remain,
-- because the tenant stands in the entry anyway. NULL when the table has no primary key.
CREATE FUNCTION action_log.primary_key(p_table regclass, p_tenant boolean) RETURNS text[]
LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp
BEGIN ATOMIC
  SELECT CASE WHEN p_tenant AND cardinality(k.cols) > 1 THEN array_remove(k.cols, 'tenant_id') ELSE k.cols END
  FROM (
    SELECT array_agg(a.attname::text ORDER BY c.n) AS cols
    FROM pg_index i
    CROSS JOIN LATERAL unnest(i.indkey::smallint[]) WITH ORDINALITY AS c(attnum, n)
    JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = c.attnum
    WHERE i.indrelid = p_table AND i.indisprimary AND c.n <= i.indnkeyatts
  ) k;
END;

-- Writes one entry that is no change of a row. The functions of this schema that are no trigger write through
-- here, and nothing else does: the row rule of the table lets an INSERT in only while this function says so.
CREATE FUNCTION action_log.add_note(p_tenant uuid, p_actor text, p_request text, p_action text, p_db_role text,
  p_subject text, p_key text, p_rows bigint, p_names text[]) RETURNS uuid
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  v_id uuid;
BEGIN
  PERFORM set_config('action_log.writing', 'on', true);
  INSERT INTO action_log.entries (tenant_id, actor, request_id, action, db_role, op, subject, subject_id, row_count, changed)
  VALUES (p_tenant, p_actor, p_request, p_action, p_db_role, 'note', p_subject, p_key, p_rows, p_names)
  RETURNING id INTO v_id;
  PERFORM set_config('action_log.writing', '', true);
  RETURN v_id;
END $$;

-- What changes no row and still belongs in the log: somebody opened a record, somebody exported a list.
-- It carries the cause of the transaction, a subject, optionally the key of one record, a count and names
-- (of columns, of a format). It has no place for a sentence, because no entry can be cleaned afterwards.
CREATE FUNCTION action_log.note(subject text, key text DEFAULT NULL, row_count bigint DEFAULT 1, names text[] DEFAULT NULL) RETURNS uuid
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
#variable_conflict use_variable
DECLARE
  c_names CONSTANT integer := 64;    -- the most names one note takes
  c_name  CONSTANT integer := 127;   -- the longest subject or name: two identifiers and a dot
  v_cause record;
  v_wrong text;
BEGIN
  v_cause := action_log.cause('a note', true);
  v_wrong := CASE
    WHEN subject IS NULL OR NOT action_log.is_name(subject, c_name) THEN 'the subject'
    WHEN NOT action_log.is_name(key, action_log.cause_limit()) THEN 'the key'
    WHEN row_count IS NULL OR row_count < 0 THEN 'the count'
    WHEN cardinality(names) > c_names OR EXISTS (SELECT FROM unnest(names) x WHERE x IS NULL OR NOT action_log.is_name(x, c_name)) THEN 'a name'
  END;
  IF v_wrong IS NOT NULL THEN
    RAISE EXCEPTION USING ERRCODE = 'AL021',
      MESSAGE = format('action log: a note refused, %s is not a short name of letters, digits and "_ . : -", or the count is wrong', v_wrong);
  END IF;
  RETURN action_log.add_note(v_cause.tenant_id, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, subject, key, row_count, names);
END $$;

REVOKE ALL ON ALL FUNCTIONS IN SCHEMA action_log FROM PUBLIC;
