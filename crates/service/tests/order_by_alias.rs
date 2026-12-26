//! `ORDER BY` an item whose alias is also a column that another item casts
//! (#784), as recorded on Snowflake 2026-12-26: the alias is what sorts.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn the_alias_sorts() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create table q (x float, k float)",
        "insert into q values (2.0, 1.4), (1.6, 1.6), (1.4, 1.8)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    // The first column of the rows: the alias `k`.
    let up = "1 2 2";
    let mut wrong = String::new();
    for (sql, expected) in [
        (
            "select x::int as k, k::float, count(*) from q group by 1, 2 order by 1",
            up,
        ),
        (
            "select x::int as k, q.k::float, count(*) from q group by 1, k::float order by 1",
            up,
        ),
        (
            "select x::int as k, k::float as m, count(*) from q group by 1, 2 order by k",
            up,
        ),
        (
            "select x::int as k, k::float as m, count(*) from q group by 1, 2 order by k + 0, m",
            up,
        ),
        (
            "select x::int as k, k::float, count(*) from q group by all order by 1",
            up,
        ),
        ("select x::int as k, k::float from q order by 1", up),
        ("select x::int as k, k::float from q order by k", up),
        (
            "select x::int as k, k::float, row_number() over (order by k) from q order by 1",
            up,
        ),
        (
            "select x::int as k, k::float, count(*) from q group by 1, 2 order by 1 desc",
            "2 2 1",
        ),
        (
            "select x::int as k, k::float, count(*) from q group by 1, 2 order by q.k::float",
            "2 2 1",
        ),
    ] {
        let got = match svc.execute(&token, sql) {
            Ok(out) => {
                let first = |row: &Vec<Value>| match &row[0] {
                    Value::Number { unscaled, .. } => unscaled.to_string(),
                    other => format!("{other:?}"),
                };
                out.rows.iter().map(first).collect::<Vec<_>>().join(" ")
            }
            Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
        };
        if got != expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
