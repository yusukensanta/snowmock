//! A column of numbers and texts over a set operation is a number (#1058,
//! #1218): each statement answers, and stores, as it does with the number
//! written for the text, which is Snowflake's answer on the sample recorded
//! 2026-12-28.
//!
//! CI runs one statement in 9. For all of them:
//!
//! ```sh
//! SNOWMOCK_TEXTS=1 cargo test -p snowmock-service --test it text_beside_numbers
//! ```

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The branches of the union, with the text written `'…'`.
const BRANCHES: [&[&str]; 7] = [
    &["1", "'1'"],
    &["1", "'2'"],
    &["'2.50'", "1"],
    &["null", "'7'", "1.5"],
    &["'-3.25'", "7"],
    &["'12345'", "0.001"],
    &["1::number(10,2)", "'3'"],
];

/// Where `{u}` is the union with the column `x`.
const QUERIES: [&str; 7] = [
    "select {e} from ({u}) order by 1",
    "with o as ({u}) select {e} from o order by 1",
    "select (y + 1) * 2 from (select {e} y from ({u})) order by 1",
    "select {e} from (select x, 2 y from ({u})) order by 1",
    "select count(*) from ({u}) where {e} is not null",
    "select {e} from ({u}) group by 1 order by 1",
    "select x from ({u}) order by {e}, 1",
];

/// Writes into the text column `b` of `m(a, b)`; `select * from m` follows.
const WRITES: [&str; 4] = [
    "insert into m select 0, {e} from ({u})",
    "create or replace table m as select 0 a, ({e})::varchar b from ({u})",
    "update m set b = s.v from (select {e} v from ({u}) order by 1 limit 1) s",
    "merge into m using (select x, 2 y from ({u})) s on m.a = s.x \
     when matched then update set b = {e} when not matched then insert values (s.x, {e})",
];

const EXPRESSIONS: [&str; 40] = [
    "x",
    "x + 1",
    "x - 1",
    "x * 2",
    "x / 2",
    "x % 2",
    "x / x",
    "-x",
    "x + x",
    "1.5 + x",
    "x + '1.5'",
    "x + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1",
    "abs(x)",
    "round(x)",
    "floor(x)",
    "ceil(x)",
    "sign(x)",
    "mod(x, 2)",
    "trunc(x, 1)",
    "coalesce(x, 0) + 1",
    "nvl(x, 0) * 2",
    "coalesce(x, 0)",
    "iff(true, x, 0)",
    "iff(true, x, 0) - 1",
    "case when x > 1 then x else 0 end",
    "greatest(x, 0)",
    "(x + 1) || 'a'",
    "length(x + 0)",
    "x = 1",
    "x in (1, 2)",
    "x between 1 and 3",
    "case x when 1 then 'a' else 'b' end",
    "x::float + 1",
    "x::number(18,5) + 1",
    "x::varchar",
    "x || 'a'",
    "length(x)",
    "concat(x, '!')",
    "x + y",
    "zeroifnull(x) + 1",
];

/// Aggregates, which take no `group by 1`.
const AGGREGATES: [&str; 8] = [
    "sum(x) + 1",
    "avg(x) * 2",
    "max(x) - min(x)",
    "count(x + 1)",
    "sum(x * 2)",
    "count(distinct x + 1)",
    "median(distinct x + 1)",
    "listagg(x, ',') within group (order by x)",
];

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

/// The statements, each a list to run in turn.
fn statements() -> Vec<(&'static [&'static str], Vec<String>)> {
    let mut all = Vec::new();
    for branches in BRANCHES {
        for query in QUERIES {
            for e in EXPRESSIONS {
                if !e.contains('y') || query.contains(" y ") {
                    all.push((branches, vec![query.replace("{e}", e)]));
                }
            }
        }
        for e in AGGREGATES {
            for query in &QUERIES[..3] {
                all.push((branches, vec![query.replace("{e}", e)]));
            }
        }
        for write in WRITES {
            for e in EXPRESSIONS {
                if !e.contains('y') || write.contains(" y ") {
                    let setup = "create or replace table m(a int, b varchar)";
                    all.push((
                        branches,
                        vec![
                            setup.to_string(),
                            "insert into m values (2, 'old'), (9, 'kept')".to_string(),
                            write.replace("{e}", e),
                            "select * from m order by a, b".to_string(),
                        ],
                    ));
                }
            }
        }
    }
    all
}

