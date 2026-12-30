//! A `NOT` over `IN` or `= ANY` of a subquery in a condition keeps the rows
//! whose comparison is unknown, also in `CASE WHEN`, `IFF` and `JOIN … ON`
//! (#1450). As a value it stays `NULL`. Recorded on Snowflake 2026-12-30.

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
        "insert into t values (1, 1), (2, 7), (3, null)",
        "create table u (w int)",
        "insert into u values (1), (2)",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

const NOT_IN: &str = "not (v in (select w from u))";
const NOT_ANY: &str = "not (v = any (select w from u))";

/// The `k` of the rows that are left, in order.
fn kept(svc: &Service, token: &str, condition: &str) -> String {
    let sql = format!("select k from t where {condition} order by k");
    match svc.execute(token, &sql) {
        Ok(out) => out
            .rows
            .iter()
            .map(|row| match &row[0] {
                Value::Number { unscaled, .. } => unscaled.to_string(),
                other => panic!("{sql}: {other:?}"),
            })
            .collect::<Vec<_>>()
            .join(","),
        Err(e) => e.error.message.clone(),
    }
}

#[test]
fn a_condition_of_case_or_iff_in_where() {
    let (svc, token) = session();
    for (condition, recorded) in [
        (
            format!("case when {NOT_ANY} then true else false end"),
            "2,3",
        ),
        (format!("iff({NOT_IN}, true, false)"), "2,3"),
        (format!("(case when {NOT_IN} then 1 else 0 end) = 1"), "2,3"),
        (format!("case when k > 5 or {NOT_IN} then true end"), "2,3"),
        (format!("case when {NOT_IN} and k > 1 then true end"), "2,3"),
        // A result is a value, unless Snowflake drops the `CASE`.
        (format!("iff(k > 1, {NOT_ANY}, false)"), "2"),
        (format!("case when k = 3 then {NOT_IN} else false end"), ""),
        (format!("case k when 3 then {NOT_IN} else false end"), ""),
        (format!("iff(k > 0, {NOT_ANY}, false) = true"), "2"),
        (format!("iff(k > 0, {NOT_ANY}, false) is null"), "3"),
        (format!("coalesce({NOT_ANY}, false)"), "2"),
        (format!("nvl({NOT_IN}, false)"), "2"),
        (format!("({NOT_IN}) is null"), "3"),
        (
            "not iff(k > 0, v in (select w from u), false)".to_string(),
            "2",
        ),
    ] {
        assert_eq!(kept(&svc, &token, &condition), recorded, "{condition}");
    }
}

#[test]
fn a_value_stays_unknown_and_its_condition_does_not() {
    let (svc, token) = session();
    let sql = format!(
        "select iff(k > 0, {NOT_ANY}, false), iff({NOT_ANY}, 't', 'f'), \
         case when {NOT_IN} then 't' else 'f' end from t where k = 3"
    );
    let out = svc.execute(&token, &sql).map_err(|e| e.error).unwrap();
    assert_eq!(
        out.rows[0],
        [
            Value::Null,
            Value::Text("t".into()),
            Value::Text("t".into())
        ]
    );
}

#[test]
fn a_join_condition() {
    let (svc, token) = session();
    for on in [
        "not (a.v in (select w from u))",
        "case when not (a.v in (select w from u)) then true else false end",
        "iff(not (a.v in (select w from u)), true, false)",
        "a.k > 0 and not (a.v in (select w from u))",
    ] {
        let sql = format!("select count(*) from t a join u b on {on}");
        let out = svc.execute(&token, &sql).map(|out| out.rows[0][0].clone());
        let four = Value::Number {
            unscaled: 4,
            scale: 0,
        };
        assert_eq!(out.map_err(|e| e.error.message.clone()), Ok(four), "{on}");
    }
}

/// The engine plans a correlated subquery in the condition of an outer join only
/// as it is written.
#[test]
fn an_outer_join_with_a_correlated_subquery_still_runs() {
    let (svc, token) = session();
    let sql = "select count(*) from t a left join u b \
               on not (b.w in (select v from t where t.k = b.w))";
    let out = svc.execute(&token, sql).map(|out| out.rows.len());
    assert_eq!(out.map_err(|e| e.error.message.clone()), Ok(1));
}
