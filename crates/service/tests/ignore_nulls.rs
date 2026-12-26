//! `IGNORE NULLS` written inside the parentheses, after an argument that is a
//! call (#581). The expected rows are Snowflake's (recorded 2026-12-26). `LAG`
//! and `LEAD` take the clause only after their parentheses (#622).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create table t (id int, s varchar)",
        "insert into t values (1, 'a'), (2, null), (3, 'c'), (4, null)",
    ] {
        svc.execute(&token, sql).ok().unwrap();
    }
    (svc, token)
}

/// The values of `call` over `t` by `id`, `-` for NULL.
fn column(svc: &Service, token: &str, call: &str) -> String {
    let sql = format!("select ({call})::varchar from t order by id");
    let out = match svc.execute(token, &sql) {
        Ok(out) => out,
        Err(e) => panic!("{sql}: {}", e.error),
    };
    let text = |row: &Vec<Value>| match &row[0] {
        Value::Null => "-".to_string(),
        Value::Text(text) => text.clone(),
        value => format!("{value:?}"),
    };
    out.rows.iter().map(text).collect::<Vec<_>>().join(",")
}

#[test]
fn the_clause_belongs_to_the_window_function() {
    let (svc, token) = session();
    let up = "over (order by id)";
    let down = "over (order by id desc)";
    for (call, expected) in [
        ("last_value(upper(s) ignore nulls)", "C,C,C,C"),
        ("last_value(s::varchar ignore nulls)", "c,c,c,c"),
        ("last_value(cast(s as varchar(5)) ignore nulls)", "c,c,c,c"),
        ("last_value(iff(id > 0, s, s) ignore nulls)", "c,c,c,c"),
        ("last_value(s || 'x' ignore nulls)", "cx,cx,cx,cx"),
        (
            "last_value(decode(id, 1, 'x', 3, 'y') ignore nulls)",
            "y,y,y,y",
        ),
        ("last_value(upper(s)) ignore nulls", "C,C,C,C"),
        ("nth_value(upper(s), 1) ignore nulls", "A,A,A,A"),
    ] {
        assert_eq!(
            column(&svc, &token, &format!("{call} {up}")),
            expected,
            "{call}"
        );
    }
    for (call, over, expected) in [
        ("first_value(upper(s) ignore nulls)", down, "C,C,C,C"),
        (
            "last_value(upper(s) ignore nulls)",
            "over (order by id rows between unbounded preceding and current row)",
            "A,A,C,C",
        ),
        ("lag(upper(s), 1, 'none') ignore nulls", up, "none,A,A,C"),
        ("lag(upper(s)) ignore nulls", up, "-,A,A,C"),
        ("lead(upper(s), 1) ignore nulls", up, "C,C,-,-"),
        ("last_value(upper(s) respect nulls)", up, "-,-,-,-"),
    ] {
        assert_eq!(
            column(&svc, &token, &format!("{call} {over}")),
            expected,
            "{call}"
        );
    }
}

#[test]
fn lag_and_lead_refuse_the_clause_inside() {
    let (svc, token) = session();
    for call in [
        "lag(upper(s) ignore nulls)",
        "lead(upper(s) ignore nulls, 1)",
    ] {
        let sql = format!("select {call} over (order by id) from t");
        let error = svc.execute(&token, &sql).err().unwrap().error;
        assert_eq!(error.code, "001003", "{error}");
    }
}

/// A clause that isn't at the end of an argument is the inner call's. The engine
/// takes none on `ARRAY_AGG`, and must not give it to the window function.
#[test]
fn an_inner_calls_own_clause_stays() {
    let (svc, token) = session();
    let sql = "select first_value(iff(id > 0, s, (select array_agg(s) ignore nulls from t)::varchar)) \
               over (order by id desc) from t";
    let error = svc.execute(&token, sql).err().unwrap().error;
    assert_eq!(error.code, "SNOWMOCK-0001", "{error}");
    let call = "last_value(s || upper(s) ignore nulls) over (order by id)";
    assert_eq!(column(&svc, &token, call), "cC,cC,cC,cC");
}

/// The column keeps the name of the query's text.
#[test]
fn the_column_is_named_as_written() {
    let (svc, token) = session();
    let sql = "select last_value(upper(s) ignore nulls) over (order by id) from t";
    let out = svc.execute(&token, sql).ok().unwrap();
    assert_eq!(
        out.columns[0].name,
        "LAST_VALUE(UPPER(S) IGNORE NULLS) OVER (ORDER BY ID)"
    );
}

/// A `TIMESTAMP_TZ` is made by a call, which is how this showed.
#[test]
fn over_a_timestamp_tz_cast() {
    let (svc, token) = session();
    let call = "last_value(iff(id < 3, '2020-01-01 10:00:00 +0000', null)::timestamp_tz \
                ignore nulls) over (order by id)";
    let value = "2020-01-01 10:00:00.000 Z";
    assert_eq!(column(&svc, &token, call), [value; 4].join(","));
}
