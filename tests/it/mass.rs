//! One statement over many rows: a thousand rows of one kind of change give a thousand entries, one more
//! gives one summary for each tenant.

use crate::support::{
    Cause, Shop, TENANT_A, TENANT_B, TestResult, begin, change, entries, line, one, run, state,
    told,
};

async fn shop_with_items() -> TestResult<Shop> {
    let shop = Shop::open().await?;
    run(&mut shop.migrator().await?, Shop::ITEMS).await?;
    Ok(shop)
}

#[tokio::test]
async fn the_border_lies_between_a_thousand_and_a_thousand_and_one() -> TestResult {
    let shop = shop_with_items().await?;
    let mut login = shop.login().await?;
    let mut operator = shop.operator().await?;
    let part = Cause::of("part_orders", TENANT_A);
    let items = "orders.items";

    for (request, statement, expected) in [
        (
            "ins-999",
            format!(
                "INSERT INTO orders.items (id, tenant_id) SELECT i, '{TENANT_A}' FROM generate_series(1, 999) i"
            ),
            line(items, "a", "insert", 999, 0, 999),
        ),
        (
            "ins-1000",
            format!(
                "INSERT INTO orders.items (id, tenant_id) SELECT i, '{TENANT_A}' FROM generate_series(1001, 2000) i"
            ),
            line(items, "a", "insert", 1000, 0, 1000),
        ),
        (
            "ins-1001",
            format!(
                "INSERT INTO orders.items (id, tenant_id) SELECT i, '{TENANT_A}' FROM generate_series(2001, 3001) i"
            ),
            line(items, "a", "insert", 1, 1, 1001),
        ),
        (
            "upd-999",
            "UPDATE orders.items SET n = n + 1 WHERE id <= 999".to_owned(),
            line(items, "a", "update", 999, 0, 999),
        ),
        (
            "upd-1000",
            "UPDATE orders.items SET n = n + 1 WHERE id BETWEEN 1001 AND 2000".to_owned(),
            line(items, "a", "update", 1000, 0, 1000),
        ),
        (
            "upd-1001",
            "UPDATE orders.items SET n = n + 1 WHERE id BETWEEN 2001 AND 3001".to_owned(),
            line(items, "a", "update", 1, 1, 1001),
        ),
        (
            "del-1000",
            "DELETE FROM orders.items WHERE id BETWEEN 1001 AND 2000".to_owned(),
            line(items, "a", "delete", 1000, 0, 1000),
        ),
        (
            "del-1001",
            "DELETE FROM orders.items WHERE id BETWEEN 2001 AND 3001".to_owned(),
            line(items, "a", "delete", 1, 1, 1001),
        ),
    ] {
        change(&mut login, &part.request(request), &statement).await?;
        assert_eq!(told(&mut operator, request).await?, [expected], "{request}");
    }

    // A summary says who, what and how many, and nothing of a row.
    let summary = entries(&mut operator, "request_id = 'upd-1001'")
        .await?
        .pop()
        .ok_or("no summary")?;
    assert_eq!(summary["actor"], "person:7");
    assert_eq!(summary["tenant_id"], TENANT_A.to_string());
    assert_eq!(summary["row_count"], 1001);
    for empty in ["subject_id", "changed", "old_values", "new_values"] {
        assert_eq!(summary[empty], serde_json::Value::Null, "{empty}");
    }

    // The limit counts each kind of change by itself, and each statement by itself.
    for (request, statement, expected) in [
        ("upsert-600-600",
         format!("INSERT INTO orders.items (id, tenant_id, n) SELECT i, '{TENANT_A}', 9 FROM generate_series(400, 1599) i ON CONFLICT (id) DO UPDATE SET n = excluded.n"),
         vec![line(items, "a", "insert", 600, 0, 600), line(items, "a", "update", 600, 0, 600)]),
        ("upsert-nothing",
         format!("INSERT INTO orders.items (id, tenant_id, n) SELECT i, '{TENANT_A}', 9 FROM generate_series(1, 5) i ON CONFLICT (id) DO NOTHING"),
         vec![]),
        ("merge-3x800",
         format!("MERGE INTO orders.items i USING (SELECT g AS id FROM generate_series(7001, 8600) g UNION ALL SELECT g FROM generate_series(20001, 20800) g) s ON i.id = s.id
                  WHEN MATCHED AND i.id <= 7800 THEN UPDATE SET n = 10 WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT (id, tenant_id) VALUES (s.id, '{TENANT_A}')"),
         vec![line(items, "a", "delete", 800, 0, 800), line(items, "a", "insert", 800, 0, 800), line(items, "a", "update", 800, 0, 800)]),
        ("with-2x700",
         "WITH first AS (UPDATE orders.items SET n = 11 WHERE id BETWEEN 1 AND 700 RETURNING 1) UPDATE orders.items SET n = 12 WHERE id BETWEEN 701 AND 1400".to_owned(),
         vec![line(items, "a", "update", 1, 1, 1400)]),
        ("three-by-500",
         "UPDATE orders.items SET n = 21 WHERE id <= 500; UPDATE orders.items SET n = 21 WHERE id BETWEEN 501 AND 1000; UPDATE orders.items SET n = 21 WHERE id BETWEEN 1001 AND 1500".to_owned(),
         vec![line(items, "a", "update", 1500, 0, 1500)]),
    ] {
        if request == "merge-3x800" {
            change(&mut login, &part.request("merge-seed"), &format!("INSERT INTO orders.items (id, tenant_id) SELECT i, '{TENANT_A}' FROM generate_series(7001, 8600) i")).await?;
        }
        change(&mut login, &part.request(request), &statement).await?;
        assert_eq!(told(&mut operator, request).await?, expected, "{request}");
    }

    // TRUNCATE names no row and no tenant: refused, also for the owner of the table and when it arrives by CASCADE.
    let mut migrator = shop.migrator().await?;
    let owner = Cause::many("none");
    let mut tx = begin(&mut migrator, &owner).await?;
    assert_eq!(state(run(&mut tx, "TRUNCATE orders.items").await), "AL002");
    tx.rollback().await?;
    let mut tx = begin(&mut migrator, &owner).await?;
    run(
        &mut tx,
        "ALTER TABLE orders.orders DISABLE TRIGGER action_log_truncate",
    )
    .await?;
    assert_eq!(
        state(run(&mut tx, "TRUNCATE orders.orders CASCADE").await),
        "AL002"
    );
    Ok(())
}

#[tokio::test]
async fn rows_of_several_tenants_need_the_right_and_the_word() -> TestResult {
    let shop = shop_with_items().await?;
    let mut login = shop.login().await?;
    let mut sys = shop.sys().await?;
    let mut operator = shop.operator().await?;
    let items = "orders.items";
    let many = Cause::many("none");
    change(&mut login, &Cause::of("part_orders", TENANT_A).request("seed-a"), &format!("INSERT INTO orders.items (id, tenant_id) SELECT i, '{TENANT_A}' FROM generate_series(1, 999) i")).await?;

    for (request, statement, expected) in [
        (
            "seed-b",
            format!(
                "INSERT INTO orders.items (id, tenant_id) SELECT i, '{TENANT_B}' FROM generate_series(5001, 6001) i"
            ),
            vec![line(items, "b", "insert", 1, 1, 1001)],
        ),
        (
            "two-tenants-1200",
            "UPDATE orders.items SET n = 5 WHERE id <= 600 OR id BETWEEN 5001 AND 5600".to_owned(),
            vec![
                line(items, "a", "update", 1, 1, 600),
                line(items, "b", "update", 1, 1, 600),
            ],
        ),
        (
            "two-tenants-800",
            "UPDATE orders.items SET n = 6 WHERE id <= 500 OR id BETWEEN 5001 AND 5300".to_owned(),
            vec![
                line(items, "a", "update", 500, 0, 500),
                line(items, "b", "update", 300, 0, 300),
            ],
        ),
        // One row of A beside 1,001 rows of B: A gets a summary too, without the key of its record.
        (
            "neighbour",
            "UPDATE orders.items SET n = 7 WHERE id = 1 OR id >= 5001".to_owned(),
            vec![
                line(items, "a", "update", 1, 1, 1),
                line(items, "b", "update", 1, 1, 1001),
            ],
        ),
    ] {
        change(&mut sys, &many.request(request), &statement).await?;
        assert_eq!(told(&mut operator, request).await?, expected, "{request}");
    }
    let by_sys = entries(&mut operator, "request_id = 'two-tenants-800'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(
        (by_sys["actor"].clone(), by_sys["db_role"].clone()),
        (
            serde_json::json!("system:nightly"),
            serde_json::json!("shop_sys")
        )
    );

    // The same statements by somebody who named one tenant: refused, in the small and in the large form.
    let one_tenant = Cause::of("none", TENANT_A).request("one-tenant");
    for statement in [
        "UPDATE orders.items SET n = 8 WHERE id IN (1, 5001)",
        "UPDATE orders.items SET n = 8",
        "DELETE FROM orders.items WHERE id IN (2, 5002)",
    ] {
        let mut tx = begin(&mut sys, &one_tenant).await?;
        assert_eq!(state(run(&mut tx, statement).await), "AL003", "{statement}");
    }
    // A row may not leave its tenant unseen either: the rows as they were are asked, too.
    for statement in [
        format!("UPDATE orders.items SET tenant_id = '{TENANT_A}' WHERE id = 5001"),
        format!("UPDATE orders.items SET tenant_id = '{TENANT_A}' WHERE id >= 5001"),
    ] {
        let mut tx = begin(&mut sys, &one_tenant).await?;
        assert_eq!(
            state(run(&mut tx, &statement).await),
            "AL003",
            "{statement}"
        );
    }
    change(
        &mut sys,
        &many.request("moved"),
        &format!("UPDATE orders.items SET tenant_id = '{TENANT_A}' WHERE id = 5001"),
    )
    .await?;
    let moved = entries(&mut operator, "request_id = 'moved'").await?;
    assert_eq!(
        moved.len(),
        2,
        "each affected tenant gets an isolated entry"
    );
    let arrival = moved
        .iter()
        .find(|e| e["tenant_id"] == TENANT_A.to_string())
        .ok_or("no arrival entry")?;
    let departure = moved
        .iter()
        .find(|e| e["tenant_id"] == TENANT_B.to_string())
        .ok_or("no departure entry")?;
    assert_eq!(arrival["old_values"], serde_json::Value::Null);
    assert_eq!(
        arrival["new_values"],
        serde_json::json!({"tenant_id": TENANT_A})
    );
    assert_eq!(
        departure["old_values"],
        serde_json::json!({"tenant_id": TENANT_B})
    );
    assert_eq!(departure["new_values"], serde_json::Value::Null);

    // The word without the right gains nothing: a part that says "many tenants" itself is refused.
    let mut tx = begin(
        &mut login,
        &Cause {
            role: "part_orders",
            ..many
        },
    )
    .await?;
    assert_eq!(
        state(run(&mut tx, "UPDATE orders.items SET n = 1").await),
        "AL001"
    );
    tx.rollback().await?;
    // The right without the word neither: the login for maintenance has to say it.
    let mut tx = begin(&mut sys, &Cause { scope: "", ..many }).await?;
    assert_eq!(
        state(run(&mut tx, "UPDATE orders.items SET n = 1").await),
        "AL001"
    );
    tx.rollback().await?;

    assert_eq!(told(&mut operator, "one-tenant").await?, []);
    assert_eq!(
        one::<i64>(
            &mut operator,
            "SELECT count(*) FROM orders.items WHERE n = 8 OR n = 1"
        )
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn a_change_that_arrives_through_a_reference_is_logged_or_refused() -> TestResult {
    let shop = Shop::open().await?;
    let mut login = shop.login().await?;
    let mut operator = shop.operator().await?;
    let part = Cause::of("part_orders", TENANT_A);
    let order = |number: i64| format!("f0000000-0000-7000-8000-{number:012}");
    let (orders, lines) = ("orders.orders", "orders.lines");

    change(&mut login, &part.request("seed"), &format!("
        INSERT INTO orders.orders (id, tenant_id, amount_minor) SELECT ('f0000000-0000-7000-8000-' || lpad(i::text, 12, '0'))::uuid, '{TENANT_A}', i FROM generate_series(1, 2300) i;
        INSERT INTO orders.lines (tenant_id, order_id) SELECT '{TENANT_A}', '{first}' FROM generate_series(1, 3);
        INSERT INTO orders.lines (tenant_id, order_id) SELECT '{TENANT_A}', '{fourth}' FROM generate_series(1, 1001);
        INSERT INTO orders.lines (tenant_id, order_id) SELECT '{TENANT_A}', ('f0000000-0000-7000-8000-' || lpad(i::text, 12, '0'))::uuid FROM generate_series(1001, 2001) i;",
        first = order(1), fourth = order(4))).await?;

    // The part has no right to delete lines. The reference deletes them, and the log says under which part.
    let may: bool = one(
        &mut operator,
        "SELECT has_table_privilege('part_orders', 'orders.lines', 'DELETE')",
    )
    .await?;
    assert!(!may);
    for (request, statement, expected) in [
        (
            "one-order-three-lines",
            format!("DELETE FROM orders.orders WHERE id = '{}'", order(1)),
            vec![
                line(lines, "a", "delete", 3, 0, 3),
                line(orders, "a", "delete", 1, 0, 1),
            ],
        ),
        (
            "one-order-1001-lines",
            format!("DELETE FROM orders.orders WHERE id = '{}'", order(4)),
            vec![
                line(lines, "a", "delete", 1, 1, 1001),
                line(orders, "a", "delete", 1, 0, 1),
            ],
        ),
        (
            "1001-orders-one-line-each",
            format!(
                "DELETE FROM orders.orders WHERE id BETWEEN '{}' AND '{}'",
                order(1001),
                order(2001)
            ),
            vec![
                line(lines, "a", "delete", 1, 1, 1001),
                line(orders, "a", "delete", 1, 1, 1001),
            ],
        ),
    ] {
        change(&mut login, &part.request(request), &statement).await?;
        assert_eq!(told(&mut operator, request).await?, expected, "{request}");
    }
    let by: Vec<(String, i64)> = sqlx::query_as("SELECT db_role, count(DISTINCT xact) FROM action_log.entries WHERE request_id = 'one-order-three-lines' GROUP BY 1")
        .fetch_all(&mut operator).await?;
    assert_eq!(by, [("part_orders".to_owned(), 1)]);

    // A reference that leaves the tenant out reaches a row of another tenant. The log refuses the whole change.
    let mut migrator = shop.migrator().await?;
    run(&mut migrator, "
        CREATE TABLE orders.notes (id integer PRIMARY KEY, tenant_id uuid NOT NULL, order_id uuid REFERENCES orders.orders (id) ON DELETE CASCADE);
        GRANT SELECT, INSERT ON orders.notes TO part_orders;
        SELECT action_log.track('orders.notes');").await?;
    change(
        &mut login,
        &Cause::of("part_orders", TENANT_B),
        &format!(
            "INSERT INTO orders.notes VALUES (1, '{TENANT_B}', '{}')",
            order(2100)
        ),
    )
    .await?;
    let mut tx = begin(&mut login, &part.request("into-another-tenant")).await?;
    assert_eq!(
        state(
            run(
                &mut tx,
                &format!("DELETE FROM orders.orders WHERE id = '{}'", order(2100))
            )
            .await
        ),
        "AL003"
    );
    tx.rollback().await?;
    assert_eq!(
        one::<i64>(&mut operator, "SELECT count(*) FROM orders.notes").await?,
        1
    );
    assert_eq!(
        one::<i64>(
            &mut operator,
            &format!(
                "SELECT count(*) FROM orders.orders WHERE id = '{}'",
                order(2100)
            )
        )
        .await?,
        1
    );
    Ok(())
}
