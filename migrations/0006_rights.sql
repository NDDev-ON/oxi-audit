-- Who may do what. The log makes no role and gives nothing to PUBLIC. The owner hands out five rights, each
-- with one call, to roles the product has:
--
--   grant_tracking      to the role that owns the tables of the product: it may put a table under the log
--   grant_notes         to the roles of the program: they may write a note
--   grant_reading       to the one part of the program that shows the log: the entries of the tenant its
--                       transaction names ('tenant'), or the entries that belong to no tenant ('shared')
--   grant_rotation      to the role of the daily worker: it may call rotate()
--   grant_many_tenants  to a role for maintenance: it may change rows of several tenants in one transaction
--
-- Nobody is given a right on a partition: a statement that names a partition fires no rule of its parent.

CREATE FUNCTION action_log.grant_tracking(p_role regrole) RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  EXECUTE format('GRANT USAGE ON SCHEMA action_log TO %s', p_role);
  -- capture() is in the list because making a trigger asks for the right to execute its function; firing does not.
  EXECUTE format('GRANT EXECUTE ON FUNCTION action_log.capture(), action_log.track(regclass, text[], boolean),
    action_log.primary_key(regclass, boolean), action_log.mark_personal(text), action_log.untracked(text), action_log.problems() TO %s', p_role);
END $$;

CREATE FUNCTION action_log.grant_notes(p_role regrole) RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  EXECUTE format('GRANT USAGE ON SCHEMA action_log TO %s', p_role);
  EXECUTE format('GRANT EXECUTE ON FUNCTION action_log.note(text, text, bigint, text[]) TO %s', p_role);
END $$;

CREATE FUNCTION action_log.grant_reading(p_role regrole, p_scope text DEFAULT 'tenant') RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  v_policy CONSTANT text := CASE p_scope WHEN 'tenant' THEN 'read_tenant' WHEN 'shared' THEN 'read_shared' END;
  v_roles  text;
BEGIN
  IF v_policy IS NULL THEN
    RAISE EXCEPTION 'action log: a reader has the scope ''tenant'' or ''shared'', not %', quote_nullable(p_scope);
  END IF;
  SELECT string_agg(r.member::regrole::text, ', ' ORDER BY r.member::regrole::text) INTO v_roles
  FROM (SELECT unnest(p.polroles) AS member FROM pg_policy p WHERE p.polrelid = 'action_log.entries'::regclass AND p.polname = v_policy
        UNION SELECT p_role::oid) r
  WHERE r.member <> 0;
  EXECUTE format('ALTER POLICY %I ON action_log.entries TO %s', v_policy, v_roles);
  EXECUTE format('GRANT USAGE ON SCHEMA action_log TO %s', p_role);
  EXECUTE format('GRANT SELECT ON action_log.entries TO %s', p_role);
END $$;

CREATE FUNCTION action_log.grant_rotation(p_role regrole) RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  EXECUTE format('GRANT USAGE ON SCHEMA action_log TO %s', p_role);
  EXECUTE format('GRANT EXECUTE ON FUNCTION action_log.rotate(), action_log.problems() TO %s', p_role);
END $$;

CREATE FUNCTION action_log.grant_many_tenants(p_role regrole) RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  EXECUTE format('GRANT EXECUTE ON FUNCTION action_log.many_tenants() TO %s', p_role);
END $$;

REVOKE ALL ON ALL FUNCTIONS IN SCHEMA action_log FROM PUBLIC;
