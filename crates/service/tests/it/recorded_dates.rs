//! `DATEADD` and `DATEDIFF` as Snowflake answered them: every call of
//! `tests/recorded_dates/*.txt` runs again here, and its value, type or error has to
//! be the recorded one.
//!
//! A line is `<call> => <answer>`: the value as text (`-` for NULL) and what
//! `SYSTEM$TYPEOF` says of its type, where that was asked; or `ERR <code> <SQLSTATE>
//! <message>`, or only the code. The place of an error and the arguments in the
//! brackets of a message about their number are not compared, nor is a line break
//! after `compilation error:`. A line that starts with
//! `!` is a statement for the session. Where snowmock answers something else,
//! `snowmock: ` and its answer are on the next line: these are the known differences.
//!
//! Recorded on 2026-12-26, in blocks that ran `SELECT <call>` for each.
//! `SNOWMOCK_RECORDED=print` prints every difference instead of failing.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{SfError, SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The part of a recorded answer that [`answer`] gives.
fn compared(recorded: &str) -> String {
    let mut text = recorded.to_string();
    if text.starts_with("ERR SNOWMOCK-") {
        // The engine's own words, which an update of it can change.
        return text[4..].split(' ').next().unwrap().to_string();
    }
    if !text.starts_with("ERR ") {
        // How the value is stored.
        if text.ends_with(']') {
            text.truncate(text.rfind('[').unwrap());
        }
        return text;
    }
    // Snowflake breaks the line after these words, snowmock not everywhere.
    text = text.replace("compilation error:\\n", "compilation error: ");
    if let Some(at) = text.find("error line ") {
        let end = text[at..].find("\\n").unwrap_or(text.len() - at);
        text.replace_range(at..at + end, "error line");
    }
    if let Some(start) = text.find("arguments for function [") {
        let name = start + "arguments for function [".len();
        if let (Some(open), Some(close)) = (text[name..].find('('), text.rfind(']'))
            && name + open < close
        {
            text.replace_range(name + open..close, "");
        }
    }
    text
}

fn answer(svc: &Service, token: &str, call: &str) -> String {
    let error = |e: &SfError| {
        let code = e.code.trim_start_matches('0');
        format!("ERR {code} {} {}", e.sqlstate, e.message).replace('\n', "\\n")
    };
    let ty = match svc.execute(token, &format!("select {call} r")) {
        Ok(out) => match (out.columns[0].ty, &out.rows[0][0]) {
            // An untyped NULL.
            (SfType::Varchar { .. }, Value::Null) => "NULL".to_string(),
            // Not to be had as text yet.
            (
                ty,
                Value::TimestampTz {
                    nanos,
                    offset_minutes,
                },
            ) => {
                let text = with_offset(*nanos, i128::from(*offset_minutes));
                return format!("{text} {ty}");
            }
            (ty, _) => ty.to_string(),
        },
        Err(e) => return error(&e.error),
    };
    match svc.execute(token, &format!("select ({call})::varchar r")) {
        Ok(out) => match &out.rows[0][0] {
            Value::Null => format!("- {ty}"),
            Value::Text(text) => format!("{text} {ty}"),
            other => panic!("{call}: {other:?}"),
        },
        Err(e) => error(&e.error),
    }
}

/// `2024-02-29 10:00:00.000 +0530`.
fn with_offset(instant: i128, minutes: i128) -> String {
    let millis = instant / 1_000_000 + minutes * 60_000;
    let mut day = millis.div_euclid(86_400_000);
    let leap = |y: i128| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let mut year = 1970;
    while day < 0 {
        year -= 1;
        day += if leap(year) { 366 } else { 365 };
    }
    while day >= if leap(year) { 366 } else { 365 } {
        day -= if leap(year) { 366 } else { 365 };
        year += 1;
    }
    let february = if leap(year) { 29 } else { 28 };
    let mut month = 1;
    for length in [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if day < length {
            break;
        }
        day -= length;
        month += 1;
    }
    day += 1;
    let of_day = millis.rem_euclid(86_400_000);
    let sign = if minutes < 0 { '-' } else { '+' };
    format!(
        "{year}-{month:02}-{day:02} {:02}:{:02}:{:02}.{:03} {sign}{:02}{:02}",
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1000 % 60,
        of_day % 1000,
        minutes.abs() / 60,
        minutes.abs() % 60
    )
}

fn session() -> (Service, String) {
    // 2024-03-10 12:00 in UTC.
    let now = Timestamp::from_micros(1_710_072_000_000_000);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(now)));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    (svc, token)
}

