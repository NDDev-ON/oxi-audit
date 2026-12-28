//! A change and its entry live or die together, and a change without a cause does not happen.

use oxi_audit::{Refusal, refusal, settings};
use uuid::Uuid;

use crate::support::{
    Cause, Shop, TENANT_A, TENANT_B, TestResult, begin, change, entries, one, run, state,
};

const ORDER: &str = "c0000000-0000-7000-8000-000000000001";

#[tokio::test]
async fn a_change_and_its_entry_commit_together() -> TestResult {
    let shop = Shop::open().await?;
    let mut login = shop.login().await?;
    let mut operator = shop.operator().await?;
    let a = Cause::of("part_orders", TENANT_A);
    let b = Cause::of("part_orders", TENANT_B)
        .actor("person:9")
        .request("req-2");

    change(&mut login, &a, &format!(
        "INSERT INTO orders.orders (id, tenant_id, amount_minor, description) VALUES ('{ORDER}', '{TENANT_A}', 500, 'fixture-name-alpha, fixture-phone-04')"
    )).await?;
    change(&mut login, &a.action("orders_pay"), &format!(
        "UPDATE orders.orders SET status = 'paid', description = 'fixture-name-beta' WHERE id = '{ORDER}'"
    )).await?;
    change(&mut login, &b, &format!(
        "INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('d0000000-0000-7000-8000-000000000001', '{TENANT_B}', 700)"
    )).await?;

    let of_a = entries(
        &mut operator,
        &format!("tenant_id = '{TENANT_A}' AND subject = 'orders.orders'"),
    )
    .await?;
    assert_eq!(of_a.len(), 2);
    let insert = &of_a[0];
    assert_eq!(insert["op"], "insert");
    assert_eq!(insert["actor"], "person:7");
    assert_eq!(insert["request_id"], "req-1");
    assert_eq!(insert["action"], "orders_change");
    assert_eq!(insert["db_role"], "part_orders");
    assert_eq!(insert["subject_id"], ORDER);
    assert_eq!(insert["row_count"], 1);
    assert_eq!(
        insert["changed"],
        serde_json::json!(["amount_minor", "description", "id", "status", "tenant_id"])
    );
    assert_eq!(
        insert["new_values"],
        serde_json::json!({"amount_minor": 500, "id": ORDER, "status": "new", "tenant_id": TENANT_A})
    );
    assert_eq!(insert["old_values"], serde_json::Value::Null);

    let update = &of_a[1];
    assert_eq!(update["op"], "update");
    assert_eq!(update["action"], "orders_pay");
    assert_eq!(
        update["changed"],
        serde_json::json!(["description", "status"])
    );
    assert_eq!(update["old_values"], serde_json::json!({"status": "new"}));
    assert_eq!(update["new_values"], serde_json::json!({"status": "paid"}));
    assert_eq!(
        update["transaction"],
        serde_json::Value::Null,
        "the column is called xact"
    );
    assert_ne!(update["xact"], insert["xact"]);

    let of_b = entries(&mut operator, &format!("tenant_id = '{TENANT_B}'")).await?;
    assert_eq!(of_b.len(), 1);
    assert_eq!(of_b[0]["actor"], "person:9");

    // Nothing of the closed column is anywhere in the log.
    let leaked: i64 = one(
        &mut operator,
        "SELECT count(*) FROM action_log.entries e WHERE e::text ~ '(fixture-name-|fixture-phone-)'",
    )
    .await?;
    assert_eq!(leaked, 0);
    Ok(())
}

#[tokio::test]
async fn what_is_rolled_back_leaves_no_entry() -> TestResult {
    let shop = Shop::open().await?;
    let mut login = shop.login().await?;
    let mut operator = shop.operator().await?;
    let a = Cause::of("part_orders", TENANT_A);
    change(&mut login, &a, &format!("INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('{ORDER}', '{TENANT_A}', 500)")).await?;
    let cancel = format!("UPDATE orders.orders SET status = 'cancelled' WHERE id = '{ORDER}'");

    // ROLLBACK.
    let mut tx = begin(&mut login, &a).await?;
    run(&mut tx, &cancel).await?;
    tx.rollback().await?;

    // ROLLBACK TO a savepoint, and another change after it.
    let mut tx = begin(&mut login, &a).await?;
    run(&mut tx, "SAVEPOINT before").await?;
    run(&mut tx, &cancel).await?;
    run(&mut tx, "ROLLBACK TO before").await?;
    run(
        &mut tx,
        &format!("UPDATE orders.orders SET amount_minor = 501 WHERE id = '{ORDER}'"),
    )
    .await?;
    tx.commit().await?;

    // A failure after the change.
    let mut tx = begin(&mut login, &a).await?;
    run(&mut tx, &cancel).await?;
    assert_eq!(state(run(&mut tx, "SELECT 1 / 0").await), "22012");
    assert!(
        tx.commit().await.is_ok(),
        "COMMIT of a failed transaction is a ROLLBACK"
    );

    // A statement that changes nothing in the row.
    change(
        &mut login,
        &a,
        &format!("UPDATE orders.orders SET status = status WHERE id = '{ORDER}'"),
    )
    .await?;

    let seen = entries(&mut operator, "subject = 'orders.orders'").await?;
    let told: Vec<_> = seen
        .iter()
        .map(|entry| (entry["op"].clone(), entry["new_values"].clone()))
        .collect();
    assert_eq!(
        told,
        vec![
            (
                serde_json::json!("insert"),
                serde_json::json!({"amount_minor": 500, "id": ORDER, "status": "new", "tenant_id": TENANT_A})
            ),
            (
                serde_json::json!("update"),
                serde_json::json!({"amount_minor": 501})
            ),
        ]
    );
    let status: String = one(
        &mut operator,
        &format!("SELECT status FROM orders.orders WHERE id = '{ORDER}'"),
    )
    .await?;
    assert_eq!(status, "new");
    Ok(())
}

