//! A written `NULL` among the arguments of `GREATEST` and `LEAST` (#291), as
//! recorded on Snowflake 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_written_null_converts_nothing() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let t = "from values (1.25, 'zz') t(x, s)";
    let mut wrong = String::new();
    for (sql, expected) in [
        ("select greatest(1, 'x', null)".to_string(), "NULL"),
        ("select least(null, 'x', 1)".into(), "NULL"),
        ("select greatest('x', 1, null)".into(), "NULL"),
        ("select greatest(1, 'x', null::int)".into(), "NULL"),
        (format!("select least(s, 1, null) {t}"), "NULL"),
        (format!("select greatest(x, null) {t}"), "NULL"),
        (
            "select greatest(to_date('2020-01-01'), 'x', null)".into(),
            "NULL",
        ),
        ("select greatest('abc', null)".into(), "NULL"),
        // A `NULL` in a column doesn't keep the others from being converted.
        (
            "select greatest(n, s) from values (null, 'x'), (2, '3') t(n, s)".into(),
            "ERR 100038",
        ),
        ("select greatest(1, 'x')".into(), "ERR 100038"),
    ] {
        let got = match svc.execute(&token, &sql) {
            Ok(out) if out.rows[0][0] == Value::Null => "NULL".to_string(),
            Ok(out) => format!("{:?}", out.rows[0][0]),
            Err(e) => format!("ERR {}", e.error.code),
        };
        if got != expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    // The type is that of all the arguments together.
    for (sql, expected) in [
        (
            "select system$typeof(greatest(1.5, null, 10.25))",
            "NUMBER(4,2)",
        ),
        (
            "select system$typeof(greatest(to_date('2020-01-01'), 'x', null))",
            "DATE",
        ),
    ] {
        match svc.execute(&token, sql) {
            Ok(out) => match &out.rows[0][0] {
                Value::Text(ty) if ty.split('[').next() == Some(expected) => {}
                other => wrong = format!("{wrong}\n{sql}\n  expected {expected}, got {other:?}"),
            },
            Err(e) => wrong = format!("{wrong}\n{sql}\n  {}", e.error.message),
        }
    }
    // Texts and times keep their lengths and scales.
    for (value, expected) in [
        ("greatest('abc'::varchar(5), null)", "VARCHAR(134217728)"),
        ("greatest('12:00:00'::time(3), null)", "TIME(3)"),
        (
            "greatest('2024-01-01'::timestamp_ntz(3), '2024-01-02', null)",
            "TIMESTAMP_NTZ(3)",
        ),
    ] {
        let sql = format!("select system$typeof({value})");
        match svc.execute(&token, &sql) {
            Ok(out) => match &out.rows[0][0] {
                Value::Text(ty) if ty.split('[').next() == Some(expected) => {}
                other => wrong = format!("{wrong}\n{sql}\n  expected {expected}, got {other:?}"),
            },
            Err(e) => wrong = format!("{wrong}\n{sql}\n  {}", e.error.message),
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