fn replay(name: &str, script: &str) {
    let (svc, token) = session();
    let mut wrong = String::new();
    let mut lines = script.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(statement) = line.strip_prefix('!') {
            if let Err(e) = svc.execute(&token, statement) {
                panic!("{statement}: {}", e.error);
            }
            continue;
        }
        let (call, recorded) = line.split_once(" => ").unwrap();
        let recorded = compared(recorded);
        let differs = lines.next_if(|l| l.starts_with("snowmock: "));
        let expected = differs.map_or(recorded.clone(), |l| compared(&l["snowmock: ".len()..]));
        let full = answer(&svc, &token, call);
        let got = compared(&full);
        // The type wasn't asked for, or the message.
        let same = |wanted: &str| got == wanted || got.starts_with(&format!("{wanted} "));
        if !same(&expected) || (differs.is_some() && same(&recorded)) {
            writeln!(wrong, "{line}\nsnowmock: {full}").unwrap();
        }
    }
    if std::env::var("SNOWMOCK_RECORDED").is_ok_and(|v| v == "print") {
        println!("{wrong}");
        return;
    }
    assert!(wrong.is_empty(), "{name}:\n{wrong}");
}

#[test]
fn date_add() {
    replay("date_add", include_str!("../recorded_dates/date_add.txt"));
}

/// Recorded on 2026-12-28: the first and last years (#973), and the starts of a day or hour
/// that a clock skips (#228).
#[test]
fn far_years() {
    replay("far_years", include_str!("../recorded_dates/far_years.txt"));
}

#[test]
fn calendar() {
    replay("calendar", include_str!("../recorded_dates/calendar.txt"));
}

#[test]
fn interval() {
    replay("interval", include_str!("../recorded_dates/interval.txt"));
}

/// `DATE_PART`, `EXTRACT` and `DATE_TRUNC`: what they refuse, and a `TIMESTAMP_TZ`.
#[test]
fn date_part() {
    replay("date_part", include_str!("../recorded_dates/date_part.txt"));
}

/// A `VARIANT` read as a number that is too narrow for it.
#[test]
fn variant_number() {
    replay(
        "variant_number",
        include_str!("../recorded_dates/variant_number.txt"),
    );
}

/// The first column of `sql`'s rows, `-` for NULL.
fn column(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    match svc.execute(token, sql) {
        Ok(out) => out
            .rows
            .iter()
            .map(|row| match &row[0] {
                Value::Null => "-".to_string(),
                Value::Text(text) => text.clone(),
                Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                other => format!("{other:?}"),
            })
            .collect(),
        Err(e) => panic!("{sql}: {}", e.error),
    }
}

/// The same rules over columns, where the amounts and values differ by row.
#[test]
fn over_columns() {
    let (svc, token) = session();
    for sql in [
        "alter session set timezone = 'America/Los_Angeles'",
        "create database d",
        "create table t (id int, n int, d date, l timestamp_ltz, v variant, c time)",
        "insert into t select column1, column2, column3, column4, parse_json(column5), column6 \
         from values (1, 1, '2024-01-31', '2024-03-09 02:30:00', '\"2024-02-28\"', '23:30:00'), \
         (2, -1, '2024-03-31', '2024-03-11 02:30:00', '\"2023-02-28\"', '00:10:00'), \
         (3, null, '2024-05-31', '2024-05-31 02:30:00', '\"2024-02-28\"', '10:00:00'), \
         (4, 1, null, null, null, null)",
    ] {
        column(&svc, &token, sql);
    }
    let check = |call: &str, want: [&str; 4]| {
        let sql = format!("select ({call})::varchar from t order by id");
        assert_eq!(column(&svc, &token, &sql), want, "{call}");
    };
    check(
        "dateadd(month, n, d)",
        ["2024-02-29", "2024-02-29", "-", "-"],
    );
    // Each as the recorded call with constants.
    check(
        "dateadd(day, n, l)",
        [
            "2024-03-10 01:30:00.000 -0800",
            "2024-03-10 03:30:00.000 -0700",
            "-",
            "-",
        ],
    );
    check(
        "dateadd(day, n, v)",
        [
            "2024-02-29 00:00:00.000",
            "2023-02-27 00:00:00.000",
            "-",
            "-",
        ],
    );
    check("dateadd(hour, n, c)", ["00:30:00", "23:10:00", "-", "-"]);
    check("datediff(day, d, l)", ["38", "-20", "0", "-"]);
    check(
        "datediff(month, '2024-01-01'::date, d)",
        ["0", "2", "4", "-"],
    );
    // The end of a row that is still valid, in a dbt snapshot.
    let end = "coalesce(iff(id = 1, null, d), '9999-12-31'::date)";
    check(
        &format!("datediff(day, l, {end})"),
        ["2913105", "20", "0", "-"],
    );
    let sql = "select max(id) from t group by dateadd(day, 7 * n, d) \
               having dateadd(day, 7 * n, d) > dateadd(year, -1, current_date()) \
               order by dateadd(day, 7 * n, d)";
    assert_eq!(column(&svc, &token, sql), ["1", "2"]);
}

