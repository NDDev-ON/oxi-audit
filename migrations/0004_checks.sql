-- Two questions a product asks in its own tests and at its start: which tables would change without the
-- log, and what else stands open. Each answer is a row: a code that stays, the object, and words for a person.

-- The arguments of a trigger as PostgreSQL stores them: each one followed by a zero byte.
CREATE FUNCTION action_log.trigger_args(p_args bytea) RETURNS text[]
LANGUAGE plpgsql IMMUTABLE SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  v_out  text[] := '{}';
  v_from integer := 1;
  v_at   integer;
BEGIN
  LOOP
    v_at := position('\x00'::bytea IN substring(p_args FROM v_from));
    EXIT WHEN v_at = 0;
    v_out := array_append(v_out, convert_from(substring(p_args FROM v_from FOR v_at - 1), 'UTF8'));
    v_from := v_from + v_at;
  END LOOP;
  RETURN v_out;
END $$;

-- Every table whose changes would not be logged, and why. Without an argument it looks at every schema but the
-- system's and the log's own; with one, at the schemas whose name matches the pattern.
--   not_tracked     the table lacks a trigger of the log for the events named, or the trigger is switched off
--                   or has a condition
--   partition_open  a role other than the owner may write to a partition directly; a statement that names
--                   a partition fires no trigger and no row rule of its parent
CREATE FUNCTION action_log.untracked(p_schemas text DEFAULT NULL) RETURNS TABLE (code text, subject text, detail text)
LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp
BEGIN ATOMIC
  WITH t AS (
    SELECT c.oid, c.relowner, c.relacl, c.relispartition, format('%I.%I', n.nspname, c.relname) AS tab
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind IN ('r', 'p', 'f') AND c.relpersistence <> 't'
      AND CASE WHEN p_schemas IS NULL THEN n.nspname NOT IN ('action_log', 'information_schema') AND n.nspname !~ '^pg_'
               ELSE n.nspname ~ p_schemas END
  ), need (event, bit, is_after, wants_old, wants_new) AS (
    VALUES ('INSERT', 4, true, false, true), ('DELETE', 8, true, true, false), ('UPDATE', 16, true, true, true), ('TRUNCATE', 32, false, false, false)
  )
  SELECT 'not_tracked', t.tab, 'no working log trigger for ' || string_agg(need.event, ', ' ORDER BY need.bit)
  FROM t CROSS JOIN need
  WHERE NOT t.relispartition AND NOT EXISTS (
    SELECT FROM pg_trigger g
    WHERE g.tgrelid = t.oid AND g.tgfoid = 'action_log.capture()'::regprocedure AND g.tgenabled IN ('O', 'A') AND g.tgqual IS NULL
      AND (g.tgtype & need.bit) <> 0 AND (g.tgtype & 1) = 0 AND ((g.tgtype & 2) = 0) = need.is_after
      AND (g.tgoldtable IS NOT NULL) = need.wants_old AND (g.tgnewtable IS NOT NULL) = need.wants_new)
  GROUP BY t.tab
  UNION ALL
  SELECT DISTINCT 'partition_open', t.tab, pg_get_userbyid(x.grantee) || ' may write to this partition directly, past the log'
  FROM t CROSS JOIN LATERAL aclexplode(t.relacl) x
  WHERE t.relispartition AND x.grantee <> t.relowner AND x.privilege_type IN ('INSERT', 'UPDATE', 'DELETE', 'TRUNCATE')
  ORDER BY 1, 2, 3;
END;