#[test]
fn a_column_of_numbers_and_texts_is_a_number() {
    let every = std::env::var("SNOWMOCK_TEXTS").map_or(9, |n| n.parse().unwrap());
    let (svc, token) = session();
    let answer = |sql: &str| match svc.execute(&token, sql) {
        Ok(out) => {
            let types: Vec<String> = out
                .columns
                .iter()
                // Without the precision and the length: a number written for the
                // text loses its digits through a union here (#231).
                .map(|c| match c.ty {
                    SfType::Number { scale, .. } => format!("NUMBER(,{scale})"),
                    ref other => {
                        let ty = other.to_string();
                        ty.split('(').next().unwrap_or_default().to_string()
                    }
                })
                .collect();
            let rows: Vec<String> = out.rows.iter().map(|r| format!("{r:?}")).collect();
            format!("{types:?} {rows:?}")
        }
        Err(e) => format!("ERR {}", e.error.code),
    };
    let union = |branches: &[&str], texts: bool| {
        let selects: Vec<String> = branches
            .iter()
            .map(|b| {
                let b = if texts {
                    (*b).to_string()
                } else {
                    b.replace('\'', "")
                };
                format!("select {b} x")
            })
            .collect();
        selects.join(" union all ")
    };
    let mut wrong = Vec::new();
    for (branches, list) in statements().into_iter().step_by(every) {
        let run = |texts: bool| {
            let union = union(branches, texts);
            let mut answers = list.iter().map(|sql| answer(&sql.replace("{u}", &union)));
            // A write's own answer and what it left.
            answers
                .by_ref()
                .collect::<Vec<_>>()
                .split_off(list.len().saturating_sub(2))
        };
        let (got, want) = (run(true), run(false));
        let sql = list[list.len().saturating_sub(2)].replace("{u}", &union(branches, true));
        if let Ok(path) = std::env::var("DUMP") {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            writeln!(f, "{sql}\t{}\t{}", got.join(" | "), want.join(" | ")).unwrap();
        }
        if got != want {
            wrong.push(format!("{sql}\n  got {got:?}\n  want {want:?}"));
        }
    }
    let count = wrong.len();
    wrong.sort_by_key(String::len);
    wrong.truncate(6);
    assert!(wrong.is_empty(), "{count}:\n{}", wrong.join("\n"));
}

/// `UPPER` gives the number's text, so it is not among the expressions above,
/// whose answers are numbers.
#[test]
fn upper_of_the_column_is_the_text_of_its_number() {
    let (svc, token) = session();
    let sql = "select upper(x) from (select '2.50' x union all select 1 x) order by 1";
    let out = svc.execute(&token, sql).unwrap();
    let rows = vec![
        vec![Value::Text("1.0".into())],
        vec![Value::Text("2.5".into())],
    ];
    assert_eq!(out.rows, rows);
}

/// The sides of a recursive CTE have to agree on a column, also on minus a text.
#[test]
fn minus_a_text_recurses() {
    let (svc, token) = session();
    let sql = "with recursive r(n, i) as (select -t, 1 from (select column1::varchar t \
               from values ('5'), ('6')) union all select n - 1, i + 1 from r where i < 2) \
               select n from r";
    assert_eq!(svc.execute(&token, sql).unwrap().rows.len(), 4);
}