/// `WHERE d >= DATEADD(day, -7, CURRENT_DATE())` reads only the partitions that
/// can have such a day.
#[test]
fn a_filter_with_dateadd_skips_partitions() {
    let (svc, token) = session();
    for sql in [
        "alter session set timezone = 'UTC'",
        "create database d",
        "create table t (d date, s timestamp_ntz)",
        "insert into t values ('2024-01-01', '2024-01-01 10:00:00')",
        "insert into t values ('2024-03-02', '2024-03-02 23:59:59')",
        "insert into t values ('2024-03-03', '2024-03-03 00:00:00')",
        "insert into t values ('2024-03-10', '2024-03-10 11:00:00'), (null, null)",
    ] {
        column(&svc, &token, sql);
    }
    for (filter, rows, scanned) in [
        ("d >= dateadd(day, -7, current_date())", "2", 2),
        ("d > dateadd('week', -1, current_date())", "1", 1),
        ("d < dateadd(month, -2, current_date())", "1", 1),
        ("s >= dateadd(day, -7, current_date())", "2", 2),
        (
            "s >= dateadd(hour, -1, current_timestamp()::timestamp_ntz)",
            "1",
            1,
        ),
        (
            "d between dateadd(day, -8, current_date()) and dateadd(day, -7, current_date())",
            "2",
            2,
        ),
        // A call of the column says nothing about the partition.
        ("dateadd(day, 7, d) >= current_date()", "2", 4),
        ("datediff(day, d, current_date()) <= 7", "2", 4),
    ] {
        let sql = format!("select count(*) from t where {filter}");
        let out = match svc.execute(&token, &sql) {
            Ok(out) => out,
            Err(e) => panic!("{sql}: {}", e.error),
        };
        assert_eq!(column(&svc, &token, &sql), [rows], "{filter}");
        assert_eq!(out.scan.unwrap().partitions_scanned, scanned, "{filter}");
    }
}

/// The same for a day after a time that the clock skips a day later: the wall
/// clock of the constant is an hour earlier than that of the row before it.
#[test]
fn a_filter_across_a_clock_change_skips_partitions() {
    let (svc, token) = session();
    for sql in [
        "alter session set timezone = 'America/Los_Angeles'",
        "create database d",
        "create table t (s timestamp_ltz)",
        "insert into t values ('2024-03-09 02:30:00')",
        "insert into t values ('2024-03-10 01:29:59')",
        "insert into t values ('2024-03-10 01:30:00')",
        "insert into t values ('2024-03-10 03:00:00')",
    ] {
        column(&svc, &token, sql);
    }
    let day_later = "dateadd(day, 1, '2024-03-09 02:30:00'::timestamp_ltz)";
    for (filter, count) in [(">=", 2), ("<", 2), ("=", 1)] {
        let sql = format!("select count(*) from t where s {filter} {day_later}");
        let out = svc.execute(&token, &sql).ok().unwrap();
        assert_eq!(out.scan.unwrap().partitions_scanned, count, "{filter}");
        assert_eq!(column(&svc, &token, &sql), [count.to_string()], "{filter}");
    }
}

/// Intervals over columns, in each kind of statement.
#[test]
fn intervals_over_columns() {
    let (svc, token) = session();
    for sql in [
        "alter session set timezone = 'UTC'",
        "create database d",
        "create table t (d date, s timestamp_ntz)",
        "insert into t values ('2024-01-31', '2024-01-31 10:00:00')",
        "insert into t values ('2024-03-10', '2024-03-10 10:00:00')",
        "insert into t select null, null",
    ] {
        column(&svc, &token, sql);
    }
    for (expr, rows) in [
        ("d + interval '1 month'", ["-", "2024-02-29", "2024-04-10"]),
        (
            "d - interval '1 day, 1 hour'",
            ["-", "2024-01-29 23:00:00.000", "2024-03-08 23:00:00.000"],
        ),
        (
            "s + interval '1' day - interval '30 minutes'",
            ["-", "2024-02-01 09:30:00.000", "2024-03-11 09:30:00.000"],
        ),
    ] {
        let sql = format!("select ({expr})::varchar from t order by d nulls first");
        assert_eq!(column(&svc, &token, &sql), rows, "{expr}");
    }
    for (filter, count) in [
        ("d >= current_date() - interval '7 days'", 1),
        (
            "s >= current_timestamp()::timestamp_ntz - interval '1 day, 1 hour'",
            1,
        ),
        (
            "d between current_date() - interval '40 days' and current_date()",
            2,
        ),
        ("d < current_date() - interval '1' month", 1),
    ] {
        let sql = format!("select count(*)::varchar from t where {filter}");
        let out = svc.execute(&token, &sql).ok().unwrap();
        assert_eq!(out.scan.unwrap().partitions_scanned, count, "{filter}");
        assert_eq!(column(&svc, &token, &sql), [count.to_string()], "{filter}");
    }
    for sql in [
        "insert into t values (current_date() + interval '1 day', null)",
        "update t set s = d + interval '2 hours' where d = '2024-03-11'",
        "delete from t where d < current_date() - interval '30 days'",
    ] {
        column(&svc, &token, sql);
    }
    let left = column(
        &svc,
        &token,
        "select s::varchar from t order by d nulls first",
    );
    assert_eq!(
        left,
        ["-", "2024-03-10 10:00:00.000", "2024-03-11 02:00:00.000"]
    );
    // A window's frame has intervals of the engine.
    let frame = "select count(*) over (order by s range between interval '1 day' preceding and \
                 current row)::varchar from t where s is not null order by s";
    assert_eq!(column(&svc, &token, frame), ["1", "2"]);
    let frame = "select count(*) over (order by s range between interval '1' day preceding and \
                 current row)::varchar from t where s is not null order by s";
    assert_eq!(column(&svc, &token, frame), ["1", "2"]);
    let out = svc
        .execute(&token, "select d + interval '1 day' from t")
        .ok();
    assert_eq!(out.unwrap().columns[0].name, "D + INTERVAL '1 DAY'");
}

