-- The one way a value leaves the log.
--
-- A column that was marked "log: safe" by mistake has put its values into entries, and nobody can change an
-- entry. The owner of the log can take the values of that one column out again. The entry stays, with the
-- name of the column in "changed" and now also in "struck", so a struck value is told from one that was never
-- there. The call leaves a note of its own: which table, which column, how many entries. Never a value.
--
-- Table and column are given as they stand in the entries, as text, so this also works when the table or the
-- column is gone or has another name today. While the column of a living table still carries the mark, the
-- call is refused: the next change would bring the values back. First the mark is repaired, then the old
-- values go. A key column cannot be struck: the key stands in "subject_id" of every entry.
--
-- No function hands this right out. Only a role that may take the role of the owner runs it.
CREATE FUNCTION action_log.strike(subject text, column_name text) RETURNS bigint
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
#variable_conflict use_variable
DECLARE
  v_cause record;
  v_wrong text;
  v_count bigint;
BEGIN
  v_cause := action_log.cause('striking a column', false);
  -- Wait for any in-flight transaction that already wrote to the log to commit or roll back so its entries are
  -- visible before the mark is verified and the values are removed. SHARE ROW EXCLUSIVE also serializes
  -- concurrent strike() calls and subsumes ROW EXCLUSIVE for the UPDATE and note INSERT below.
  LOCK TABLE action_log.entries IN SHARE ROW EXCLUSIVE MODE;
  SELECT CASE
      WHEN column_name = ANY ((action_log.trigger_args(g.tgargs))[3:]) OR (column_name = 'tenant_id' AND g.tgargs IS NOT NULL)
        THEN 'it is a key of the table, and the key stands in every entry'
      WHEN action_log.mark_opens(d.description)
        THEN 'it is still marked "log: safe"; take the mark away first, or the next change brings the values back'
    END INTO v_wrong
  FROM pg_class c
  JOIN pg_namespace n ON n.oid = c.relnamespace
  LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = column_name AND a.attnum > 0 AND NOT a.attisdropped
  LEFT JOIN pg_description d ON d.objoid = c.oid AND d.classoid = 'pg_class'::regclass AND d.objsubid = a.attnum
  LEFT JOIN pg_trigger g ON g.tgrelid = c.oid AND g.tgname = 'action_log_update' AND g.tgfoid = 'action_log.capture()'::regprocedure
  WHERE format('%I.%I', n.nspname, c.relname) = subject AND c.relkind IN ('r', 'p');
  IF v_wrong IS NOT NULL THEN
    RAISE EXCEPTION USING ERRCODE = 'AL022', MESSAGE = format('action log: the column %I of %s is not struck: %s', column_name, subject, v_wrong);
  END IF;

  -- The seal of the table lets a change through only for the column named here, and only this kind of change.
  PERFORM set_config('action_log.striking', column_name, true);
  UPDATE action_log.entries e
  SET old_values = e.old_values - column_name, new_values = e.new_values - column_name, struck = array_append(e.struck, column_name)
  WHERE e.subject = subject AND (e.old_values ? column_name OR e.new_values ? column_name);
  GET DIAGNOSTICS v_count = ROW_COUNT;
  PERFORM set_config('action_log.striking', '', true);

  PERFORM action_log.add_note(NULL, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, subject, NULL, v_count, ARRAY[column_name]);
  RETURN v_count;
END $$;

REVOKE ALL ON ALL FUNCTIONS IN SCHEMA action_log FROM PUBLIC;
