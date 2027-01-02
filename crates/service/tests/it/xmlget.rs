//! `XMLGET` without XML. Each answer was asked on Snowflake on 2027-01-02 (#1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The value of each expression, or the code of its error.
fn check(cases: &[(&str, &str)]) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("xml".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let table = "create table t as select to_binary('4141', 'HEX') b, 2::int i, \
        2::variant v, '12'::varchar s, '2024-01-31'::date d, true bo, array_construct(1) a, \
        object_construct('k', 1) o";
    svc.execute(&token, table).unwrap();
    for (call, expected) in cases {
        let got = match svc.execute(&token, &format!("select ({call})::varchar from t")) {
            Ok(out) => match &out.rows[0][0] {
                Value::Null => "null".to_string(),
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            },
            Err(e) => e.error.code,
        };
        assert_eq!(got, *expected, "{call}");
    }
}

#[test]
fn what_is_no_xml_has_no_elements() {
    check(&[
        ("xmlget(v, 'a')", "null"),
        ("xmlget(o, 'k')", "null"),
        ("xmlget(a, 'a')", "null"),
        ("xmlget(i, 'a')", "null"),
        ("xmlget(bo, 'a')", "null"),
        ("xmlget(null, 'a')", "null"),
        ("xmlget(v, null)", "null"),
        ("xmlget(v, i)", "null"),
        ("xmlget(v, d)", "null"),
        ("xmlget(v, 'a', 1)", "null"),
        ("xmlget(v, 'a', -1)", "null"),
        ("xmlget(v, 'a', s)", "null"),
        ("xmlget(v, 'a', v)", "null"),
        ("xmlget(v, 'a', null)", "null"),
        ("xmlget(v, 'a'):\"$\"", "null"),
    ]);
}

#[test]
fn what_xmlget_refuses() {
    check(&[
        ("xmlget(s, 'a')", "001044"),
        ("xmlget(d, 'a')", "001044"),
        ("xmlget(b, 'a')", "001044"),
        ("xmlget(v, a)", "001044"),
        ("xmlget(v, b)", "001044"),
        ("xmlget(v, 'a', bo)", "001044"),
        ("xmlget(v, 'a', d)", "001044"),
        ("xmlget(v, 'a', a)", "001044"),
        ("xmlget(v, 'a', 'x')", "100038"),
        ("xmlget(v)", "000938"),
        ("xmlget(v, 'a', 1, 2)", "000939"),
    ]);
}
