//! Lambdas in the body of a function written in SQL (#827). The rows are those
//! of Snowflake, recorded 2026-12-28.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("lambda".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t (a array, v int)",
        "insert into t select array_construct(1, 2, 3), 2",
        "create function above(x array, k int) returns array as 'filter(x, v -> v > k)'",
        "create function shadowed(x array, v int) returns array as 'filter(x, v -> v > 1)'",
        "create function nest(x array, k int) returns array \
         as 'transform(x, v -> filter(x, v -> v > k))'",
        "create function each(k int) returns table (r array, c int) \
         as 'select transform(a, v -> v + k), v from (select array_construct(1) a, 100 v)'",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// The first row, its values without spaces.
fn row(sql: &str) -> Vec<String> {
    let (svc, token) = session();
    let out = svc
        .execute(&token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error.message));
    out.rows[0]
        .iter()
        .map(|value| match value {
            Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
            Value::Text(text) => text.chars().filter(|c| !c.is_whitespace()).collect(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn an_argument_is_not_the_lambdas_variable() {
    // The column `v` is the argument, the variable `v` the element.
    assert_eq!(
        row("select above(a, v), above(a, 0) from t"),
        ["[3]", "[1,2,3]"]
    );
}

#[test]
fn a_parameter_wins_over_a_variable_of_its_name() {
    assert_eq!(
        row("select shadowed(a, 0), shadowed(a, 9) from t"),
        ["[]", "[1,2,3]"]
    );
}

#[test]
fn lambdas_nest_and_stand_in_a_table_function() {
    assert_eq!(row("select nest(a, 1) from t"), ["[[2,3],[2,3],[2,3]]"]);
    assert_eq!(
        row("select * from table(each(1))"),
        ["[2.000000000000000e+00]", "100"]
    );
}
