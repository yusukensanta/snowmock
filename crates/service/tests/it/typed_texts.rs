//! A string in a tuple `IN` and as the default of `LAG` and `LEAD` is read as
//! the date or time it stands beside (recorded, #579).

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
    for sql in [
        "create database d",
        "create table t (id int, d date, ts timestamp_ntz(3), l timestamp_ltz)",
        "insert into t values (1, '2026-04-03', '2026-04-03 01:02:03.5', '2026-04-03 01:02:03')",
        "insert into t values (2, '2026-04-07', null, null)",
        "alter session set timezone = 'America/Los_Angeles'",
    ] {
        svc.execute(&token, sql).ok().unwrap();
    }
    (svc, token)
}

/// The first column of `sql`'s rows as text, or the error's code.
fn run(svc: &Service, token: &str, sql: &str) -> String {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => return e.error.code.clone(),
    };
    let text = |row: &Vec<Value>| match &row[0] {
        Value::Null => "-".to_string(),
        Value::Text(text) => text.clone(),
        value => format!("{value:?}"),
    };
    out.rows.iter().map(text).collect::<Vec<_>>().join(",")
}

#[test]
fn in_the_input_format() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "alter session set date_input_format = 'MM.DD.YYYY'",
    );
    let ids = "select id::varchar from t where (d, id)";
    let shifted =
        |call: &str| format!("select ({call} over (order by id))::varchar from t order by id");
    for (sql, expected) in [
        (format!("{ids} in (('04.03.2026', 1))"), "1"),
        (format!("{ids} not in (('04.03.2026', 1))"), "2"),
        (format!("{ids} in (('2026-04-03', 1))"), "100040"),
        (
            "select id::varchar from t where (id, d) in ((1, '04.03.2026'), (2, '04.07.2026')) \
             order by id"
                .into(),
            "1,2",
        ),
        (shifted("lag(d, 1, '04.05.2026')"), "2026-04-05,2026-04-03"),
        (shifted("lead(d, 1, '04.05.2026')"), "2026-04-07,2026-04-05"),
        (shifted("lag(d, 1, '2026-04-05')"), "100040"),
    ] {
        assert_eq!(run(&svc, &token, &sql), expected, "{sql}");
    }
}

/// Beside a `TIMESTAMP_LTZ` it is a time in the session's zone, and a default
/// takes the value's scale.
#[test]
fn as_the_type_beside_it() {
    let (svc, token) = session();
    let sql = "select id::varchar from t where (l, id) in (('2026-04-03 01:02:03', 1))";
    assert_eq!(run(&svc, &token, sql), "1");
    let sql = "select (lag(l, 1, '2026-04-05 00:00:00') over (order by id))::varchar from t \
               order by id";
    assert_eq!(
        run(&svc, &token, sql),
        "2026-04-05 00:00:00.000 -0700,2026-04-03 01:02:03.000 -0700"
    );
    let sql = "select lag(ts, 1, '2026-04-05 00:00:00') over (order by id) from t";
    let out = svc.execute(&token, sql).ok().unwrap();
    assert_eq!(out.columns[0].ty.to_string(), "TIMESTAMP_NTZ(3)");
}

