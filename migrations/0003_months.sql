-- Months: the log is cut by calendar month (UTC). Months are made ahead, and old ones leave whole.

-- How many months after the running one always have a partition.
CREATE FUNCTION action_log.months_ahead() RETURNS integer
LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN 3;

-- The first moment of the month that lies p_add months after the month of p_at. Months are counted in UTC:
-- with the time zone of the session a month would begin at another moment for every caller.
CREATE FUNCTION action_log.month(p_at timestamptz, p_add integer) RETURNS timestamptz
LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN (date_trunc('month', p_at AT TIME ZONE 'UTC') + make_interval(months => p_add)) AT TIME ZONE 'UTC';

-- The name of the partition of the month that p_at lies in.
CREATE FUNCTION action_log.month_name(p_at timestamptz) RETURNS text
LANGUAGE sql STABLE PARALLEL SAFE
RETURN 'entries_' || to_char(p_at AT TIME ZONE 'UTC', 'YYYY_MM');

-- Makes the partition of one month and moves into it the rows that waited in the default partition.
-- Returns how many it moved. It never locks the parent table against writes: the month is built beside the
-- log and attached. It does lock the default partition, which a healthy log does not write to.
CREATE FUNCTION action_log.make_month(p_start timestamptz) RETURNS bigint
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  v_end   CONSTANT timestamptz := action_log.month(p_start, 1);
  v_name  CONSTANT text := action_log.month_name(p_start);
  v_moved bigint := 0;
