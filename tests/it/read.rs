//! Reading a page at a time.

use std::collections::HashSet;

use oxi_audit::{Cursor, Error, MAX_PAGE, Op, Scope, latest, of_record};

use crate::support::{Cause, Shop, TENANT_A, TENANT_B, TestResult, begin, change, run};

fn order(n: u32) -> String {
    format!("c0000000-0000-7000-8000-{n:012}")
}

#[tokio::test]
async fn the_log_of_a_tenant_is_read_by_page() -> TestResult {
    let shop = Shop::open().await?;
    let mut login = shop.login().await?;
    let a = Cause::of("part_orders", TENANT_A);
    // 57 entries of A in three kinds of statements, and some of B between them.
    for n in 1..=7 {
        change(&mut login, &a.request("seed"), &format!("INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('{}', '{TENANT_A}', {n})", order(n))).await?;
        change(&mut login, &Cause::of("part_orders", TENANT_B), &format!("INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('{}', '{TENANT_B}', {n})", order(100 + n))).await?;
    }
    change(&mut login, &a.request("bulk"), &format!("INSERT INTO orders.orders (id, tenant_id, amount_minor) SELECT ('c0000000-0000-7000-8000-' || lpad(g::text, 12, '0'))::uuid, '{TENANT_A}', g FROM generate_series(201, 240) g")).await?;
    for status in ["paid", "sent", "done"] {
        change(
            &mut login,
            &a.request("status").action("orders_move"),
            &format!(
                "UPDATE orders.orders SET status = '{status}' WHERE id IN ('{}', '{}', '{}')",
                order(1),
                order(2),
                order(3)
            ),
        )
        .await?;
    }
    change(
        &mut login,
        &a.request("gone"),
        &format!("DELETE FROM orders.orders WHERE id = '{}'", order(7)),
    )
    .await?;

    let reader = Cause::of("part_journal", TENANT_A);
    let mut tx = begin(&mut login, &reader).await?;
    let mut seen = Vec::new();
    let mut after: Option<Cursor> = None;
    let mut pages = 0;
    loop {
        let page = latest(&mut tx, Scope::Tenant, after, 10).await?;
        pages += 1;
        assert!(page.entries.len() <= 10);
        seen.extend(page.entries);
        // A cursor is a text a client can carry.
        after = match page.next {
            Some(next) => Some(next.to_string().parse()?),
            None => break,
        };
    }
    assert_eq!((seen.len(), pages), (57, 6));
    assert!(seen.iter().all(|entry| entry.tenant_id == Some(TENANT_A)));
    assert!(
        seen.windows(2)
            .all(|pair| (pair[0].at, pair[0].id) > (pair[1].at, pair[1].id)),
        "newest first, each once"
    );
    assert_eq!(
        seen.iter()
            .map(|entry| entry.id)
            .collect::<HashSet<_>>()
            .len(),
        57
    );
    let newest = &seen[0];
    assert_eq!(
        (
            newest.op,
            newest.request_id.as_str(),
            newest.subject.as_str(),
            newest.subject_id.as_deref(),
            newest.row_count
        ),
        (
            Op::Delete,
            "gone",
            "orders.orders",
            Some(order(7).as_str()),
            1
        )
    );
    assert_eq!(
        newest.changed,
        ["amount_minor", "description", "id", "status", "tenant_id"],
        "an empty text is a value too"
    );
    assert_eq!(
        newest.old_values,
        Some(
            serde_json::json!({"amount_minor": 7, "id": order(7), "status": "new", "tenant_id": TENANT_A})
        )
    );
    assert_eq!(
        (
            newest.new_values.clone(),
            newest.struck.len(),
            newest.db_role.as_str()
        ),
        (None, 0, "part_orders")
    );
    // Entries of one statement share the number of their transaction.
    let bulk: HashSet<u64> = seen
        .iter()
        .filter(|entry| entry.request_id == "bulk")
        .map(|entry| entry.transaction)
        .collect();
    assert_eq!(bulk.len(), 1);
    // A page of exactly what is left has no next one.
    assert_eq!(latest(&mut tx, Scope::Tenant, None, 57).await?.next, None);
    assert!(
        latest(&mut tx, Scope::Tenant, None, 56)
            .await?
            .next
            .is_some()
    );

    // The history of one record, without walking the log of the tenant.
    let record = of_record(&mut tx, Scope::Tenant, "orders.orders", &order(2), None, 3).await?;
    assert_eq!(
        record
            .entries
            .iter()
            .map(|entry| (
                entry.op,
                entry.new_values.clone().unwrap_or_default()["status"].clone()
            ))
            .collect::<Vec<_>>(),
        [
            (Op::Update, "done".into()),
            (Op::Update, "sent".into()),
            (Op::Update, "paid".into())
        ]
    );
    let rest = of_record(
        &mut tx,
        Scope::Tenant,
        "orders.orders",
        &order(2),
        record.next,
        3,
    )
    .await?;
    assert_eq!(
        (rest.entries.len(), rest.entries[0].op, rest.next),
        (1, Op::Insert, None)
    );
    assert_eq!(
        of_record(
            &mut tx,
            Scope::Tenant,
            "orders.orders",
            &order(101),
            None,
            3
        )
        .await?
        .entries
        .len(),
        0,
        "a record of another tenant"
    );
    let plan: Vec<String> = sqlx::query_scalar("EXPLAIN SELECT * FROM action_log.entries e WHERE e.subject = 'orders.orders' AND e.subject_id = 'x' ORDER BY e.at DESC LIMIT 3")
        .fetch_all(&mut *tx).await?;
    assert!(
        plan.iter().any(|line| line.contains("entries_by_record")
            || line.contains("_subject_subject_id_at_idx")),
        "{plan:#?}"
    );

    // A page has a size, and nobody reads without the right.
    for asked in [0, MAX_PAGE + 1] {
        assert!(
            matches!(latest(&mut tx, Scope::Tenant, None, asked).await, Err(Error::PageSize { asked: a, max: MAX_PAGE }) if a == asked)
        );
    }
    assert_eq!(
        latest(&mut tx, Scope::Tenant, None, MAX_PAGE)
            .await?
            .entries
            .len(),
        57
    );
    tx.rollback().await?;
    let mut tx = begin(&mut login, &Cause::of("part_orders", TENANT_A)).await?;
    assert!(matches!(
        latest(&mut tx, Scope::Tenant, None, 10).await,
        Err(Error::Database(_))
    ));
    Ok(())
}

