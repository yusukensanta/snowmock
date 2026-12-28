//! The column list after a table alias, as Snowflake answered (recorded
//! 2026-12-27).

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
        "use schema d.public",
        "create table t as select 1 p, 2 q",
        "create view v as select 1 p, 2 q",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// The names of the columns and the first row.
fn answer(svc: &Service, token: &str, sql: &str) -> (String, Vec<Value>) {
    let outcome = svc
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    let names: Vec<&str> = outcome.columns.iter().map(|c| c.name.as_str()).collect();
    (names.join(" "), outcome.rows.into_iter().next().unwrap())
}

fn number(n: i128) -> Value {
    Value::Number {
        unscaled: n,
        scale: 0,
    }
}

#[test]
fn a_short_list_renames_the_first_columns() {
    let (svc, token) = session();
    let renamed = ("A Q".to_string(), vec![number(1), number(2)]);
    for sql in [
        "select * from (select 1 p, 2 q) s(a)",
        "select a, q from (select 1 p, 2 q) s(a)",
        "select * from t x(a)",
        "select * from v x(a)",
        "select * from d.public.t as x(a)",
        "select * from (select 1 p, 2 q) s(a) where q = 2",
    ] {
        assert_eq!(answer(&svc, &token, sql), renamed, "{sql}");
    }
    let (names, row) = answer(&svc, &token, "select x.a, x.* from t x(a)");
    assert_eq!((names.as_str(), row.len()), ("A A Q", 3));
    let (names, _) = answer(&svc, &token, "select x.a, x.* from (select 1 p, 2 q) x(a)");
    assert_eq!(names, "A A Q");
    let join = "select * from t x(a) join t y(b) on x.a = y.b";
    assert_eq!(answer(&svc, &token, join).0, "A Q B Q");
    let values = "select * from (values (1, 2)) s(a)";
    assert_eq!(answer(&svc, &token, values).0, "A COLUMN2");
    let error = svc.execute(&token, "select p from t x(a)").unwrap_err();
    assert_eq!(error.error.code, "000904");
}

#[test]
fn a_list_on_a_with_query_is_ignored() {
    let (svc, token) = session();
    for (sql, names) in [
        ("with r as (select 1 c) select * from r x(a)", "C"),
        ("with r as (select 1 c) select * from r x(a, b, d)", "C"),
        ("with r(k) as (select 1 c) select * from r x(a)", "K"),
        ("with t as (select 1 c) select * from t x(a)", "C"),
        (
            "with r as (select 1 c) select * from (select 2 d) y, r x(a)",
            "D C",
        ),
        ("with r as (select 1 c) select x.*, x.c from r x(a)", "C C"),
    ] {
        assert_eq!(answer(&svc, &token, sql).0, names, "{sql}");
    }
    let sql = "with r as (select 1 c) select x.a from r as x(a)";
    assert_eq!(svc.execute(&token, sql).unwrap_err().error.code, "000904");
}

#[test]
fn a_list_that_is_too_long_is_refused() {
    let (svc, token) = session();
    for (sql, alias) in [
        ("select * from (select 1 p, 2 q) s(a, b, c)", "S"),
        ("select * from (values (1)) s(a, b)", "S"),
        ("select * from t x(a, b, c)", "X"),
        ("select * from v x(a, b, c)", "X"),
        (
            "select * from table(flatten([1])) f(a, b, c, d, e, g, h)",
            "F",
        ),
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(error.code, "001087", "{sql}: {error}");
        let expected = format!(
            "SQL compilation error:\nMismatch between number of columns produced by \
             '{alias}' and the number of aliases specified."
        );
        assert_eq!(error.message, expected, "{sql}");
    }
}

/// The engine wraps a `LATERAL` around the alias it finds, so there has to be one.
#[test]
fn a_correlated_lateral_keeps_working() {
    let (svc, token) = session();
    for sql in [
        "create view w(k, l) as select * from t",
        "create function f(x number) returns table (a number) as \
         'select column1 from (values (1), (2)) where column1 = x'",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    for (sql, names) in [
        (
            "select * from t, lateral (select t.p m, t.q n) l(a, b)",
            "P Q A B",
        ),
        ("select * from t, lateral (select t.p + 1 m) l(a)", "P Q A"),
        (
            "select * from t join lateral (select t.p m) l(a) on true",
            "P Q A",
        ),
        (
            "select * from t, lateral (select * from t u where u.p = t.p) l(a)",
            "P Q A Q",
        ),
        (
            "select * from t, lateral (select sum(q) s from t u where u.p = t.p) l(a)",
            "P Q A",
        ),
        (
            "select * from t, lateral (select * from w where k = t.p) l(a, b)",
            "P Q A B",
        ),
        ("select * from t, table(f(t.p)) s(z)", "P Q Z"),
    ] {
        assert_eq!(answer(&svc, &token, sql).0, names, "{sql}");
    }
}

/// Every pass that reads the names ignores the list, not only the engine.
#[test]
fn the_names_of_a_with_query_stay_everywhere() {
    let (svc, token) = session();
    let head = "with r as (select 1 c)";
    let join = format!("{head} select * from r x(a) natural join r y(b)");
    assert_eq!(answer(&svc, &token, &join).0, "C");
    let other = format!("{head} select a from r x(a), (select 2 a) z");
    assert_eq!(answer(&svc, &token, &other).1, vec![number(2)]);
    let ambiguous = format!("{head} select c from r x(a), (select 2 c) z");
    let error = svc.execute(&token, &ambiguous).unwrap_err().error;
    assert_eq!(error.code, "002028", "{error}");
    let pivot = "with r as (select 1 c, 2 d) select * from r x(a) pivot (sum(d) for c in (1))";
    answer(&svc, &token, pivot);
    // The other items are still named from the text as written.
    let named = format!("{head} select 1+1, (select c from r x(a)) from t");
    assert!(
        answer(&svc, &token, &named).0.starts_with("1+1 "),
        "{named}"
    );
}
