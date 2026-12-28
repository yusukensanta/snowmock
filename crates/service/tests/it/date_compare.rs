//! A `DATE` compared with a timestamp (#528), also where the engine has no such
//! timestamp, as for `9999-12-31`.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Recorded on 2026-12-26 in `America/Los_Angeles`: an expression and its value
/// as text (`-` for NULL).
const RECORDED: [(&str, &str); 31] = [
    ("'9999-12-31'::date > '2020-01-01'::timestamp_ntz", "true"),
    ("'9999-12-31'::date > '2020-01-01'::timestamp_ltz", "true"),
    ("'1500-01-01'::date < '2020-01-01'::timestamp_ntz", "true"),
    ("'2020-01-01'::date = '2020-01-01'::timestamp_ntz", "true"),
    (
        "'2020-01-01'::date = '2020-01-01 10:00:00'::timestamp_ntz",
        "false",
    ),
    (
        "'2020-01-01'::date < '2020-01-01 10:00:00'::timestamp_ntz",
        "true",
    ),
    (
        "'2020-01-01'::date = '2020-01-01 00:00:00'::timestamp_ltz",
        "true",
    ),
    (
        "'2020-01-01'::date in ('2020-01-01'::timestamp_ntz)",
        "true",
    ),
    (
        "nullif('9999-12-31'::date, '2020-01-01'::timestamp_ntz)",
        "9999-12-31",
    ),
    (
        "nullif('2020-01-01'::date, '2020-01-01'::timestamp_ntz)",
        "-",
    ),
    (
        "nullif('2020-01-01'::date, '2020-01-01 10:00:00'::timestamp_ntz)",
        "2020-01-01",
    ),
    (
        "nullif('9999-12-31'::date, '2020-01-01'::timestamp_ltz)",
        "9999-12-31",
    ),
    (
        "nullif('2020-01-01'::timestamp_ntz, '9999-12-31'::date)",
        "2020-01-01 00:00:00.000",
    ),
    (
        "nullif('2020-01-01'::timestamp_ntz, '2020-01-01'::date)",
        "-",
    ),
    (
        "'9999-12-31'::date between '2020-01-01'::timestamp_ntz and '2021-01-01'::timestamp_ltz",
        "false",
    ),
    (
        "'2020-01-01 10:00:00'::timestamp_ntz between '0001-01-01'::date and '9999-12-31'::date",
        "true",
    ),
    (
        "'2020-01-01 10:00:00'::timestamp_ltz between '0001-01-01'::date and '9999-12-31'::date",
        "true",
    ),
    (
        "case '9999-12-31'::date when '2020-01-01'::timestamp_ntz then 1 when '9999-12-31'::date then 2 end",
        "2",
    ),
    (
        "case '2020-01-01'::timestamp_ntz when '9999-12-31'::date then 1 when '2020-01-01'::date then 2 end",
        "2",
    ),
    (
        "decode('9999-12-31'::date, '2020-01-01'::timestamp_ntz, 1, 2)",
        "2",
    ),
    (
        "decode('2020-01-01'::timestamp_ntz, '9999-12-31'::date, 1, '2020-01-01'::date, 2)",
        "2",
    ),
    (
        "'9999-12-31'::date is distinct from null::timestamp_ntz",
        "true",
    ),
    (
        "not (null::date = '2020-01-01 10:00:00'::timestamp_ntz)",
        "-",
    ),
    (
        "'9999-12-31'::date <> '2020-01-01 10:00:00'::timestamp_ntz",
        "true",
    ),
    (
        "'9999-12-31'::date in ('2020-01-01'::timestamp_ntz, null)",
        "-",
    ),
    (
        "'2020-01-01'::date not in ('2020-01-01 10:00:00'::timestamp_ntz, '2021-01-01'::date)",
        "true",
    ),
    (
        "'2020-01-01'::timestamp_ntz in ('9999-12-31'::date, '2020-01-01'::date)",
        "true",
    ),
    (
        "'9999-12-31'::date > any (select '2020-01-01'::timestamp_ntz)",
        "true",
    ),
    (
        "'9999-12-31'::date in (select '2020-01-01'::timestamp_ntz)",
        "false",
    ),
    (
        "'2020-01-01'::timestamp_ltz < all (select '9999-12-31'::date)",
        "true",
    ),
    (
        "'9999-12-31'::date between '2020-01-01'::date and '2021-01-01 10:00:00'::timestamp_ntz",
        "false",
    ),
];

fn session(zone: &str) -> (Service, String) {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        &format!("alter session set timezone = '{zone}'"),
        "create database d",
    ] {
        rows(&svc, &token, sql);
    }
    (svc, token)
}