/// A number default widens the column of `LAG` and `LEAD` instead of being cut
/// to the value's type (recorded, #862). `g` is a `NUMBER(3,0)` and `w` a
/// `NUMBER(10,4)`.
#[test]
fn a_number_default_widens_the_column() {
    let (svc, token) = session();
    let from = "from (select 5::number(3,0) g, 1.5::number(10,4) w, 1.5::float f)";
    for (column, expected) in [
        ("lag(g, 1, 2.25) over (order by g)", "2.25"),
        ("lag(g, 1, 2.25) over (order by g) + 1", "3.25"),
        ("lag(g, 1, 1000) over (order by g)", "1000"),
        ("lead(g, 1, -1.5) over (order by g)", "-1.5"),
        ("lead(g, 1, 100.5) ignore nulls over (order by g)", "100.5"),
        ("lag(w, 1, 7) over (order by g)", "7.0000"),
        ("lag(g, 1, w) over (order by g)", "1.5000"),
        ("lag(g, 1, 2.5::float) over (order by g)", "2.5"),
        ("lag(g, 1, f) over (order by g)", "1.5"),
        ("lag(f, 1, 2.25) over (order by g)", "2.25"),
        ("lag(g, 1, '7') over (order by g)", "7"),
        ("lag(g, 1, null) over (order by g)", "-"),
        // Snowflake makes this a NUMBER(4,1); it was 8.
        ("lag(g, 1, '7.5') over (order by g)", "SNOWMOCK-0001"),
        ("lag(g, 1, 'x') over (order by g)", "100038"),
    ] {
        let sql = format!("select x::varchar from (select {column} x {from})");
        assert_eq!(run(&svc, &token, &sql), expected, "{column}");
    }
    // A whole number beside another type is what it was.
    for (column, expected) in [
        ("lag(true, 1, 0) over (order by g)", "false"),
        // A text beside a number is a NUMBER(18,5) (recorded, #942).
        ("lag(g::varchar, 1, 1000) over (order by g)", "1000.00000"),
        ("lag(g, 1, (1000)) over (order by g)", "1000"),
        ("lag(g, 1, -(1000)) over (order by g)", "-1000"),
    ] {
        let sql = format!("select x::varchar from (select {column} x {from})");
        assert_eq!(run(&svc, &token, &sql), expected, "{column}");
    }
    // The engine's own integers, such as a count, widen too.
    let sql = "select x::varchar from (select lag(count(*), 1, 2.25) over (order by 1) x \
               from (select 1))";
    assert_eq!(run(&svc, &token, sql), "2.25");
    for call in ["lag()", "lag(1, 2, 3, 4)"] {
        let sql = format!("select {call} over (order by 1)");
        let error = svc.execute(&token, &sql).err().unwrap().error;
        assert!(
            error.message.contains("argument"),
            "{call}: {}",
            error.message
        );
    }
    // The values of the column have the wider type too.
    let sql = "select lag(g, 1, 0.5) over (order by g)::varchar \
               from (select column1::number(3,0) g from values (1), (2)) order by 1";
    assert_eq!(run(&svc, &token, sql), "0.5,1.0");
}

/// A tuple of an `IN` takes any expression, and compares part by part
/// (recorded, #920).
#[test]
fn expressions_in_a_tuple() {
    let (svc, token) = session();
    let from = "with t as (select column1 g, column2 s from values (1,'a'), (2,'b'), (3,null))";
    let answers = |condition: &str| {
        let sql = format!("{from} select g from t where {condition} order by g");
        run(&svc, &token, &sql)
    };
    let one = "Number { unscaled: 1, scale: 0 }";
    let two = "Number { unscaled: 2, scale: 0 }";
    let three = "Number { unscaled: 3, scale: 0 }";
    for (condition, expected) in [
        (
            "(g::varchar, upper(s)) in (('1','A'), ('2','x'))",
            vec![one],
        ),
        ("(g+1, s||'z') in ((2,'a'||'z'))", vec![one]),
        ("(g, s) not in ((1, null), (2+0, 'b'))", vec![three]),
        (
            "(abs(g), s) in ((g::float, coalesce(s,'q')))",
            vec![one, two],
        ),
        ("(g+1, upper(s)) in (select g, upper(s) from t)", vec![]),
        (
            "(g::varchar, coalesce(s,'x')) not in (select g::varchar, s from t where g = 1)",
            vec![two, three],
        ),
        (
            "(g+0, s) in (select g, s from t where g < 3)",
            vec![one, two],
        ),
    ] {
        assert_eq!(answers(condition), expected.join(","), "{condition}");
    }
    let sql = "select ('2024-01-01 04:30:00 +00:00'::timestamp_tz, 'a') \
               in (('2024-01-01 05:30:00 +01:00'::timestamp_tz, 'a'))";
    assert_eq!(run(&svc, &token, sql), "Boolean(true)");
    assert_eq!(
        run(&svc, &token, "select (1+0, 2) in (('x'||'', 2))"),
        "100038"
    );
    // A long list compares a `TIMESTAMP_TZ` by instant too, and a string
    // beside one is a time in the session's zone.
    let tz = "'2024-01-01 04:30:00 +00:00'::timestamp_tz";
    let long: Vec<_> = (0..101).map(|n| format!("({n}, {tz})")).collect();
    let sql = format!(
        "select (0, '2024-01-01 05:30:00 +01:00'::timestamp_tz) in ({})",
        long.join(",")
    );
    assert_eq!(run(&svc, &token, &sql), "Boolean(true)");
    let sql = format!("select ({tz}, 1) in (('2023-12-31 20:30:00', 1))");
    assert_eq!(run(&svc, &token, &sql), "Boolean(true)");
    // `GROUP BY ALL` would group by the constant that a subquery gets.
    let sql = "select (1+0, '0') in (select count(*), count(*)::varchar \
               from (select 1) where false group by all)";
    assert_eq!(run(&svc, &token, sql), "SNOWMOCK-0001");
}

