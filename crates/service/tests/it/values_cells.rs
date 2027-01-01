//! Cells of a `VALUES` list (recorded 2026-12-26, #584): a string beside a date
//! or timestamp is read as one, and a subquery is refused.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, RequestedContext, Service};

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

/// A decimal beside a `FLOAT` in a set operation or a `VALUES` list makes a
/// `FLOAT` column, as on Snowflake, and everything above it is typed for that
/// (#934).
#[test]
fn a_float_beside_a_decimal() {
    let (svc, token) = session();
    let tiny = "(select 1.5 a union all select 1e-20::float)";
    for sql in [
        "create database d".to_string(),
        "create table t (f float)".to_string(),
        format!("create view v as select * from {tiny}"),
    ] {
        run(&svc, &token, &sql);
    }
    let floats = |sql: &str| {
        let out = svc.execute(&token, sql).ok().unwrap();
        let mut values: Vec<String> = out.rows.iter().map(|row| format!("{:?}", row[0])).collect();
        values.sort();
        values.join(" ; ")
    };
    let both = "Float(1.5) ; Float(1e-20)";
    let more = "Float(1.0) ; Float(2.5)";
    for (sql, expected) in [
        (format!("select a from {tiny}"), both),
        (format!("select a + 1 from {tiny}"), more),
        (format!("select coalesce(a, 0) from {tiny}"), both),
        (format!("with u as {tiny} select a + 1 from u"), more),
        ("select a + 1 from v".to_string(), more),
        (format!("select max(a) - 1 from {tiny}"), "Float(0.5)"),
        (
            "select column1 + 1 from values (1.5), (1e-20::float)".to_string(),
            more,
        ),
        (
            "select a + 1 from (select 1 a union all select 1.5 union all select 1e-20::float)"
                .to_string(),
            "Float(1.0) ; Float(2.0) ; Float(2.5)",
        ),
        (
            "select a + 1 from (select 1.5 a intersect select 1.5::float)".to_string(),
            "Float(2.5)",
        ),
        (
            "select a + 1 from (select 1.5 a except select 1.25::float)".to_string(),
            "Float(2.5)",
        ),
    ] {
        assert_eq!(floats(&sql), expected, "{sql}");
    }
    // A grouped branch is a `FLOAT` too.
    let sql = "select k + 1 from (select n k, count(*) c from (select 1.5 n) group by k \
               union all select 1e-20::float, 1)";
    assert_eq!(floats(sql), more);
    // The other columns of such a statement are as they were.
    let sql = "select v, s, a from (select to_variant(1) v, 'ab' s, 1.5 a \
               union all select to_variant(2), 'abc', 1e-20::float)";
    let out = svc.execute(&token, sql).ok().unwrap();
    assert_eq!(out.columns[1].ty.to_string(), "VARCHAR(3)");
    let sql = "select a + 1 from (select {'k': 1.5} o, 1.5 a \
               union all select {'k': 2}, 1e-20::float)";
    assert_eq!(floats(sql), more);
    run(&svc, &token, &format!("insert into t select a from {tiny}"));
    assert_eq!(floats("select f from t"), both);
    // A branch with a `*` isn't marked: the column stays a `NUMBER`, and a
    // value that it can't hold is refused.
    let sql = "select * from (select * from (select 1.5 a) union all select 1e-20::float)";
    assert_eq!(run(&svc, &token, sql), "SNOWMOCK-0001");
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
    svc.execute(&token, sql).ok().unwrap();
    let out = svc
        .execute(&token, "select s from f.public.t order by s")
        .ok()
        .unwrap();
    let want = ["01.01.2024", "31.12.9999"].map(|day| vec![Value::Text(day.into())]);
    assert_eq!(out.rows, want);
}

