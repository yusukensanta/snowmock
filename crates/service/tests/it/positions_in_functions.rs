//! `$n` in the body of a SQL function (#743): a place among the body's own
//! sources, as recorded on Snowflake 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_body_names_its_own_columns_by_their_place() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    };
    for sql in [
        "create database d",
        "create table r as select 1 a, 2 b",
        "create table o as select 10 x, 20 y, 30 z",
        "create table q as select 100 \"$1\", 200 \"$2\"",
        "create function v() returns int as 'select $1 from values (3)'",
        "create function s() returns int as 'select $2 from r'",
        "create function t() returns table (p int) as 'select $2 from r'",
        "create function p(x int) returns int as 'select $2 + x from r'",
        // A `$n` that is only quoted is not looked at.
        "create function text() returns int as $$ 'costs $9' $$",
    ] {
        run(sql);
    }
    for (sql, value) in [
        ("select v()", 3),
        ("select s()", 2),
        ("select s() from o", 2),
        ("select s() from q", 2),
        ("select * from table(t())", 2),
        ("select p(1) from o", 3),
    ] {
        let expected = Value::Number {
            unscaled: value,
            scale: 0,
        };
        assert_eq!(run(sql).rows, vec![vec![expected]], "{sql}");
    }
    // A column as an argument could be taken for one of the body's.
    let error = svc
        .execute(&token, "select p($1) from o")
        .map(|out| out.rows);
    assert_eq!(error.unwrap_err().error.code, "SNOWMOCK-0001");
    // A place that the body doesn't have, and a type that isn't the declared
    // one, fail at CREATE, as on Snowflake.
    run("create table z as select 1 a, 'zz' b");
    for (sql, code) in [
        (
            "create function past() returns int as 'select $3 from r'",
            "000904",
        ),
        (
            "create function far() returns int as 'select max(a) from r where b = $3 - 28'",
            "000904",
        ),
        (
            "create function hidden() returns int as \
             'select max(c) from (values (1, 2)) v(c, d) where d - d = $1 - 100'",
            "000904",
        ),
        (
            "create function wrong() returns int as 'select $2 from z'",
            "090207",
        ),
    ] {
        let error = svc.execute(&token, sql).map(|out| out.rows).unwrap_err();
        assert_eq!(error.error.code, code, "{sql}: {}", error.error);
    }
}
