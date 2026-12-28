//! What can go wrong, in one shape.

/// Why the database refused. Each kind is one SQLSTATE of the class `AL`, raised by a function of
/// the schema. A product maps the kind to its own error and never needs the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Refusal {
    /// The transaction does not say for which tenant, who, by which request or doing what.
    CauseMissing,
    /// `TRUNCATE` of a tracked table: it names no rows and no tenants.
    Truncate,
    /// The statement touches rows of a tenant the transaction did not name.
    ForeignTenant,
    /// Actor, request or action is longer than an entry takes.
    CauseTooLong,
    /// The scope of the transaction has a value the log does not know.
    UnknownScope,
    /// The trigger was not made by `action_log.track`, or stands on a temporary table.
    ForeignTrigger,
    /// Somebody tried to remove entries.
    EntryRemoved,
    /// Somebody tried to change an entry.
    EntryChanged,
    /// The table cannot be put under the log as it is.
    NotTrackable,
    /// A note carried something that is not a short name, or a wrong count.
    NoteMalformed,
    /// The column cannot be struck: it is still marked safe, or it is a key.
    NotStruck,
    /// The owner of the log has set no term, so months are not rotated.
    NoTerm,
}

impl Refusal {
    /// Every kind, for a table of a product's own errors.
    pub const ALL: [Self; 12] = [
        Self::CauseMissing,
        Self::Truncate,
        Self::ForeignTenant,
        Self::CauseTooLong,
        Self::UnknownScope,
        Self::ForeignTrigger,
        Self::EntryRemoved,
        Self::EntryChanged,
        Self::NotTrackable,
        Self::NoteMalformed,
        Self::NotStruck,
        Self::NoTerm,
    ];

    /// The SQLSTATE the database raises for this kind.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::CauseMissing => "AL001",
            Self::Truncate => "AL002",
            Self::ForeignTenant => "AL003",
            Self::CauseTooLong => "AL004",
            Self::UnknownScope => "AL005",
            Self::ForeignTrigger => "AL006",
            Self::EntryRemoved => "AL010",
            Self::EntryChanged => "AL011",
            Self::NotTrackable => "AL020",
            Self::NoteMalformed => "AL021",
            Self::NotStruck => "AL022",
            Self::NoTerm => "AL030",
        }
    }

    /// The kind that belongs to a SQLSTATE, if the log raised it.
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.code() == code)
    }
}

/// Tells whether an error of the database is a refusal of the log.
///
/// A statement of the product fails with an [`sqlx::Error`] when the log refuses it, for example
/// an `UPDATE` in a transaction that names no actor. This reads the kind out of it.
#[must_use]
pub fn refusal(error: &sqlx::Error) -> Option<Refusal> {
    let code = error.as_database_error()?.code()?;
    Refusal::from_code(&code)
}

/// An error of this crate.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The database refused, by a rule of the log.
    #[error("{message}")]
    Refused {
        /// Which rule.
        refusal: Refusal,
        /// The words of the database, for a developer.
        message: String,
    },
    /// A schema with the name of the log exists and is not this crate's.
    #[error("the schema action_log exists and is not this log's: {reason}")]
    ForeignSchema {
        /// What shows that it is another one.
        reason: String,
    },
    /// A file of the log's SQL that has already run differs from the one in this build.
    #[error("the file {name} of the action log ran in another form than this build holds")]
    MigrationChanged {
        /// The file.
        name: &'static str,
    },
    /// A page was asked with a size outside the limits.
    #[error("a page takes from 1 to {max} entries, not {asked}")]
    PageSize {
        /// What the caller asked for.
        asked: u32,
        /// The most a page takes.
        max: u32,
    },
    /// A text is no cursor of this log.
    #[error("not a cursor of the action log")]
    Cursor,
    /// An entry in the database has a form this build cannot read.
    #[error("an entry of the action log cannot be read: {0}")]
    Entry(String),
    /// Any other error of the database or of the connection.
    #[error(transparent)]
    Database(sqlx::Error),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        match refusal(&error) {
            Some(kind) => Self::Refused {
                refusal: kind,
                message: error
                    .as_database_error()
                    .map(|database| database.message().to_owned())
                    .unwrap_or_default(),
            },
            None => Self::Database(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Refusal;
    use crate::migrations::MIGRATIONS;

    /// The codes stand in the SQL and here. This fails when the two differ.
    #[test]
    fn the_sql_raises_exactly_these_codes() {
        let opening = "ERRCODE = 'AL";
        let mut raised: Vec<String> = Vec::new();
        for migration in MIGRATIONS {
            let mut rest = migration.sql;
            while let Some(at) = rest.find(opening) {
                let code = &rest[at + "ERRCODE = '".len()..];
                let end = code.find('\'').unwrap_or(code.len());
                raised.push(code[..end].to_owned());
                rest = &code[end..];
            }
        }
        raised.sort();
        raised.dedup();
        let mut known: Vec<String> = Refusal::ALL
            .iter()
            .map(|kind| kind.code().to_owned())
            .collect();
        known.sort();
        assert_eq!(raised, known);
        for kind in Refusal::ALL {
            assert_eq!(Refusal::from_code(kind.code()), Some(kind));
        }
    }
}
