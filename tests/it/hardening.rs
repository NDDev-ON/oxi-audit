//! Regression tests for transaction safety and disclosure boundaries.

use std::num::NonZeroU16;
use std::time::Duration;

use oxi_audit::{Grant, Op, Refusal, Scope, latest, problems, refusal, rotate};
use sqlx::{Connection as _, PgConnection};

use crate::support::{
    Cause, NIGHT, OWNER, Shop, Start, TENANT_A, TENANT_B, TERM, TestResult, begin, change, entries,
    month, one, run,
};

#[tokio::test]
async fn mark_personal_wins_over_log_safe_with_varied_separators() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A);

    run(
        &mut migrator,
        "CREATE TABLE orders.mark_edges (
            id uuid PRIMARY KEY,
            tenant_id uuid NOT NULL,
            c_nospace text,
            c_twospace text,
            c_newline text,
            c_trailing text,
            c_valid text
        );
        ALTER TABLE orders.mark_edges ENABLE ROW LEVEL SECURITY;
        ALTER TABLE orders.mark_edges FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.mark_edges FOR ALL TO part_orders
            USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.mark_edges TO part_orders;
        SELECT action_log.track('orders.mark_edges');
        COMMENT ON COLUMN orders.mark_edges.c_nospace IS 'log: safe;personal: contact';
        COMMENT ON COLUMN orders.mark_edges.c_twospace IS 'log: safe;  personal: contact';
        COMMENT ON COLUMN orders.mark_edges.c_newline IS E'log: safe;\npersonal: contact';
        COMMENT ON COLUMN orders.mark_edges.c_trailing IS 'log: safe;extra';
        COMMENT ON COLUMN orders.mark_edges.c_valid IS 'Safe field; log: safe';",
    )
    .await?;

    let id = "e1000000-0000-7000-8000-000000000001";
    change(
        &mut login,
        &part.request("h1-ins"),
        &format!(
            "INSERT INTO orders.mark_edges (id, tenant_id, c_nospace, c_twospace, c_newline, c_trailing, c_valid)
             VALUES ('{id}', '{TENANT_A}', 'secret-nospace', 'secret-twospace', 'secret-newline', 'secret-trailing', 'open-ok')"
        ),
    )
    .await?;
    change(
        &mut login,
        &part.request("h1-upd"),
        "UPDATE orders.mark_edges
         SET c_nospace = 'secret-nospace-2', c_twospace = 'secret-twospace-2',
             c_newline = 'secret-newline-2', c_trailing = 'secret-trailing-2', c_valid = 'open-ok-2'",
    )
    .await?;

    let leaked: i64 = one(
        &mut operator,
        "SELECT count(*) FROM action_log.entries e WHERE e::text ~ 'secret-(nospace|twospace|newline|trailing)'",
    )
    .await?;
    assert_eq!(
        leaked, 0,
        "no personal or malformed-separator value may enter the log"
    );

    let last = entries(&mut operator, "request_id = 'h1-upd'")
        .await?
        .pop()
        .ok_or("no update entry")?;
    assert_eq!(
        last["new_values"],
        serde_json::json!({"c_valid": "open-ok-2"})
    );
    assert_eq!(
        last["old_values"],
        serde_json::json!({"c_valid": "open-ok"})
    );
    Ok(())
}

