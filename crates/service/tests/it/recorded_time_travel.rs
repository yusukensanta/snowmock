//! Time Travel as Snowflake answered it (#1702): every statement of
//! `tests/recorded_time_travel/*.txt` runs again here.
//!
//! The form of a file is that of `recorded.rs`, with two more marks. Counted
//! from 0 in the file, `{q3}` is the query id of its fourth statement (`{Q3}`
//! in capitals) and `{t3}` a time in UTC after that statement and before the
//! next. The answer of a `SHOW` is left out (`ok`), because it names a role; the
//! statement after it reads the columns that matter. In `nameable` those of
//! `EXPLAIN`, `LIST` and `DESCRIBE` are left out too: it is about their ids.
//!
//! Recorded on 2027-01-01, each file in one session, by a stored procedure that
//! runs the statements one by one. So an error has no third line of a block, and
//! `NO RESULT` is the error of reading the rows, which has only a code.
//! Other pauses between the statements are left out: the clock here moves a
//! little after each, about as fast as they ran.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

use crate::recorded::{answer, same, steps};

/// The schema the scripts ran in. Its length counts in the positions of errors.
const SCHEMA: &str = "SNOWMOCK_CLAUDE_DB.VERIFY_TT.";

/// 2027-01-01 00:00:00 UTC.
const START: i64 = 1_798_761_600_000_000;

/// How far the clock moves after a statement. `offsets_and_swaps` needs four of
/// them in less than a second, and five in more.
const STEP: i64 = 220_000;

/// The time half a step after the statement `nth` ran.
fn time_after(nth: usize) -> String {
    let micros = STEP * i64::try_from(nth).unwrap() + STEP / 2;
    assert!(micros < 60_000_000, "more statements than fit in a minute");
    format!(
        "2027-01-01 00:00:{:02}.{:06}",
        micros / 1_000_000,
        micros % 1_000_000
    )
}

/// `sql` with the query ids and times of the statements before it.
fn filled(sql: &str, ids: &[String]) -> String {
    let mut sql = sql.replace('~', SCHEMA);
    for (nth, id) in ids.iter().enumerate() {
        sql = sql
            .replace(&format!("{{q{nth}}}"), id)
            .replace(&format!("{{t{nth}}}"), &time_after(nth));
    }
    let left = ["{q", "{t"].iter().any(|mark| sql.contains(mark));
    assert!(!left, "a mark of no earlier statement: {sql}");
    sql
}

/// An answer with the marks in place of the query ids.
fn marked(answer: &str, ids: &[String]) -> String {
    let mut answer = answer.replace(SCHEMA, "~");
    for (nth, id) in ids.iter().enumerate() {
        answer = answer
            .replace(id, &format!("{{q{nth}}}"))
            .replace(&id.to_uppercase(), &format!("{{Q{nth}}}"));
    }
    answer
}

fn replay(name: &str) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(START));
    let svc = Service::new(Arc::new(clock.clone()));
    let credentials = Credentials {
        account: None,
        user: Some("recorded".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database SNOWMOCK_CLAUDE_DB",
        "create schema SNOWMOCK_CLAUDE_DB.VERIFY_TT",
        // The scripts ran without that schema as the current one, and `ST` of
        // `streams` must not be found.
        "create database ELSEWHERE",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/recorded_time_travel/{name}.txt"));
    let mut ids: Vec<String> = Vec::new();
    let mut wrong = String::new();
    for step in steps(&std::fs::read_to_string(path).unwrap()) {
        let (got, id) = match svc.execute(&token, &filled(&step.sql, &ids)) {
            Ok(out) if step.recorded == "ok" => ("ok".to_string(), out.query_id),
            // The breaks in its text are recorded as JSON writes them.
            Ok(out) if step.sql.starts_with("select get_ddl") => {
                let text = answer(&step.sql, &out);
                let text = text.replace('\n', "\\n").replace('\t', "\\t");
                (text, out.query_id)
            }
            Ok(out) => (answer(&step.sql, &out), out.query_id),
            Err(e) => {
                let code = e.error.code.trim_start_matches('0');
                let text = format!("ERR {code} {} {}", e.error.sqlstate, e.error.message);
                // One that failed before it had an id can't be named later.
                let id = e.query_id;
                (text, id.unwrap_or_else(|| format!("<no id {}>", ids.len())))
            }
        };
        ids.push(id);
        clock.advance_micros(STEP);
        // The waits that are part of a script.
        if step.sql == "select system$wait(3)" {
            clock.advance_micros(3_000_000);
        }
        let got = marked(&got, &ids);
        let expected = step.differs.as_ref().unwrap_or(&step.recorded);
        if !same(&got, expected) {
            writeln!(wrong, "> {}\n{expected}\nsnowmock: {got}\n", step.sql).unwrap();
        } else if step.differs.is_some() && same(&got, &step.recorded) {
            writeln!(wrong, "> {}\nis no difference any more\n", step.sql).unwrap();
        }
    }
    if std::env::var("SNOWMOCK_RECORDED").is_ok_and(|v| v == "print") {
        println!("===== {name}\n{wrong}");
        return;
    }
    assert!(wrong.is_empty(), "{name}:\n{wrong}");
}

macro_rules! recorded {
    ($($name:ident)*) => { $(
        #[test]
        fn $name() {
            replay(stringify!($name));
        }
    )* };
}

recorded! {
    blocks_and_columns
    changed_tables
    clone_definitions
    clone_keys
    clones
    clones_and_commits
    dropped_and_retention
    empty_changes
    merged_and_waited
    nameable
    offsets_and_swaps
    places
    retention_of_a_schema
    retention_of_a_table
    rolled_back
    schema_clone_by_statement
    schema_clone_errors
    schema_clone_objects
    schema_clone_source
    schema_clones
    statements
    streams
    syntax
    timestamps
    transactions
    undrop
    values
    views_and_kinds
}
