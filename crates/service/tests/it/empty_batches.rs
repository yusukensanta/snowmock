//! A join can give an empty batch, on which the engine's `CASE` answers with its
//! constant branch as a constant; a function that makes such a constant of the
//! batch's rows then has none to read (#1498). The answers were recorded on
//! Snowflake 2026-12-30.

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
        "create table t (k int, v int)",
        "insert into t values (1, 1), (2, 7), (3, null), (4, 0), (5, -3)",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

/// A letter for each row of the only column, by `k`.
fn letters(svc: &Service, token: &str, expr: &str) -> String {
    let sql = format!("select {expr} from t order by k");
    match svc.execute(token, &sql) {
        Ok(out) => out
            .rows
            .iter()
            .map(|row| match &row[0] {
                Value::Null => '-',
                Value::Text(text) => text.chars().next().unwrap(),
                other => panic!("{sql}: {other:?}"),
            })
            .collect(),
        Err(e) => e.error.code.clone(),
    }
}

/// `v > ALL` of 1 and 2, which a join answers.
const ALL: &str = "v > all (select column1 from values (1), (2))";

#[test]
fn a_cast_to_text_as_recorded() {
    let (svc, token) = session();
    for (expr, recorded) in [
        (
            format!("(case when v is null then false else {ALL} end)::varchar"),
            "ftfff",
        ),
        (
            format!("to_varchar(case when v is null then false else {ALL} end)"),
            "ftfff",
        ),
        (format!("iff(v is null, null, {ALL})::varchar"), "ft-ff"),
        (
            "(case when v is null then true else v < any (select column1 from values (1), (2)) end)::varchar".to_string(),
            "tfttt",
        ),
    ] {
        assert_eq!(letters(&svc, &token, &expr), recorded, "{expr}");
    }
}

/// Snowmock's functions and the engine's, which panicked on the same batch.
#[test]
fn functions_over_an_empty_batch() {
    let (svc, token) = session();
    let either = |a: &str, b: &str| {
        format!("case when v is null then {a} else case when {ALL} then {a} else {b} end end")
    };
    let number = either("1", "2");
    let date = either("'2024-01-15'::date", "'2024-03-01'::date");
    let text = either("'abc'", "'de'");
    for expr in [
        format!("({number})::varchar"),
        format!("({date})::varchar"),
        format!("weekofyear({date})"),
        format!("date_part('month', {date})"),
        format!("date_trunc('month', {date})"),
        format!("last_day({date})"),
        format!("substr({text}, {number})"),
        format!("lpad({text}, {number}, '*')"),
        format!("charindex('a', {text}, {number})"),
        format!("split_part({text}, 'b', {number})"),
        format!("dateadd(day, {number}, '2024-01-01'::date)"),
        format!("round(1.25, {number})"),
        format!("chr({number})"),
        format!("factorial({number})"),
    ] {
        let out = svc.execute(&token, &format!("select {expr} from t"));
        let rows = out
            .map(|out| out.rows.len())
            .map_err(|e| e.error.message.clone());
        assert_eq!(rows, Ok(5), "{expr}");
    }
}

/// Rows go on from a join as they come: a `LIMIT` above an endless recursion with
/// one ends it.
#[test]
fn rows_of_a_join_are_not_held_back() {
    let (svc, token) = session();
    let sql = "with recursive r(n) as (select 1 union all \
               select n + 1 / iff(n < 100, 1, 0) from r, lateral flatten(array_construct(1)) f) \
               select n from r limit 3";
    let out = svc.execute(&token, sql).map(|out| out.rows.len());
    assert_eq!(out.map_err(|e| e.error.message.clone()), Ok(3));
}

/// Its source is read as a table of one batch, which can have no rows.
#[test]
fn a_multi_table_insert_over_no_rows() {
    let (svc, token) = session();
    for sql in [
        "create table into_t (a varchar)",
        "insert all into into_t values ((case when v is null then false else v > 1 end)::varchar) \
         select v from t where v > 1000",
    ] {
        let done = svc
            .execute(&token, sql)
            .map_err(|e| e.error.message.clone());
        assert!(done.is_ok(), "{sql}: {:?}", done.err());
    }
}
