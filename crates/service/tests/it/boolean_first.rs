//! A boolean before a `VARIANT` or a text, and the `BOOL…` functions, which read both
//! of their arguments. Each answer was asked on Snowflake on 2027-01-01 (#1716).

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
        user: Some("booleans".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let table = "create table t as select true bo, 2::variant v, '12'::varchar s, 2::int i, \
        '2024-01-31'::date d, array_construct(1) a";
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
fn greatest_takes_the_type_before_the_variant() {
    check(&[
        ("greatest(bo, v)", "100071"),
        ("least(bo, v)", "100071"),
        ("greatest_ignore_nulls(bo, v)", "100071"),
        ("greatest_ignore_nulls(null::boolean, v)", "100071"),
        ("greatest(true, parse_json('1'), 1)", "100071"),
        ("greatest(1, true, parse_json('7'))", "100071"),
        ("greatest(true, parse_json('false'))", "true"),
        ("greatest(true, parse_json('\"no\"'))", "true"),
        ("greatest(null, true, parse_json('7'))", "null"),
        ("greatest(bo, null, v)", "null"),
        ("greatest(parse_json('7'), true)", "7"),
        ("greatest(i, v)", "2"),
    ]);
}

#[test]
fn a_conditional_of_a_boolean_and_a_variant_is_a_boolean() {
    check(&[
        ("nvl(null::boolean, parse_json('7'))", "100071"),
        ("coalesce(null::boolean, parse_json('7'))", "100071"),
        ("iff(false, true, parse_json('7'))", "100071"),
        ("case when false then true else v end", "100071"),
        ("nvl(null::boolean, parse_json('\"true\"'))", "true"),
        ("coalesce(null::boolean, parse_json('7'), 1)", "100071"),
        ("coalesce(null::boolean, 1, parse_json('7'))", "100071"),
        ("coalesce(null::boolean, 1, true, parse_json('7'))", "true"),
        (
            "coalesce(null::boolean, null::variant, null::boolean, 1)",
            "true",
        ),
        (
            "case when false then true when true then 1 else parse_json('7') end",
            "100071",
        ),
        ("decode(1, 2, true, parse_json('7'))", "100071"),
        ("nvl2(null, true, parse_json('7'))", "100071"),
        ("case 1 when 2 then true else parse_json('7') end", "100071"),
        ("nvl(bo, v)", "true"),
        ("nvl(v, bo)", "2"),
        ("iff(false, v, bo)", "true"),
        ("lag(i, 1, boolor(i, 0)) over (order by i)", "true"),
    ]);
}

/// A condition of a `BOOL…` function comes before a division that is written first.
#[test]
fn a_bool_function_guards_a_division() {
    check(&[(
        "(select count(*) from values (0), (2) x (n) where 10 / n > 1 and booland(n, 1))",
        "1",
    )]);
}

#[test]
fn nullif_reads_the_second_value_as_the_first() {
    check(&[
        ("nullif(bo, s)", "100037"),
        ("nullif(true, 'TRUE')", "null"),
        ("nullif(s, bo)", "12"),
        ("nullif('true', true)", "null"),
        ("nullif('TRUE', true)", "TRUE"),
        ("nullif(i, a)", "001038"),
        // The first value is drawn once.
        (
            "(select count_if(x) from (select nullif(nullif(uniform(0, 2, random()), 2) = 1, \
             'true') x from table(generator(rowcount => 200))))",
            "0",
        ),
        ("nullif(a, d)", "001038"),
        ("nullif(a, null)::varchar", "[1]"),
    ]);
}

#[test]
fn the_bool_functions_read_both_arguments() {
    check(&[
        ("boolor(1, parse_json('\"abc\"'))", "100071"),
        ("boolor(i, parse_json('\"abc\"'))", "100071"),
        ("booland(0, parse_json('\"abc\"'))", "100071"),
        ("booland(0, 'abc')", "100038"),
        ("boolxor(parse_json('\"abc\"'), null)", "100071"),
        ("booland(parse_json('\"abc\"'), null)", "100071"),
        ("boolor(null, parse_json('\"abc\"'))", "100071"),
        ("boolor('abc', null)", "100038"),
        ("boolor(1, s)", "true"),
        ("boolor(i, null)", "true"),
        ("booland(0, null)", "false"),
        ("boolor(parse_json('0.4'), 0)", "false"),
        ("boolor(parse_json('0.5'), 0)", "true"),
        ("boolor(parse_json('true'), 0)", "true"),
    ]);
}
