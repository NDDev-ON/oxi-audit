//! Tables that are not the plain case: names that collide with the function's own, types without equality,
//! keys of several columns or none, partitions.

use oxi_audit::untracked;
use serde_json::json;

use crate::support::{
    Cause, Shop, TENANT_A, TENANT_B, TestResult, begin, change, entries, line, message, one, run,
    state, told,
};

#[tokio::test]
async fn names_and_types_that_trip_a_trigger() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A);
    let id = "e0000000-0000-7000-8000-000000000002";
    // Every name the function uses for itself is a column here: row__, n, o, j, rn, k, d, c, s, was, key, value, v_actor.
    run(&mut migrator, r#"
        CREATE TABLE orders.odd (
            id uuid PRIMARY KEY, tenant_id uuid NOT NULL,
            row__ text, n integer, o integer, j jsonb, js json, rn integer, k text, d text, c text, s text, was text,
            key text, value text, v_actor text, "Quoted Name" text, "select" text,
            arr integer[], raw bytea, num numeric, at timestamptz,
            gs integer GENERATED ALWAYS AS (n * 2) STORED, gv integer GENERATED ALWAYS AS (n * 3) VIRTUAL);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.odd TO part_orders;
        SELECT action_log.track('orders.odd');
        COMMENT ON COLUMN orders.odd.row__ IS 'log: safe';      COMMENT ON COLUMN orders.odd.n IS 'log: safe';
        COMMENT ON COLUMN orders.odd.js IS 'log: safe';         COMMENT ON COLUMN orders.odd."Quoted Name" IS 'log: safe';
        COMMENT ON COLUMN orders.odd.arr IS 'log: safe';        COMMENT ON COLUMN orders.odd.num IS 'log: safe';
        COMMENT ON COLUMN orders.odd.at IS 'log: safe';         COMMENT ON COLUMN orders.odd.gs IS 'log: safe';
        COMMENT ON COLUMN orders.odd.gv IS 'log: safe';         COMMENT ON COLUMN orders.odd.key IS 'log: safe';
        COMMENT ON COLUMN orders.odd.raw IS 'log: safe';        COMMENT ON COLUMN orders.odd."select" IS 'log: safe';"#).await?;

    change(&mut login, &part, &format!(r#"
        INSERT INTO orders.odd (id, tenant_id, row__, n, js, rn, k, key, value, v_actor, "Quoted Name", "select", arr, raw, num, at)
        VALUES ('{id}', '{TENANT_A}', 'whole', 7, '{{"a": 1}}', 1, 'k', 'the key', 'the value', 'x', 'q', 'word', '{{1,2}}', '\x00ff', 1.0, 'infinity')"#)).await?;
    let insert = entries(&mut operator, "subject = 'orders.odd'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(insert["subject_id"], id);
    assert_eq!(
        insert["changed"],
        json!([
            "Quoted Name",
            "arr",
            "at",
            "gs",
            "id",
            "js",
            "k",
            "key",
            "n",
            "num",
            "raw",
            "rn",
            "row__",
            "select",
            "tenant_id",
            "v_actor",
            "value"
        ])
    );
    assert_eq!(
        insert["new_values"],
        json!({
        "Quoted Name": "q", "arr": [1, 2], "at": "infinity", "gs": 14, "id": id, "js": {"a": 1}, "key": "the key", "n": 7,
        "num": 1.0, "raw": "\\x00ff", "row__": "whole", "select": "word", "tenant_id": TENANT_A})
    );

    // The same json written with other spaces is no change, and 1.0 is 1.00.
    change(&mut login, &part, r#"UPDATE orders.odd SET n = 8, js = '{"a" : 1}', arr = '{1,3}', num = 1.00, row__ = 'again', k = 'closed'"#).await?;
    let update = entries(&mut operator, "subject = 'orders.odd'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(update["changed"], json!(["arr", "gs", "k", "n", "row__"]));
    assert_eq!(
        update["old_values"],
        json!({"arr": [1, 2], "gs": 14, "n": 7, "row__": "whole"})
    );
    assert_eq!(
        update["new_values"],
        json!({"arr": [1, 3], "gs": 16, "n": 8, "row__": "again"})
    );
    change(
        &mut login,
        &part,
        r#"UPDATE orders.odd SET js = '{"a": 2}', num = 2"#,
    )
    .await?;
    let update = entries(&mut operator, "subject = 'orders.odd'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(update["changed"], json!(["js", "num"]));
    assert_eq!(update["new_values"], json!({"js": {"a": 2}, "num": 2}));
    Ok(())
}

#[tokio::test]
async fn the_key_of_a_record() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A);
    run(&mut migrator, Shop::ITEMS).await?;
    run(&mut migrator, "
        CREATE TABLE orders.slots (tenant_id uuid NOT NULL, day date NOT NULL, slot integer NOT NULL, taken boolean NOT NULL DEFAULT false, PRIMARY KEY (tenant_id, day, slot));
        CREATE TABLE orders.profiles (tenant_id uuid PRIMARY KEY, plan text);
        CREATE TABLE orders.heap (tenant_id uuid NOT NULL, word text, weight integer);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.slots, orders.profiles, orders.heap TO part_orders;
        COMMENT ON COLUMN orders.slots.taken IS 'log: safe'; COMMENT ON COLUMN orders.heap.weight IS 'log: safe';
        SELECT action_log.track('orders.slots'), action_log.track('orders.profiles');").await?;

    // A changed key: the entry carries the new key, and shows the old one, whatever the marks say.
    change(&mut login, &part.request("seed"), &format!("INSERT INTO orders.items (id, tenant_id) SELECT i, '{TENANT_A}' FROM generate_series(1, 3) i")).await?;
    change(
        &mut login,
        &part.request("changed-key"),
        "UPDATE orders.items SET id = id + 100000, n = n + 1 WHERE id <= 3",
    )
    .await?;
    let seen: Vec<_> = entries(&mut operator, "request_id = 'changed-key'")
        .await?
        .into_iter()
        .map(|entry| {
            (
                entry["subject_id"].clone(),
                entry["changed"].clone(),
                entry["old_values"].clone(),
                entry["new_values"].clone(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        (1..=3)
            .map(|i| (
                json!((100_000 + i).to_string()),
                json!(["id", "n"]),
                json!({"id": i, "n": 0}),
                json!({"id": 100_000 + i, "n": 1})
            ))
            .collect::<Vec<_>>()
    );

    // A key of several columns is a JSON object of them. The tenant is left out: it stands in the entry.
    change(&mut login, &part.request("slots"), &format!("INSERT INTO orders.slots (tenant_id, day, slot) VALUES ('{TENANT_A}', '2026-01-05', 3), ('{TENANT_A}', '2026-01-05', 4), ('{TENANT_A}', '2026-01-06', 3)")).await?;
    change(
        &mut login,
        &part.request("slots"),
        "UPDATE orders.slots SET taken = true WHERE day = '2026-01-05' AND slot = 4",
    )
    .await?;
    let keys: Vec<_> = entries(&mut operator, "request_id = 'slots'")
        .await?
        .into_iter()
        .map(|entry| (entry["op"].clone(), entry["subject_id"].clone()))
        .collect();
    assert_eq!(
        keys,
        [
            (
                json!("insert"),
                json!(r#"{"day": "2026-01-05", "slot": 3}"#)
            ),
            (
                json!("insert"),
                json!(r#"{"day": "2026-01-05", "slot": 4}"#)
            ),
            (
                json!("insert"),
                json!(r#"{"day": "2026-01-06", "slot": 3}"#)
            ),
            (
                json!("update"),
                json!(r#"{"day": "2026-01-05", "slot": 4}"#)
            )
        ]
    );
    // When the tenant is the whole key, it is the key.
    change(
        &mut login,
        &part.request("profile"),
        &format!("INSERT INTO orders.profiles VALUES ('{TENANT_A}', 'small')"),
    )
    .await?;
    let profile = entries(&mut operator, "request_id = 'profile'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(profile["subject_id"], TENANT_A.to_string());

    // A table without a primary key is not tracked by guessing.
    let refused = run(&mut migrator, "SELECT action_log.track('orders.heap')").await;
    assert!(message(refused).contains("it has no primary key"));
    // Named columns, or no key on purpose.
    run(
        &mut migrator,
        "SELECT action_log.track('orders.heap', key => '{word}')",
    )
    .await?;
    change(
        &mut login,
        &part.request("heap"),
        &format!(
            "INSERT INTO orders.heap VALUES ('{TENANT_A}', 'anchor', 3), ('{TENANT_A}', NULL, 4)"
        ),
    )
    .await?;
    run(
        &mut migrator,
        "SELECT action_log.track('orders.heap', key => '{}')",
    )
    .await?;
    change(
        &mut login,
        &part.request("heap"),
        "UPDATE orders.heap SET weight = 5 WHERE word = 'anchor'",
    )
    .await?;
    let heap: Vec<_> = entries(&mut operator, "request_id = 'heap'")
        .await?
        .into_iter()
        .map(|entry| {
            (
                entry["subject_id"].clone(),
                entry["row_count"].clone(),
                entry["new_values"].clone(),
            )
        })
        .collect();
    assert_eq!(
        heap,
        [
            (
                json!("anchor"),
                json!(1),
                json!({"tenant_id": TENANT_A, "weight": 3, "word": "anchor"})
            ),
            (
                serde_json::Value::Null,
                json!(1),
                json!({"tenant_id": TENANT_A, "weight": 4})
            ),
            (serde_json::Value::Null, json!(1), json!({"weight": 5}))
        ]
    );
    Ok(())
}

#[tokio::test]
async fn what_cannot_be_tracked_says_why() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    run(&mut migrator, "
        CREATE TABLE orders.currencies (code text PRIMARY KEY, name text);
        CREATE TABLE orders.numbered (id integer PRIMARY KEY, tenant_id bigint NOT NULL);
        CREATE TABLE orders.people (phone text PRIMARY KEY, tenant_id uuid NOT NULL);
        COMMENT ON COLUMN orders.people.phone IS 'The number a person gave; personal: contact';
        CREATE TABLE orders.days (id integer, tenant_id uuid NOT NULL, day date NOT NULL, PRIMARY KEY (id, day)) PARTITION BY RANGE (day);
        CREATE TABLE orders.days_1 PARTITION OF orders.days FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
        CREATE VIEW orders.open_orders AS SELECT * FROM orders.orders;").await?;
    for (call, why) in [
        (
            "action_log.track('orders.currencies')",
            "it has no column tenant_id of type uuid; a table that belongs to no tenant is tracked with tenant => false",
        ),
        (
            "action_log.track('orders.numbered')",
            "it has no column tenant_id of type uuid",
        ),
        (
            "action_log.track('orders.orders', tenant => false)",
            "it has a column tenant_id, so it is tracked with its tenant",
        ),
        (
            "action_log.track('orders.numbered', tenant => false)",
            "it has a column tenant_id, so it is tracked with its tenant",
        ),
        (
            "action_log.track('orders.people')",
            "its key column phone is marked personal, and the key stands in every entry",
        ),
        (
            "action_log.track('orders.orders', key => '{status, nowhere}')",
            "it has no column nowhere",
        ),
        (
            "action_log.track('orders.days_1')",
            "it is a partition; track its parent",
        ),
        (
            "action_log.track('orders.open_orders')",
            "it is not a table",
        ),
    ] {
        let refused = run(&mut migrator, &format!("SELECT {call}")).await;
        let (code, said) = match &refused {
            Err(error) => (
                error
                    .as_database_error()
                    .and_then(|e| e.code().map(|c| c.into_owned()))
                    .unwrap_or_default(),
                error
                    .as_database_error()
                    .map(|e| e.message().to_owned())
                    .unwrap_or_default(),
            ),
            Ok(()) => ("no error".to_owned(), String::new()),
        };
        assert_eq!(code, "AL020", "{call}");
        assert!(said.contains(why), "{call}: {said}");
    }
    // The owner of the log cannot put the log under itself.
    let mut tx = begin(
        &mut migrator,
        &Cause {
            role: "shop_audit",
            ..Cause::many("none")
        },
    )
    .await?;
    assert_eq!(
        state(
            run(
                &mut tx,
                "SELECT action_log.track('action_log.entries', tenant => false)"
            )
            .await
        ),
        "AL020"
    );
    tx.rollback().await?;
    // A role that owns no table and was not given the right tracks nothing.
    let mut login = shop.login().await?;
    let mut tx = begin(&mut login, &Cause::of("part_orders", TENANT_A)).await?;
    assert_eq!(
        state(run(&mut tx, "SELECT action_log.track('orders.orders')").await),
        "42501"
    );
    Ok(())
}

#[tokio::test]
async fn a_partitioned_table_is_tracked_through_its_parent() -> TestResult {
    let shop = Shop::open().await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A);
    let visits = "orders.visits";
    run(&mut migrator, "
        CREATE TABLE orders.visits (id integer, tenant_id uuid NOT NULL, day date NOT NULL, n integer, PRIMARY KEY (id, day)) PARTITION BY RANGE (day);
        CREATE TABLE orders.visits_1 PARTITION OF orders.visits FOR VALUES FROM ('2026-01-01') TO ('2026-07-01');
        CREATE TABLE orders.visits_2 PARTITION OF orders.visits FOR VALUES FROM ('2026-07-01') TO ('2027-01-01');
        ALTER TABLE orders.visits ENABLE ROW LEVEL SECURITY; ALTER TABLE orders.visits FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.visits FOR ALL TO part_orders USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.visits TO part_orders;
        COMMENT ON COLUMN orders.visits.n IS 'log: safe'; COMMENT ON COLUMN orders.visits.day IS 'log: safe';
        SELECT action_log.track('orders.visits', key => '{id}');").await?;

    change(&mut login, &part.request("insert-1200"), &format!("INSERT INTO orders.visits SELECT i, '{TENANT_A}', DATE '2026-01-01' + i % 360, i FROM generate_series(1, 1200) i")).await?;
    assert_eq!(
        told(&mut operator, "insert-1200").await?,
        [line(visits, "a", "insert", 1, 1, 1200)]
    );
    change(
        &mut login,
        &part.request("update-800"),
        "UPDATE orders.visits SET n = n + 1 WHERE id <= 800",
    )
    .await?;
    assert_eq!(
        told(&mut operator, "update-800").await?,
        [line(visits, "a", "update", 800, 0, 800)]
    );

    // Rows that move to the other partition, together with rows that stay: each is one UPDATE, old beside new.
    change(
        &mut login,
        &part.request("move"),
        "UPDATE orders.visits SET day = day + 90, n = -id WHERE id <= 900 AND day < '2026-10-01'",
    )
    .await?;
    let moved: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE op <> 'update' OR changed <> '{day,n}'), count(*) FILTER (WHERE (new_values ->> 'n')::integer <> -subject_id::integer),
                count(*) FILTER (WHERE (new_values ->> 'day')::date - (old_values ->> 'day')::date <> 90),
                count(*) FILTER (WHERE (old_values ->> 'day')::date < '2026-07-01' AND (new_values ->> 'day')::date >= '2026-07-01')
         FROM action_log.entries WHERE request_id = 'move'").fetch_one(&mut operator).await?;
    let rows: i64 = one(
        &mut operator,
        "SELECT count(*) FROM orders.visits WHERE n < 0",
    )
    .await?;
    assert_eq!((moved.0, moved.1, moved.2, moved.3), (rows, 0, 0, 0));
    assert!(
        moved.4 > 100,
        "{} rows crossed to the other partition",
        moved.4
    );

    // A statement that names a partition fires nothing of the parent: no log, and no row rule. So nobody
    // gets a right on a partition, and the check names the one who has.
    assert_eq!(untracked(&mut migrator, None).await?, []);
    run(
        &mut migrator,
        "GRANT SELECT, UPDATE ON orders.visits_1 TO part_orders",
    )
    .await?;
    let open = untracked(&mut migrator, None).await?;
    assert_eq!(
        open.iter()
            .map(|problem| (problem.code.as_str(), problem.subject.as_str()))
            .collect::<Vec<_>>(),
        [("partition_open", "orders.visits_1")]
    );
    assert!(open[0].detail.starts_with("part_orders may write"));
    let mut tx = begin(
        &mut login,
        &Cause {
            role: "part_orders",
            tenant: Some(TENANT_B),
            actor: "",
            request: "past-the-log",
            action: "",
            scope: "",
        },
    )
    .await?;
    run(&mut tx, "UPDATE orders.visits_1 SET n = 0 WHERE id = 1").await?;
    tx.commit().await?;
    assert_eq!(told(&mut operator, "past-the-log").await?, []);
    run(
        &mut migrator,
        "REVOKE ALL ON orders.visits_1 FROM part_orders",
    )
    .await?;
    assert_eq!(untracked(&mut migrator, None).await?, []);
    let mut tx = begin(&mut login, &part).await?;
    assert_eq!(
        state(run(&mut tx, "UPDATE orders.visits_1 SET n = 0 WHERE id = 1").await),
        "42501"
    );
    Ok(())
}
