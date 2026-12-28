//! Installing: once or many times the same, all or nothing, and never over a schema of somebody else.

use std::num::NonZeroU16;

use oxi_audit::{Error, Installed, LogCause, Owner, Refusal, Rotation};

use crate::support::{OWNER, Shop, Start, TERM, TestResult, entries, month, one, run};

#[tokio::test]
async fn installing_again_changes_nothing() -> TestResult {
    let shop = Shop::bare(Start::default()).await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;

    let first = OWNER.install(&mut migrator, TERM).await?;
    assert_eq!(
        first.applied,
        [
            "0001_entries",
            "0002_capture",
            "0003_months",
            "0004_checks",
            "0005_strike",
            "0006_rights",
            "0007_harden_personal_key_bulk"
        ]
    );
    assert_eq!(
        first.rotation,
        Rotation::default(),
        "the months are made by the installation itself"
    );
    let months: i64 = one(
        &mut operator,
        "SELECT count(*) FROM pg_inherits WHERE inhparent = 'action_log.entries'::regclass",
    )
    .await?;
    assert_eq!(months, 5);
    // Everything belongs to the role that was named, and nothing is open to every role.
    let foreign: i64 = one(&mut operator, "
        SELECT (SELECT count(*) FROM pg_class c WHERE c.relnamespace = 'action_log'::regnamespace AND pg_get_userbyid(c.relowner) <> 'shop_audit')
             + (SELECT count(*) FROM pg_proc p WHERE p.pronamespace = 'action_log'::regnamespace AND pg_get_userbyid(p.proowner) <> 'shop_audit')
             + (SELECT count(*) FROM pg_proc p WHERE p.pronamespace = 'action_log'::regnamespace AND has_function_privilege('public', p.oid, 'EXECUTE'))
             + (SELECT count(*) FROM pg_class c WHERE c.relnamespace = 'action_log'::regnamespace AND c.relkind IN ('r', 'p') AND c.relacl IS NOT NULL)").await?;
    assert_eq!(foreign, 0);
    let who: String = one(&mut migrator, "SELECT current_user::text").await?;
    assert_eq!(who, "shop_migrator", "the connection is its caller's again");

    let again = OWNER.install(&mut migrator, TERM).await?;
    assert_eq!(
        again,
        Installed {
            applied: vec![],
            rotation: Rotation::default()
        }
    );
    // The log says once who set the term. Installing with another term changes it, and says so.
    let two_years = NonZeroU16::new(24).ok_or("twenty-four")?;
    let later = Owner {
        cause: LogCause {
            actor: "system:deploy",
            request_id: "deploy-2",
            action: "log_install",
        },
        ..OWNER
    };
    later.install(&mut migrator, two_years).await?;
    let told: Vec<_> = entries(&mut operator, "subject = 'action_log.settings'")
        .await?
        .into_iter()
        .map(|entry| {
            (
                entry["op"].clone(),
                entry["actor"].clone(),
                entry["new_values"].clone(),
                entry["tenant_id"].clone(),
            )
        })
        .collect();
    assert_eq!(
        told,
        [
            (
                "insert".into(),
                "system:migration".into(),
                serde_json::json!({"keep_months": 36, "only_row": true}),
                serde_json::Value::Null
            ),
            (
                "update".into(),
                "system:deploy".into(),
                serde_json::json!({"keep_months": 24}),
                serde_json::Value::Null
            ),
        ]
    );
    assert_eq!(
        one::<i64>(&mut operator, "SELECT count(*) FROM action_log.migrations").await?,
        7
    );
    Ok(())
}

#[tokio::test]
async fn an_installation_is_whole_or_not_at_all() -> TestResult {
    let shop = Shop::bare(Start::default()).await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;
    let there = "SELECT count(*) FROM pg_namespace WHERE nspname = 'action_log'";

    // The last step of an installation writes the term, and that needs a cause like every write.
    let nobody = Owner {
        cause: LogCause {
            actor: "",
            ..OWNER.cause
        },
        ..OWNER
    };
    assert!(matches!(
        nobody.install(&mut migrator, TERM).await,
        Err(Error::Refused {
            refusal: Refusal::CauseMissing,
            ..
        })
    ));
    assert_eq!(
        one::<i64>(&mut operator, there).await?,
        0,
        "nothing is left of the seven files that had run"
    );
    // A login that may not take the role of the owner installs nothing.
    let mut login = shop.login().await?;
    assert!(matches!(
        OWNER.install(&mut login, TERM).await,
        Err(Error::Database(_))
    ));
    assert_eq!(one::<i64>(&mut operator, there).await?, 0);

    OWNER.install(&mut migrator, TERM).await?;
    // A file that has run is never changed. If the build holds another text than the one that ran, it stops.
    run(
        &mut operator,
        "UPDATE action_log.migrations SET checksum = 'another text' WHERE version = 2",
    )
    .await?;
    assert!(matches!(
        OWNER.install(&mut migrator, TERM).await,
        Err(Error::MigrationChanged {
            name: "0002_capture"
        })
    ));
    Ok(())
}

#[tokio::test]
async fn a_schema_of_somebody_else_is_not_taken() -> TestResult {
    let shop = Shop::bare(Start::default()).await?;
    let mut migrator = shop.migrator().await?;
    let mut operator = shop.operator().await?;

    // The name is taken by another role.
    run(&mut operator, "CREATE SCHEMA action_log").await?;
    match OWNER.install(&mut migrator, TERM).await {
        Err(Error::ForeignSchema { reason }) => {
            assert_eq!(reason, "it belongs to the role shop_operator")
        }
        other => return Err(format!("installed over it: {other:?}").into()),
    }
    // It belongs to the right role and holds something that is not the log.
    run(
        &mut operator,
        "ALTER SCHEMA action_log OWNER TO shop_audit; CREATE TABLE action_log.entries (note text)",
    )
    .await?;
    match OWNER.install(&mut migrator, TERM).await {
        Err(Error::ForeignSchema { reason }) => assert_eq!(
            reason,
            "it holds objects, and the journal of the log is not among them"
        ),
        other => return Err(format!("installed over it: {other:?}").into()),
    }
    assert_eq!(
        one::<i64>(
            &mut operator,
            "SELECT count(*) FROM pg_class WHERE relnamespace = 'action_log'::regnamespace"
        )
        .await?,
        1,
        "nothing was added to it"
    );

    // An empty schema that an operator made for the owner beforehand is the log's.
    run(&mut operator, "DROP TABLE action_log.entries").await?;
    let installed = OWNER.install(&mut migrator, TERM).await?;
    assert_eq!(installed.applied.len(), 7);
    assert_eq!(
        month(&mut operator, 0).await?.len(),
        "entries_2026_12".len()
    );
    Ok(())
}
