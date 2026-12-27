//! `CONVERT_TIMEZONE` and the conversions from a `TIMESTAMP_TZ`, which it gives, as
//! Snowflake answered them on 2026-12-26 in `America/Los_Angeles`.
//!
//! A line of `convert_timezone.txt` is `<call> => <answer>`: the value as text (`-`
//! for NULL) and its type, or `ERR <code> <SQLSTATE> <message>`. The place of an error
//! isn't compared, nor how a value is stored or the arguments in a message about their
//! number. Where snowmock answers something else, `snowmock: ` and its answer are on
//! the next line. `SNOWMOCK_RECORDED=print` prints every difference instead of failing.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};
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
    rows(
        &svc,
        &token,
        "alter session set timezone = 'America/Los_Angeles'",
    );
    (svc, token)
}

/// The first column of `sql`'s rows as text, `-` for NULL.
fn rows(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => panic!("{sql}: {}", e.error),
    };
    let text = |row: &Vec<Value>| match &row[0] {
        Value::Null => "-".to_string(),
        Value::Text(text) => text.clone(),
        value => format!("{value:?}"),
    };
    out.rows.iter().map(text).collect()
}

/// The part of an answer that is compared.
fn compared(answer: &str) -> String {
    let mut text = answer.to_string();
    if !text.starts_with("ERR ") {
        if text.ends_with(']') {
            text.truncate(text.rfind('[').unwrap());
        }
        return text;
    }
    if text.starts_with("ERR SNOWMOCK-") {
        text.truncate("ERR SNOWMOCK-0001".len());
    }
    if let Some(at) = text.find("error line ") {
        let end = text[at..].find("\\n").unwrap_or(text.len() - at);
        text.replace_range(at..at + end, "error line");
    }
    if let Some(at) = text.find("[CONVERT_TIMEZONE(")
        && let Some(end) = text.rfind(")]")
    {
        text.replace_range(at..=end, "[CONVERT_TIMEZONE");
    }
    text
}