#[tokio::test]
async fn personal_mark_added_to_key_column_after_track_blocks_writes_without_leaking() -> TestResult
{
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A);

    run(
        &mut migrator,
        "CREATE TABLE orders.keyed_contacts (
            id uuid PRIMARY KEY,
            tenant_id uuid NOT NULL,
            contact text NOT NULL,
            status text NOT NULL DEFAULT 'new'
        );
        ALTER TABLE orders.keyed_contacts ENABLE ROW LEVEL SECURITY;
        ALTER TABLE orders.keyed_contacts FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.keyed_contacts FOR ALL TO part_orders
            USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.keyed_contacts TO part_orders;
        COMMENT ON COLUMN orders.keyed_contacts.status IS 'log: safe';
        SELECT action_log.track('orders.keyed_contacts', key => '{contact}');",
    )
    .await?;

    let first_id = "e2000000-0000-7000-8000-000000000001";
    change(
        &mut login,
        &part.request("h2-before"),
        &format!(
            "INSERT INTO orders.keyed_contacts (id, tenant_id, contact)
             VALUES ('{first_id}', '{TENANT_A}', 'legacy-key-val')"
        ),
    )
    .await?;

    // Column is marked personal after track().
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.keyed_contacts.contact IS 'personal: contact'",
    )
    .await?;

    let second_id = "e2000000-0000-7000-8000-000000000002";
    for stmt in [
        format!(
            "INSERT INTO orders.keyed_contacts (id, tenant_id, contact) VALUES ('{second_id}', '{TENANT_A}', 'blocked-contact-val')"
        ),
        format!("UPDATE orders.keyed_contacts SET status = 'active' WHERE id = '{first_id}'"),
        format!("DELETE FROM orders.keyed_contacts WHERE id = '{first_id}'"),
    ] {
        let mut tx = begin(&mut login, &part.request("h2-blocked")).await?;
        let err = run(&mut tx, &stmt).await.err().ok_or("expected refusal")?;
        assert_eq!(refusal(&err), Some(Refusal::NotTrackable), "{stmt}: {err}");
        tx.rollback().await?;
    }

    let leaked: i64 = one(
        &mut operator,
        "SELECT count(*) FROM action_log.entries e WHERE e::text LIKE '%blocked-contact-val%'",
    )
    .await?;
    assert_eq!(
        leaked, 0,
        "blocked personal key value must never reach the log"
    );

    // Re-tracking restores writes. A strike can remove the former key from old_values
    // and new_values, but the historical subject_id stays sealed.
    run(
        &mut migrator,
        "SELECT action_log.track('orders.keyed_contacts')",
    )
    .await?;
    change(
        &mut login,
        &part.request("h2-after"),
        &format!(
            "INSERT INTO orders.keyed_contacts (id, tenant_id, contact)
             VALUES ('{second_id}', '{TENANT_A}', 'post-retrack-secret')"
        ),
    )
    .await?;
    let leaks =
        "SELECT count(*) FROM action_log.entries e WHERE e::text LIKE '%post-retrack-secret%'";
    assert_eq!(one::<i64>(&mut operator, leaks).await?, 0);
    let before = entries(&mut operator, "request_id = 'h2-before'").await?;
    assert_eq!(before.len(), 1);
    let mut expected = before[0].clone();
    assert_eq!(expected["new_values"]["contact"], "legacy-key-val");
    assert_eq!(
        OWNER
            .strike(&mut migrator, "orders.keyed_contacts", "contact")
            .await?,
        1
    );

    let after = entries(&mut operator, "request_id = 'h2-before'").await?;
    assert_eq!(after.len(), 1);
    let historical = &after[0];
    assert!(historical["old_values"].get("contact").is_none());
    assert!(historical["new_values"].get("contact").is_none());
    assert_eq!(historical["struck"], serde_json::json!(["contact"]));
    assert_eq!(historical["subject_id"], "legacy-key-val");

    // Compare the entire entry, including every sealed field.
    expected["new_values"]
        .as_object_mut()
        .ok_or("missing historical values")?
        .remove("contact");
    expected["struck"] = serde_json::json!(["contact"]);
    assert_eq!(historical, &expected);
    assert_eq!(one::<i64>(&mut operator, leaks).await?, 0);
    Ok(())
}

#[tokio::test]
async fn personal_key_refuses_writes_on_both_sides_of_the_summary_limit() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    run(&mut migrator, Shop::ITEMS).await?;
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.items.id IS 'personal: identity'",
    )
    .await?;

    // The maintenance role can reach both tenants through RLS. Without many-tenants
    // scope the trigger must still report a foreign tenant before the personal key.
    let mut sys = shop.sys().await?;
    let cause = Cause::of("none", TENANT_A).request("bulk-key");
    for (rows, tenant, expected) in [
        (1000, TENANT_A, Refusal::NotTrackable),
        (1001, TENANT_A, Refusal::NotTrackable),
        (1001, TENANT_B, Refusal::ForeignTenant),
    ] {
        let mut tx = begin(&mut sys, &cause).await?;
        let sql = format!(
            "INSERT INTO orders.items (id, tenant_id)
             SELECT i, '{tenant}' FROM generate_series(1, {rows}) i"
        );
        let err = run(&mut tx, &sql).await.err().ok_or("expected refusal")?;
        assert_eq!(refusal(&err), Some(expected), "{rows} rows: {err}");
        tx.rollback().await?;

        let written: i64 = one(&mut operator, "SELECT count(*) FROM orders.items").await?;
        assert_eq!(written, 0);
        let logged: i64 = one(
            &mut operator,
            "SELECT count(*) FROM action_log.entries WHERE subject = 'orders.items'",
        )
        .await?;
        assert_eq!(logged, 0, "neither entries nor summaries may survive");
    }
    Ok(())
}

