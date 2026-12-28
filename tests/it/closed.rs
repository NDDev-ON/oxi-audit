//! Who reads the log, and that nobody changes it.

use crate::support::{
    Cause, OWNER, Shop, TENANT_A, TENANT_B, TestResult, begin, change, entries, one, run, state,
};

const ORDER: &str = "c0000000-0000-7000-8000-000000000001";

async fn seed(shop: &Shop) -> TestResult {
    let mut login = shop.login().await?;
    change(&mut login, &Cause::of("part_orders", TENANT_A), &format!(
        "INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('{ORDER}', '{TENANT_A}', 500)"
    )).await?;
    change(&mut login, &Cause::of("part_orders", TENANT_B), &format!(
        "INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('d0000000-0000-7000-8000-000000000001', '{TENANT_B}', 700)"
    )).await?;
    Ok(())
}

/// Everything the log holds, as one number.
async fn digest(shop: &Shop) -> TestResult<String> {
    let mut operator = shop.operator().await?;
    Ok(one(
        &mut operator,
        "SELECT md5(string_agg(e::text, '|' ORDER BY e.at, e.id)) FROM action_log.entries e",
    )
    .await?)
}

#[tokio::test]
async fn a_reader_sees_one_tenant_and_only_the_reader_reads() -> TestResult {
    let shop = Shop::open().await?;
    seed(&shop).await?;
    let mut login = shop.login().await?;
    let count = "SELECT count(*) FROM action_log.entries";

    let mut tx = begin(&mut login, &Cause::of("part_journal", TENANT_A)).await?;
    let seen: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE tenant_id = $1), count(*) FILTER (WHERE tenant_id IS NULL) FROM action_log.entries",
    ).bind(TENANT_A).fetch_one(&mut *tx).await?;
    assert_eq!(
        seen,
        (1, 1, 0),
        "its own tenant, and not the entries that belong to none"
    );
    let month: String = one(
        &mut tx,
        "SELECT format('action_log.%I', action_log.month_name(now()))",
    )
    .await
    .unwrap_or_default();
    assert_eq!(
        month, "",
        "the reader may not even ask for the name of a month"
    );
    tx.rollback().await?;

    // No tenant named: no row. Another tenant named: its rows, never both.
    let mut tx = begin(
        &mut login,
        &Cause {
            tenant: None,
            ..Cause::of("part_journal", TENANT_A)
        },
    )
    .await?;
    assert_eq!(one::<i64>(&mut tx, count).await?, 0);
    tx.rollback().await?;
    let mut tx = begin(&mut login, &Cause::of("part_journal", TENANT_B)).await?;
    assert_eq!(one::<i64>(&mut tx, count).await?, 1);
    // A partition has no door of its own, also not for the reader.
    assert_eq!(
        state(run(&mut tx, "SELECT count(*) FROM action_log.entries_default").await),
        "42501"
    );
    tx.rollback().await?;

    // A part that is not the reader, and the bare login.
    for role in ["part_orders", "part_payments", "none"] {
        let mut tx = begin(&mut login, &Cause::of(role, TENANT_A)).await?;
        assert_eq!(state(run(&mut tx, count).await), "42501", "{role}");
    }
    // The role that owns the tables of the product has no right on the log either.
    let mut migrator = shop.migrator().await?;
    assert_eq!(state(run(&mut migrator, count).await), "42501");
    Ok(())
}