/// A value takes a limited number of parts, in one text or in several, instead of
/// a statement that runs for minutes or ends the process.
#[test]
fn long_intervals() {
    let (svc, token) = session();
    let sum = |parts: usize| {
        let text = vec!["1 day"; parts].join(", ");
        svc.execute(
            &token,
            &format!("select ('2024-01-01'::date + interval '{text}')::varchar"),
        )
    };
    assert_eq!(
        sum(100).ok().unwrap().rows,
        [[Value::Text("2024-04-10".into())]]
    );
    for parts in [101, 100_000] {
        assert_eq!(sum(parts).err().unwrap().error.code, "SNOWMOCK-0001");
    }
    let chain = |sums: usize| {
        let sums = " + interval '1 day'".repeat(sums);
        svc.execute(
            &token,
            &format!("select ('2024-01-01'::date{sums})::varchar"),
        )
    };
    assert_eq!(
        chain(100).ok().unwrap().rows,
        [[Value::Text("2024-04-10".into())]]
    );
    assert_eq!(chain(900).err().unwrap().error.code, "SNOWMOCK-0001");
    // Nor do casts between them start again.
    let text = vec!["1 day"; 60].join(", ");
    let sql = format!(
        "select (('2024-01-01'::date + interval '{text}')::date + interval '{text}')::date"
    );
    let error = svc.execute(&token, &sql).err().unwrap().error;
    assert_eq!(error.code, "SNOWMOCK-0001");
}

/// Where an interval isn't supported it fails, and doesn't lose the time of day.
#[test]
fn an_interval_elsewhere_is_refused() {
    let (svc, token) = session();
    for expr in [
        "'2024-01-01'::date + case when true then interval '1' hour end",
        "'2024-01-01'::date + (-interval '1 hour')",
        "'2024-01-01'::date + coalesce(null, interval '1 hour')",
        "'2024-01-01'::date + interval 1 hour",
        "interval '1' day",
        "interval '1' day is null",
        "'2024-01-01'::date + '1 hour'::interval",
        "'2024-01-01'::date + cast('1 hour' as interval)",
    ] {
        let error = svc.execute(&token, &format!("select {expr}")).err();
        let error = error.unwrap_or_else(|| panic!("{expr} works")).error;
        assert_eq!(error.code, "SNOWMOCK-0001", "{expr}: {error}");
    }
}

/// A minus in front doesn't repair a text that is no interval.
#[test]
fn a_negated_interval_is_checked() {
    let (svc, token) = session();
    for text in ["--1", "-+1", "", "x"] {
        let sql = format!("select '2024-01-01'::date + (-interval '{text}' hour)");
        let error = svc.execute(&token, &sql).err().unwrap().error;
        assert_eq!(error.code, "260018", "{text}");
        assert!(error.message.contains(&format!("'{text}'")), "{error}");
    }
    let sql = "select ('2024-01-01'::date + (-interval '-1' hour))::varchar";
    assert_eq!(column(&svc, &token, sql), ["2024-01-01 01:00:00.000"]);
}

/// The calendar functions over columns, where the values differ by row.
#[test]
fn calendar_over_columns() {
    let (svc, token) = session();
    for sql in [
        "alter session set timezone = 'America/Los_Angeles'",
        "alter session set week_start = 1",
        "create database d",
        "create table t (id int, d date, n int, day varchar, zone varchar)",
        "insert into t values (1, '2024-01-31', 1, 'mo', 'UTC'), (2, '2024-02-29', -12, 'su', \
         'Asia/Tokyo'), (3, null, null, null, null)",
    ] {
        column(&svc, &token, sql);
    }
    let check = |call: &str, want: [&str; 3]| {
        let sql = format!("select ({call})::varchar from t order by id");
        assert_eq!(column(&svc, &token, &sql), want, "{call}");
    };
    check("add_months(d, n)", ["2024-02-29", "2023-02-28", "-"]);
    check("next_day(d, day)", ["2024-02-05", "2024-03-03", "-"]);
    check("previous_day(d, day)", ["2024-01-29", "2024-02-25", "-"]);
    check("dayname(d)", ["Wed", "Thu", "-"]);
    check("monthname(d)", ["Jan", "Feb", "-"]);
    check("last_day(d, 'week')", ["2024-02-04", "2024-03-03", "-"]);
    check(
        "months_between(d, '2024-01-15'::date)",
        ["0.516129", "1.451613", "-"],
    );
    check(
        "date_from_parts(2024, id, n)",
        ["2024-01-01", "2024-01-19", "-"],
    );
    check("time_from_parts(id, n, 0)", ["01:01:00", "01:48:00", "-"]);
    check(
        "timestamp_tz_from_parts(2024, 1, id, 0, 0, 0, 0, zone)",
        [
            "2024-01-01 00:00:00.000 Z",
            "2024-01-02 00:00:00.000 +0900",
            "-",
        ],
    );
    // The type of a name of a NULL day.
    let out = svc.execute(&token, "select dayname(null)").ok().unwrap();
    assert_eq!(out.columns[0].ty.to_string(), "VARCHAR(3)");
}

