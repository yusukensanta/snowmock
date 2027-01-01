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
