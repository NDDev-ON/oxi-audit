//! Reading the log, a page at a time.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, PgConnection, Row as _};
use uuid::Uuid;

use crate::error::Error;
use crate::settings;

/// The most entries one page takes.
pub const MAX_PAGE: u32 = 200;

/// Whose entries a reader asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// The entries of the tenant that the transaction names.
    Tenant,
    /// The entries that belong to no tenant: changes of tables the product tracks without one,
    /// and what the log notes about itself.
    Shared,
}

/// What an entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    /// A row was inserted.
    Insert,
    /// A row was updated.
    Update,
    /// A row was deleted.
    Delete,
    /// Something that changed no row, said with [`note`](crate::note) or by the log itself.
    Note,
}

impl Op {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "insert" => Some(Self::Insert),
            "update" => Some(Self::Update),
            "delete" => Some(Self::Delete),
            "note" => Some(Self::Note),
            _ => None,
        }
    }
}

/// One entry of the log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The id of the entry, ordered by time.
    pub id: Uuid,
    /// When the database wrote it.
    pub at: DateTime<Utc>,
    /// The number of the transaction: entries of one transaction share it.
    pub transaction: u64,
    /// The tenant of the changed row. `None` for an entry that belongs to no tenant.
    pub tenant_id: Option<Uuid>,
    /// Who acted, as the transaction said it.
    pub actor: String,
    /// The request that caused it.
    pub request_id: String,
    /// What was being done.
    pub action: String,
    /// The database role the statement ran as.
    pub db_role: String,
    /// The kind of entry.
    pub op: Op,
    /// The table, as `schema.table`.
    pub subject: String,
    /// The key of the row. `None` in a summary of many rows. A key of several columns is a JSON
    /// object of them.
    pub subject_id: Option<String>,
    /// How many rows the entry stands for: 1, or the count of a summary.
    pub row_count: i64,
    /// The names of all changed columns.
    pub changed: Vec<String>,
    /// The values before, only of columns that are marked `log: safe` and of the key.
    pub old_values: Option<serde_json::Value>,
    /// The values after, under the same rule.
    pub new_values: Option<serde_json::Value>,
    /// The columns whose values were taken out of this entry afterwards.
    pub struck: Vec<String>,
}

/// Where a page ended. Opaque: hand it back to get the next page.
///
/// As text it is safe to put into a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    at: DateTime<Utc>,
    id: Uuid,
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.at.timestamp_micros(), self.id.simple())
    }
}

impl FromStr for Cursor {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (micros, id) = text.split_once('.').ok_or(Error::Cursor)?;
        let micros: i64 = micros.parse().map_err(|_| Error::Cursor)?;
        Ok(Self {
            at: DateTime::from_timestamp_micros(micros).ok_or(Error::Cursor)?,
            id: Uuid::try_parse(id).map_err(|_| Error::Cursor)?,
        })
    }
}

/// A page of entries, newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// The entries, newest first.
    pub entries: Vec<Entry>,
    /// Where to go on. `None` after the last page.
    pub next: Option<Cursor>,
}

/// The latest entries, newest first.
///
/// For [`Scope::Tenant`] the tenant is the one the transaction names in its settings; the
/// function takes no tenant, so a caller cannot ask for another one. The database enforces the
/// same with a row rule, for any query.
///
/// An entry gets its time when it is written and becomes visible when its transaction commits.
/// A reader that follows the log live can therefore see an entry appear behind a page it has
/// already read.
///
/// # Errors
///
/// [`Error::PageSize`], or an error of the database: a role that was not given the right to
/// read gets `permission denied`.
pub async fn latest(
    conn: &mut PgConnection,
    scope: Scope,
    after: Option<Cursor>,
    limit: u32,
) -> Result<Page, Error> {
    page(conn, scope, None, after, limit).await
}

/// The entries of one record, newest first: its table as `schema.table` and its key as the log
/// writes it.
///
/// It reads through an index of its own and does not walk the log of the tenant.
///
/// # Errors
///
/// As [`latest`].
pub async fn of_record(
    conn: &mut PgConnection,
    scope: Scope,
    subject: &str,
    subject_id: &str,
    after: Option<Cursor>,
    limit: u32,
) -> Result<Page, Error> {
    page(conn, scope, Some((subject, subject_id)), after, limit).await
}

