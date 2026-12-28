//! A real PostgreSQL for every test, and a small product on it.
//!
//! Each test starts a server of its own in a container and removes it when it ends. A container
//! also ends by itself after a quarter of an hour, so that none is left when a run is killed and
//! nothing in this file gets the chance to clean up. A run removes only what it started.

use std::num::NonZeroU16;
use std::process::Command;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use oxi_audit::{Grant, LogCause, Owner, Scope, settings};
use sqlx::{AssertSqlSafe, Connection as _, PgConnection, Postgres, Transaction};
use uuid::Uuid;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The server the tests run on, unless the variable below names another image.
const IMAGE: &str = "postgres:19-alpine";
/// Names another image, to run the same tests on another version of the server.
const IMAGE_VARIABLE: &str = "OXI_AUDIT_TEST_IMAGE";
/// How long a container lives when nobody removes it.
const LIFE: Duration = Duration::from_secs(900);
/// How many containers of one test run exist at the same time.
const AT_ONCE: usize = 4;

const SUPERUSER: &str = "shop_operator";
const DATABASE: &str = "shop";
/// Every role of the tests has this password. The server listens on loopback and lives minutes.
const PASSWORD: &str = "only-for-this-test";

pub const TENANT_A: Uuid = Uuid::from_u128(0xaaaa_aaaa_0000_7000_8000_0000_0000_0001);
pub const TENANT_B: Uuid = Uuid::from_u128(0xbbbb_bbbb_0000_7000_8000_0000_0000_0002);

/// The owner of the log in the tests, and the cause of what the installer does.
pub const OWNER: Owner<'static> = Owner {
    role: "shop_audit",
    cause: LogCause {
        actor: "system:migration",
        request_id: "migration-1",
        action: "log_install",
    },
};

/// The term the tests install with: three years.
pub const TERM: NonZeroU16 = match NonZeroU16::new(36) {
    Some(months) => months,
    None => NonZeroU16::MIN,
};

static RUNNING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// A place among the containers that may run at once.
struct Slot;

impl Slot {
    fn take() -> TestResult<Self> {
        let (count, freed) = &RUNNING;
        let mut running = count
            .lock()
            .map_err(|_| "a test panicked while it held the count")?;
        while *running >= AT_ONCE {
            running = freed
                .wait(running)
                .map_err(|_| "a test panicked while it held the count")?;
        }
        *running += 1;
        Ok(Self)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (count, freed) = &RUNNING;
        if let Ok(mut running) = count.lock() {
            *running -= 1;
        }
        freed.notify_one();
    }
}

/// How a server is started.
#[derive(Clone, Copy)]
pub struct Start {
    /// The container ends itself after this time.
    pub life: Duration,
    /// Data on the disk of the host with the server's own settings, for measuring. Otherwise the
    /// data lies in memory and the server does not wait for the disk.
    pub on_disk: bool,
}

impl Default for Start {
    fn default() -> Self {
        Self {
            life: LIFE,
            on_disk: false,
        }
    }
}

/// One PostgreSQL server in one container.
pub struct Server {
    id: String,
    port: u16,
    _slot: Slot,
}

impl Server {
    pub fn start(how: Start) -> TestResult<Self> {
        let slot = Slot::take()?;
        let name = format!("oxi-audit-test-{}", Uuid::now_v7().simple());
        // The image's own start, with a clock beside it: when the time is over it asks the server
        // to stop until the server is gone, and `--rm` removes the rest.
        let entry = format!(
            "(sleep {}; while kill -INT 1 2>/dev/null; do sleep 1; done) & exec docker-entrypoint.sh \"$@\"",
            how.life.as_secs()
        );
        let mut run = Command::new("docker");
        run.args([
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "--label",
            "oxi-audit-test=1",
        ])
        .args(["-e", &format!("POSTGRES_USER={SUPERUSER}")])
        .args(["-e", &format!("POSTGRES_PASSWORD={PASSWORD}")])
        .args(["-e", &format!("POSTGRES_DB={DATABASE}")])
        .args(["-e", "PGDATA=/var/lib/postgresql/data"])
        .args(["-p", "127.0.0.1:0:5432"]);
        if !how.on_disk {
            run.args(["--tmpfs", "/var/lib/postgresql/data:rw,size=768m"]);
        }
        let image = std::env::var(IMAGE_VARIABLE).unwrap_or_else(|_| IMAGE.to_owned());
        run.args(["--entrypoint", "sh", &image, "-c", &entry, "sh", "postgres"]);
        if !how.on_disk {
            run.args([
                "-c",
                "fsync=off",
                "-c",
                "synchronous_commit=off",
                "-c",
                "full_page_writes=off",
            ])
            .args(["-c", "max_wal_size=128MB", "-c", "min_wal_size=32MB"]);
        }
        let out = run.output()?;
        if !out.status.success() {
            return Err(format!("docker run: {}", String::from_utf8_lossy(&out.stderr)).into());
        }
        // From here on the container is removed when this value is dropped.
        let mut server = Self {
            id: String::from_utf8_lossy(&out.stdout).trim().to_owned(),
            port: 0,
            _slot: slot,
        };
        let out = Command::new("docker")
            .args(["port", &server.id, "5432/tcp"])
            .output()?;
        if !out.status.success() {
            return Err(format!("docker port: {}", String::from_utf8_lossy(&out.stderr)).into());
        }
        server.port = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .and_then(|line| line.trim().rsplit(':').next())
            .ok_or("docker port named no port")?
            .parse()?;
        Ok(server)
    }

