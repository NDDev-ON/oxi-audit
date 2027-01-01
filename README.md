# oxi-audit

[![CI](https://github.com/NDDev-ON/oxi-audit/actions/workflows/ci.yaml/badge.svg)](https://github.com/NDDev-ON/oxi-audit/actions/workflows/ci.yaml)
[![CodeQL](https://github.com/NDDev-ON/oxi-audit/actions/workflows/codeql.yaml/badge.svg)](https://github.com/NDDev-ON/oxi-audit/actions/workflows/codeql.yaml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

PostgreSQL records who changed a row in the same transaction as the change. If the
transaction rolls back, so does the audit entry. If a required setting is missing,
the database rejects the change.

Call `action_log.track` once for each table. Triggers then log each `INSERT`, `UPDATE`
and `DELETE` with the tenant, actor, request, action, record key and changed column
names. The tenant and record key remain visible. Other column values stay hidden
unless you mark them for logging. Large changes produce a summary per tenant.

Application roles cannot edit the log. The owner can set a retention period for
whole months and remove an exposed column from `old_values` and `new_values`.
The record identifier remains sealed. Both operations leave an audit trail.

The crate installs the [`action_log` schema](migrations/) and provides a Rust API
through [SQLx](https://crates.io/crates/sqlx). It requires PostgreSQL 18 or newer.
The integration suite uses PostgreSQL 19.

## In short

```sql
-- once, in a migration of the product, for each table
SELECT action_log.track('orders.orders');
COMMENT ON COLUMN orders.orders.status IS 'log: safe';
```

```sql
-- Set the context and make the change in the same transaction.
BEGIN;
SELECT set_config('app.tenant_id', '6a1f0000-0000-4000-8000-000000000001', true),
       set_config('app.actor', 'person:7', true),
       set_config('app.request_id', '4bf92f35', true),
       set_config('app.action', 'orders_cancel', true);
UPDATE orders.orders
   SET status = 'cancelled', note = 'the customer called'
 WHERE id = 42;
COMMIT;
```

If order 42 was paid and both columns changed, the entry contains these fields.

| Field | Value |
|---|---|
| `tenant_id` | `6a1f0000-0000-4000-8000-000000000001`, read from the row |
| `actor`, `request_id`, `action` | `person:7`, `4bf92f35`, `orders_cancel` |
| `db_role` | The database role that ran the statement |
| `op`, `subject`, `subject_id` | `update`, `orders.orders`, `42` |
| `changed` | `{note,status}` |
| `old_values`, `new_values` | `{"status": "paid"}`, `{"status": "cancelled"}` |

The log records that `note` changed. Only `status` carries the `log: safe` mark,
so the customer's message stays out of the log.

## Who does what

The log creates no roles and grants no privileges to `PUBLIC`. In this example,
the database is `shop` and the application already has these roles.

- **`migrator`** owns the application tables, tracks them and can assume the log owner role.
- **`program`** changes application rows and can write notes through the API.
- **`journal`** reads the log and runs daily rotation. PostgreSQL row-level security
  limits reads to the tenant named by the transaction.

As a database administrator, create a separate owner for the log and grant the
migration role the rights it needs.

```sql
CREATE ROLE log_owner NOLOGIN;
GRANT log_owner TO migrator WITH INHERIT FALSE, SET TRUE;
GRANT CREATE ON DATABASE shop TO migrator;            -- or: CREATE SCHEMA action_log AUTHORIZATION log_owner;
REVOKE TEMPORARY ON DATABASE shop FROM PUBLIC;        -- again after every restore, see below
```

PostgreSQL grants temporary table creation and execution of new functions to
`PUBLIC` by default. Together, those privileges could let a role attach a capture
trigger to its own temporary table. Revoke temporary table creation again after a
restore. The log also revokes public access to its functions and rejects temporary
tables. Use `action_log.problems()` to check for open privileges.

On a connection as `migrator`, install the schema and grant access in Rust.

```rust
use std::num::NonZeroU16;
use oxi_audit::{Grant, LogCause, Owner, Scope};

let owner = Owner {
    role: "log_owner",
    cause: LogCause { actor: "system:migration", request_id: "deploy-41", action: "log_install" },
};
let three_years = NonZeroU16::new(36).ok_or("retention must be positive")?;
owner.install(&mut conn, three_years).await?;
owner.grant(&mut conn, &[
    Grant::Tracking("migrator"),
    Grant::Notes("program"),
    Grant::Reading("journal", Scope::Tenant),
    Grant::Rotation("journal"),
]).await?;
```

`install` is safe to call at every start: it applies what is missing and nothing twice, in one
transaction, ensures upcoming month partitions without dropping older ones, and restores the
caller's role and settings afterwards (also inside an outer transaction). It keeps a journal of
its own in `action_log.migrations`.

## Transaction settings

The [`oxi_audit::settings`](src/settings.rs) module defines the five
transaction-local settings that the database reads.

| Setting | Meaning | Required |
|---|---|---|
| `app.tenant_id` | Tenant UUID | Single-tenant access to a table with a tenant |
| `app.actor` | who acts, in the words of the program | always |
| `app.request_id` | the request that caused it | always |
| `app.action` | what is being done, as a name | always |
| `app.scope` | `many-tenants` | Cross-tenant writes, together with a grant |

- **Every write needs a cause.** Even a statement that affects no rows must supply
  an actor, request ID and action. Jobs and migrations follow the same rule. For
  example, a scheduled job could use the actor `system:nightly`.
- Each of these three values is limited to 255 characters (`settings::LONGEST`).
  PostgreSQL rejects longer values together with the change.
- Use `set_config(name, value, true)` or `SET LOCAL` inside a transaction. Session
  settings persist across transactions. Clear all five settings before reusing a
  pooled connection. The log treats both an empty string and `NULL` as missing.
- The application identifies the actor. The database records the role executing
  the statement but cannot identify the person behind a shared connection.
- **Cross-tenant writes** require both `app.scope = many-tenants` and a role with
  `Grant::ManyTenants`. The transaction may then omit `app.tenant_id`. Each entry
  carries its row's tenant. Moving a row between tenants writes an isolated entry
  for each side, or a summary for large changes. Readers cannot see the other
  tenant's identifier or values.

## Tables

```sql
SELECT action_log.track('orders.orders');                          -- the key is the primary key
SELECT action_log.track('orders.visits', key => '{id}');           -- the key is named
SELECT action_log.track('orders.imports', key => '{}');            -- no key, on purpose
SELECT action_log.track('catalog.currencies', tenant => false);    -- a table that belongs to no tenant
```

- **A table with a tenant has a column `tenant_id` of type `uuid`.** The name is fixed in this
  version. `track` refuses a table without it and says why. Every row a statement touches has to
  belong to the tenant the transaction names, as it was and as it is, or the statement is refused.
  This also catches a foreign key that reaches into another tenant: the cascade is refused with
  the change that caused it.
- **A table without a tenant** is tracked with `tenant => false`. Its entries carry no tenant, the
  tenant setting is not asked, and a reader of a tenant never sees them. A role reads them when
  the owner gave it `Grant::Reading(role, Scope::Shared)`.
- **The key** of an entry is the primary key. `tenant_id` is left out of it when other columns
  remain. A key of one column is written as its text, a key of several as a JSON object of them.
  A table without a primary key is not tracked by guessing: name the columns, or say `'{}'`.
- **A partitioned table** is tracked through its parent, and a row that moves to another partition
  is one `UPDATE`. A statement that names a partition directly fires no trigger and no row rule of
  the parent, so no role gets a right on a partition; `action_log.untracked()` names one that has.
- `TRUNCATE` of a tracked table is refused: it names no rows and no tenants.
- A statement that changes more than 1,000 rows writes **one summary for each tenant** instead:
  who, what, how many rows. The limit counts each kind of change by itself, so an upsert or a
  `MERGE` may write up to 1,000 entries for each kind. A mass edit belongs in one statement: row
  by row it writes every entry.

## Marks

Whether a column shows its values is written in the comment of the column, in the database, where
it travels with the column through a rename and dies with it when the column is dropped.

```sql
COMMENT ON COLUMN orders.orders.status IS 'log: safe';
COMMENT ON COLUMN orders.orders.amount_minor IS 'Amount in minor units; log: safe';
COMMENT ON COLUMN orders.customers.phone IS 'personal: contact';
```

- A comment is made of parts separated by `; `. The part `log: safe` opens the column.
- **Everything else is closed.** A column that nobody marked, a new column, a column whose comment
  was rewritten: the entry names it in `changed` and holds no value of it.
- A part that begins with `personal:` says the column holds data of a person. A column that
  carries both marks stays closed, and `action_log.problems()` names it.
- **Never use a personal column as a tracked key.** The log records the tenant and
  record identity. `track` rejects a key marked `personal:`. If you add that mark
  later, writes affecting rows fail with `AL020`, even above the 1,000-row summary
  threshold. Re-track the table with a non-personal surrogate key to resume writes.
- A currently tracked key cannot be struck (`AL022`). Re-tracking changes future
  entries only. Historical `subject_id` values are sealed and survive a strike
  until rotation drops their monthly partitions. Plan retention with that in mind.
- The marks are read at every change. A mark that is taken away closes the column at once.

## Reading

```rust
let page = oxi_audit::latest(&mut tx, Scope::Tenant, None, 50).await?;
if let Some(cursor) = page.next {
    let older = oxi_audit::latest(&mut tx, Scope::Tenant, Some(cursor), 50).await?;
    // Process the next page here.
}
let history = oxi_audit::of_record(&mut tx, Scope::Tenant, "orders.orders", &id, None, 50).await?;
```

Newest first, by a cursor that is safe to put into a link. The functions take no tenant: it is the
one the transaction names. `of_record` reads through an index of its own.

An entry gets its time when it is written and becomes visible when its transaction commits. A
reader that follows the log live can see an entry appear behind a page it has already read.

## What changes no row

The database sees changes by itself and does not see reading. Where a product has to know who
opened a record or exported a list, the code says so:

```rust
oxi_audit::note(&mut tx, &Note { subject: "orders.orders", key: Some(&id), row_count: 1, names: &[] }).await?;
```

A note carries the cause of its transaction, a subject, optionally a key, a count and names. Each
is a short name of letters, digits and `_ . : -`. It has no place for a sentence, because no entry
can be cleaned afterwards. This is the one part of the log a programmer can forget.

## Months

The log is partitioned by calendar month in UTC. Call `oxi_audit::rotate` once a day
under a role with `Grant::Rotation`. Set the actor, request ID and action in the same
transaction. Rotation does not need a tenant ID.

- It creates partitions for the current month and the next three months.
- **It drops the months that are older than the term.** With a term of 36, the running month and
  the 36 months before it stay. Each dropped month leaves a note: which month, how many entries,
  by whom. Nothing else removes an entry.
- **The term has no default.** `install` requires it. Only the owner changes it
  (`Owner::set_retention`, or `install` with another number), and the log notes who did, from what
  to what. A shorter term takes effect at the next rotation and cannot be taken back. The caller of
  `rotate` cannot name a term.
- If a month had no partition when an entry was written, the entry waits in a default partition
  and no write of the product fails. `rotate` moves such rows into their month. Rows that wait
  raise the event `action_log.default_partition_filled` at level error, with a count and no value,
  and `action_log.problems()` names them.
- Making a month waits for writes into the default partition. Dropping a month needs the whole
  log for a moment and waits for every open transaction that wrote to it, while new writes wait
  behind it. So `rotate` waits three seconds for a lock and then stops, with `gave_up` set in what
  it returns. That is no error: the next run goes on.

## Taking a value out

If a column was marked `log: safe` by mistake, remove that mark first. A role
that can assume the log owner's role can then call `Owner::strike`. Use the
table and column names as recorded, even if either has since been dropped.

```rust
owner.strike(&mut conn, "orders.customers", "city").await?;
```

Run this repair at PostgreSQL's default **`READ COMMITTED`** isolation, including
when calling it inside an outer transaction. Under `REPEATABLE READ`, waiting on
`LOCK TABLE` does not refresh an existing snapshot. The repair could miss a
writer's entries committed during the wait.

`strike` removes the column only from `old_values` and `new_values`. It keeps
`changed`, adds the column name to `struck` and leaves a note with the table,
column and number of affected entries. The note contains no removed values.
The database refuses a strike on a currently tracked key or a column still
marked `log: safe` (`AL022`).

**Record identity is permanent within a partition.** `action_log.sealed()`
protects `subject_id`, which `strike` never modifies. If a personal column was
once a key, re-track the table with a surrogate key before striking that column
from historical `old_values` and `new_values`. The original `subject_id` values
remain until `rotate()` drops the monthly partitions under the retention policy.
Erasing those historical identifiers depends on the partition lifecycle.

## Trust boundaries

- An `INSERT` typed by hand is refused by the row rule of the log, also under the role of the
  owner: an entry is written by a trigger that fires or by a function of the schema.
- A trigger on the log refuses every `DELETE` and `TRUNCATE`, and every `UPDATE` that is not the
  strike above, for the owner and for a superuser as well.
- These seals hold against a mistake and against the program. They do not hold against the
  administrator of the server: whoever owns the log could drop them, and a superuser is not bound
  by row rules. The log keeps no proof of its own integrity.
- The role that owns the tables of the product is trusted in the same way. It can switch a
  trigger off, which `untracked()` names; it can put a table of its own under the log; and code
  that belongs to its tables, such as the cast of a type of its own, runs inside the function of
  the log.

## Two checks

```rust
oxi_audit::untracked(&mut conn, None).await?;   // tables whose changes would not be logged
oxi_audit::problems(&mut conn).await?;          // what else stands open
```

A product runs the first in a test of its own schema and expects nothing, or a short list of its
own with a reason for each table. The second belongs in a test and at the start of the program:
it names rights that stand open again after a restore, rows in the default partition, a missing
month, a table whose key or tenant no longer fits what the log was told. Each answer is a code
that stays the same between versions, the object, and words for a developer.

**After a restore.** A dump carries the log, its rules and the marks. It does not carry the rights
on the database itself: PostgreSQL gives every role the right to make temporary tables again.
`problems()` says `temporary_open` until the `REVOKE TEMPORARY` above is repeated.

## When the database refuses

Each rule has a SQLSTATE of its own class, `AL`. `oxi_audit::refusal(&error)` reads it out of the
error of any statement, so a product maps the rule to its own error and never parses a text.

| Code | Rule |
|---|---|
| `AL001` | the transaction does not name its cause |
| `AL002` | `TRUNCATE` of a tracked table |
| `AL003` | the statement touches rows of another tenant |
| `AL004` | actor, request or action is longer than an entry takes |
| `AL005` | `app.scope` has an unknown value |
| `AL006` | the trigger was not made by `track`, or stands on a temporary table |
| `AL010`, `AL011` | somebody tried to remove or to change an entry |
| `AL020` | the table cannot be tracked as it is |
| `AL021` | a note carried something that is no short name |
| `AL022` | the column cannot be struck |
| `AL030` | the owner has set no term |

## What the log does not see

- **Reading.** See the notes above.
- **Changes that are no statement on rows:** a new column with a default that fills every row,
  attaching or dropping a partition, `ALTER TABLE` in general.
- **Virtual generated columns.** Stored ones are seen.
- `1.0` that becomes `1.00`, and JSON written with other spaces: equal values are no change.
- A statement that names a partition of a tracked table directly.
- What a role does that owns the tables and switches the triggers off. `untracked()` names a
  table whose trigger is missing, switched off or conditional.

## Limits of this version

- The schema is `action_log` and the tenant column is `tenant_id uuid`. Neither can be chosen.
  A schema of that name that is not this log's is refused by `install`, with the reason.
- Old and new rows of an `UPDATE` are paired by their position in the two tables the trigger
  gets. PostgreSQL has always filled them in step and does not promise it. The tests of this
  crate check thousands of rows in every shape of statement on every run. Run them before the
  server changes its major version.
- A note about a record whose key has several columns cannot carry that key.
- No copy of the log leaves the database, and nothing proves that nobody with the rights of the
  administrator altered it.

## What it costs

Measured with the test `price::report` of this crate on a rented cloud server: 8 shared virtual
processors, 16 GB of memory, a virtual disk; PostgreSQL 19.0 with its own settings, `fsync` on;
client and server on the same machine, one connection. The table has nine columns and one index;
a change touches three columns, two of them marked. All numbers are medians of one run. Trust the
order of size and not the second digit: such a server is shared, and three runs within two hours
are named where they differ.

| | without the log | with it | |
|---|---|---|---|
| one change and its commit | 1.58 ms | 2.84 ms | 1.26 ms more, 1.8 times; the other runs: 0.88 and 1.61 ms more, 1.9 and 2.0 times |
| one changed row, in a loop inside the server | 40 µs | 581 µs | 0.54 ms more for each row; another run 0.65 |
| one statement over 1,000 rows, which writes 1,000 entries | 4.4 ms | 48.8 ms | 11 times |
| one statement over 100,000 rows, which writes one summary | 329 ms | 406 ms | 1.2 times; the other runs 1.4 and 1.5 |

- **A row costs between half and two thirds of a millisecond** on this machine, whether a statement
  changes one row or a thousand. Of it about a fifth is reading the marks, a twentieth or less is
  asking for the cause, and the rest is pairing the old row with the new one and writing the entry.
  A trigger that does nothing costs 7 to 20 µs.
- So a small write takes one to one and a half milliseconds longer with its commit, about twice as
  long, and a mass edit pays little **when it is one statement**: above 1,000 rows it writes a
  summary. The same edit row by row pays for every row.
- An entry takes 321 bytes in the table and 528 with its three indexes. A million changes a month
  are about half a gigabyte a month.
- The index that serves the history of one record costs a small logged write 2 to 7 %.
- A transaction that works over many tenants pays the same as any other. The right for it is asked
  for only when the transaction says the word, so nobody else pays for the question.

## Tests

Run `cargo test` for the full suite or `cargo test --lib` for unit tests alone.
Integration tests require Docker. Each starts a real PostgreSQL server in its own
container, with at most four running at a time. Containers are removed when their
tests finish and shut themselves down after fifteen minutes if interrupted.
Set `OXI_AUDIT_TEST_IMAGE` to test another image in place of `postgres:19-alpine`.

Run `cargo test --test it price::report -- --ignored --nocapture` to repeat the
measurements above on your machine.

## Dependencies and releases

Use Rustls with AWS-LC. The dependency graph must exclude `openssl`,
`openssl-sys`, `native-tls`, `ring` and `rsa`.
The OSI-approved license allowlist contains `Apache-2.0`, `MIT`, `BSD-3-Clause`,
`ISC`, `Unicode-3.0` and `Zlib`. The only exception permits `CDLA-Permissive-2.0`
for the Mozilla root CA data in `webpki-roots`.

CI uses GitHub-hosted `ubuntu-24.04` and `macos-26` runners. We distribute
`oxi-audit` exclusively through GitHub Releases and do not publish to `crates.io`.
The release workflow verifies SLSA provenance for all three assets. Because
`v0.1.1` was published before the repository transferred to `NDDev-ON`, verify
its downloaded assets against its original signing identity (future releases
published under `NDDev-ON` verify with `--repo NDDev-ON/oxi-audit`):

```sh
for file in oxi-audit-0.1.1.crate THIRD-PARTY.txt SHA256SUMS; do
    gh attestation verify "$file" --owner NDDev-Technocracy-OpenNetwork --signer-repo NDDev-Technocracy-OpenNetwork/oxi-audit --source-ref refs/tags/v0.1.1 || exit 1
done
sha256sum --check --strict SHA256SUMS
```

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
