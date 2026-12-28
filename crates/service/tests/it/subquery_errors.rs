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

/// What Snowflake refuses in an `EXISTS` or `IN` that reads the outer row, and what
/// it runs beside that (recorded 2026-12-27, #846).
#[test]
fn a_correlated_exists_or_in_with_a_limit_is_refused() {
    let (svc, token) = session();
    let eq = "from b where b.id = a.id";
    let exists = |query: &str| format!("select id from a where exists ({query})");
    for sql in [
        exists(&format!("select 1 {eq} limit 1")),
        exists(&format!("select 1 {eq} limit 5")),
        exists(&format!("select top 1 1 {eq}")),
        exists(&format!("select 1 {eq} fetch first 1 rows only")),
        exists(&format!("select 1 {eq} limit 1 offset 1")),
        exists(&format!("select 1 {eq} order by y limit 1")),
        exists(&format!("select distinct y {eq} limit 1")),
        exists(&format!("select 1 {eq} group by y limit 1")),
        exists(&format!("select 1 {eq} union all select 1 from b limit 1")),
        exists(&format!("select 1 from (select * {eq} limit 1)")),
        exists("select 1 from b where b.id > a.id limit 1"),
        exists(&format!("select max(y) {eq}")),
        exists(&format!("select count(*) {eq}")),
        exists(&format!("select max(y) {eq} order by 1")),
        exists(&format!("select 1 {eq} qualify count(*) over () > 1")),
        exists(&format!(
            "select 1 {eq} qualify row_number() over (order by y) = 1"
        )),
        exists("select 1 from b where exists (select 1 from b c where c.id = b.id limit 1)"),
        exists(&format!("select 1 {eq} limit null")),
        exists(&format!("select * from (select max(y) {eq})")),
        exists(&format!("with q as (select max(y) m {eq}) select * from q")),
        exists(&format!("select 1 from (select max(y) m {eq}) q")),
        exists(&format!("select * from (select 1 {eq} limit 1)")),
        exists(&format!(
            "select 1 from (select id, row_number() over (order by y) r {eq}) where r = 1"
        )),
        // Whichever of two window functions is filtered.
        exists(&format!(
            "select y, row_number() over (order by y) r1, count(*) over (partition by id) r2 \
             {eq} qualify r1 = 1"
        )),
        exists(&format!(
            "select y, row_number() over (order by y) r1, count(*) over (partition by id) r2 \
             {eq} qualify r2 = 1"
        )),
        // The inner query reads a table of the outer one, not of `a`.
        exists(
            "select 1 from b, lateral (select c.y from b c where c.id = b.id limit 1) l \
             where b.id = a.id",
        ),
        exists(
            "select 1 from b, lateral (select c.y from b c where c.id = b.id \
             qualify row_number() over (order by c.y) = 1) l where b.id = a.id",
        ),
        format!("select id from a where not exists (select 1 {eq} limit 1)"),
        format!("select id from a where id in (select id {eq} limit 1)"),
        format!("select id from a where id not in (select id {eq} limit 1)"),
        format!("select exists (select 1 {eq} limit 1) from a"),
        format!("select case when exists (select max(y) {eq}) then 1 end from a"),
    ] {
        let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some("002031"), "{sql}");
    }
}

