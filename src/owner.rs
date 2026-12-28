//! What only the owner of the log does: install it, set its term, hand out rights, strike a column.

use std::num::NonZeroU16;

use sqlx::{AssertSqlSafe, Connection as _, PgConnection, Postgres, Row as _, Transaction};

use crate::error::Error;
use crate::migrations::MIGRATIONS;
use crate::read::Scope;
use crate::rotate::Rotation;
use crate::settings;

/// Who works on the log itself, by which request, doing what.
///
/// It has no tenant: the log belongs to none. The entries these calls leave (the term that was
/// set, a month that was dropped, a column that was struck) stand without one.
#[derive(Debug, Clone, Copy)]
pub struct LogCause<'a> {
    /// Who acts, for example `system:migration`.
    pub actor: &'a str,
    /// The run or request this belongs to.
    pub request_id: &'a str,
    /// What is being done, as a name.
    pub action: &'a str,
}

/// The role that owns the log, and the cause of what is done in its name.
///
/// Nobody logs in with the owner role. A connection that calls these functions belongs to a
/// role that may take it (`GRANT owner TO migrator WITH INHERIT FALSE, SET TRUE`). Each call is
/// one transaction of its own that takes the role, does its work and ends: the connection is the
/// caller's again afterwards, whatever happened.
#[derive(Debug, Clone, Copy)]
pub struct Owner<'a> {
    /// The name of the owner role.
    pub role: &'a str,
    /// Stands in every entry these calls leave.
    pub cause: LogCause<'a>,
}

