//! Which column shows its values: the one whose comment says so, and no other.

use crate::support::{Cause, Shop, TENANT_A, TestResult, begin, change, entries, one, run, state};

const PERSON: &str = "e0000000-0000-7000-8000-000000000001";

async fn last(conn: &mut sqlx::PgConnection) -> TestResult<serde_json::Value> {
    Ok(entries(conn, "subject = 'orders.people'")
        .await?
        .pop()
        .ok_or("no entry")?)
}

#[tokio::test]
async fn a_column_is_closed_until_its_comment_opens_it() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A);
    run(&mut migrator, "
        CREATE TABLE orders.people (id uuid PRIMARY KEY, tenant_id uuid NOT NULL, level integer, phone text);
        ALTER TABLE orders.people ENABLE ROW LEVEL SECURITY; ALTER TABLE orders.people FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.people FOR ALL TO part_orders USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.people TO part_orders;
        SELECT action_log.track('orders.people');
        COMMENT ON COLUMN orders.people.level IS 'log: safe';
        COMMENT ON COLUMN orders.people.phone IS 'personal: contact';").await?;

    change(
        &mut login,
        &part,
        &format!(
            "INSERT INTO orders.people VALUES ('{PERSON}', '{TENANT_A}', 1, 'fixture-phone-01')"
        ),
    )
    .await?;
    change(
        &mut login,
        &part,
        "UPDATE orders.people SET level = 2, phone = 'fixture-phone-02'",
    )
    .await?;
    let entry = last(&mut operator).await?;
    assert_eq!(entry["changed"], serde_json::json!(["level", "phone"]));
    assert_eq!(entry["old_values"], serde_json::json!({"level": 1}));
    assert_eq!(entry["new_values"], serde_json::json!({"level": 2}));

    // A new column that nobody marked: its name, never its value. Nothing of the trigger had to change.
    run(
        &mut migrator,
        "ALTER TABLE orders.people ADD COLUMN relative_phone text",
    )
    .await?;
    change(
        &mut login,
        &part,
        "UPDATE orders.people SET relative_phone = 'fixture-phone-03'",
    )
    .await?;
    let entry = last(&mut operator).await?;
    assert_eq!(entry["changed"], serde_json::json!(["relative_phone"]));
    assert_eq!(entry["old_values"], serde_json::Value::Null);
    assert_eq!(entry["new_values"], serde_json::Value::Null);

    // Marked later: shown from then on.
    run(&mut migrator, "ALTER TABLE orders.people ADD COLUMN visits integer; COMMENT ON COLUMN orders.people.visits IS 'How often the person came; log: safe'").await?;
    change(&mut login, &part, "UPDATE orders.people SET visits = 5").await?;
    assert_eq!(
        last(&mut operator).await?["new_values"],
        serde_json::json!({"visits": 5})
    );

    // The words have to stand as a part of their own.
    for comment in [
        "log: safe?",
        "not log: safely",
        "log:safe",
        "Log: Safe",
        "catalog: safe",
        "log: safe, really",
    ] {
        run(
            &mut migrator,
            &format!("COMMENT ON COLUMN orders.people.relative_phone IS '{comment}'"),
        )
        .await?;
        change(
            &mut login,
            &part,
            "UPDATE orders.people SET relative_phone = relative_phone || '0'",
        )
        .await?;
        assert_eq!(
            last(&mut operator).await?["new_values"],
            serde_json::Value::Null,
            "{comment}"
        );
    }
    // With a personal mark beside it the column stays closed, and the check names it.
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.people.relative_phone IS 'personal: contact; log: safe'",
    )
    .await?;
    change(
        &mut login,
        &part,
        "UPDATE orders.people SET relative_phone = relative_phone || '0'",
    )
    .await?;
    assert_eq!(
        last(&mut operator).await?["new_values"],
        serde_json::Value::Null
    );
    let named: Vec<(String, String)> =
        sqlx::query_as("SELECT code, subject FROM action_log.problems()")
            .fetch_all(&mut migrator)
            .await?;
    assert_eq!(
        named,
        [("both_marks".to_owned(), "orders.people".to_owned())]
    );
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.people.relative_phone IS 'personal: contact'",
    )
    .await?;

    // A safe column is dropped and another one takes its name: the mark went with the column.
    run(&mut migrator, "ALTER TABLE orders.people DROP COLUMN level; ALTER TABLE orders.people ADD COLUMN level text").await?;
    change(
        &mut login,
        &part,
        "UPDATE orders.people SET level = 'diagnosis: F32'",
    )
    .await?;
    let entry = last(&mut operator).await?;
    assert_eq!(entry["changed"], serde_json::json!(["level"]));
    assert_eq!(entry["new_values"], serde_json::Value::Null);

    // A rename keeps the mark, a rewritten comment drops it.
    run(
        &mut migrator,
        "ALTER TABLE orders.people RENAME COLUMN visits TO visits_count",
    )
    .await?;
    change(
        &mut login,
        &part,
        "UPDATE orders.people SET visits_count = 6",
    )
    .await?;
    assert_eq!(
        last(&mut operator).await?["new_values"],
        serde_json::json!({"visits_count": 6})
    );
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.people.visits_count IS 'How often the person came'",
    )
    .await?;
    change(
        &mut login,
        &part,
        "UPDATE orders.people SET visits_count = 7",
    )
    .await?;
    assert_eq!(
        last(&mut operator).await?["new_values"],
        serde_json::Value::Null
    );

    // A part cannot open a column itself.
    let mut tx = begin(&mut login, &part).await?;
    assert_eq!(
        state(
            run(
                &mut tx,
                "COMMENT ON COLUMN orders.people.phone IS 'log: safe'"
            )
            .await
        ),
        "42501"
    );
    tx.rollback().await?;

    // A deletion names the columns that held something, and shows the open ones.
    change(&mut login, &part, "DELETE FROM orders.people").await?;
    let entry = last(&mut operator).await?;
    assert_eq!(entry["op"], "delete");
    assert_eq!(
        entry["changed"],
        serde_json::json!([
            "id",
            "level",
            "phone",
            "relative_phone",
            "tenant_id",
            "visits_count"
        ])
    );
    assert_eq!(
        entry["old_values"],
        serde_json::json!({"id": PERSON, "tenant_id": TENANT_A})
    );

    let leaked: i64 = one(
        &mut operator,
        "SELECT count(*) FROM action_log.entries e WHERE e::text ~ '(fixture-phone-|diagnosis)'",
    )
    .await?;
    assert_eq!(leaked, 0);
    Ok(())
}
