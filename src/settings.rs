//! The names this crate shares with the code that opens a transaction.
//!
//! The log learns who changes a row from five settings of the transaction. Whoever opens the
//! transaction sets them, for example with `set_config(name, value, true)`, and the functions of
//! the schema read them. These names are the whole contract between the two sides.

/// The schema that holds the log. The name is fixed.
pub const SCHEMA: &str = "action_log";

/// For which tenant the transaction works: a UUID. Every row a statement touches has to belong
/// to it, and a reader sees the entries of this tenant.
pub const TENANT_ID: &str = "app.tenant_id";

/// Who acts, in the words of the program: a person, a service, a job.
pub const ACTOR: &str = "app.actor";

/// The request that caused the change. The same number in the telemetry of the product leads
/// from an entry to its trace.
pub const REQUEST_ID: &str = "app.request_id";

/// What is being done, as a name: `orders_cancel`.
pub const ACTION: &str = "app.action";

/// Says on purpose that the transaction works over several tenants. It counts only under a role
/// that was given the right with `action_log.grant_many_tenants`.
pub const SCOPE: &str = "app.scope";

/// The one value of [`SCOPE`] that the log knows.
pub const MANY_TENANTS: &str = "many-tenants";

/// Every setting the log reads. A pool that hands a connection on clears all of them.
pub const ALL: [&str; 5] = [TENANT_ID, ACTOR, REQUEST_ID, ACTION, SCOPE];

/// The longest [`ACTOR`], [`REQUEST_ID`] or [`ACTION`] an entry takes, in characters. A longer one
/// is refused with the change it came with, so a program keeps its own limits at or below this.
pub const LONGEST: usize = 255;

#[cfg(test)]
mod tests {
    use super::{ALL, MANY_TENANTS};
    use crate::migrations::MIGRATIONS;

    /// The names of the settings stand in the SQL and here. This fails when the two differ.
    #[test]
    fn the_sql_reads_exactly_these_settings() {
        let opening = "current_setting('app.";
        let mut read_by_sql: Vec<String> = Vec::new();
        for migration in MIGRATIONS {
            let mut rest = migration.sql;
            while let Some(at) = rest.find(opening) {
                let name = &rest[at + "current_setting('".len()..];
                let end = name.find('\'').unwrap_or(name.len());
                read_by_sql.push(name[..end].to_owned());
                rest = &name[end..];
            }
        }
        read_by_sql.sort();
        read_by_sql.dedup();
        let mut named_here: Vec<String> = ALL.iter().map(|name| (*name).to_owned()).collect();
        named_here.sort();
        assert_eq!(read_by_sql, named_here);
        assert!(
            MIGRATIONS
                .iter()
                .any(|migration| migration.sql.contains(&format!("= '{MANY_TENANTS}'")))
        );
    }
}