#[tokio::test]
async fn cross_tenant_update_isolates_tenant_readers_and_audits_both_tenants() -> TestResult {
    let shop = Shop::open().await?;
    run(&mut shop.migrator().await?, Shop::ITEMS).await?;
    let mut login = shop.login().await?;
    let mut sys = shop.sys().await?;
    let many = Cause::many("none");

    change(
        &mut sys,
        &many.request("h3-seed-single"),
        &format!("INSERT INTO orders.items (id, tenant_id, n) VALUES (5001, '{TENANT_B}', 10)"),
    )
    .await?;

    // Single-row cross-tenant move under many-tenants.
    change(
        &mut sys,
        &many.request("h3-move-one"),
        &format!("UPDATE orders.items SET tenant_id = '{TENANT_A}', n = 99 WHERE id = 5001"),
    )
    .await?;

    let mut tx_a = begin(&mut login, &Cause::of("part_journal", TENANT_A)).await?;
    let seen_a: Vec<_> = latest(&mut tx_a, Scope::Tenant, None, 50)
        .await?
        .entries
        .into_iter()
        .filter(|e| e.request_id == "h3-move-one")
        .collect();
    tx_a.rollback().await?;
    assert_eq!(seen_a.len(), 1, "destination tenant sees arrival entry");
    assert_eq!(seen_a[0].tenant_id, Some(TENANT_A));
    assert_eq!(
        seen_a[0].old_values, None,
        "destination must not receive source tenant values"
    );
    assert_eq!(
        seen_a[0].new_values,
        Some(serde_json::json!({"n": 99, "tenant_id": TENANT_A}))
    );
    assert!(
        !serde_json::to_string(&seen_a[0])?.contains(&TENANT_B.to_string()),
        "destination entry must not disclose source tenant UUID"
    );

    let mut tx_b = begin(&mut login, &Cause::of("part_journal", TENANT_B)).await?;
    let seen_b: Vec<_> = latest(&mut tx_b, Scope::Tenant, None, 50)
        .await?
        .entries
        .into_iter()
        .filter(|e| e.request_id == "h3-move-one")
        .collect();
    tx_b.rollback().await?;
    assert_eq!(seen_b.len(), 1, "source tenant must see departure entry");
    assert_eq!(seen_b[0].tenant_id, Some(TENANT_B));
    assert_eq!(
        seen_b[0].new_values, None,
        "source must not receive destination tenant values"
    );
    assert_eq!(
        seen_b[0].old_values,
        Some(serde_json::json!({"n": 10, "tenant_id": TENANT_B}))
    );
    assert!(
        !serde_json::to_string(&seen_b[0])?.contains(&TENANT_A.to_string()),
        "source entry must not disclose destination tenant UUID"
    );
    assert_eq!(seen_a[0].transaction, seen_b[0].transaction);

    // Bulk (>1000 rows) cross-tenant move under many-tenants.
    change(
        &mut sys,
        &many.request("h3-seed-bulk"),
        &format!(
            "INSERT INTO orders.items (id, tenant_id, n)
             SELECT i, '{TENANT_B}', 1 FROM generate_series(10001, 11001) i"
        ),
    )
    .await?;
    change(
        &mut sys,
        &many.request("h3-move-bulk"),
        &format!(
            "UPDATE orders.items SET tenant_id = '{TENANT_A}' WHERE id BETWEEN 10001 AND 11001"
        ),
    )
    .await?;

    let mut tx_a = begin(&mut login, &Cause::of("part_journal", TENANT_A)).await?;
    let bulk_a: Vec<_> = latest(&mut tx_a, Scope::Tenant, None, 50)
        .await?
        .entries
        .into_iter()
        .filter(|e| e.request_id == "h3-move-bulk")
        .collect();
    tx_a.rollback().await?;
    assert_eq!(bulk_a.len(), 1);
    assert_eq!(
        (
            bulk_a[0].op,
            bulk_a[0].row_count,
            bulk_a[0].subject_id.as_deref()
        ),
        (Op::Update, 1001, None)
    );

    let mut tx_b = begin(&mut login, &Cause::of("part_journal", TENANT_B)).await?;
    let bulk_b: Vec<_> = latest(&mut tx_b, Scope::Tenant, None, 50)
        .await?
        .entries
        .into_iter()
        .filter(|e| e.request_id == "h3-move-bulk")
        .collect();
    tx_b.rollback().await?;
    assert_eq!(
        bulk_b.len(),
        1,
        "source tenant must receive bulk summary for moved rows"
    );
    assert_eq!(
        (
            bulk_b[0].op,
            bulk_b[0].row_count,
            bulk_b[0].subject_id.as_deref()
        ),
        (Op::Update, 1001, None)
    );
    Ok(())
}

