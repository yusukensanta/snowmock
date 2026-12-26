//! `FILTER`, `TRANSFORM` and `REDUCE` (#653), as recorded on Snowflake
//! 2026-12-26.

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
    for sql in ["create database d", "use schema d.public"] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

/// The rows, their cells with `, ` between and `; ` between rows, or the error's code.
fn answer(svc: &Service, token: &str, sql: &str) -> String {
    match svc.execute(token, sql) {
        Ok(out) => {
            let cell = |v: &Value| match v {
                Value::Null => "NULL".into(),
                Value::Float(f) => f.to_string(),
                Value::Text(text) => text.split_whitespace().collect(),
                Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                Value::Number { unscaled, scale } => format!("{unscaled}e-{scale}"),
                other => format!("{other:?}"),
            };
            let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join(", ");
            out.rows.iter().map(row).collect::<Vec<_>>().join("; ")
        }
        Err(e) => {
            eprintln!("{sql}: {}", e.error.message);
            format!("ERR {}", e.error.code)
        }
    }
}

fn check(cases: &[(&str, &str)]) {
    let (svc, token) = session();
    let mut wrong = String::new();
    for (sql, expected) in cases {
        let got = answer(&svc, &token, sql);
        if got != *expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn recorded() {
    check(&[
        ("select filter([1,2,3,null], x -> x > 1)", "[2,3]"),
        (
            "select transform([1,2,3,null], x -> x + 1)",
            "[2.000000000000000e+00,3.000000000000000e+00,4.000000000000000e+00,undefined]",
        ),
        ("select reduce([1,2,3], 0, (acc, x) -> acc + x)", "6"),
        (
            "select filter([], x -> true), filter(null, x -> true)",
            "[], NULL",
        ),
        ("select transform(parse_json('null'), x -> 1)", "NULL"),
        (
            "select reduce([], 10, (a, x) -> a + x), reduce([1,null,3], 0, (a, x) -> a + x)",
            "10, NULL",
        ),
        ("select transform([1,2], x int -> x * 10)", "[10,20]"),
        (
            "select filter([1,'a',2.5,true,parse_json('null'),null], x -> x is not null)",
            "[1,\"a\",2.5,true,null]",
        ),
        (
            "select transform([1,2], x -> x || 'a'), transform(['a','b'], x -> upper(x))",
            "[\"1a\",\"2a\"], [\"A\",\"B\"]",
        ),
        (
            "select transform([1,2], x -> x > 1), transform([1.5,2], x -> x)",
            "[false,true], [1.5,2]",
        ),
        (
            "select transform([1,2], x -> null)",
            "[undefined,undefined]",
        ),
        ("select transform([{'a':1},{'a':2}], x -> x:a)", "[1,2]"),
        (
            "select filter([{'a':1},{'a':2}], x -> x:a::int > 1)",
            "[{\"a\":2}]",
        ),
        (
            "select transform([[1,2],[3]], x -> transform(x, y -> y + 1))",
            "[[2.000000000000000e+00,3.000000000000000e+00],[4.000000000000000e+00]]",
        ),
        (
            "select transform([1,2], (x, y) -> x), transform([1,2], (x, y) -> y)",
            "[1,2], [0,1]",
        ),
        ("select transform([1], x -> (select 1))", "[1]"),
        ("select transform(parse_json('5'), x -> x)", "[5]"),
        (
            "select filter(parse_json('{\"a\":1}'), x -> true), reduce(parse_json('5'), 0, (a, x) -> x)",
            "[{\"a\":1}], 5",
        ),
        (
            "select reduce([1,2], 0, (a, x) -> x), reduce(['a','b'], '', (a, x) -> a || x)",
            "2, ab",
        ),
        ("select reduce([1,2], 100, (a, x) -> a)", "100"),
        (
            "select reduce([1,2], [], (a, x) -> array_append(a, x * 2))",
            "[2.000000000000000e+00,4.000000000000000e+00]",
        ),
        (
            "select reduce([1,2,3], 0, (a, x) -> iff(x > 1, a + x, a))",
            "5",
        ),
        (
            "select reduce(null, 0, (a, x) -> a), reduce([1,2], null, (a, x) -> x), reduce([0.1,0.2], 0, (a, x) -> a + x)",
            "NULL, 2, 0.30000000000000004",
        ),
        (
            "select reduce([1,null], 5, (a, x) -> x), reduce([parse_json('null')], 5, (a, x) -> x)",
            "NULL, null",
        ),
        (
            "select transform([1,parse_json('null'),null], x -> x), transform([1,null], x -> nvl(x, 9))",
            "[1,null,undefined], [1,9]",
        ),
        (
            "select filter([1,2,null], x -> x is null), filter([parse_json('null')], x -> is_null_value(x))",
            "[undefined], [null]",
        ),
        ("select transform([1], x -> typeof(x))", "[\"INTEGER\"]"),
        (
            "select transform([1.5::float], x -> x), transform(['2024-01-01'::date], d date -> dateadd(day, 1, d))",
            "[1.500000000000000e+00], [\"2024-01-02\"]",
        ),
        (
            "select transform([1], x -> x::number(10,2)), transform([3], x -> x / 2), transform([1], x -> x + 1.5)",
            "[1], [1.500000000000000e+00], [2.500000000000000e+00]",
        ),
    ]);
}

#[test]
fn columns_and_refusals() {
    check(&[
        (
            "select k, transform(a, x -> x + k), filter(a, x -> x > k), reduce(a, k, (acc, x) -> acc + x) from (select 1 k, [1,2] a union all select 2, [3] union all select 3, null union all select null, [1]) order by k",
            "1, [2.000000000000000e+00,3.000000000000000e+00], [2], 4; 2, [5.000000000000000e+00], [3], 5; 3, NULL, NULL, NULL; NULL, [undefined], [], NULL",
        ),
        (
            "select transform(a, x -> x * 2), count(*) from (select [1] a union all select [1]) group by all",
            "[2.000000000000000e+00], 2",
        ),
        ("select filter([1], x -> 1)", "ERR 001044"),
        ("select filter('a', x -> true)", "ERR 001044"),
        ("select transform({'a':1}, x -> x)", "ERR 001044"),
        ("select filter([1], x -> x)", "ERR 001044"),
        ("select transform(['a'], x int -> x)", "ERR 100071"),
        ("select transform([1], 1)", "ERR 001044"),
        ("select reduce([1], 0, x -> x)", "ERR 001044"),
    ]);
}

#[test]
fn values_keep_their_digits_and_names_their_lambda() {
    check(&[
        (
            "select transform([1], x int -> transform([1.7], x -> x))",
            "[[1.7]]",
        ),
        (
            "select transform([1.7], x -> transform([x], x int -> x))",
            "[[2]]",
        ),
        (
            "select reduce([1], 123456789012345.123456789012345::number(38,15), (a, q) -> a)",
            "123456789012345123456789012345e-15",
        ),
        (
            "select reduce([1], 1.0::float, (a, q) -> a || '|')",
            "ERR SNOWMOCK-0001",
        ),
        (
            "select reduce([], 1.5::float, (a, q) -> 0)",
            "ERR SNOWMOCK-0001",
        ),
        (
            "select reduce([1,1,1,1,1,1], 1, (a, q) -> a * 1.5)",
            "ERR SNOWMOCK-0001",
        ),
        (
            "select reduce([1,2], 0, (a, x int) -> a + x::number(10,2))",
            "300e-2",
        ),
        ("select reduce(['a'], 0, (a, x) -> a || x)", "0a"),
    ]);
}
