//! `TO_VARCHAR` of a binary value with a format, and what `TO_BINARY` refuses. Each
//! answer was asked on Snowflake on 2027-01-02 (#1716).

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
        user: Some("formats".into()),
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
fn a_binary_value_is_written_by_its_format() {
    check(&[
        ("to_varchar(b, 'UTF-8')", "AA"),
        ("to_char(b, 'utf8')", "AA"),
        ("to_varchar(b, 'HEX')", "4141"),
        ("to_varchar(b, 'hex')", "4141"),
        ("to_varchar(b, 'BASE64')", "QUE="),
        ("to_varchar(b, upper('base64'))", "QUE="),
        ("to_varchar(b, 'x')", "100153"),
        ("to_varchar(b, 'HEX ')", "100153"),
        ("to_varchar(b, '')", "100153"),
        ("to_varchar(b, s)", "100153"),
        ("to_varchar(b, null::varchar)", "null"),
        ("to_varchar(null::binary, 'x')", "null"),
        ("to_varchar(b, null)", "001026"),
        ("to_varchar(b, 1)", "001026"),
        ("to_varchar(b, v)", "001026"),
        ("to_varchar(b, d)", "001026"),
        ("to_varchar(b, b)", "001026"),
        ("to_varchar(b, 'HEX', 1)", "000939"),
        ("to_varchar(to_binary('FF', 'HEX'), 'UTF-8')", "100146"),
        (
            "(select listagg(to_varchar(b, x), ',') within group (order by x desc) \
             from t, (select column1 x from values ('HEX'), ('BASE64'), (null)))",
            "4141,QUE=",
        ),
    ]);
}

#[test]
fn to_binary_refuses_other_types() {
    check(&[
        ("to_binary(null, 'UTF-8')", "000939"),
        ("to_binary(v, 'UTF-8')", "000939"),
        ("to_binary(b, 'UTF-8')", "000939"),
        ("to_binary(o, 'UTF-8')", "001007"),
        ("to_binary(a)", "001007"),
        ("to_binary(i, 'HEX')", "001007"),
        ("to_binary(bo, 'UTF-8')", "001007"),
        ("try_to_binary(o, 'HEX')", "001007"),
        ("try_to_binary(null, 'HEX')", "001065"),
        ("try_to_binary(null)", "001065"),
        ("to_binary(null)", "null"),
        ("to_binary(s, null)", "null"),
        ("to_binary(s, 'HEX')", "12"),
    ]);
}
