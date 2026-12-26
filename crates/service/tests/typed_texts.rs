//! A string in a tuple `IN` and as the default of `LAG` and `LEAD` is read as
//! the date or time it stands beside (recorded, #579).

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
    for sql in [
        "create database d",
        "create table t (id int, d date, ts timestamp_ntz(3), l timestamp_ltz)",
        "insert into t values (1, '2026-04-03', '2026-04-03 01:02:03.5', '2026-04-03 01:02:03')",
        "insert into t values (2, '2026-04-07', null, null)",
        "alter session set timezone = 'America/Los_Angeles'",
    ] {
        svc.execute(&token, sql).ok().unwrap();
    }
    (svc, token)
}

/// The first column of `sql`'s rows as text, or the error's code.
fn run(svc: &Service, token: &str, sql: &str) -> String {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => return e.error.code.clone(),
    };
    let text = |row: &Vec<Value>| match &row[0] {
        Value::Null => "-".to_string(),
        Value::Text(text) => text.clone(),
        value => format!("{value:?}"),
    };
    out.rows.iter().map(text).collect::<Vec<_>>().join(",")
}

#[test]
fn in_the_input_format() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "alter session set date_input_format = 'MM.DD.YYYY'",
    );
    let ids = "select id::varchar from t where (d, id)";
    let shifted =
        |call: &str| format!("select ({call} over (order by id))::varchar from t order by id");
    for (sql, expected) in [
        (format!("{ids} in (('04.03.2026', 1))"), "1"),
        (format!("{ids} not in (('04.03.2026', 1))"), "2"),
        (format!("{ids} in (('2026-04-03', 1))"), "100040"),
        (
            "select id::varchar from t where (id, d) in ((1, '04.03.2026'), (2, '04.07.2026')) \
             order by id"
                .into(),
            "1,2",
        ),
        (shifted("lag(d, 1, '04.05.2026')"), "2026-04-05,2026-04-03"),
        (shifted("lead(d, 1, '04.05.2026')"), "2026-04-07,2026-04-05"),
        (shifted("lag(d, 1, '2026-04-05')"), "100040"),
    ] {
        assert_eq!(run(&svc, &token, &sql), expected, "{sql}");
    }
}

/// Beside a `TIMESTAMP_LTZ` it is a time in the session's zone, and a default
/// takes the value's scale.
#[test]
fn as_the_type_beside_it() {
    let (svc, token) = session();
    let sql = "select id::varchar from t where (l, id) in (('2026-04-03 01:02:03', 1))";
    assert_eq!(run(&svc, &token, sql), "1");
    let sql = "select (lag(l, 1, '2026-04-05 00:00:00') over (order by id))::varchar from t \
               order by id";
    assert_eq!(
        run(&svc, &token, sql),
        "2026-04-05 00:00:00.000 -0700,2026-04-03 01:02:03.000 -0700"
    );
    let sql = "select lag(ts, 1, '2026-04-05 00:00:00') over (order by id) from t";
    let out = svc.execute(&token, sql).ok().unwrap();
    assert_eq!(out.columns[0].ty.to_string(), "TIMESTAMP_NTZ(3)");
}

/// A number default widens the column of `LAG` and `LEAD` instead of being cut
/// to the value's type (recorded, #862). `g` is a `NUMBER(3,0)` and `w` a
/// `NUMBER(10,4)`.
#[test]
fn a_number_default_widens_the_column() {
    let (svc, token) = session();
    let from = "from (select 5::number(3,0) g, 1.5::number(10,4) w, 1.5::float f)";
    for (column, expected) in [
        ("lag(g, 1, 2.25) over (order by g)", "2.25"),
        ("lag(g, 1, 2.25) over (order by g) + 1", "3.25"),
        ("lag(g, 1, 1000) over (order by g)", "1000"),
        ("lead(g, 1, -1.5) over (order by g)", "-1.5"),
        ("lead(g, 1, 100.5) ignore nulls over (order by g)", "100.5"),
        ("lag(w, 1, 7) over (order by g)", "7.0000"),
        ("lag(g, 1, w) over (order by g)", "1.5000"),
        ("lag(g, 1, 2.5::float) over (order by g)", "2.5"),
        ("lag(g, 1, f) over (order by g)", "1.5"),
        ("lag(f, 1, 2.25) over (order by g)", "2.25"),
        ("lag(g, 1, '7') over (order by g)", "7"),
        ("lag(g, 1, null) over (order by g)", "-"),
        // Snowflake makes this a NUMBER(4,1); it was 8.
        ("lag(g, 1, '7.5') over (order by g)", "SNOWMOCK-0001"),
        ("lag(g, 1, 'x') over (order by g)", "100038"),
    ] {
        let sql = format!("select x::varchar from (select {column} x {from})");
        assert_eq!(run(&svc, &token, &sql), expected, "{column}");
    }
    // A whole number beside another type is what it was.
    for (column, expected) in [
        ("lag(true, 1, 0) over (order by g)", "false"),
        ("lag(g::varchar, 1, 1000) over (order by g)", "1000"),
        (
            "lag('2024-01-02'::date, 1, 0) over (order by g)",
            "1970-01-01",
        ),
        ("lag(g, 1, (1000)) over (order by g)", "1000"),
        ("lag(g, 1, -(1000)) over (order by g)", "-1000"),
    ] {
        let sql = format!("select x::varchar from (select {column} x {from})");
        assert_eq!(run(&svc, &token, &sql), expected, "{column}");
    }
    // The engine's own integers, such as a count, widen too.
    let sql = "select x::varchar from (select lag(count(*), 1, 2.25) over (order by 1) x \
               from (select 1))";
    assert_eq!(run(&svc, &token, sql), "2.25");
    for call in ["lag()", "lag(1, 2, 3, 4)"] {
        let sql = format!("select {call} over (order by 1)");
        let error = svc.execute(&token, &sql).err().unwrap().error;
        assert!(
            error.message.contains("argument"),
            "{call}: {}",
            error.message
        );
    }
    // The values of the column have the wider type too.
    let sql = "select lag(g, 1, 0.5) over (order by g)::varchar \
               from (select column1::number(3,0) g from values (1), (2)) order by 1";
    assert_eq!(run(&svc, &token, sql), "0.5,1.0");
}
