//! The tests of the action log, all on a real PostgreSQL.
//!
//! One program for all of them, so that the number of servers running at once is counted in one
//! place (`support.rs`).

mod support;

mod checks;
mod closed;
mod container;
mod hardening;
mod install;
mod marks;
mod mass;
mod months;
mod pairing;
mod person;
mod price;
mod read;
mod shapes;
mod shared;
mod together;