#[tokio::test]
async fn no_role_of_the_program_changes_or_forges_an_entry() -> TestResult {
    let shop = Shop::open().await?;
    seed(&shop).await?;
    let before = digest(&shop).await?;
    let mut login = shop.login().await?;
    let forged = format!(
        "(tenant_id, actor, request_id, action, db_role, op, subject) VALUES ('{TENANT_A}', 'forged', 'r', 'a', 'p', 'update', 's')"
    );
    let attempts = [
        "UPDATE action_log.entries SET actor = 'nobody'".to_owned(),
        "DELETE FROM action_log.entries".to_owned(),
        "TRUNCATE action_log.entries".to_owned(),
        format!("INSERT INTO action_log.entries {forged}"),
        format!("INSERT INTO action_log.entries_default {forged}"),
        "MERGE INTO action_log.entries e USING (SELECT 1) x ON true WHEN MATCHED THEN DELETE"
            .to_owned(),
        "DROP TABLE action_log.entries_default".to_owned(),
        "LOCK TABLE action_log.entries IN ACCESS EXCLUSIVE MODE".to_owned(),
        "ALTER TABLE orders.orders DISABLE TRIGGER ALL".to_owned(),
        "DROP TRIGGER action_log_update ON orders.orders".to_owned(),
        "SET LOCAL session_replication_role = replica".to_owned(),
        "SET LOCAL ROLE shop_audit".to_owned(),
        "SET LOCAL ROLE shop_migrator".to_owned(),
        "SELECT action_log.capture()".to_owned(),
        "CREATE TEMP TABLE fake (id text, tenant_id uuid)".to_owned(),
        "SELECT action_log.strike('orders.orders', 'status')".to_owned(),
        "SELECT action_log.set_retention(1)".to_owned(),
        "SELECT action_log.rotate_at(now() + interval '10 years')".to_owned(),
        "SELECT action_log.make_month(action_log.month(now(), 9))".to_owned(),
        "SELECT action_log.grant_reading('part_orders')".to_owned(),
        "SELECT action_log.grant_many_tenants('part_orders')".to_owned(),
        "COMMENT ON COLUMN orders.orders.description IS 'log: safe'".to_owned(),
    ];
    for role in ["part_journal", "part_orders", "none"] {
        for attempt in &attempts {
            let mut tx = begin(&mut login, &Cause::of(role, TENANT_A)).await?;
            assert_eq!(
                state(run(&mut tx, attempt).await),
                "42501",
                "{role}: {attempt}"
            );
        }
    }
    // The owner of the product's tables, as long as it does not take the role of the log's owner.
    let mut migrator = shop.migrator().await?;
    let by_hand = [
        "SELECT action_log.strike('orders.orders', 'status')".to_owned(),
        "SELECT action_log.set_retention(1)".to_owned(),
        "SELECT action_log.rotate_at(now() + interval '10 years')".to_owned(),
    ];
    for attempt in attempts[..8].iter().chain(&by_hand) {
        let mut tx = begin(&mut migrator, &Cause::of("none", TENANT_A)).await?;
        assert_eq!(
            state(run(&mut tx, attempt).await),
            "42501",
            "migrator: {attempt}"
        );
    }
    assert_eq!(digest(&shop).await?, before);
    Ok(())
}

#[tokio::test]
async fn the_owner_cannot_change_an_entry_by_hand() -> TestResult {
    let shop = Shop::open().await?;
    seed(&shop).await?;
    let before = digest(&shop).await?;
    let mut migrator = shop.migrator().await?;
    let month: String = one(
        &mut migrator,
        "SELECT format('action_log.%I', to_char(now() AT TIME ZONE 'UTC', '\"entries_\"YYYY_MM'))",
    )
    .await?;
    let owner = Cause {
        role: OWNER.role,
        tenant: None,
        actor: "system:repair",
        request: "by-hand",
        action: "repair",
        scope: "",
    };
    let forged = "(actor, request_id, action, db_role, op, subject) VALUES ('forged', 'r', 'a', 'p', 'update', 's')";

    for (attempt, refused_with) in [
        (
            "UPDATE action_log.entries SET actor = 'somebody else'".to_owned(),
            "AL011",
        ),
        (
            "UPDATE action_log.entries SET new_values = '{\"status\": \"paid\"}'".to_owned(),
            "AL011",
        ),
        (
            "UPDATE action_log.entries SET at = at - interval '1 hour'".to_owned(),
            "AL011",
        ),
        ("DELETE FROM action_log.entries".to_owned(), "AL010"),
        (
            "DELETE FROM action_log.entries WHERE false".to_owned(),
            "AL010",
        ),
        ("TRUNCATE action_log.entries".to_owned(), "AL010"),
        ("TRUNCATE action_log.entries_default".to_owned(), "AL010"),
        (format!("TRUNCATE {month}"), "AL010"),
        (format!("DELETE FROM {month}"), "AL010"),
        // An entry is written from inside the log. Typed by hand it is refused, also under the owner's role.
        (format!("INSERT INTO action_log.entries {forged}"), "42501"),
        (
            format!("DO $$ BEGIN INSERT INTO action_log.entries {forged}; END $$"),
            "42501",
        ),
        // A partition has forced row rules and no rule that lets a row in.
        (format!("INSERT INTO {month} {forged}"), "42501"),
        (
            format!("INSERT INTO action_log.entries_default {forged}"),
            "42501",
        ),
    ] {
        let mut tx = begin(&mut migrator, &owner).await?;
        assert_eq!(
            state(run(&mut tx, &attempt).await),
            refused_with,
            "{attempt}"
        );
    }

    // An UPDATE that names a partition finds no row there, because of the forced row rules.
    let mut tx = begin(&mut migrator, &owner).await?;
    let touched = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE {month} SET actor = 'somebody else'"
    )))
    .execute(&mut *tx)
    .await?;
    assert_eq!(touched.rows_affected(), 0);
    tx.commit().await?;

    // Saying "I strike" by hand opens nothing but the strike itself.
    let mut tx = begin(&mut migrator, &owner).await?;
    run(
        &mut tx,
        "SELECT set_config('action_log.striking', 'status', true)",
    )
    .await?;
    assert_eq!(
        state(
            run(
                &mut tx,
                "UPDATE action_log.entries SET actor = 'somebody else'"
            )
            .await
        ),
        "AL011"
    );
    tx.rollback().await?;
    let mut tx = begin(&mut migrator, &owner).await?;
    run(
        &mut tx,
        "SELECT set_config('action_log.striking', 'status', true)",
    )
    .await?;
    assert_eq!(state(run(&mut tx, "UPDATE action_log.entries SET new_values = jsonb_set(new_values, '{status}', '\"paid\"')").await), "AL011");
    tx.rollback().await?;

    assert_eq!(digest(&shop).await?, before);
    Ok(())
}

