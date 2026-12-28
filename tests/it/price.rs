//! What the log costs, and the one plan that once made it cost seconds.
//!
//! The first test runs always. The second measures and prints, and is run by hand:
//!   cargo test -p oxi-audit --test it price::report -- --ignored --nocapture

use std::time::{Duration, Instant};

use sqlx::PgConnection;

use crate::support::{Cause, Shop, Start, TENANT_A, TestResult, begin, one, run};

/// A table like one of a product: nine columns, three of them change, two of those are open.
fn table(name: &str, rows: u32, tracked: bool) -> String {
    format!("
        CREATE TABLE orders.{name} (
            id integer PRIMARY KEY, tenant_id uuid NOT NULL, amount_minor bigint NOT NULL, currency text NOT NULL, status text NOT NULL,
            locale text NOT NULL, description text NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), updated_at timestamptz NOT NULL DEFAULT now()
        ) WITH (fillfactor = 50);
        INSERT INTO orders.{name} SELECT i, '{TENANT_A}', i, 'EUR', 'new', 'en', 'order number ' || i FROM generate_series(1, {rows}) i;
        ALTER TABLE orders.{name} ENABLE ROW LEVEL SECURITY; ALTER TABLE orders.{name} FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.{name} FOR ALL TO part_orders USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        CREATE POLICY maintenance ON orders.{name} FOR ALL TO shop_sys USING (true);
        GRANT SELECT, UPDATE ON orders.{name} TO part_orders, shop_sys;
        COMMENT ON COLUMN orders.{name}.status IS 'log: safe'; COMMENT ON COLUMN orders.{name}.amount_minor IS 'log: safe';
        {}", if tracked { format!("SELECT action_log.track('orders.{name}');") } else { String::new() })
}

const CHANGE: &str = "status = 'paid', amount_minor = amount_minor + 1, updated_at = now()";

/// One statement over the rows from `from` to `to`, in a transaction of its own that is rolled back.
/// Before it, `small` statements over one row each, the way a connection of a pool has been used.
async fn many_rows(
    conn: &mut PgConnection,
    cause: &Cause<'_>,
    name: &str,
    small: i32,
    from: i32,
    to: i32,
) -> TestResult<Duration> {
    let mut tx = begin(conn, cause).await?;
    for id in 1..=small {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE orders.{name} SET {CHANGE} WHERE id = $1"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    let started = Instant::now();
    let done = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE orders.{name} SET {CHANGE} WHERE id BETWEEN $1 AND $2"
    )))
    .bind(from)
    .bind(to)
    .execute(&mut *tx)
    .await?;
    let took = started.elapsed();
    assert_eq!(done.rows_affected(), u64::try_from(to - from + 1)?);
    tx.rollback().await?;
    Ok(took)
}

#[tokio::test]
async fn a_thousand_rows_after_small_changes_take_no_longer_than_on_a_fresh_connection()
-> TestResult {
    let shop = Shop::open().await?;
    run(&mut shop.migrator().await?, &table("b", 30_000, true)).await?;
    let part = Cause::of("part_orders", TENANT_A);
    let (mut fresh, mut used) = (Duration::MAX, Duration::MAX);
    // The best of three: the hosts of the tests are shared, and one slow moment says nothing.
    for round in 0..3 {
        let from = 1001 + round * 2000;
        fresh =
            fresh.min(many_rows(&mut shop.login().await?, &part, "b", 0, from, from + 999).await?);
        used = used.min(
            many_rows(
                &mut shop.login().await?,
                &part,
                "b",
                20,
                from + 1000,
                from + 1999,
            )
            .await?,
        );
    }
    println!(
        "1,000 rows in one statement: {fresh:?} on a fresh connection, {used:?} after 20 small changes"
    );
    // With a plain join in the function the second was seventy times the first: the connection kept a plan
    // made for one row. This is the limit that matters.
    assert!(
        used < fresh * 5,
        "after small changes {used:?}, fresh {fresh:?}"
    );
    assert!(used < Duration::from_secs(5), "{used:?}");
    Ok(())
}