/// What is around a `LAG` of a string with a number default is planned for the number
/// that it is (#942).
#[test]
fn a_string_with_a_number_default_is_a_number_to_what_is_around_it() {
    let (svc, token) = session();
    let from = "from (select '1'::varchar(5) s, 1 k)";
    let shifted = "lag(s, 1, 5) over (order by k)";
    for (column, expected) in [
        (format!("{shifted} + 1"), "6.00000"),
        (format!("{shifted} || 'x'"), "5.00000x"),
        (format!("length({shifted})"), "7"),
        (format!("iff({shifted} = 5, 'y', 'n')"), "y"),
        (format!("coalesce({shifted}, 0)"), "5.00000"),
    ] {
        let sql = format!("select x::varchar from (select {column} x {from})");
        assert_eq!(run(&svc, &token, &sql), expected, "{column}");
    }
}

/// A searched `CASE` of texts, numbers and booleans takes its results two at a time
/// from the right (#1373).
#[test]
fn a_case_of_three_kinds_is_read_from_the_right() {
    let (svc, token) = session();
    for (whens, expected) in [
        ("when false then 1 when false then true else '2'", "100037"),
        ("when true then 1 when false then true else '2'", "true"),
        ("when false then 1 when false then true else 'yes'", "true"),
        ("when false then 1 when true then '0' else true", "0.00000"),
        ("when false then '2' when false then 1 else true", "true"),
    ] {
        let sql = format!("select (case {whens} end)::varchar");
        assert_eq!(run(&svc, &token, &sql), expected, "{whens}");
    }
    for (whens, ty) in [
        ("when false then true when false then 1 else '2'", "BOOLEAN"),
        ("when false then true when false then '2' else 1", "BOOLEAN"),
        ("when false then '2' when false then true else 1", "VARCHAR"),
        (
            "when false then 1 when false then '2' else true",
            "NUMBER(18,5)",
        ),
    ] {
        let sql = format!("select split_part(system$typeof(case {whens} end), '[', 1)");
        let answer = run(&svc, &token, &sql);
        assert!(answer.starts_with(ty), "{whens}: {answer}");
    }
    // `DECODE` and `CASE x WHEN` read from the left, which is not done.
    for sql in [
        "select decode(3, 1, 1, 2, true, '2')",
        "select case 3 when 1 then 1 when 2 then true else '2' end",
        "select case parse_json('1') when 9 then '2' when 8 then true else 1 end",
        "select decode(to_variant(random()), 1, '2', 2, true, 1)",
        "select decode(uniform(3, 3, random()), 1, 1, 2, true, '2')",
    ] {
        assert_eq!(run(&svc, &token, sql), "SNOWMOCK-0001", "{sql}");
    }
}