    /// The id Docker gave the container.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether Docker still knows the container.
    pub fn exists(&self) -> TestResult<bool> {
        let out = Command::new("docker")
            .args([
                "ps",
                "-a",
                "-q",
                "--no-trunc",
                "--filter",
                &format!("id={}", self.id),
            ])
            .output()?;
        if !out.status.success() {
            return Err(format!("docker ps: {}", String::from_utf8_lossy(&out.stderr)).into());
        }
        Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
    }

    fn address(&self, user: &str, database: &str) -> String {
        format!(
            "postgres://{user}:{PASSWORD}@127.0.0.1:{}/{database}",
            self.port
        )
    }

    /// A connection of the given login to the given database.
    pub async fn connect_to(&self, user: &str, database: &str) -> TestResult<PgConnection> {
        Ok(PgConnection::connect(&self.address(user, database)).await?)
    }

    /// A connection of the given login.
    pub async fn connect(&self, user: &str) -> TestResult<PgConnection> {
        self.connect_to(user, DATABASE).await
    }

    /// Waits until the server answers, and returns a connection of the superuser.
    pub async fn ready(&self) -> TestResult<PgConnection> {
        let give_up = Instant::now() + Duration::from_secs(60);
        loop {
            // The image first runs a server for its own setup that listens on no address.
            let failed = match self.connect(SUPERUSER).await {
                Ok(mut conn) => match sqlx::query("SELECT 1").execute(&mut conn).await {
                    Ok(_) => return Ok(conn),
                    Err(error) => error.to_string(),
                },
                Err(error) => error.to_string(),
            };
            if Instant::now() >= give_up {
                return Err(format!("the server did not come up: {failed}").into());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// Runs a program inside the container and returns what it printed.
    pub fn inside(&self, script: &str) -> TestResult<String> {
        let out = Command::new("docker")
            .args([
                "exec",
                "-e",
                &format!("PGPASSWORD={PASSWORD}"),
                &self.id,
                "sh",
                "-c",
                script,
            ])
            .output()?;
        if !out.status.success() {
            return Err(format!(
                "inside the container: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // By its exact id: a run of another checkout may be alive beside this one.
        let _ = Command::new("docker").args(["rm", "-f", &self.id]).output();
    }
}

/// Runs statements that take no parameter.
pub async fn run(conn: &mut PgConnection, sql: &str) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(conn)
        .await
        .map(|_| ())
}

/// One value of one row.
pub async fn one<T>(conn: &mut PgConnection, sql: &str) -> Result<T, sqlx::Error>
where
    T: for<'r> sqlx::Decode<'r, Postgres> + sqlx::Type<Postgres> + Send + Unpin,
{
    sqlx::query_scalar(AssertSqlSafe(sql.to_owned()))
        .fetch_one(conn)
        .await
}

/// The SQLSTATE of a failed statement.
pub fn state<T>(result: Result<T, sqlx::Error>) -> String {
    match result {
        Ok(_) => "no error".to_owned(),
        Err(error) => error
            .as_database_error()
            .and_then(|database| database.code().map(|code| code.into_owned()))
            .unwrap_or_else(|| error.to_string()),
    }
}

/// The message of a failed statement.
pub fn message<T>(result: Result<T, sqlx::Error>) -> String {
    match result {
        Ok(_) => "no error".to_owned(),
        Err(error) => error
            .as_database_error()
            .map(|database| database.message().to_owned())
            .unwrap_or_else(|| error.to_string()),
    }
}

/// What a transaction of the program says about itself.
#[derive(Clone, Copy)]
pub struct Cause<'a> {
    pub role: &'a str,
    pub tenant: Option<Uuid>,
    pub actor: &'a str,
    pub request: &'a str,
    pub action: &'a str,
    pub scope: &'a str,
}

impl<'a> Cause<'a> {
    /// A part of the program working for one tenant.
    pub const fn of(role: &'a str, tenant: Uuid) -> Self {
        Self {
            role,
            tenant: Some(tenant),
            actor: "person:7",
            request: "req-1",
            action: "orders_change",
            scope: "",
        }
    }

    /// Work over many tenants.
    pub const fn many(role: &'a str) -> Self {
        Self {
            role,
            tenant: None,
            actor: "system:nightly",
            request: "run-1",
            action: "maintenance",
            scope: settings::MANY_TENANTS,
        }
    }

    pub const fn request(mut self, request: &'a str) -> Self {
        self.request = request;
        self
    }

    pub const fn actor(mut self, actor: &'a str) -> Self {
        self.actor = actor;
        self
    }

    pub const fn action(mut self, action: &'a str) -> Self {
        self.action = action;
        self
    }
}

/// Opens a transaction the way a program does: the role and the five settings in one call.
pub async fn begin<'c>(
    conn: &'c mut PgConnection,
    cause: &Cause<'_>,
) -> Result<Transaction<'c, Postgres>, sqlx::Error> {
    let mut tx = conn.begin().await?;
    sqlx::query(
        "SELECT set_config('role', $1, true), set_config($2, $3, true), set_config($4, $5, true),
                set_config($6, $7, true), set_config($8, $9, true), set_config($10, $11, true)",
    )
    .bind(cause.role)
    .bind(settings::TENANT_ID)
    .bind(
        cause
            .tenant
            .map(|tenant| tenant.to_string())
            .unwrap_or_default(),
    )
    .bind(settings::ACTOR)
    .bind(cause.actor)
    .bind(settings::REQUEST_ID)
    .bind(cause.request)
    .bind(settings::ACTION)
    .bind(cause.action)
    .bind(settings::SCOPE)
    .bind(cause.scope)
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

/// Runs statements in a transaction of their own with the given cause, and commits.
pub async fn change(
    conn: &mut PgConnection,
    cause: &Cause<'_>,
    sql: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = begin(conn, cause).await?;
    run(&mut tx, sql).await?;
    tx.commit().await
}

/// The entries that match, oldest first, each as JSON. Read by the superuser, past every rule.
pub async fn entries(conn: &mut PgConnection, filter: &str) -> TestResult<Vec<serde_json::Value>> {
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT to_jsonb(e)::text FROM action_log.entries e WHERE {filter} ORDER BY e.at, e.id"
    )))
    .fetch_all(conn)
    .await?;
    Ok(rows
        .iter()
        .map(|row| serde_json::from_str(row))
        .collect::<Result<_, _>>()?)
}

