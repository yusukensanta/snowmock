//! What the functions of numbers and bits make of a `VARIANT` or a text that is no
//! number, and of one beside a NULL. Each answer was asked on Snowflake on
//! 2027-01-01 (#1716).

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
        user: Some("numbers".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let table = "create table t as select 'abc'::varchar s, parse_json('\"abc\"') v, 2::int i";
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
fn a_function_of_bits_casts_a_variant_to_fixed() {
    check(&[
        ("bitnot(v)", "100071"),
        ("bitand(v, 1)", "100071"),
        ("bitshiftleft(1, v)", "100071"),
        ("getbit(v, 1)", "100071"),
        ("bitmap_bucket_number(v)", "100071"),
        ("bitmap_bit_position(v)", "100071"),
        ("width_bucket(v, 0, 10, 2)", "100071"),
        ("width_bucket(s, 0, 10, 2)", "100038"),
        ("width_bucket(5, 0, 10, v)", "100071"),
        ("width_bucket(5, 0, 10, s)", "100038"),
        ("width_bucket(5, 0, v, 5)", "100071"),
        ("width_bucket(5, 0, parse_json('true'), 5)", "6"),
        ("width_bucket(parse_json('5'), 0, 10, 5)", "3"),
        ("width_bucket(5, 0, parse_json('10'), parse_json('5'))", "3"),
        ("bitand(s, 1)", "100038"),
        ("bitand(parse_json('[1]'), 15)", "100071"),
        ("bitand(parse_json('\"0x0f\"'), 15)", "100071"),
        ("bitand(to_binary('0F')::variant, 15)", "100071"),
        ("bitand(parse_json('1e39'), 15)", "100046"),
        ("bitand(parse_json('\"12\"'), 4)", "4"),
        ("bitand(parse_json('7.5'), 15)", "8"),
        ("bitand(parse_json('true'), 15)", "1"),
        ("bitand(parse_json('\"1e1\"'), 15)", "10"),
        ("bitand(parse_json('null'), 15)", "null"),
        ("getbit(11, parse_json('true'))", "1"),
        (
            "bitand(to_binary('ff'), to_binary('0f0f'), parse_json('\"left\"'))",
            "000F",
        ),
        ("bitmap_absolute_position(parse_json('-1'), 0)", "-32768"),
    ]);
}

#[test]
fn beside_a_null_nothing_is_read() {
    check(&[
        ("bitand(v, null)", "null"),
        ("bitand(s, null)", "null"),
        ("round(v, null)", "null"),
        ("haversine(v, null, 1, 1)", "null"),
        ("width_bucket(null, v, 10, 2)", "null"),
        ("atan2(s, null)", "null"),
        ("log(s, null)", "null"),
        ("mod('abc', null)", "null"),
        ("power('abc', null)", "null"),
        ("bitand('abc', null)", "null"),
        // It makes a 0 of the NULL.
        ("div0null(v, null)", "100071"),
    ]);
}

/// What isn't read decides which rows there are all the same.
#[test]
fn an_aggregate_beside_a_null_stays_one() {
    check(&[
        // No row at all would be NULL.
        (
            "(select mod(max(s), null) is null from t where false)",
            "true",
        ),
        (
            "(select bitand(max(v), null) is null from t where false)",
            "true",
        ),
        ("(select mod(s, null) from t group by i)", "001104"),
        ("(select mod((select t.s), null))", "null"),
        ("mod((select 'x'), null)", "null"),
    ]);
}

#[test]
fn atan2_takes_a_text() {
    check(&[
        ("round(atan2('1', '2'), 6)", "0.463648"),
        ("round(atan2(' 1 ', i), 6)", "0.463648"),
        ("round(atan2('inf', 2), 6)", "1.570796"),
        ("atan2('abc', 1)", "100038"),
    ]);
}