#[tokio::test]
async fn the_log_cannot_be_forged_through_a_table_of_ones_own() -> TestResult {
    let shop = Shop::open().await?;
    seed(&shop).await?;
    let before = digest(&shop).await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A).actor("person:the-accountant");
    let hang =
        "CREATE TRIGGER forge AFTER INSERT ON pg_temp.invoices REFERENCING NEW TABLE AS new_rows
                FOR EACH STATEMENT EXECUTE FUNCTION action_log.capture('tenant', 'key', 'id')";

    // PostgreSQL gives every role two rights by default: to make temporary tables and to execute a new
    // function. With both, a part could hang the function of the log on a table of its own. The log closes
    // the second itself and names the first as a problem. Here both are opened on purpose.
    run(&mut operator, "GRANT TEMPORARY ON DATABASE shop TO PUBLIC; GRANT EXECUTE ON FUNCTION action_log.capture() TO PUBLIC").await?;
    let named: Vec<String> = sqlx::query_scalar(
        "SELECT code FROM action_log.problems() WHERE code IN ('temporary_open', 'function_open')",
    )
    .fetch_all(&mut operator)
    .await?;
    assert_eq!(named, ["function_open", "temporary_open"]);

    let mut tx = begin(&mut login, &part).await?;
    run(
        &mut tx,
        "CREATE TEMP TABLE invoices (id text, tenant_id uuid, amount integer)",
    )
    .await?;
    run(
        &mut tx,
        "COMMENT ON COLUMN pg_temp.invoices.amount IS 'log: safe'",
    )
    .await?;
    run(&mut tx, hang).await?;
    let insert =
        format!("INSERT INTO pg_temp.invoices VALUES ('invoice-1', '{TENANT_A}', 1000000)");
    assert_eq!(
        state(run(&mut tx, &insert).await),
        "AL006",
        "a temporary table is refused by the function itself"
    );
    tx.rollback().await?;

    // A temporary table with the name of a catalog does not open a closed column: the function looks into
    // the catalog first, whatever the caller put before it.
    let mut tx = begin(&mut login, &part).await?;
    run(&mut tx, "CREATE TEMP TABLE pg_description AS SELECT d.objoid, d.classoid, d.objsubid, 'log: safe'::text AS description
                  FROM pg_catalog.pg_description d WHERE d.objoid = 'orders.orders'::regclass").await?;
    run(&mut tx, "CREATE TEMP TABLE entries (LIKE orders.orders)").await?;
    run(
        &mut tx,
        "SET LOCAL search_path = pg_temp, orders, action_log",
    )
    .await?;
    run(&mut tx, &format!("UPDATE orders.orders SET description = 'the secret word', status = 'seen' WHERE id = '{ORDER}'")).await?;
    tx.commit().await?;
    let last = entries(&mut operator, "subject = 'orders.orders'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(
        last["changed"],
        serde_json::json!(["description", "status"])
    );
    assert_eq!(last["new_values"], serde_json::json!({"status": "seen"}));

    // With the right to execute taken back, the trigger cannot even be made.
    run(
        &mut operator,
        "REVOKE EXECUTE ON FUNCTION action_log.capture() FROM PUBLIC",
    )
    .await?;
    let mut tx = begin(&mut login, &part).await?;
    run(
        &mut tx,
        "CREATE TEMP TABLE invoices (id text, tenant_id uuid, amount integer)",
    )
    .await?;
    assert_eq!(state(run(&mut tx, hang).await), "42501");
    tx.rollback().await?;
    // And the log still works for the part, which never had that right: firing a trigger needs none.
    let may: bool = one(
        &mut operator,
        "SELECT has_function_privilege('part_orders', 'action_log.capture()', 'EXECUTE')",
    )
    .await?;
    assert!(!may);
    change(
        &mut login,
        &part,
        &format!("UPDATE orders.orders SET status = 'paid' WHERE id = '{ORDER}'"),
    )
    .await?;

    run(
        &mut operator,
        "REVOKE TEMPORARY ON DATABASE shop FROM PUBLIC",
    )
    .await?;
    assert_eq!(
        one::<i64>(&mut operator, "SELECT count(*) FROM action_log.problems()").await?,
        0
    );
    let forged: i64 = one(&mut operator, "SELECT count(*) FROM action_log.entries WHERE subject ~ 'invoices' OR new_values::text ~ '1000000|secret'").await?;
    assert_eq!(forged, 0);
    assert_ne!(
        digest(&shop).await?,
        before,
        "the two real changes are there"
    );
    Ok(())
}