-- What else is wrong around the log. Empty means nothing is.
--   temporary_open     every role may make temporary tables in this database. A database gets this right back
--                      when it is restored from a dump; REVOKE TEMPORARY ON DATABASE ... FROM PUBLIC closes it
--   function_open      every role may execute a function of the log
--   default_filled     rows wait in the default partition: a month had no partition when they were written
--   month_missing      the running month or one of the months ahead has no partition
--   no_term            the owner has set no term, so rotate() refuses
--   tenant_form        a table is tracked with a tenant and has no tenant_id of type uuid, or the other way round
--   key_differs        a table was tracked by its primary key, and the primary key is another one now
--   key_missing        a key column the log was told to use is gone
--   key_personal       a key column carries a personal mark, and the key stands in every entry
--   both_marks         a column carries "log: safe" and a personal mark; it stays closed
CREATE FUNCTION action_log.problems() RETURNS TABLE (code text, subject text, detail text)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
BEGIN ATOMIC
  WITH tracked AS (
    SELECT DISTINCT ON (g.tgrelid) g.tgrelid AS oid, format('%I.%I', n.nspname, c.relname) AS tab, action_log.trigger_args(g.tgargs) AS args
    FROM pg_trigger g JOIN pg_class c ON c.oid = g.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE g.tgfoid = 'action_log.capture()'::regprocedure
    ORDER BY g.tgrelid, g.tgname
  ), shaped AS (
    SELECT t.oid, t.tab, t.args[1] = 'tenant' AS has_tenant, t.args[2] = 'pk' AS by_primary_key, t.args[3:] AS keys,
      (SELECT a.atttypid = 'uuid'::regtype FROM pg_attribute a WHERE a.attrelid = t.oid AND a.attname = 'tenant_id' AND a.attnum > 0 AND NOT a.attisdropped) AS tenant_is_uuid
    FROM tracked t
  ), marked AS (
    SELECT s.tab, s.keys, a.attname::text AS col, d.description
    FROM shaped s
    JOIN pg_attribute a ON a.attrelid = s.oid AND a.attnum > 0 AND NOT a.attisdropped
    JOIN pg_description d ON d.objoid = a.attrelid AND d.classoid = 'pg_class'::regclass AND d.objsubid = a.attnum
  )
  SELECT 'temporary_open', current_database()::text, 'every role may make temporary tables in this database'
  FROM pg_database b CROSS JOIN LATERAL aclexplode(coalesce(b.datacl, acldefault('d', b.datdba))) x
  WHERE b.datname = current_database() AND x.grantee = 0 AND x.privilege_type = 'TEMPORARY'
  UNION ALL
  SELECT 'function_open', p.oid::regprocedure::text, 'every role may execute it'
  FROM pg_proc p CROSS JOIN LATERAL aclexplode(coalesce(p.proacl, acldefault('f', p.proowner))) x
  WHERE p.pronamespace = 'action_log'::regnamespace AND x.grantee = 0 AND x.privilege_type = 'EXECUTE'
  UNION ALL
  SELECT 'default_filled', 'action_log.entries_default', count(*) || ' rows wait for their month'
  FROM action_log.entries_default HAVING count(*) > 0
  UNION ALL
  SELECT 'month_missing', 'action_log.' || action_log.month_name(action_log.month(now(), g)), 'the month has no partition'
  FROM generate_series(0, action_log.months_ahead()) g
  WHERE to_regclass(format('action_log.%I', action_log.month_name(action_log.month(now(), g)))) IS NULL
  UNION ALL
  SELECT 'no_term', 'action_log.settings', 'the owner of the log has set no term'
  WHERE NOT EXISTS (SELECT FROM action_log.settings)
  UNION ALL
  SELECT 'tenant_form', s.tab,
    CASE WHEN s.has_tenant THEN 'tracked with a tenant, and has no column tenant_id of type uuid' ELSE 'tracked without a tenant, and has a column tenant_id' END
  FROM shaped s WHERE (s.has_tenant AND s.tenant_is_uuid IS DISTINCT FROM true) OR (NOT s.has_tenant AND s.tenant_is_uuid IS NOT NULL)
  UNION ALL
  SELECT 'key_differs', s.tab, format('the log uses (%s), the primary key is (%s)', array_to_string(s.keys, ', '),
    coalesce(array_to_string(action_log.primary_key(s.oid, s.has_tenant), ', '), 'none'))
  FROM shaped s WHERE s.by_primary_key AND s.keys IS DISTINCT FROM action_log.primary_key(s.oid, s.has_tenant)
  UNION ALL
  SELECT 'key_missing', s.tab, format('the key column %I is gone', k)
  FROM shaped s CROSS JOIN LATERAL unnest(s.keys) k
  WHERE NOT s.by_primary_key AND NOT EXISTS (SELECT FROM pg_attribute a WHERE a.attrelid = s.oid AND a.attname = k AND a.attnum > 0 AND NOT a.attisdropped)
  UNION ALL
  SELECT 'key_personal', m.tab, format('the key column %I is marked personal', m.col)
  FROM marked m WHERE m.col = ANY (m.keys) AND action_log.mark_personal(m.description)
  UNION ALL
  SELECT 'both_marks', m.tab, format('the column %I says "log: safe" and "personal:"', m.col)
  FROM marked m WHERE action_log.mark_opens(m.description) AND action_log.mark_personal(m.description)
  ORDER BY 1, 2, 3;
END;

REVOKE ALL ON ALL FUNCTIONS IN SCHEMA action_log FROM PUBLIC;