/// The NULL of a call over an untyped NULL goes beside a value of any type, and
/// a column is no part of `LAST_DAY`.
#[test]
fn calendar_null_and_columns() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table t (d date, week varchar)",
        "insert into t values ('2024-02-10', 'year')",
    ] {
        column(&svc, &token, sql);
    }
    for call in [
        "add_months(null, 1)",
        "last_day(null)",
        "next_day(null, 'mo')",
    ] {
        let sql = format!("select coalesce({call}, '2024-01-01'::date)::varchar");
        assert_eq!(column(&svc, &token, &sql), ["2024-01-01"], "{call}");
    }
    // A column is read as the name of a part, not for its value (recorded
    // 2026-12-28, #735).
    let sql = "select last_day(d, t.week)::varchar from t";
    assert_eq!(column(&svc, &token, sql), ["2024-02-11"]);
}

/// The weeks of `TIME_SLICE` start as `WEEK_START` says (recorded).
#[test]
fn time_slice_weeks() {
    let (svc, token) = session();
    for (week_start, one, two) in [
        (7, "2024-05-12", "2024-05-05"),
        (1, "2024-05-13", "2024-05-06"),
    ] {
        column(
            &svc,
            &token,
            &format!("alter session set week_start = {week_start}"),
        );
        for (length, want) in [(1, one), (2, two)] {
            let sql = format!("select time_slice('2024-05-17'::date, {length}, 'week')::varchar");
            assert_eq!(column(&svc, &token, &sql), [want], "{sql}");
        }
    }
}

/// A date past 9999 goes through a `VALUES` list into a `DATE` column.
#[test]
fn a_far_date_in_values() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table t (d date)",
        // Snowflake refuses `DATE_FROM_PARTS` in the list (recorded 2026-12-31).
        "insert into t (d) values (dateadd(year, 10319, '2026-01-01'::date)), ('2024-01-01')",
    ] {
        column(&svc, &token, sql);
    }
    let sql = "select d::varchar from t order by d";
    assert_eq!(column(&svc, &token, sql), ["2024-01-01", "12345-01-01"]);
}

/// A difference of two columns compared with an `INTERVAL`, as a filter.
#[test]
fn differences_compared_with_an_interval() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table t (id int, a timestamp_ntz, b timestamp_ntz)",
        "insert into t values (1, '2024-03-01 10:00:00', '2024-02-28 10:00:00'), \
         (2, '2024-02-28 11:00:00', '2024-02-28 10:00:00'), (3, null, '2024-02-28 10:00:00')",
    ] {
        column(&svc, &token, sql);
    }
    for (filter, want) in [
        ("a - b > interval '47' hour", vec!["1"]),
        ("a - b > interval '48' hour", vec![]),
        ("a - b <= interval '1' hour", vec!["2"]),
        ("interval '1' day < a - b", vec!["1"]),
        (
            "a - b between interval '1' hour and interval '1' day",
            vec!["2"],
        ),
        (
            "a - b not between interval '1' hour and interval '1' day",
            vec!["1"],
        ),
    ] {
        let sql = format!("select id::varchar from t where {filter} order by id");
        assert_eq!(column(&svc, &token, &sql), want, "{filter}");
    }
}

/// What the comparison doesn't take: a sum of differences, which could wrap, and
/// a value that changes each time it is read.
#[test]
fn differences_that_are_not_compared() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create sequence s",
        "create table t (a timestamp_ntz)",
    ] {
        column(&svc, &token, sql);
    }
    for sql in [
        "select sum(a - a) > interval '0' day from t",
        "select d > interval '1' day from (select a - a d from t)",
        "select dateadd(day, s.nextval, a) - a between interval '1' day and interval '2' day from t",
    ] {
        let error = svc.execute(&token, sql).err().unwrap().error;
        assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {error}");
    }
}