BEGIN
  IF p_start <> action_log.month(p_start, 0) THEN
    RAISE EXCEPTION 'action log: % is not the first moment of a month in UTC', p_start;
  END IF;
  LOCK TABLE action_log.entries_default IN ACCESS EXCLUSIVE MODE;
  EXECUTE format('CREATE TABLE action_log.%I (LIKE action_log.entries INCLUDING ALL)', v_name);
  IF EXISTS (SELECT FROM action_log.entries_default d WHERE d.at >= p_start AND d.at < v_end) THEN
    -- Under forced row rules a DELETE of the owner would touch no row and say nothing, and the seal refuses
    -- a DELETE. Both are lifted for this one statement, on a table this transaction holds alone.
    ALTER TABLE action_log.entries_default NO FORCE ROW LEVEL SECURITY;
    ALTER TABLE action_log.entries_default DISABLE TRIGGER action_log_sealed;
    EXECUTE format('WITH gone AS (DELETE FROM action_log.entries_default d WHERE d.at >= $1 AND d.at < $2 RETURNING d.*)
                    INSERT INTO action_log.%I SELECT * FROM gone', v_name) USING p_start, v_end;
    GET DIAGNOSTICS v_moved = ROW_COUNT;
    ALTER TABLE action_log.entries_default ENABLE TRIGGER action_log_sealed;
    ALTER TABLE action_log.entries_default FORCE ROW LEVEL SECURITY;
  END IF;
  PERFORM action_log.seal_partition(format('action_log.%I', v_name)::regclass);
  EXECUTE format('ALTER TABLE action_log.entries ATTACH PARTITION action_log.%I FOR VALUES FROM (%L) TO (%L)', v_name, p_start, v_end);
  RETURN v_moved;
END $$;

-- The running month and the months ahead exist from the first moment on, so the first entry finds its month.
SELECT action_log.make_month(action_log.month(now(), g)) FROM generate_series(0, action_log.months_ahead()) g;

-- How long entries are kept. The owner of the log sets it; there is no default, because a number nobody chose
-- must not delete history. The table is tracked like any other, so the log says who set the term and when.
CREATE TABLE action_log.settings (
  only_row    boolean PRIMARY KEY DEFAULT true CHECK (only_row),
  keep_months integer NOT NULL CHECK (keep_months >= 1)
);
COMMENT ON COLUMN action_log.settings.keep_months IS 'rotate() keeps the running month and this many months before it; log: safe';
SELECT action_log.track('action_log.settings', tenant => false);

CREATE FUNCTION action_log.set_retention(months integer) RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
#variable_conflict use_variable
BEGIN
  INSERT INTO action_log.settings AS s (keep_months) VALUES (months)
  ON CONFLICT (only_row) DO UPDATE SET keep_months = excluded.keep_months WHERE s.keep_months IS DISTINCT FROM excluded.keep_months;
END $$;

-- The daily work, at a moment the caller names. Only the owner calls this one; rotate() calls it with now().
--   created       the months it made
--   moved         the rows it took out of the default partition into their months
--   dropped       the months it dropped because they are older than the term; each leaves a note in the log
--   default_rows  the rows still in the default partition afterwards: not 0 means something is wrong
--   gave_up       true when it could not get a lock within the limit below and stopped; the next run goes on
-- Making a month waits for writes into the default partition, dropping one waits for every open transaction
-- that wrote to the log, and meanwhile new writes wait behind it. So it waits a few seconds and no longer.
CREATE FUNCTION action_log.rotate_at(p_now timestamptz, p_drop boolean DEFAULT true,
  OUT created text[], OUT moved bigint, OUT dropped text[], OUT default_rows bigint, OUT gave_up boolean)
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp SET lock_timeout = '3s' AS $$
#variable_conflict use_variable
DECLARE
  v_first CONSTANT timestamptz := action_log.month(p_now, 0);
  v_cause record;
  v_keep  integer;
  v_months timestamptz[];
  v_month timestamptz;
  v_names text[];
  v_name  text;
  v_count bigint;
BEGIN
  created := '{}'; moved := 0; dropped := '{}'; gave_up := false;
  v_cause := action_log.cause('rotation of the months', false);
  SELECT s.keep_months INTO v_keep FROM action_log.settings s;
  IF v_keep IS NULL THEN
    RAISE EXCEPTION USING ERRCODE = 'AL030',
      MESSAGE = 'action log: no term is set, so the months are not rotated',
      HINT = 'The owner of the log says how many months are kept: SELECT action_log.set_retention(36).';
  END IF;
  -- Two rotations at once would make the same month twice.
  IF NOT pg_try_advisory_xact_lock('action_log.entries'::regclass::oid::integer, 1) THEN
    gave_up := true;
  END IF;

  -- The running month, the months ahead, and every month that has rows waiting in the default partition.
  -- The list is read to its end before a month is made: making one alters the tables it was read from.
  IF NOT gave_up THEN
    SELECT coalesce(array_agg(m ORDER BY m), '{}') INTO v_months FROM (
      SELECT action_log.month(v_first, g) AS m FROM generate_series(0, action_log.months_ahead()) g
      UNION
      SELECT action_log.month(d.at, 0) FROM action_log.entries_default d
    ) wanted
    WHERE to_regclass(format('action_log.%I', action_log.month_name(m))) IS NULL;
    FOREACH v_month IN ARRAY v_months LOOP
      BEGIN
        v_count := action_log.make_month(v_month);
        moved := moved + v_count;
        created := created || action_log.month_name(v_month);
      EXCEPTION WHEN lock_not_available THEN
        gave_up := true;
        EXIT;
      END;
    END LOOP;
  END IF;

  -- Months older than the term. The running month and v_keep months before it stay.
  IF NOT gave_up AND p_drop THEN
    SELECT coalesce(array_agg(c.relname::text ORDER BY c.relname), '{}') INTO v_names
    FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
    WHERE i.inhparent = 'action_log.entries'::regclass AND c.relname ~ '^entries_[0-9]{4}_[0-9]{2}$';
    FOREACH v_name IN ARRAY v_names LOOP
      v_month := make_timestamptz(substr(v_name, 9, 4)::integer, substr(v_name, 14, 2)::integer, 1, 0, 0, 0, 'UTC');
      CONTINUE WHEN v_month >= action_log.month(v_first, -v_keep);
      BEGIN
        SELECT count(*) INTO v_count FROM action_log.entries e
        WHERE e.at >= v_month AND e.at < action_log.month(v_month, 1);
        PERFORM action_log.add_note(NULL, v_cause.actor, v_cause.request_id, v_cause.action, v_cause.db_role, 'action_log.entries', v_name, v_count, NULL);
        EXECUTE format('DROP TABLE action_log.%I', v_name);
        dropped := dropped || v_name;
      EXCEPTION WHEN lock_not_available THEN
        gave_up := true;
        EXIT;
      END;
    END LOOP;
  END IF;

  SELECT count(*) INTO default_rows FROM action_log.entries_default;
END $$;

-- What a worker of the product calls once a day. It runs as the owner of the log and takes nothing from its
-- caller but the cause: the term is the owner's.
CREATE FUNCTION action_log.rotate(OUT created text[], OUT moved bigint, OUT dropped text[], OUT default_rows bigint, OUT gave_up boolean)
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, pg_temp
BEGIN ATOMIC
  SELECT r.created, r.moved, r.dropped, r.default_rows, r.gave_up FROM action_log.rotate_at(now()) r;
END;

REVOKE ALL ON ALL FUNCTIONS IN SCHEMA action_log FROM PUBLIC;