/// What a branch may have beside its columns, where the columns are marked and
/// the statement is planned again (#934).
#[test]
fn a_float_beside_a_decimal_in_other_statements() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table t (a number(10,2), f float)",
        "insert into t values (1.5, 1e-20), (2.5, 3), (2.5, 3)",
        "create stage s",
    ] {
        run(&svc, &token, sql);
    }
    let sorted = |out: snowmock_service::QueryOutcome| {
        let mut values: Vec<String> = out.rows.iter().map(|row| format!("{:?}", row[0])).collect();
        values.sort();
        values.join(" ")
    };
    let floats = |sql: &str| sorted(svc.execute(&token, sql).ok().unwrap());
    let all = "Float(1.0) Float(2.5) Float(3.5) Float(4.0) Float(4.0)";
    for (sql, expected) in [
        (
            "select a + 1 from (select a from t group by a union all select f from t)",
            all,
        ),
        (
            "select a + 1 from (select a, count(*) c from t group by 1 union all select f, 1 from t)",
            all,
        ),
        (
            "select a + 1 from ((select a from t order by a limit 1) union all \
             (select f from t order by f desc limit 1))",
            "Float(2.5) Float(4.0)",
        ),
        (
            "select a + 1 from (select a from t qualify row_number() over (order by a) = 1 \
             union all select f from t qualify row_number() over (order by f) = 1)",
            "Float(1.0) Float(2.5)",
        ),
    ] {
        assert_eq!(floats(sql), expected, "{sql}");
    }
    // Set operations beside the one that mixes are as they were.
    let mix = "(select 1.5 m union all select 1e0::float)";
    let sql = format!(
        "select v from {mix}, (select to_variant(1) v union all select to_variant(2)) limit 1"
    );
    assert!(svc.execute(&token, &sql).is_ok(), "{sql}");
    let sql = format!("select s from {mix}, (select 'ab' s union all select 'abc') limit 1");
    let out = svc.execute(&token, &sql).ok().unwrap();
    assert_eq!(out.columns[0].ty.to_string(), "VARCHAR(3)");
    // A `FLOAT` column takes what a `NUMBER` couldn't.
    for value in ["'nan'", "1e300"] {
        let sql = format!("select a from (select 1.5 a union all select {value}::float)");
        assert!(svc.execute(&token, &sql).is_ok(), "{sql}");
    }
    // A branch groups its numbers as they are: as `FLOAT`s, these two would
    // be one.
    run(&svc, &token, "create table big (n number(38,0))");
    let two = "insert into big values (12345678901234567), (12345678901234568)";
    run(&svc, &token, two);
    for branch in [
        "select n, count(*) from big group by n",
        "select n, count(*) from big group by 1",
        "select n, count(*) from big group by all",
        "select n x, count(*) from big group by x",
        "select distinct n, count(*) over () from big",
    ] {
        let sql = format!("select * from ({branch} union all select 1e0::float, 9)");
        assert_eq!(
            svc.execute(&token, &sql).ok().unwrap().rows.len(),
            3,
            "{sql}"
        );
    }
    // Binds in a branch.
    let binds = [(1, Bind::new("FIXED", Some("1.5")))].into();
    let sql = "select a + 1 from (select ? a union all select 1e-20::float)";
    let out = svc.execute_with_binds(&token, sql, &binds).ok().unwrap();
    assert_eq!(sorted(out), "Float(1.0) Float(2.5)");
    // The type of a table made of it, and what is unloaded.
    run(
        &svc,
        &token,
        "create table c as select a from t union all select f from t",
    );
    let sql = "select data_type from d.information_schema.columns where table_name = 'C'";
    assert_eq!(run(&svc, &token, sql), "FLOAT");
    let unload = "copy into @s from (select a from t union all select f from t)";
    assert!(svc.execute(&token, unload).is_ok());
    let sql = "select $1 from @s order by 1 limit 2";
    assert_eq!(run(&svc, &token, sql), "1.5 ; 1e-20");
    // No error names the function that marks a column.
    for sql in [
        "select a + 'x' from (select a from t union all select f from t)",
        "select to_date(a) from (select a from t union all select f from t)",
        "select a, sum(a) from (select a from t union all select f from t)",
        "select nope from (select a from t union all select f from t)",
        "select a from t union all select f from t order by nope",
    ] {
        let error = svc.execute(&token, sql).err().unwrap().error;
        assert!(
            !error.message.to_lowercase().contains("set_cell"),
            "{sql}: {}",
            error.message
        );
    }
}

