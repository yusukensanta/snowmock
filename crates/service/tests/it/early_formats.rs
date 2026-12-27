//! Conditions with a conversion above a join: a copy that can't fail drops rows before it
//! (#357), and never one that the condition keeps.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Rows 4 and 9 of `y` have texts that can't be read or converted, and no row in `x`.
#[test]
fn a_copy_below_a_join_keeps_the_rows_of_its_condition() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create table x (id int)",
        "insert into x values (1), (1), (2), (3)",
        "create table y (r int, s varchar, m varchar, d date)",
        "insert into y values (1, '2024-05-02', 'YYYY-MM-DD', '2024-05-02'),
         (2, null, 'YYYY-MM-DD', null), (3, '2023-05-03', null, '2023-05-03'),
         (4, 'x', 'YYYY-MM-DD', null), (9, '9999-12-31', 'YYYY-MM-DD', '9999-12-31')",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let mut wrong = Vec::new();
    for (condition, rows) in [
        ("to_timestamp(y.s, 'YYYY-MM-DD') >= '2024-01-01'", "1 1"),
        ("to_date(y.s, 'YYYY-MM-DD') < '2024-01-01'", "3"),
        ("to_date(y.s, y.m) is null", "2 3"),
        ("to_date(y.s, y.m) is not null", "1 1"),
        (
            "coalesce(to_date(y.s, y.m), '2000-01-01') < '2001-01-01'",
            "2 3",
        ),
        ("y.s::timestamp_tz >= '2024-01-01'", "1 1"),
        ("y.s::timestamp_tz is null", "2"),
        // Of a date that no timestamp with a zone can have here.
        (
            "try_to_date(y.s, 'YYYY-MM-DD')::timestamp_tz >= '2024-01-01'",
            "1 1",
        ),
        (
            "try_to_date(y.s, 'YYYY-MM-DD')::timestamp_ltz >= '2024-01-01'",
            "1 1",
        ),
        (
            "to_date(y.s, 'YYYY-MM-DD')::timestamp_tz >= '2024-01-01'",
            "1 1",
        ),
        (
            "to_date(y.s, 'YYYY-MM-DD')::timestamp_ltz is not null",
            "1 1 3",
        ),
        ("to_date(y.s, y.m)::timestamp_tz is null", "2 3"),
        ("y.d::timestamp_tz >= '2024-01-01'", "1 1"),
        ("y.d::timestamp_ltz >= '2024-01-01'", "1 1"),
    ] {
        let sql = format!("select y.r from y join x on y.r = x.id where {condition} order by 1");
        let got = match svc.execute(&token, &sql) {
            Ok(out) => {
                let row = |row: &Vec<Value>| match &row[0] {
                    Value::Number { unscaled, .. } => unscaled.to_string(),
                    other => format!("{other:?}"),
                };
                out.rows.iter().map(row).collect::<Vec<_>>().join(" ")
            }
            Err(e) => e.error.to_string(),
        };
        if got != rows {
            wrong.push(format!("{condition}: {got}, not {rows}"));
        }
    }
    assert_eq!(wrong, [""; 0]);
}
