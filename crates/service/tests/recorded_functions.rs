//! Functions written in SQL as Snowflake ran them: each statement of
//! `tests/recorded_functions/*.txt` runs again here, in order, and its rows and
//! types, or its error, have to be the recorded ones.
//!
//! A statement is on one line and its answer on the next: `=> ok` for DDL,
//! `=> [[1,"a"],[null,"b"]] <types>` for rows (numbers without zeros behind), or
//! `=> ERR <code> <SQLSTATE> <message>` with `\n` for a line feed. The place of an
//! error is not compared, nor are the arguments in the brackets of a message about
//! their number, nor what Snowflake says about roles after "not authorized".
//! Where snowmock answers something else, `snowmock: ` and its answer follow:
//! these are the known differences.
//!
//! Recorded on 2026-12-26 against Snowflake 10.44.
//! `SNOWMOCK_RECORDED=print` prints every difference instead of failing.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    (svc, token)
}

fn cell(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Number { unscaled, scale } => {
            let width = usize::from(*scale) + 1;
            let digits = format!("{:0>width$}", unscaled.unsigned_abs());
            let (int, frac) = digits.split_at(digits.len() - usize::from(*scale));
            let frac = frac.trim_end_matches('0');
            let sign = if *unscaled < 0 { "-" } else { "" };
            let point = if frac.is_empty() { "" } else { "." };
            format!("{sign}{int}{point}{frac}")
        }
        Value::Text(text) => format!("{text:?}"),
        Value::Date(days) => format!("\"day {days}\""),
        other => format!("{other:?}"),
    }
}

/// An answer without the parts that aren't compared.
fn compared(answer: &str) -> String {
    let mut text = answer.to_string();
    if text.starts_with("ERR SNOWMOCK-") {
        let end = text.find(' ').map_or(0, |at| at + 1);
        text.truncate(text[end..].find(' ').map_or(text.len(), |at| end + at));
    }
    for (from, to) in [("error line ", "\\n"), ("arguments for function [", "]")] {
        if let Some(at) = text.find(from).map(|at| at + from.len()) {
            let end = text[at..].find(to).map_or(text.len(), |end| at + end);
            text.replace_range(at..end, "");
        }
    }
    if let Some(at) = text.find("not authorized.") {
        text.truncate(at);
    }
    // The parser's own words.
    if text.starts_with("ERR 90203 ")
        && let Some(at) = text.find("syntax error")
    {
        text.truncate(at);
    }
    text
}

fn answer(svc: &Service, token: &str, sql: &str) -> String {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => {
            let code = e.error.code.trim_start_matches('0');
            let message = e.error.message.replace('\n', "\\n");
            return format!("ERR {code} {} {message}", e.error.sqlstate);
        }
    };
    if out.columns[0].name == "status" {
        return "ok".into();
    }
    let rows = out.rows.iter().map(|row| {
        let cells: Vec<String> = row.iter().map(cell).collect();
        format!("[{}]", cells.join(","))
    });
    let types = out.columns.iter().map(|c| c.ty.to_string());
    format!(
        "[{}] {}",
        rows.collect::<Vec<_>>().join(","),
        types.collect::<Vec<_>>().join(", ")
    )
}

fn replay(name: &str, script: &str) {
    let (svc, token) = session();
    let mut wrong = String::new();
    let mut lines = script
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with("--"))
        .peekable();
    while let Some(sql) = lines.next() {
        let recorded = lines.next().and_then(|line| line.strip_prefix("=> "));
        let recorded = compared(recorded.unwrap_or_else(|| panic!("{sql}: no answer")));
        let differs = lines.next_if(|line| line.starts_with("snowmock: "));
        let expected = differs.map_or(recorded.clone(), |line| {
            compared(&line["snowmock: ".len()..])
        });
        let full = answer(&svc, &token, sql);
        let got = compared(&full);
        if got != expected || (differs.is_some() && got == recorded) {
            writeln!(wrong, "{sql}\n=> {recorded}\nsnowmock: {full}").unwrap();
        }
    }
    if std::env::var("SNOWMOCK_RECORDED").is_ok_and(|v| v == "print") {
        println!("{wrong}");
        return;
    }
    assert!(wrong.is_empty(), "{name}:\n{wrong}");
}

#[test]
fn scalar_functions() {
    replay("scalar", include_str!("recorded_functions/scalar.txt"));
}

#[test]
fn table_functions() {
    replay("table", include_str!("recorded_functions/table.txt"));
}