fn answer(svc: &Service, token: &str, call: &str) -> String {
    let error = |e: &SfError| {
        let code = e.code.trim_start_matches('0');
        format!("ERR {code} {} {}", e.sqlstate, e.message).replace('\n', "\\n")
    };
    let ty = match svc.execute(token, &format!("select {call} r")) {
        Ok(out) => out.columns[0].ty,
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

#[test]
fn answers_as_recorded() {
    let (svc, token) = session();
    let mut wrong = String::new();
    let mut lines = include_str!("../convert_timezone.txt").lines().peekable();
    while let Some(line) = lines.next() {
        let (call, recorded) = line.split_once(" => ").unwrap();
        // `VARCHAR` was asked for without its length.
        let recorded = compared(&recorded.replace(" VARCHAR[LOB]", " VARCHAR(134217728)"));
        let differs = lines.next_if(|l| l.starts_with("snowmock: "));
        let expected = differs.map_or(recorded.clone(), |l| compared(&l["snowmock: ".len()..]));
        let full = answer(&svc, &token, call);
        let got = compared(&full);
        if got != expected || (differs.is_some() && got == recorded) {
            writeln!(wrong, "{line}\nsnowmock: {full}").unwrap();
        }
    }
    if std::env::var("SNOWMOCK_RECORDED").is_ok_and(|v| v == "print") {
        println!("{wrong}");
        return;
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn over_tables() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table t (id int, zone varchar, n timestamp_ntz, l timestamp_ltz)",
        "insert into t values (1, 'Asia/Tokyo', '2024-01-01 10:00:00', '2024-01-01 10:00:00')",
        "insert into t values (2, 'UTC', '2024-07-01 10:00:00', '2024-07-01 10:00:00')",
        "insert into t values (3, null, '2024-07-02 10:00:00', null), (4, 'no', null, null)",
    ] {
        rows(&svc, &token, sql);
    }
    // The values of a query inside another keep their type.
    let v = "(select id, convert_timezone('UTC', l) z, convert_timezone(zone, 'UTC', n) u from t)";
    let column = |expr: &str, from: &str| {
        rows(
            &svc,
            &token,
            &format!("select ({expr})::varchar from {from} order by id"),
        )
    };
    // A zone of a row, which doesn't count where the timestamp is NULL.
    let utc = [
        "2024-01-01 01:00:00.000",
        "2024-07-01 10:00:00.000",
        "-",
        "-",
    ];
    assert_eq!(column("convert_timezone(zone, 'UTC', n)", "t"), utc);
    assert_eq!(column("u", v), utc);
    let utc = [
        "2024-01-01 18:00:00.000 Z",
        "2024-07-01 17:00:00.000 Z",
        "-",
        "-",
    ];
    assert_eq!(column("convert_timezone('UTC', l)", "t"), utc);
    assert_eq!(column("z", v), utc);
    let utc = [
        "2024-01-01 18:00:00.000",
        "2024-07-01 17:00:00.000",
        "-",
        "-",
    ];
    assert_eq!(column("to_timestamp_ntz(z)", v), utc);
    assert_eq!(column("z::date", v), ["2024-01-01", "2024-07-01", "-", "-"]);
    let view = format!("create view w as select id, z, z::timestamp_ntz n from {v}");
    rows(&svc, &token, &view);
    let utc = [
        "2024-01-01 18:00:00.000 Z",
        "2024-07-01 17:00:00.000 Z",
        "-",
        "-",
    ];
    assert_eq!(column("z", "w"), utc);
    let table = "create table s as select id, to_timestamp_ntz(z) n from w";
    rows(&svc, &token, table);
    assert_eq!(column("n", "s"), column("n", "w"));
    assert_eq!(column("n", "s")[0], "2024-01-01 18:00:00.000");
    // As dbt writes a snapshot's time. The test's clock is at 1970.
    for sql in [
        "select to_timestamp_ntz(convert_timezone('UTC', current_timestamp()))::varchar",
        "select convert_timezone('UTC', current_timestamp())::timestamp_ntz::varchar",
        "select convert_timezone('UTC', current_timestamp()::timestamp_ntz)::timestamp_ntz::varchar",
    ] {
        assert_eq!(
            rows(&svc, &token, sql),
            ["1970-01-01 00:00:00.000"],
            "{sql}"
        );
    }
    let insert = "insert into t (id, n) select 5, convert_timezone('UTC', l)::timestamp_ntz \
                  from t where id = 1";
    rows(&svc, &token, insert);
    let update = "update t set n = convert_timezone('UTC', 'Asia/Tokyo', n) where id = 5";
    rows(&svc, &token, update);
    let changed = rows(&svc, &token, "select n::varchar from t where id = 5");
    assert_eq!(changed, ["2024-01-02 03:00:00.000"]);
}

/// A call with constants is one, so partitions are skipped with it.
#[test]
fn a_constant_call_skips_partitions() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table t (n timestamp_ntz)",
        "insert into t values ('2024-01-01 10:00:00')",
        "insert into t values ('2024-07-01 10:00:00')",
    ] {
        rows(&svc, &token, sql);
    }
    for value in [
        "convert_timezone('UTC', 'Asia/Tokyo', '2024-06-01 10:00:00'::timestamp_ntz)",
        "to_timestamp_ntz(convert_timezone('UTC', '2024-06-01 10:00:00'::timestamp_ltz))",
    ] {
        let sql = format!("select n::varchar from t where n > {value}");
        let out = svc.execute(&token, &sql).ok().unwrap();
        assert_eq!(out.scan.unwrap().partitions_scanned, 1, "{value}");
        assert_eq!(rows(&svc, &token, &sql), ["2024-07-01 10:00:00.000"]);
    }
}

