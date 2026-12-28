#![forbid(unsafe_code)]

//! The action log: the database writes who changed what, in the same transaction as the change,
//! and nobody can change an entry.
//!
//! The log is a schema of PostgreSQL, `action_log`, that this crate installs and keeps up to
//! date. A product puts each of its tables under the log with one line of SQL in a migration.
//! From then on every `INSERT`, `UPDATE` and `DELETE` on the table writes its entry itself: no
//! code of the product is asked, so no code of the product can forget it. The program names the
//! cause once, when it opens a transaction, in the settings of [`settings`]. A change without a
//! cause is refused.
//!
//! What the Rust side does:
//!
//! - [`Owner::install`] installs the log and sets how long entries are kept;
//!   [`Owner::grant`] hands the rights to the roles of the product.
//! - [`latest`] and [`of_record`] read a page of entries.
//! - [`note`] writes an entry for what changes no row, such as opening a record.
//! - [`rotate`] is the daily work on the months.
//! - [`untracked`] and [`problems`] say what is not covered and what stands open.
//! - [`Owner::strike`] removes a column from `old_values` and `new_values` and preserves `subject_id`.
//! - [`refusal`] turns an error of the database into the rule that was broken.
//!
//! The README of the crate tells what an operator does once, how columns are marked, what the
//! log does not see, and what it costs.

mod check;
mod error;
mod migrations;
mod note;
mod owner;
mod read;
mod rotate;
pub mod settings;

pub use check::{Problem, problems, untracked};
pub use error::{Error, Refusal, refusal};
pub use note::{Note, note};
pub use owner::{Grant, Installed, LogCause, Owner};
pub use read::{Cursor, Entry, MAX_PAGE, Op, Page, Scope, latest, of_record};
pub use rotate::{Rotation, rotate};
