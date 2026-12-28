//! Months: made ahead, repaired when one was missing, dropped when they are older than the term.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use oxi_audit::{Refusal, Rotation, problems, rotate};
use sqlx::PgConnection;

use crate::support::{
    Cause, Heard, NIGHT, OWNER, Shop, TENANT_A, TestResult, begin, change, entries, month, one,
    run, state,
};

/// The partitions of the log, by name.
async fn partitions(conn: &mut PgConnection) -> TestResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE i.inhparent = 'action_log.entries'::regclass ORDER BY 1",
    ).fetch_all(conn).await?)
}

/// Writes entries with a time of their own, as only a superuser can: the months the tests need lie in the past.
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
    ).bind(offset).bind(TENANT_A).bind(request).bind(rows).execute(operator).await?;
    Ok(())
}

async fn night(login: &mut PgConnection) -> TestResult<Rotation> {
    let mut tx = begin(login, &NIGHT).await?;
    let rotation = rotate(&mut tx).await?;
    tx.commit().await?;
    Ok(rotation)
}

#[tokio::test]
async fn months_are_made_ahead_and_old_ones_leave_with_a_note() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut migrator = shop.migrator().await?;
    let mut login = shop.login().await?;

    // After the installation: this month, three ahead, and the partition for what fits nowhere.
    let mut expected = vec!["entries_default".to_owned()];
    for offset in 0..=3 {
        expected.push(month(&mut operator, offset).await?);
    }
    expected.sort();
    assert_eq!(partitions(&mut operator).await?, expected);
    assert_eq!(
        night(&mut login).await?,
        Rotation::default(),
        "nothing to do on the same day"
    );

    // Months of the past, as a log has them after years. The term is 36 months: the running month and the
    // 36 before it stay.
    for (offset, rows) in [(-40, 5), (-37, 2), (-36, 3), (-1, 1)] {
        sqlx::query("SELECT action_log.make_month(action_log.month(now(), $1))")
            .bind(offset)
            .execute(&mut operator)
            .await?;
        entries_at(&mut operator, offset, "old", rows).await?;
    }
    let rotation = night(&mut login).await?;
    let gone = vec![
        month(&mut operator, -40).await?,
        month(&mut operator, -37).await?,
    ];
    assert_eq!(
        rotation,
        Rotation {
            dropped: gone.clone(),
            ..Rotation::default()
        }
    );
    assert_eq!(
        one::<i64>(
            &mut operator,
            "SELECT count(*) FROM action_log.entries WHERE request_id = 'old'"
        )
        .await?,
        4
    );
    let notes: Vec<_> = entries(&mut operator, "request_id = 'night-1'")
        .await?
        .into_iter()
        .map(|note| {
            (
                note["op"].clone(),
                note["subject"].clone(),
                note["subject_id"].clone(),
                note["row_count"].clone(),
                note["actor"].clone(),
                note["tenant_id"].clone(),
            )
        })
        .collect();
    assert_eq!(
        notes,
        gone.iter()
            .zip([5, 2])
            .map(|(name, rows)| (
                "note".into(),
                "action_log.entries".into(),
                name.as_str().into(),
                rows.into(),
                "system:rotation".into(),
                serde_json::Value::Null,
            ))
            .collect::<Vec<_>>()
    );

    // The owner shortens the term. The log says who did, and the next night drops what is older now.
    let a_year = NonZeroU16::new(12).ok_or("twelve")?;
    OWNER.set_retention(&mut migrator, a_year).await?;
    let term = entries(&mut operator, "subject = 'action_log.settings'")
        .await?
        .pop()
        .ok_or("no entry")?;
    assert_eq!(
        (
            term["op"].clone(),
            term["actor"].clone(),
            term["old_values"].clone(),
            term["new_values"].clone()
        ),
        (
            "update".into(),
            "system:migration".into(),
            serde_json::json!({"keep_months": 36}),
            serde_json::json!({"keep_months": 12})
        )
    );
    assert_eq!(
        night(&mut login).await?,
        Rotation {
            dropped: vec![month(&mut operator, -36).await?],
            ..Rotation::default()
        }
    );
    assert_eq!(
        one::<i64>(
            &mut operator,
            "SELECT count(*) FROM action_log.entries WHERE request_id = 'old'"
        )
        .await?,
        1
    );

    // The night needs a cause and the right, and takes no term from its caller.
    let mut tx = begin(&mut login, &Cause { actor: "", ..NIGHT }).await?;
    assert!(matches!(
        rotate(&mut tx).await,
        Err(oxi_audit::Error::Refused {
            refusal: Refusal::CauseMissing,
            ..
        })
    ));
    tx.rollback().await?;
    let mut tx = begin(
        &mut login,
        &Cause {
            role: "part_orders",
            ..NIGHT
        },
    )
    .await?;
    assert_eq!(
        state(run(&mut tx, "SELECT * FROM action_log.rotate()").await),
        "42501"
    );
    tx.rollback().await?;
    let mut tx = begin(&mut login, &NIGHT).await?;
    assert_eq!(
        state(run(&mut tx, "SELECT * FROM action_log.rotate(1)").await),
        "42883",
        "there is no such call"
    );
    tx.rollback().await?;

    // Without a term nothing is rotated, and the check says so.
    let mut tx = begin(
        &mut operator,
        &Cause {
            role: "none",
            ..NIGHT
        },
    )
    .await?;
    run(&mut tx, "DELETE FROM action_log.settings").await?;
    tx.commit().await?;
    let mut tx = begin(&mut login, &NIGHT).await?;
    assert!(matches!(
        rotate(&mut tx).await,
        Err(oxi_audit::Error::Refused {
            refusal: Refusal::NoTerm,
            ..
        })
    ));
    tx.rollback().await?;
    assert_eq!(
        problems(&mut migrator)
            .await?
            .iter()
            .map(|problem| problem.code.as_str())
            .collect::<Vec<_>>(),
        ["no_term"]
    );
    Ok(())
}