#[tokio::test]
async fn any_json_a_column_holds_is_read_back_as_it_is() -> TestResult {
    let shop = Shop::open().await?;
    let mut login = shop.login().await?;
    run(
        &mut shop.migrator().await?,
        "
        CREATE TABLE orders.papers (id integer PRIMARY KEY, tenant_id uuid NOT NULL, body jsonb);
        GRANT SELECT, INSERT, UPDATE ON orders.papers TO part_orders;
        COMMENT ON COLUMN orders.papers.body IS 'log: safe';
        SELECT action_log.track('orders.papers');",
    )
    .await?;
    // Keys that a JSON library of Rust keeps for itself, long numbers, and every kind of value.
    let body = serde_json::json!({
        "$serde_json::private::Number": "12", "$serde_json::private::RawValue": "{\"a\":1}", "$__toml_private_datetime": "x",
        "big": 123456789012345678_u64, "small": -0.000001, "text": "a \"quoted\" word\nand a line", "list": [1, null, true, {"deep": []}], "nothing": null});
    let mut tx = begin(&mut login, &Cause::of("part_orders", TENANT_A)).await?;
    sqlx::query("INSERT INTO orders.papers VALUES (1, $1, $2::jsonb)")
        .bind(TENANT_A)
        .bind(body.to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut tx = begin(&mut login, &Cause::of("part_journal", TENANT_A)).await?;
    let entry = latest(&mut tx, Scope::Tenant, None, 1)
        .await?
        .entries
        .pop()
        .ok_or("no entry")?;
    assert_eq!(
        entry.new_values,
        Some(serde_json::json!({"body": body, "id": 1, "tenant_id": TENANT_A}))
    );
    Ok(())
}
