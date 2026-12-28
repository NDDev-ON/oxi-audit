//! The daily work on the months of the log.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row as _};

use crate::error::Error;

/// What one rotation did. Nothing here is dropped without being named.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rotation {
    /// The months it made, by the names of their partitions.
    pub created: Vec<String>,
    /// The rows it moved out of the default partition into their months.
    pub moved: i64,
    /// The months it dropped because they are older than the term. Each left a note in the log.
    pub dropped: Vec<String>,
    /// The rows still in the default partition. More than none means a month had no partition
    /// and this run could not repair it.
    pub default_rows: i64,
    /// The run could not get a lock in a few seconds and stopped. The next run goes on.
    pub gave_up: bool,
}

impl Rotation {
    pub(crate) fn from_row(row: &PgRow) -> Result<Self, Error> {
        Ok(Self {
            created: row.try_get("created")?,
            moved: row.try_get("moved")?,
            dropped: row.try_get("dropped")?,
            default_rows: row.try_get("default_rows")?,
            gave_up: row.try_get("gave_up")?,
        })
    }

    /// Raises the alarm of the log. The events have fixed names and carry counts, never a value
    /// of an entry.
    pub(crate) fn report(&self) {
        if self.default_rows > 0 {
            tracing::error!(
                rows = self.default_rows,
                "action_log.default_partition_filled"
            );
        }
        if self.gave_up {
            tracing::warn!("action_log.rotation_gave_up");
        }
        for month in &self.dropped {
            tracing::info!(month, "action_log.month_dropped");
        }
    }
}

/// Makes the months ahead, moves rows that waited in the default partition into their month,
/// and drops the months that are older than the term of the owner.
///
/// A worker of the product calls this once a day, inside a transaction that names its cause
/// (actor, request and action; no tenant), under a role the owner gave the right to with
/// [`Grant::Rotation`](crate::Grant::Rotation). The caller cannot name a term: it is the owner's.
///
/// Making a month waits for writes into the default partition, and dropping one waits for every
/// open transaction that wrote to the log, while new writes wait behind it. So the call waits a
/// few seconds for a lock and then stops, with [`Rotation::gave_up`] set. That is no error: what
/// it did until then stays, and the next call goes on.
///
/// Rows in the default partition after the run raise the event
/// `action_log.default_partition_filled` at level error.
///
/// # Errors
///
/// A refusal of the log (no cause, no term) or an error of the database.
pub async fn rotate(conn: &mut PgConnection) -> Result<Rotation, Error> {
    let row = sqlx::query(
        "SELECT created, moved, dropped, default_rows, gave_up FROM action_log.rotate()",
    )
    .fetch_one(&mut *conn)
    .await?;
    let rotation = Rotation::from_row(&row)?;
    rotation.report();
    Ok(rotation)
}