fn median(mut times: Vec<f64>) -> f64 {
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}

/// `count` transactions with one change and a commit each. Milliseconds for one.
async fn small_writes(
    conn: &mut PgConnection,
    cause: &Cause<'_>,
    name: &str,
    count: i32,
    round: i32,
) -> TestResult<f64> {
    let started = Instant::now();
    for n in 0..count {
        let mut tx = begin(conn, cause).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE orders.{name} SET {CHANGE} WHERE id = $1"
        )))
        .bind(1 + (n * 37 + round * 11) % 90_000)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(started.elapsed().as_secs_f64() * 1000.0 / f64::from(count))
}

/// `count` changes of one row each in one transaction, the way a mass edit should not be written.
/// Microseconds for one row.
async fn row_by_row(
    conn: &mut PgConnection,
    cause: &Cause<'_>,
    name: &str,
    count: i32,
) -> TestResult<f64> {
    let mut tx = begin(conn, cause).await?;
    let started = Instant::now();
    for id in 1..=count {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE orders.{name} SET {CHANGE} WHERE id = $1"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    let took = started.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(count);
    tx.commit().await?;
    Ok(took)
}

/// One statement over `rows` rows and its commit. Milliseconds.
async fn one_statement(
    conn: &mut PgConnection,
    cause: &Cause<'_>,
    name: &str,
    rows: i32,
) -> TestResult<f64> {
    let mut tx = begin(conn, cause).await?;
    let started = Instant::now();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE orders.{name} SET {CHANGE} WHERE id <= $1"
    )))
    .bind(rows)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(started.elapsed().as_secs_f64() * 1000.0)
}

/// A copy of the trigger function with one part cut out, to see what that part costs.
pub(crate) const VARIANT: &str = r"
    CREATE FUNCTION action_log.variant(p_name text, p_cut text, p_instead text) RETURNS void LANGUAGE plpgsql AS $$
    DECLARE
      v_text text := replace(pg_get_functiondef('action_log.capture()'::regprocedure), 'action_log.capture()', format('action_log.%I()', p_name));
    BEGIN
      IF p_cut IS NOT NULL THEN
        IF v_text !~ p_cut THEN RAISE EXCEPTION 'the function has no part like %', p_cut; END IF;
        v_text := regexp_replace(v_text, p_cut, p_instead);
      END IF;
      EXECUTE v_text;
      EXECUTE format('ALTER FUNCTION action_log.%I() OWNER TO shop_audit', p_name);
    END $$;
    CREATE FUNCTION action_log.nothing() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS 'BEGIN RETURN NULL; END';
    SELECT action_log.variant('whole', NULL, NULL);
    SELECT action_log.variant('cause_known', 'v_cause := action_log\.cause\(v_what, NOT v_shared\);',
      $r$SELECT 'aaaaaaaa-0000-7000-8000-000000000001'::uuid AS tenant_id, 'person:7'::text AS actor, 'req-1'::text AS request_id, 'orders_change'::text AS action, 'part_orders'::text AS db_role, false AS many INTO v_cause;$r$);
    SELECT action_log.variant('marks_known', $p$SELECT coalesce\(array_agg\(a\.attname::text\).*?v_personal_key\);\s*END IF;$p$,
      $r$v_shown := ARRAY['status', 'amount_minor'] || v_keys || ARRAY['tenant_id'];$r$);
    SELECT action_log.variant('no_entry', $p$(IF v_personal_key IS NOT NULL THEN.*?END IF;)$p$, $r$\1 RETURN NULL;$r$);";

