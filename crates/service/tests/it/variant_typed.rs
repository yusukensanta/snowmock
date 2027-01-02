//! Dates, times, timestamps and binary inside a `VARIANT`, with the answers
//! that Snowflake gave on 2026-12-25 (docs/internals/semi-structured.md).

#![allow(clippy::unwrap_used, clippy::panic, missing_docs)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// A session in Los Angeles with the table `td`, which has a value of each type.
fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let login = || {
        svc.login(
            &Credentials {
                account: Some("acme".into()),
                user: Some("alice".into()),
            },
            &RequestedContext {
                database: Some("db".into()),
                schema: Some("public".into()),
                ..RequestedContext::default()
            },
        )
        .unwrap()
        .session_token
    };
    svc.execute(&login(), "create database db").unwrap();
    let token = login();
    for sql in [
        "alter session set timezone = 'America/Los_Angeles'",
        "create table td (d variant, t variant, n variant, z variant, l variant, b variant)",
        "insert into td select to_variant('2024-02-29'::date), to_variant('01:02:03.5'::time), to_variant('2024-02-29 01:02:03.5'::timestamp_ntz), to_variant('2024-02-29 01:02:03.5 +0100'::timestamp_tz), to_variant('2024-02-29 01:02:03.5'::timestamp_ltz), to_variant('00FF'::binary)",
    ] {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    (svc, token)
}

/// The rows of `sql`, `;` between them and `|` between cells (`-`: NULL), with
/// JSON on one line; or the error's code and message.
fn answer(svc: &Service, token: &str, sql: &str) -> String {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => return format!("{} {}", e.error.code, e.error.message),
    };
    let cell = |v: &Value| match v {
        Value::Null => "-".to_string(),
        Value::Text(t) => t.replace("\n  ", "").replace('\n', ""),
        Value::Boolean(b) => if *b { "T" } else { "F" }.to_string(),
        other => format!("{other:?}"),
    };
    let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join("|");
    out.rows.iter().map(row).collect::<Vec<_>>().join(";")
}