/// A product with two parts, one login and the log under its tables.
///
///   shop_migrator  owns the tables and installs the log, by taking shop_audit
///   shop_login     the one login of the program; has no right on any table
///   shop_sys       a login for work over many tenants
///   shop_audit     owns the log; nobody logs in with it
///   part_orders, part_payments, part_journal
///                  the parts of the program; the login takes one for each transaction
pub struct Shop {
    pub server: Server,
}

impl Shop {
    /// What an operator does once for a database, with the rights of a superuser.
    const OPERATOR: &'static str = "
        CREATE ROLE shop_migrator LOGIN PASSWORD 'only-for-this-test' NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        CREATE ROLE shop_login    LOGIN PASSWORD 'only-for-this-test' NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        CREATE ROLE shop_sys      LOGIN PASSWORD 'only-for-this-test' NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        CREATE ROLE shop_audit    NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        CREATE ROLE part_orders   NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        CREATE ROLE part_payments NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        CREATE ROLE part_journal  NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        GRANT part_orders, part_payments, part_journal TO shop_login WITH INHERIT FALSE, SET TRUE;
        GRANT shop_audit TO shop_migrator WITH INHERIT FALSE, SET TRUE;
        -- The two defaults of PostgreSQL that would let a role forge an entry.
        REVOKE TEMPORARY ON DATABASE shop FROM PUBLIC;
        ALTER DEFAULT PRIVILEGES FOR ROLE shop_migrator REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;
        REVOKE ALL ON SCHEMA public FROM PUBLIC;
        GRANT CREATE ON DATABASE shop TO shop_migrator;";

