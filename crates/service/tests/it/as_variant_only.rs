//! `AS_INTEGER` and `AS_TIMESTAMP_*` read a `VARIANT` alone (#1300). Recorded
//! on Snowflake 2026-12-31.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const FUNCTIONS: [&str; 4] = [
    "as_integer",
    "as_timestamp_ntz",
    "as_timestamp_ltz",
    "as_timestamp_tz",
];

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
        "create table t (v variant, a array, o object, f float, s varchar)",
        "insert into t select parse_json('1'), array_construct(1), \
         object_construct('a', 1), 1.5, 'x'",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

#[test]
fn a_value_that_is_no_variant_is_refused() {
    let (svc, token) = session();
    for function in FUNCTIONS {
        for argument in ["a", "o", "f", "s", "1", "true", "array_construct()"] {
            let sql = format!("select {function}({argument}) from t");
            let found = svc.execute(&token, &sql).map_err(|e| e.error.code.clone());
            assert_eq!(found.err().as_deref(), Some("001007"), "{sql}");
        }
    }
}

#[test]
fn a_variant_and_an_untyped_null_are_read() {
    let (svc, token) = session();
    for function in FUNCTIONS {
        // Snowflake refuses the written NULL; a driver's bound one looks the same.
        for argument in [
            "v",
            "a[0]",
            "o:a",
            "null",
            "iff(true, v, null)",
            "to_variant(f)",
        ] {
            let sql = format!("select {function}({argument}) from t");
            svc.execute(&token, &sql).map_err(|e| e.error).unwrap();
        }
    }
    // Other `AS_…` functions still take an ARRAY, an OBJECT and a NULL.
    let sql = "select as_date(null), as_boolean(a), as_array(o), as_char(o) from t";
    svc.execute(&token, sql).map_err(|e| e.error).unwrap();
}

/// The other `AS_…` functions make a `VARIANT` of a number or a boolean
/// (recorded on Snowflake 2027-01-01, #1300).
#[test]
fn a_number_or_a_boolean_is_made_a_variant() {
    let (svc, token) = session();
    let first = |sql: &str| {
        let out = svc.execute(&token, sql).map_err(|e| e.error.code.clone());
        out.map(|out| format!("{:?}", out.rows[0][0]))
    };
    for (expression, expected) in [
        ("as_boolean(true)", "Boolean(true)"),
        ("as_boolean(1)", "Null"),
        ("as_boolean(f > 1)", "Boolean(true)"),
        ("as_double(1)", "Float(1.0)"),
        ("as_real(1.5)", "Float(1.5)"),
        ("as_double(f)", "Float(1.5)"),
        ("as_double(true)", "Null"),
        ("as_varchar(1)", "Null"),
        ("as_char(true)", "Null"),
        ("as_date(1)", "Null"),
        ("as_date(f)", "Null"),
        ("as_time(1.5)", "Null"),
        ("as_binary(true)", "Null"),
        ("as_array(1)", "Null"),
        ("as_object(1.5)", "Null"),
    ] {
        let sql = format!("select {expression} from t");
        assert_eq!(first(&sql).as_deref(), Ok(expected), "{sql}");
    }
    for function in [
        "as_boolean",
        "as_double",
        "as_varchar",
        "as_date",
        "as_array",
        "as_object",
        "as_binary",
        "as_time",
    ] {
        for argument in ["s", "'x'", "current_date"] {
            let sql = format!("select {function}({argument}) from t");
            assert_eq!(first(&sql).err().as_deref(), Some("001044"), "{sql}");
        }
    }
}
