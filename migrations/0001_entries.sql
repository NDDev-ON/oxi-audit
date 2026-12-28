-- The action log: one table that only grows.
--
-- Every file of this folder runs once, in order, inside one transaction, as the role that owns
-- the log. Nobody logs in with that role and it owns no table of the product.

-- The longest actor, request or action an entry takes. The one place of this number.
CREATE FUNCTION action_log.cause_limit() RETURNS integer
LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN 255;

CREATE TABLE action_log.entries (
  id          uuid        NOT NULL DEFAULT uuidv7(),
  at          timestamptz NOT NULL DEFAULT clock_timestamp(),
  xact        xid8        NOT NULL DEFAULT pg_current_xact_id(),
  tenant_id   uuid,                  -- from the changed row itself; NULL for a table that belongs to no tenant
  actor       text        NOT NULL,  -- what the transaction said in app.actor
  request_id  text        NOT NULL,  -- app.request_id
  action      text        NOT NULL,  -- app.action
  db_role     text        NOT NULL,  -- the database role the statement ran as
  op          text        NOT NULL,
  subject     text        NOT NULL,  -- schema.table
  subject_id  text,                  -- the key of the row; NULL in a summary
  row_count   bigint      NOT NULL DEFAULT 1,
  changed     text[],                -- the names of all changed columns
  old_values  jsonb,                 -- values only of columns that are marked "log: safe", and of the key
  new_values  jsonb,
  struck      text[],                -- columns whose values action_log.strike() took out afterwards
  PRIMARY KEY (at, id),
  CONSTRAINT op_known CHECK (op IN ('insert', 'update', 'delete', 'note')),
  CONSTRAINT rows_counted CHECK (row_count >= 0)
) PARTITION BY RANGE (at);

-- What comes from a setting has a longest size, held by the table itself. The number is written into the
-- constraints here, once, from the function above: a constraint that called the function would ask every
-- reader of the table for the right to execute it.
DO $$
DECLARE
  v_column text;
BEGIN
  FOREACH v_column IN ARRAY ARRAY['actor', 'request_id', 'action'] LOOP
    EXECUTE format('ALTER TABLE action_log.entries ADD CONSTRAINT %I CHECK (%I <> '''' AND length(%I) <= %s)',
      v_column || '_fits', v_column, v_column, action_log.cause_limit());
  END LOOP;
END $$;

-- The latest entries of a tenant, and the entries of one record.
CREATE INDEX entries_by_tenant ON action_log.entries (tenant_id, at DESC);
CREATE INDEX entries_by_record ON action_log.entries (subject, subject_id, at DESC) WHERE subject_id IS NOT NULL;

-- Without a partition for its month a write of the product would fail. This one takes what no month takes;
-- action_log.rotate() moves its rows into their month, and action_log.problems() says when it is not empty.
CREATE TABLE action_log.entries_default PARTITION OF action_log.entries DEFAULT;

-- Row rules hold for the owner too. Reading: a role sees the entries of the tenant its transaction names, or the
-- entries without a tenant, when action_log.grant_reading() added it to the rule. Writing: the owner, and only
-- from inside the log: a trigger that fires, or a function of this schema that says so for its one statement.
-- An INSERT typed by hand under the role of the owner is refused like anybody's. Changing: the owner, and the
-- trigger below lets through one kind of change.
ALTER TABLE action_log.entries ENABLE ROW LEVEL SECURITY;
ALTER TABLE action_log.entries FORCE ROW LEVEL SECURITY;
CREATE POLICY read_tenant ON action_log.entries FOR SELECT TO CURRENT_USER
  USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
CREATE POLICY read_shared ON action_log.entries FOR SELECT TO CURRENT_USER
  USING (tenant_id IS NULL);
CREATE POLICY owner_reads ON action_log.entries FOR SELECT TO CURRENT_USER USING (true);
CREATE POLICY owner_writes ON action_log.entries FOR INSERT TO CURRENT_USER
  WITH CHECK (pg_trigger_depth() > 0 OR current_setting('action_log.writing', true) = 'on');
CREATE POLICY owner_strikes ON action_log.entries FOR UPDATE TO CURRENT_USER USING (true) WITH CHECK (true);

-- An entry is never removed and never changed. The one change that passes takes the values of one column out
-- of an entry and writes the name of the column into "struck": that is what action_log.strike() does, and it
-- says which column in a setting of its transaction. A role that owns the table could drop this trigger; it is
-- here so that no statement changes the log by accident or without a word.
CREATE FUNCTION action_log.sealed() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  c_values CONSTANT text[] := ARRAY['old_values', 'new_values', 'struck'];
  v_column text;
BEGIN
  IF TG_OP <> 'UPDATE' THEN
    RAISE EXCEPTION USING ERRCODE = 'AL010',
      MESSAGE = format('action log: %s on %I.%I refused, an entry is never removed', TG_OP, TG_TABLE_SCHEMA, TG_TABLE_NAME),
      HINT = 'Old months leave through action_log.rotate(), by the term the owner of the log has set.';
  END IF;
  v_column := nullif(current_setting('action_log.striking', true), '');
  IF v_column IS NULL
    OR to_jsonb(NEW) - c_values IS DISTINCT FROM to_jsonb(OLD) - c_values
    OR NEW.old_values IS DISTINCT FROM OLD.old_values - v_column
    OR NEW.new_values IS DISTINCT FROM OLD.new_values - v_column
    OR NEW.struck IS DISTINCT FROM array_append(OLD.struck, v_column) THEN
    RAISE EXCEPTION USING ERRCODE = 'AL011',
      MESSAGE = format('action log: UPDATE on %I.%I refused, an entry is never changed', TG_TABLE_SCHEMA, TG_TABLE_NAME),
      HINT = 'action_log.strike() takes the values of one column out of the log. Nothing else changes an entry.';
  END IF;
  RETURN NEW;
END $$;

-- The row trigger of the parent is copied to every partition by PostgreSQL. A statement trigger is not, and a
-- partition has no row rules of its own, so each partition gets both here.
CREATE FUNCTION action_log.seal_partition(p_partition regclass) RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', p_partition);
  EXECUTE format('ALTER TABLE %s FORCE ROW LEVEL SECURITY', p_partition);
  EXECUTE format('CREATE TRIGGER action_log_sealed BEFORE DELETE OR TRUNCATE ON %s FOR EACH STATEMENT EXECUTE FUNCTION action_log.sealed()', p_partition);
END $$;

CREATE TRIGGER action_log_sealed_row BEFORE UPDATE ON action_log.entries
  FOR EACH ROW EXECUTE FUNCTION action_log.sealed();
CREATE TRIGGER action_log_sealed BEFORE DELETE OR TRUNCATE ON action_log.entries
  FOR EACH STATEMENT EXECUTE FUNCTION action_log.sealed();
SELECT action_log.seal_partition('action_log.entries_default');
-- The owner counts the rows that wait here, and rotate() finds their months.
CREATE POLICY owner_reads ON action_log.entries_default FOR SELECT TO CURRENT_USER USING (true);

REVOKE ALL ON ALL FUNCTIONS IN SCHEMA action_log FROM PUBLIC;