fn check(statements: &[(&str, &str)]) {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for (sql, want) in statements {
        let got = answer(&svc, &token, sql);
        if got != *want {
            wrong.push(format!("{sql}\n   got  {got}\n   want {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn values_keep_their_type() {
    check(&[
        (
            "select d, t, n, z, l, b from td",
            r#""2024-02-29"|"01:02:03"|"2024-02-29 01:02:03.500"|"2024-02-29 01:02:03.500 +0100"|"2024-02-29 01:02:03.500 -0800"|"00FF""#,
        ),
        (
            "select typeof(d), typeof(t), typeof(n), typeof(z), typeof(l), typeof(b) from td",
            "DATE|TIME|TIMESTAMP_NTZ|TIMESTAMP_TZ|TIMESTAMP_LTZ|BINARY",
        ),
        (
            "select d::array, to_json(n), to_json(object_construct('d', d, 'b', b)), to_json(array_construct('2024-02-29 01:02:03.5'::timestamp_ltz)) from td",
            r#"["2024-02-29"]|"2024-02-29 01:02:03.500"|{"b":"00FF","d":"2024-02-29"}|["2024-02-29 01:02:03.500 -0800"]"#,
        ),
        (
            "select typeof(get(array_construct(d), 0)), typeof(get(parse_json(to_json(array_construct(d))), 0)), coalesce(d, 'x'), d || 'x' from td",
            "DATE|VARCHAR|2024-02-29|2024-02-29x",
        ),
        (
            "select to_variant('2024-02-29 01:02:03.123456789'::timestamp_ntz)::timestamp_ntz = '2024-02-29 01:02:03.123456789'::timestamp_ntz, to_variant('01:02:03.123456789'::time), to_variant('12024-02-29'::date), to_variant('0001-01-01'::date)",
            r#"T|"01:02:03"|"12024-02-29"|"0001-01-01""#,
        ),
        (
            "select 'NaN'::float::variant, 'inf'::float::variant, typeof('NaN'::float::variant)",
            "NaN|Infinity|DOUBLE",
        ),
        (
            "select parse_json('@d1')",
            "100069 Error parsing JSON: invalid character outside of a string: '@', pos 1",
        ),
    ]);
}

#[test]
fn only_timestamps_are_cast_to_each_other() {
    check(&[
        (
            "select d::date::varchar, t::time::varchar, n::timestamp_ntz::varchar, l::timestamp_ltz::varchar, b::binary::varchar from td",
            "2024-02-29|01:02:03|2024-02-29 01:02:03.500|2024-02-29 01:02:03.500 -0800|00FF",
        ),
        (
            "select d::varchar, t::varchar, n::varchar, z::varchar, l::varchar, b::varchar from td",
            "2024-02-29|01:02:03|2024-02-29 01:02:03.500|2024-02-29 01:02:03.500 +0100|2024-02-29 01:02:03.500 -0800|00FF",
        ),
        (
            "select n::timestamp_ltz::varchar, z::timestamp_ntz::varchar, z::timestamp_ltz::varchar, l::timestamp_ntz::varchar from td",
            "2024-02-29 01:02:03.500 -0800|2024-02-29 01:02:03.500|2024-02-28 16:02:03.500 -0800|2024-02-29 01:02:03.500",
        ),
        // To TIMESTAMP_TZ, at the session's offset.
        (
            "select to_variant(n::timestamp_tz), to_variant(l::timestamp_tz), to_variant(z::timestamp_tz), to_variant(parse_json('1700000000')::timestamp_tz) from td",
            r#""2024-02-29 01:02:03.500 -0800"|"2024-02-29 01:02:03.500 -0800"|"2024-02-29 01:02:03.500 +0100"|"2023-11-14 14:13:20.000 -0800""#,
        ),
        (
            "select d::timestamp_ntz from td",
            "100071 Failed to cast variant value \"2024-02-29\" to TIMESTAMP_NTZ",
        ),
        (
            "select d::timestamp_ltz from td",
            "100071 Failed to cast variant value \"2024-02-29\" to TIMESTAMP_LTZ",
        ),
        (
            "select d::timestamp_tz from td",
            "100071 Failed to cast variant value \"2024-02-29\" to TIMESTAMP_TZ",
        ),
        (
            "select d::time from td",
            "100071 Failed to cast variant value \"2024-02-29\" to TIME",
        ),
        (
            "select n::date from td",
            "100071 Failed to cast variant value \"2024-02-29 01:02:03.500\" to DATE",
        ),
        (
            "select n::time from td",
            "100071 Failed to cast variant value \"2024-02-29 01:02:03.500\" to TIME",
        ),
        (
            "select z::date from td",
            "100071 Failed to cast variant value \"2024-02-29 01:02:03.500 +0100\" to DATE",
        ),
        (
            "select l::date from td",
            "100071 Failed to cast variant value \"2024-02-29 01:02:03.500 -0800\" to DATE",
        ),
        (
            "select t::timestamp_ntz from td",
            "100071 Failed to cast variant value \"01:02:03\" to TIMESTAMP_NTZ",
        ),
        (
            "select t::date from td",
            "100071 Failed to cast variant value \"01:02:03\" to DATE",
        ),
        (
            "select b::int from td",
            "100071 Failed to cast variant value \"00FF\" to FIXED",
        ),
        (
            "select b::date from td",
            "100071 Failed to cast variant value \"00FF\" to DATE",
        ),
        (
            "select d::binary from td",
            "100071 Failed to cast variant value \"2024-02-29\" to BINARY",
        ),
        (
            "select d::boolean from td",
            "100071 Failed to cast variant value \"2024-02-29\" to BOOLEAN",
        ),
        (
            "select n::float from td",
            "100071 Failed to cast variant value \"2024-02-29 01:02:03.500\" to REAL",
        ),
        (
            "select d + 1 from td",
            "100071 Failed to cast variant value \"2024-02-29\" to REAL",
        ),
    ]);
}

#[test]
fn values_of_two_types_are_never_equal() {
    check(&[
        (
            "select l = n, l = z, n = z, d = n, l > n, d < n, t < d, b > d from td",
            "F|F|F|F|F|F|T|T",
        ),
        (
            "select d = '2024-02-29'::date, n = '2024-02-29 01:02:03.5'::timestamp_ntz, z = '2024-02-29 01:02:03.5 +0100'::timestamp_tz, l = '2024-02-29 01:02:03.5'::timestamp_ltz, t = '01:02:03.5'::time from td",
            "T|T|T|T|T",
        ),
        (
            "select z = '2024-02-29 00:02:03.5 +0000'::timestamp_tz::variant, z = '2024-02-29 00:02:03.5 +0000'::timestamp_tz from td",
            "T|T",
        ),
        (
            "select d = 1, d = 'x', parse_json('\"2024-02-29\"') = d::date from td",
            "F|F|T",
        ),
        (
            "select d = '2024-02-29'::timestamp_ntz from td",
            "100071 Failed to cast variant value \"2024-02-29\" to TIMESTAMP_NTZ",
        ),
        (
            "select n = '2024-02-29'::date from td",
            "100071 Failed to cast variant value \"2024-02-29 01:02:03.500\" to DATE",
        ),
        (
            "select min(d), max(n) from td",
            r#""2024-02-29"|"2024-02-29 01:02:03.500""#,
        ),
        (
            "select array_contains('2024-02-29'::date::variant, array_construct(d)), array_contains('2024-02-29'::variant, array_construct(d)) from td",
            "T|F",
        ),
    ]);
}

#[test]
fn functions_ask_for_a_type_and_give_it() {
    check(&[
        (
            "select is_date(d), is_date_value(d), is_date(n), is_timestamp_ntz(n), is_timestamp_ltz(l), is_timestamp_tz(z), is_timestamp_ntz(l), is_time(t), is_binary(b), is_date(null), is_varchar(d), is_date(parse_json('\"2024-01-01\"')) from td",
            "T|T|F|T|T|T|F|T|T|-|F|F",
        ),
        (
            "select as_date(d)::varchar, as_date(n), as_time(t)::varchar, as_timestamp_ntz(n)::varchar, as_timestamp_ltz(l)::varchar, to_variant(as_timestamp_tz(z)), as_binary(b)::varchar, as_date(parse_json('\"2024-01-01\"')) from td",
            "2024-02-29|-|01:02:03|2024-02-29 01:02:03.500|2024-02-29 01:02:03.500 -0800|\"2024-02-29 01:02:03.500 +0100\"|00FF|-",
        ),
        (
            "select date_trunc('month', n) from td",
            "002016 SQL compilation error: Function DATE_TRUNC does not support VARIANT argument type",
        ),
        (
            "select year(d) from td",
            "002016 SQL compilation error: Function EXTRACT does not support VARIANT argument type",
        ),
    ]);
}

/// Recorded on Snowflake 2027-01-01 (#1300): neither is made.
#[test]
fn no_view_or_function_has_an_object_agg_of_a_text() {
    let (svc, token) = session();
    for sql in [
        "create view v as select object_agg('k', 's') o",
        "create function f() returns variant as 'select object_agg(''k'', ''s'')'",
        "create function f() returns object as 'select object_agg(''k'', ''s'')'",
        "create function f(s varchar) returns object as 'select object_agg(''k'', s)'",
    ] {
        let answer = answer(&svc, &token, sql);
        assert!(answer.starts_with("001044"), "{sql}: {answer}");
    }
    for sql in [
        "create view v as select object_agg('k', 1) o",
        "create function f() returns object as 'select object_agg(''k'', 1)'",
        "create function g(x variant) returns object as 'select object_agg(''k'', x)'",
        // Snowflake takes a date as the key, so the view is made.
        "create view w as select object_agg(current_date, 1) o",
    ] {
        let answer = answer(&svc, &token, sql);
        assert!(!answer.starts_with('0'), "{sql}: {answer}");
    }
}

#[test]
fn values_meet_other_types() {
    let (svc, token) = session();
    let code = |sql: &str| {
        let answer = answer(&svc, &token, sql);
        answer.split(' ').next().unwrap_or_default().to_string()
    };
    for (sql, want) in [
        ("select to_json('2024-02-29'::date)", "001044"),
        ("select object_agg('k', '2024-02-29'::date)", "001044"),
        // A text is no `VARIANT` (recorded 2027-01-01, #1300).
        ("select object_agg('k', 's')", "001044"),
        (
            "select object_agg('k', coalesce(to_variant(1), 's'))",
            "001044",
        ),
        ("select object_agg('k', getvariable('unset'))", "001044"),
        (
            "select object_agg(column1, column2) from values ('a', 'b')",
            "001044",
        ),
        (
            "select object_agg(column1, column2) over () from values ('a', 'b')",
            "001044",
        ),
        (
            "select object_agg(column1, column2) from values ('a', 'b') where false",
            "001044",
        ),
        (
            "select array_contains('2024-02-29'::date, array_construct('2024-02-29'::date))",
            "001044",
        ),
        ("select '2024-02-29'::date::object", "001007"),
        ("select coalesce(d, '00'::binary) from td", "001038"),
        ("select b = '00FF'::binary from td", "001038"),
        ("select coalesce(d, '01:00'::time) from td", "100071"),
        ("select sum(d) from td", "100071"),
        (
            "select d from td union all select '2024-01-01'::date",
            "001790",
        ),
        (
            "create table te (d date, n timestamp_ntz, l timestamp_ltz, t time)",
            "Table",
        ),
        ("insert into te (d) select n from td", "100071"),
        ("insert into td (d) select '2024-02-29'::date", "002023"),
    ] {
        assert_eq!(code(sql), want, "{sql}");
    }
    check(&[
        (
            "select coalesce(d, '2024-01-01'::date)::varchar, array_to_string(array_construct('2024-02-29'::date, '00FF'::binary), ',') from td",
            "2024-02-29|2024-02-29,00FF",
        ),
        (
            "select to_json(array_agg('2024-02-29 01:02:03.5'::timestamp_ltz))",
            r#"["2024-02-29 01:02:03.500 -0800"]"#,
        ),
        (
            "select f.value, typeof(f.value) from td, lateral flatten(array_construct(d, b)) f order by f.index",
            r#""2024-02-29"|DATE;"00FF"|BINARY"#,
        ),
        (
            "select count(*) from td where l in ('2024-02-29 01:02:03.5'::timestamp_ltz)",
            "Number { unscaled: 1, scale: 0 }",
        ),
        (
            "create table te (d date, n timestamp_ntz, l timestamp_ltz, t time)",
            "Table TE successfully created.",
        ),
        (
            "insert into te select d, n, l, t from td",
            "Number { unscaled: 1, scale: 0 }",
        ),
        (
            "select d::varchar, n::varchar, l::varchar, t::varchar from te",
            "2024-02-29|2024-02-29 01:02:03.500|2024-02-29 01:02:03.500 -0800|01:02:03",
        ),
        (
            "select n, d from td group by n, d",
            r#""2024-02-29 01:02:03.500"|"2024-02-29""#,
        ),
    ]);
}

#[test]
fn a_timestamp_ltz_beside_a_date_is_printed_in_the_sessions_zone() {
    let want = r#""2024-02-29 01:02:03.500 -0800"|TIMESTAMP_LTZ"#;
    check(&[
        (
            "select x, typeof(x) from (select to_variant(coalesce('2024-02-29 01:02:03.5'::timestamp_ltz, '2024-01-01'::date)) x)",
            want,
        ),
        (
            "select to_variant(x), typeof(to_variant(x)) from (select '2024-02-29 01:02:03.5'::timestamp_ltz x union all select '2024-01-01'::date) order by x",
            r#""2024-01-01 00:00:00.000 -0800"|TIMESTAMP_LTZ;"2024-02-29 01:02:03.500 -0800"|TIMESTAMP_LTZ"#,
        ),
        (
            "select to_json(array_agg(x) within group (order by x)) from (select '2024-02-29 01:02:03.5'::timestamp_ltz x union all select '2024-01-01'::date)",
            r#"["2024-01-01 00:00:00.000 -0800","2024-02-29 01:02:03.500 -0800"]"#,
        ),
        (
            "alter session set timezone = 'Africa/Monrovia'",
            "Statement executed successfully.",
        ),
        // 44 minutes and 30 seconds.
        (
            "select to_variant('1970-01-01 00:00:00'::timestamp_ltz)",
            r#""1970-01-01 00:00:00.000 -0044""#,
        ),
    ]);
}

#[test]
fn a_variant_beside_a_timestamp_tz_becomes_one() {
    check(&[(
        "select to_variant(coalesce(z, '2024-01-01 00:00:00 +0100'::timestamp_tz)), to_variant(iff(false, '2024-01-01 00:00:00 +0100'::timestamp_tz, n)) from td",
        r#""2024-02-29 01:02:03.500 +0100"|"2024-02-29 01:02:03.500 -0800""#,
    )]);
}

#[test]
fn functions_of_text_read_dates_and_refuse_binary() {
    check(&[
        (
            "select parse_json('2024-01-01'::date)",
            "100069 Error parsing JSON: garbage in the numeric literal: 2024-01-01 , pos 11",
        ),
        (
            "select to_json(split('2024-01-02'::date, '-')), to_json(strtok_to_array('2024-01-02'::date, '-'))",
            r#"["2024","01","02"]|["2024","01","02"]"#,
        ),
    ]);
    let (svc, token) = session();
    for sql in [
        "select parse_json('3132'::binary)",
        "select split('00FF'::binary, '0')",
    ] {
        assert!(answer(&svc, &token, sql).starts_with("001044 "), "{sql}");
    }
}

#[test]
fn the_first_branch_of_a_set_operation_decides() {
    check(&[
        (
            "create table ex (x binary, s varchar(2), n int, v variant, d date)",
            "Table EX successfully created.",
        ),
        (
            "insert into ex select '50'::binary, '50', 1, parse_json('\"50\"'), '2024-01-01'::date",
            "Number { unscaled: 1, scale: 0 }",
        ),
        ("select s from ex union all select v from ex", "50;50"),
        ("select s from ex union select v from ex", "50"),
        ("select s from ex except select v from ex", ""),
        (
            "select s from ex union all select v from ex union all select s from ex",
            "50;50;50",
        ),
        (
            "select b from (select true b union all select parse_json('false')) order by b desc",
            "T;F",
        ),
        (
            "select d::varchar from (select d from ex union all select v from ex) order by d",
            "1970-01-01;2024-01-01",
        ),
        (
            "select v::date::varchar from (select v::date v from ex union all select v from ex)",
            "1970-01-01;1970-01-01",
        ),
        (
            "select typeof(r) from (select n r from ex union all select v from ex) order by 1",
            "INTEGER;VARCHAR",
        ),
        (
            "select typeof(r) from (select 1.5::float r union all select v from ex) order by 1",
            "DOUBLE;VARCHAR",
        ),
        ("select v from ex except select n from ex", "\"50\""),
        ("select v from ex except select null", "\"50\""),
        ("select n from ex intersect select parse_json('1')", "1"),
    ]);
}

#[test]
fn a_variant_and_a_type_it_does_not_mix_with() {
    let (svc, token) = session();
    for sql in [
        "create table ex (x binary, s varchar(2), n int, v variant, d date)",
        "insert into ex select '50'::binary, '50', 1, parse_json('\"50\"'), '2024-01-01'::date",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    for (sql, later, before) in [
        (
            "select v from ex except select s from ex",
            "VARCHAR(2)",
            "VARIANT",
        ),
        (
            "select v from ex intersect select d from ex",
            "DATE",
            "VARIANT",
        ),
        (
            "select x from ex except select v from ex",
            "VARIANT",
            "BINARY(8388608)",
        ),
        (
            "select v from ex intersect select x from ex",
            "BINARY(8388608)",
            "VARIANT",
        ),
        (
            "select v from ex union all select '2024-01-01'::date",
            "DATE",
            "VARIANT",
        ),
        (
            "select v from ex union all select s from ex",
            "VARCHAR(2)",
            "VARIANT",
        ),
        (
            "select null union all select v from ex union all select s from ex",
            "VARCHAR(2)",
            "VARIANT",
        ),
    ] {
        assert_eq!(
            answer(&svc, &token, sql),
            format!(
                "001790 SQL compilation error:\ninconsistent data type for result columns for set operator input branches, expected {later}, got {before}"
            ),
            "{sql}"
        );
    }
    let not = |value: &str, got: &str, expected: &str| {
        format!(
            "001038 SQL compilation error:\nCan not convert parameter '{value}' of type [{got}] into expected type [{expected}]"
        )
    };
    for (sql, want) in [
        ("select count(*) from ex where v in (select x from ex)", not("ANY(SELECT ...)", "BINARY(8388608)", "VARIANT")),
        ("select count(*) from ex where x in (select v from ex)", not("ANY(SELECT ...)", "VARIANT", "BINARY(8388608)")),
        ("select lag(x, 1, v) over (order by n) from ex", not("EX.V", "VARIANT", "BINARY(8388608)")),
        ("select lag(v, 1, x) over (order by n) from ex", not("EX.X", "BINARY(8388608)", "VARIANT")),
        ("select concat(v, x) from ex", "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'CONCAT': (VARIANT, BINARY(8388608))".to_string()),
        ("select v like x from ex", "001044 SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'LIKE': (VARIANT, BINARY(8388608))".to_string()),
    ] {
        assert_eq!(answer(&svc, &token, sql), want, "{sql}");
    }
}

#[test]
fn what_is_above_a_set_operation_sees_its_variant() {
    check(&[
        (
            "select r from (select 10 r union all select parse_json('9')) order by r",
            "9;10",
        ),
        (
            "select max(r), min(r) from (select 10 r union all select parse_json('9'))",
            "10|9",
        ),
        (
            "select sum(r) from (select 10 r union all select parse_json('9'))",
            "SNOWMOCK-0001 calculating with a column that starts as a number and is a VARIANT in a later branch of a UNION, EXCEPT or INTERSECT (write the first as x::VARIANT) is not supported by snowmock yet",
        ),
        (
            "with q as (select 1 r union all select parse_json('1e0')) select count(*)::varchar from q group by r",
            "2",
        ),
        (
            "select count(*)::varchar from (select distinct r from (select 1 r union all select parse_json('1e0')))",
            "1",
        ),
        (
            "select coalesce(r, 0) from (select 10 r union all select parse_json('9')) where r = 10",
            "SNOWMOCK-0001 calculating with a column that starts as a number and is a VARIANT in a later branch of a UNION, EXCEPT or INTERSECT (write the first as x::VARIANT) is not supported by snowmock yet",
        ),
        (
            "select abs(q) from (select r q from (select 10 r union all select parse_json('9.5')))",
            "SNOWMOCK-0001 calculating with a column that starts as a number and is a VARIANT in a later branch of a UNION, EXCEPT or INTERSECT (write the first as x::VARIANT) is not supported by snowmock yet",
        ),
        (
            "select distinct a.r::int from (select '5'::variant r) a, (select 10 r union all select parse_json('9.5')) b",
            "Number { unscaled: 5, scale: 0 }",
        ),
        (
            "select nvl(r, 0) from (select 10 r union all select parse_json('null'))",
            "SNOWMOCK-0001 calculating with a column that starts as a number and is a VARIANT in a later branch of a UNION, EXCEPT or INTERSECT (write the first as x::VARIANT) is not supported by snowmock yet",
        ),
        (
            "select coalesce(r, 0), abs(r) from (select 10::variant r union all select parse_json('9.5')) order by r",
            "9.5|Float(9.5);10|Float(10.0)",
        ),
        (
            "select r + 1 from (select 10 r union all select parse_json('9')) where r = 10",
            "SNOWMOCK-0001 calculating with a column that starts as a number and is a VARIANT in a later branch of a UNION, EXCEPT or INTERSECT (write the first as x::VARIANT) is not supported by snowmock yet",
        ),
        (
            "select sum(r), max(r + 1) from (select parse_json('9') r union all select 10)",
            "Float(19.0)|Float(11.0)",
        ),
        (
            "select row_number() over (order by r)::varchar, r from (select 10 r union all select parse_json('9')) order by r",
            "1|9;2|10",
        ),
    ]);
}

#[test]
fn a_set_operation_casts_to_its_first_branch() {
    check(&[
        (
            "create table ex (o object, s varchar(2), n int, v variant)",
            "Table EX successfully created.",
        ),
        (
            "insert into ex select {'a':1}, '50', 1, parse_json('5')",
            "Number { unscaled: 1, scale: 0 }",
        ),
        (
            "select typeof(r), r from (select n r from ex intersect select parse_json('1'))",
            "INTEGER|1",
        ),
        (
            "select r from (select n r from ex except select parse_json('2')) where r = 1",
            "1",
        ),
        ("select true except select parse_json('\"true\"')", ""),
        ("select true intersect select parse_json('\"true\"')", "T"),
        (
            "select true except select parse_json('\"abc\"')",
            "100071 Failed to cast variant value \"abc\" to BOOLEAN",
        ),
        (
            "select s from ex union all select parse_json('[1]')",
            "100078 String '[1]' is too long and would be truncated",
        ),
        (
            "select 'a' r union all select parse_json('\"bcd\"')",
            "100078 String 'bcd' is too long and would be truncated",
        ),
        (
            "select to_json(r) from (select [1] r union all select parse_json('5')) order by 1",
            "[1];[5]",
        ),
        ("select [5] r intersect select parse_json('5')", "[5]"),
        (
            "select to_json(r) from (select {'a':1} r union all select parse_json('{\"b\":2}')) order by 1",
            "{\"a\":1};{\"b\":2}",
        ),
        (
            "select {'a':1} r except select parse_json('5')",
            "100071 Failed to cast variant value 5 to OBJECT",
        ),
        (
            "select o from ex union all select v from ex",
            "100071 Failed to cast variant value 5 to OBJECT",
        ),
    ]);
}

#[test]
fn set_operations_of_set_operations_see_their_variant() {
    const THREE: &str =
        "(select 10 r union all select parse_json('9.5') union all select parse_json('2'))";
    const TWO: &str = "(select 10 r union all select parse_json('9.5'))";
    const REFUSED: &str = "SNOWMOCK-0001 calculating with a column that starts as a number and is a VARIANT in a later branch of a UNION, EXCEPT or INTERSECT (write the first as x::VARIANT) is not supported by snowmock yet";
    let (svc, t) = session();
    for (sql, want) in [
        (format!("select r from {THREE} order by r"), "2;9.5;10"),
        (format!("select max(r), min(r) from {THREE}"), "10|2"),
        (
            "select count(*) from (select 10 r union select parse_json('10.0') union select parse_json('1e1'))".into(),
            "Number { unscaled: 1, scale: 0 }",
        ),
        (
            format!("with q as {TWO} select max(r) from (select r from q union all select r from q)"),
            "10",
        ),
        (
            "select max(r) from ((select 10 r intersect select parse_json('10')) union all select parse_json('9.5'))".into(),
            "10",
        ),
        (format!("select r from {THREE} where r = 10"), "10"),
        (format!("select abs((select min(r) from {TWO}))"), REFUSED),
        (format!("select coalesce((select min(r) from {TWO}), 0)"), REFUSED),
        (format!("select iff(true, (select min(r) from {TWO}), 0)"), REFUSED),
        (format!("select round((select min(r) from {TWO}), 1)"), REFUSED),
        (format!("select abs(coalesce(r, r)) from {TWO}"), REFUSED),
        (
            format!("select a.m, b.m from (select max(r) m from {TWO} q) a, (select sum(r::float) m from (select 1.5 r) q) b"),
            "10|Float(1.5)",
        ),
        (
            format!("select coalesce(q.r, 5) from (select count(*) r from {TWO} q where q.r > 1) q"),
            "Number { unscaled: 2, scale: 0 }",
        ),
    ] {
        assert_eq!(answer(&svc, &t, &sql), want, "{sql}");
    }
}

/// Recorded 2026-12-26.
#[test]
fn greatest_and_least_order_as_order_by() {
    check(&[
        (
            "select greatest(parse_json('1'), parse_json('\"a\"'), parse_json('true'))",
            "\"a\"",
        ),
        (
            "select least(parse_json('1'), parse_json('\"a\"'), parse_json('true'))",
            "true",
        ),
        (
            "select greatest(parse_json('null'), parse_json('5')), greatest(parse_json('5'), null)",
            "null|-",
        ),
        (
            "select greatest(parse_json('1.0'), parse_json('1e0')), least(parse_json('9'), 10, 3.5)",
            "1|3.5",
        ),
        (
            "select typeof(greatest(parse_json('1'), 2)), greatest(parse_json('1'))",
            "INTEGER|1",
        ),
        (
            "select greatest(parse_json('5'), 'a'), least(parse_json('5'), 'a')",
            "a|5",
        ),
        (
            "select greatest(d, '2024-03-01'::date)::varchar from td",
            "2024-03-01",
        ),
        (
            "select greatest([1, 2], [3]), greatest({'a':1}, {'b':1})",
            "[3]|{\"a\": 1}",
        ),
        ("select greatest(parse_json('1'), [1])", "[1]"),
        (
            "select greatest([1], o) from (select object_construct() o)",
            "001038 SQL compilation error:\nCan not convert parameter 'O' of type [OBJECT] into expected type [ARRAY]",
        ),
        (
            "select greatest(b, x'01') from td",
            "001038 SQL compilation error:\nCan not convert parameter 'X'01'' of type [BINARY(1)] into expected type [VARIANT]",
        ),
    ]);
}

/// Recorded 2026-12-26.
#[test]
fn rollup_cube_and_grouping_sets_take_variants() {
    check(&[
        (
            "create table g (v variant, k varchar, n int)",
            "Table G successfully created.",
        ),
        (
            "insert into g select parse_json(column1), column2, column3 from values ('1', 'a', 1), ('1.0', 'b', 2), ('null', 'a', 4), (null, 'a', 8), ('\"x\"', 'b', 16)",
            "Number { unscaled: 5, scale: 0 }",
        ),
        (
            "select v is null, typeof(v), sum(n)::varchar, grouping(v)::varchar from g group by rollup(v) order by 4, 1, 2",
            "F|INTEGER|3|0;F|NULL_VALUE|4|0;F|VARCHAR|16|0;T|-|8|0;T|-|31|1",
        ),
        (
            "select typeof(v), k, sum(n)::varchar s, grouping(v)::varchar gv, grouping(k)::varchar gk from g group by cube(v, k) order by gv, gk, s, k",
            "INTEGER|a|1|0|0;VARCHAR|b|16|0|0;INTEGER|b|2|0|0;NULL_VALUE|a|4|0|0;-|a|8|0|0;VARCHAR|-|16|0|1;INTEGER|-|3|0|1;NULL_VALUE|-|4|0|1;-|-|8|0|1;-|a|13|1|0;-|b|18|1|0;-|-|31|1|1",
        ),
        (
            "select v:a, k, count(*)::varchar from g group by grouping sets ((v:a), (k), ()) order by 3, 2",
            "-|b|2;-|a|3;-|-|5;-|-|5",
        ),
        (
            "select sum(n)::varchar from g group by rollup(v) having grouping(v) = 1",
            "31",
        ),
        (
            "select max(v), k from g group by rollup(k) order by k",
            "null|a;\"x\"|b;null|-",
        ),
        (
            "select x.v v2, count(*)::varchar c from g x group by grouping sets ((x.v), ()) order by c, v2",
            "\"x\"|1;null|1;-|1;1|2;-|5",
        ),
        (
            "select v:a::int, sum(n) from g group by rollup(v:a::int) having grouping(v:a::int) = 1",
            "-|Number { unscaled: 31, scale: 0 }",
        ),
        (
            "select grouping(v)::varchar, max(k), grouping(k, v)::varchar from g where v = 'x' group by v, k",
            "0|b|0",
        ),
        (
            "select avg(n)::varchar, grouping(k)::varchar from g group by rollup(k) order by 2, 1",
            "4.333333|0;9.000000|0;6.200000|1",
        ),
    ]);
}

/// Recorded 2026-12-26.
#[test]
fn an_array_or_object_first_decides_about_a_conditional() {
    const FROM: &str =
        "from (select [1] a, {'a':1} o, null n, parse_json('5') v, parse_json('{\"b\":5}') w)";
    let (svc, t) = session();
    for (exprs, want) in [
        ("coalesce(a, v), nvl(a, v)", "[1]|[1]"),
        (
            "greatest(v, a, 'x'), greatest(1, v, a, 'x'), least(v, a, 'x')",
            "x|x|5",
        ),
        (
            "case when 1 = 1 then a else o end",
            "001038 SQL compilation error:\nCan not convert parameter 'O' of type [OBJECT] into expected type [ARRAY]",
        ),
        ("case when 1 = 2 then a when 1 = 1 then v else 1 end", "[5]"),
        (
            "coalesce(a, v, o), coalesce(a, v, 1), coalesce(1, v, a)",
            "[1]|[1]|1",
        ),
        (
            "coalesce(n, iff(false, a, n), v, 1), case when 1 = 1 then o when 1 = 2 then v else 1 end",
            "[5]|{\"a\": 1}",
        ),
        (
            "coalesce(a, v, 'x')",
            "001038 SQL compilation error:\nCan not convert parameter 'CAST(V AS VARCHAR)' of type [VARCHAR(134217728)] into expected type [ARRAY]",
        ),
        (
            "iff(true, a, 1)",
            "001038 SQL compilation error:\nCan not convert parameter '1' of type [NUMBER(1,0)] into expected type [ARRAY]",
        ),
        (
            "coalesce(1, a, v)",
            "001038 SQL compilation error:\nCan not convert parameter 'A' of type [ARRAY] into expected type [NUMBER(1,0)]",
        ),
        (
            "greatest(1, a, v)",
            "001038 SQL compilation error:\nCan not convert parameter 'A' of type [ARRAY] into expected type [NUMBER(1,0)]",
        ),
        (
            "greatest([1], 1)",
            "001038 SQL compilation error:\nCan not convert parameter '1' of type [NUMBER(1,0)] into expected type [ARRAY]",
        ),
        (
            "iff(false, a, v), case when false then a else v end, decode(1, 2, a, v)",
            "[5]|[5]|[5]",
        ),
        (
            "coalesce(n, v, a), iff(false, a, n), coalesce(n, a, v)",
            "5|-|[1]",
        ),
        (
            "coalesce(o, w), nvl2(1, o, w), greatest(w, o), least(10, w, a)",
            "{\"a\": 1}|{\"a\": 1}|{\"a\": 1}|10",
        ),
        (
            "greatest(a, v), greatest(a, w, a), greatest(v, o, a)",
            "[5]|[{\"b\": 5}]|[1]",
        ),
        (
            "iff(false, o, v)",
            "100071 Failed to cast variant value 5 to OBJECT",
        ),
        (
            "greatest(10, a)",
            "001038 SQL compilation error:\nCan not convert parameter 'A' of type [ARRAY] into expected type [NUMBER(2,0)]",
        ),
        (
            "greatest(v, 'a', o)",
            "001038 SQL compilation error:\nCan not convert parameter 'O' of type [OBJECT] into expected type [VARCHAR(134217728)]",
        ),
    ] {
        let sql = format!("select {exprs} {FROM}");
        assert_eq!(answer(&svc, &t, &sql).replace("{  ", "{"), want, "{exprs}");
    }
}

#[test]
fn a_repeated_key_is_one_key() {
    check(&[
        (
            "create table r (v variant, k varchar, n int)",
            "Table R successfully created.",
        ),
        (
            "insert into r select parse_json(column1), column2, column3 from values ('{\"a\":1}', 'x', 1), ('{\"a\":1}', 'y', 2)",
            "Number { unscaled: 2, scale: 0 }",
        ),
        (
            "select v:a x, v:a y, count(*)::varchar, sum(n)::varchar from r group by x, y",
            "1|1|2|3",
        ),
        (
            "select v:a, k, sum(n)::varchar, grouping(v:a)::varchar from r group by v:a, v:a, k, v:a order by k",
            "1|x|1|0;1|y|2|0",
        ),
    ]);
}

/// Recorded 2026-12-26.
#[test]
fn a_timestamp_ltz_is_printed_in_the_zone_of_the_session_that_reads_it() {
    let (svc, t) = session();
    for sql in [
        "create table lz (l variant, a array, o object)",
        "insert into lz select to_variant('2024-02-29 01:02:03.5'::timestamp_ltz), array_construct('2024-02-29 01:02:03.5'::timestamp_ltz, 1), object_construct('k', '2024-02-29 01:02:03.5'::timestamp_ltz)",
        "alter session set timezone = 'Asia/Tokyo'",
    ] {
        svc.execute(&t, sql).unwrap();
    }
    let at = "2024-02-29 18:02:03.500 +0900";
    for (sql, want) in [
        (
            "select l, a, o, max(l) from lz group by l, a, o",
            format!("\"{at}\"|[\"{at}\",1]|{{\"k\": \"{at}\"}}|\"{at}\""),
        ),
        (
            "select l::varchar, l || 'x', get(a, 0)::varchar from lz",
            format!("{at}|{at}x|{at}"),
        ),
        (
            "select to_json(l), to_json(o), a::varchar from lz",
            format!("\"{at}\"|{{\"k\":\"{at}\"}}|[\"{at}\",1]"),
        ),
        ("select array_to_string(a, ',') from lz", format!("{at},1")),
        (
            "select strtok(l, ' ', 3), split(l, ' '), strtok_to_array(l, ' '), split_part(l, ' ', 3) from lz",
            r#"+0900|["2024-02-29","18:02:03.500","+0900"]|["2024-02-29","18:02:03.500","+0900"]|+0900"#
                .to_string(),
        ),
        (
            "select to_json(object_agg(l, 1)), to_json(object_insert(o, l, 1)) from lz group by o, l",
            format!("{{\"{at}\":1}}|{{\"{at}\":1,\"k\":\"{at}\"}}"),
        ),
        (
            "select to_json(object_agg(l, 1) over ()), to_json(object_delete(object_construct(l::varchar, 1), l)) from lz",
            format!("{{\"{at}\":1}}|{{}}"),
        ),
        (
            "select l::object from lz",
            format!("100071 Failed to cast variant value \"{at}\" to OBJECT"),
        ),
        (
            "select coalesce(l, 'x'), upper(l), concat_ws('|', l, 'b'), greatest(l, 'x') from lz",
            format!("{at}|{at}|{at}|b|x"),
        ),
        (
            "select l like '%+0900', l in ('2024-02-29 18:02:03.500 +0900'), length(l)::varchar from lz",
            "T|T|29".to_string(),
        ),
        (
            "select 'a' r union all select l from lz order by 1",
            format!("100078 String '{at}' is too long and would be truncated"),
        ),
        (
            "select s from (select 'a'::varchar s union all select l from lz) order by 1",
            format!("{at};a"),
        ),
        (
            "select f.value::varchar from lz, lateral flatten(a) f where f.index = 0",
            at.to_string(),
        ),
        (
            "select l = to_variant('2024-02-29 18:02:03.5'::timestamp_ltz), l::timestamp_ntz::varchar from lz",
            "T|2024-02-29 18:02:03.500".to_string(),
        ),
    ] {
        assert_eq!(answer(&svc, &t, sql).replace("{  ", "{"), want, "{sql}");
    }
}

/// Recorded 2026-12-26.
#[test]
fn as_number_rounds_to_its_scale() {
    check(&[
        (
            "select as_number(v)::varchar, as_number(v, 5)::varchar, as_number(v, 5, 1)::varchar, as_decimal(v, 10, 2)::varchar from (select parse_json('12.55') v)",
            "13|13|12.6|12.55",
        ),
        (
            "select as_number(1.55::variant, 3, 1)::varchar, as_number((-1.55)::variant, 3, 1)::varchar, as_number(parse_json('1'), 38, 37)::varchar",
            "1.6|-1.6|1.0000000000000000000000000000000000000",
        ),
        (
            "select as_number(parse_json('\"1\"')), as_number(parse_json('1e1')), as_number(parse_json('null')), as_number(parse_json('true')), as_number(null::variant), as_number(parse_json('12345678901234567890123456789012345678901'))",
            "-|-|-|-|-|-",
        ),
        (
            "select as_number(parse_json('123456'), 3)",
            "100046 Number out of representable range: type FIXED, value 123456",
        ),
        (
            "select as_decimal(parse_json('99.96'), 3, 1)",
            "100046 Number out of representable range: type FIXED, value 100.0",
        ),
        (
            "select as_number(parse_json('123456789012345678901234567890123456789'))",
            "100046 Number out of representable range: type FIXED, value 123456789012345678901234567890123456789",
        ),
        (
            "select as_number(12)",
            "001007 SQL compilation error:\ninvalid type [NUMBER(2,0)] for parameter 'AS_NUMBER(variantValue...)'",
        ),
        (
            "select as_decimal(array_construct(1))",
            "001007 SQL compilation error:\ninvalid type [ARRAY] for parameter 'AS_DECIMAL(variantValue...)'",
        ),
        (
            "select as_number(null)",
            "001007 SQL compilation error:\ninvalid type [NULL] for parameter 'AS_NUMBER(variantValue...)'",
        ),
        (
            "select as_number(parse_json('1'), 39)",
            "001008 SQL compilation error:\ninvalid value [39] for parameter 'AS_NUMBER(?, precision...)'",
        ),
        (
            "select as_number(parse_json('1'), 5, 6)",
            "001008 SQL compilation error:\ninvalid value [6] for parameter 'AS_NUMBER(?, ?, scale)'",
        ),
        (
            "select as_number(parse_json('1'), 5, -1)",
            "001008 SQL compilation error:\ninvalid value [-1] for parameter 'AS_NUMBER(?, ?, scale)'",
        ),
        (
            "select as_number(parse_json('1'), '5')",
            "001016 SQL compilation error:\nargument 2 to function AS_NUMBER needs to be an integer, found: ''5''",
        ),
        (
            "select as_number(parse_json('1'), null)",
            "001016 SQL compilation error:\nargument 2 to function AS_NUMBER needs to be an integer, found: 'null'",
        ),
        (
            "select as_number(parse_json('1'), n) from (select n from (select 5 n union all select 6))",
            "001015 SQL compilation error:\nargument 2 to function AS_NUMBER needs to be constant, found 'N'",
        ),
        (
            "select as_number()",
            "000938 SQL compilation error: error line 0 at position 0\nnot enough arguments for function [AS_NUMBER], expected 1, got 0",
        ),
        (
            "select as_number(parse_json('1'), 5, 1, 1)",
            "000939 SQL compilation error: error line 0 at position 0\ntoo many arguments for function [AS_NUMBER], expected 3, got 4",
        ),
    ]);
}

/// Recorded 2026-12-26.
#[test]
fn split_to_table_gives_a_row_for_each_part() {
    const COLUMNS: &str = "select seq::varchar, index::varchar, value from";
    let (svc, t) = session();
    for sql in [
        "create table st (id int, x varchar, d varchar)",
        "insert into st values (1, 'a,b', ','), (2, '', ','), (3, null, ','), (4, 'z-z', '-')",
    ] {
        svc.execute(&t, sql).unwrap();
    }
    let error = |what: &str| format!("SQL compilation error:\n{what}");
    for (sql, want) in [
        (format!("{COLUMNS} table(split_to_table('a.b..c', '.'))"), "1|1|a;1|2|b;1|3|;1|4|c".to_string()),
        (format!("{COLUMNS} table(split_to_table('a--b--', '--'))"), "1|1|a;1|2|b;1|3|".into()),
        (format!("{COLUMNS} table(split_to_table('abc', ''))"), "1|1|abc".into()),
        (format!("{COLUMNS} table(strtok_split_to_table('a.b,,c', '.,'))"), "1|1|a;1|2|b;1|3|c".into()),
        (format!("{COLUMNS} table(strtok_split_to_table('a b', ''))"), "1|1|a b".into()),
        (format!("{COLUMNS} table(strtok_split_to_table(' a b '))"), "1|1|a;1|2|b".into()),
        ("select count(*)::varchar from table(split_to_table('a,b', null))".into(), "0".into()),
        (
            "select st.id::varchar, s.seq::varchar, s.index::varchar, s.value from st, lateral split_to_table(st.x, ',') s order by st.id, s.index".into(),
            "1|1|1|a;1|1|2|b;2|2|1|;4|4|1|z-z".into(),
        ),
        (
            "select st.x, s.value from st, table(split_to_table(st.x, st.d)) s where st.id <> 2 order by 1, 2".into(),
            "a,b|a;a,b|b;z-z|z;z-z|z".into(),
        ),
        (
            "select st.id::varchar, s.value from st left join lateral split_to_table(st.x, ',') s order by 1, 2".into(),
            "1|a;1|b;2|;4|z-z".into(),
        ),
        (
            "select value from table(split_to_table(123, '2'))".into(),
            format!("001007 {}", error("invalid type [NUMBER(3,0)] for parameter '1'")),
        ),
        (
            "select value from table(split_to_table('a,b', 1))".into(),
            format!("001007 {}", error("invalid type [NUMBER(1,0)] for parameter '2'")),
        ),
        (
            "select value from table(split_to_table(parse_json('\"a,b\"'), ','))".into(),
            format!("001007 {}", error("invalid type [VARIANT] for parameter '1'")),
        ),
        (
            "select value from table(split_to_table())".into(),
            "000938 SQL compilation error: error line 1 at position 24\nnot enough arguments for function [split_to_table], expected 1, got 0".into(),
        ),
        (
            "select value from table(strtok_split_to_table('a', ',', 1))".into(),
            "000939 SQL compilation error: error line 1 at position 24\ntoo many arguments for function [strtok_split_to_table] expected 2, got 3".into(),
        ),
        (
            "select value from table(split_to_table(input => 'a,b', delimiter => ','))".into(),
            "000937 SQL compilation error: error line 1 at position 24\ninvalid argument for function [split_to_table] unexpected argument [DELIMITER] at position 2,".into(),
        ),
        ("select value from table(split_to_table('abc'))".into(), "000938 SQL compilation error: error line 0 at position -1\nnot enough arguments for function [SPLIT('abc' AS \"1\")], expected 2, got 1".into()),
        (
            "select t.i from (select 1 i, 'a,b' x) t, lateral split_to_table(t.x, ',') s cross join (select 1 k) u".into(),
            format!("001072 {}", error("Lateral View cannot be on the left side of join")),
        ),
        ("select key from table(split_to_table('a', 'r'))".into(), "000904 SQL compilation error: error line 0 at position 0\ninvalid identifier 'KEY'".into()),
        ("select value from table(split_to_table(random()::varchar, '.'))".into(), "SNOWMOCK-0001 FLATTEN or SPLIT_TO_TABLE of a value that changes each time it is read is not supported by snowmock yet".into()),
    ] {
        assert_eq!(answer(&svc, &t, &sql), want, "{sql}");
    }
}

/// Recorded 2026-12-26.
#[test]
fn seq_numbers_the_input_of_each_call() {
    check(&[
        (
            "create table my_split_to_table (id int, s varchar, v variant)",
            "Table MY_SPLIT_TO_TABLE successfully created.",
        ),
        (
            "insert into my_split_to_table select column1, column2, split(column2, ',') from values (1, 'a,b'), (2, 'c'), (3, 'd,b')",
            "Number { unscaled: 3, scale: 0 }",
        ),
        (
            "select a.seq::varchar, b.seq::varchar from table(split_to_table('a,b', ',')) a, table(split_to_table('c', ',')) b",
            "1|1;1|1",
        ),
        (
            "select a.seq::varchar, b.seq::varchar from table(flatten([1, 2])) a, table(flatten([3])) b",
            "1|1;1|1",
        ),
        (
            "select t.id::varchar, a.seq::varchar, u.seq::varchar, u.value from my_split_to_table t, lateral split_to_table(t.s, ',') a, lateral split_to_table(a.value, ',') u order by 1, 2, 3",
            "1|1|1|a;1|1|2|b;2|2|3|c;3|3|4|d;3|3|5|b",
        ),
        (
            "select t.id::varchar, a.seq::varchar, u.seq::varchar from my_split_to_table t, lateral flatten(split(t.s, ',')) a, lateral flatten(array_construct(a.value)) u order by 1, 2, 3",
            "1|1|1;1|1|2;2|2|3;3|3|4;3|3|5",
        ),
        // Only a call can't be in the input of a FLATTEN, not a name like it.
        (
            "select f.value::varchar from table(flatten(input => (select v from my_split_to_table where id = 1))) f",
            "a;b",
        ),
        (
            "select f.value::varchar from table(flatten(input => (select parse_json('[\"flatten\"]')))) f",
            "flatten",
        ),
        (
            "select id from my_split_to_table t where exists (select 1 from table(split_to_table(t.s, ',')) x where x.value = 'b')",
            "002031 SQL compilation error:\nUnsupported subquery type cannot be evaluated",
        ),
    ]);
}

/// Recorded 2026-12-26: the output format of the reading session, in its zone.
#[test]
fn a_timestamp_ltz_has_the_format_and_the_zone_of_the_session_that_reads_it() {
    let (svc, t) = session();
    for sql in [
        "create table lz (v variant, a array)",
        "insert into lz select '2024-07-01 12:00:00 +0000'::timestamp_ltz::variant, array_construct('2024-07-01 12:00:00 +0000'::timestamp_ltz)",
        "alter session set timezone = 'Asia/Tokyo', timestamp_ltz_output_format = 'YYYY/MM/DD HH24:MI TZH:TZM'",
    ] {
        svc.execute(&t, sql).unwrap();
    }
    let at = "2024/07/01 21:00 +09:00";
    for (sql, want) in [
        ("select v, a from lz", format!("\"{at}\"|[\"{at}\"]")),
        (
            "select v::varchar, to_json(a), array_to_string(a, ','), v || '!' from lz",
            format!("{at}|[\"{at}\"]|{at}|{at}!"),
        ),
        (
            "select v = '2024/07/01 21:00 +09:00', split(v, ' ')[1]::varchar from lz",
            "T|21:00".to_string(),
        ),
    ] {
        assert_eq!(answer(&svc, &t, sql), want, "{sql}");
    }
    // Written to a column of text.
    svc.execute(&t, "create table texts (s varchar)").unwrap();
    svc.execute(&t, "insert into texts select v from lz")
        .unwrap();
    assert_eq!(answer(&svc, &t, "select s from texts"), at);
}

/// A string that is a JSON object is one as an `OBJECT` (recorded
/// 2026-12-26).
#[test]
fn a_string_of_an_object_is_an_object() {
    let (svc, token) = session();
    let sql = "select to_json(to_variant('{\"a\":1}')::object), \
               to_json(to_object(to_variant('{}'))), to_json(parse_json('\"{}\"')::object)";
    assert_eq!(answer(&svc, &token, sql), r#"{"a":1}|{}|{}"#);
    for string in ["abc", "[1]", "null", "", "{\"a\":1", "\"x\""] {
        let sql = format!("select to_variant('{string}')::object");
        let got = answer(&svc, &token, &sql);
        assert!(got.starts_with("100071 "), "{string}: {got}");
    }
}

/// Asked on Snowflake on 2027-01-02 (#1716).
#[test]
fn the_text_of_a_variant_has_the_longest_length() {
    let calls = [
        "substr(d, 2, 3)",
        "insert(d, 1, 2, 'zz')",
        "regexp_substr(d, 'a')",
        "nvl2(1, d, 'x')",
        "concat_ws('-', d, 'x')",
        "trim(d)",
        "d || 'x'",
        "iff(true, d, 'x')",
        "coalesce('a', d)",
        "case when true then 'x' else d end",
        "split_part(d, '.', 1)",
        "right(d, 1)",
    ];
    for call in calls {
        let typed = format!("select system$typeof({call}) from td");
        check(&[(&typed, "VARCHAR(134217728)[LOB]")]);
    }
}