/// `count` changes of one row each, in a loop inside the server and in one transaction that is rolled back.
/// Microseconds for one row.
async fn inside_the_server(
    conn: &mut PgConnection,
    cause: &Cause<'_>,
    count: i32,
) -> TestResult<f64> {
    let mut tx = begin(conn, cause).await?;
    let started = Instant::now();
    run(&mut tx, &format!("DO $$ BEGIN FOR i IN 1..{count} LOOP UPDATE orders.with_log SET {CHANGE} WHERE id = i; END LOOP; END $$")).await?;
    let took = started.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(count);
    tx.rollback().await?;
    Ok(took)
}

async fn bytes_per_entry(operator: &mut PgConnection) -> TestResult<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT count(*), (SELECT sum(pg_relation_size(inhrelid))::bigint FROM pg_inherits WHERE inhparent = 'action_log.entries'::regclass) / count(*),
                (SELECT sum(pg_total_relation_size(inhrelid))::bigint FROM pg_inherits WHERE inhparent = 'action_log.entries'::regclass) / count(*)
         FROM action_log.entries",
    ).fetch_one(operator).await?)
}

fn shell(command: &str) -> String {
    std::process::Command::new("sh")
        .args(["-c", command])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default()
}

#[tokio::test]
#[ignore = "a measurement: it prints numbers and proves nothing"]
async fn report() -> TestResult {
    let shop = Shop::open_with(Start {
        on_disk: true,
        ..Start::default()
    })
    .await?;
    let mut operator = shop.operator().await?;
    let mut migrator = shop.migrator().await?;
    run(&mut migrator, &table("with_log", 100_000, true)).await?;
    run(&mut migrator, &table("without", 100_000, false)).await?;
    // Each alone: VACUUM does not run inside a batch of statements.
    for statement in [
        "VACUUM ANALYZE orders.with_log",
        "VACUUM ANALYZE orders.without",
        "CHECKPOINT",
    ] {
        run(&mut operator, statement).await?;
    }
    let part = Cause::of("part_orders", TENANT_A);
    let many = Cause::many("none");
    let mut login = shop.login().await?;
    let mut sys = shop.sys().await?;

    println!(
        "processor: {}",
        shell("grep -m1 'model name' /proc/cpuinfo | cut -d: -f2")
    );
    println!(
        "processors: {}, memory: {}",
        shell("nproc"),
        shell("grep MemTotal /proc/meminfo | tr -s ' ' | cut -d' ' -f2,3")
    );
    println!(
        "storage: {}",
        shell("lsblk -dno NAME,ROTA,SIZE,MODEL 2>/dev/null | tr '\\n' ';'")
    );
    println!(
        "docker: {}",
        shell("docker info --format '{{.ServerVersion}}, {{.Driver}}'")
    );
    println!("server: {}", one::<String>(&mut operator, "SELECT version() || ', fsync ' || current_setting('fsync') || ', synchronous_commit ' || current_setting('synchronous_commit')").await?);
    println!(
        "client and server on one host, one connection, data on the disk of the host; medians of five rounds, of three for the loop inside the server"
    );

    // Every pair of numbers is measured in turns, five rounds each, so that a slow minute of the host
    // falls on both. The medians are printed.
    let rounds = 5;
    let count = 1000;
    let (mut plain, mut logged, mut scoped) = (Vec::new(), Vec::new(), Vec::new());
    for round in 0..rounds {
        plain.push(small_writes(&mut login, &part, "without", count, round).await?);
        logged.push(small_writes(&mut login, &part, "with_log", count, round).await?);
        scoped.push(small_writes(&mut sys, &many, "with_log", count, round).await?);
    }
    let (plain, logged, scoped) = (median(plain), median(logged), median(scoped));
    println!(
        "one change and its commit: {plain:.3} ms without the log, {logged:.3} ms with it ({:.2} times, {:+.3} ms)",
        logged / plain,
        logged - plain
    );
    println!(
        "the same under a role that works over many tenants and says so: {scoped:.3} ms; nobody else is asked for that right"
    );
    let (entries, table_bytes, all_bytes) = bytes_per_entry(&mut operator).await?;
    println!(
        "an entry: {table_bytes} bytes in the table, {all_bytes} with its three indexes ({entries} entries)"
    );

    let (mut plain, mut logged) = (Vec::new(), Vec::new());
    for _ in 0..rounds {
        plain.push(row_by_row(&mut login, &part, "without", 5000).await?);
        logged.push(row_by_row(&mut login, &part, "with_log", 5000).await?);
    }
    let (plain, logged) = (median(plain), median(logged));
    println!(
        "5,000 rows changed one by one in one transaction: {plain:.0} microseconds a row without, {logged:.0} with ({:.1} times)",
        logged / plain
    );
    for (rows, what) in [(1000, "1,000 entries"), (100_000, "one summary")] {
        let (mut plain, mut logged) = (Vec::new(), Vec::new());
        for _ in 0..rounds {
            plain.push(one_statement(&mut login, &part, "without", rows).await?);
            logged.push(one_statement(&mut login, &part, "with_log", rows).await?);
        }
        let (plain, logged) = (median(plain), median(logged));
        println!(
            "one statement over {rows} rows ({what}): {plain:.1} ms without, {logged:.1} ms with ({:.2} times)",
            logged / plain
        );
    }

    // Where the time of the trigger goes: the same loop inside the server, with one part of the function cut
    // out at a time. No network and no commit are in these numbers.
    run(&mut operator, VARIANT).await?;
    let variants = [
        "no trigger",
        "nothing",
        "whole",
        "cause_known",
        "marks_known",
        "no_entry",
    ];
    let mut times = vec![Vec::new(); variants.len()];
    for _ in 0..3 {
        for (variant, times) in variants.iter().zip(&mut times) {
            let trigger = if *variant == "no trigger" {
                "DROP TRIGGER IF EXISTS action_log_update ON orders.with_log".to_owned()
            } else {
                format!("CREATE OR REPLACE TRIGGER action_log_update AFTER UPDATE ON orders.with_log REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
                         FOR EACH STATEMENT EXECUTE FUNCTION action_log.{variant}('tenant', 'pk', 'id')")
            };
            run(&mut operator, &trigger).await?;
            times.push(inside_the_server(&mut login, &part, 10_000).await?);
        }
    }
    let times: Vec<f64> = times.into_iter().map(median).collect();
    println!(
        "one changed row, in a loop inside the server, microseconds: {:.0} without a trigger, {:.0} with a trigger that does nothing, {:.0} with the log",
        times[0], times[1], times[2]
    );
    println!(
        "  of the log's {:.0}: asking for the cause {:.0}, reading the marks {:.0}, pairing the rows and writing the entry {:.0}",
        times[2] - times[0],
        times[2] - times[3],
        times[2] - times[4],
        times[2] - times[5]
    );
    // The real trigger again, for what follows.
    run(&mut migrator, "SELECT action_log.track('orders.with_log')").await?;

    // What the index for the history of one record costs a small write: with it, without it, in turns.
    let (mut with_index, mut without_index) = (Vec::new(), Vec::new());
    for round in 0..rounds {
        with_index.push(small_writes(&mut login, &part, "with_log", count, round).await?);
        run(&mut operator, "DROP INDEX action_log.entries_by_record").await?;
        without_index.push(small_writes(&mut login, &part, "with_log", count, round).await?);
        run(&mut operator, "CREATE INDEX entries_by_record ON action_log.entries (subject, subject_id, at DESC) WHERE subject_id IS NOT NULL").await?;
    }
    let (with_index, without_index) = (median(with_index), median(without_index));
    println!(
        "the index for the entries of one record: a small logged write takes {with_index:.3} ms with it and {without_index:.3} ms without ({:+.1} % on top of a logged write)",
        (with_index / without_index - 1.0) * 100.0
    );
    Ok(())
}
