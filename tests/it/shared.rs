//! Tables that belong to no tenant, the two scopes of reading, and notes.

use oxi_audit::{Error, Grant, Note, Refusal, Scope, latest, note};

use crate::support::{
    Cause, OWNER, Shop, TENANT_A, TENANT_B, TestResult, begin, change, entries, line, run, state,
    told,
};

const CURRENCIES: &str = "
    CREATE TABLE orders.currencies (code text PRIMARY KEY, name text, rate numeric NOT NULL DEFAULT 1);
    GRANT SELECT, INSERT, UPDATE, DELETE ON orders.currencies TO part_orders;
    COMMENT ON COLUMN orders.currencies.rate IS 'log: safe';
    SELECT action_log.track('orders.currencies', tenant => false);";

#[tokio::test]
async fn a_table_without_a_tenant_is_logged_without_one() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut migrator = shop.migrator().await?;
    let mut login = shop.login().await?;
    run(&mut migrator, CURRENCIES).await?;
    // Nobody is asked for a tenant, and a tenant that is named does not get the entry.
    let nobody = Cause {
        tenant: None,
        ..Cause::of("part_orders", TENANT_A)
    }
    .action("currencies_set");
    change(
        &mut login,
        &nobody.request("no-tenant"),
        "INSERT INTO orders.currencies VALUES ('EUR', 'Euro', 1), ('XTS', 'Test Currency', 0.0018)",
    )
    .await?;
    change(&mut login, &Cause::of("part_orders", TENANT_A).request("tenant-named"), "UPDATE orders.currencies SET rate = 0.0019, name = 'Updated Test Currency' WHERE code = 'XTS'").await?;
    let update = entries(&mut operator, "request_id = 'tenant-named'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(
        (
            update["tenant_id"].clone(),
            update["subject_id"].clone(),
            update["changed"].clone(),
            update["old_values"].clone(),
            update["new_values"].clone()
        ),
        (
            serde_json::Value::Null,
            "XTS".into(),
            serde_json::json!(["name", "rate"]),
            serde_json::json!({"rate": 0.0018}),
            serde_json::json!({"rate": 0.0019})
        )
    );
    assert_eq!(
        told(&mut operator, "no-tenant").await?,
        [line("orders.currencies", "-", "insert", 2, 0, 2)]
    );

    // Who, by which request and doing what is asked as everywhere.
    for (missing, cause) in [
        (
            "app.actor",
            Cause {
                actor: "",
                ..nobody
            },
        ),
        (
            "app.request_id",
            Cause {
                request: "",
                ..nobody
            },
        ),
        (
            "app.action",
            Cause {
                action: "",
                ..nobody
            },
        ),
    ] {
        let mut tx = begin(&mut login, &cause).await?;
        let error = run(&mut tx, "DELETE FROM orders.currencies")
            .await
            .expect_err("refused");
        let said = error
            .as_database_error()
            .map(|database| database.message().to_owned())
            .unwrap_or_default();
        assert!(
            said.ends_with(&format!("does not name: {missing}")),
            "{said}"
        );
    }
    // More than a thousand rows give one summary, and TRUNCATE is refused.
    change(
        &mut login,
        &nobody.request("many"),
        "INSERT INTO orders.currencies (code) SELECT 'bulk-' || g FROM generate_series(1, 1001) g",
    )
    .await?;
    change(
        &mut login,
        &nobody.request("many"),
        "DELETE FROM orders.currencies WHERE code LIKE 'bulk-%'",
    )
    .await?;
    assert_eq!(
        told(&mut operator, "many").await?,
        [
            line("orders.currencies", "-", "delete", 1, 1, 1001),
            line("orders.currencies", "-", "insert", 1, 1, 1001)
        ]
    );
    let mut tx = begin(&mut migrator, &Cause::many("none")).await?;
    assert_eq!(
        state(run(&mut tx, "TRUNCATE orders.currencies").await),
        "AL002"
    );
    tx.rollback().await?;

    // Reading has two scopes. The reader of a tenant never sees these entries; a role that was given the
    // scope "shared" sees them and nothing of a tenant.
    change(&mut login, &Cause::of("part_orders", TENANT_A), &format!("INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('c0000000-0000-7000-8000-000000000001', '{TENANT_A}', 5)")).await?;
    let journal = Cause::of("part_journal", TENANT_A);
    let mut tx = begin(&mut login, &journal).await?;
    assert_eq!(
        latest(&mut tx, Scope::Shared, None, 50)
            .await?
            .entries
            .len(),
        0
    );
    assert_eq!(
        latest(&mut tx, Scope::Tenant, None, 50)
            .await?
            .entries
            .len(),
        1
    );
    tx.rollback().await?;
    OWNER
        .grant(
            &mut migrator,
            &[Grant::Reading("part_payments", Scope::Shared)],
        )
        .await?;
    let mut tx = begin(&mut login, &Cause::of("part_payments", TENANT_A)).await?;
    assert_eq!(
        latest(&mut tx, Scope::Tenant, None, 50)
            .await?
            .entries
            .len(),
        0
    );
    let shared = latest(&mut tx, Scope::Shared, None, 50).await?.entries;
    tx.rollback().await?;
    assert!(shared.iter().all(|entry| entry.tenant_id.is_none()));
    let subjects: Vec<_> = shared
        .iter()
        .rev()
        .map(|entry| (entry.subject.as_str(), entry.actor.as_str()))
        .collect();
    // The oldest is the log's own: who set the term.
    assert_eq!(subjects[0], ("action_log.settings", "system:migration"));
    assert_eq!(
        subjects
            .iter()
            .filter(|(subject, _)| *subject == "orders.currencies")
            .count(),
        5
    );
    // One role may hold both scopes.
    OWNER
        .grant(
            &mut migrator,
            &[
                Grant::Reading("part_journal", Scope::Shared),
                Grant::Reading("part_journal", Scope::Shared),
            ],
        )
        .await?;
    let mut tx = begin(&mut login, &journal).await?;
    assert_eq!(
        latest(&mut tx, Scope::Shared, None, 50)
            .await?
            .entries
            .len(),
        shared.len()
    );
    assert_eq!(
        latest(&mut tx, Scope::Tenant, None, 50)
            .await?
            .entries
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn a_note_says_what_changed_no_row() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut migrator = shop.migrator().await?;
    let mut login = shop.login().await?;
    let order = "c0000000-0000-7000-8000-000000000001";
    let part = Cause::of("part_orders", TENANT_A);

    // Somebody opened a record, somebody exported a list.
    let mut tx = begin(&mut login, &part.action("orders_open")).await?;
    let opened = note(
        &mut tx,
        &Note {
            subject: "orders.orders",
            key: Some(order),
            row_count: 1,
            names: &[],
        },
    )
    .await?;
    tx.commit().await?;
    let mut tx = begin(&mut login, &part.action("orders_export")).await?;
    note(
        &mut tx,
        &Note {
            subject: "orders.orders",
            key: None,
            row_count: 250,
            names: &["status", "amount_minor", "format:csv"],
        },
    )
    .await?;
    tx.commit().await?;
    let seen: Vec<_> = entries(&mut operator, "op = 'note' AND subject = 'orders.orders'")
        .await?
        .into_iter()
        .map(|entry| {
            (
                entry["id"].clone(),
                entry["tenant_id"].clone(),
                entry["actor"].clone(),
                entry["action"].clone(),
                entry["db_role"].clone(),
                entry["subject_id"].clone(),
                entry["row_count"].clone(),
                entry["changed"].clone(),
            )
        })
        .collect();
    let null = serde_json::Value::Null;
    assert_eq!(
        seen,
        [
            (
                opened.to_string().into(),
                TENANT_A.to_string().into(),
                "person:7".into(),
                "orders_open".into(),
                "part_orders".into(),
                order.into(),
                1.into(),
                null.clone()
            ),
            (
                seen[1].0.clone(),
                TENANT_A.to_string().into(),
                "person:7".into(),
                "orders_export".into(),
                "part_orders".into(),
                null,
                250.into(),
                serde_json::json!(["status", "amount_minor", "format:csv"])
            ),
        ]
    );
    // A note dies with its transaction like every entry.
    let mut tx = begin(&mut login, &part.request("rolled-back")).await?;
    note(
        &mut tx,
        &Note {
            subject: "orders.orders",
            key: None,
            row_count: 1,
            names: &[],
        },
    )
    .await?;
    tx.rollback().await?;
    assert_eq!(
        entries(&mut operator, "request_id = 'rolled-back'")
            .await?
            .len(),
        0
    );

    // A note has no place for a sentence.
    let long = "x".repeat(128);
    let many: Vec<&str> = std::iter::repeat_n("name", 65).collect();
    for wrong in [
        Note {
            subject: "fixture-invalid subject with spaces",
            key: None,
            row_count: 1,
            names: &[],
        },
        Note {
            subject: "",
            key: None,
            row_count: 1,
            names: &[],
        },
        Note {
            subject: &long,
            key: None,
            row_count: 1,
            names: &[],
        },
        Note {
            subject: "orders.orders",
            key: Some("fixture-invalid key with spaces"),
            row_count: 1,
            names: &[],
        },
        Note {
            subject: "orders.orders",
            key: Some(""),
            row_count: 1,
            names: &[],
        },
        Note {
            subject: "orders.orders",
            key: None,
            row_count: -1,
            names: &[],
        },
        Note {
            subject: "orders.orders",
            key: None,
            row_count: 1,
            names: &["status", "she asked twice"],
        },
        Note {
            subject: "orders.orders",
            key: None,
            row_count: 1,
            names: &many,
        },
    ] {
        let mut tx = begin(&mut login, &part.request("malformed")).await?;
        assert!(
            matches!(
                note(&mut tx, &wrong).await,
                Err(Error::Refused {
                    refusal: Refusal::NoteMalformed,
                    ..
                })
            ),
            "{wrong:?}"
        );
    }
    // It needs the cause, tenant included, and the right.
    let mut tx = begin(
        &mut login,
        &Cause {
            tenant: None,
            ..part
        }
        .request("malformed"),
    )
    .await?;
    assert!(matches!(
        note(
            &mut tx,
            &Note {
                subject: "orders.orders",
                key: None,
                row_count: 1,
                names: &[]
            }
        )
        .await,
        Err(Error::Refused {
            refusal: Refusal::CauseMissing,
            ..
        })
    ));
    tx.rollback().await?;
    let mut tx = begin(
        &mut login,
        &Cause::of("part_payments", TENANT_A).request("malformed"),
    )
    .await?;
    assert_eq!(
        state(run(&mut tx, "SELECT action_log.note('payments.payments')").await),
        "42501"
    );
    tx.rollback().await?;
    assert_eq!(
        entries(&mut operator, "request_id = 'malformed'")
            .await?
            .len(),
        0
    );

    // Work over many tenants may leave a note that belongs to none.
    OWNER
        .grant(&mut migrator, &[Grant::Notes("shop_sys")])
        .await?;
    let mut sys = shop.sys().await?;
    let mut tx = begin(&mut sys, &Cause::many("none").request("nightly-export")).await?;
    note(
        &mut tx,
        &Note {
            subject: "orders.orders",
            key: None,
            row_count: 9000,
            names: &[],
        },
    )
    .await?;
    tx.commit().await?;
    let nightly = entries(&mut operator, "request_id = 'nightly-export'")
        .await?
        .pop()
        .ok_or("no note")?;
    assert_eq!(
        (nightly["tenant_id"].clone(), nightly["db_role"].clone()),
        (serde_json::Value::Null, "shop_sys".into())
    );
    // A reader of another tenant sees none of the notes.
    let mut tx = begin(&mut login, &Cause::of("part_journal", TENANT_B)).await?;
    assert_eq!(
        latest(&mut tx, Scope::Tenant, None, 50)
            .await?
            .entries
            .len(),
        0
    );
    Ok(())
}
