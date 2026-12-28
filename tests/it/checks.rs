//! The two questions a product asks about its log, and what a restore leaves open.

use oxi_audit::{Problem, problems, untracked};
use sqlx::PgConnection;

use crate::support::{
    Cause, NIGHT, Shop, TENANT_A, TestResult, begin, change, entries, month, one, run,
};

fn codes(found: &[Problem]) -> Vec<(&str, &str)> {
    found
        .iter()
        .map(|problem| (problem.code.as_str(), problem.subject.as_str()))
        .collect()
}

#[tokio::test]
async fn a_table_without_the_log_is_named() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    assert_eq!(untracked(&mut migrator, None).await?, []);

    run(&mut migrator, "
        CREATE TABLE orders.forgotten (id integer PRIMARY KEY, tenant_id uuid NOT NULL);
        CREATE TABLE orders.half (id integer PRIMARY KEY, tenant_id uuid NOT NULL);
        CREATE TRIGGER action_log_update AFTER UPDATE ON orders.half REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
            FOR EACH STATEMENT EXECUTE FUNCTION action_log.capture('tenant', 'pk', 'id');
        CREATE TABLE payments.switched_off (id integer PRIMARY KEY, tenant_id uuid NOT NULL);
        SELECT action_log.track('payments.switched_off');
        ALTER TABLE payments.switched_off DISABLE TRIGGER action_log_delete;
        CREATE TABLE payments.with_condition (id integer PRIMARY KEY, tenant_id uuid NOT NULL);
        SELECT action_log.track('payments.with_condition');
        CREATE OR REPLACE TRIGGER action_log_insert AFTER INSERT ON payments.with_condition REFERENCING NEW TABLE AS new_rows
            FOR EACH STATEMENT WHEN (current_setting('app.quiet', true) IS NULL) EXECUTE FUNCTION action_log.capture('tenant', 'pk', 'id');
        CREATE TABLE payments.copied (LIKE payments.payments INCLUDING ALL);
        CREATE TABLE orders.parted (id integer, tenant_id uuid NOT NULL) PARTITION BY LIST (id);
        CREATE TABLE orders.parted_1 PARTITION OF orders.parted FOR VALUES IN (1);
        CREATE SCHEMA elsewhere; CREATE TABLE elsewhere.unseen (id integer PRIMARY KEY, tenant_id uuid NOT NULL);").await?;
    let found = untracked(&mut migrator, None).await?;
    assert_eq!(
        found
            .iter()
            .map(|problem| (
                problem.code.as_str(),
                problem.subject.as_str(),
                problem.detail.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            (
                "not_tracked",
                "elsewhere.unseen",
                "no working log trigger for INSERT, DELETE, UPDATE, TRUNCATE"
            ),
            (
                "not_tracked",
                "orders.forgotten",
                "no working log trigger for INSERT, DELETE, UPDATE, TRUNCATE"
            ),
            (
                "not_tracked",
                "orders.half",
                "no working log trigger for INSERT, DELETE, TRUNCATE"
            ),
            (
                "not_tracked",
                "orders.parted",
                "no working log trigger for INSERT, DELETE, UPDATE, TRUNCATE"
            ),
            (
                "not_tracked",
                "payments.copied",
                "no working log trigger for INSERT, DELETE, UPDATE, TRUNCATE"
            ),
            (
                "not_tracked",
                "payments.switched_off",
                "no working log trigger for DELETE"
            ),
            (
                "not_tracked",
                "payments.with_condition",
                "no working log trigger for INSERT"
            ),
        ]
    );
    // A pattern narrows the question to some schemas.
    assert_eq!(
        codes(&untracked(&mut migrator, Some("^payments$")).await?),
        [
            ("not_tracked", "payments.copied"),
            ("not_tracked", "payments.switched_off"),
            ("not_tracked", "payments.with_condition")
        ]
    );

    run(&mut migrator, "
        SELECT action_log.track('orders.forgotten'), action_log.track('orders.half'), action_log.track('payments.copied'),
               action_log.track('orders.parted', key => '{id}'), action_log.track('payments.with_condition'), action_log.track('elsewhere.unseen');
        ALTER TABLE payments.switched_off ENABLE TRIGGER action_log_delete;").await?;
    assert_eq!(untracked(&mut migrator, None).await?, []);
    Ok(())
}

#[tokio::test]
async fn what_no_longer_fits_is_named() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    assert_eq!(problems(&mut migrator).await?, []);

    run(&mut migrator, "
        CREATE TABLE orders.a (id integer PRIMARY KEY, tenant_id uuid NOT NULL, code text NOT NULL, email text);
        CREATE TABLE orders.b (id integer PRIMARY KEY, tenant_id uuid NOT NULL, code text NOT NULL);
        CREATE TABLE orders.c (id integer PRIMARY KEY, tenant_id uuid NOT NULL);
        CREATE TABLE orders.d (code text PRIMARY KEY, name text);
        CREATE TABLE orders.e (id integer PRIMARY KEY, tenant_id uuid NOT NULL, email text NOT NULL);
        SELECT action_log.track('orders.a'), action_log.track('orders.b', key => '{code}'), action_log.track('orders.c'),
               action_log.track('orders.d', tenant => false), action_log.track('orders.e', key => '{email}');").await?;
    assert_eq!(problems(&mut migrator).await?, []);

    // Each of these happens to a table long after somebody put it under the log.
    run(
        &mut migrator,
        "
        ALTER TABLE orders.a DROP CONSTRAINT a_pkey, ADD PRIMARY KEY (tenant_id, code);
        ALTER TABLE orders.b RENAME COLUMN code TO label;
        ALTER TABLE orders.c DROP COLUMN tenant_id;
        ALTER TABLE orders.d ADD COLUMN tenant_id uuid;
        COMMENT ON COLUMN orders.e.email IS 'personal: contact';
        COMMENT ON COLUMN orders.a.email IS 'log: safe; personal: contact';",
    )
    .await?;
    let last = month(&mut operator, 3).await?;
    run(&mut operator, &format!("DROP TABLE action_log.{last}")).await?;
    let found = problems(&mut migrator).await?;
    assert_eq!(
        found
            .iter()
            .map(|problem| (
                problem.code.as_str(),
                problem.subject.as_str(),
                problem.detail.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            (
                "both_marks",
                "orders.a",
                "the column email says \"log: safe\" and \"personal:\""
            ),
            (
                "key_differs",
                "orders.a",
                "the log uses (id), the primary key is (code)"
            ),
            ("key_missing", "orders.b", "the key column code is gone"),
            (
                "key_personal",
                "orders.e",
                "the key column email is marked personal"
            ),
            (
                "month_missing",
                &format!("action_log.{last}"),
                "the month has no partition"
            ),
            (
                "tenant_form",
                "orders.c",
                "tracked with a tenant, and has no column tenant_id of type uuid"
            ),
            (
                "tenant_form",
                "orders.d",
                "tracked without a tenant, and has a column tenant_id"
            ),
        ]
    );

    // Each has its repair: track again, take the mark away, let the night make the month.
    run(&mut migrator, "
        SELECT action_log.track('orders.a'), action_log.track('orders.b', key => '{label}'), action_log.track('orders.c', tenant => false), action_log.track('orders.e');
        ALTER TABLE orders.d DROP COLUMN tenant_id;
        COMMENT ON COLUMN orders.a.email IS 'personal: contact';").await?;
    let mut login = shop.login().await?;
    let mut tx = begin(&mut login, &NIGHT).await?;
    assert_eq!(oxi_audit::rotate(&mut tx).await?.created, [last]);
    tx.commit().await?;
    assert_eq!(problems(&mut migrator).await?, []);
    // The worker that rotates may ask too; a part of the program that has nothing to do with the log may not.
    let mut tx = begin(&mut login, &NIGHT).await?;
    assert_eq!(problems(&mut tx).await?, []);
    tx.rollback().await?;
    let mut tx = begin(&mut login, &Cause::of("part_payments", TENANT_A)).await?;
    assert!(problems(&mut tx).await.is_err());
    Ok(())
}

async fn counts(conn: &mut PgConnection) -> TestResult<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT (SELECT count(*) FROM action_log.entries), (SELECT count(*) FROM orders.orders),
                (SELECT count(*) FROM pg_trigger WHERE tgfoid = 'action_log.capture()'::regprocedure)",
    ).fetch_one(conn).await?)
}

#[tokio::test]
async fn the_log_survives_a_dump_and_names_what_a_restore_opens() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A);
    change(&mut login, &part, &format!("
        INSERT INTO orders.orders (id, tenant_id, amount_minor, description) VALUES ('c0000000-0000-7000-8000-000000000001', '{TENANT_A}', 500, 'closed words');
        UPDATE orders.orders SET status = 'paid'")).await?;
    let before = counts(&mut operator).await?;

    run(&mut operator, "CREATE DATABASE restored").await?;
    let said = shop.server.inside("pg_dump -U shop_operator -d shop | psql -X -q -U shop_operator -d restored -v ON_ERROR_STOP=1 2>&1 && echo restored-without-an-error")?;
    assert!(said.contains("restored-without-an-error"), "{said}");

    // Loading the dump wrote no entry of its own, and marks, triggers and rules came along.
    let mut restored = shop.server.connect_to("shop_operator", "restored").await?;
    assert_eq!(counts(&mut restored).await?, before);
    assert_eq!(untracked(&mut restored, None).await?, []);
    let mut login = shop.server.connect_to("shop_login", "restored").await?;
    change(
        &mut login,
        &part.request("after-the-restore"),
        "UPDATE orders.orders SET status = 'sent', description = 'other closed words'",
    )
    .await?;
    let entry = entries(&mut restored, "request_id = 'after-the-restore'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(
        (entry["changed"].clone(), entry["new_values"].clone()),
        (
            serde_json::json!(["description", "status"]),
            serde_json::json!({"status": "sent"})
        )
    );
    let mut tx = begin(&mut login, &Cause::of("part_journal", TENANT_A)).await?;
    assert_eq!(
        one::<i64>(&mut tx, "SELECT count(*) FROM action_log.entries").await?,
        3
    );
    tx.rollback().await?;
    let mut tx = begin(&mut login, &Cause::of("part_orders", TENANT_A)).await?;
    assert!(
        run(&mut tx, "UPDATE action_log.entries SET actor = 'x'")
            .await
            .is_err()
    );
    tx.rollback().await?;

    // What a dump of one database does not carry: the rights on the database itself. PostgreSQL gives every
    // role the right to make temporary tables again, and the check says so until somebody takes it back.
    assert_eq!(
        codes(&problems(&mut restored).await?),
        [("temporary_open", "restored")]
    );
    run(
        &mut restored,
        "REVOKE TEMPORARY ON DATABASE restored FROM PUBLIC",
    )
    .await?;
    assert_eq!(problems(&mut restored).await?, []);
    assert_eq!(problems(&mut operator).await?, []);
    Ok(())
}
