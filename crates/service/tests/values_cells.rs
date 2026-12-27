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
        // A TIMESTAMP_NTZ(9), which keeps 12:00.
        (
            "('2024-05-06 12:00:00'), ('2024-05-07'::date), (to_timestamp_ntz('2024-05-07 01:02:03'))",
            "2024-05-06 12:00:00.000 ; 2024-05-07 00:00:00.000 ; 2024-05-07 01:02:03.000",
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
        (
            "('2024-05-06 12:00:00'), (current_date), ('2024-05-07 01:02:03'::timestamp_ntz)",
            "2024-05-06 12:00:00.000 ; 1969-12-31 00:00:00.000 ; 2024-05-07 01:02:03.000",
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
    let one = "select column1 from values ((select max(column1) from values (1), (2)))";
    assert_eq!(run(&svc, &token, one), "Number { unscaled: 2, scale: 0 }");
    for sql in [
        "select column1 from values ((select 1)) union all select 2 order by 1",
        "select 2 union all select column1 from values ((select 1)) order by 1",
    ] {
        assert!(!run(&svc, &token, sql).starts_with("SNOWMOCK"), "{sql}");
    }
    // What a list doesn't take, a `SELECT` of the row must not either.
    for cells in [
        "(count(*), (select 1))",
        "(sum(1), (select 2))",
        "(row_number() over (order by 1), (select 2))",
        "((select 1), column1)",
    ] {
        let sql = format!("select * from values {cells}");
        let failed = run(&svc, &token, &sql);
        assert!(
            failed.starts_with("SNOWMOCK") || failed.starts_with('0'),
            "{sql}: {failed}"
        );
    }
}

/// A `FLOAT` beside a decimal becomes a `NUMBER` here, so a value that it can't
/// hold is refused instead of rounded away (#934). Snowflake makes a `FLOAT`.
#[test]
fn a_float_beside_a_decimal() {
    let (svc, token) = session();
    let tiny = "(select 1.5 a union all select 1e-20::float)";
    for sql in [
        "create database d".to_string(),
        "create table t (a number(10,2))".to_string(),
        format!("create view v as select * from {tiny}"),
    ] {
        run(&svc, &token, &sql);
    }
    for sql in [
        format!("select a from {tiny}"),
        format!("select a from {tiny} where a > 0.5"),
        format!("select x.a from {tiny} x join (select 0 b) y on x.a = y.b"),
        format!("with u as {tiny} select coalesce(a, 0) from u"),
        "select a from v".to_string(),
        format!("insert into t select a from {tiny}"),
        "select column1 from values (1.5), (1e-20::float)".to_string(),
        "select 1.5 a union select 'nan'::float".to_string(),
        "select 1.5 a union select 1e300::float".to_string(),
    ] {
        assert_eq!(run(&svc, &token, &sql), "SNOWMOCK-0001", "{sql}");
    }
    // A value that the NUMBER holds passes, a standard deviation too.
    let sql = "select a::varchar from (select 1.5 a union all \
               select stddev(x) from (select column1 x from values (1), (2))) order by a";
    let out = run(&svc, &token, sql);
    assert!(out.starts_with("0.707106781186548"), "{out}");
    // A cast that the statement writes rounds as it says.
    for (cells, expected) in [
        ("(1.23456::float::number(10,2))", "1.23"),
        (
            "(cast(1.23456::float as number(10,2))), (2.5::number(10,2))",
            "1.23 ; 2.50",
        ),
        ("(pi()::number(38,5))", "3.14159"),
    ] {
        let sql = format!("select column1::varchar from values {cells}");
        assert_eq!(run(&svc, &token, &sql), expected, "{cells}");
    }
    // And the way out.
    let sql = "select a::varchar from (select 1.5::float a union all select 1e-20::float) \
               order by a";
    assert!(run(&svc, &token, sql).starts_with("1e-20"));
}

#[test]
fn lists_inside_other_statements() {
    // What reads the column is planned with its type.
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table d.public.t (a number(10,2), s string, v variant)",
        "create view d.public.w as select column1 a from values (1), ('2.50')",
    ] {
        svc.execute(&token, sql).ok().unwrap();
    }
    for (sql, expected) in [
        (
            "select (sum(column1) + 1)::varchar from values (1), ('2.5')",
            "4.5",
        ),
        (
            "select (x.column1 + y.column1)::varchar from values (1), ('2.5') as x join \
             (select column1 from values ('7'), (3.25)) y on x.column1 < 2 order by 1",
            "4.25 ; 8.00",
        ),
        ("select a::varchar from d.public.w order by a", "1.0 ; 2.5"),
        (
            "with c as (select column1 a from values ('2024-05-06 01:00:00'), \
             ('2024-05-07'::date)) select dateadd(day, 1, a)::varchar from c order by 1",
            "2024-05-07 ; 2024-05-08",
        ),
        (
            "merge into d.public.t using (select * from values (1, 'a'), ('2.5', 'b')) u on \
             t.a = u.column1 when not matched then insert (a, s) values (u.column1, u.column1)",
            "Number { unscaled: 2, scale: 0 }",
        ),
        ("select s from d.public.t order by a", "1.0 ; 2.5"),
        ("insert into d.public.t (v) values ('a'), (1)", "100038"),
        // Known to fail on Snowflake with 50 digits; never cut to five places.
        (
            "select column1 from values (1), ('3.1415926535897932384626433832795028841971')",
            "SNOWMOCK-0001",
        ),
        (
            "select column1 from values (true), (+1)",
            "Boolean(true) ; Boolean(true)",
        ),
        (
            "select column1::varchar from values (1), (2.5), (null) order by 1",
            "1.0 ; 2.5 ; Null",
        ),
    ] {
        assert_eq!(run(&svc, &token, sql), expected, "{sql}");
    }
}