    /// The tables of the product, made by the migrator.
    const TABLES: &'static str = "
        CREATE SCHEMA orders;
        CREATE SCHEMA payments;
        CREATE TABLE orders.orders (
            id uuid PRIMARY KEY, tenant_id uuid NOT NULL, amount_minor bigint NOT NULL,
            status text NOT NULL DEFAULT 'new', description text NOT NULL DEFAULT '',
            UNIQUE (tenant_id, id));
        CREATE TABLE orders.lines (
            id uuid PRIMARY KEY DEFAULT uuidv7(), tenant_id uuid NOT NULL, order_id uuid NOT NULL, qty integer NOT NULL DEFAULT 1,
            FOREIGN KEY (tenant_id, order_id) REFERENCES orders.orders (tenant_id, id) ON DELETE CASCADE);
        CREATE TABLE payments.payments (
            id uuid PRIMARY KEY, tenant_id uuid NOT NULL, order_id uuid NOT NULL, amount_minor bigint NOT NULL, card_holder text);
        ALTER TABLE orders.orders ENABLE ROW LEVEL SECURITY;      ALTER TABLE orders.orders FORCE ROW LEVEL SECURITY;
        ALTER TABLE orders.lines ENABLE ROW LEVEL SECURITY;       ALTER TABLE orders.lines FORCE ROW LEVEL SECURITY;
        ALTER TABLE payments.payments ENABLE ROW LEVEL SECURITY;  ALTER TABLE payments.payments FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.orders FOR ALL TO part_orders
            USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        CREATE POLICY own_tenant ON orders.lines FOR ALL TO part_orders
            USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        CREATE POLICY own_tenant ON payments.payments FOR ALL TO part_payments
            USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        CREATE POLICY maintenance ON orders.orders FOR ALL TO shop_sys USING (true);
        GRANT USAGE ON SCHEMA orders TO part_orders, shop_sys;
        GRANT USAGE ON SCHEMA payments TO part_payments;
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.orders TO part_orders, shop_sys;
        GRANT SELECT, INSERT, UPDATE ON orders.lines TO part_orders;
        GRANT SELECT, INSERT, UPDATE, DELETE ON payments.payments TO part_payments;
        COMMENT ON COLUMN orders.orders.status IS 'log: safe';
        COMMENT ON COLUMN orders.orders.amount_minor IS 'Amount in minor units; log: safe';
        COMMENT ON COLUMN orders.orders.description IS 'Free words of a person; personal: free_text';
        COMMENT ON COLUMN orders.lines.qty IS 'log: safe';
        SELECT action_log.track('orders.orders'), action_log.track('orders.lines'), action_log.track('payments.payments');";

    /// A server with the operator's part done and nothing installed.
    pub async fn bare(how: Start) -> TestResult<Self> {
        let server = Server::start(how)?;
        let mut operator = server.ready().await?;
        run(&mut operator, Self::OPERATOR).await?;
        Ok(Self { server })
    }

    /// The whole product: the log installed, the rights handed out, the tables tracked.
    pub async fn open() -> TestResult<Self> {
        Self::open_with(Start::default()).await
    }

    pub async fn open_with(how: Start) -> TestResult<Self> {
        let shop = Self::bare(how).await?;
        let mut migrator = shop.migrator().await?;
        OWNER.install(&mut migrator, TERM).await?;
        OWNER
            .grant(
                &mut migrator,
                &[
                    Grant::Tracking("shop_migrator"),
                    Grant::Notes("part_orders"),
                    Grant::Reading("part_journal", Scope::Tenant),
                    Grant::Rotation("part_journal"),
                    Grant::ManyTenants("shop_sys"),
                    Grant::ManyTenants("shop_migrator"),
                ],
            )
            .await?;
        run(&mut migrator, Self::TABLES).await?;
        Ok(shop)
    }

    pub async fn operator(&self) -> TestResult<PgConnection> {
        self.server.connect(SUPERUSER).await
    }