#[tokio::test]
async fn owner_calls_inside_outer_transaction_restore_caller_role_and_cause() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;

    let mut outer = migrator.begin().await?;
    sqlx::query(
        "SELECT set_config('app.tenant_id', $1, true), set_config('app.actor', 'person:outer', true),
                set_config('app.request_id', 'outer-req', true), set_config('app.action', 'outer_act', true)",
    )
    .bind(TENANT_A.to_string())
    .execute(&mut *outer)
    .await?;

    OWNER
        .grant(&mut outer, &[Grant::Notes("part_orders")])
        .await?;
    OWNER
        .set_retention(&mut outer, NonZeroU16::new(24).ok_or("term")?)
        .await?;
    OWNER
        .strike(&mut outer, "orders.orders", "description")
        .await?;

    let restored: (String, String, String, String, String) = sqlx::query_as(
        "SELECT current_user::text,
                current_setting('app.tenant_id', true),
                current_setting('app.actor', true),
                current_setting('app.request_id', true),
                current_setting('app.action', true)",
    )
    .fetch_one(&mut *outer)
    .await?;
    assert_eq!(
        restored,
        (
            "shop_migrator".to_owned(),
            TENANT_A.to_string(),
            "person:outer".to_owned(),
            "outer-req".to_owned(),
            "outer_act".to_owned(),
        ),
        "owner calls must restore caller role and cause inside an outer transaction"
    );

    run(
        &mut outer,
        "CREATE TABLE orders.created_after_owner (id integer PRIMARY KEY)",
    )
    .await?;
    outer.commit().await?;

    let table_owner: String = one(
        &mut operator,
        "SELECT pg_get_userbyid(c.relowner)::text FROM pg_class c WHERE c.oid = 'orders.created_after_owner'::regclass",
    )
    .await?;
    assert_eq!(
        table_owner, "shop_migrator",
        "tables created after nested Owner calls must belong to migrator, not log owner"
    );

    // Also verify Owner::install inside an outer transaction on a fresh database.
    let fresh = Shop::bare(Start::default()).await?;
    let mut fresh_mig = fresh.migrator().await?;
    let mut fresh_outer = fresh_mig.begin().await?;
    OWNER.install(&mut fresh_outer, TERM).await?;
    let who: String = one(&mut fresh_outer, "SELECT current_user::text").await?;
    assert_eq!(who, "shop_migrator");
    fresh_outer.commit().await?;
    Ok(())
}