#[tokio::test]
async fn a_change_without_its_cause_is_refused() -> TestResult {
    let shop = Shop::open().await?;
    let mut login = shop.login().await?;
    let mut operator = shop.operator().await?;
    let whole = Cause::of("part_orders", TENANT_A);
    change(&mut login, &whole, &format!("INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('{ORDER}', '{TENANT_A}', 500)")).await?;
    let update = "UPDATE orders.orders SET status = 'x'";

    for (missing, cause) in [
        ("app.actor", Cause { actor: "", ..whole }),
        (
            "app.request_id",
            Cause {
                request: "",
                ..whole
            },
        ),
        (
            "app.action",
            Cause {
                action: "",
                ..whole
            },
        ),
        (
            "app.tenant_id",
            Cause {
                tenant: None,
                ..whole
            },
        ),
        (
            "app.tenant_id, app.actor, app.request_id, app.action",
            Cause {
                tenant: None,
                actor: "",
                request: "",
                action: "",
                ..whole
            },
        ),
    ] {
        for statement in [
            update,
            "DELETE FROM orders.orders",
            "UPDATE orders.orders SET status = 'x' WHERE false",
        ] {
            let mut tx = begin(&mut login, &cause).await?;
            let error = run(&mut tx, statement).await.expect_err("refused");
            assert_eq!(
                refusal(&error),
                Some(Refusal::CauseMissing),
                "{missing}: {statement}"
            );
            let said = error
                .as_database_error()
                .map(|database| database.message().to_owned())
                .unwrap_or_default();
            assert!(
                said.ends_with(&format!("does not name: {missing}")),
                "{said}"
            );
        }
        let mut tx = begin(&mut login, &cause).await?;
        let insert = format!(
            "INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('{}', '{TENANT_A}', 1)",
            Uuid::now_v7()
        );
        // Without a tenant the row rule of the table refuses the new row before the log is asked.
        let by = if cause.tenant.is_none() {
            "42501"
        } else {
            "AL001"
        };
        assert_eq!(state(run(&mut tx, &insert).await), by, "{missing}");
    }

    // A setting that an earlier transaction of the connection used is an empty string afterwards, not NULL.
    let leftover: (bool, bool) = sqlx::query_as("SELECT current_setting('app.actor', true) IS NULL, current_setting('app.actor', true) = ''")
        .fetch_one(&mut login).await?;
    assert_eq!(leftover, (false, true));

    // A cause that is too long for an entry: each of the three, by one character. The number stands in
    // the SQL and as a constant of the crate, and this is where the two are held together.
    let limit: i32 = one(&mut operator, "SELECT action_log.cause_limit()").await?;
    assert_eq!(usize::try_from(limit)?, settings::LONGEST);
    let long = "\u{e9}".repeat(settings::LONGEST + 1);
    for (named, cause) in [
        (
            "app.actor",
            Cause {
                actor: &long,
                ..whole
            },
        ),
        (
            "app.request_id",
            Cause {
                request: &long,
                ..whole
            },
        ),
        (
            "app.action",
            Cause {
                action: &long,
                ..whole
            },
        ),
    ] {
        let mut tx = begin(&mut login, &cause).await?;
        let error = run(&mut tx, update).await.expect_err("refused");
        assert_eq!(refusal(&error), Some(Refusal::CauseTooLong), "{named}");
        let said = error
            .as_database_error()
            .map(|database| database.message().to_owned())
            .unwrap_or_default();
        assert!(
            said.ends_with(&format!(
                "longer than {} characters: {named}",
                settings::LONGEST
            )),
            "{said}"
        );
    }
    // Characters are counted, not bytes: 255 letters of two bytes each fit.
    let fits = "\u{e9}".repeat(settings::LONGEST);
    change(
        &mut login,
        &Cause {
            actor: &fits,
            request: &fits,
            action: &fits,
            ..whole
        },
        update,
    )
    .await?;

    // A scope the log does not know.
    let mut tx = begin(
        &mut login,
        &Cause {
            scope: "everything",
            ..whole
        },
    )
    .await?;
    assert_eq!(state(run(&mut tx, update).await), "AL005");
    tx.rollback().await?;

    // The superuser is refused like everybody else.
    assert_eq!(state(run(&mut operator, update).await), "AL001");

    // A transaction that may not write does not reach the log at all.
    let mut tx = begin(&mut login, &whole).await?;
    run(&mut tx, "SET TRANSACTION READ ONLY").await?;
    assert_eq!(state(run(&mut tx, update).await), "25006");
    tx.rollback().await?;

    assert_eq!(
        entries(&mut operator, "subject = 'orders.orders'")
            .await?
            .len(),
        2
    );
    Ok(())
}
