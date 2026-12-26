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
        Err(e) => return e.error.code.to_string(),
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
