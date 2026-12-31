//! An argument of `DECODE` is one value, whatever operator it is written with
//! (#1523). Recorded on Snowflake 2026-12-31.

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
        "create table b (k int, x boolean, y boolean)",
        "insert into b values (1, false, true), (2, true, false), (3, null, true), \
         (4, false, false)",
        "create table t (k int, v int)",
        "insert into t values (1, 1), (2, 7), (3, null)",
        "create table u (w int)",
        "insert into u values (1), (2)",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

/// The second column of `sql`, one character for each row.
fn answers(svc: &Service, token: &str, sql: &str) -> String {
    match svc.execute(token, sql) {
        Ok(out) => out
            .rows
            .iter()
            .map(|row| match row.last() {
                Some(Value::Text(text)) => text.clone(),
                other => panic!("{sql}: {other:?}"),
            })
            .collect(),
        Err(e) => e.error.message.clone(),
    }
}

#[test]
fn a_value_and_a_search_with_an_operator() {
    let (svc, token) = session();
    for (call, recorded) in [
        ("decode(x or y, true, 'T', false, 'F', 'N')", "TTTF"),
        ("decode(x and y, true, 'T', false, 'F', 'N')", "FFNF"),
        ("decode(not x, true, 'T', false, 'F', 'N')", "TFNT"),
        ("decode(not x, null, 'N', 'z')", "zzNz"),
        ("decode(true, not x, 'A', x or y, 'B', 'z')", "ABBA"),
        ("decode(false, x or y, 'A', 'z')", "zzzA"),
        ("decode(y, x and y, 'A', 'z')", "zAzA"),
        ("decode(false, not x, 'A', y, 'B', 'z')", "zAzB"),
        ("decode(x and y, null, 'N', 'z')", "zzNz"),
        ("decode(null, not x, 'N', 'z')", "zzNz"),
        ("decode(x or y and x, false, 'F', 'z')", "FzzF"),
    ] {
        let sql = format!("select k, {call} from b order by k");
        assert_eq!(answers(&svc, &token, &sql), recorded, "{call}");
    }
}

#[test]
fn not_over_in_of_a_subquery() {
    let (svc, token) = session();
    for (call, recorded) in [
        (
            "decode(not (v in (select w from u)), true, 'y', 'n')",
            "nyn",
        ),
        (
            "decode(not (v in (select w from u)), true, 'n', 'y')",
            "yny",
        ),
        (
            "decode(not (v in (select w from u)), null, 'y', 'n')",
            "nny",
        ),
        (
            "decode(not (v = any (select w from u)), true, 'y', 'n')",
            "nyn",
        ),
    ] {
        let sql = format!("select k, {call} from t order by k");
        assert_eq!(answers(&svc, &token, &sql), recorded, "{call}");
        let sql = format!("select k::varchar from t where {call} = 'y' order by k");
        let rows: String = recorded
            .chars()
            .zip(1..)
            .filter(|(answer, _)| *answer == 'y')
            .map(|(_, k)| k.to_string())
            .collect();
        assert_eq!(answers(&svc, &token, &sql), rows, "{call}");
    }
}

#[test]
fn a_boolean_result_beside_a_string() {
    let (svc, token) = session();
    for (value, recorded) in [
        ("decode(x and y, 'false', 'T', 'z')", "TTzT"),
        ("decode((x or y) = 'true', true, 'T', 'z')", "TTTz"),
    ] {
        let sql = format!("select k, {value} from b order by k");
        assert_eq!(answers(&svc, &token, &sql), recorded, "{value}");
    }
}

/// What an operator gives is a `BOOLEAN` beside a string, whatever it is over.
#[test]
fn an_operator_result_in_a_list_or_a_range() {
    let (svc, token) = session();
    for (value, recorded) in [
        ("(x or y) in ('yes')", "TTTF"),
        ("'true' = (x or y)", "TTTF"),
        ("(x or y) between 'false' and 'true'", "TTTT"),
        ("(x is null) in ('false')", "TTFT"),
        ("equal_null(x or y, 'true')", "TTTF"),
        ("(not x) = 'yes'", "TFFT"),
        ("(k > 1) <> 'no'", "FTTT"),
        ("(k > 1) = 'yes'", "FTTT"),
        ("(x is null) = 'no'", "TTFT"),
        ("'abc' = (x or y)", "FFFF"),
    ] {
        let sql = format!("select k, iff({value}, 'T', 'F') from b order by k");
        assert_eq!(answers(&svc, &token, &sql), recorded, "{value}");
    }
}

/// Behind a string, Snowflake refuses a comparison and a test for `NULL`.
#[test]
fn a_comparison_behind_a_string_stays_refused() {
    let (svc, token) = session();
    for value in ["'true' = (k > 1)", "'abc' = (x is null)"] {
        let sql = format!("select {value} from b");
        assert!(svc.execute(&token, &sql).is_err(), "{sql}");
    }
}

#[test]
fn a_test_for_null_and_a_group() {
    let (svc, token) = session();
    for (call, recorded) in [
        ("decode(x is null, true, 'T', 'F')", "FFTF"),
        ("decode(true, x is null, 'T', 'F')", "FFTF"),
    ] {
        let sql = format!("select k, {call} from b order by k");
        assert_eq!(answers(&svc, &token, &sql), recorded, "{call}");
    }
    let call = "decode(not x, true, 'T', 'F')";
    let sql = format!("select count(*)::varchar || {call} from b group by {call} order by {call}");
    assert_eq!(answers(&svc, &token, &sql), "2F2T");
}
