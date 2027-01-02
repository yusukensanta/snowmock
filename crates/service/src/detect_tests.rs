//! Strings read as dates, times and timestamps in statements (#428). What
//! Snowflake gives was recorded on 2026-12-25 on release 10.44. The texts
//! themselves are tested in `snowmock-exec` (`detect.rs`).

use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let service = Service::new(Arc::new(clock));
    let user = Credentials {
        account: None,
        user: Some("alice".into()),
    };
    let login = service.login(&user, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "alter session set timezone = 'America/Los_Angeles'",
        "create table s (id int, x varchar)",
        "insert into s values (1, '12/25/2026'), (2, '25-Dec-2026'), (3, '1798178400'), \
         (4, ' 2026-12-25T06:07:08+09:00 '), (5, '2026/12/25'), (6, '2026-12-25T06:07:08+0900'), \
         (7, null)",
    ] {
        service.execute(&token, sql).unwrap();
    }
    (service, token)
}

/// The rows of the result of `sql`, sorted.
fn rows((service, token): &(Service, String), sql: &str) -> Result<Vec<String>, SfError> {
    let result = service.execute(token, sql).map_err(|e| e.error)?;
    let shown = |value: &Value| match value {
        Value::Null => "NULL".into(),
        Value::Text(text) => text.clone(),
        Value::Boolean(b) => b.to_string(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        other => format!("{other:?}"),
    };
    let row = |row: &Vec<Value>| row.iter().map(shown).collect::<Vec<_>>().join("|");
    let mut rows: Vec<_> = result.rows.iter().map(row).collect();
    rows.sort_unstable();
    Ok(rows)
}

#[test]
fn constants_are_read_as_recorded() {
    let s = session();
    let mut wrong = Vec::new();
    for (expr, want) in [
        ("'12/25/2026'::date::varchar", "2026-12-25"),
        ("'20261225'::date::varchar", "1970-08-23"),
        ("date '2026-1-5'::varchar", "2026-01-05"),
        ("(date '25-Dec-2026')::varchar", "2026-12-25"),
        (
            "(timestamp '25-Dec-2026')::varchar",
            "2026-12-25 00:00:00.000",
        ),
        ("to_date('1798178400')::varchar", "2026-12-25"),
        (
            "'2026-12-25T06:07:08+09:00'::timestamp_ntz::varchar",
            "2026-12-25 06:07:08.000",
        ),
        ("'2026-12-25 06:07:08 +0900'::date::varchar", "2026-12-25"),
        (
            "'2026-12-25 06:07:08.123456789'::timestamp_ntz(3)::varchar",
            "2026-12-25 06:07:08.123",
        ),
        (
            "'1798178400'::timestamp_ltz::varchar",
            "2026-12-24 22:00:00.000 -0800",
        ),
        (
            "'2026-12-25 06:07:08 +9'::timestamp_ltz::varchar",
            "2026-12-24 13:07:08.000 -0800",
        ),
        (
            "'2026-12-25 06:07:08 +24:00'::timestamp_ltz::varchar",
            "2026-12-23 22:07:08.000 -0800",
        ),
        (
            "'12/25/2026'::timestamp_ltz::varchar",
            "2026-12-25 00:00:00.000 -0800",
        ),
        ("try_cast('6:7' as time)::varchar", "06:07:00"),
        ("'06:07:08 PM'::time::varchar", "18:07:08"),
        (
            "try_cast('2026-12-25T06:07:08+0900' as timestamp_ntz)",
            "NULL",
        ),
        ("try_cast('2026/12/25' as date)", "NULL"),
        ("'2026-12-25'::date = '12/25/2026'", "true"),
        (
            "'2026-12-25 06:00:00'::timestamp_ntz = '1798178400'",
            "true",
        ),
        (
            "'1798178400'::timestamp_ltz = '2026-12-25 06:00:00 Z'::timestamp_ltz",
            "true",
        ),
        ("'25-Dec-2026' in ('2026-12-25'::date)", "true"),
        ("iff('12/25/2026' > '2026-12-24'::date, 'gt', 'le')", "gt"),
        (
            "date_trunc('month', '12/25/2026'::date)::varchar",
            "2026-12-01",
        ),
        ("year('25-Dec-2026'::date)", "2026"),
        (
            "nvl(try_cast('nope' as date), '12/25/2026'::date)::varchar",
            "2026-12-25",
        ),
        (
            "'2026-12-25 06:07:08.9999999999'::timestamp_ntz \
             = '2026-12-25 06:07:08.999999999'::timestamp_ntz",
            "true",
        ),
    ] {
        let got = rows(&s, &format!("select {expr}"));
        if got.as_deref() != Ok(&[want.to_string()]) {
            wrong.push(format!("{expr}: {got:?}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn columns_are_read_like_constants() {
    let s = session();
    for (sql, want) in [
        (
            "select id, try_cast(x as date)::varchar from s",
            &[
                "1|2026-12-25",
                "2|2026-12-25",
                "3|2026-12-25",
                "4|2026-12-25",
                "5|NULL",
                "6|NULL",
                "7|NULL",
            ][..],
        ),
        (
            "select id, x::timestamp_ntz::varchar from s where id < 5",
            &[
                "1|2026-12-25 00:00:00.000",
                "2|2026-12-25 00:00:00.000",
                "3|2026-12-25 06:00:00.000",
                "4|2026-12-25 06:07:08.000",
            ],
        ),
        (
            "select id, x::timestamp_ltz::varchar from s where id < 5",
            &[
                "1|2026-12-25 00:00:00.000 -0800",
                "2|2026-12-25 00:00:00.000 -0800",
                "3|2026-12-24 22:00:00.000 -0800",
                "4|2026-12-24 13:07:08.000 -0800",
            ],
        ),
        (
            "select id from s where id < 5 and x::date = '12/25/2026'::date",
            &["1", "2", "3", "4"],
        ),
        (
            "select id from s where id < 5 and x = '2026-12-25'::date",
            &["1", "2", "3", "4"],
        ),
        (
            "select count(*) from s a join s b on try_cast(a.x as date) = try_cast(b.x as date)",
            &["16"],
        ),
        (
            "select id from s where id < 5 and exists (select 1 from \
             (select '2026-12-25'::date d) t where t.d = s.x::date)",
            &["1", "2", "3", "4"],
        ),
    ] {
        assert_eq!(rows(&s, sql).unwrap(), want, "{sql}");
    }
}

#[test]
fn inserts_read_them_too() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run("create table t (id int, d date, n timestamp_ntz, l timestamp_ltz, m time)");
    run("insert into t values (1, '12/25/2026', '25-Dec-2026', '1798178400', '6:07')");
    run("insert into t select 2, x, x, x, '06:07:08 PM' from s where id = 4");
    run("update t set d = '1/5/2026' where id = 2");
    let sql = "select id, d::varchar, n::varchar, l::varchar, m::varchar from t";
    assert_eq!(
        rows(&s, sql).unwrap(),
        [
            "1|2026-12-25|2026-12-25 00:00:00.000|2026-12-24 22:00:00.000 -0800|06:07:00",
            "2|2026-01-05|2026-12-25 06:07:08.000|2026-12-24 13:07:08.000 -0800|18:07:08",
        ]
    );
}

#[test]
fn a_text_that_is_no_date_fails_as_written() {
    let s = session();
    for (sql, code, message) in [
        (
            "select '2026/12/25'::timestamp_ntz",
            "100035",
            "Timestamp '2026/12/25' is not recognized",
        ),
        (
            "select '2026-12-25T06:07:08+0900'::timestamp_ntz",
            "100035",
            "Timestamp '2026-12-25T06:07:08+0900' is not recognized",
        ),
        (
            "select '13/25/2026'::date",
            "100040",
            "Date '13/25/2026' is not recognized",
        ),
        (
            "select '06:07:08 +0900'::time",
            "100108",
            "Time '06:07:08 +0900' is not recognized",
        ),
        (
            "select x::date from s where id = 5",
            "100040",
            "Date '2026/12/25' is not recognized",
        ),
        (
            "select x::timestamp_ltz from s where id = 6",
            "100035",
            "Timestamp '2026-12-25T06:07:08+0900' is not recognized",
        ),
    ] {
        let e = rows(&s, sql).unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.sqlstate.as_str(), e.message.as_str()),
            (code, "22007", message),
            "{sql}"
        );
    }
}

#[test]
fn constants_of_a_cte_are_read_like_others() {
    // The engine puts them in place of the CTE's columns.
    let s = session();
    for (text, select, want) in [
        (
            "12/25/2026",
            "select count(*) from (select try_cast(x as date) d from a) where d is not null",
            "1",
        ),
        (
            "12/25/2026",
            "select count(*) from (select iff(try_cast(x as date) is null, 'bad', 'ok') r from a) \
             where r = 'bad'",
            "0",
        ),
        (
            "12/25/2026",
            "select count(*) from (select x::date d from a) where d >= '2026-01-01'",
            "1",
        ),
        (
            "12/25/2026",
            "select count(*) from a where x = '2026-12-25'::date",
            "1",
        ),
        (
            "20261225",
            "select count(*) from a where x::date > '2000-01-01'",
            "0",
        ),
        (
            "2026-12-25T06:07:08+09:00",
            "select count(*) from a where x::timestamp_ntz = '2026-12-25 06:07:08'",
            "1",
        ),
        (
            "2026-12-25T06:07:08+0900",
            "select count(*) from a where try_cast(x as timestamp_ntz) is null",
            "1",
        ),
        (
            "2026-12-25 00:00:00 Z",
            "select count(*) from a where x::date = '2026-12-25'",
            "1",
        ),
        (
            "6:07",
            "select count(*) from a where x::time = '06:07:00'",
            "1",
        ),
    ] {
        let sql = format!("with a as (select '{text}' x) {select}");
        assert_eq!(rows(&s, &sql).unwrap(), [want], "{sql}");
    }
    // The engine doesn't simplify so long a filter by itself.
    for count in [100, 600] {
        let others: Vec<_> = (100..100 + count).map(|id| format!("id = {id}")).collect();
        let sql = format!(
            "select id from s where '20261225'::date > '2026-01-01' \
             or try_cast('12/25/2026' as date) is null or id = 2 or {}",
            others.join(" or ")
        );
        assert_eq!(rows(&s, &sql).unwrap(), ["2"], "{count}");
    }
    let two = "with a as (select 1 id, '12/25/2026' x union all select 2, '2026-12-25') \
         select id from a where x::date = '2026-12-25'";
    assert_eq!(rows(&s, two).unwrap(), ["1", "2"]);
}

#[test]
fn a_condition_above_a_join_reads_only_the_rows_that_are_left() {
    let s = session();
    let run = |sql: &str| s.0.execute(&s.1, sql).unwrap();
    run("create table t (id int, l timestamp_ltz)");
    run("insert into t values (1, '2026-12-25 00:00:00')");
    for value in ["", ", t.l::date::varchar"] {
        for condition in [
            "s.x::date >= '2024-05-01'",
            "to_date(s.x) >= '2024-05-01'",
            "s.x::timestamp_ntz >= '2024-05-01'",
            "s.x::timestamp_ltz >= '2024-05-01'",
        ] {
            let sql = format!("select s.id{value} from s join t on s.id = t.id where {condition}");
            let want = if value.is_empty() {
                "1"
            } else {
                "1|2026-12-25"
            };
            assert_eq!(rows(&s, &sql).unwrap(), [want], "{sql}");
        }
    }
}

#[test]
fn dates_past_the_engines_calendar_fail_and_dont_panic() {
    let s = session();
    for text in ["9999999-12-31", "9223372036854775807999999999"] {
        let e = rows(&s, &format!("select '{text}'::date")).unwrap_err();
        assert_eq!(e.code, "SNOWMOCK-0001", "{text}: {}", e.message);
    }
    // One second more has no 64 bits, and is no date on Snowflake either.
    let e = rows(&s, "select '9223372036854775808000000000'::date").unwrap_err();
    assert_eq!(e.code, "100040", "{}", e.message);
}

/// Recorded on Snowflake 10.44 on 2026-12-25. The text of the number is a date.
#[test]
fn a_number_is_no_date_in_a_values_list() {
    let s = session();
    s.0.execute(
        &s.1,
        "create table c (i int, d date, t time, n timestamp_ntz, l timestamp_ltz)",
    )
    .unwrap();
    for (values, ty) in [
        ("(d) values (19000)", "DATE"),
        ("(d) values (19000::float)", "DATE"),
        ("(d) values (null::int)", "DATE"),
        ("(d) values (1 + 1)", "DATE"),
        ("(d) values (iff(true, 19000, null))", "DATE"),
        ("(d) values (19000), (null)", "DATE"),
        ("(d) values ('2026-12-25'), (19000)", "DATE"),
        ("(d) values (19000), ('2026-12-25')", "DATE"),
        ("(i, d) values (1, '2026-12-25'), (2, 19000)", "DATE"),
        ("(d) select 19000", "DATE"),
        ("(t) values (3600)", "TIME(9)"),
        ("(n) values (1798178400)", "TIMESTAMP_NTZ(9)"),
        ("(l) values (1798178400)", "TIMESTAMP_LTZ(9)"),
        ("(n) values (1798178400.5)", "TIMESTAMP_NTZ(9)"),
    ] {
        let e = rows(&s, &format!("insert into c {values}")).unwrap_err();
        assert_eq!(e.code, "002023", "{values}: {}", e.message);
        assert!(e.message.contains(&format!("expecting {ty} but got ")));
        assert!(e.message.contains(" for column "), "{}", e.message);
    }
    for values in ["('19000')", "(19000::varchar)", "(null)"] {
        rows(&s, &format!("insert into c (d) values {values}")).unwrap();
    }
}

/// Strings of the years 0 to 9999, and results beyond them (recorded 2026-12-27 and
/// 2026-12-28, #973).
#[test]
fn a_timestamp_can_be_of_every_year() {
    let s = session();
    rows(&s, "alter session set timezone = 'America/Los_Angeles'").unwrap();
    for (sql, want) in [
        (
            "'9999-12-31 23:59:59.999999999'::timestamp_ntz",
            "9999-12-31 23:59:59.999",
        ),
        (
            "'9999-12-31'::timestamp_ltz",
            "9999-12-31 00:00:00.000 -0800",
        ),
        ("'0000-01-01'::timestamp_ntz", "0000-01-01 00:00:00.000"),
        (
            "'0001-01-01'::timestamp_ltz",
            "0001-01-01 00:00:00.000 -0752",
        ),
        (
            "'9999-12-31 23:59:59 -1200'::timestamp_ltz",
            "10000-01-01 03:59:59.000 -0800",
        ),
        (
            "'0000-01-01 00:00:00 +1200'::timestamp_ltz",
            "-1-12-31 04:07:02.000 -0752",
        ),
        ("'12/31/9999'::timestamp_ntz", "9999-12-31 00:00:00.000"),
        (
            "'9999-12-31'::date::timestamp_ntz",
            "9999-12-31 00:00:00.000",
        ),
        (
            "dateadd(day, 1, '9999-12-31'::date)::timestamp_ntz",
            "10000-01-01 00:00:00.000",
        ),
        (
            "dateadd(year, 90000, '9999-12-31'::timestamp_ntz)",
            "99999-12-31 00:00:00.000",
        ),
        (
            "dateadd(day, -1, '0000-01-01'::timestamp_ntz)",
            "-1-12-31 00:00:00.000",
        ),
        ("to_timestamp_ntz(253402300800)", "10000-01-01 00:00:00.000"),
        (
            "datediff(second, '0001-01-01'::timestamp_ntz, '9999-12-31'::timestamp_ntz)",
            "315537811200",
        ),
        (
            "date_part(epoch_nanosecond, '9999-12-31'::timestamp_ntz)",
            "253402214400000000000",
        ),
        ("year('9999-12-31'::timestamp_ltz)", "9999"),
    ] {
        let sql = format!("select ({sql})::varchar");
        assert_eq!(rows(&s, &sql).unwrap(), [want], "{sql}");
    }
}

/// Each way into a table and out again, with each digit.
#[test]
fn a_table_has_timestamps_of_every_year() {
    let s = session();
    rows(&s, "alter session set timezone = 'UTC'").unwrap();
    for sql in [
        "create table far (x varchar, d date, v variant)",
        "insert into far select '9999-12-31', '9999-12-31', parse_json('\"9999-12-31\"')",
    ] {
        rows(&s, sql).unwrap();
    }
    for ty in ["ntz", "ltz", "tz"] {
        for source in [
            "insert into t values ('9999-12-31')",
            "insert into t values ('2024-01-01'), ('9999-12-31')",
            "insert into t select '9999-12-31'",
            "insert into t select x from far",
            "insert into t values ('9999-12-31'::date)",
            "insert into t select d from far",
            "insert into t select v from far",
            "insert into t values ('2024-01-01'), ('2024-01-02')",
            "update t set a = '9999-12-31' where a = '2024-01-02'",
            "merge into t using far on false when not matched then insert values (far.x)",
        ] {
            let source =
                source.replace("values (far.x)", &format!("values (far.x::timestamp_{ty})"));
            if source.starts_with("insert") {
                rows(&s, &format!("create or replace table t (a timestamp_{ty})")).unwrap();
            }
            rows(&s, &source).unwrap_or_else(|e| panic!("{ty} {source}: {}", e.message));
            let sql = "select max(to_char(a, 'YYYY-MM-DD HH24:MI:SS.FF9')) from t";
            let want = if source.contains("'2024-01-02')") {
                "2024-01-02 00:00:00.000000000"
            } else {
                "9999-12-31 00:00:00.000000000"
            };
            assert_eq!(rows(&s, sql).unwrap(), [want], "{ty} {source}");
        }
        let sql = "insert into t values ('9999-12-31 23:59:59.999999998'), \
                   ('9999-12-31 23:59:59.999999999'), ('0001-01-01 00:00:00.000000001')";
        rows(&s, sql).unwrap();
        let sql =
            "select count(distinct a) from t where year(a) in (1, 9999) and second(a) in (0, 59)";
        assert_eq!(rows(&s, sql).unwrap(), ["4"], "{ty}");
        // A value that is no timestamp is one still.
        let sql = "insert into t values ('nope'), ('9999-12-31')";
        assert_eq!(rows(&s, sql).unwrap_err().code, "100035");
    }
}

/// Results of other years than 0 to 9999, and instants that are of year 10000 in UTC, keep
/// their value where snowmock writes them down for itself.
#[test]
fn a_far_timestamp_can_be_a_variable_and_a_cell() {
    let s = session();
    rows(&s, "alter session set timezone = 'America/Los_Angeles'").unwrap();
    for (value, want) in [
        (
            "'9999-12-31 23:59:59.123'::timestamp_ltz",
            "9999-12-31 23:59:59.123 -0800",
        ),
        (
            "dateadd(year, 90001, '9999-12-31'::timestamp_ntz)",
            "100000-12-31 00:00:00.000",
        ),
        (
            "dateadd(day, -1, '0000-01-01'::timestamp_ntz)",
            "-1-12-31 00:00:00.000",
        ),
        (
            "dateadd(year, 1, '9999-02-28 01:00:00 +0530'::timestamp_tz)",
            "10000-02-28 01:00:00.000 +0530",
        ),
    ] {
        rows(&s, &format!("set x = {value}")).unwrap();
        for sql in [
            "select $x::varchar".to_string(),
            "select max($x)::varchar from values (1), (2)".to_string(),
            format!("select column1::varchar from values ({value})"),
            format!("select to_varchar(column1) from values ({value}), (null) limit 1"),
            format!(
                "begin let y := {value}; let r resultset := (select :y::varchar); return table(r); end"
            ),
        ] {
            assert_eq!(rows(&s, &sql).unwrap(), [want], "{sql}");
        }
        assert_eq!(rows(&s, &format!("select $x = {value}")).unwrap(), ["true"]);
    }
    // Of a text of the user, Snowflake takes the constant and not the column.
    let literal = "select '10000-01-01 00:00:00'::timestamp_ntz::varchar";
    assert_eq!(rows(&s, literal).unwrap(), ["10000-01-01 00:00:00.000"]);
    for sql in [
        "select column1::timestamp_ntz from values ('10000-01-01 00:00:00')",
        "select (chr(1) || '99999999999999999-01-01 00:00:00')::timestamp_ntz",
        "select (chr(1) || '-9223372036854775808-01-01 00:00:00')::timestamp_ntz",
    ] {
        assert_eq!(rows(&s, sql).unwrap_err().code, "100035", "{sql}");
    }
}

/// A session with far timestamps in a table of a `VARIANT`.
fn far_variants() -> (Service, String) {
    let s = session();
    for sql in [
        "create table t (i int, v variant)",
        "insert into t select 1, '9999-12-31 01:02:03.123456789'::timestamp_ntz::variant",
        "insert into t select 2, '9999-12-31 01:02:03'::timestamp_ltz::variant",
        "insert into t select 3, '9999-12-31 23:00:00 -0800'::timestamp_tz::variant",
        "insert into t select 4, dateadd(day, 1, '9999-12-31'::timestamp_ntz)::variant",
        "insert into t select 5, '0001-01-01'::timestamp_ntz::variant",
        "insert into t select 6, dateadd(day, 1, '9999-12-31'::date)::variant",
    ] {
        rows(&s, sql).unwrap();
    }
    s
}

/// Recorded 2026-12-28: a `VARIANT` holds each timestamp, like one of today.
#[test]
fn a_far_timestamp_fits_a_variant() {
    let s = far_variants();
    for (sql, want) in [
        (
            "select v::varchar from t where i = 1",
            "9999-12-31 01:02:03.123",
        ),
        (
            "select v::timestamp_ntz = '9999-12-31 01:02:03.123456789' from t where i = 1",
            "true",
        ),
        (
            "select v::timestamp_ltz::varchar from t where i = 1",
            "9999-12-31 01:02:03.123 -0800",
        ),
        (
            "select as_timestamp_ntz(v)::varchar from t where i = 1",
            "9999-12-31 01:02:03.123",
        ),
        (
            "select v = '9999-12-31 01:02:03.123456789'::timestamp_ntz from t where i = 1",
            "true",
        ),
        (
            "select v::varchar from t where i = 2",
            "9999-12-31 01:02:03.000 -0800",
        ),
        (
            "select v::timestamp_ntz::varchar from t where i = 2",
            "9999-12-31 01:02:03.000",
        ),
        (
            "select v::timestamp_ltz::varchar from t where i = 2",
            "9999-12-31 01:02:03.000 -0800",
        ),
        (
            "select to_json(object_construct('a', v)) from t where i = 2",
            "{\"a\":\"9999-12-31 01:02:03.000 -0800\"}",
        ),
        (
            "select v::timestamp_ntz::varchar from t where i = 3",
            "9999-12-31 23:00:00.000",
        ),
        (
            "select v::timestamp_ltz::varchar from t where i = 3",
            "9999-12-31 23:00:00.000 -0800",
        ),
        (
            "select v::timestamp_tz = '9999-12-31 23:00:00 -0800'::timestamp_tz from t where i = 3",
            "true",
        ),
        (
            "select v::varchar from t where i = 4",
            "10000-01-01 00:00:00.000",
        ),
        (
            "select v::timestamp_ntz::varchar from t where i = 4",
            "10000-01-01 00:00:00.000",
        ),
        (
            "select v::timestamp_tz::timestamp_ntz::varchar from t where i = 4",
            "10000-01-01 00:00:00.000",
        ),
        (
            "select as_timestamp_ntz(v)::varchar from t where i = 4",
            "10000-01-01 00:00:00.000",
        ),
        (
            "select v::varchar from t where i = 5",
            "0001-01-01 00:00:00.000",
        ),
        ("select v::date::varchar from t where i = 6", "10000-01-01"),
        (
            "select listagg(typeof(v), ' ') within group (order by i) from t where i < 4",
            "TIMESTAMP_NTZ TIMESTAMP_LTZ TIMESTAMP_TZ",
        ),
        (
            "select listagg(i, ' ') within group (order by v) from t",
            "2 5 1 4 3 6",
        ),
        (
            "select max(v)::varchar from t where i in (1, 5)",
            "9999-12-31 01:02:03.123",
        ),
        (
            "select count(distinct v) from (select v from t union all select v from t)",
            "6",
        ),
    ] {
        assert_eq!(rows(&s, sql).unwrap(), [want], "{sql}");
    }
}

/// Recorded 2026-12-28.
#[test]
fn a_far_timestamp_comes_from_a_variant() {
    let s = far_variants();
    for (sql, want) in [
        // A number is seconds since 1970 in UTC.
        (
            "select 253402300799::variant::timestamp_ntz::varchar",
            "9999-12-31 15:59:59.000",
        ),
        (
            "select to_variant(253402300800)::timestamp_ntz::varchar",
            "9999-12-31 16:00:00.000",
        ),
        (
            "select parse_json('-62135596800')::timestamp_ntz::varchar",
            "0000-12-31 16:07:02.000",
        ),
        (
            "select parse_json('{\"t\":\"9999-12-31 01:00:00\"}'):t::timestamp_ntz::varchar",
            "9999-12-31 01:00:00.000",
        ),
        // The offset has whole minutes, and the clock follows it: not so without a VARIANT.
        (
            "select '0001-01-01'::timestamp_ntz::variant::timestamp_tz::timestamp_ntz::varchar",
            "0001-01-01 00:00:58.000",
        ),
        (
            "select '0001-01-01'::timestamp_ntz::timestamp_tz::timestamp_ntz::varchar",
            "0001-01-01 00:00:00.000",
        ),
    ] {
        assert_eq!(rows(&s, sql).unwrap(), [want], "{sql}");
    }
    // A text of the user stays one that has no such year, also in a VARIANT.
    let own = "select to_variant('10000-01-01 00:00:00')::timestamp_ntz";
    assert!(rows(&s, own).is_err());
    // The session's formats are for texts, going in, and are used going out.
    for format in ["input", "ntz_output"] {
        let set = format!("alter session set timestamp_{format}_format = 'DD/MM/YYYY HH24'");
        rows(&s, &set).unwrap();
    }
    for (sql, want) in [
        (
            "select v::timestamp_ntz = dateadd(day, 1, '31/12/9999 00'::timestamp_ntz) from t where i = 4",
            "true",
        ),
        (
            "select v::timestamp_ntz = '31/12/9999 01' from t where i = 1",
            "false",
        ),
        ("select v::varchar from t where i = 1", "31/12/9999 01"),
    ] {
        assert_eq!(rows(&s, sql).unwrap(), [want], "{sql}");
    }
}

/// What still counts nanoseconds in 64 bits says so.
#[test]
fn a_far_timestamp_without_room_is_refused() {
    let sql = "select '9999-12-31'::timestamp_ntz - '2024-01-01'::timestamp_ntz";
    let e = rows(&session(), sql).unwrap_err();
    assert_eq!(e.code, "SNOWMOCK-0001", "{}", e.message);
    let range = "a timestamp outside 1677-09-21 to 2262-04-11";
    assert!(e.message.contains(range), "{}", e.message);
}

/// A string beside a `TIMESTAMP_NTZ` is one, so a number has no common type with the
/// two, and the session's format says how `NULLIF` reads it (recorded 2026-12-27).
#[test]
fn a_string_beside_a_timestamp_is_one() {
    let s = session();
    rows(&s, "create table m (n timestamp_ntz, i int, s varchar)").unwrap();
    rows(&s, "insert into m values ('2024-01-02', 5, '2024-01-03')").unwrap();
    for sql in [
        "select case i when 5 then s when 6 then n else 0 end from m",
        "select s from m union all select i from m union all select n from m",
    ] {
        assert!(rows(&s, sql).is_err(), "{sql}");
    }
    let format = "alter session set timestamp_input_format = 'DD/MM/YYYY'";
    rows(&s, format).unwrap();
    let same = "select nullif(n, '02/01/2024') is null from m";
    assert_eq!(rows(&s, same).unwrap(), ["true"]);
    let e = rows(&s, "select nullif(n, '2024-01-02') from m").unwrap_err();
    assert_eq!(e.code, "100035", "{}", e.message);
}

/// Recorded 2026-12-27, all refused: a number has no common type with a timestamp,
/// whatever a string or a `DATE` beside them is, and in whichever order they come.
#[test]
fn a_number_has_no_common_type_with_a_timestamp() {
    let s = session();
    let m = "(select '2024-01-02'::timestamp_ntz n, '2024-01-02'::date d, 5 i, 1.5::float f, \
             '2024-01-02' s, '7'::varchar w) m";
    for sql in [
        "select case i when 5 then d when 6 then n else 0 end from {m}",
        "select case i when 5 then 0 when 6 then n else d end from {m}",
        "select greatest(0, d, n) from {m}",
        "select case i when 5 then s when 6 then n else f end from {m}",
        "select case i when 5 then 0 when 6 then n else s end from {m}",
        "select case i when 5 then f when 6 then n else '2024-01-02' end from {m}",
        "select 0 from {m} union all select s from {m} union all select n from {m}",
        "select '2024-01-02' from {m} union all select f from {m} union all select n from {m}",
        // The string could be read as the number.
        "select i from {m} union all select w from {m} union all select n from {m}",
    ] {
        let sql = sql.replace("{m}", m);
        assert!(rows(&s, &sql).is_err(), "{sql}");
    }
}

/// A column is a string while the statement is read and a number once the types of its
/// `UNION` are known. It must not be read as a timestamp in between.
#[test]
fn a_number_column_with_a_string_is_not_compared_as_a_timestamp() {
    let s = session();
    let number = "(select 7 x union all select '7')";
    let float = "(select 7::float x union all select '7')";
    for zone in ["ntz", "ltz", "tz"] {
        let t = format!("'1970-01-01 00:00:00.000000007'::timestamp_{zone}");
        for sql in [
            format!("select x = {t} from {number}"),
            format!("select {t} = x from {float}"),
            format!("select count(*) from {number} where x < {t}"),
            format!("select equal_null(x, {t}) from {number}"),
            format!("select x is distinct from {t} from {number}"),
            format!("select case when x > {t} then 1 end from {number}"),
            format!("select (select max(x) from {number}) = {t}"),
        ] {
            assert!(rows(&s, &sql).is_err(), "{sql}");
        }
        // One that stays a string is.
        let texts = "(select '2024-01-02' x union all select '1969-01-01')";
        let sql = format!("select count(*) from {texts} where x > {t}");
        assert_eq!(rows(&s, &sql).unwrap(), ["1"], "{sql}");
        let sql = format!("select count_if(x is distinct from {t}) from {texts}");
        assert_eq!(rows(&s, &sql).unwrap(), ["2"], "{sql}");
        let sql = format!("select x > {t}, grouping(x > {t}) from {texts} group by cube(x > {t})");
        assert_eq!(rows(&s, &sql).unwrap(), ["NULL|1", "false|0", "true|0"]);
    }
}

/// Recorded 2026-12-27, all refused: nor does a function that gives one of its arguments
/// back take such a column beside a timestamp.
#[test]
fn a_number_column_with_a_string_is_no_timestamp_in_a_conditional() {
    let s = session();
    let t = "'1970-01-01 00:00:00.000000007'::timestamp_ntz";
    for call in [
        "greatest(x, {t})",
        "iff(true, x, {t})",
        "case when true then x else {t} end",
        "nvl2(1, x, {t})",
        "decode(1, 1, x, {t})",
        "nullif({t}, x)",
        "nullif(x, {t})",
        "coalesce(x, {t})",
    ] {
        let call = call.replace("{t}", t);
        let sql = format!("select {call} from (select 7 x union all select '7')");
        assert!(rows(&s, &sql).is_err(), "{sql}");
        // One that stays a string is read as a timestamp.
        let sql = format!("select {call} from (select '2024-01-02' x union all select '7')");
        assert!(rows(&s, &sql).is_ok(), "{sql}");
    }
}

/// Recorded 2026-12-27: `001007`, for a `TRY_CAST` too.
#[test]
fn a_timestamp_has_no_cast_to_a_number_or_bytes() {
    let s = session();
    for (cast, message) in [
        (
            "'2024-01-02 03:04:05'::timestamp_ntz::number",
            "[CAST(TO_TIMESTAMP_NTZ('2024-01-02 03:04:05') AS NUMBER(38,0))] for parameter \
             'TO_NUMBER'",
        ),
        (
            "'2024-01-02 03:04:05'::timestamp_ltz::float",
            "[CAST(TO_TIMESTAMP_LTZ('2024-01-02 03:04:05') AS FLOAT)] for parameter 'TO_DOUBLE'",
        ),
        (
            "'2024-01-02 03:04:05'::timestamp_ntz::boolean",
            "[CAST(TO_TIMESTAMP_NTZ('2024-01-02 03:04:05') AS BOOLEAN)] for parameter \
             'TO_BOOLEAN'",
        ),
        (
            "'2024-01-02 03:04:05'::timestamp_ntz::binary",
            "[CAST(TO_TIMESTAMP_NTZ('2024-01-02 03:04:05') AS BINARY(67108864))] for parameter \
             'TO_BINARY'",
        ),
        (
            "try_cast('2024-01-02 03:04:05'::timestamp_ntz as number)",
            "[TRY_CAST(TO_TIMESTAMP_NTZ('2024-01-02 03:04:05'))] for parameter 'TO_NUMBER'",
        ),
    ] {
        let error = rows(&s, &format!("select {cast}")).unwrap_err();
        assert_eq!((&*error.code, &*error.sqlstate), ("001007", "22023"));
        let want = format!("SQL compilation error:\ninvalid type {message}");
        assert_eq!(error.message, want, "{cast}");
    }
}

/// The engine holds a timestamp as bytes (ADR 0016), and nothing may answer with them. What
/// Snowflake reads as text is its text, and the rest is refused (recorded 2026-12-27).
#[test]
fn a_timestamp_is_never_taken_for_its_bytes() {
    let s = session();
    let zone = "alter session set timezone = 'America/Los_Angeles'";
    rows(&s, zone).unwrap();
    let from = "from (select '2024-01-02 03:04:05'::timestamp_ntz n, \
                '2024-01-02 03:04:05'::timestamp_ltz l, '2024-01-02 03:04:05'::timestamp_tz z)";
    let text = "2024-01-02 03:04:05.000";
    for t in ["n", "l", "z"] {
        let text = if t == "n" {
            text.to_string()
        } else {
            format!("{text} -0800")
        };
        let any = [
            "length(?)",
            "left(?, 4)",
            "upper(?)",
            "? || 'a'",
            "concat(?, 'a')",
            "? like '2024-01-02 %'",
            // Recorded 2027-01-01 (#1716).
            "octet_length(?)",
        ];
        // snowmock has these for a `TIMESTAMP_NTZ` only.
        let zoneless = [
            "md5(?)",
            "sha2(?)",
            "hex_encode(?)",
            "base64_encode(?)",
            "regexp_count(?, '0')",
            "replace(?, '-', '')",
            "lpad(?, 30, 'x')",
        ];
        let zoneless = zoneless.iter().filter(|_| t == "n");
        for call in any.iter().chain(zoneless) {
            let of = |x: &str| rows(&s, &format!("select {} {from}", call.replace('?', x)));
            assert_eq!(
                of(t).unwrap(),
                of(&format!("'{text}'")).unwrap(),
                "{call} of {t}"
            );
        }
        for refused in [
            "? = x'00'",
            "x'00' < ?",
            "? in (x'00')",
            "?::binary",
            "to_binary(?)",
            "try_to_binary(?)",
            "? || x'00'",
            "case when true then ? else x'00' end",
            "iff(true, x'00', ?)",
            "nvl(?, x'00')",
            "coalesce(x'00', ?)",
            "greatest(?, x'00')",
            "nullif(x'00', ?)",
            "bitand(?, 1)",
            "sum(?)",
            "left('abc', ?)",
            "repeat('x', ?)",
            "space(?)",
        ] {
            let sql = format!("select {} {from}", refused.replace('?', t));
            assert!(rows(&s, &sql).is_err(), "{sql}");
        }
        for sql in [
            format!("select {t} {from} union all select x'00'"),
            format!("select x'00' union all select {t} {from}"),
            format!("select x'00' intersect select {t} {from}"),
            format!("select 1 {from} where {t} in (select x'00')"),
        ] {
            assert!(rows(&s, &sql).is_err(), "{sql}");
        }
    }
}

/// Recorded 2026-12-28.
#[test]
fn lag_and_lead_take_a_string_beside_a_timestamp_and_no_number_or_bytes() {
    let s = session();
    let from = "from (select 1 i, '2024-01-02 03:00:00'::timestamp_ntz n, '2020-02-02' s \
                union all select 2, '2024-01-03'::timestamp_ntz, '2020-02-03')";
    let sql = format!(
        "select lag(s, 1, '2024-01-01'::timestamp_ntz) over (order by i)::varchar, \
         year(lead(s, 1, '2024-01-01'::timestamp_ltz) over (order by i)) {from}"
    );
    let want = [
        "2020-02-02 00:00:00.000|2024",
        "2024-01-01 00:00:00.000|2020",
    ];
    assert_eq!(rows(&s, &sql).unwrap(), want);
    for default in [
        "0",
        "1.5::float",
        "x'800000000000000017a6680918f2f115'",
        "true",
    ] {
        let sql = format!("select lag(n, 1, {default}) over (order by i) {from}");
        assert_eq!(rows(&s, &sql).unwrap_err().code, "001038", "{sql}");
    }
}

/// Recorded 2026-12-28.
#[test]
fn lag_and_lead_have_the_higher_type_of_the_value_and_the_default() {
    let s = session();
    let zone = "alter session set timezone = 'America/Los_Angeles'";
    rows(&s, zone).unwrap();
    let sql = "with m as (select 1 i, '2024-01-02'::date d, \
               '2024-01-02 03:00:00'::timestamp_ntz n, '2024-01-02 03:00:00'::timestamp_ltz l) \
               select lag(d, 1, n) over (order by i) = n, lag(d, 1, l) over (order by i) = l, \
               datediff(hour, lag(n, 1, l) over (order by i), n), \
               md5(lag(d, 1, n) over (order by i)) = md5(n), \
               lag(d, 1, n) over (order by i) > d, lead(l, 1, n) over (order by i) = l from m";
    assert_eq!(rows(&s, sql).unwrap(), ["true|true|0|true|true|true"]);
}

/// Recorded 2026-12-28.
#[test]
fn position_in_reads_the_text_of_a_timestamp() {
    let s = session();
    let sql = "with m as (select '2024-01-02 03:00:00'::timestamp_ntz n, \
               '2024-01-02 03:00:00'::timestamp_ltz l, '2024-01-02'::date d) \
               select position('2024' in n), position('01' in l), position('02' in d), \
               position(d in n), position(d, n) from m";
    assert_eq!(rows(&s, sql).unwrap(), ["1|6|2|1|1"]);
}

/// A CTE that computes with the set operation of one before it can't be planned until that
/// is converted.
#[test]
fn a_cte_computes_with_the_set_operation_of_another() {
    let s = session();
    let m = "m as (select '2024-01-01'::date d, '2024-01-01' s, \
             '2024-01-02 05:00:00'::timestamp_ntz n, '2024-01-02 05:00:00'::timestamp_ltz l)";
    for (first, second) in [("d", "n"), ("s", "n"), ("d", "l"), ("s", "l")] {
        let a = format!("a as (select {first} x from m union all select {second} from m)");
        for sql in [
            format!("with {m}, {a}, b as (select hour(x) h from a) select h from b order by h"),
            format!(
                "with {m}, b as (select hour(x) h from (with {a} select * from a)) \
                 select h from b order by h"
            ),
            // The inner `a` is not the outer one.
            format!(
                "with {m}, a as (with {a} select hour(x) h from a) \
                 select h from a union select h from a order by h"
            ),
        ] {
            assert_eq!(rows(&s, &sql).unwrap(), ["0", "5"], "{sql}");
        }
    }
    // Each level only computes once the one in it is converted.
    let mut query = "select d x from m union all select n from m".to_string();
    for _ in 0..8 {
        query = format!(
            "select dateadd(hour, 1, x) x from ({query}) where hour(x) >= 0 \
             union all select l from m"
        );
    }
    let sql = format!("with {m} select count(hour(x)) from ({query})");
    assert_eq!(rows(&s, &sql).unwrap(), ["10"]);
}

/// Also where the part that computes with it is its own `ORDER BY`, or a recursive CTE that
/// it is a part of.
#[test]
fn what_computes_with_a_set_operation_can_be_around_it() {
    let s = session();
    let m = "m as (select '2024-01-01'::date d, '2024-01-01' s, \
             '2024-01-02 05:00:00'::timestamp_ntz n, '2024-01-02 05:00:00'::timestamp_ltz l)";
    let hours = |sql: &str| {
        let sql = format!("with recursive {m}, {sql}");
        rows(&s, &sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message))
    };
    for (first, second) in [("d", "n"), ("s", "n"), ("d", "l"), ("s", "l")] {
        let u = format!("select {first} x from m union all select {second} from m");
        let sql = format!(
            "o as (select * from ({u} order by hour(x) desc limit 1)) select hour(x) from o"
        );
        assert_eq!(hours(&sql), ["5"]);
        let anchor = format!("select {first} x, 0 i from m union all select {second}, 1 from m");
        for sql in [
            format!(
                "r as ({anchor} union all select dateadd(hour, 1, x), i + 1 from r where i < 2) \
                 select hour(x) from r order by x"
            ),
            format!(
                "r as (({anchor}) union all select dateadd(hour, 1, x), i + 1 from r \
                 where i < 2 and hour(x) < 9) select hour(x) from r order by x"
            ),
        ] {
            assert_eq!(hours(&sql), ["0", "1", "2", "5", "6"], "{sql}");
        }
        for sql in [
            format!(
                "r as (select 0 i, hour(x) h from ({u}) union all select i + 1, h from r \
                 where i < 1) select h from r where i = 1 order by h"
            ),
            format!(
                "r as (select 0 i, 0 h union all select i + 1, hour(x) from r, ({u}) q \
                 where i < 1) select h from r where i = 1 order by h"
            ),
        ] {
            assert_eq!(hours(&sql), ["0", "5"], "{sql}");
        }
    }
    // By name, with a branch that hasn't the column, and one that doesn't write it.
    for (second, third) in [("d", "n"), ("s", "n"), ("d", "l"), ("s", "l")] {
        for first in ["select 1 y from m", "select * from (select 1 y from m)"] {
            let sql = format!(
                "o as ({first} union all by name select {second} x from m \
                 union all by name select {third} x from m) \
                 select hour(x), y from o order by 1 nulls last"
            );
            assert_eq!(hours(&sql), ["0|NULL", "5|NULL", "NULL|1"], "{sql}");
        }
        let sql = format!(
            "o as (select * from (select {second} x from m) union by name \
             select {second} x, 1 y from m union by name select {third} x from m) \
             select hour(x), y from o order by 1, 2"
        );
        assert_eq!(hours(&sql), ["0|1", "0|NULL", "5|NULL"], "{sql}");
    }
    // After an untyped `NULL`.
    for (second, third) in [("d", "n"), ("s", "n"), ("d", "l"), ("s", "l"), ("n", "l")] {
        let sql = format!(
            "o as (select null x union all select {second} from m union all select {third} from m) \
             select count(hour(x)), max(hour(x)) from o"
        );
        assert_eq!(hours(&sql), ["2|5"], "{sql}");
    }
    // More than 64 set operations.
    let many: Vec<_> = (0..70)
        .map(|k| format!("a{k} as (select d x from m union all select n from m)"))
        .collect();
    let sql = format!("{} select max(hour(x)) from a69", many.join(", "));
    assert_eq!(hours(&sql), ["5"]);
}

/// The columns that only later branches of a `UNION BY NAME` have stay in their order, and
/// each is converted for itself.
#[test]
fn a_union_by_name_keeps_the_order_of_its_columns() {
    let s = session();
    let m = "with m as (select '2024-01-01'::date d, '5' s, \
             '2024-01-02 05:00:00'::timestamp_ntz n, '2024-01-02 05:00:00'::timestamp_ltz l)";
    let by_name = "union all by name";
    for (sql, want) in [
        (
            format!(
                "{m} select * from (select 1 y {by_name} select s p, d a from m \
                 {by_name} select s p, n a from m) order by a nulls first"
            ),
            vec![
                "1|NULL|NULL",
                "NULL|5|TimestampNtz(1704067200000000000)",
                "NULL|5|TimestampNtz(1704171600000000000)",
            ],
        ),
        (
            format!(
                "{m} select y, p, hour(a), hour(b), hour(c) from (select 1 y \
                 {by_name} select d b, s p, d a from m {by_name} select n b, s p, l a from m \
                 {by_name} select d c from m {by_name} select n c from m) order by 1, 2, 3, 5"
            ),
            vec![
                "1|NULL|NULL|NULL|NULL",
                "NULL|5|0|0|NULL",
                "NULL|5|5|5|NULL",
                "NULL|NULL|NULL|NULL|0",
                "NULL|NULL|NULL|NULL|5",
            ],
        ),
        (
            format!(
                "{m} select hour(x) from ((select 1 y {by_name} select d x from m) \
                 {by_name} select n x from m) order by 1"
            ),
            vec!["0", "5", "NULL"],
        ),
    ] {
        assert_eq!(rows(&s, &sql).unwrap(), want, "{sql}");
    }
}

/// Recorded 2026-12-27. No `TIMESTAMP_TZ` is in the statement.
#[test]
fn like_reads_the_text_of_a_timestamp() {
    let s = session();
    let sql = "with m as (select '2024-01-02 03:00:00'::timestamp_ntz n, \
               '2024-01-02 03:00:00'::timestamp_ltz l) select n like '2024-01-02 %', \
               l ilike '2024-01-02 %', n not like '2023%', n like any ('2023%', '%03:00%') from m";
    assert_eq!(rows(&s, sql).unwrap(), ["true|true|true|true"]);
    for like in ["? like x'3230323425'", "x'3230323425' like ?"] {
        let sql = format!(
            "select {}",
            like.replace('?', "'2024-01-02'::timestamp_ntz")
        );
        assert_eq!(rows(&s, &sql).unwrap_err().code, "001044", "{sql}");
    }
}

/// Recorded 2026-12-28: a `UNION BY NAME` in parentheses keeps the columns that only its
/// later branches have, at any level.
#[test]
fn a_union_by_name_in_another_keeps_its_columns() {
    let s = session();
    rows(&s, "alter session set timezone = 'America/Los_Angeles'").unwrap();
    let m = "with m as (select '2024-01-01'::date d, '5' s, \
             '2024-01-02 05:00:00'::timestamp_ntz n, '2024-01-02 05:00:00'::timestamp_ltz l)";
    let two = "(select 1 y union all by name select s p, d a from m) \
               union all by name select n b, s p, l a from m";
    let three = "((select 1 y union by name select s p, d a from m) \
                 union all by name select d b from m) union by name select n b, s q, n a from m";
    for (names, union, want) in [
        (
            "y, p, a::varchar, b::varchar",
            two,
            vec![
                "1|NULL|NULL|NULL",
                "NULL|5|2024-01-01 00:00:00.000 -0800|NULL",
                "NULL|5|2024-01-02 05:00:00.000 -0800|2024-01-02 05:00:00.000",
            ],
        ),
        (
            "y, p, a::varchar, b::varchar, q",
            three,
            vec![
                "1|NULL|NULL|NULL|NULL",
                "NULL|5|2024-01-01 00:00:00.000|NULL|NULL",
                "NULL|NULL|2024-01-02 05:00:00.000|2024-01-02 05:00:00.000|5",
                "NULL|NULL|NULL|2024-01-01 00:00:00.000|NULL",
            ],
        ),
    ] {
        let sql = format!("{m} select {names} from ({union}) order by 1, 2, 3, 4");
        assert_eq!(rows(&s, &sql).unwrap(), want, "{sql}");
        // In this order, with each of them.
        let count = names.split(", ").count();
        let sql = format!("{m} select * from ({union})");
        for row in rows(&s, &sql).unwrap() {
            assert_eq!(row.split('|').count(), count, "{sql}: {row}");
        }
    }
}

/// The error is that of the statement as far as it could be converted.
#[test]
fn a_set_operation_that_is_converted_reports_what_is_left() {
    let s = session();
    let from = "from (select '2024-01-01'::date x union all select '2024-01-02'::timestamp_ntz)";
    let error = rows(&s, &format!("select hour(x), date_part(foo, x) {from}")).unwrap_err();
    assert!(!error.message.contains("hour"), "{}", error.message);
    let sql = "with a as (select '2024-01-01'::timestamp_ntz x \
               union all select '2024-01-02'::timestamp_tz) select hour(x) from a";
    assert_eq!(rows(&s, sql).unwrap_err().code, "001790");
}

/// Recorded 2026-12-27: the time between two instants. In this zone the
/// `TIMESTAMP_LTZ` is no other time than the `TIMESTAMP_NTZ` that is written the same.
#[test]
fn the_time_between_timestamps_is_in_the_zone_of_the_session() {
    let s = session();
    let zone = "alter session set timezone = 'America/Los_Angeles'";
    rows(&s, zone).unwrap();
    for (left, right) in [("ltz", "ntz"), ("ltz", "ltz"), ("ntz", "ntz")] {
        let sql = format!(
            "select ('2024-01-02'::timestamp_{left} - '2024-01-01'::timestamp_{right}) \
             = interval '1' day"
        );
        assert_eq!(rows(&s, &sql).unwrap(), ["true"], "{sql}");
    }
}

/// The type of one `UNION` can depend on that of another in it, which is a `DATE` until
/// its first branch is converted.
#[test]
fn unions_in_unions_get_the_highest_timestamp() {
    let s = session();
    for sql in [
        "alter session set timezone = 'America/Los_Angeles'",
        "create table t (n timestamp_ntz, l timestamp_ltz, z timestamp_tz)",
        "insert into t select '2024-07-03 05:00:00', '2024-07-03 05:00:00', \
         '2024-07-03 05:00:00 +0000'",
    ] {
        rows(&s, sql).unwrap();
    }
    let inner = |column: &str| {
        format!("with i as (select '2024-07-02'::date y union all select {column} from t)")
    };
    for (sql, want) in [
        (
            format!(
                "{} select x::varchar from (select '2024-07-01'::date x \
                 union all select y from i union all select n from t)",
                inner("z")
            ),
            [
                "2024-07-01 00:00:00.000 -0700",
                "2024-07-02 00:00:00.000 -0700",
                "2024-07-03 05:00:00.000 -0700",
                "2024-07-03 05:00:00.000 Z",
            ],
        ),
        (
            format!(
                "{} select x::varchar from (select '2024-07-02 05:00:00 +0000' x \
                 union all select y from i union all select n from t)",
                inner("l")
            ),
            [
                "2024-07-01 22:00:00.000 -0700",
                "2024-07-02 00:00:00.000 -0700",
                "2024-07-03 05:00:00.000 -0700",
                "2024-07-03 05:00:00.000 -0700",
            ],
        ),
    ] {
        assert_eq!(rows(&s, &sql).unwrap(), want, "{sql}");
    }
    // The first timestamp has to be the `TIMESTAMP_TZ`.
    let sql = "with i as (select '2024-07-02' y union all select n from t) \
               select '2024-07-02'::date x union all select y from i union all select z from t";
    assert_eq!(rows(&s, sql).unwrap_err().code, "001790");
    // The outer one has the digits of the timestamp in the inner one.
    let sql = "select x::varchar, date_part(nanosecond, x) from (select * from \
               (select '2024-07-02'::date x union all (select dateadd(ns, 5, z) from t \
               union select '2024-07-02'::date)) union select '2024-07-02'::date)";
    let want = [
        "2024-07-02 00:00:00.000 -0700|0",
        "2024-07-03 05:00:00.000 Z|5",
    ];
    assert_eq!(rows(&s, sql).unwrap(), want);
    // The second one can't be converted in the text, but nothing computes with it.
    let sql = "with recursive a(x) as (select '2024-07-02'::date d union all select n from t), \
               b(y) as (select '2024-07-02'::date d union all select z from t) \
               select x::timestamp_tz r from a union all select y from b";
    assert_eq!(rows(&s, sql).unwrap().len(), 4);
    // Nor can the second one here, which the outer one gets its type from.
    let sql = "with recursive a(x) as (select null union all select '2024-07-02 05:00:00 +0000'), \
               b(y) as (select '2024-07-02'::date d union all select l from t) \
               select r::varchar from (select x r from a union all select max(y) from b)";
    let want = [
        "2024-07-01 22:00:00.000 -0700",
        "2024-07-03 05:00:00.000 -0700",
        "NULL",
    ];
    assert_eq!(rows(&s, sql).unwrap(), want);
}

/// Recorded 2026-12-28.
#[test]
fn a_string_in_a_union_takes_its_offset_to_the_type_of_the_outer_one() {
    let s = session();
    let zone = "alter session set timezone = 'America/Los_Angeles'";
    rows(&s, zone).unwrap();
    let (text, five) = ("'2024-01-02 05:00:00 +0000'", "2024-01-02 05:00:00.000");
    let (first, second, third) = (
        "2024-01-01 00:00:00.000",
        "2024-01-02 00:00:00.000",
        "2024-01-03 00:00:00.000",
    );
    for (inner, outer, want) in [
        (
            format!("null y union all select {text}"),
            ["'2024-01-01'::date", "'2024-01-03'::timestamp_ntz"],
            [first, five, third, "NULL"].map(String::from),
        ),
        (
            format!("null y union all select {text}"),
            ["'2024-01-01'::timestamp_ntz", "'2024-01-03'::timestamp_ltz"],
            [
                format!("{first} -0800"),
                "2024-01-01 21:00:00.000 -0800".to_string(),
                format!("{third} -0800"),
                "NULL".to_string(),
            ],
        ),
        // The inner one is a `DATE` by itself.
        (
            format!("'2024-01-01'::date y union all select {text}"),
            [text, "'2024-01-03'::timestamp_ntz"],
            [first, second, five, third].map(String::from),
        ),
        (
            "'2024-01-03'::timestamp_ltz y union all select '2024-01-02'::date".to_string(),
            [text, "'2024-01-01'::date"],
            [
                format!("{first} -0800"),
                "2024-01-01 21:00:00.000 -0800".to_string(),
                format!("{second} -0800"),
                format!("{third} -0800"),
            ],
        ),
    ] {
        let [a, b] = outer;
        let sql = format!(
            "with i as (select {inner}) select x::varchar \
             from (select {a} x union all select y from i union all select {b})"
        );
        assert_eq!(rows(&s, &sql).unwrap(), want, "{sql}");
    }
}

/// Recorded 2026-12-27. What reads a `UNION` whose first branch is a `DATE` sees the
/// timestamp that a later one makes of it: midnight in the session's zone.
#[test]
fn a_union_that_starts_with_a_date_is_read_as_a_timestamp() {
    let s = session();
    let zone = "alter session set timezone = 'America/Los_Angeles'";
    rows(&s, zone).unwrap();
    let sql = "select x = d, x between d and d, decode(x, d, 1, 2), \
               datediff(hour, x, '2024-01-02 06:00:00'::timestamp_ntz), nullif(d, x) \
               from (select '2024-01-02'::date x, '2024-01-02'::date d \
               union all select '2024-01-02'::timestamp_ltz, '2024-01-02'::date)";
    assert_eq!(rows(&s, sql).unwrap(), ["true|true|1|6|NULL"; 2]);
    // The branches of a chain are converted together, and one in brackets by itself.
    let text = "select '2024-07-02 05:00:00 +0000' x";
    let ntz = "select '2024-07-02 05:00:00'::timestamp_ntz x";
    let ltz = "select '2024-07-02 05:00:00'::timestamp_ltz x";
    let five = "2024-07-02 05:00:00.000 -0700";
    for (sql, first) in [
        (
            format!("{text} union all {ntz} union all {ltz}"),
            "2024-07-01 22:00:00.000 -0700",
        ),
        (
            format!("{ntz} union all {text} union all {ltz}"),
            "2024-07-01 22:00:00.000 -0700",
        ),
        (format!("({text} union all {ntz}) union all {ltz}"), five),
    ] {
        let sql = format!("select x::varchar from ({sql})");
        assert_eq!(rows(&s, &sql).unwrap(), [first, five, five], "{sql}");
    }
    // The text of this one doesn't say which branch is the first.
    let sql = "with recursive t(z) as (select '2024-01-02'::date d \
               union all select '2024-01-03 05:00:00'::timestamp_ntz) \
               select z = '2024-01-02', year(z), z::varchar from t";
    let want = [
        "false|2024|2024-01-03 05:00:00.000",
        "true|2024|2024-01-02 00:00:00.000",
    ];
    assert_eq!(rows(&s, sql).unwrap(), want);
}

/// Recorded 2026-12-27. A `UNION` of several branches has the timestamp's type before
/// anything else asks for it: a `NULL` or a `VARIANT` after them doesn't change it.
#[test]
fn a_union_with_a_timestamp_is_one() {
    let s = session();
    let zone = "alter session set timezone = 'America/Los_Angeles'";
    rows(&s, zone).unwrap();
    for (sql, want) in [
        (
            "select '2024-01-02'::date n union all select '2024-01-02 03:04:05'::timestamp_ntz \
             union all select null",
            &[
                "2024-01-02 00:00:00.000|TIMESTAMP_NTZ",
                "2024-01-02 03:04:05.000|TIMESTAMP_NTZ",
                "NULL|NULL",
            ][..],
        ),
        (
            "select '2024-01-02' n union all select '2024-01-03 03:04:05'::timestamp_ntz \
             union all select parse_json('3')",
            &[
                "1969-12-31 16:00:03.000|TIMESTAMP_NTZ",
                "2024-01-02 00:00:00.000|TIMESTAMP_NTZ",
                "2024-01-03 03:04:05.000|TIMESTAMP_NTZ",
            ],
        ),
    ] {
        let sql = format!("select n::varchar, typeof(n::variant) from ({sql})");
        assert_eq!(rows(&s, &sql).unwrap(), want, "{sql}");
    }
}

/// Recorded 2026-12-27. The operator compares as `=` does.
#[test]
fn is_distinct_from_compares_dates_and_timestamps() {
    let s = session();
    let zone = "alter session set timezone = 'America/Los_Angeles'";
    rows(&s, zone).unwrap();
    let sql = "select z is distinct from n, n is distinct from z, \
               z is distinct from '2024-01-02', z is distinct from z2, z is distinct from d, \
               z is distinct from null, null is distinct from z \
               from (select '2024-01-02 00:00:00 +0530'::timestamp_tz z, \
               '2024-01-01 18:30:00 +0000'::timestamp_tz z2, '2024-01-02'::timestamp_ntz n, \
               '2024-01-02'::date d)";
    let want = "true|true|true|false|true|true|true";
    assert_eq!(rows(&s, sql).unwrap(), [want]);
    let not = sql.replace("is distinct", "is not distinct");
    let want = "false|false|false|true|false|false|false";
    assert_eq!(rows(&s, &not).unwrap(), [want]);
    for (sql, code) in [
        (
            "select i is distinct from d from (select 5 i, '2024-01-02'::date d)",
            "001038",
        ),
        (
            "select t is distinct from n \
             from (select '01:02:03'::time t, '2024-01-02'::timestamp_ntz n)",
            "001010",
        ),
    ] {
        assert_eq!(rows(&s, sql).unwrap_err().code, code, "{sql}");
    }
    let sql = "select n between d and v, n between s and v from (select \
               '2024-01-02'::timestamp_ntz n, '2024-01-01'::date d, '2024-01-01' s, \
               to_variant('2024-01-03'::timestamp_ntz) v)";
    assert_eq!(rows(&s, sql).unwrap(), ["true|true"]);
}

/// Snowflake takes no `BINARY` for a `UUID` (recorded 2026-12-31). The engine did,
/// and gave the bytes to functions.
#[test]
fn a_cast_of_bytes_to_uuid_is_refused() {
    let s = session();
    let bytes = "to_binary('00112233445566778899aabbccddeeff')";
    // Also in what is stored, and where a cast is written for the statement.
    for sql in [
        &format!("create view w as select ({bytes}::uuid)::varchar h"),
        &format!("create function f() returns varchar as $$({bytes}::uuid)::varchar$$"),
        &format!("create table df (i int, u uuid default {bytes}::uuid)"),
    ] {
        rows(&s, sql).unwrap();
    }
    for sql in [
        &format!("select {bytes}::uuid"),
        &format!("select cast({bytes} as uuid) from s"),
        &format!("select id from s where try_cast({bytes} as uuid) is null"),
        "select * from w",
        "select f()",
        "insert into df (i) values (1)",
    ] {
        let e = rows(&s, sql).unwrap_err();
        assert_eq!(e.code, "001007", "{sql}: {}", e.message);
        assert!(e.message.contains("'TO_UUID'"), "{sql}: {}", e.message);
    }
    for sql in [
        &format!("select md5({bytes}::uuid)"),
        &format!("select bitnot(cast({bytes} as uuid)) from s"),
        &format!("select octet_length({bytes}::uuid)"),
        &format!("select transform([{bytes}], a uuid -> md5(a))"),
    ] {
        rows(&s, sql).unwrap_err();
    }
}

/// The calendar of the zones ends in the year 262142.
#[test]
fn days_added_to_an_instant_near_the_ends() {
    let s = session();
    for (zone, part, amount, from) in [
        ("Asia/Tokyo", "day", 95_026_236, "1970-01-01 23:30:00 +0000"),
        (
            "America/Los_Angeles",
            "day",
            -96_465_292,
            "1970-01-01 00:30:00 +0000",
        ),
        (
            "Pacific/Apia",
            "month",
            3_122_075,
            "1970-01-30 23:30:00 -1100",
        ),
        ("UTC", "week", 12_900_000, "1970-01-01 00:00:00 +0000"),
    ] {
        rows(&s, &format!("alter session set timezone = '{zone}'")).unwrap();
        let sql = format!("select dateadd({part}, {amount}, '{from}'::timestamp_ltz)");
        let e = rows(&s, &sql).unwrap_err();
        assert_eq!(e.code, "SNOWMOCK-0001", "{sql}: {}", e.message);
    }
    // A `DATE` in those years has its midnight in the zone.
    rows(&s, "alter session set timezone = 'Asia/Tokyo'").unwrap();
    for (years, days) in [(260_142, "-95006300"), (-263_000, "96067392")] {
        let date = format!("dateadd(year, {years}, '2000-06-01'::date)");
        let sql = format!("select datediff(day, {date}, '2024-01-01 12:00:00'::timestamp_ltz)");
        assert_eq!(rows(&s, &sql).unwrap(), [days]);
    }
    rows(&s, "alter session set timezone = 'Pacific/Apia'").unwrap();
    let sql = "select dateadd(day, 95795, '2000-01-01 12:00:00 +0000'::timestamp_ltz)::varchar";
    assert_eq!(rows(&s, sql).unwrap(), ["2262-04-12 01:00:00.000 +1300"]);
}

/// The start of the second of the first instant that 64 bits have is before it.
#[test]
fn a_scale_cuts_the_first_instants_of_64_bits() {
    let s = session();
    rows(&s, "alter session set timezone = 'UTC'").unwrap();
    let first = "1677-09-21 00:12:43.2";
    for ty in ["timestamp_ntz", "timestamp_ltz", "timestamp_tz"] {
        rows(&s, &format!("create or replace table t (a {ty}(0))")).unwrap();
        for sql in [
            format!("insert into t values ('{first}')"),
            format!("insert into t select '{first}'::{ty}"),
            format!("insert into t select '{first}'::{ty}::{ty}(0)"),
        ] {
            rows(&s, &sql).unwrap();
        }
        let cut = rows(
            &s,
            "select distinct to_char(a, 'YYYY-MM-DD HH24:MI:SS.FF9') from t",
        );
        assert_eq!(cut.unwrap(), ["1677-09-21 00:12:43.000000000"], "{ty}");
        let kept = rows(&s, &format!("select '{first}'::{ty}(1)::varchar")).unwrap();
        assert!(kept[0].starts_with("1677-09-21 00:12:43.200"), "{kept:?}");
    }
}

/// Recorded 2026-12-28. The tz database has no changes after 2099.
#[test]
fn summer_time_goes_on_after_2099() {
    let s = session();
    rows(&s, "alter session set timezone = 'America/Los_Angeles'").unwrap();
    for (value, want) in [
        (
            "'2099-07-01'::timestamp_ltz",
            "2099-07-01 00:00:00.000 -0700",
        ),
        (
            "'2101-07-01'::timestamp_ltz",
            "2101-07-01 00:00:00.000 -0700",
        ),
        (
            "'2150-07-01'::timestamp_ltz",
            "2150-07-01 00:00:00.000 -0700",
        ),
        (
            "'2150-12-01'::timestamp_ltz",
            "2150-12-01 00:00:00.000 -0800",
        ),
        (
            "convert_timezone('America/New_York', 'UTC', '2100-07-01 12:00:00'::timestamp_ntz)",
            "2100-07-01 16:00:00.000",
        ),
        ("hour(dateadd(month, 6, '2150-01-01'::timestamp_ltz))", "0"),
    ] {
        let sql = format!("select ({value})::varchar");
        assert_eq!(rows(&s, &sql).unwrap(), [want], "{sql}");
    }
}

/// The instant of the wall clock is past the end of 64 bits, and the wall clock there
/// can be too.
#[test]
fn a_time_zone_is_converted_near_the_end_of_the_range() {
    let s = session();
    let zones = "'Pacific/Honolulu', 'Pacific/Pago_Pago'";
    let sql =
        format!("select convert_timezone({zones}, '2262-04-11 23:00:00'::timestamp_ntz)::varchar");
    assert_eq!(rows(&s, &sql).unwrap(), ["2262-04-11 22:00:00.000"]);
    let sql = "select convert_timezone('UTC', 'Asia/Tokyo', \
               '2262-04-11 23:00:00'::timestamp_ntz)::varchar";
    assert_eq!(rows(&s, sql).unwrap(), ["2262-04-12 08:00:00.000"]);
}

/// A literal text of a year after 9999 is a timestamp, as a `DATE` of it is (recorded
/// 2027-01-01, #1600). A column of such texts is not.
#[test]
fn a_literal_of_a_year_after_9999_is_a_timestamp() {
    let s = session();
    for (sql, want) in [
        (
            "try_to_timestamp('10000-01-01')",
            "10000-01-01 00:00:00.000",
        ),
        (
            "try_to_timestamp_ntz('99999-12-31 23:59:59.123456789')",
            "99999-12-31 23:59:59.123",
        ),
        ("try_to_timestamp('10000-1-1')", "10000-01-01 00:00:00.000"),
        (
            "try_to_timestamp(' 010000-01-01')",
            "10000-01-01 00:00:00.000",
        ),
        (
            "try_to_timestamp('10000-01-01T10:11:12+02:00')",
            "10000-01-01 10:11:12.000",
        ),
        (
            "try_to_timestamp_tz('10000-01-01 10:11:12 +02:00')",
            "10000-01-01 10:11:12.000 +0200",
        ),
        (
            "try_to_timestamp_ltz('10000-07-01 10:11:12')",
            "10000-07-01 10:11:12.000 -0700",
        ),
        (
            "try_cast('10000-01-01' as timestamp)",
            "10000-01-01 00:00:00.000",
        ),
        ("to_timestamp('10000-01-01')", "10000-01-01 00:00:00.000"),
        ("'10000-01-01'::timestamp", "10000-01-01 00:00:00.000"),
        (
            "'10000-01-01'::timestamp_ltz",
            "10000-01-01 00:00:00.000 -0800",
        ),
        // Neither of these is one on Snowflake.
        ("try_to_timestamp('10000-01-01 ')", "NULL"),
        ("try_to_timestamp('-1-01-01')", "NULL"),
        ("try_to_timestamp('10000-02-30')", "NULL"),
    ] {
        let sql = format!("select ({sql})::varchar");
        assert_eq!(rows(&s, &sql).unwrap(), [want], "{sql}");
    }
    // The text that an error shows is the one that was written.
    for text in ["10000-02-30", "20240115-1011", "10000000-01-01"] {
        for ty in ["timestamp", "timestamp_ltz", "timestamp_tz"] {
            let sql = format!("select '{text}'::{ty}");
            let error = rows(&s, &sql).unwrap_err();
            let want = format!("Timestamp '{text}' is not recognized");
            assert_eq!(error.message, want, "{sql}");
        }
    }
    let column = "select try_to_timestamp(x)::varchar from \
                  (select '10000-01-01' x union all select '2024-01-01') order by 1";
    assert_eq!(
        rows(&s, column).unwrap(),
        ["2024-01-01 00:00:00.000", "NULL"]
    );
    // A format of the session reads its own text, which can look like such a year.
    let format = "alter session set timestamp_input_format = 'YYYYMM-DD'";
    rows(&s, format).unwrap();
    for sql in ["'202401-15'::timestamp", "try_to_timestamp('202401-15')"] {
        let sql = format!("select ({sql})::varchar");
        let got = rows(&s, &sql).unwrap();
        assert_eq!(got, ["2024-01-15 00:00:00.000"], "{sql}");
    }
}