/// A `RANGE` window of days and times over timestamps that the engine's own
/// can't hold (recorded 2026-12-28, #1193).
#[test]
fn a_range_of_days_over_far_timestamps() {
    let (svc, token) = session();
    column(&svc, &token, "create database d");
    column(&svc, &token, "use schema d.public");
    column(&svc, &token, "create table far (ts timestamp_ntz)");
    column(
        &svc,
        &token,
        "insert into far values ('2500-01-01 00:00:00'), ('2500-01-01 12:00:00'), \
         ('2500-01-02 00:00:00'), ('2500-01-04 00:00:00'), ('1500-01-01'), (null), \
         ('9999-12-31 23:00:00')",
    );
    for (frame, order, expected) in [
        (
            "interval '1 day' preceding and current row",
            "",
            ["1", "1", "2", "3", "1", "1", "1"],
        ),
        (
            "current row and interval '1 day' following",
            "",
            ["1", "3", "2", "1", "1", "1", "1"],
        ),
        (
            "interval '2 days' preceding and current row",
            "desc",
            ["1", "3", "2", "2", "1", "1", "1"],
        ),
    ] {
        let sql = format!(
            "select c from (select ts, count(*) over (order by ts {order} range between \
             {frame})::varchar as c from far) order by ts nulls last"
        );
        assert_eq!(column(&svc, &token, &sql), expected, "{frame}");
    }
    // Also with an open end, and for `TIMESTAMP_LTZ`.
    for ty in ["ts", "ts::timestamp_ltz"] {
        let sql = format!(
            "select c from (select ts, count(*) over (order by {ty} range between unbounded \
             preceding and interval '12 hours' following)::varchar as c from far) \
             order by ts nulls last"
        );
        assert_eq!(
            column(&svc, &token, &sql),
            ["1", "3", "4", "4", "5", "6", "7"],
            "{ty}"
        );
    }
    // Beside a window of months over the same key, both count as that one must.
    column(&svc, &token, "create table near (ts timestamp_ntz)");
    column(
        &svc,
        &token,
        "insert into near values ('2024-01-01'), ('2024-01-02'), ('2024-02-01')",
    );
    let both = "select (count(*) over (order by ts range between interval '1 day' preceding and \
                current row) * 10 + count(*) over (order by ts range between interval '1 month' \
                preceding and current row))::varchar from near order by ts";
    assert_eq!(column(&svc, &token, both), ["11", "22", "13"]);
    let months = svc.execute(
        &token,
        "select count(*) over (order by ts range between interval '1 month' preceding and \
         current row) from far",
    );
    assert_eq!(months.err().unwrap().error.code, "SNOWMOCK-0001");
}

/// Windows over one timestamp with and without a `RANGE` of intervals, side by side
/// (recorded 2026-12-28, #1283).
#[test]
fn windows_over_one_timestamp_with_and_without_intervals() {
    let (svc, token) = session();
    column(&svc, &token, "create database d");
    column(&svc, &token, "use schema d.public");
    for year in ["2024", "2500"] {
        column(&svc, &token, "create or replace table t (ts timestamp_ntz)");
        column(
            &svc,
            &token,
            &format!(
                "insert into t values ('{year}-01-01'), ('{year}-01-01 12:00'), ('{year}-01-02'), \
                 ('{year}-01-04'), ('{year}-01-04'), (null)"
            ),
        );
        let day = "range between interval '1 day' preceding and current row";
        let sql = format!(
            "select a || b || c || d || e || f || g || h || r || k from (select ts, \
             count(*) over (order by ts {day}) a, count(*) over (order by ts) b, \
             count(*) over (order by ts::timestamp_ltz {day}) c, \
             count(*) over (order by ts::timestamp_ltz) d, \
             count(*) over (order by ts::timestamp_tz {day}) e, \
             count(*) over (order by ts::timestamp_tz) f, \
             count(*) over (order by ts::date {day}) g, count(*) over (order by ts::date) h, \
             count(*) over (order by ts rows between 1 preceding and current row) r, \
             rank() over (order by ts) k from t) order by ts nulls last"
        );
        assert_eq!(
            column(&svc, &token, &sql),
            [
                "1111112211",
                "2222222222",
                "3333333323",
                "2525252524",
                "2525252524",
                "1616161626"
            ],
            "{year}"
        );
    }
}