    pub async fn migrator(&self) -> TestResult<PgConnection> {
        self.server.connect("shop_migrator").await
    }

    pub async fn login(&self) -> TestResult<PgConnection> {
        self.server.connect("shop_login").await
    }

    pub async fn sys(&self) -> TestResult<PgConnection> {
        self.server.connect("shop_sys").await
    }
}

/// What the log tells about one request: for each table, tenant and kind of change, how many entries, how
/// many of them summaries, and how many rows they stand for. The tenant is named by its first letter.
pub async fn told(
    conn: &mut PgConnection,
    request: &str,
) -> TestResult<Vec<(String, String, String, i64, i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT subject, coalesce(left(tenant_id::text, 1), '-'), op, count(*), count(*) FILTER (WHERE subject_id IS NULL), sum(row_count)::bigint
         FROM action_log.entries WHERE request_id = $1 GROUP BY 1, 2, 3 ORDER BY 1, 2, 3",
    )
    .bind(request)
    .fetch_all(conn)
    .await?)
}

/// One line of [`told`].
pub fn line(
    subject: &str,
    tenant: &str,
    op: &str,
    entries: i64,
    summaries: i64,
    rows: i64,
) -> (String, String, String, i64, i64, i64) {
    (
        subject.to_owned(),
        tenant.to_owned(),
        op.to_owned(),
        entries,
        summaries,
        rows,
    )
}

impl Shop {
    /// A table with a whole number as its key, for statements over many rows.
    pub const ITEMS: &'static str = "
        CREATE TABLE orders.items (id integer PRIMARY KEY, tenant_id uuid NOT NULL, n integer NOT NULL DEFAULT 0, note text);
        ALTER TABLE orders.items ENABLE ROW LEVEL SECURITY; ALTER TABLE orders.items FORCE ROW LEVEL SECURITY;
        CREATE POLICY own_tenant ON orders.items FOR ALL TO part_orders USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::uuid);
        CREATE POLICY maintenance ON orders.items FOR ALL TO shop_sys USING (true);
        GRANT SELECT, INSERT, UPDATE, DELETE ON orders.items TO part_orders, shop_sys;
        COMMENT ON COLUMN orders.items.n IS 'log: safe';
        SELECT action_log.track('orders.items');";
}

/// The cause of the daily worker: it names no tenant.
pub const NIGHT: Cause<'static> = Cause {
    role: "part_journal",
    tenant: None,
    actor: "system:rotation",
    request: "night-1",
    action: "log_rotate",
    scope: "",
};

/// The name of the partition that lies the given number of months from now.
pub async fn month(conn: &mut PgConnection, offset: i32) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT action_log.month_name(action_log.month(now(), $1))")
            .bind(offset)
            .fetch_one(conn)
            .await?,
    )
}

/// What the crate said through `tracing` on this thread since the value was made: level and name of each
/// event of the log.
///
/// One recorder serves the whole test program. `tracing` remembers for each place in the code whether
/// anybody listens, and it remembers that for all threads at once: a listener that only one test could see
/// would be forgotten as soon as another test passed the same place first.
pub struct Heard {
    thread: std::thread::ThreadId,
}

type Said = (std::thread::ThreadId, tracing::Level, String);

static SAID: Mutex<Vec<Said>> = Mutex::new(Vec::new());
static RECORDING: std::sync::Once = std::sync::Once::new();

impl Heard {
    pub fn listen() -> Self {
        RECORDING.call_once(|| {
            // Nothing else in this program sets a subscriber, so this cannot fail.
            let _ = tracing::subscriber::set_global_default(Recorder);
        });
        let thread = std::thread::current().id();
        if let Ok(mut said) = SAID.lock() {
            said.retain(|(by, _, _)| *by != thread);
        }
        Self { thread }
    }

    pub fn events(&self) -> Vec<(tracing::Level, String)> {
        SAID.lock()
            .map(|said| {
                said.iter()
                    .filter(|(by, _, _)| *by == self.thread)
                    .map(|(_, level, name)| (*level, name.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

struct Recorder;

impl tracing::Subscriber for Recorder {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut name = Name(String::new());
        event.record(&mut name);
        if name.0.starts_with("action_log.")
            && let Ok(mut said) = SAID.lock()
        {
            said.push((
                std::thread::current().id(),
                *event.metadata().level(),
                name.0,
            ));
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

struct Name(String);

impl tracing::field::Visit for Name {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.0);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}
