//! Functions written in SQL as Snowflake ran them: each statement of
//! `tests/recorded_functions/*.txt` runs again (see `replay/mod.rs`).
//!
//! Recorded on 2026-12-26 against Snowflake 10.44.

#![allow(clippy::unwrap_used)]

mod replay;

use replay::replay;

#[test]
fn scalar_functions() {
    replay("scalar", include_str!("recorded_functions/scalar.txt"));
}

#[test]
fn table_functions() {
    replay("table", include_str!("recorded_functions/table.txt"));
}
