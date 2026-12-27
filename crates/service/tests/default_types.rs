//! Which `DEFAULT` a column of a date, a time or a timestamp takes (#971).

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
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
    svc.execute(&token, "create database d").unwrap();
    (svc, token)
}

/// `+` is a table that is made, `-` is `002262` (recorded 2026-12-27). The
/// scales of the timestamps beside each other are those of
/// `timestamp_tz_columns.rs`.
#[test]
fn a_column_of_a_date_or_a_time_takes_a_default_of_some_types_only() {
    const COLUMNS: [&str; 8] = [
        "timestamp_ntz(9)",
        "timestamp_ltz(9)",
        "timestamp_tz(9)",
        "timestamp_ntz(3)",
        "date",
        "time(9)",
        "time(3)",
        "time(0)",
    ];
    let (svc, token) = session();
    let mut wrong = String::new();
    for (default, expected) in [
        // An untyped NULL is taken, and a typed one as its type is.
        ("null", "++++++++"),
        ("(null)", "++++++++"),
        ("iff(true, null, null)", "++++++++"),
        ("null::date", "++++++++"),
        ("null::varchar", "--------"),
        ("nullif('a', 'a')", "--------"),
        ("'2024-01-02'", "--------"),
        ("'10:00:00'", "--------"),
        ("'2024-01-02'::varchar", "--------"),
        ("'a' || 'b'", "--------"),
        ("to_varchar(current_date())", "--------"),
        ("'2024-01-02'::date", "++++++++"),
        ("current_date()", "++++++++"),
        ("to_date('2024-01-02')", "++++++++"),
        ("dateadd(day, 1, current_date())", "++++++++"),
        // A time goes into a timestamp of its own scale, a time that is no
        // coarser, and a date.
        ("'10:00:00'::time", "+++-++--"),
        ("to_time('10:00:00')", "+++-++--"),
        ("current_time()", "+++-++--"),
        ("localtime", "+++-++--"),
        ("'10:00:00'::time(3)", "---++++-"),
        ("current_time(3)", "---++++-"),
        ("'10:00:00'::time(0)", "----++++"),
        // A timestamp goes into no date and no time.
        ("current_timestamp()", "+++-----"),
        ("sysdate()", "+++-----"),
        ("'2024-01-02'::timestamp_ntz", "+++-----"),
        ("current_timestamp(3)", "-+-+----"),
        ("current_timestamp(0)", "-+------"),
        ("'2024-01-02'::timestamp_ntz(0)", "+--+----"),
        ("'2024-01-02'::timestamp_tz(3)", "++++----"),
    ] {
        let got: String = COLUMNS
            .iter()
            .map(|column| {
                let sql =
                    format!("create or replace table d.public.df (x {column} default {default})");
                match svc.execute(&token, &sql) {
                    Ok(_) => '+',
                    Err(e) if e.error.code == "002262" => '-',
                    Err(e) => panic!("{sql}: {}", e.error),
                }
            })
            .collect();
        if got != expected {
            writeln!(wrong, "{default}: {got}, recorded {expected}").unwrap();
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}