#[test]
fn an_error_names_the_column_it_is_about() {
    let (svc, token) = session();
    for sql in [
        "create database e",
        "create table e.public.t (id int, s string, n number(10,2), b boolean, d date)",
    ] {
        svc.execute(&token, sql).ok().unwrap();
    }
    for (values, column) in [
        // The cell with the error isn't in the column of strings and numbers.
        ("(id, s, n) values (1, 1, 'abc'::int), (2, '2', 5)", None),
        ("(id, n, d) values (1, 1.5::float, to_date('bad'))", None),
        // Both columns have the string; it is only wrong in one.
        ("(b, n) values (true, 1), ('yes', 'yes')", Some("N")),
        ("(b, s) values (true, 1), ('yes', upper('x'))", Some("S")),
        ("(s, n) values (1, 1), (upper('2'), 'x')", Some("N")),
    ] {
        let sql = format!("insert into e.public.t {values}");
        let error = svc.execute(&token, &sql).err().unwrap().error;
        let named = column.map(|c| format!("T failed on column {c} with error"));
        assert_eq!(
            error.message.contains("failed on column"),
            named.is_some(),
            "{sql}: {}",
            error.message
        );
        assert!(
            named.is_none_or(|n| error.message.contains(&n)),
            "{sql}: {}",
            error.message
        );
    }
}

#[test]
fn a_date_past_2262_under_a_format_of_the_session() {
    // Never the date in another format than the other rows.
    let (svc, token) = session();
    for sql in [
        "create database f",
        "create table f.public.t (s string)",
        "alter session set timestamp_ntz_output_format = 'DD.MM.YYYY'",
    ] {
        svc.execute(&token, sql).ok().unwrap();
    }
    let sql = "insert into f.public.t values \
               ('2024-01-01 10:00:00'::timestamp_ntz), ('9999-12-31')";
    assert_eq!(run(&svc, &token, sql), "SNOWMOCK-0001");
}