/// An offset below zero is refused when the statement is compiled (recorded 2026-12-28,
/// #1283), also over no rows.
#[test]
fn a_negative_interval_offset() {
    let (svc, token) = session();
    column(&svc, &token, "create database d");
    column(&svc, &token, "use schema d.public");
    column(&svc, &token, "create table t (ts timestamp_ntz)");
    let failed = |sql: &str| svc.execute(&token, sql).err().map(|e| e.error);
    let error = failed(
        "SELECT COUNT(*) OVER (ORDER BY ts RANGE BETWEEN INTERVAL '-1 day' PRECEDING AND \
         CURRENT ROW) FROM t",
    )
    .unwrap();
    assert_eq!(
        (error.code.as_str(), error.sqlstate.as_str()),
        ("010055", "42601")
    );
    assert_eq!(
        error.message,
        "SQL compilation error: error line 1 at position 48\nInvalid interval frame: \
         'INTERVAL '-1 day' PRECEDING' has an invalid interval frame range."
    );
    column(
        &svc,
        &token,
        "insert into t values ('2024-01-01'), ('2500-01-01')",
    );
    for key in ["ts", "ts::timestamp_ltz", "ts::timestamp_tz", "ts::date"] {
        for frame in [
            "range between interval '-1 day' preceding and current row",
            "range between current row and interval '-1 day' following",
            "range between unbounded preceding and interval '-1 hour' preceding",
            "range between interval '-1 month' preceding and current row",
        ] {
            for order in ["", "desc"] {
                let sql = format!("select count(*) over (order by {key} {order} {frame}) from t");
                assert_eq!(failed(&sql).unwrap().code, "010055", "{sql}");
            }
        }
    }
    // A view's query is compiled when it is read, so it fails then (Snowflake
    // refuses `CREATE VIEW`).
    column(
        &svc,
        &token,
        "create view v as select count(*) over (order by ts range between interval '-1 day' \
         preceding and current row) c from t",
    );
    let read = failed("select * from v").unwrap();
    assert_eq!(read.code, "002037");
    assert!(
        read.message.contains("Invalid interval frame"),
        "{}",
        read.message
    );
    // A sum that isn't below zero is taken.
    for offset in ["0 day", "-0 day", "-1 day, 48 hours", "1 month, -1 day"] {
        let sql = format!(
            "select count(*) over (order by ts range between interval '{offset}' preceding and \
             current row) from t"
        );
        assert!(
            failed(&sql).is_none_or(|e| e.code == "SNOWMOCK-0001"),
            "{sql}"
        );
    }
}

/// Spellings and frames that a review found the engine panics on, or that were
/// refused though they are not below zero (#1283).
#[test]
fn frames_that_the_engine_can_not_compute() {
    let (svc, token) = session();
    column(&svc, &token, "create database d");
    column(&svc, &token, "use schema d.public");
    column(&svc, &token, "create table t (d date, n timestamp_ntz)");
    column(
        &svc,
        &token,
        "insert into t select dateadd(day, seq4(), '2024-01-01'::date), \
         dateadd(day, seq4(), '2024-01-01'::timestamp) from table(generator(rowcount => 800))",
    );
    let count = |key: &str, frame: &str| {
        let sql = format!(
            "select max(c)::varchar from (select count(*) over (order by {key} range between \
             {frame}) c from t)"
        );
        svc.execute(&token, &sql)
            .map(|out| format!("{:?}", out.rows[0][0]))
            .map_err(|e| e.error.code)
    };
    for key in ["d", "n", "n::timestamp_ltz", "n::timestamp_tz"] {
        for offset in [
            "interval '1 hour -2 days'",
            "interval '1 month -1 year'",
            "interval '1 month -30 days'",
            "interval '-1 century'",
            "interval '-1 c'",
            "(interval '-1 day')",
        ] {
            let done = count(key, &format!("{offset} preceding and current row"));
            assert!(
                matches!(&done, Err(code) if code == "010055" || code == "SNOWMOCK-0001"),
                "{key} {offset}: {done:?}"
            );
        }
        for frame in [
            "interval '1 month' preceding and interval '30 days' preceding",
            "interval '30 days' following and interval '1 month' following",
        ] {
            assert_eq!(
                count(key, frame),
                Err("SNOWMOCK-0001".into()),
                "{key} {frame}"
            );
        }
        // A sum above zero, however it is spelled.
        for offset in ["interval '-1 hour 2 days'", "interval '-1 day 48 hours'"] {
            let done = count(key, &format!("{offset} preceding and current row"));
            assert!(done.is_ok(), "{key} {offset}: {done:?}");
        }
    }
    column(
        &svc,
        &token,
        "create function f() returns int as $$ select max(c) from (select count(*) over (order by \
         n range between interval '-1 day' preceding and current row) c from d.public.t) $$",
    );
    let error = svc.execute(&token, "select f()").err().unwrap().error;
    assert_ne!(error.code, "000013", "{}", error.message);
}

/// Two offsets of months to one side are compared with each other, so that the
/// months that both have count alike (#1283).
#[test]
fn frames_of_months_whose_start_is_never_behind_their_end() {
    let (svc, token) = session();
    column(&svc, &token, "create database d");
    column(&svc, &token, "use schema d.public");
    column(&svc, &token, "create table t (d date)");
    column(
        &svc,
        &token,
        "insert into t select dateadd(day, seq4(), '2023-01-01'::date) from \
         table(generator(rowcount => 800))",
    );
    for frame in [
        "interval '13 months' preceding and interval '12 months' preceding",
        "interval '1 year' preceding and interval '11 months' preceding",
        "interval '1 month 1 day' preceding and interval '1 month' preceding",
        "interval '12 months' preceding and interval '365 days' preceding",
        "interval '2 months' preceding and interval '59 days' preceding",
        "interval '11 months' following and interval '12 months' following",
        "interval '365 days' following and interval '1 year' following",
        "interval '1 year -365 days' preceding and current row",
    ] {
        let sql = format!("select count(*) over (order by d range between {frame}) from t");
        let done = svc.execute(&token, &sql);
        assert!(done.is_ok(), "{frame}: {:?}", done.err().map(|e| e.error));
    }
}

