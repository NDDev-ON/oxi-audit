//! The old and the new form of a row stand in the same entry.
//!
//! An UPDATE hands the trigger two tables, the rows as they were and as they are, with no column that
//! connects them. The function pairs them by their position. PostgreSQL has always filled the two in step,
//! and its documentation does not promise it. This test is the watch on that: thousands of rows, in every
//! shape of statement that could bring them out of step, each entry compared with the table before and after.

use sqlx::PgConnection;

use crate::support::{Cause, Shop, TENANT_A, TENANT_B, TestResult, change, run};

/// Remembers the table as it is.
async fn remember(operator: &mut PgConnection) -> TestResult {
    run(operator, "DROP TABLE IF EXISTS public.before; CREATE TABLE public.before AS SELECT id, n FROM orders.items").await?;
    Ok(())
}

/// Every UPDATE entry of the request names the row it was, and the row it is now.
async fn paired(operator: &mut PgConnection, request: &str, updates: i64) -> TestResult<i64> {
    let seen: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE b.id IS NULL OR c.id IS NULL),
                count(*) FILTER (WHERE (e.old_values ->> 'n')::integer IS DISTINCT FROM b.n),
                count(*) FILTER (WHERE (e.new_values ->> 'n')::integer IS DISTINCT FROM c.n)
         FROM action_log.entries e
         LEFT JOIN public.before b ON b.id = coalesce((e.old_values ->> 'id')::integer, e.subject_id::integer)
         LEFT JOIN orders.items c ON c.id = e.subject_id::integer
         WHERE e.request_id = $1 AND e.op = 'update'",
    ).bind(request).fetch_one(operator).await?;
    assert_eq!(
        seen,
        (updates, 0, 0, 0),
        "{request}: entries, without their row, wrong old value, wrong new value"
    );
    Ok(updates)
}

#[tokio::test]
async fn old_and_new_rows_stay_paired() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let mut sys = shop.sys().await?;
    run(&mut shop.migrator().await?, Shop::ITEMS).await?;
    let part = Cause::of("part_orders", TENANT_A);
    change(&mut sys, &Cause::many("none").request("seed"), &format!(
        "INSERT INTO orders.items (id, tenant_id, n) SELECT i, '{TENANT_A}', i FROM generate_series(1, 4000) i;
         INSERT INTO orders.items (id, tenant_id, n) SELECT i, '{TENANT_B}', i FROM generate_series(5001, 6000) i")).await?;
    let mut checked = 0;

    for (request, updates, statement) in [
        ("plain", 1000, "UPDATE orders.items SET n = id * 10 + 1 WHERE id BETWEEN 1 AND 1000".to_owned()),
        ("joined-in-any-order", 900,
         "UPDATE orders.items i SET n = s.v FROM (SELECT id, id * 10 + 2 AS v FROM orders.items WHERE id BETWEEN 501 AND 1400 ORDER BY random()) s WHERE i.id = s.id".to_owned()),
        ("from-the-end", 800,
         "UPDATE orders.items SET n = id * 10 + 3 WHERE id IN (SELECT id FROM orders.items WHERE id <= 3000 ORDER BY id DESC LIMIT 800)".to_owned()),
        ("insert-or-update", 401,
         format!("INSERT INTO orders.items (id, tenant_id, n) SELECT i, '{TENANT_A}', i * 10 + 4 FROM generate_series(3600, 4400) i ON CONFLICT (id) DO UPDATE SET n = excluded.n")),
        ("merge", 600,
         format!("MERGE INTO orders.items i USING (SELECT g AS id FROM generate_series(1, 700) g UNION ALL SELECT g FROM generate_series(9001, 9100) g) s ON i.id = s.id
                  WHEN MATCHED AND i.id <= 600 THEN UPDATE SET n = i.id * 10 + 5 WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT (id, tenant_id, n) VALUES (s.id, '{TENANT_A}', s.id)")),
        ("two-updates-in-one-statement", 900,
         "WITH first AS (UPDATE orders.items SET n = id * 10 + 6 WHERE id BETWEEN 1001 AND 1400 RETURNING 1) UPDATE orders.items SET n = id * 10 + 6 WHERE id BETWEEN 1401 AND 1900".to_owned()),
        ("changed-key", 500, "UPDATE orders.items SET id = id + 100000, n = id * 10 + 8 WHERE id BETWEEN 2001 AND 2500".to_owned()),
        ("grown", 500, "UPDATE orders.items SET note = repeat('x', 900), n = id * 10 + 9 WHERE id BETWEEN 2501 AND 3000".to_owned()),
        ("every-second-shrunk", 250, "UPDATE orders.items SET note = NULL, n = id * 10 + 10 WHERE id BETWEEN 2501 AND 3000 AND id % 2 = 0".to_owned()),
        ("by-place-on-disk", 700,
         "UPDATE orders.items SET n = id * 10 + 11 WHERE ctid IN (SELECT ctid FROM orders.items WHERE id BETWEEN 1 AND 3000 ORDER BY ctid DESC LIMIT 700)".to_owned()),
    ] {
        remember(&mut operator).await?;
        change(&mut login, &part.request(request), &statement).await?;
        checked += paired(&mut operator, request, updates).await?;
    }

    // Two tenants in one statement.
    remember(&mut operator).await?;
    change(&mut sys, &Cause::many("none").request("two-tenants"), "UPDATE orders.items SET n = id * 10 + 7 WHERE id BETWEEN 3001 AND 3400 OR id BETWEEN 5001 AND 5400").await?;
    checked += paired(&mut operator, "two-tenants", 800).await?;

    // A thousand rows on a connection that has just changed single rows: the plan it kept is the one that
    // went wrong with a plain join.
    remember(&mut operator).await?;
    let mut tx = crate::support::begin(&mut login, &part.request("after-small-ones")).await?;
    for id in 1..=20 {
        sqlx::query("UPDATE orders.items SET n = id * 10 + 12 WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    run(
        &mut tx,
        "UPDATE orders.items SET n = id * 10 + 12 WHERE id BETWEEN 21 AND 1020",
    )
    .await?;
    tx.commit().await?;
    // The merge above deleted the rows 601 to 700.
    checked += paired(&mut operator, "after-small-ones", 920).await?;

    assert!(checked > 8000, "{checked} updates were checked");
    Ok(())
}
