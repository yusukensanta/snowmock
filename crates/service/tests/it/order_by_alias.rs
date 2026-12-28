//! `ORDER BY` an item whose alias is also a column that another item casts
//! (#784), as recorded on Snowflake 2026-12-26: the alias is what sorts.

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
    for sql in [
        "create database d",
        "use schema d.public",
        "create table q (x float, k float)",
        "insert into q values (2.0, 1.4), (1.6, 1.6), (1.4, 1.8)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

#[test]
fn the_alias_sorts() {
    let (svc, token) = session();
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
        (
            "select x::int as k, to_double(k), count(*) from q group by 1, 2 order by 1",
            up,
        ),
        (
            "select x::int as k, to_number(k, 10, 1), count(*) from q group by 1, 2 order by 1",
            up,
        ),
        (
            "select x::int as k, +k::float, count(*) from q group by 1, 2 order by 1",
            up,
        ),
        (
            "select x::int as k, k::float, count(*) from q group by 1, 2 order by q.k::float, 1",
            "2 2 1",
        ),
        (
            "select x::int as k, k::float, q.k::float + 1, count(*) from q group by 1, 2 order by 1",
            up,
        ),
        (
            "select x::int as k, k::float, count(*) from q group by 1, 2 having q.k::float > 0 order by 1",
            up,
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

#[test]
fn the_result_has_the_alias_as_its_name() {
    let (svc, token) = session();
    let sql = "select x::int as k, k::float as m, count(*) as c from q group by 1, 2 order by 1";
    let made = format!("create table made as {sql}");
    assert!(svc.execute(&token, &made).is_ok());
    for sql in [sql, "select * from made"] {
        let out = svc.execute(&token, sql).unwrap();
        let names: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["K", "M", "C"], "{sql}");
    }
}

#[test]
fn names_in_calls_and_subqueries_stay() {
    let (svc, token) = session();
    for sql in [
        "select k, k + 1, max(k) from q group by k order by max(k)",
        "select k, max(k) from q group by k order by min(k), 1",
        "select k, k + 1 from q group by k order by 1, (select max(k) from q)",
        "select k, k + 1 from q group by k order by sum(k) over (), k",
        "select k, k + 1 from q order by (select max(k) from q), k",
    ] {
        let out = svc.execute(&token, sql);
        assert_eq!(out.map(|o| o.rows.len()).ok(), Some(3), "{sql}");
    }
}

#[test]
fn what_cannot_be_sorted_rightly_is_refused() {
    let (svc, token) = session();
    let cast = "select x::int as k, k::float as m from q group by 1, 2";
    let run = |sql: &str| {
        let out = svc.execute(&token, sql);
        match out {
            Ok(out) => format!("{:?}", out.rows.first().and_then(|r| r.first())),
            Err(e) => e.error.code.clone(),
        }
    };
    let refused = "SNOWMOCK-0001";
    for sql in [
        format!("select * from ({cast} order by 1 limit 1)"),
        format!("with c as ({cast} order by k limit 1) select * from c"),
        format!("{cast} order by abs(k)"),
        "select * from (select x::int as k, +k as m from q group by 1, 2 order by 1 limit 1)"
            .into(),
        "select * from (select x::int as k, to_double(k) from q group by 1, 2 order by 1 limit 1)"
            .into(),
        format!("({cast}) order by 1"),
        format!("({cast}) order by k limit 1"),
        format!("select * from (({cast}) order by 1 limit 1)"),
        format!("({cast} order by 1) limit 1"),
        format!("select * from (({cast} order by 1) limit 1)"),
        format!("create table t1 as ({cast}) order by 1 limit 1"),
    ] {
        assert_eq!(run(&sql), refused, "{sql}");
    }
    // These the engine sorts rightly.
    for sql in [
        format!("select * from ({cast} order by 1)"),
        format!("({cast} order by 1 limit 1)"),
        format!("(({cast} order by 1))"),
        format!("{cast} order by max(k), 1"),
        "select * from (select x::int as k, to_varchar(k) from q group by 1, 2 order by 1 limit 1)"
            .into(),
        "select * from (select k, k::varchar from q group by 1, 2 order by 1 limit 1)".into(),
        "select k, max(k) from q group by k order by abs(k)".into(),
    ] {
        assert_ne!(run(&sql), refused, "{sql}");
    }
    assert!(run(&format!("({cast} order by 1 limit 1)")).contains("unscaled: 1,"));
}

#[test]
fn a_cast_named_as_its_own_column_sorts_everywhere() {
    // Recorded 2026-12-26: 9 comes first as a number, "10" as a text.
    let (svc, token) = session();
    svc.execute(
        &token,
        "create table t as select '10' as k union all select '9'",
    )
    .unwrap();
    let item = "select k::int as k, count(*) as n from t group by";
    for sql in [
        format!("select * from ({item} 1 order by 1 limit 1)"),
        format!("select * from ({item} k order by k limit 1)"),
        format!("with c as ({item} 1 order by k limit 1) select * from c"),
        format!("{item} 1 order by abs(k) limit 1"),
    ] {
        let out = svc.execute(&token, &sql).unwrap();
        let first = format!("{:?}", out.rows[0][0]);
        assert!(first.contains("unscaled: 9,"), "{sql}: {first}");
    }
}
