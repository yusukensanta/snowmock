//! Partition pruning for conditions that convert between `TIMESTAMP_LTZ` and a
//! type without a zone (#302): it never drops a row, and it prunes.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    for sql in ["create database d", "use schema d.public"] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
    svc.execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
}

/// Zones whose clock changes at midnight, skips a day, or has an odd offset,
/// each with the days around a change.
const ZONES: [(&str, [&str; 3]); 7] = [
    // Ahead of UTC by 19 minutes and 32 seconds until that day.
    (
        "Europe/Amsterdam",
        ["1937-06-30", "1937-07-01", "1937-07-02"],
    ),
    ("America/Havana", ["2024-11-02", "2024-11-03", "2024-11-04"]),
    (
        "America/Sao_Paulo",
        ["2018-11-03", "2018-11-04", "2018-11-05"],
    ),
    ("Pacific/Apia", ["2011-12-29", "2011-12-31", "2012-01-01"]),
    (
        "Australia/Lord_Howe",
        ["2024-04-06", "2024-04-07", "2024-04-08"],
    ),
    ("Asia/Kathmandu", ["2024-05-17", "2024-05-18", "2024-05-19"]),
    ("UTC", ["2024-05-17", "2024-05-18", "2024-05-19"]),
];

/// The clock times that the rows and the constants are at.
const TIMES: [&str; 8] = [
    "00:00:00",
    "00:00:00.000000001",
    "00:30:00",
    "01:30:00",
    "02:15:00",
    "12:00:00",
    "23:00:00",
    "23:59:59.999999999",
];

#[test]
fn a_condition_on_a_zone_conversion_drops_no_row() {
    let (svc, token) = session();
    for (zone, days) in ZONES {
        // Written in UTC, one partition a row, so a bound that is off by any
        // row shows.
        run(&svc, &token, "alter session set timezone = 'UTC'");
        run(
            &svc,
            &token,
            "create or replace table t(id int, l timestamp_ltz, n timestamp_ntz, d date)",
        );
        let mut id = 0;
        for day in days {
            for time in TIMES {
                // The instants from half a day before to half a day after.
                for hours in [-14, -4, 0, 4, 14] {
                    id += 1;
                    run(
                        &svc,
                        &token,
                        &format!(
                            "insert into t select {id}, \
                             dateadd(hour, {hours}, '{day} {time}'::timestamp_ntz)::timestamp_ntz::varchar \
                             || ' +0000', \
                             dateadd(hour, {hours}, '{day} {time}'::timestamp_ntz), '{day}'"
                        ),
                    );
                }
            }
        }
        // Read in the zone under test.
        run(
            &svc,
            &token,
            &format!("alter session set timezone = '{zone}'"),
        );
        let [first, day, last] = days;
        let mut filters = vec![
            format!("l::date in ('{first}', '{last}')"),
            format!("l::date between '{first}' and '{day}'"),
            format!("to_date(l) = '{day}'"),
            format!("l::date = '{first}' or l::date = '{last}'"),
            format!("not (l::date = '{day}')"),
            format!("not (l::date < '{day}') and l::date <= '{day}'"),
            format!("l::date < '9999-12-31' and l::date > '{first}'"),
        ];
        for op in ["=", "<", "<=", ">", ">="] {
            for d in days {
                filters.push(format!("l::date {op} '{d}'"));
                filters.push(format!("'{d}'::date {op} l::date"));
                filters.push(format!("d {op} '{d} 00:00:00'::timestamp_ltz"));
                filters.push(format!("d {op} '{d} 23:30:00'::timestamp_ltz"));
            }
            for time in TIMES {
                let at = format!("'{day} {time}'");
                filters.push(format!("l::timestamp_ntz {op} {at}::timestamp_ntz"));
                filters.push(format!("l::timestamp_ntz(0) {op} {at}::timestamp_ntz"));
                filters.push(format!("n {op} {at}::timestamp_ltz"));
                filters.push(format!("n::timestamp_ltz {op} {at}::timestamp_ltz"));
            }
        }
        for filter in filters {
            let pruned = run(
                &svc,
                &token,
                &format!("select id from t where {filter} order by id"),
            );
            // The pruner reads nothing of an `IFF`.
            let all = run(
                &svc,
                &token,
                &format!("select id from t where iff({filter}, 1, 0) = 1 order by id"),
            );
            assert_eq!(pruned.rows, all.rows, "{zone}: {filter}");
        }
    }
}

