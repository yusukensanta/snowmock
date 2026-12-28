//! What was left of `VARIANT` (#591), each recorded on Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let now = Timestamp::from_micros(1_710_072_000_000_000);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(now)));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    (svc, token)
}

/// The text that functions of values give has the longest length a string has.
#[test]
fn text_of_a_value_is_as_long_as_a_string_can_be() {
    let (svc, token) = session();
    for expr in [
        "to_json(parse_json('1'))",
        "typeof(parse_json('1'))",
        "array_to_string(array_construct(1), ',')",
        "as_varchar(parse_json('\"a\"'))",
        "as_char(parse_json('\"a\"'))",
    ] {
        let sql = format!("select x from (select {expr} as x)");
        let out = svc.execute(&token, &sql).unwrap();
        let longest = SfType::Varchar {
            length: 134_217_728,
        };
        assert_eq!(out.columns[0].ty, longest, "{expr}");
    }
}

/// A `VARIANT` column takes no number as its `DEFAULT`; the other two do.
#[test]
fn a_number_is_no_default_of_a_variant() {
    let (svc, token) = session();
    for default in [
        "1",
        "-1",
        "1.5",
        "1+1",
        "1e0",
        "1::float",
        "abs(1)",
        "length('a')",
    ] {
        let sql = format!("create or replace table t (v variant default {default})");
        let error = svc.execute(&token, &sql).unwrap_err().error;
        assert_eq!(error.code, "002262", "{default}: {error}");
        assert_eq!(
            error.message,
            "SQL compilation error:\nDefault value data type does not match data type for column V"
        );
    }
    for column in [
        "v variant default 'x'",
        "v variant default parse_json('1')",
        "v variant default 1::variant",
        "v variant default to_variant(1)",
        "v variant default null",
        "v variant default true",
        "v variant default 1>0",
        "v variant default current_date",
        "o object default 1",
        "a array default 1",
    ] {
        let sql = format!("create or replace table t ({column})");
        if let Err(e) = svc.execute(&token, &sql) {
            panic!("{sql}: {}", e.error);
        }
    }
    svc.execute(&token, "create or replace table t (i int)")
        .unwrap();
    let add = "alter table t add column v variant default 1";
    let error = svc.execute(&token, add).unwrap_err().error;
    assert_eq!(error.code, "002262", "{error}");
}

/// Also recorded on 2026-12-28: a numeric string beside a number keeps its own
/// places, and a path and a cast of it are two keys.
#[test]
fn a_string_beside_a_number_and_a_path_beside_its_cast() {
    let (svc, token) = session();
    let rows = |sql: &str| {
        let out = svc.execute(&token, sql).unwrap();
        out.rows
            .iter()
            .map(|row| {
                let cells = row.iter().map(|value| match value {
                    snowmock_core::Value::Text(text) => text.clone(),
                    value => format!("{value:?}"),
                });
                cells.collect::<Vec<_>>().join(" ")
            })
            .collect::<Vec<_>>()
    };
    let number = |unscaled, scale| format!("Number {{ unscaled: {unscaled}, scale: {scale} }}");
    let picked = rows(
        "select greatest('1.5', 9), least('1.5', 9), greatest(9, '1.5'), greatest('1.5', 9, 2)",
    );
    let nine = number(90, 1);
    assert_eq!(picked, [format!("{nine} {} {nine} {nine}", number(15, 1))]);
    // An exact number beside a double is compared as a double.
    let same = rows("select 100000000000000000001 = 1e20::float");
    assert_eq!(same, ["Boolean(true)"]);
    let grouped = rows(
        "select v:a, v:a::int, count(*) from (select parse_json('{\"a\":1}') v \
         union all select parse_json('{\"a\":1}') union all select parse_json('{\"a\":2}')) \
         group by v:a, v:a::int order by 2",
    );
    let group = |key: u8, count| format!("{key} {} {}", number(key.into(), 0), number(count, 0));
    assert_eq!(grouped, [group(1, 2), group(2, 1)]);
}