#[tokio::test]
async fn a_month_begins_at_the_same_moment_for_every_time_zone() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let last = month(&mut operator, 3).await?;
    let borders = format!(
        "SELECT pg_get_expr(c.relpartbound, c.oid) FROM pg_class c WHERE c.oid = 'action_log.{last}'::regclass"
    );
    let utc: String = one(&mut operator, &borders).await?;
    // Two hours into March in UTC is still February in New York and already the afternoon in Kathmandu.
    for zone in [
        "America/New_York",
        "Asia/Kathmandu",
        "Pacific/Kiritimati",
        "UTC",
    ] {
        let mut tx = begin(
            &mut operator,
            &Cause {
                role: "shop_audit",
                ..NIGHT
            },
        )
        .await?;
        run(&mut tx, &format!("SET LOCAL TimeZone = '{zone}'")).await?;
        let told: (String, bool, bool, bool) = sqlx::query_as(
            "SELECT action_log.month_name(make_timestamptz(2031, 3, 1, 2, 0, 0, 'UTC')),
                    action_log.month(make_timestamptz(2031, 3, 1, 2, 0, 0, 'UTC'), 0) = make_timestamptz(2031, 3, 1, 0, 0, 0, 'UTC'),
                    action_log.month(make_timestamptz(2031, 3, 31, 23, 59, 59, 'UTC'), 1) = make_timestamptz(2031, 4, 1, 0, 0, 0, 'UTC'),
                    action_log.month(make_timestamptz(2031, 3, 1, 0, 0, 0, 'UTC'), -36) = make_timestamptz(2028, 3, 1, 0, 0, 0, 'UTC')",
        ).fetch_one(&mut *tx).await?;
        assert_eq!(
            told,
            ("entries_2031_03".to_owned(), true, true, true),
            "{zone}"
        );
        tx.commit().await?;

        // A month that is missing is made with the same borders, whatever the session says about time.
        run(&mut operator, &format!("DROP TABLE action_log.{last}")).await?;
        let mut tx = begin(
            &mut operator,
            &Cause {
                role: "shop_audit",
                ..NIGHT
            },
        )
        .await?;
        run(&mut tx, &format!("SET LOCAL TimeZone = '{zone}'")).await?;
        let created: Vec<String> =
            sqlx::query_scalar("SELECT created FROM action_log.rotate_at(now())")
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(created.as_slice(), std::slice::from_ref(&last), "{zone}");
        tx.commit().await?;
        assert_eq!(one::<String>(&mut operator, &borders).await?, utc, "{zone}");
    }
    assert!(utc.contains("-01 00:00:00+00') TO ('"), "{utc}");
    Ok(())
}