/// snowmock has no interval type yet, so a difference of two timestamps is read as
/// nothing else, where it used to be the engine's text or its nanoseconds (#1281).
#[test]
fn a_difference_of_timestamps_is_read_as_nothing_else() {
    let (svc, token) = session();
    column(&svc, &token, "create database d");
    column(&svc, &token, "use schema d.public");
    column(
        &svc,
        &token,
        "create table t (a timestamp_ntz, b timestamp_ntz, s string)",
    );
    column(
        &svc,
        &token,
        "insert into t (a, b) values ('2024-01-02', '2024-01-01')",
    );
    for sql in [
        "select (a - b)::varchar from t",
        "select cast(a - b as string) from t",
        "select try_cast(a - b as string) from t",
        "select (a - b)::number from t",
        "select to_varchar(a - b) from t",
        "select to_char(a - b) from t",
        "select (a - b) || 'x' from t",
        "select concat(a - b, 'x') from t",
        "select length(a - b) from t",
        "select hex_encode(a - b) from t",
        "select listagg(a - b) from t",
        "select max(a - b)::varchar from t",
        "select coalesce(a - b, a - b)::varchar from t",
        "select x::varchar from (select a - b as x from t)",
        "select (a::timestamp_ltz - b::timestamp_ltz)::varchar from t",
        "insert into t (s) select a - b from t",
        "update t set s = a - b",
        "select ('2024-01-02'::timestamp - '2024-01-01'::timestamp)::varchar",
    ] {
        let error = svc.execute(&token, sql).err().map(|e| e.error);
        assert_eq!(
            error.map(|e| e.code),
            Some("SNOWMOCK-0001".to_string()),
            "{sql}"
        );
    }
    // Two differences can still be compared, and date arithmetic is as it was.
    assert_eq!(
        column(
            &svc,
            &token,
            "select ((a - b) = (a - b))::varchar from t where a is not null"
        ),
        ["true"]
    );
    assert_eq!(
        column(
            &svc,
            &token,
            "select ('2024-01-03'::date - '2024-01-01'::date)::varchar"
        ),
        ["2"]
    );
}

/// What only compares, orders or counts a difference of two timestamps, or gives it
/// back to what does, works as before (#1281).
#[test]
fn a_difference_of_timestamps_still_orders_and_counts() {
    let (svc, token) = session();
    column(&svc, &token, "create database d");
    column(&svc, &token, "use schema d.public");
    column(
        &svc,
        &token,
        "create table t (a timestamp_ntz, b timestamp_ntz, n int)",
    );
    column(
        &svc,
        &token,
        "insert into t values ('2024-01-02', '2024-01-01', 1), ('2024-01-04', '2024-01-01', 2)",
    );
    for (sql, expected) in [
        ("select max_by(n, a - b)::varchar from t", "2"),
        ("select min_by(n, a - b)::varchar from t", "1"),
        (
            "select listagg(n) within group (order by a - b desc) from t",
            "21",
        ),
        ("select count(distinct a - b, n)::varchar from t", "2"),
        (
            "select count(*)::varchar from t where (a - b, n) in (select a - b, n from t)",
            "2",
        ),
        ("select approx_count_distinct(a - b)::varchar from t", "2"),
        (
            "select max(c)::varchar from (select conditional_change_event(a - b) over (order by n) c from t)",
            "1",
        ),
        ("select nvl2(a - b, 'y', 'n') from t where n = 1", "y"),
        (
            "select (nullif(a - b, a - b) is null)::varchar from t where n = 1",
            "true",
        ),
        (
            "select (greatest(a - b, a - b) = (a - b))::varchar from t where n = 1",
            "true",
        ),
        (
            "select (least(a - b, a - b) = (a - b))::varchar from t where n = 1",
            "true",
        ),
        (
            "select (ifnull(a - b, a - b) = (a - b))::varchar from t where n = 1",
            "true",
        ),
        (
            "select max(c)::varchar from (select coalesce(lag(a - b) over (order by n), a - b) = (a - b) c from t)",
            "true",
        ),
        ("select (any_value(a - b) is null)::varchar from t", "false"),
        ("select (mode(a - b) is null)::varchar from t", "false"),
        (
            "select max(c)::varchar from (select nth_value(a - b, 1) over (order by n) = (a - b) c from t)",
            "true",
        ),
        ("select ('2024-01-03'::date - 1)::varchar", "2024-01-02"),
    ] {
        assert_eq!(column(&svc, &token, sql), [expected], "{sql}");
    }
}
