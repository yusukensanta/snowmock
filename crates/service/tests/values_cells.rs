//! Cells of a `VALUES` list (recorded 2026-12-26, #584): a string beside a date
//! or timestamp is read as one, and a subquery is refused.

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
    let sql = "alter session set timezone = 'America/Los_Angeles'";
    svc.execute(&token, sql).ok().unwrap();
    (svc, token)
}

/// The first column of `sql`'s rows, or the error's code.
fn run(svc: &Service, token: &str, sql: &str) -> String {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => return e.error.code.clone(),
    };
    let text = |row: &Vec<Value>| match &row[0] {
        Value::Text(text) => text.clone(),
        value => format!("{value:?}"),
    };
    out.rows.iter().map(text).collect::<Vec<_>>().join(" ; ")
}

#[test]
fn a_string_beside_a_date_or_timestamp() {
    let (svc, token) = session();
    for (cells, expected) in [
        (
            "('2024-05-06'), ('2024-05-07 01:02:03'::timestamp_ntz)",
            "2024-05-06 00:00:00.000 ; 2024-05-07 01:02:03.000",
        ),
        (
            "('2024-05-07 01:02:03'::timestamp_ntz), ('2024-05-06')",
            "2024-05-07 01:02:03.000 ; 2024-05-06 00:00:00.000",
        ),
        (
            "('2024-05-06'), ('2024-05-07'::date)",
            "2024-05-06 ; 2024-05-07",
        ),
        (
            "('2024-05-06 01:00:00'), ('2024-05-07 01:02:03'::timestamp_ltz)",
            "2024-05-06 01:00:00.000 -0700 ; 2024-05-07 01:02:03.000 -0700",
        ),
        // Snowflake cuts the time off here too.
        (
            "('2024-05-06 12:00:00'), ('2024-05-07'::date)",
            "2024-05-06 ; 2024-05-07",
        ),
        // A TIMESTAMP_NTZ(9), which keeps 12:00.
        (
            "('2024-05-06 12:00:00'), ('2024-05-07'::date), (to_timestamp_ntz('2024-05-07 01:02:03'))",
            "2024-05-06 12:00:00.000 ; 2024-05-07 00:00:00.000 ; 2024-05-07 01:02:03.000",
        ),
        (
            "('2024-05-06'), (to_date('2024-05-07'))",
            "2024-05-06 ; 2024-05-07",
        ),
        // Cut off on Snowflake too.
        (
            "('2024-05-06 12:00:00'), (to_date('2024-05-07')), ('2024-05-08'::date)",
            "2024-05-06 ; 2024-05-07 ; 2024-05-08",
        ),
        (
            "(current_date()), ('2024-05-06')",
            "1969-12-31 ; 2024-05-06",
        ),
        (
            "('2024-05-06 12:00:00'), (current_date), ('2024-05-07 01:02:03'::timestamp_ntz)",
            "2024-05-06 12:00:00.000 ; 1969-12-31 00:00:00.000 ; 2024-05-07 01:02:03.000",
        ),
        ("('abc'), ('2024-05-07 01:02:03'::timestamp_ntz)", "100035"),
        ("('2024-05-07 01:02:03'::timestamp_ntz), ('abc')", "100035"),
    ] {
        let sql = format!("select column1::varchar from values {cells}");
        assert_eq!(run(&svc, &token, &sql), expected, "{cells}");
    }
}

#[test]
fn a_subquery_as_a_cell() {
    let (svc, token) = session();
    let sql = "select column1 from values ((select max(column1) from values (1), (2))), (5)";
    assert_eq!(run(&svc, &token, sql), "002014");
    assert_eq!(
        run(&svc, &token, "select column1 from values ((select 1))"),
        "SNOWMOCK-0001"
    );
}

/// A decimal beside a `FLOAT` in a set operation or a `VALUES` list makes a
/// `FLOAT` column, as on Snowflake, and everything above it is typed for that
/// (#934).
#[test]
fn a_float_beside_a_decimal() {
    let (svc, token) = session();
    let tiny = "(select 1.5 a union all select 1e-20::float)";
    for sql in [
        "create database d".to_string(),
        "create table t (f float)".to_string(),
        format!("create view v as select * from {tiny}"),
    ] {
        run(&svc, &token, &sql);
    }
    let floats = |sql: &str| {
        let out = svc.execute(&token, sql).ok().unwrap();
        let mut values: Vec<String> = out.rows.iter().map(|row| format!("{:?}", row[0])).collect();
        values.sort();
        values.join(" ; ")
    };
    let both = "Float(1.5) ; Float(1e-20)";
    let more = "Float(1.0) ; Float(2.5)";
    for (sql, expected) in [
        (format!("select a from {tiny}"), both),
        (format!("select a + 1 from {tiny}"), more),
        (format!("select coalesce(a, 0) from {tiny}"), both),
        (format!("with u as {tiny} select a + 1 from u"), more),
        ("select a + 1 from v".to_string(), more),
        (format!("select max(a) - 1 from {tiny}"), "Float(0.5)"),
        (
            "select column1 + 1 from values (1.5), (1e-20::float)".to_string(),
            more,
        ),
        (
            "select a + 1 from (select 1 a union all select 1.5 union all select 1e-20::float)"
                .to_string(),
            "Float(1.0) ; Float(2.0) ; Float(2.5)",
        ),
        (
            "select a + 1 from (select 1.5 a intersect select 1.5::float)".to_string(),
            "Float(2.5)",
        ),
        (
            "select a + 1 from (select 1.5 a except select 1.25::float)".to_string(),
            "Float(2.5)",
        ),
    ] {
        assert_eq!(floats(&sql), expected, "{sql}");
    }
    // A grouped branch is a `FLOAT` too.
    let sql = "select k + 1 from (select n k, count(*) c from (select 1.5 n) group by k \
               union all select 1e-20::float, 1)";
    assert_eq!(floats(sql), more);
    // The other columns of such a statement are as they were.
    let sql = "select v, s, a from (select to_variant(1) v, 'ab' s, 1.5 a \
               union all select to_variant(2), 'abc', 1e-20::float)";
    let out = svc.execute(&token, sql).ok().unwrap();
    assert_eq!(out.columns[1].ty.to_string(), "VARCHAR(3)");
    let sql = "select a + 1 from (select {'k': 1.5} o, 1.5 a \
               union all select {'k': 2}, 1e-20::float)";
    assert_eq!(floats(sql), more);
    run(&svc, &token, &format!("insert into t select a from {tiny}"));
    assert_eq!(floats("select f from t"), both);
    // A branch with a `*` isn't marked: the column stays a `NUMBER`, and a
    // value that it can't hold is refused.
    let sql = "select * from (select * from (select 1.5 a) union all select 1e-20::float)";
    assert_eq!(run(&svc, &token, sql), "SNOWMOCK-0001");
    // A cast that the statement writes rounds as it says.
    for (cells, expected) in [
        ("(1.23456::float::number(10,2))", "1.23"),
        (
            "(cast(1.23456::float as number(10,2))), (2.5::number(10,2))",
            "1.23 ; 2.50",
        ),
        ("(pi()::number(38,5))", "3.14159"),
    ] {
        let sql = format!("select column1::varchar from values {cells}");
        assert_eq!(run(&svc, &token, &sql), expected, "{cells}");
    }
}