/// The first column of `sql`'s rows as text, and the partitions it read.
fn rows(svc: &Service, token: &str, sql: &str) -> (Vec<String>, Option<u64>) {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => panic!("{sql}: {}", e.error),
    };
    let text = |row: &Vec<Value>| match &row[0] {
        Value::Null => "-".to_string(),
        Value::Text(text) => text.clone(),
        value => format!("{value:?}"),
    };
    let scanned = out.scan.map(|s| s.partitions_scanned);
    (out.rows.iter().map(text).collect(), scanned)
}

#[test]
fn answers_as_recorded() {
    let (svc, token) = session("America/Los_Angeles");
    let mut wrong = String::new();
    for (expr, recorded) in RECORDED {
        let (got, _) = rows(&svc, &token, &format!("select ({expr})::varchar"));
        if got != [recorded] {
            let _ = writeln!(wrong, "{expr}: {got:?}, not {recorded}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// `a` with days around the changes of Havana's clock, `b` with their half hours.
fn havana() -> (Service, String) {
    let (svc, token) = session("America/Havana");
    let mut days = Vec::new();
    let mut times = Vec::new();
    for (month, first) in [(3, 8), (11, 1)] {
        for day in first..first + 5 {
            days.push(format!("('2024-{month:02}-{day:02}'::date)"));
            for minute in (0..24 * 60).step_by(30) {
                let clock = format!("{:02}:{:02}:00", minute / 60, minute % 60);
                // The UTC times are written with their offset.
                let time = format!("2024-{month:02}-{day:02} {clock}");
                times.push(format!(
                    "('{time}'::timestamp_ntz, '{time} +0000'::timestamp_ltz)"
                ));
            }
        }
    }
    for sql in [
        "create table a (d date)".to_string(),
        "create table b (n timestamp_ntz, l timestamp_ltz)".to_string(),
        format!(
            "insert into a select * from values {}, (null)",
            days.join(", ")
        ),
        format!(
            "insert into b select * from values {}, (null, null)",
            times.join(", ")
        ),
    ] {
        rows(&svc, &token, &sql);
    }
    (svc, token)
}

/// In Havana the clock skips midnight in March and repeats it in November. Each
/// comparison has the answer that a cast of the `DATE` gives.
#[test]
fn days_and_casts_agree() {
    let (svc, token) = havana();
    for (time, ty) in [("n", "timestamp_ntz"), ("l", "timestamp_ltz")] {
        let cast = format!("d::{ty}");
        let mut pairs = Vec::new();
        for op in ["=", "<>", "<", "<=", ">", ">="] {
            pairs.push((format!("d {op} {time}"), format!("{cast} {op} {time}")));
            pairs.push((format!("{time} {op} d"), format!("{time} {op} {cast}")));
        }
        for form in [
            "D is distinct from T",
            "T is not distinct from D",
            "T between D and D",
            "T not between D and D",
            "T in (D, D, null)",
            "D between T and T",
            "D not between T and T",
            "D >= T and T >= D",
            "T >= D and D <= T",
            "not (T <= D and D <= T)",
            "D in (T, null)",
            "T not in (D)",
            "case D when T then 1 else 0 end = 1",
            "case T when D then 1 else 0 end = 1",
            "decode(D, T, 1, 0) = 1",
            "nullif(T, D) is null",
            "nullif(D, T) is null",
        ] {
            let with = |d: &str| form.replace('D', d).replace('T', time);
            pairs.push((with("d"), with(&cast)));
        }
        for (by_day, by_cast) in pairs {
            let count = "select count(*)::varchar";
            let (all, _) = rows(&svc, &token, &format!("{count} from a, b"));
            assert_eq!(all, [(11 * 481).to_string()]);
            let sql = format!("{count} from a, b where ({by_day}) is distinct from ({by_cast})");
            assert_eq!(rows(&svc, &token, &sql).0, ["0"], "{by_day}");
            // As the condition of a join and of a filter.
            let joined = |c: &str| rows(&svc, &token, &format!("{count} from a join b on {c}")).0;
            assert_eq!(joined(&by_day), joined(&by_cast), "{by_day}");
            let left = |c: &str| {
                let sql = format!("{count} from a left join b on {c} where l is null");
                rows(&svc, &token, &sql).0
            };
            assert_eq!(left(&by_day), left(&by_cast), "{by_day}");
        }
        for form in [
            "D in (select T from b)",
            "D not in (select T from b where T is not null)",
            "D > any (select T from b)",
            "D <= all (select T from b where T is not null)",
            "exists (select 1 from b where T = D)",
            "D = (select max(T) from b where T = D)",
            "(select count(*) from b where D = T) = 1",
            "D < (select max(T) from b)",
        ] {
            let with = |d: &str| {
                let form = form.replace('D', d).replace('T', time);
                rows(
                    &svc,
                    &token,
                    &format!("select d::varchar from a where {form} order by 1"),
                )
                .0
            };
            assert_eq!(with("d"), with(&cast), "{form}");
        }
        for form in [
            "T in (select D from a)",
            "T < all (select D from a where d > '2024-03-10')",
        ] {
            let with = |d: &str| {
                let form = form.replace('D', d).replace('T', time);
                rows(
                    &svc,
                    &token,
                    &format!("select n::varchar from b where {form} order by 1"),
                )
                .0
            };
            assert_eq!(with("d"), with(&cast), "{form}");
        }
    }
}

/// A partition whose days can't match isn't read.
#[test]
fn partitions_are_skipped() {
    let (svc, token) = session("Asia/Tokyo");
    rows(
        &svc,
        &token,
        "create table t (id varchar, d date, n timestamp_ntz, l timestamp_ltz)",
    );
    for (id, day) in [
        ("a", "1500-01-01"),
        ("b", "2020-01-01"),
        ("c", "2021-01-01"),
        ("d", "9999-12-31"),
    ] {
        let time = if id == "b" || id == "c" {
            format!("'{day} 10:00:00'")
        } else {
            "null".to_string()
        };
        let sql = format!("insert into t values ('{id}', '{day}', {time}, {time})");
        rows(&svc, &token, &sql);
    }
    for (filter, ids) in [
        // The test's clock is at 1970.
        ("d > current_timestamp()", "bcd"),
        ("current_timestamp() >= d", "a"),
        ("d > '2020-01-01 00:00:00'::timestamp_ntz", "cd"),
        ("d >= '2020-01-01 00:00:00'::timestamp_ltz", "bcd"),
        ("d >= '2020-01-01 00:00:01'::timestamp_ltz", "cd"),
        ("d = '2021-01-01'::timestamp_ltz", "c"),
        ("d = '2021-01-01 10:00:00'::timestamp_ntz", ""),
        (
            "d in ('2021-01-01'::timestamp_ntz, '9999-12-31'::date)",
            "cd",
        ),
        (
            "d between '2020-01-01'::timestamp_ntz and '2020-12-31'::timestamp_ntz",
            "b",
        ),
        // The timestamp is tested against the days of each row.
        (
            "'2020-06-01'::timestamp_ntz between d and '9999-12-31'::date",
            "ab",
        ),
        ("'2020-06-01'::timestamp_ltz between d and d", ""),
        ("current_timestamp() not between d and d", "abcd"),
        ("'2020-01-01'::timestamp_ntz between d and n", "b"),
        ("'2021-01-01 12:00:00'::timestamp_ltz between l and d", ""),
        ("'2020-01-01'::timestamp_ntz in (d, null)", "b"),
        ("'2020-01-01'::timestamp_ltz in (d)", "b"),
        ("n > '2021-01-01'::date", "c"),
        ("l > '2021-01-01'::date", "c"),
        ("l between '1500-01-01'::date and '2020-06-01'::date", "b"),
    ] {
        let (mut found, scanned) = rows(&svc, &token, &format!("select id from t where {filter}"));
        found.sort();
        assert_eq!(found.concat(), ids, "{filter}");
        assert_eq!(scanned, Some(ids.len() as u64), "{filter}");
    }
    // No partition is skipped by a constant past 2262, also those without a value.
    let (mut found, scanned) = rows(
        &svc,
        &token,
        "select id from t where n < '9999-12-31'::date",
    );
    found.sort();
    assert_eq!((found.concat().as_str(), scanned), ("bc", Some(4)));
    let update = "update t set id = 'x' where d > current_timestamp()";
    rows(&svc, &token, update);
    let merge = "merge into t using (select '9999-12-31'::date d) s on t.d = s.d and s.d > \
                 current_timestamp() when matched then update set id = 'y'";
    rows(&svc, &token, merge);
    let (mut ids, _) = rows(&svc, &token, "select id from t");
    ids.sort();
    assert_eq!(ids, ["a", "x", "x", "y"]);
}

/// `GROUPING` finds its key, which is rewritten too.
#[test]
fn grouping_finds_a_comparison() {
    let (svc, token) = session("Asia/Tokyo");
    for sql in [
        "create table t (d date, n timestamp_ntz, l timestamp_ltz)",
        "insert into t values ('2020-01-01', '2020-01-01', '2020-01-01'), \
         ('9999-12-31', '2020-01-01', '2020-01-01')",
    ] {
        rows(&svc, &token, sql);
    }
    for time in ["n", "l", "current_timestamp()"] {
        for key in [
            format!("d > {time}"),
            format!("nullif(d, {time})"),
            format!("iff(d <= {time}, 'old', 'new')"),
        ] {
            let (plain, _) = rows(
                &svc,
                &token,
                &format!("select grouping({key})::varchar from t group by {key}"),
            );
            assert!(plain.iter().all(|g| g == "0"), "{key}: {plain:?}");
            let sql = format!(
                "select count(*)::varchar from t group by rollup({key}) \
                 having grouping({key}) = 1"
            );
            assert_eq!(rows(&svc, &token, &sql).0, ["2"], "{key}");
        }
    }
}
