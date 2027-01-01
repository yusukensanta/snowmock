//! `GROUP BY` of keys that the engine gives one name (#671), as recorded on
//! Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::fmt::Write;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t (v variant, a varchar, i int)",
        "insert into t select parse_json(column1), column2, column3 from values ('1.4','x',1), \
         ('1.6','x',2), ('2','y',2)",
        "create function f(x varchar) returns int as 'x::float::int'",
        "create function g(x int) returns int as 'x'",
        "create function w(x float) returns float as 'x'",
        "create table n (i varchar)",
        "insert into n values ('1'), ('1'), ('2')",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

/// The rows, their cells with `, ` between and `; ` between rows, or the error.
fn answer(svc: &Service, token: &str, sql: &str) -> String {
    match svc.execute(token, sql) {
        Ok(out) => {
            let cell = |v: &Value| match v {
                Value::Null => "NULL".into(),
                Value::Float(f) => f.to_string(),
                Value::Text(text) => text.clone(),
                Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                Value::Number { unscaled, scale } => format!("{unscaled}e-{scale}"),
                other => format!("{other:?}"),
            };
            let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join(", ");
            out.rows.iter().map(row).collect::<Vec<_>>().join("; ")
        }
        Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
    }
}

fn check(cases: &[(&str, &str)]) {
    let (svc, token) = session();
    let mut wrong = String::new();
    for (sql, expected) in cases {
        let got = answer(&svc, &token, sql);
        if got != *expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn keys_that_differ_by_a_cast() {
    check(&[
        (
            "select v::int, v::float, count(*) from t group by 1, 2 order by 1, 2",
            "1, 1.4, 1; 2, 1.6, 1; 2, 2, 1",
        ),
        (
            "select v::int, v::float, count(*) from t group by v::int, v::float order by 1, 2",
            "1, 1.4, 1; 2, 1.6, 1; 2, 2, 1",
        ),
        (
            "select v::int x, v::float y, count(*) from t group by x, y order by x, y",
            "1, 1.4, 1; 2, 1.6, 1; 2, 2, 1",
        ),
        (
            "select v::int, v::float, count(*) from t group by v::int, v::float order by v::int, v::float",
            "1, 1.4, 1; 2, 1.6, 1; 2, 2, 1",
        ),
        (
            "select v::int, v::float, count(*) from t group by v::int, v::float having v::float > 1.5 order by 2",
            "2, 1.6, 1; 2, 2, 1",
        ),
        (
            "select v::int + 1, v::float + 1, count(*) from t group by v::int, v::float order by 1, 2",
            "2, 2.4, 1; 3, 2.6, 1; 3, 3, 1",
        ),
        (
            "select v::int, v::float, count(*) from t group by rollup(v::int, v::float) order by 1, 2, 3",
            "1, 1.4, 1; 1, NULL, 1; 2, 1.6, 1; 2, 2, 1; 2, NULL, 2; NULL, NULL, 3",
        ),
        (
            "select v::int, v::float, grouping(v::int), grouping(v::float) from t group by cube(v::int, v::float) order by 1, 2, 3, 4",
            "1, 1.4, 0, 0; 1, NULL, 0, 1; 2, 1.6, 0, 0; 2, 2, 0, 0; 2, NULL, 0, 1; NULL, 1.4, 1, 0; NULL, 1.6, 1, 0; NULL, 2, 1, 0; NULL, NULL, 1, 1",
        ),
        (
            "select i::float, i::number(10,2), count(*) from t group by 1, 2 order by 1",
            "1, 100e-2, 1; 2, 200e-2, 2",
        ),
        (
            "select f(i) z, count(*) from n group by z, g(z) order by 1",
            "1, 2; 2, 1",
        ),
        (
            "select f(i) z, count(*) from n group by z, w(z) order by 1",
            "1, 2; 2, 1",
        ),
        (
            "select f(i), g(f(i)), count(*) from n group by 1, 2 order by 1",
            "1, 1, 2; 2, 2, 1",
        ),
        (
            "select i::int, i::int, count(*) from t group by 1, 2 order by 1",
            "1, 1, 1; 2, 2, 2",
        ),
    ]);
}

#[test]
fn a_column_comes_before_an_alias_of_its_name() {
    check(&[
        (
            "select i::int as a, cast(a as varchar), count(*) from t group by i::int, a::varchar \
             order by 1, 2",
            "1, x, 1; 2, x, 1; 2, y, 1",
        ),
        (
            "select i::int, count(*) from t group by i::int, cast(i as integer) order by 1",
            "1, 1; 2, 2",
        ),
        (
            "select i::float, i::number(10,2), count(*) from t group by cast(i as float), \
             (i::number(10,2)) order by 1",
            "1, 100e-2, 1; 2, 200e-2, 2",
        ),
    ]);
}

/// `ROLLUP` and `CUBE` are the grouping sets they stand for, also with a key
/// twice (#1300), as recorded on Snowflake 2026-12-30.
#[test]
fn rollup_and_cube_of_a_repeated_key() {
    check(&[
        (
            "select i, count(*), grouping(i) from t group by rollup(i, i) order by 1, 2",
            "1, 1, 0; 1, 1, 0; 2, 2, 0; 2, 2, 0; NULL, 3, 1",
        ),
        (
            "select i, count(*), grouping_id(i, i) from t group by cube(i, i) order by 1, 2",
            "1, 1, 0; 1, 1, 0; 1, 1, 0; 2, 2, 0; 2, 2, 0; 2, 2, 0; NULL, 3, 3",
        ),
        (
            "select i, count(*) from t group by rollup(i, t.i) order by 1, 2",
            "1, 1; 1, 1; 2, 2; 2, 2; NULL, 3",
        ),
        (
            "select i + 1, count(*), grouping(i + 1) from t group by rollup(i + 1, i + 1) \
             order by 1, 2",
            "2, 1, 0; 2, 1, 0; 3, 2, 0; 3, 2, 0; NULL, 3, 1",
        ),
        (
            "select i x, count(*) from t group by rollup(x, i) order by 1, 2",
            "1, 1; 1, 1; 2, 2; 2, 2; NULL, 3",
        ),
        (
            "select i, a, count(*), grouping_id(i, a) from t group by rollup((i, a), i) \
             order by 1, 2, 3",
            "1, x, 1, 0; 1, x, 1, 0; 2, x, 1, 0; 2, x, 1, 0; 2, y, 1, 0; 2, y, 1, 0; \
             NULL, NULL, 3, 3",
        ),
        (
            "select i, a, count(*) from t group by cube((i, a)) order by 1, 2",
            "1, x, 1; 2, x, 1; 2, y, 1; NULL, NULL, 3",
        ),
        (
            "select i, a, count(*), grouping(a) from t group by i, a, cube(v, v, v, v, v, v) \
             having i = 1 limit 1",
            "1, x, 1, 0",
        ),
        (
            "select i, count(*) from t group by rollup(I, t.i) order by 1, 2",
            "1, 1; 1, 1; 2, 2; 2, 2; NULL, 3",
        ),
    ]);
}

/// A number in `ROLLUP`, `CUBE` or `GROUPING SETS` is a position in the SELECT
/// list (#1502), as recorded on Snowflake 2026-12-30.
#[test]
fn positions_in_grouping_sets() {
    check(&[
        (
            "select i x, count(*) from t group by rollup(1) order by 1, 2",
            "1, 1; 2, 2; NULL, 3",
        ),
        (
            "select i x, count(*) from t group by rollup(1, x) order by 1, 2",
            "1, 1; 1, 1; 2, 2; 2, 2; NULL, 3",
        ),
        (
            "select i, a, count(*) from t group by rollup(1, 2) order by 1, 2, 3",
            "1, x, 1; 1, NULL, 1; 2, x, 1; 2, y, 1; 2, NULL, 2; NULL, NULL, 3",
        ),
        (
            "select count(*), i from t group by cube(2) order by 2, 1",
            "1, 1; 2, 2; 3, NULL",
        ),
        (
            "select i, a, count(*) from t group by grouping sets ((1), 2) order by 1, 2, 3",
            "1, NULL, 1; 2, NULL, 2; NULL, x, 2; NULL, y, 1",
        ),
        (
            "select i + 1, count(*) from t group by rollup(1) order by 1, 2",
            "2, 1; 3, 2; NULL, 3",
        ),
        // A number that names no key is refused.
        (
            "select count(*) from t group by rollup(3)",
            "ERR 000979 SQL compilation error:\n[3] is not a valid group by expression",
        ),
        (
            "select count(*) from t group by rollup(0)",
            "ERR 000979 SQL compilation error:\n[0] is not a valid group by expression",
        ),
        (
            "select count(*) from t group by cube(-1)",
            "ERR 000979 SQL compilation error:\n[-1] is not a valid group by expression",
        ),
        (
            "select i, count(*) from t group by grouping sets ((i), 5)",
            "ERR 000979 SQL compilation error:\n[5] is not a valid group by expression",
        ),
        (
            "select sum(i) from t group by rollup(1)",
            "ERR 000979 SQL compilation error:\n[SUM(I)] is not a valid group by expression",
        ),
        (
            "select listagg(a), count(*) from t group by rollup(1)",
            "ERR 000979 SQL compilation error:\n[LISTAGG(A)] is not a valid group by expression",
        ),
        (
            "select rank() over (order by 1) from t group by rollup(1)",
            "ERR 002063 SQL compilation error:\nWindow function [rank() OVER (ORDER BY 1)] appears outside of SELECT, QUALIFY, and ORDER BY clauses.",
        ),
        (
            "select (select max(1)), count(*) from t group by rollup(1)",
            "1, 3; 1, 3",
        ),
    ]);
}

/// A plain `GROUP BY` key that Snowflake refuses, and more than 128 grouping
/// sets (#1300), as recorded on Snowflake 2026-12-31 and 2027-01-01.
#[test]
#[allow(clippy::too_many_lines)] // a table of cases
fn keys_that_snowflake_refuses() {
    let not_a_key = |shown: &str| {
        format!("ERR 000979 SQL compilation error:\n[{shown}] is not a valid group by expression")
    };
    let too_many = |sets: u32| {
        format!(
            "ERR 000980 SQL compilation error:\nNumber of grouping sets ({sets}) exceeds maximum \
             number of grouping sets allowed (128)\n"
        )
    };
    let not_grouped = |column: &str| {
        format!(
            "ERR 001104 SQL compilation error: error line 0 at position -1\n'{column}' in \
             select clause is neither an aggregate nor in the group by clause."
        )
    };
    let missing_column =
        "ERR 000904 SQL compilation error: error line 0 at position 0\ninvalid identifier 'NOPE'";
    let cube = "cube(i, a, v, i, a, v, i, a)";
    let cases = [
        ("select i from t group by 3".to_owned(), not_a_key("3")),
        ("select i from t group by 0".to_owned(), not_a_key("0")),
        ("select i from t group by -1".to_owned(), not_a_key("-1")),
        ("select * from t group by 4".to_owned(), not_a_key("4")),
        ("select * from t group by 0".to_owned(), not_a_key("0")),
        (
            "select sum(i) from t group by 1".to_owned(),
            not_a_key("SUM(I)"),
        ),
        (
            "select i, sum(i) s from t group by 1, 2".to_owned(),
            not_a_key("S"),
        ),
        (
            "select i, count(*) from t group by i, 2".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        (
            "select listagg(a) from t group by 1".to_owned(),
            not_a_key("LISTAGG(A)"),
        ),
        (
            "select i, rank() over (order by i) from t group by i, 2".to_owned(),
            not_a_key("rank() OVER (ORDER BY \"I\")"),
        ),
        (
            "select (select count(*) from n group by 2) from t".to_owned(),
            not_a_key("2"),
        ),
        // A column that isn't grouped comes before an aggregate position.
        (
            "select i, count(*) from t group by 2".to_owned(),
            not_grouped("T.I"),
        ),
        (
            "select count(*), i from t group by 1".to_owned(),
            not_grouped("T.I"),
        ),
        (
            "select i, a, count(*) from t group by 3, i".to_owned(),
            not_grouped("T.A"),
        ),
        (
            "create table c as select i, count(*) n from t group by 2".to_owned(),
            not_grouped("T.I"),
        ),
        (
            "insert into n select i, count(*) from t group by 2".to_owned(),
            not_grouped("T.I"),
        ),
        (
            "select i, count(*) from t group by 2, 5".to_owned(),
            not_a_key("5"),
        ),
        // Also beside grouping sets, and where nothing reads the result.
        (
            "select count(*) from t group by 1, rollup(a)".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        (
            "select a, count(*) from t group by rollup(a), 2".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        (
            "explain select count(*) from t group by 1".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        (
            "with x as (select count(*) c from t group by 1) select 1".to_owned(),
            not_a_key("C"),
        ),
        (
            "select i + 1, count(*) from t group by i + 1, 2".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        (
            "select i as k, count(*) from t group by k, 2".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        // A date part, a lambda's parameter and a grouped part aren't columns.
        (
            "select datediff(day, '2027-01-01'::date, '2027-01-02'::date), count(*) from t \
             group by 2"
                .to_owned(),
            not_a_key("COUNT(*)"),
        ),
        (
            "select upper(a), lower(upper(a)), count(*) from t group by 1, 3".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        (
            "select i as x, x + 1, count(*) from t group by x, 3".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        (
            "select i + 1, count(*) from t group by (i + 1), 2".to_owned(),
            not_a_key("COUNT(*)"),
        ),
        // `CREATE VIEW` fails too.
        (
            "create view w as select i, count(*) n from t group by 2".to_owned(),
            not_grouped("T.I"),
        ),
        (
            "create view w as select count(*) n from t group by 1".to_owned(),
            not_a_key("N"),
        ),
        (
            "create view w as select count(*) n from t group by 3".to_owned(),
            not_a_key("3"),
        ),
        // A window item is named by its first column that isn't grouped.
        (
            "select i, sum(i) over () from t group by 2".to_owned(),
            not_a_key("T.I"),
        ),
        (
            "select a, sum(i) over () from t group by 2".to_owned(),
            not_a_key("T.I"),
        ),
        (
            "select i, row_number() over (order by i) from t group by 2".to_owned(),
            not_a_key("T.I"),
        ),
        // What isn't found comes first.
        (
            "select nope, sum(i) from t group by 2".to_owned(),
            missing_column.to_owned(),
        ),
        (
            "select sum(i) from t where nope = 1 group by 1".to_owned(),
            missing_column.to_owned(),
        ),
        (
            format!("select count(*) from t group by {cube}"),
            too_many(256),
        ),
        (format!("select i from t group by {cube}"), too_many(256)),
        (
            format!("select count(*) from t where 1 = 0 group by {cube}"),
            too_many(256),
        ),
        (
            "select count(*) from t group by cube(i, a, v, i), cube(i, a, v, i)".to_owned(),
            too_many(256),
        ),
        (
            "select count(*) from t group by rollup(i, a, v, i, a), rollup(i, a, v, i, a), \
             rollup(i, a, v, i, a)"
                .to_owned(),
            too_many(216),
        ),
        (
            format!(
                "select count(*) from t group by grouping sets({}i)",
                "i, ".repeat(128)
            ),
            too_many(129),
        ),
        (
            format!("select i from t group by {cube}, 5"),
            not_a_key("5"),
        ),
        (
            format!("select count(*) from t group by {cube}, nope"),
            missing_column.to_owned(),
        ),
        (
            "select count(*) from t group by cube(i, a, v, i, a, v, i, nope)".to_owned(),
            missing_column.to_owned(),
        ),
        (
            "delete from n where i in (select count(*) from t group by 2)".to_owned(),
            not_a_key("2"),
        ),
        (
            "update n set i = q.s from (select count(*) s from t group by 2) q".to_owned(),
            not_a_key("2"),
        ),
        (
            "delete from n where exists (select sum(i) from t group by 1)".to_owned(),
            not_a_key("SUM(I)"),
        ),
        (
            "merge into n using (select sum(i) s from t group by 1) q on n.i = q.s::varchar \
             when matched then delete"
                .to_owned(),
            not_a_key("S"),
        ),
        // Up to 128 sets run.
        (
            "select count(*) from (select count(*) from t group by cube(i, a, v, i, a, v, i))"
                .to_owned(),
            String::new(),
        ),
    ];
    let (svc, token) = session();
    let mut wrong = String::new();
    for (sql, expected) in &cases {
        let got = answer(&svc, &token, sql);
        let ok = if expected.is_empty() {
            !got.starts_with("ERR")
        } else {
            got == *expected
        };
        if !ok {
            // Writing to a `String` doesn't fail.
            let _ = writeln!(wrong, "{sql}\n  got  {got}\n  want {expected}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