/// `TIMESTAMP_TZ_OUTPUT_FORMAT` says how the text looks, as for other types.
#[test]
fn text_follows_the_output_format() {
    let (svc, token) = session();
    let format = "alter session set timestamp_tz_output_format = 'YYYY/MM/DD HH24:MI TZH:TZM'";
    rows(&svc, &token, format);
    let sql =
        "select convert_timezone('Asia/Tokyo', '2024-01-01 14:00:00'::timestamp_ltz)::varchar";
    assert_eq!(rows(&svc, &token, sql), ["2024/01/02 07:00 +09:00"]);
}

/// A cell of a `VALUES` list is no text on its way to the column: no format and no
/// lost digits change it, and a column refuses it as it does in other statements.
#[test]
fn cells_of_a_values_list() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table t (n timestamp_ntz, l timestamp_ltz, d date, tm time, s varchar)",
        "alter session set timestamp_tz_output_format = 'YYYY TZH:TZM'",
        "alter session set date_input_format = 'DD/MM/YYYY'",
    ] {
        rows(&svc, &token, sql);
    }
    let value = "'2024-01-02 23:04:05.123456789 -0530'::timestamp_tz";
    for column in ["n", "l"] {
        for value in [
            value,
            "null::timestamp_tz",
            "convert_timezone('UTC', current_timestamp())",
        ] {
            for source in [format!("values ({value})"), format!("select {value}")] {
                let sql = format!("insert into t ({column}) {source}");
                let error = svc.execute(&token, &sql).err().unwrap().error;
                assert_eq!(error.code, "002023", "{sql}: {error}");
            }
        }
    }
    let sql = format!("insert into t (d, tm, s) values ({value}, {value}, {value})");
    rows(&svc, &token, &sql);
    let sql = "select to_char(d, 'YYYY-MM-DD') || ' ' || to_char(tm, 'HH24:MI:SS.FF9') || ' ' || s \
               from t";
    assert_eq!(
        rows(&svc, &token, sql),
        ["2024-01-02 23:04:05.123456789 2024 -05:30"]
    );
}

/// Two offsets of one instant are one value wherever it is compared (recorded,
/// #575).
#[test]
fn a_timestamp_tz_is_compared_by_its_instant() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create view v as select column1 id, column2::timestamp_tz t, '2020-01-01'::date d \
         from values (1, '2020-01-01 10:00:00 +0000'), (2, '2020-01-01 02:00:00 -0800'), \
         (3, '2020-01-01 09:00:00 +0000'), (4, '2020-01-01 11:00:00 +0100'), (5, null)",
    ] {
        rows(&svc, &token, sql);
    }
    let listed = |sql: &str| rows(&svc, &token, sql).join(",");
    let ids = |rest: &str| listed(&format!("select id::varchar from v {rest}"));
    for (rest, expected) in [
        ("order by t, id", "3,1,2,4,5"),
        (
            "where t in (select '2020-01-01 10:00:00 +0000'::timestamp_tz) order by id",
            "1,2,4",
        ),
        ("where t = '2020-01-01 02:00:00' order by id", "1,2,4"),
        (
            "where t >= d and t < dateadd(day, 1, d) order by id",
            "1,2,3,4",
        ),
        (
            "qualify count(*) over (partition by t) = 3 order by id",
            "1,2,4",
        ),
        ("qualify rank() over (order by t) = 2 order by id", "1,2,4"),
    ] {
        assert_eq!(ids(rest), expected, "{rest}");
    }
    for (sql, expected) in [
        (
            "select a.id || '-' || b.id from v a join v b on a.t = b.t and a.id < b.id order by 1",
            "1-2,1-4,2-4",
        ),
        ("select count(distinct t)::varchar from v", "2"),
        (
            "select count(*)::varchar from v group by t order by count(*), t",
            "1,1,3",
        ),
        (
            "select count(*)::varchar from (select distinct t from v)",
            "3",
        ),
        (
            "select coalesce(t::varchar, '-') from (select distinct t from v where id = 3 or id = 5) \
             order by t",
            "2020-01-01 09:00:00.000 Z,-",
        ),
        (
            "select count(*)::varchar from (select '2020-01-01 02:00:00 -0800'::timestamp_tz t \
             union select '2020-01-01 10:00:00 +0000'::timestamp_tz)",
            "1",
        ),
        (
            "select count(*)::varchar from v group by rollup (t) order by count(*)",
            "1,1,3,5",
        ),
        // The smallest offset (this query was recorded 2026-12-26, #221).
        (
            "select coalesce(t::varchar, '-') || ' ' || count(*) || grouping(t) from v \
             group by grouping sets ((t), ()) order by grouping(t), t",
            "2020-01-01 09:00:00.000 Z 10,2020-01-01 02:00:00.000 -0800 30,- 10,- 51",
        ),
        (
            "select t::varchar from v where id <> 2 and id <> 4 group by t order by t",
            "2020-01-01 09:00:00.000 Z,2020-01-01 10:00:00.000 Z,-",
        ),
    ] {
        assert_eq!(listed(sql), expected, "{sql}");
    }
}

