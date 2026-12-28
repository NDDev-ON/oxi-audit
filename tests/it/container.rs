//! The servers of the tests clean up after themselves, also when nobody is left to do it.

use std::time::{Duration, Instant};

use crate::support::{Server, Start, TestResult};

#[tokio::test]
async fn a_container_ends_itself_when_its_time_is_over() -> TestResult {
    let life = Duration::from_secs(8);
    let started = Instant::now();
    let server = Server::start(Start {
        life,
        on_disk: false,
    })?;
    drop(server.ready().await?);
    assert!(server.exists()?, "it lives while its time runs");

    // Nothing removes it here: the value stays alive, as if the test run had been killed.
    let give_up = started + life + Duration::from_secs(40);
    while server.exists()? {
        assert!(
            Instant::now() < give_up,
            "the container {} is still there",
            server.id()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        started.elapsed() >= life,
        "it ended by its clock and not before"
    );
    Ok(())
}

#[tokio::test]
async fn a_container_is_removed_with_its_test() -> TestResult {
    let server = Server::start(Start::default())?;
    let mut operator = server.ready().await?;
    // Shown with `--nocapture`: which server the tests ran on.
    let version: String = sqlx::query_scalar("SELECT version()")
        .fetch_one(&mut operator)
        .await?;
    println!("the tests run on {version}");
    drop(operator);
    let id = server.id().to_owned();
    drop(server);
    let out = std::process::Command::new("docker")
        .args([
            "ps",
            "-a",
            "-q",
            "--no-trunc",
            "--filter",
            &format!("id={id}"),
        ])
        .output()?;
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "");
    Ok(())
}