#[tokio::test]
async fn strike_waits_for_in_flight_writer_so_no_value_survives() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;

    run(
        &mut migrator,
        "CREATE TABLE orders.concurrent_customers (
            id uuid PRIMARY KEY,
            tenant_id uuid NOT NULL,
            city text
        );
        ALTER TABLE orders.concurrent_customers ENABLE ROW LEVEL SECURITY;
        ALTER TABLE orders.concurrent_customers FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.concurrent_customers FOR ALL TO part_orders
            USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.concurrent_customers TO part_orders;
        COMMENT ON COLUMN orders.concurrent_customers.city IS 'log: safe';
        SELECT action_log.track('orders.concurrent_customers');",
    )
    .await?;

    // In-flight transaction writes while city is still marked log: safe.
    let mut tx_writer = begin(
        &mut login,
        &Cause::of("part_orders", TENANT_A).request("h5-inflight"),
    )
    .await?;
    let id = "e5000000-0000-7000-8000-000000000001";
    run(
        &mut tx_writer,
        &format!(
            "INSERT INTO orders.concurrent_customers (id, tenant_id, city)
             VALUES ('{id}', '{TENANT_A}', 'zyx-concurrent-secret')"
        ),
    )
    .await?;

    // Operator removes the log: safe mark while tx_writer is still open (ShareUpdateExclusiveLock does not block DML).
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.concurrent_customers.city IS 'personal: contact'",
    )
    .await?;

    let (struck_res, commit_res) = tokio::join!(
        OWNER.strike(&mut migrator, "orders.concurrent_customers", "city"),
        async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            tx_writer.commit().await
        }
    );
    commit_res?;
    let struck = struck_res?;
    assert_eq!(
        struck, 1,
        "strike must drain and purge the in-flight writer's entry"
    );

    let survivors: i64 = one(
        &mut operator,
        "SELECT count(*) FROM action_log.entries e WHERE e::text ILIKE '%zyx-concurrent-secret%'",
    )
    .await?;
    assert_eq!(
        survivors, 0,
        "no exposed value may survive after strike succeeds"
    );
    Ok(())
}

async fn entries_at(
    operator: &mut PgConnection,
    offset: i32,
    request: &str,
    rows: i32,
) -> TestResult {
    sqlx::query(
        "INSERT INTO action_log.entries (at, tenant_id, actor, request_id, action, db_role, op, subject, subject_id)
         SELECT action_log.month(now(), $1) + interval '3 days' + g * interval '1 second', $2, 'person:1', $3, 'orders_change', 'part_orders', 'update', 'orders.orders', g::text
         FROM generate_series(1, $4) g",
    )
    .bind(offset)
    .bind(TENANT_A)
    .bind(request)
    .bind(rows)
    .execute(operator)
    .await?;
    Ok(())
}

#[tokio::test]
async fn install_with_shorter_retention_does_not_drop_existing_months() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;

    // Populate a month 20 months in the past (within 36-month term, older than 12-month term).
    sqlx::query("SELECT action_log.make_month(action_log.month(now(), -20))")
        .execute(&mut operator)
        .await?;
    entries_at(&mut operator, -20, "h6-old", 3).await?;
    let target = month(&mut operator, -20).await?;

    // Shortening retention via install() must record the new term without immediately dropping months.
    let installed = OWNER
        .install(&mut migrator, NonZeroU16::new(12).ok_or("twelve")?)
        .await?;
    assert!(
        installed.rotation.dropped.is_empty(),
        "install() must not drop existing months immediately: {:?}",
        installed.rotation.dropped
    );
    assert_eq!(
        one::<i64>(
            &mut operator,
            "SELECT count(*) FROM action_log.entries WHERE request_id = 'h6-old'"
        )
        .await?,
        3,
        "historical entries must survive install() until scheduled rotate()"
    );
    assert_eq!(
        one::<i32>(&mut operator, "SELECT keep_months FROM action_log.settings").await?,
        12
    );
    assert_eq!(problems(&mut migrator).await?, []);

    // Next scheduled rotate() drops the expired month with a note.
    let mut tx = begin(&mut login, &NIGHT).await?;
    let rotated = rotate(&mut tx).await?;
    tx.commit().await?;
    assert_eq!(rotated.dropped, vec![target]);
    assert_eq!(
        one::<i64>(
            &mut operator,
            "SELECT count(*) FROM action_log.entries WHERE request_id = 'h6-old'"
        )
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn strike_succeeds_for_log_owner_with_read_only_table_privilege() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut migrator = shop.migrator().await?;
    let mut login = shop.login().await?;

    run(
        &mut operator,
        "CREATE ROLE striker_ro LOGIN PASSWORD 'only-for-this-test' NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
         CREATE ROLE striker_noschema LOGIN PASSWORD 'only-for-this-test' NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
         GRANT shop_audit TO striker_ro, striker_noschema WITH INHERIT FALSE, SET TRUE;",
    )
    .await?;
    run(
        &mut migrator,
        "CREATE TABLE orders.ro_strike (
            id uuid PRIMARY KEY,
            tenant_id uuid NOT NULL,
            col_a text,
            col_b text
        );
        ALTER TABLE orders.ro_strike ENABLE ROW LEVEL SECURITY;
        ALTER TABLE orders.ro_strike FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.ro_strike FOR ALL TO part_orders
            USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.ro_strike TO part_orders;
        GRANT USAGE ON SCHEMA orders TO striker_ro;
        GRANT SELECT ON orders.ro_strike TO striker_ro, striker_noschema;
        COMMENT ON COLUMN orders.ro_strike.col_a IS 'log: safe';
        COMMENT ON COLUMN orders.ro_strike.col_b IS 'log: safe';
        SELECT action_log.track('orders.ro_strike');",
    )
    .await?;

    let id = "e5100000-0000-7000-8000-000000000001";
    change(
        &mut login,
        &Cause::of("part_orders", TENANT_A).request("h5-ro"),
        &format!(
            "INSERT INTO orders.ro_strike (id, tenant_id, col_a, col_b)
             VALUES ('{id}', '{TENANT_A}', 'ro-secret-a', 'ro-secret-b')"
        ),
    )
    .await?;
    run(
        &mut migrator,
        "COMMENT ON COLUMN orders.ro_strike.col_a IS NULL;
         COMMENT ON COLUMN orders.ro_strike.col_b IS NULL;",
    )
    .await?;

    let mut ro = shop.server.connect("striker_ro").await?;
    assert_eq!(OWNER.strike(&mut ro, "orders.ro_strike", "col_a").await?, 1);

    let mut noschema = shop.server.connect("striker_noschema").await?;
    assert_eq!(
        OWNER
            .strike(&mut noschema, "orders.ro_strike", "col_b")
            .await?,
        1
    );

    let survivors: i64 = one(
        &mut operator,
        "SELECT count(*) FROM action_log.entries e WHERE e::text ~ 'ro-secret-(a|b)'",
    )
    .await?;
    assert_eq!(survivors, 0);
    Ok(())
}