/// As dbt's microbatch writes it: a `DATE` column between two `TIMESTAMP_TZ`.
#[test]
fn a_date_column_between_timestamps_with_a_zone_skips_partitions() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table t (d date)",
        "insert into t values ('2020-01-01')",
        "insert into t values ('2020-01-02')",
    ] {
        rows(&svc, &token, sql);
    }
    let window = "d >= '2020-01-02 00:00:00 -0800'::timestamp_tz \
                  and d < '2020-01-03 00:00:00 -0800'::timestamp_tz";
    let sql = format!("select d::varchar from t where {window}");
    let out = svc.execute(&token, &sql).ok().unwrap();
    assert_eq!(out.scan.unwrap().partitions_scanned, 1);
    assert_eq!(rows(&svc, &token, &sql), ["2020-01-02"]);
    rows(&svc, &token, &format!("delete from t where {window}"));
    assert_eq!(
        rows(&svc, &token, "select d::varchar from t"),
        ["2020-01-01"]
    );
}

/// The same in a tuple `IN` and in the aggregates that keep values (recorded).
#[test]
fn a_timestamp_tz_counts_once_by_its_instant() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create view v as select column1 id, column2::timestamp_tz t from values \
         (1, '2020-01-01 10:00:00 +0000'), (2, '2020-01-01 09:00:00 +0000'), \
         (3, '2020-01-01 02:00:00 -0800'), (4, '2020-01-01 09:00:00 +0000'), \
         (5, '2020-01-01 11:00:00 +0100')",
    ] {
        rows(&svc, &token, sql);
    }
    let ids = "select listagg(id, ',') within group (order by id) from v where (t, 1)";
    let one = "(select t, 1 from v where id = 1)";
    for (sql, expected) in [
        (format!("{ids} in {one}"), "1,3,5"),
        (format!("{ids} not in {one}"), "2,4"),
        (
            "select array_size(array_agg(distinct t))::varchar from v".into(),
            "2",
        ),
        (
            "select array_size(array_unique_agg(t))::varchar from v".into(),
            "2",
        ),
        (
            "select array_size(array_agg(distinct t)) || ' ' || count(*) from v".into(),
            "2 5",
        ),
        (
            "select array_size(split(listagg(distinct t, ';'), ';'))::varchar from v".into(),
            "2",
        ),
        (
            "select array_size(split(listagg(distinct t, ';') within group (order by t), ';'))\
             ::varchar from v group by id % 1"
                .into(),
            "2",
        ),
        (
            // Without an order, as the values came.
            "select listagg(distinct t, ';') from v where id < 3".into(),
            "2020-01-01 10:00:00.000 Z;2020-01-01 09:00:00.000 Z",
        ),
        (
            "select listagg(id, ',') within group (order by t, id) from v".into(),
            "2,4,1,3,5",
        ),
        (
            "select listagg(c, ',') within group (order by id) from (select id, \
             conditional_change_event(t) over (order by id) c from v)"
                .into(),
            "0,1,2,3,4",
        ),
    ] {
        assert_eq!(rows(&svc, &token, &sql), [expected], "{sql}");
    }
}
