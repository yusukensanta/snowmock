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
        // Snowflake makes this column a TIMESTAMP_NTZ(9) and keeps 12:00;
        // snowmock refuses the list.
        (
            "('2024-05-06 12:00:00'), ('2024-05-07'::date), (to_timestamp_ntz('2024-05-07 01:02:03'))",
            "SNOWMOCK-0001",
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
        // Snowflake makes this a TIMESTAMP_NTZ; snowmock refuses the list.
        (
            "('2024-05-06 12:00:00'), (current_date), ('2024-05-07 01:02:03'::timestamp_ntz)",
            "SNOWMOCK-0001",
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
