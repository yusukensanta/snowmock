//! `TO_CHAR` of a `NUMBER` with a format, recorded on Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let start = Timestamp::from_micros(0);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(start)));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    (svc, token)
}

/// The first column of `sql`, or the code of its error.
fn texts(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    match svc.execute(token, sql) {
        Ok(result) => result
            .rows
            .into_iter()
            .map(|row| match row.into_iter().next() {
                Some(Value::Text(text)) => format!("[{text}]"),
                Some(Value::Null) => "NULL".to_string(),
                other => format!("{other:?}"),
            })
            .collect(),
        Err(e) => vec![e.error.code],
    }
}

/// A format, and what it writes for each value of a list.
fn check(values: &str, recorded: &str) {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for line in recorded.lines() {
        let Some((format, expected)) = line.split_once(" => ") else {
            continue;
        };
        let sql = format!(
            "select to_char(column2::number(12,3), '{format}') from values {values} order by column1"
        );
        let got = texts(&svc, &token, &sql).join(" ");
        if got != expected {
            wrong.push(format!("{format} => {got}\n  wanted {expected}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn padding_signs_and_overflow() {
    check(
        "(1,0),(2,1),(3,-1),(4,12.345),(5,-12.5),(6,0.5),(7,-0.004),(8,1234567)",
        include_str!("number_formats_written/signs.txt"),
    );
}

#[test]
fn digits_that_are_required() {
    check(
        "(1,0),(2,5),(3,0.05),(4,-0.05),(5,1000),(6,100.5),(7,-7),(8,0.995),(9,999.995)",
        include_str!("number_formats_written/digits.txt"),
    );
}

#[test]
fn groups_marks_and_literals() {
    check(
        "(1,0),(2,-5),(3,0.25),(4,-0.0),(5,1234.5),(6,-1000000),(7,-0.001)",
        include_str!("number_formats_written/marks.txt"),
    );
}

#[test]
fn what_fails() {
    let (svc, token) = session();
    for (expression, code) in [
        ("to_char(12, 'abc')", "100138"),
        ("to_char(12, '9.9.9')", "100138"),
        ("to_char(12, 'YYYY')", "100138"),
        ("to_char(12, 'FM')", "100138"),
        ("to_char(12, 'RN')", "100138"),
        ("to_char(12, NULL)", "001026"),
        ("to_char('12', '999')", "000939"),
        // Not recorded well enough, or not supported.
        ("to_char(12::float, '999')", "SNOWMOCK-0001"),
        ("to_char(12, 'XXX')", "SNOWMOCK-0001"),
        ("to_char(12, '9.99EEEE')", "SNOWMOCK-0001"),
        ("to_char(12, '99-99')", "SNOWMOCK-0001"),
        ("to_char(12, '.99')", "SNOWMOCK-0001"),
        ("to_char(12, '999.,')", "SNOWMOCK-0001"),
        ("to_char(12, 'B990')", "SNOWMOCK-0001"),
        ("to_char(12, '999B')", "SNOWMOCK-0001"),
        ("to_char(12, '999:')", "SNOWMOCK-0001"),
        ("to_char(12, '\"x\"S999')", "SNOWMOCK-0001"),
        ("to_char(12, '$999%')", "SNOWMOCK-0001"),
        ("to_char(12, 'FMTM9')", "SNOWMOCK-0001"),
        ("to_char(12, '999,,999')", "SNOWMOCK-0001"),
    ] {
        let got = texts(&svc, &token, &format!("select {expression}"));
        assert_eq!(got, [code], "{expression}");
    }
    let null = texts(&svc, &token, "select to_char(null::number, '999')");
    assert_eq!(null, ["NULL"]);
    // A `NULL` bind or variable has no type.
    let null = texts(&svc, &token, "select to_char(null, '999')");
    assert_eq!(null, ["NULL"]);
    let column = texts(
        &svc,
        &token,
        "select to_varchar(column1, column2) from values (7, 'FM000'), (8, '999')",
    );
    assert_eq!(column, ["[007]", "[   8]"]);
}
