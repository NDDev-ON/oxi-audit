//! A person taken out: the log keeps a number that leads to nobody, and a value that got in by a wrong mark
//! can be struck.

use oxi_audit::{Error, Refusal};
use sqlx::PgConnection;

use crate::support::{
    Cause, OWNER, Shop, TENANT_A, TestResult, begin, change, entries, one, run, state,
};

const CUSTOMER: &str = "a1000000-0000-7000-8000-000000000001";
/// A word that stands nowhere else.
const WORD: &str = "zyxquovarn";

const CUSTOMERS: &str = "
    CREATE TABLE orders.customers (
        id uuid PRIMARY KEY, tenant_id uuid NOT NULL, name text, phone text, passport text, allergy text, remark text,
        nickname text, city text, loyalty integer);
    ALTER TABLE orders.customers ENABLE ROW LEVEL SECURITY; ALTER TABLE orders.customers FORCE ROW LEVEL SECURITY;
    CREATE POLICY own_tenant ON orders.customers FOR ALL TO part_orders USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
    GRANT SELECT, INSERT, UPDATE, DELETE ON orders.customers TO part_orders;
    COMMENT ON COLUMN orders.customers.name IS 'personal: identity';
    COMMENT ON COLUMN orders.customers.phone IS 'personal: contact';
    COMMENT ON COLUMN orders.customers.passport IS 'personal: document';
    COMMENT ON COLUMN orders.customers.allergy IS 'personal: health';
    COMMENT ON COLUMN orders.customers.remark IS 'What the person told us; personal: free_text';
    COMMENT ON COLUMN orders.customers.loyalty IS 'log: safe';
    SELECT action_log.track('orders.customers');";

/// How many entries hold the word, in any month and in the default partition.
async fn with_the_word(operator: &mut PgConnection) -> TestResult<i64> {
    Ok(one(
        operator,
        &format!("SELECT count(*) FROM action_log.entries e WHERE e::text ILIKE '%{WORD}%'"),
    )
    .await?)
}

#[tokio::test]
async fn a_person_leaves_and_the_log_keeps_a_number() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    run(&mut shop.migrator().await?, CUSTOMERS).await?;
    // The person acts herself, and a clerk acts on her record.
    let herself = format!("person:{CUSTOMER}");
    let by_her = Cause::of("part_orders", TENANT_A).actor(&herself);
    let by_clerk = Cause::of("part_orders", TENANT_A).actor("person:clerk-3");

    // The word goes into every column that holds something of a person, marked or not.
    change(&mut login, &by_her.action("customers_register"), &format!(
        "INSERT INTO orders.customers (id, tenant_id, name, phone, passport, allergy, remark, nickname, loyalty)
         VALUES ('{CUSTOMER}', '{TENANT_A}', 'fixture-name-alpha-{WORD}', 'fixture-phone-05-{WORD}', 'N {WORD}', '{WORD} pollen', 'call me {WORD}', '{WORD}', 1);
         INSERT INTO orders.orders (id, tenant_id, amount_minor, description) VALUES ('c0000000-0000-7000-8000-000000000001', '{TENANT_A}', 900, 'a present for {WORD}')")).await?;
    change(&mut login, &by_clerk.action("customers_correct"), &format!(
        "UPDATE orders.customers SET name = 'fixture-name-beta-{WORD}', phone = 'fixture-phone-06-{WORD}', remark = remark || ', again {WORD}', nickname = upper('{WORD}'), loyalty = 2")).await?;
    assert_eq!(
        with_the_word(&mut operator).await?,
        0,
        "no value of a person ever reached the log"
    );

    // She asks to be taken out: her record goes, and what stays of her elsewhere is emptied.
    change(&mut login, &by_clerk.action("customers_erase"), &format!(
        "DELETE FROM orders.customers WHERE id = '{CUSTOMER}'; UPDATE orders.orders SET description = '' WHERE description LIKE '%{WORD}%'")).await?;
    let left: i64 = one(&mut operator, &format!(
        "SELECT (SELECT count(*) FROM orders.customers c WHERE c::text ILIKE '%{WORD}%') + (SELECT count(*) FROM orders.orders o WHERE o::text ILIKE '%{WORD}%')")).await?;
    assert_eq!(left, 0);
    assert_eq!(with_the_word(&mut operator).await?, 0);

    // What the log still says: that a record with this number was made, changed and removed, by whom, and
    // which of its fields were touched. The number leads to nobody now.
    let hers: Vec<_> = entries(
        &mut operator,
        &format!("subject = 'orders.customers' AND subject_id = '{CUSTOMER}'"),
    )
    .await?
    .into_iter()
    .map(|entry| {
        (
            entry["op"].clone(),
            entry["action"].clone(),
            entry["actor"].clone(),
            entry["changed"].clone(),
            entry["old_values"].clone(),
            entry["new_values"].clone(),
        )
    })
    .collect();
    let null = serde_json::Value::Null;
    assert_eq!(
        hers,
        [
            (
                "insert".into(),
                "customers_register".into(),
                herself.as_str().into(),
                serde_json::json!([
                    "allergy",
                    "id",
                    "loyalty",
                    "name",
                    "nickname",
                    "passport",
                    "phone",
                    "remark",
                    "tenant_id"
                ]),
                null.clone(),
                serde_json::json!({"id": CUSTOMER, "loyalty": 1, "tenant_id": TENANT_A})
            ),
            (
                "update".into(),
                "customers_correct".into(),
                "person:clerk-3".into(),
                serde_json::json!(["loyalty", "name", "nickname", "phone", "remark"]),
                serde_json::json!({"loyalty": 1}),
                serde_json::json!({"loyalty": 2})
            ),
            (
                "delete".into(),
                "customers_erase".into(),
                "person:clerk-3".into(),
                serde_json::json!([
                    "allergy",
                    "id",
                    "loyalty",
                    "name",
                    "nickname",
                    "passport",
                    "phone",
                    "remark",
                    "tenant_id"
                ]),
                serde_json::json!({"id": CUSTOMER, "loyalty": 2, "tenant_id": TENANT_A}),
                null
            ),
        ]
    );
    assert_eq!(
        one::<i64>(
            &mut operator,
            &format!("SELECT count(*) FROM action_log.entries WHERE actor = '{herself}'")
        )
        .await?,
        2
    );
    Ok(())
}

/// What an entry holds beside the values of one column, as one number for all entries of the table.
async fn the_rest(operator: &mut PgConnection, column: &str) -> TestResult<String> {
    Ok(sqlx::query_scalar(
        "SELECT md5(string_agg((to_jsonb(e) - 'old_values' - 'new_values' - 'struck')::text || coalesce((e.old_values - $1)::text, 'none') || coalesce((e.new_values - $1)::text, 'none'),
                               '|' ORDER BY e.at, e.id))
         FROM action_log.entries e WHERE e.subject = 'orders.customers' AND e.op <> 'note'",
    ).bind(column).fetch_one(operator).await?)
}

