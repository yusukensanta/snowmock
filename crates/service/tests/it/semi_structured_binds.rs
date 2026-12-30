//! Binds typed `VARIANT`, `OBJECT` or `ARRAY` (#1361), as recorded with the Python
//! connector in `recordings/2026-12-30-driver.jsonl`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("binds".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create table b (id int, v variant, o object, a array)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

fn run(
    (svc, token): &(Service, String),
    sql: &str,
    kind: &str,
    value: Option<&str>,
) -> Result<QueryOutcome, (String, String)> {
    let binds: BTreeMap<usize, Bind> = [(1, Bind::new(kind, value))].into();
    svc.execute_with_binds(token, sql, &binds)
        .map_err(|e| (e.error.code.clone(), e.error.message.clone()))
}

#[test]
fn a_value_of_a_semi_structured_type_is_refused_with_002040() {
    let session = session();
    let cases = [
        ("VARIANT", Some("7")),
        ("VARIANT", None),
        ("OBJECT", Some("{}")),
        ("ARRAY", Some("[1]")),
    ];
    for (kind, value) in cases {
        for sql in ["select ?", "insert into b (id, v) select 1, ?"] {
            let (code, message) = run(&session, sql, kind, value).unwrap_err();
            assert_eq!(code, "002040", "{kind} {value:?}: {sql}");
            let text = format!("SQL compilation error:\nUnsupported data type '{kind}'.");
            assert_eq!(message, text, "{sql}");
        }
    }
}

#[test]
fn a_null_of_type_object_or_array_is_a_value() {
    let session = session();
    for (kind, ty, column) in [
        ("OBJECT", SfType::Object, "o"),
        ("ARRAY", SfType::Array, "a"),
    ] {
        let out = run(&session, "select ?", kind, None).unwrap();
        assert_eq!(out.columns[0].ty, ty);
        assert_eq!(out.rows, [[Value::Null]]);
        let out = run(&session, "select typeof(?::variant)", kind, None).unwrap();
        assert_eq!(out.rows, [[Value::Null]]);
        for sql in [
            format!("insert into b (id, {column}) values (1, ?)"),
            format!("insert into b (id, {column}) select 2, ?"),
        ] {
            run(&session, &sql, kind, None).unwrap();
        }
    }
    let (svc, token) = &session;
    let count = svc
        .execute(
            token,
            "select count(*) from b where o is null and a is null",
        )
        .unwrap();
    assert_eq!(
        count.rows[0][0],
        Value::Number {
            unscaled: 4,
            scale: 0
        }
    );
}
