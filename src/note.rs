//! An entry for what changes no row.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::Error;

/// What a note says beside the cause of its transaction.
///
/// Every part is a name or a number. A note has no place for a sentence, because no entry can be
/// cleaned afterwards: a subject, a key and each name are letters, digits and `_ . : -`.
#[derive(Debug, Clone, Copy)]
pub struct Note<'a> {
    /// What kind of record it is about, usually `schema.table`.
    pub subject: &'a str,
    /// The key of the one record, if it is about one.
    pub key: Option<&'a str>,
    /// How many records: the size of an export, or 1.
    pub row_count: i64,
    /// Names that belong to it: the columns that were shown, the format of an export.
    pub names: &'a [&'a str],
}

/// Writes a note into the log: somebody opened a record, somebody exported a list.
///
/// The database sees changes by itself and does not see reading. Where a product has to know
/// who looked, the code says so with this call, in the transaction of the request. The cause is
/// the one of that transaction, tenant included. Returns the id of the entry.
///
/// # Errors
///
/// [`Refusal::CauseMissing`](crate::Refusal::CauseMissing),
/// [`Refusal::NoteMalformed`](crate::Refusal::NoteMalformed), or an error of the database.
pub async fn note(conn: &mut PgConnection, note: &Note<'_>) -> Result<Uuid, Error> {
    let names = (!note.names.is_empty()).then_some(note.names);
    let id = sqlx::query_scalar("SELECT action_log.note($1, $2, $3, $4)")
        .bind(note.subject)
        .bind(note.key)
        .bind(note.row_count)
        .bind(names)
        .fetch_one(&mut *conn)
        .await?;
    Ok(id)
}
