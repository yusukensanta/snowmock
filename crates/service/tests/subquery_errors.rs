//! `LATERAL`s over named subqueries, and the errors of subqueries (#387), as
//! recorded on Snowflake 2026-12-26 over `a(id, x)` and `b(id, y)`.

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
        "create table a (id int, x int)",
        "create table b (id int, y int)",
        "insert into a values (1, 10), (2, 20)",
        "insert into b values (1, 100), (1, 50), (3, 7)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

/// The rows as `id/k`, an empty value for NULL.
fn rows(svc: &Service, token: &str, sql: &str) -> String {
    let out = svc
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    let cell = |v: &Value| match v {
        Value::Number { unscaled, .. } => unscaled.to_string(),
        Value::Null => String::new(),
        other => panic!("{other:?}"),
    };
    let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join("/");
    out.rows.iter().map(row).collect::<Vec<_>>().join(", ")
}

#[test]
fn a_lateral_takes_a_named_subquery() {
    let (svc, token) = session();
    for (from, expected) in [
        (
            r#"lateral (select "a""b".k from (select y k from b where y > 60) "a""b") d"#,
            "1/100, 2/100",
        ),
        (
            "lateral (select k from (select max(y) k from b where b.id = a.id) q) d",
            "1/100, 2/",
        ),
        (
            "lateral (select k from (select max(y) k from b where b.id = a.id)) d",
            "1/100, 2/",
        ),
        (
            "lateral (select q.k from (select max(y) k from b where b.id = a.id) q \
             where q.k > 0) d",
            "1/100",
        ),
        (
            "lateral (select k from (select y k from b where b.id = a.id) q) d",
            "1/50, 1/100",
        ),
        (
            "lateral (select k from (select k from (select max(y) k from b \
             where b.id = a.id) q) r) d",
            "1/100, 2/",
        ),
    ] {
        let sql = format!("select a.id, d.k from a, {from} order by 1, 2");
        assert_eq!(rows(&svc, &token, &sql), expected, "{sql}");
    }
}

#[test]
fn subqueries_fail_with_snowflakes_codes() {
    let (svc, token) = session();
    for (sql, code) in [
        ("select b.* from (select * from b)", "002001"),
        ("select c.* from a", "002001"),
        ("select a.* from (select * from a) q", "002001"),
        ("select id from a, (select id from a)", "002028"),
        (
            "select id from a where exists (select 1 from b where exists \
             (select 1 from b t where t.id = a.id))",
            "002031",
        ),
        (
            "select id from a where exists (select 1 from b where b.id = a.id and exists \
             (select 1 from b t where t.id = a.id))",
            "002031",
        ),
        (
            "select id from a where id in (select id from b where exists \
             (select 1 from b t where t.id = a.id))",
            "002031",
        ),
        (
            "select id from a where exists (select 1 from b left join b c on c.id = a.id)",
            "002031",
        ),
        (
            "select id, (select max(c.y) from b left join b c on c.id = b.id and c.id = a.id) m \
             from a",
            "002031",
        ),
        (
            "select a.id, d.k from a, lateral (select q.k + r.k k from (select max(y) k from b \
             where b.id = a.id) q, (select min(y) k from b where b.id = a.id) r) d",
            "002031",
        ),
        ("select nope from a join b using (id)", "000904"),
        ("select column2 from values (1)", "000904"),
    ] {
        let error = svc.execute(&token, sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some(code), "{sql}");
    }
}