/// A column of string or binary constants in a `VALUES` list is as long as its
/// longest cell (recorded 2026-12-27, #291).
#[test]
fn a_column_of_constants_has_its_longest_length() {
    let (svc, token) = session();
    svc.execute(&token, "create database d").ok().unwrap();
    let run = |sql: &str| {
        let out = svc.execute(&token, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    let list = "values ('abc', x'ABCD', null), ('a', x'AB', 'zz'), (null, null, null)";
    let lengths: Vec<SfType> = run(list).columns.into_iter().map(|c| c.ty).collect();
    assert_eq!(
        lengths,
        [
            SfType::Varchar { length: 3 },
            SfType::Binary { length: 2 },
            SfType::Varchar { length: 2 },
        ]
    );
    run(&format!("create table d.public.v as select * from {list}"));
    let types: Vec<Value> = run("describe table d.public.v")
        .rows
        .into_iter()
        .map(|row| row[1].clone())
        .collect();
    let text = |t: &str| Value::Text(t.into());
    assert_eq!(
        types,
        [text("VARCHAR(3)"), text("BINARY(2)"), text("VARCHAR(2)")]
    );
    // The codes and texts are Snowflake's.
    for (sql, code, column, what) in [
        (
            "insert into d.public.v (column1) values ('abcd')",
            "100078",
            "COLUMN1",
            "String 'abcd' is too long and would be truncated",
        ),
        (
            "insert into d.public.v (column1) select 'abcd'",
            "100078",
            "COLUMN1",
            "String 'abcd' is too long and would be truncated",
        ),
        (
            "insert into d.public.v (column2) select x'010203'",
            "100145",
            "COLUMN2",
            "Binary value '010203' is too long and would be truncated",
        ),
        (
            "update d.public.v set column1 = 'abcd'",
            "100078",
            "COLUMN1",
            "String 'abcd' is too long and would be truncated",
        ),
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        let message = format!(
            "DML operation to table D.PUBLIC.V failed on column {column} with error: {what}"
        );
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            (code, "22000"),
            "{sql}"
        );
        assert_eq!(error.message, message, "{sql}");
    }
}

/// Recorded 2026-12-31 and 2027-01-01 (#1585): `LIKE ALL` and the difference of
/// two dates are refused whatever their values, and run where they are folded away.
#[test]
fn like_all_and_a_difference_of_dates_are_no_cells() {
    let (svc, token) = session();
    for sql in [
        "create database d",
        "create table n (a int, b boolean)",
        "create table old (a int default (current_date - '2000-01-01'::date))",
    ] {
        svc.execute(&token, sql).ok().unwrap();
    }
    for cell in [
        "'abc' like all ('a%')",
        "null like all ('a%')",
        "'a' like all ('a', null)",
        "current_date - current_date",
        "current_date - '2026-03-15'::date",
        "'2026-03-15'::date - null::date",
        "null::date - null::date",
        "to_date('2026-03-16') - to_date('2026-03-15')",
        "date '2026-03-16' - '2026-03-15'::date",
        "try_to_date('2026-03-16') - current_date()",
        "abs(current_date - current_date)",
        "(current_date + 1) - current_date",
        "(select current_date - current_date)",
        "(select count(*) from (select 'a' as name) where name like all ('a%'))",
    ] {
        let sql = format!("select * from values ({cell})");
        assert_eq!(run(&svc, &token, &sql), "002014", "{sql}");
    }
    for sql in [
        "insert into n (a) values (current_date - '2026-03-15'::date)",
        "insert into n (b) values ('a' like all ('a%')), (true)",
        "insert into old values (default)",
    ] {
        assert_eq!(run(&svc, &token, sql), "002014", "{sql}");
    }
    for sql in [
        "select * from values (current_date - 1)",
        "select * from values (current_date - (1 + 1))",
        "select * from values (iff(false, current_date - current_date, 1))",
        "select * from values (coalesce(1, current_date - current_date))",
        "select * from values (iff(false, 'a' like all ('b%'), true))",
        "select * from values (false and ('a' like all ('b%')))",
        "select * from values (true or ('a' like all ('b%')))",
        "select * from values ('a' like any ('a%', 'b'))",
        "select * from values ('a' like 'a%')",
        "select 'a' like all ('a%'), current_date - current_date",
        "select * from values (1) where 'a' like all ('a%')",
        "select column1 - column2 from values (current_date, current_date)",
        "select * from values ((select max(d)::date - min(d)::date from (select current_date d)))",
    ] {
        assert!(!run(&svc, &token, sql).starts_with("00"), "{sql}");
    }
    let sql = "select * from values ('a' like all ('a') escape '!')";
    let error = svc.execute(&token, sql).err().unwrap().error;
    let shown = "['a' LIKE_ALL '!' LIKE_ALL 'a']";
    assert!(error.message.contains(shown), "{}", error.message);
    for (code, cell) in [
        ("001003", "'a' not like all ('a')"),
        ("001003", "'a' like all ('a'), 'b' not like all ('b')"),
        ("001003", "'a' like all ()"),
        ("000904", "'a' like all ('a%', nope)"),
        ("001044", "date '2026-03-16' - to_timestamp('2026-03-15')"),
    ] {
        let sql = format!("select * from values ({cell})");
        assert_eq!(run(&svc, &token, &sql), code, "{sql}");
    }
}

/// Recorded 2027-01-01 (#1585): a list takes no written number made a text by a format,
/// and no written text read as a number by one.
#[test]
fn a_number_format_is_no_cell() {
    let (svc, token) = session();
    for sql in ["create database d", "create table t (s varchar)"] {
        svc.execute(&token, sql).ok().unwrap();
    }
    for (cell, shown) in [
        ("to_char(12, '99')", "TO_CHAR(12, '99')"),
        ("to_varchar(12, '99')", "TO_CHAR(12, '99')"),
        ("to_char(0, '99')", "TO_CHAR(0, '99')"),
        ("to_char(1 + 1, '99')", "TO_CHAR(1 + 1, '99')"),
        ("to_char('5'::int, '99')", "TO_CHAR('5'::INT, '99')"),
        (
            "to_char(1.5::float, 'FM99.0')",
            "TO_CHAR(1.5::FLOAT, 'FM99.0')",
        ),
        (
            "to_char(-1.5::number(5,2), '99.9')",
            "TO_CHAR(-1.5::number(5, 2), '99.9')",
        ),
        ("to_number('12', '99')", "TO_NUMBER('12', '99')"),
        ("to_decimal('12', '99')", "TO_NUMBER('12', '99')"),
        (
            "to_numeric('12', '99', 10, 0)",
            "TO_NUMBER('12', '99', 10, 0)",
        ),
        ("to_number('abc', '99')", "TO_NUMBER('abc', '99')"),
        ("try_to_number('12', '99')", "TRY_TO_NUMBER('12', '99')"),
        ("try_to_decimal('12', '99')", "TRY_TO_NUMBER('12', '99')"),
        ("try_to_numeric('12', '99')", "TRY_TO_NUMBER('12', '99')"),
        ("to_double('12', '99')", "TO_DOUBLE('12', '99')"),
        ("try_to_double('12', '99')", "TRY_TO_DOUBLE('12', '99')"),
        ("abs(to_number('12', '99'))", "TO_NUMBER('12', '99')"),
        // `TM9` is the format that a number has without one; a `FLOAT` is refused
        // with it as without, and another form of it as any format.
        ("to_char(5.5::float, 'TM9')", "TO_CHAR(5.5::FLOAT, 'TM9')"),
        (
            "to_char(1.5::float + 1, 'tm9')",
            "TO_CHAR(1.5::FLOAT + 1, 'tm9')",
        ),
        (
            "to_char(-'5'::double, 'TM9')",
            "TO_CHAR(-'5'::DOUBLE, 'TM9')",
        ),
        ("to_char(5, ' TM9')", "TO_CHAR(5, ' TM9')"),
        ("to_char(5, 'TM9 ')", "TO_CHAR(5, 'TM9 ')"),
        ("to_char(5, 'FMTM9')", "TO_CHAR(5, 'FMTM9')"),
        ("to_char(5, 'TM')", "TO_CHAR(5, 'TM')"),
        ("to_char(5, 'TME')", "TO_CHAR(5, 'TME')"),
        ("to_number('12', 'TM9')", "TO_NUMBER('12', 'TM9')"),
        ("to_char('inf'::float, '99')", "TO_CHAR('inf'::FLOAT, '99')"),
        ("to_double('12', 'TM9')", "TO_DOUBLE('12', 'TM9')"),
    ] {
        let sql = format!("select * from values ({cell})");
        let error = svc.execute(&token, &sql).err().unwrap().error;
        assert_eq!(error.code, "002014", "{sql}");
        let shown = format!("[{shown}]");
        assert!(error.message.contains(&shown), "{sql}: {}", error.message);
    }
    for sql in [
        "select * from values (to_char(12))",
        "select * from values (to_char(5, 'TM9'))",
        "select * from values (to_char(5, 'tm9'))",
        "select * from values (to_varchar(-5, 'Tm9'))",
        "select * from values (to_char(5.5, 'TM9'))",
        "select * from values (to_char(1 + 2, 'TM9'))",
        "select * from values (to_char('5'::int, 'TM9'))",
        "select * from values (to_char(1.5::float::number(10, 2), 'TM9'))",
        "select * from values (to_char(1e0, 'TM9'))",
        "insert into t values (to_char(5, 'TM9'))",
        "select * from values (to_char(try_cast('abc' as int), '99'))",
        // No number has these texts, and a `FLOAT` does.
        "select * from values (to_char(try_cast('nan' as number), '99'))",
        "select * from values (to_char(try_cast('inf' as int), '99'))",
        "select * from values (to_char(try_cast('-Infinity' as number(10,2)) + 1, '99'))",
        "select * from values (to_char(try_cast('abc' as number(10,2)) + 1, '99'))",
        "select * from values (to_char(null::number, '99'))",
        "select * from values (to_char(nullif(1, 1), '99'))",
        "select * from values (to_char(12, '99' || null))",
        "select * from values (to_char(current_date, 'YYYY'))",
        "select * from values (to_char('2026-01-02'::date, 'YYYY'))",
        "select * from values (to_number(null::varchar, '99'))",
        "select * from values (to_number('1.5', 10, 2))",
        "select * from values (to_decimal('12', 10, 0))",
        "select * from values (to_date('01-2026-02', 'DD-YYYY-MM'))",
        "select * from values (iff(false, to_char(12, '99'), 'x'))",
        "select * from values (coalesce('1', to_char(12, '99')))",
        "select to_char(12, '99'), to_number('12', '99')",
    ] {
        let code = run(&svc, &token, sql);
        assert!(!code.starts_with("00"), "{sql}: {code}");
    }
}

/// With a format, arguments that don't fit fail as outside a list (#1585).
#[test]
fn a_format_with_arguments_that_do_not_fit_is_no_002014() {
    let (svc, token) = session();
    for cell in [
        "to_char(12, '99', 'x')",
        "to_double('12', '99', 1)",
        "to_number('12', '99', 10, 0, 1)",
        "to_number('12', '99', 50, 0)",
        "to_number('12', '99', 10, 20)",
    ] {
        let listed = run(&svc, &token, &format!("select * from values ({cell})"));
        assert_ne!(listed, "002014", "{cell}");
        assert_eq!(
            listed,
            run(&svc, &token, &format!("select {cell}")),
            "{cell}"
        );
    }
}

/// Recorded 2027-01-01 (#1585): a list takes no written `FLOAT` or `BOOLEAN` made a text.
#[test]
fn a_float_or_boolean_made_a_text_is_no_cell() {
    let (svc, token) = session();
    for sql in ["create database d", "create table t (s varchar)"] {
        svc.execute(&token, sql).ok().unwrap();
    }
    for cell in [
        "true::varchar",
        "false::string",
        "cast(true as char(10))",
        "to_char(1::boolean)",
        "'yes'::boolean::varchar",
        "to_boolean('true')::varchar",
        "to_boolean(1)::varchar",
        "(1 = 1)::varchar",
        "(5 > 3)::varchar",
        "('a' = 'b')::varchar",
        "(not true)::varchar",
        "('a' like 'a')::varchar",
        "1.5::float::varchar",
        "cast(1.5 as float)::string",
        "cast(1 as double)::text",
        "'nan'::float::varchar",
        "try_cast('1.5' as float)::varchar",
        "(-1.5::float)::varchar",
        "(1.5::float + 1)::varchar",
        "(2 * 1.5::float)::varchar",
        "to_double('1.5')::varchar",
        "to_varchar(1.5::float)",
        "'a' || true",
        "'a' || 1.5::float",
        "concat('a', true)",
        "length(true::varchar)",
        "true::varchar is null",
        "(select true::varchar)",
    ] {
        let sql = format!("select * from values ({cell})");
        assert_eq!(run(&svc, &token, &sql), "002014", "{sql}");
    }
    assert_eq!(
        run(&svc, &token, "insert into t values (true::varchar)"),
        "002014"
    );
    for sql in [
        "select * from values (1.5::varchar)",
        "select * from values (to_char(1.50))",
        "select * from values (to_char(1e0))",
        "select * from values (12::varchar)",
        "select * from values (1::int::varchar)",
        "select * from values (1.5::float::number(10,2)::varchar)",
        "select * from values (null::float::varchar)",
        "select * from values (null::boolean::varchar)",
        "select * from values (try_cast('x' as float)::varchar)",
        "select * from values (to_char(null::boolean))",
        "select * from values (iff(false, true::varchar, 'x'))",
        "select * from values (coalesce('a', true::varchar))",
        "select * from values (case when false then 'a' || true else 'z' end)",
        "select * from values (concat(null, true))",
        "select * from values (true::varchar || null)",
        "select * from values ((null = 1)::varchar)",
        "select * from values (1.5::float)",
        "select * from values (true)",
        "insert into t values (true)",
        "select * from values (('a' like 'a' escape null)::varchar)",
        "select * from values (to_char('a' like 'a' escape null))",
        "select * from values (true || try_cast('x' as int))",
        "select * from values (concat(1.5::float, try_cast('x' as int)))",
        "select * from values (true::varchar = try_cast('x' as int))",
        "select true::varchar, 'a' || 1.5::float",
    ] {
        let code = run(&svc, &token, sql);
        assert!(!code.starts_with("00"), "{sql}: {code}");
    }
}
