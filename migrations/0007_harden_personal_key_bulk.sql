-- Replace the trigger function in place so existing tracked tables use the same
-- personal-key check for individual entries and bulk summaries.
CREATE OR REPLACE FUNCTION action_log.capture() RETURNS trigger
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

  -- Check the current marks after tenant validation, even for a bulk statement.
  -- Raising AL020 also rolls back any summaries inserted above.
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
  IF v_rows > c_limit THEN
    RETURN NULL;
  END IF;

  -- Per-row entries show the key, the tenant and columns explicitly marked safe.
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

REVOKE ALL ON FUNCTION action_log.capture() FROM PUBLIC;
