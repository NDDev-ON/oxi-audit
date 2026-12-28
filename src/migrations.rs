//! The SQL of the log, as it is applied.

/// One file of `migrations/`.
pub(crate) struct Migration {
    pub(crate) version: i32,
    pub(crate) name: &'static str,
    pub(crate) sql: &'static str,
}

macro_rules! migration {
    ($version:literal, $name:literal) => {
        Migration {
            version: $version,
            name: $name,
            sql: include_str!(concat!("../migrations/", $name, ".sql")),
        }
    };
}

/// In the order they run. A file that has run is never changed: a repair is a new file.
pub(crate) const MIGRATIONS: &[Migration] = &[
    migration!(1, "0001_entries"),
    migration!(2, "0002_capture"),
    migration!(3, "0003_months"),
    migration!(4, "0004_checks"),
    migration!(5, "0005_strike"),
    migration!(6, "0006_rights"),
    migration!(7, "0007_harden_personal_key_bulk"),
];
