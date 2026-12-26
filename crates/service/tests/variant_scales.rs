//! A time or timestamp in a `VARIANT` keeps the scale of its type, which `FF`
//! in an output format writes. Recorded on Snowflake 2026-12-26 (#579).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_710_072_000_000_000,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let formats = ["TIMESTAMP_NTZ", "TIMESTAMP_TZ", "TIMESTAMP_LTZ", "TIME"]
        .map(|kind| format!("{kind}_OUTPUT_FORMAT = 'HH24:MI:SS.FF'"))
        .join(", ");
    for sql in [
        format!("alter session set {formats}, timezone = 'UTC'"),
        "create database d".to_string(),
        "create table v (v variant, a array)".to_string(),
        "insert into v select '2026-04-03 01:02:03.5'::timestamp_ntz(3)::variant, \
         array_construct('01:02:03'::time(0), '01:02:03.5'::time(6), \
         '2026-04-03 01:02:03'::timestamp_ntz(1), '2026-04-03 01:02:03.5 +01:00'::timestamp_tz(2), \
         '2026-04-03 01:02:03'::timestamp_ltz(4))"
            .to_string(),
    ] {
        svc.execute(&token, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    (svc, token)
}

fn text(svc: &Service, token: &str, expr: &str) -> String {
    let sql = format!("select ({expr})::varchar from v");
    let out = svc
        .execute(token, &sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    match &out.rows[0][0] {
        Value::Text(text) => text.clone(),
        Value::Boolean(b) => b.to_string(),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_variant_keeps_the_scale_of_a_time() {
    let (svc, token) = session();
    for (expr, want) in [
        ("v", "01:02:03.500"),
        ("to_json(v)", r#""01:02:03.500""#),
        (
            "to_json(a)",
            r#"["01:02:03.","01:02:03.500000","01:02:03.0","01:02:03.50","01:02:03.0000"]"#,
        ),
        // A cast back takes the scale of the type it is cast to.
        ("v::timestamp_ntz", "01:02:03.500000000"),
        ("v::timestamp_ntz(5)", "01:02:03.50000"),
        ("v::timestamp_ntz::variant", "01:02:03.500000000"),
        ("as_timestamp_ntz(v)", "01:02:03.500000000"),
        ("get(a, 0)::time", "01:02:03.000000000"),
        (
            "to_json(split('01:02:03.5'::time(1), 'x'))",
            r#"["01:02:03.5"]"#,
        ),
        (
            "array_to_string(array_construct('2026-04-03'::timestamp_ntz(2)), ',')",
            "00:00:00.00",
        ),
        (
            "to_json(object_insert(object_construct(), 'k', '01:02:03'::time(4)))",
            r#"{"k":"01:02:03.0000"}"#,
        ),
        (
            "to_json(strtok_to_array('2026-04-03 01:02:03'::timestamp_ltz(2), 'x'))",
            r#"["01:02:03.00"]"#,
        ),
        (
            "to_json(split('2026-04-03 01:02:03 +02:00'::timestamp_tz(5), 'x'))",
            r#"["01:02:03.00000"]"#,
        ),
        // The scale is no part of the value.
        (
            "'01:02:03'::time(2)::variant = '01:02:03'::time(5)::variant",
            "true",
        ),
        (
            "to_json(array_distinct(array_construct('01:02:03'::time(2), '01:02:03'::time(5))))",
            r#"["01:02:03.00"]"#,
        ),
    ] {
        assert_eq!(text(&svc, &token, expr), want, "{expr}");
    }
}

#[test]
fn values_that_differ_in_scale_are_one() {
    let (svc, token) = session();
    for sql in [
        "create table s (v variant)",
        "insert into s select '01:02:03'::time(2)::variant",
        "insert into s select '01:02:03'::time(5)::variant",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let all = |expr: &str| {
        let out = svc.execute(&token, &format!("select ({expr})::varchar from s"));
        match &out.unwrap().rows[0][0] {
            Value::Text(text) => text.clone(),
            other => panic!("{expr}: {other:?}"),
        }
    };
    assert_eq!(all("approx_count_distinct(v)"), "1");
    assert_eq!(all("approx_count_distinct(array_construct(v))"), "1");
    let top = all("to_json(approx_top_k(v, 5))");
    assert!(top.ends_with(",2]]"), "{top}");
    assert_eq!(
        text(
            &svc,
            &token,
            "to_json(transform([1], x -> '01:02:03'::time(2)))"
        ),
        r#"["01:02:03.00"]"#
    );
}