/// A text function or a `LIKE` on the column changes nothing about what a
/// conditional of it stores (recorded on Snowflake 2026-12-29, #1271).
#[test]
fn a_conditional_beside_a_text_function_stores_the_number() {
    let (svc, token) = session();
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    for value in [
        "iff(true, x, 0)",
        "case when true then x else 0 end",
        "coalesce(x, 0)",
    ] {
        for condition in ["upper(x) <> 'z'", "x like '%'"] {
            run("create or replace table w(b varchar)");
            run(&format!(
                "insert into w select {value} from (select 1 x union all select '2') \
                 where {condition}"
            ));
            let rows = run("select b from w order by b").rows;
            let wanted = ["1", "2"].map(|b| vec![Value::Text(b.into())]);
            assert_eq!(rows, wanted, "{value} where {condition}");
        }
    }
}

/// Typed before planning, a branch that reads the column beside a text that
/// isn't a number fails, as on Snowflake (recorded 2026-12-29, #1271); up to
/// v0.20.0 it answered.
#[test]
fn a_text_that_is_no_number_beside_the_column_is_refused() {
    let (svc, token) = session();
    let sql = "select case when x like '1%' then x else 'no' end \
               from (select 1 x union all select '2')";
    let error = svc.execute(&token, sql).unwrap_err().error;
    assert_eq!(error.code, "100038", "{}", error.message);
    assert_eq!(error.message, "Numeric value 'no' is not recognized");
}

/// Under an outer `UNION ALL` the column keeps its type beside `UPPER`, as on
/// Snowflake (recorded 2026-12-29, #1305).
#[test]
fn upper_under_an_outer_union_keeps_the_type() {
    let (svc, token) = session();
    for (sql, ty) in [
        (
            "with c as (select x from (select 1e20::float x union all select '0.1')) \
             select x, upper(x) from c union all select 7, 'z'",
            "FLOAT",
        ),
        (
            "select x, upper(x) from (select x from (select 1 x union all select '2')) \
             union all select 7, 'z'",
            "NUMBER(1,0)",
        ),
    ] {
        let out = svc.execute(&token, sql);
        let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        assert_eq!(out.columns[0].ty.to_string(), ty, "{sql}");
        assert_eq!(out.rows.len(), 3, "{sql}");
    }
}

/// Where a cell can't be marked, or what reads the column can't be planned for a
/// number, the column is typed after planning. These answered so before cells
/// were marked, and still do.
#[test]
fn what_marks_cannot_type_still_answers() {
    let (svc, token) = session();
    for setup in [
        "create table n(x number(38,0))",
        "insert into n values (1), (3)",
        "create table s(x varchar)",
        "insert into s values ('2'), ('2.50')",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    let answer = |sql: &str| {
        let out = svc.execute(&token, sql);
        let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
        (types.join(" "), out.rows.len())
    };
    for (sql, types, rows) in [
        // A `*`, `VALUES` and `BY NAME`.
        (
            "select x + x from (select * from s union all select * from n)",
            "NUMBER(38,5)",
            4,
        ),
        (
            "select x + 1 from (select 1 x, 'a' y union all by name select 'b' y, '2.5' x)",
            // Snowflake's type (recorded 2026-12-28), now that the literals are
            // read through the projections of `BY NAME`.
            "NUMBER(4,1)",
            2,
        ),
        (
            "select x + 1 from (select x from n union all values ('2.5'))",
            "NUMBER(38,5)",
            3,
        ),
        // A text function, and a `LIKE`.
        (
            "select x * x, x like '2%' from (select 1 x union all select '2.5')",
            "NUMBER(4,2) BOOLEAN",
            2,
        ),
        // A text that no row needs.
        (
            "select count(*) from (select 1 x union all select 'abc')",
            "NUMBER(18,0)",
            1,
        ),
        (
            "select x * 2 from (select 1 x union all select 'abc') where 1 = 0",
            "NUMBER(19,5)",
            0,
        ),
        // The outer union is typed after the inner one.
        (
            "select x * 3 from (select 1 x union all (select '2' union select 2))",
            "NUMBER(2,0)",
            2,
        ),
        // A table's text column read as a number is as a statement casts it.
        (
            "select x::number(18,5) + 1 from s group by x + 1",
            "NUMBER(19,5)",
            2,
        ),
    ] {
        assert_eq!(answer(sql), (types.to_string(), rows), "{sql}");
    }
}