#[tokio::test]
async fn a_value_that_a_wrong_mark_let_in_is_struck() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut migrator = shop.migrator().await?;
    let mut login = shop.login().await?;
    run(&mut migrator, CUSTOMERS).await?;
    let part = Cause::of("part_orders", TENANT_A);
    // The mistake: somebody thought a city says nothing about a person.
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.customers.city IS 'Where the person lives; log: safe'",
    )
    .await?;
    change(&mut login, &part, &format!(
        "INSERT INTO orders.customers (id, tenant_id, name, city, loyalty) VALUES ('{CUSTOMER}', '{TENANT_A}', 'fixture-name-gamma', '{WORD} street 5', 1);
         INSERT INTO orders.customers (id, tenant_id, name, loyalty) VALUES ('a1000000-0000-7000-8000-000000000002', '{TENANT_A}', 'fixture-name-delta', 7)")).await?;
    change(&mut login, &part, &format!("UPDATE orders.customers SET city = '{WORD} lane 9', loyalty = 2 WHERE id = '{CUSTOMER}'")).await?;
    // The same in a month long past and in the default partition, where a row waits for a month that is not made.
    sqlx::query("SELECT action_log.make_month(action_log.month(now(), -5))")
        .execute(&mut operator)
        .await?;
    for offset in [-5, 14] {
        sqlx::query(
            "INSERT INTO action_log.entries (at, tenant_id, actor, request_id, action, db_role, op, subject, subject_id, changed, old_values, new_values)
             VALUES (action_log.month(now(), $1) + interval '1 day', $2, 'person:7', 'req-0', 'orders_change', 'part_orders', 'update', 'orders.customers', $3,
                     '{city,loyalty}', jsonb_build_object('city', $4 || ' square 1', 'loyalty', 0), jsonb_build_object('city', $4 || ' street 5', 'loyalty', 1))",
        ).bind(offset).bind(TENANT_A).bind(CUSTOMER).bind(WORD).execute(&mut operator).await?;
    }
    assert_eq!(with_the_word(&mut operator).await?, 4);
    let places: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT tableoid::regclass::text FROM action_log.entries e WHERE e::text ILIKE '%{WORD}%' ORDER BY 1"))).fetch_all(&mut operator).await?;
    assert_eq!(
        places.len(),
        3,
        "this month, a month long past and the default partition: {places:?}"
    );
    let rest = the_rest(&mut operator, "city").await?;
    let others: String = one(&mut operator, "SELECT md5(string_agg(e::text, '|' ORDER BY e.at, e.id)) FROM action_log.entries e WHERE e.subject <> 'orders.customers'").await?;

    // While the column still carries the mark, striking is refused: the next change would bring the values back.
    let refused = OWNER
        .strike(&mut migrator, "orders.customers", "city")
        .await;
    match refused {
        Err(Error::Refused {
            refusal: Refusal::NotStruck,
            message,
        }) => assert!(message.contains("still marked \"log: safe\""), "{message}"),
        other => return Err(format!("not refused: {other:?}").into()),
    }
    // A key cannot be struck, and neither can the tenant: both stand in every entry.
    for key in ["id", "tenant_id"] {
        assert!(
            matches!(
                OWNER.strike(&mut migrator, "orders.customers", key).await,
                Err(Error::Refused {
                    refusal: Refusal::NotStruck,
                    ..
                })
            ),
            "{key}"
        );
    }
    // Only the owner of the log strikes, and it says who and why like every write.
    assert_eq!(
        state(
            run(
                &mut migrator,
                "SELECT action_log.strike('orders.customers', 'city')"
            )
            .await
        ),
        "42501"
    );
    let mut tx = begin(
        &mut migrator,
        &Cause {
            role: OWNER.role,
            tenant: None,
            actor: "",
            request: "by-hand",
            action: "repair",
            scope: "",
        },
    )
    .await?;
    assert_eq!(
        state(
            run(
                &mut tx,
                "SELECT action_log.strike('orders.customers', 'remark')"
            )
            .await
        ),
        "AL001"
    );
    tx.rollback().await?;
    assert_eq!(with_the_word(&mut operator).await?, 4);

    // First the mark is repaired, then the old values go.
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.customers.city IS 'Where the person lives; personal: contact'",
    )
    .await?;
    assert_eq!(
        OWNER
            .strike(&mut migrator, "orders.customers", "city")
            .await?,
        4
    );
    assert_eq!(
        with_the_word(&mut operator).await?,
        0,
        "gone from this month, from the old one and from the default partition"
    );
    assert_eq!(
        the_rest(&mut operator, "city").await?,
        rest,
        "everything else in those entries is as before"
    );
    let others_after: String = one(&mut operator, "SELECT md5(string_agg(e::text, '|' ORDER BY e.at, e.id)) FROM action_log.entries e WHERE e.subject <> 'orders.customers'").await?;
    assert_eq!(others_after, others);

    // A struck value is told from one that was never there.
    let seen: Vec<_> = entries(&mut operator, "subject = 'orders.customers' AND op <> 'note' AND at > now() - interval '1 hour' AND at < now()").await?.into_iter()
        .map(|entry| (entry["op"].clone(), entry["changed"].clone(), entry["new_values"].clone(), entry["struck"].clone())).collect();
    let null = serde_json::Value::Null;
    assert_eq!(
        seen,
        [
            (
                "insert".into(),
                serde_json::json!(["city", "id", "loyalty", "name", "tenant_id"]),
                serde_json::json!({"id": CUSTOMER, "loyalty": 1, "tenant_id": TENANT_A}),
                serde_json::json!(["city"])
            ),
            (
                "insert".into(),
                serde_json::json!(["id", "loyalty", "name", "tenant_id"]),
                serde_json::json!({"id": "a1000000-0000-7000-8000-000000000002", "loyalty": 7, "tenant_id": TENANT_A}),
                null
            ),
            (
                "update".into(),
                serde_json::json!(["city", "loyalty"]),
                serde_json::json!({"loyalty": 2}),
                serde_json::json!(["city"])
            ),
        ]
    );

    // The strike left one note: which table, which column, how many entries, by whom. No value.
    let note = entries(
        &mut operator,
        "subject = 'orders.customers' AND op = 'note'",
    )
    .await?
    .pop()
    .ok_or("no note")?;
    assert_eq!(
        note,
        serde_json::json!({
        "id": note["id"], "at": note["at"], "xact": note["xact"], "tenant_id": null, "actor": "system:migration", "request_id": "migration-1",
        "action": "log_install", "db_role": "shop_audit", "op": "note", "subject": "orders.customers", "subject_id": null, "row_count": 4,
        "changed": ["city"], "old_values": null, "new_values": null, "struck": null})
    );

    // Struck once is struck: a second call finds nothing and says so. It works by name, so also for a
    // column that is renamed or a table that is gone.
    assert_eq!(
        OWNER
            .strike(&mut migrator, "orders.customers", "city")
            .await?,
        0
    );
    run(&mut migrator, "COMMENT ON COLUMN orders.customers.loyalty IS 'personal: identity'; DROP TABLE orders.customers").await?;
    assert_eq!(
        OWNER
            .strike(&mut migrator, "orders.customers", "loyalty")
            .await?,
        5
    );
    assert_eq!(one::<i64>(&mut operator, "SELECT count(*) FROM action_log.entries WHERE subject = 'orders.customers' AND (old_values ? 'loyalty' OR new_values ? 'loyalty')").await?, 0);
    Ok(())
}