/// What runs beside those (#846).
#[test]
fn what_stays_out_of_the_outer_row_runs() {
    let (svc, token) = session();
    let eq = "from b where b.id = a.id";
    let exists = |query: &str| format!("select id from a where exists ({query})");
    // `a` has the ids 1 and 2, `b` rows for 1 only.
    for sql in [
        "create view v as select id, y, sum(y) over () s from b",
        "create view vr as select id, y, row_number() over (order by y) r from b",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let windowed = "(select id, y, sum(y) over () s from b";
    for (sql, expected) in [
        (exists("select 1 from b limit 1"), "1, 2"),
        (exists(&format!("select 1 {eq}")), "1"),
        (exists(&format!("select distinct y {eq}")), "1"),
        (exists(&format!("select 1 {eq} group by y")), "1"),
        (exists(&format!("select max(y) {eq} group by y")), "1"),
        (
            exists(&format!("select max(y) {eq} having count(*) > 0")),
            "1",
        ),
        (exists(&format!("select sum(y) over () {eq}")), "1"),
        (exists("select 1 from v where v.id = a.id"), "1"),
        (exists("select 1 from v where v.id = a.id and v.s > 0"), "1"),
        (
            exists("select 1 from vr where vr.id = a.id and vr.r > 1"),
            "1",
        ),
        (
            exists(&format!("select 1 from {windowed}) t where t.id = a.id")),
            "1",
        ),
        (
            exists(&format!("select 1 from {windowed}) t where a.x > 0")),
            "1, 2",
        ),
        (
            exists(&format!(
                "select 1 from {windowed} where b.id = a.id) t where t.y > 0"
            )),
            "1",
        ),
        (
            exists("select 1 from (select id from b limit 5) t where t.id = a.id"),
            "1",
        ),
        (
            exists("select 1 from (select max(id) id from b) t where t.id >= a.id"),
            "1, 2",
        ),
        (
            format!("select id from a where id in (select max(id) {eq} group by id)"),
            "1",
        ),
        (
            "select id from a where id in (select id from b order by id limit 5)".to_string(),
            "1",
        ),
        (
            format!("select id from a where exists (select 1 {eq} limit 0) or id = 2"),
            "2",
        ),
    ] {
        let sql = format!("{sql} order by 1");
        assert_eq!(rows(&svc, &token, &sql), expected, "{sql}");
    }
}

/// The engine makes no join of an `ORDER BY` or a `UNION` in these (#1021). The rows
/// are what Snowflake gives for such statements (recorded 2026-12-27).
#[test]
fn an_exists_or_in_takes_an_order_by_and_a_union() {
    let (svc, token) = session();
    let eq = "from b where b.id = a.id";
    let other = "from a t where t.id = a.id + 1";
    for (condition, expected) in [
        (format!("exists (select 1 {eq} order by 1)"), "1"),
        (format!("not exists (select 1 {eq} order by y)"), "2"),
        (format!("x * 5 in (select y {eq} order by y desc)"), "1"),
        (
            format!("exists (select 1 {eq} union all select 1 {other})"),
            "1",
        ),
        (
            format!("exists (select y {eq} union select id {other})"),
            "1",
        ),
        (
            format!("not exists (select 1 {eq} union all select 1 {other})"),
            "2",
        ),
        (
            format!("exists (select 1 {eq} union all select 1 {other} order by 1)"),
            "1",
        ),
        (
            format!("exists (select 1 {other} union all select 1 from b where id = 99)"),
            "1",
        ),
        (
            format!("x * 5 in (select y {eq} union all select id {other})"),
            "1",
        ),
        (
            format!("x * 5 not in (select y {eq} union all select id {other})"),
            "2",
        ),
        (
            format!("x in (select y {eq} union all select x {other})"),
            "",
        ),
        (
            format!("x + 10 in (select y {eq} union select x {other})"),
            "1",
        ),
        // Three queries, nested either way, and queries with an order of their own.
        (
            format!("x * 5 in (select y {eq} union select id {other} union all select y {eq})"),
            "1",
        ),
        (
            format!("x * 5 in ((select y {eq} union select id {other}) union all select y {eq})"),
            "1",
        ),
        (
            format!("x * 5 in (select y {eq} union all (select id {other} union select y {eq}))"),
            "1",
        ),
        (
            format!("x + 30 in (select y {eq} union select x {other} union select y {eq})"),
            "",
        ),
        (
            format!("exists ((select 1 {eq} order by 1) union all (select 1 {other} order by 1))"),
            "1",
        ),
    ] {
        let sql = format!("select id from a where {condition} order by 1");
        assert_eq!(rows(&svc, &token, &sql), expected, "{sql}");
    }
    for condition in [
        format!("exists (select 1 {eq} union all select 1 from b)"),
        format!("x in (select y {eq} union select y from b)"),
        format!("exists (select count(*) {eq} union all select 1 {other})"),
        format!("exists (select 1 {eq} union all select max(y) {eq})"),
        format!("exists (select 1 {eq} intersect select 1 {other})"),
        format!("exists (select 1 {eq} except select 1 {other})"),
        // An order after a `UNION` changes nothing about that.
        format!("exists (select 1 {eq} union all select 1 from b order by 1)"),
        format!("exists (select count(*) {eq} union all select 1 {other} order by 1)"),
    ] {
        let sql = format!("select id from a where {condition}");
        let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some("002031"), "{sql}");
    }
}

/// A `TRY_CAST` of a text never fails, also when the statement has a cast that
/// the session's zone changes, which reads the text first (#1118; recorded
/// 2026-12-28).
#[test]
fn a_try_cast_of_a_text_is_taken_beside_a_zoned_cast() {
    let (svc, token) = session();
    for sql in [
        "create table t (id int, d date, s varchar, tl timestamp_ltz)",
        "insert into t values (1, '2026-01-01', '2026-01-01', '2026-01-01'), \
         (2, '2026-02-01', 'x', '2026-01-02')",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let sql = "select t.tl::date, z.i from t, lateral (select distinct u.id i from t u \
               where try_cast(u.s as date) is not distinct from t.d and u.id = t.id) z";
    let out = svc
        .execute(&token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    assert_eq!(out.rows.len(), 1);
}
