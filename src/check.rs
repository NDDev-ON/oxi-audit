//! Two questions about the state of the log.

use sqlx::{PgConnection, Row as _};

use crate::error::Error;

/// One thing that is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// A short code that stays the same between versions, for example `not_tracked`.
    pub code: String,
    /// The table, function or database it is about.
    pub subject: String,
    /// Words for a developer.
    pub detail: String,
}

/// Names every table whose changes would not be logged, and why.
///
/// A product runs this in a test of its own schema and expects nothing, or a short list it
/// holds itself with a reason for each table. Without `schemas` it looks at every schema but the
/// system's and the log's own; with it, at the schemas whose name matches the pattern.
///
/// The codes are `not_tracked` and `partition_open`: see `migrations/0004_checks.sql`.
///
/// # Errors
///
/// An error of the database.
pub async fn untracked(
    conn: &mut PgConnection,
    schemas: Option<&str>,
) -> Result<Vec<Problem>, Error> {
    let rows = sqlx::query("SELECT code, subject, detail FROM action_log.untracked($1)")
        .bind(schemas)
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(problem).collect()
}

/// Names what else is wrong around the log: rights that stand open again after a restore, rows
/// in the default partition, a missing month, a table whose key or tenant no longer fits.
///
/// The codes are listed in `migrations/0004_checks.sql`.
///
/// # Errors
///
/// An error of the database.
pub async fn problems(conn: &mut PgConnection) -> Result<Vec<Problem>, Error> {
    let rows = sqlx::query("SELECT code, subject, detail FROM action_log.problems()")
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(problem).collect()
}

fn problem(row: &sqlx::postgres::PgRow) -> Result<Problem, Error> {
    Ok(Problem {
        code: row.try_get("code")?,
        subject: row.try_get("subject")?,
        detail: row.try_get("detail")?,
    })
}
