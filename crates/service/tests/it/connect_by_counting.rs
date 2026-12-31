//! The rows of a hierarchy are numbered once, before the walk, directly and
//! through a view (#1553). Recorded on Snowflake 2026-12-31.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const WALK: &str = "select id, s, level l from (select id, mgr, seq4() s from t) \
                    start with id = 1 connect by prior id = mgr";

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
        "create table t (id int, mgr int)",
        "insert into t values (3, 1), (1, null), (4, 2), (2, 1), (5, null), (6, 4)",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

/// Each row's numbers, `id:s`, in the order of the ids.
fn rows(svc: &Service, token: &str, sql: &str) -> String {
    match svc.execute(token, sql) {
        Ok(out) => {
            let number = |value: &Value| match value {
                Value::Number { unscaled, .. } => *unscaled,
                other => panic!("{sql}: {other:?}"),
            };
            let mut rows: Vec<(i128, i128)> = out
                .rows
                .iter()
                .map(|row| (number(&row[0]), number(&row[1])))
                .collect();
            rows.sort_unstable();
            let rows: Vec<String> = rows.iter().map(|(id, s)| format!("{id}:{s}")).collect();
            rows.join(" ")
        }
        Err(e) => e.error.message.clone(),
    }
}

#[test]
fn directly_and_through_views() {
    let (svc, token) = session();
    let recorded = "1:1 2:3 3:0 4:2 6:5";
    assert_eq!(rows(&svc, &token, WALK), recorded);
    for sql in [
        format!("create view v as {WALK}"),
        "create view w as select * from v".to_string(),
        format!("create table c as {WALK}"),
    ] {
        svc.execute(&token, &sql).map_err(|e| e.error).unwrap();
    }
    for name in ["v", "w", "c"] {
        let sql = format!("select id, s from {name}");
        assert_eq!(rows(&svc, &token, &sql), recorded, "{name}");
    }
    let twice = "select a.id, a.s from v a join v b on a.id = b.id and a.s = b.s";
    assert_eq!(rows(&svc, &token, twice), recorded);
}

/// The source can read a `WITH` query that counts, and a subquery of the
/// condition can.
#[test]
fn counting_further_in() {
    let (svc, token) = session();
    let recorded = "1:1 2:3 3:0 4:2 6:5";
    let through = "with c as (select id, mgr, seq4() s from t) select id, s from \
                   (select * from c) start with id = 1 connect by prior id = mgr";
    assert_eq!(rows(&svc, &token, through), recorded);
    let condition = "select id, id as s from t start with id = 1 connect by prior id = mgr \
                     and id in (select seq4() + 1 from t)";
    assert_eq!(rows(&svc, &token, condition), "1:1 2:2 3:3 4:4 6:6");
}

/// A `WITH` query that nothing reads can hold such a hierarchy.
#[test]
fn a_query_that_nothing_reads() {
    let (svc, token) = session();
    svc.execute(&token, &format!("create view v as {WALK}"))
        .map_err(|e| e.error)
        .unwrap();
    for sql in [
        "with x as (select * from v), y as (select 1 a, 1 b) select * from y",
        "with x as (select * from v), y as (select * from x) select 1, 1",
        "select * from (with x as (select * from v) select 1, 1)",
    ] {
        assert_eq!(rows(&svc, &token, sql), "1:1", "{sql}");
    }
}