#[tokio::test]
async fn concurrent_strike_calls_serialize_without_deadlock() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut migrator_a = shop.migrator().await?;
    let mut migrator_b = shop.migrator().await?;
    let mut login = shop.login().await?;

    run(
        &mut migrator_a,
        "CREATE TABLE orders.dual_strike (
            id uuid PRIMARY KEY,
            tenant_id uuid NOT NULL,
            col_a text,
            col_b text
        );
        ALTER TABLE orders.dual_strike ENABLE ROW LEVEL SECURITY;
        ALTER TABLE orders.dual_strike FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.dual_strike FOR ALL TO part_orders
            USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.dual_strike TO part_orders;
        COMMENT ON COLUMN orders.dual_strike.col_a IS 'log: safe';
        COMMENT ON COLUMN orders.dual_strike.col_b IS 'log: safe';
        SELECT action_log.track('orders.dual_strike');",
    )
    .await?;

    for n in 1..=25_u32 {
        change(
            &mut login,
            &Cause::of("part_orders", TENANT_A).request(&format!("h5-conc-{n}")),
            &format!(
                "INSERT INTO orders.dual_strike (id, tenant_id, col_a, col_b)
                 VALUES ('e5200000-0000-7000-8000-{n:012}', '{TENANT_A}', 'conc-a-{n}', 'conc-b-{n}')"
            ),
        )
        .await?;
    }
    run(
        &mut migrator_a,
        "COMMENT ON COLUMN orders.dual_strike.col_a IS NULL;
         COMMENT ON COLUMN orders.dual_strike.col_b IS NULL;",
    )
    .await?;

    let (res_a, res_b) = tokio::join!(
        OWNER.strike(&mut migrator_a, "orders.dual_strike", "col_a"),
        OWNER.strike(&mut migrator_b, "orders.dual_strike", "col_b"),
    );
    assert_eq!(res_a?, 25);
    assert_eq!(res_b?, 25);

    let survivors: i64 = one(
        &mut operator,
        "SELECT count(*) FROM action_log.entries e WHERE e::text ~ 'conc-(a|b)-'",
    )
    .await?;
    assert_eq!(survivors, 0);
    Ok(())
}

#[tokio::test]
async fn capture_benchmark_variants_compile() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    run(&mut operator, crate::price::VARIANT).await?;
    Ok(())
}