#[test]
fn a_condition_on_a_zone_conversion_prunes() {
    let (svc, token) = session();
    run(&svc, &token, "alter session set timezone = 'Asia/Tokyo'");
    run(
        &svc,
        &token,
        "create table t(l timestamp_ltz, n timestamp_ntz, d date)",
    );
    for day in ["2024-05-10", "2024-05-18", "2024-05-25", "2024-06-01"] {
        run(
            &svc,
            &token,
            &format!("insert into t values ('{day} 12:00:00', '{day} 12:00:00', '{day}')"),
        );
    }
    run(
        &svc,
        &token,
        "alter session set timezone = 'America/Los_Angeles'",
    );
    // There the rows are on 05-09, 05-17, 05-24 and 05-31 at 20:00.
    for (filter, scanned) in [
        ("l::date = '2024-05-17'", 1),
        ("l::date = '2024-05-18'", 0),
        ("l::date >= '2024-05-19'::date", 2),
        ("'2024-05-19' > l::date", 2),
        ("to_date(l) between '2024-05-12' and '2024-05-20'", 1),
        ("l::date in ('2024-05-09', '2024-05-31')", 2),
        ("l::timestamp_ntz > '2024-05-20'::timestamp_ntz", 2),
        ("n > '2024-05-20'::timestamp_ltz", 2),
        ("d > '2024-05-20'::timestamp_ltz", 2),
        (
            "l::timestamp_ntz(0) = '2024-05-17 20:00:00'::timestamp_ntz",
            1,
        ),
        ("n::timestamp_ltz > '2024-05-20'::timestamp_ltz", 2),
        ("l::date = '2024-05-17' and n is not null", 1),
        // A bound that the pruner can't hold leaves the rest to prune.
        (
            "(n is null and l::date < '9999-12-31') or l::date = '2024-05-17'",
            1,
        ),
        // The clock of this session is at 1970.
        ("n < current_timestamp()", 0),
    ] {
        let out = run(&svc, &token, &format!("select * from t where {filter}"));
        assert_eq!(out.scan.unwrap().partitions_scanned, scanned, "{filter}");
    }
}

#[test]
fn a_statement_that_writes_changes_the_rows_that_a_query_finds() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "alter session set timezone = 'America/Havana'",
    );
    run(&svc, &token, "create table t(id int, l timestamp_ltz)");
    for (id, at) in [
        (1, "2024-11-02 23:30:00"),
        (2, "2024-11-03 00:30:00"),
        (3, "2024-11-03 23:30:00"),
        (4, "2024-11-04 00:30:00"),
    ] {
        run(
            &svc,
            &token,
            &format!("insert into t values ({id}, '{at}')"),
        );
    }
    let ids = |filter: &str| {
        let sql = format!("select id from t where {filter} order by id");
        run(&svc, &token, &sql).rows
    };
    let day = "l::date = '2024-11-03'";
    let found = ids(day);
    assert_eq!(found, ids(&format!("iff({day}, 1, 0) = 1")));
    assert_eq!(found.len(), 2);
    run(
        &svc,
        &token,
        &format!("update t set id = id + 10 where {day}"),
    );
    assert_eq!(ids("id > 10").len(), 2);
    run(&svc, &token, &format!("delete from t where {day}"));
    assert_eq!(ids("true"), ids("id in (1, 4)"));
    assert_eq!(ids("true").len(), 2);
}
