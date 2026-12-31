//! A number or a string under `NOT`, `AND` or `OR` is read as a `BOOLEAN`
//! (#1537). Recorded on Snowflake 2026-12-31.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create table s (k int, s varchar, n int, f float)",
        "insert into s values (1, 'true', 1, 0.5), (2, 'false', 0, 0), (3, null, null, null), \
         (4, 'yes', 5, 0.25)",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

/// `T`, `F` or `N` for each row of the first column of `sql`.
fn answers(svc: &Service, token: &str, sql: &str) -> String {
    match svc.execute(token, sql) {
        Ok(out) => out
            .rows
            .iter()
            .map(|row| match &row[0] {
                Value::Boolean(true) => 'T',
                Value::Boolean(false) => 'F',
                Value::Null => 'N',
                other => panic!("{sql}: {other:?}"),
            })
            .collect(),
        Err(e) => e.error.message.clone(),
    }
}

#[test]
fn an_operand_that_is_a_number_or_a_string() {
    let (svc, token) = session();
    for (value, recorded) in [
        ("not n", "FTNF"),
        ("not s", "FTNF"),
        ("not f", "FTNF"),
        ("not (n + 1)", "FFNF"),
        ("n and true", "TFNT"),
        ("s or false", "TFNT"),
        ("n and s", "TFNT"),
        ("2.5 and 'on'", "TTTT"),
        ("'no' or -1", "TTTT"),
        ("null and 0", "FFFF"),
        ("null or 1", "TTTT"),
        ("false and 'abc'", "FFFF"),
        ("not ' true '", "FFFF"),
    ] {
        let sql = format!("select {value} from s order by k");
        assert_eq!(answers(&svc, &token, &sql), recorded, "{value}");
    }
}

#[test]
fn a_condition_and_an_argument_of_decode() {
    let (svc, token) = session();
    for (sql, recorded) in [
        ("select n = 5 from s where not n", "F"),
        ("select n = 5 from s where n and s order by k", "FT"),
        (
            "select decode(not n, true, true, false) from s order by k",
            "FTFF",
        ),
        (
            "select decode(true, s or false, true, false) from s order by k",
            "TFFT",
        ),
    ] {
        assert_eq!(answers(&svc, &token, sql), recorded, "{sql}");
    }
}

#[test]
fn a_string_that_is_no_boolean() {
    let (svc, token) = session();
    for sql in [
        "select not 'abc'",
        "select not ''",
        "select 'abc' or false from s",
    ] {
        let code = svc.execute(&token, sql).map_err(|e| e.error.code.clone());
        assert_eq!(code.err().as_deref(), Some("100037"), "{sql}");
    }
}

#[test]
fn a_view_and_its_ddl() {
    let (svc, token) = session();
    for sql in [
        "create view v as select not n as c from s",
        "create table t (a int, b int)",
        "create view w as select b from t",
        "alter table t drop column b",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    let ddl = |what: &str| {
        let out = svc.execute(&token, &format!("select get_ddl({what})"));
        match out.map(|out| out.rows[0][0].clone()) {
            Ok(Value::Text(text)) => text,
            other => panic!("{what}: {:?}", other.map_err(|e| e.error.message.clone())),
        }
    };
    assert!(ddl("'view', 'v'").contains("view V(\n\tC\n) as select not n"));
    // A view that no longer plans is written with the columns it was made with.
    assert!(ddl("'schema', 'd.public'").contains("view W(\n\tB\n) as select b from t;"));
}

/// The view could be made before, and never read.
#[test]
fn a_view_of_an_unnamed_operator_is_refused() {
    let (svc, token) = session();
    let made = svc.execute(&token, "create view v as select not n from s");
    let code = made.map_err(|e| e.error.code.clone());
    assert_eq!(code.err().as_deref(), Some("002022"));
}