#[tokio::test]
async fn rows_that_found_no_month_raise_the_alarm_and_are_moved() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut migrator = shop.migrator().await?;
    let mut login = shop.login().await?;
    let waiting = "SELECT count(*) FROM action_log.entries_default";
    let late = "SELECT md5(string_agg(e::text, '|' ORDER BY e.at, e.id)) FROM action_log.entries e WHERE e.request_id = 'late'";

    // Two months that have no partition: the log takes the entries all the same.
    entries_at(&mut operator, 8, "late", 2).await?;
    entries_at(&mut operator, 9, "late", 3).await?;
    assert_eq!(one::<i64>(&mut operator, waiting).await?, 5);
    let before: String = one(&mut operator, late).await?;
    let named = problems(&mut migrator).await?;
    assert_eq!(
        named
            .iter()
            .map(|problem| (
                problem.code.as_str(),
                problem.subject.as_str(),
                problem.detail.as_str()
            ))
            .collect::<Vec<_>>(),
        [(
            "default_filled",
            "action_log.entries_default",
            "5 rows wait for their month"
        )]
    );

    // Somebody holds the default partition: an open transaction that has just written a sixth row there.
    let mut holder = shop.operator().await?;
    run(&mut holder, "BEGIN").await?;
    entries_at(&mut holder, 9, "late", 1).await?;
    let heard = Heard::listen();
    let started = Instant::now();
    let rotation = night(&mut login).await?;
    let waited = started.elapsed();
    assert_eq!(
        rotation,
        Rotation {
            default_rows: 5,
            gave_up: true,
            ..Rotation::default()
        }
    );
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(10),
        "it waited {waited:?}"
    );
    assert_eq!(
        heard.events(),
        [
            (
                tracing::Level::ERROR,
                "action_log.default_partition_filled".to_owned()
            ),
            (
                tracing::Level::WARN,
                "action_log.rotation_gave_up".to_owned()
            ),
        ]
    );
    run(&mut holder, "ROLLBACK").await?;

    // The next night makes the two months and moves every row into its own.
    let heard = Heard::listen();
    let rotation = night(&mut login).await?;
    assert_eq!(
        rotation,
        Rotation {
            created: vec![
                month(&mut operator, 8).await?,
                month(&mut operator, 9).await?
            ],
            moved: 5,
            ..Rotation::default()
        }
    );
    assert_eq!(heard.events(), []);
    assert_eq!(
        one::<i64>(&mut operator, waiting).await?,
        0,
        "counted by the superuser, whom no row rule hides anything from"
    );
    let places: Vec<(String, i64)> = sqlx::query_as("SELECT tableoid::regclass::text, count(*) FROM action_log.entries WHERE request_id = 'late' GROUP BY 1 ORDER BY 1")
        .fetch_all(&mut operator).await?;
    assert_eq!(
        places,
        [
            (format!("action_log.{}", month(&mut operator, 8).await?), 2),
            (format!("action_log.{}", month(&mut operator, 9).await?), 3)
        ]
    );
    assert_eq!(
        one::<String>(&mut operator, late).await?,
        before,
        "the rows are the same rows"
    );
    assert_eq!(problems(&mut migrator).await?, []);

    // The default partition is closed again as it was: forced row rules, and the seal.
    let closed: (bool, bool, String) = sqlx::query_as(
        "SELECT c.relrowsecurity, c.relforcerowsecurity, (SELECT g.tgenabled::text FROM pg_trigger g WHERE g.tgrelid = c.oid AND g.tgname = 'action_log_sealed')
         FROM pg_class c WHERE c.oid = 'action_log.entries_default'::regclass").fetch_one(&mut operator).await?;
    assert_eq!(closed, (true, true, "O".to_owned()));
    // A new month is sealed like the first ones.
    let mut tx = begin(
        &mut migrator,
        &Cause {
            role: "shop_audit",
            ..NIGHT
        },
    )
    .await?;
    assert_eq!(
        state(
            run(
                &mut tx,
                &format!("DELETE FROM action_log.{}", month(&mut operator, 8).await?)
            )
            .await
        ),
        "AL010"
    );
    Ok(())
}

#[tokio::test]
async fn a_night_that_cannot_get_its_lock_gives_up_and_writes_go_on() -> TestResult {
    let shop = Shop::open().await?;
    let mut operator = shop.operator().await?;
    let mut login = shop.login().await?;
    let part = Cause::of("part_orders", TENANT_A);
    let order = |n: u8| {
        format!(
            "INSERT INTO orders.orders (id, tenant_id, amount_minor) VALUES ('c0000000-0000-7000-8000-00000000000{n}', '{TENANT_A}', 1)"
        )
    };
    sqlx::query("SELECT action_log.make_month(action_log.month(now(), -40))")
        .execute(&mut operator)
        .await?;
    entries_at(&mut operator, -40, "old", 4).await?;

    // A request of the product is in the middle of its work: it has written, and not yet committed.
    let mut slow = shop.login().await?;
    let mut open = begin(&mut slow, &part.request("slow")).await?;
    run(&mut open, &order(1)).await?;

    // The night wants to drop the old month, which needs the whole log for a moment. Behind it another
    // request arrives. The night waits a few seconds, lets go, and the request goes through.
    let mut writer = shop.login().await?;
    let started = Instant::now();
    let (rotation, written) = tokio::join!(night(&mut login), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let done = change(&mut writer, &part.request("behind"), &order(2)).await;
        (done, started.elapsed())
    });
    let waited = started.elapsed();
    assert_eq!(
        rotation?,
        Rotation {
            gave_up: true,
            ..Rotation::default()
        }
    );
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(10),
        "the night waited {waited:?}"
    );
    written.0?;
    assert!(
        written.1 < Duration::from_secs(10),
        "the request behind it took {:?}",
        written.1
    );
    assert_eq!(
        entries(&mut operator, "request_id = 'night-1'")
            .await?
            .len(),
        0,
        "no note for a month that was not dropped"
    );
    assert_eq!(
        one::<i64>(
            &mut operator,
            "SELECT count(*) FROM action_log.entries WHERE request_id = 'old'"
        )
        .await?,
        4
    );

    open.commit().await?;
    assert_eq!(
        night(&mut login).await?,
        Rotation {
            dropped: vec![month(&mut operator, -40).await?],
            ..Rotation::default()
        }
    );
    assert_eq!(
        one::<i64>(
            &mut operator,
            "SELECT count(*) FROM action_log.entries WHERE request_id IN ('slow', 'behind')"
        )
        .await?,
        2
    );
    Ok(())
}