/// A date or a time beside a number or a boolean is refused wherever one type is made of
/// the two (#1373).
#[test]
fn a_date_beside_a_number_is_refused() {
    let (svc, token) = session();
    let (date, time) = ("'2026-01-01'::date", "'10:00:00'::time");
    for sql in [
        format!("select case when false then {date} else 1 end"),
        format!("select case when true then '2026-01-02' when false then {date} else 1 end"),
        "select case when true then null::date else 1 end".to_string(),
        format!("select case 1 when 2 then 1.5 else {date} end"),
        format!("select iff(false, 1, {date})"),
        format!("select decode(1, 2, {date}, 1)"),
        "select coalesce(null::date, 1)".to_string(),
        format!("select nvl({time}, 1)"),
        format!("select ifnull(true, {time})"),
        format!("select nvl({date}, true)"),
        format!("select nvl2(1, 1, {date})"),
        format!("select greatest({date}, 1)"),
        format!("select least(1, {date})"),
        format!("select nullif({date}, 1)"),
        format!("select nullif(1, {date})"),
        "select lag(d, 1, 0) over (order by id) from t".to_string(),
        format!("select lag(id, 1, {date}) over (order by id) from t"),
        "select lead(d, 1, id) over (order by id) from t".to_string(),
    ] {
        assert_eq!(run(&svc, &token, &sql), "001038", "{sql}");
    }
    for sql in [
        format!("select {date} union all select 1"),
        "select 1 union select d from t".to_string(),
        "select d from t intersect select 1".to_string(),
        "select d from t except select 1".to_string(),
        format!("select null::int union all select {date}"),
        "select 1 as a union all by name select d as a from t".to_string(),
    ] {
        assert_eq!(run(&svc, &token, &sql), "001790", "{sql}");
    }
    for sql in [
        format!("select iff(true, {date}, null)::varchar"),
        format!("select nvl(null, {date})::varchar"),
        format!("select decode(1, 2, null, {date})::varchar"),
        format!("select coalesce({date}, parse_json('1'))::varchar"),
        format!(
            "select x::varchar from (select null as x union all select {date}) where x is not null"
        ),
    ] {
        assert_eq!(run(&svc, &token, &sql), "2026-01-01", "{sql}");
    }
}

/// `NULL op ALL` over literal `VALUES` without a `NULL` is `FALSE` (#1449).
#[test]
fn null_compared_with_all_of_literals_is_false() {
    let (svc, token) = session();
    for sql in [
        "create table v (k int, v int)",
        "insert into v values (1, 1), (2, 7), (3, null)",
        "create table w (w int)",
        "insert into w values (1), (2)",
    ] {
        svc.execute(&token, sql).ok().unwrap();
    }
    let kept = |filter: &str| {
        let sql = format!(
            "with u as (select column1 w from values (1), (2)) \
             select listagg(k, ',') within group (order by k)::varchar from v where {filter}"
        );
        run(&svc, &token, &sql)
    };
    for (filter, expected) in [
        ("not (v > all (select w from u))", "1,3"),
        ("not (v = all (select w from u))", "1,2,3"),
        (
            "not (v <> all (select column1 from values (1), (2)))",
            "1,3",
        ),
        ("not (v > all (select w from u) and k > 0)", "1,3"),
        // A table, a `NULL` in the set, one row and a constant keep the unknown.
        ("not (v > all (select w from w))", "1"),
        (
            "not (v > all (select column1 from values (1), (null)))",
            "1",
        ),
        ("not (v > all (select column1 from values (2)))", "1"),
        ("not (null::int > all (select w from u))", ""),
    ] {
        assert_eq!(kept(filter), expected, "{filter}");
    }
    // Written as a text over every row, the `NULL` one among them.
    let sql = "create table c as select k, (v > all (select column1 from values (1), (2)))::varchar s from v";
    svc.execute(&token, sql).ok().unwrap();
    let sql = "select listagg(s, ',') within group (order by k)::varchar from c";
    assert_eq!(run(&svc, &token, sql), "false,true,false");
    for from in [
        "(select null::int v)",
        "(select null v)",
        "(select column1 v from values (null), (null))",
    ] {
        let sql = format!(
            "select coalesce((v > all (select column1 from values (1), (2)))::varchar, 'N') \
             from {from} limit 1"
        );
        assert_eq!(run(&svc, &token, &sql), "N", "{from}");
    }
}