/// A right the owner hands to a role of the product. See `migrations/0006_rights.sql`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant<'a> {
    /// The role that owns the tables of the product may put a table under the log.
    Tracking(&'a str),
    /// The role may write a note.
    Notes(&'a str),
    /// The role may read entries of the given scope.
    Reading(&'a str, Scope),
    /// The role may run the daily rotation.
    Rotation(&'a str),
    /// The role may change rows of several tenants in one transaction.
    ManyTenants(&'a str),
}

/// What an installation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The files of the log's SQL that ran now. Empty when the log was up to date.
    pub applied: Vec<&'static str>,
    /// The first rotation: the months it made.
    pub rotation: Rotation,
}

impl Owner<'_> {
    /// Installs the log or brings it up to date, sets its term and makes the months.
    ///
    /// `keep_months` is how long entries live: the running month and that many months before it
    /// stay, older months are dropped by [`rotate`](crate::rotate). There is no default. The
    /// number is stored with the log and can be changed with [`Owner::set_retention`] or by
    /// installing again with another one; `install` makes upcoming months and moves rows waiting
    /// in the default partition without dropping existing months.
    ///
    /// The schema `action_log` is made if it is missing, which needs the right to create a schema
    /// in the database. A schema of that name which belongs to another role, or holds objects and
    /// none of this log, is refused: the name is fixed and cannot be shared.
    ///
    /// # Errors
    ///
    /// [`Error::ForeignSchema`], [`Error::MigrationChanged`], a refusal of the log, or an error of
    /// the database. Nothing is left half done: the whole call is one transaction.
    pub async fn install(
        &self,
        conn: &mut PgConnection,
        keep_months: NonZeroU16,
    ) -> Result<Installed, Error> {
        let mut tx = conn.begin().await?;
        let saved = SavedContext::capture(&mut tx).await?;
        // One installer at a time: two programs of one product may start together.
        sqlx::query("SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended($1, 0))")
            .bind(settings::SCHEMA)
            .execute(&mut *tx)
            .await?;
        self.claim_schema(&mut tx).await?;
        self.take_role(&mut tx).await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS action_log.migrations (
                version    integer PRIMARY KEY,
                name       text NOT NULL,
                checksum   text NOT NULL,
                applied_at timestamptz NOT NULL DEFAULT pg_catalog.now())",
        )
        .execute(&mut *tx)
        .await?;
        let mut applied = Vec::new();
        for migration in MIGRATIONS {
            let same: Option<bool> = sqlx::query_scalar(
                "SELECT checksum = pg_catalog.encode(pg_catalog.sha256(pg_catalog.convert_to($2, 'UTF8')), 'hex')
                 FROM action_log.migrations WHERE version = $1",
            )
            .bind(migration.version)
            .bind(migration.sql)
            .fetch_optional(&mut *tx)
            .await?;
            match same {
                Some(true) => {}
                Some(false) => {
                    return Err(Error::MigrationChanged {
                        name: migration.name,
                    });
                }
                None => {
                    sqlx::raw_sql(migration.sql).execute(&mut *tx).await?;
                    sqlx::query(
                        "INSERT INTO action_log.migrations (version, name, checksum)
                         VALUES ($1, $2, pg_catalog.encode(pg_catalog.sha256(pg_catalog.convert_to($3, 'UTF8')), 'hex'))",
                    )
                    .bind(migration.version)
                    .bind(migration.name)
                    .bind(migration.sql)
                    .execute(&mut *tx)
                    .await?;
                    applied.push(migration.name);
                }
            }
        }

        sqlx::query("SELECT action_log.set_retention($1)")
            .bind(i32::from(keep_months.get()))
            .execute(&mut *tx)
            .await?;
        let rotation = Rotation::from_row(
            &sqlx::query(
                "SELECT created, moved, dropped, default_rows, gave_up FROM action_log.rotate_at(pg_catalog.now(), false)",
            )
            .fetch_one(&mut *tx)
            .await?,
        )?;
        saved.restore(&mut tx).await?;
        tx.commit().await?;
        rotation.report();
        Ok(Installed { applied, rotation })
    }

    /// Changes how long entries are kept. The log notes who changed it, from what to what.
    ///
    /// A shorter term takes effect at the next rotation, which then drops the months that are
    /// older. That cannot be taken back.
    ///
    /// # Errors
    ///
    /// A refusal of the log or an error of the database.
    pub async fn set_retention(
        &self,
        conn: &mut PgConnection,
        keep_months: NonZeroU16,
    ) -> Result<(), Error> {
        let mut tx = conn.begin().await?;
        let saved = SavedContext::capture(&mut tx).await?;
        self.take_role(&mut tx).await?;
        sqlx::query("SELECT action_log.set_retention($1)")
            .bind(i32::from(keep_months.get()))
            .execute(&mut *tx)
            .await?;
        saved.restore(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Hands rights to roles of the product. Giving a right twice changes nothing.
    ///
    /// # Errors
    ///
    /// An error of the database, for example when a role does not exist.
    pub async fn grant(&self, conn: &mut PgConnection, grants: &[Grant<'_>]) -> Result<(), Error> {
        let mut tx = conn.begin().await?;
        let saved = SavedContext::capture(&mut tx).await?;
        self.take_role(&mut tx).await?;
        for grant in grants {
            let (call, role) = match grant {
                Grant::Tracking(role) => ("SELECT action_log.grant_tracking($1::regrole)", role),
                Grant::Notes(role) => ("SELECT action_log.grant_notes($1::regrole)", role),
                Grant::Reading(role, Scope::Tenant) => (
                    "SELECT action_log.grant_reading($1::regrole, 'tenant')",
                    role,
                ),
                Grant::Reading(role, Scope::Shared) => (
                    "SELECT action_log.grant_reading($1::regrole, 'shared')",
                    role,
                ),
                Grant::Rotation(role) => ("SELECT action_log.grant_rotation($1::regrole)", role),
                Grant::ManyTenants(role) => {
                    ("SELECT action_log.grant_many_tenants($1::regrole)", role)
                }
            };
            sqlx::query(call).bind(*role).execute(&mut *tx).await?;
        }
        saved.restore(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Removes a column from `old_values` and `new_values` and returns the number of entries
    /// changed. Each affected entry keeps `changed` and records the column in `struck`.
    /// The operation leaves a note with the count.
    ///
    /// Use the table and column names as recorded in the log, even if they have since been
    /// dropped. Remove the `log: safe` mark first. A currently tracked key cannot be struck
    /// (`AL022`).
    ///
    /// Never track personal data as a key. `action_log.sealed()` protects record identity,
    /// so this operation never changes `subject_id`. After re-tracking with a surrogate key,
    /// a strike can remove the former key from the two value fields. Historical `subject_id`
    /// values remain until [`rotate`](crate::rotate) drops their expired monthly partitions.
    ///
    /// Use PostgreSQL's default `READ COMMITTED` isolation, including in an outer transaction.
    /// At `REPEATABLE READ`, waiting for a table lock does not refresh an existing snapshot,
    /// so a strike can miss entries committed by a writer it waited for.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotStruck`](crate::Refusal::NotStruck), another refusal of the log, or an error
    /// of the database.
    pub async fn strike(
        &self,
        conn: &mut PgConnection,
        subject: &str,
        column: &str,
    ) -> Result<u64, Error> {
        let mut tx = conn.begin().await?;
        let saved = SavedContext::capture(&mut tx).await?;
        // Drain concurrent writers on the living product table before taking the log owner role
        // (same lock order as DML: product table first, then action_log.entries in strike()).
        // PostgreSQL SHARE lock requires UPDATE, DELETE, TRUNCATE, or MAINTAIN on the table plus
        // USAGE on its schema; callers without those privileges skip this pre-lock and rely on
        // action_log.strike()'s SHARE ROW EXCLUSIVE lock on action_log.entries.
        let lock_sql: Option<String> = sqlx::query_scalar(
            "SELECT pg_catalog.format('LOCK TABLE %I.%I IN SHARE MODE', n.nspname, c.relname)
             FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE pg_catalog.format('%I.%I', n.nspname, c.relname) = $1
               AND c.relkind IN ('r', 'p')
               AND pg_catalog.has_schema_privilege(n.oid, 'USAGE')
               AND pg_catalog.has_table_privilege(c.oid, 'UPDATE, DELETE, TRUNCATE, MAINTAIN')",
        )
        .bind(subject)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(sql) = lock_sql {
            sqlx::query(AssertSqlSafe(sql)).execute(&mut *tx).await?;
        }
        self.take_role(&mut tx).await?;
        let struck: i64 = sqlx::query_scalar("SELECT action_log.strike($1, $2)")
            .bind(subject)
            .bind(column)
            .fetch_one(&mut *tx)
            .await?;
        saved.restore(&mut tx).await?;
        tx.commit().await?;
        u64::try_from(struck).map_err(|_| Error::Entry("a count below zero".to_owned()))
    }

    /// Makes the schema, or proves that the one that is there is this log's.
    async fn claim_schema(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
        let found = sqlx::query(
            "SELECT pg_catalog.pg_get_userbyid(n.nspowner) AS owner,
                    (SELECT pg_catalog.count(*) FROM pg_catalog.pg_class c
                       JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND NOT a.attisdropped
                      WHERE c.relnamespace = n.oid AND c.relname = 'migrations'
                        AND a.attname IN ('version', 'name', 'checksum', 'applied_at')) = 4 AS has_journal,
                    EXISTS (SELECT FROM pg_catalog.pg_class c WHERE c.relnamespace = n.oid)
                      OR EXISTS (SELECT FROM pg_catalog.pg_proc p WHERE p.pronamespace = n.oid)
                      OR EXISTS (SELECT FROM pg_catalog.pg_type t WHERE t.typnamespace = n.oid) AS has_objects
             FROM pg_catalog.pg_namespace n WHERE n.nspname = $1",
        )
        .bind(settings::SCHEMA)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(found) = found else {
            let create: String = sqlx::query_scalar(
                "SELECT pg_catalog.format('CREATE SCHEMA %I AUTHORIZATION %I', $1, $2)",
            )
            .bind(settings::SCHEMA)
            .bind(self.role)
            .fetch_one(&mut **tx)
            .await?;
            sqlx::query(AssertSqlSafe(create))
                .execute(&mut **tx)
                .await?;
            return Ok(());
        };
        let owner: String = found.try_get("owner")?;
        if owner != self.role {
            return Err(Error::ForeignSchema {
                reason: format!("it belongs to the role {owner}"),
            });
        }
        let has_journal: bool = found.try_get("has_journal")?;
        let has_objects: bool = found.try_get("has_objects")?;
        if has_objects && !has_journal {
            return Err(Error::ForeignSchema {
                reason: "it holds objects, and the journal of the log is not among them".to_owned(),
            });
        }
        Ok(())
    }

    /// Takes the owner role and names the cause, both for this transaction only.
    async fn take_role(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
        sqlx::query(
            "SELECT pg_catalog.set_config('role', $1, true), pg_catalog.set_config($2, $3, true),
                    pg_catalog.set_config($4, $5, true), pg_catalog.set_config($6, $7, true),
                    pg_catalog.set_config($8, '', true), pg_catalog.set_config($9, '', true)",
        )
        .bind(self.role)
        .bind(settings::ACTOR)
        .bind(self.cause.actor)
        .bind(settings::REQUEST_ID)
        .bind(self.cause.request_id)
        .bind(settings::ACTION)
        .bind(self.cause.action)
        .bind(settings::TENANT_ID)
        .bind(settings::SCOPE)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

/// Caller role and cause settings captured before switching to the owner role, so nested
/// transactions (`SAVEPOINT` / `RELEASE SAVEPOINT`) never leak `log_owner` or `LogCause`.
struct SavedContext {
    role: String,
    tenant_id: String,
    actor: String,
    request_id: String,
    action: String,
    scope: String,
}

impl SavedContext {
    async fn capture(tx: &mut Transaction<'_, Postgres>) -> Result<Self, Error> {
        let row = sqlx::query(
            "SELECT pg_catalog.current_setting('role') AS role,
                    COALESCE(pg_catalog.current_setting($1, true), '') AS tenant_id,
                    COALESCE(pg_catalog.current_setting($2, true), '') AS actor,
                    COALESCE(pg_catalog.current_setting($3, true), '') AS request_id,
                    COALESCE(pg_catalog.current_setting($4, true), '') AS action,
                    COALESCE(pg_catalog.current_setting($5, true), '') AS scope",
        )
        .bind(settings::TENANT_ID)
        .bind(settings::ACTOR)
        .bind(settings::REQUEST_ID)
        .bind(settings::ACTION)
        .bind(settings::SCOPE)
        .fetch_one(&mut **tx)
        .await?;
        Ok(Self {
            role: row.try_get("role")?,
            tenant_id: row.try_get("tenant_id")?,
            actor: row.try_get("actor")?,
            request_id: row.try_get("request_id")?,
            action: row.try_get("action")?,
            scope: row.try_get("scope")?,
        })
    }

    async fn restore(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
        sqlx::query(
            "SELECT pg_catalog.set_config('role', $1, true),
                    pg_catalog.set_config($2, $3, true),
                    pg_catalog.set_config($4, $5, true),
                    pg_catalog.set_config($6, $7, true),
                    pg_catalog.set_config($8, $9, true),
                    pg_catalog.set_config($10, $11, true)",
        )
        .bind(&self.role)
        .bind(settings::TENANT_ID)
        .bind(&self.tenant_id)
        .bind(settings::ACTOR)
        .bind(&self.actor)
        .bind(settings::REQUEST_ID)
        .bind(&self.request_id)
        .bind(settings::ACTION)
        .bind(&self.action)
        .bind(settings::SCOPE)
        .bind(&self.scope)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}