async fn page(
    conn: &mut PgConnection,
    scope: Scope,
    record: Option<(&str, &str)>,
    after: Option<Cursor>,
    limit: u32,
) -> Result<Page, Error> {
    if limit == 0 || limit > MAX_PAGE {
        return Err(Error::PageSize {
            asked: limit,
            max: MAX_PAGE,
        });
    }

    // Built from fixed pieces only: every value travels as a parameter.
    let mut number = 0_u8;
    let mut parameter = || {
        number += 1;
        number
    };
    let mut sql = String::from(
        "SELECT e.id, e.at, e.xact::text AS xact, e.tenant_id, e.actor, e.request_id, e.action, e.db_role, e.op,
                e.subject, e.subject_id, e.row_count, e.changed, e.old_values::text AS old_values,
                e.new_values::text AS new_values, e.struck
         FROM action_log.entries e WHERE ",
    );
    match scope {
        Scope::Tenant => sql.push_str(&format!(
            "e.tenant_id = NULLIF(pg_catalog.current_setting(${}, true), '')::uuid",
            parameter()
        )),
        Scope::Shared => sql.push_str("e.tenant_id IS NULL"),
    }
    if record.is_some() {
        sql.push_str(&format!(
            " AND e.subject = ${} AND e.subject_id = ${}",
            parameter(),
            parameter()
        ));
    }
    if after.is_some() {
        sql.push_str(&format!(
            " AND (e.at, e.id) < (${}, ${})",
            parameter(),
            parameter()
        ));
    }
    sql.push_str(&format!(
        " ORDER BY e.at DESC, e.id DESC LIMIT ${}",
        parameter()
    ));

    let mut query = sqlx::query(AssertSqlSafe(sql));
    if scope == Scope::Tenant {
        query = query.bind(settings::TENANT_ID);
    }
    if let Some((subject, subject_id)) = record {
        query = query.bind(subject).bind(subject_id);
    }
    if let Some(cursor) = after {
        query = query.bind(cursor.at).bind(cursor.id);
    }
    // One more than asked: it tells whether a next page exists.
    let rows = query
        .bind(i64::from(limit) + 1)
        .fetch_all(&mut *conn)
        .await?;

    let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut entries = rows.iter().map(entry).collect::<Result<Vec<_>, _>>()?;
    let more = entries.len() > wanted;
    entries.truncate(wanted);
    let next = entries.last().filter(|_| more).map(|last| Cursor {
        at: last.at,
        id: last.id,
    });
    Ok(Page { entries, next })
}

fn entry(row: &PgRow) -> Result<Entry, Error> {
    let op: String = row.try_get("op")?;
    let xact: String = row.try_get("xact")?;
    Ok(Entry {
        id: row.try_get("id")?,
        at: row.try_get("at")?,
        transaction: xact
            .parse()
            .map_err(|_| Error::Entry(format!("the transaction number {xact}")))?,
        tenant_id: row.try_get("tenant_id")?,
        actor: row.try_get("actor")?,
        request_id: row.try_get("request_id")?,
        action: row.try_get("action")?,
        db_role: row.try_get("db_role")?,
        op: Op::parse(&op).ok_or_else(|| Error::Entry(format!("the kind {op}")))?,
        subject: row.try_get("subject")?,
        subject_id: row.try_get("subject_id")?,
        row_count: row.try_get("row_count")?,
        changed: row
            .try_get::<Option<Vec<String>>, _>("changed")?
            .unwrap_or_default(),
        old_values: values(row, "old_values")?,
        new_values: values(row, "new_values")?,
        struck: row
            .try_get::<Option<Vec<String>>, _>("struck")?
            .unwrap_or_default(),
    })
}

fn values(row: &PgRow, column: &str) -> Result<Option<serde_json::Value>, Error> {
    row.try_get::<Option<String>, _>(column)?
        .map(|text| {
            serde_json::from_str(&text).map_err(|error| Error::Entry(format!("{column}: {error}")))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::Cursor;

    #[test]
    fn a_cursor_survives_its_text() {
        let text = "1798300800123456.019b5d1c7f007c0a8b3e2f6a9d4c1e55";
        let cursor: Cursor = text.parse().expect("a cursor");
        assert_eq!(cursor.to_string(), text);
        for wrong in [
            "",
            "1798300800123456",
            "x.019b5d1c7f007c0a8b3e2f6a9d4c1e55",
            "1798300800123456.nobody",
        ] {
            assert!(wrong.parse::<Cursor>().is_err(), "{wrong}");
        }
    }
}
