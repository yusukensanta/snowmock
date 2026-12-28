//! What a bulk `INSERT` with array binds of text answers, as a driver sends a
//! large one through the bind stage. The snapshots were taken when such a list
//! still went through the engine as a `VALUES` list (#1184). One number has
//! changed since: the `AUTOINCREMENT` value after a failed insert, which now
//! takes one number a row, before two.

use std::collections::BTreeMap;
use std::fmt::Write;

use snowmock_core::Value;

use super::Fixture;
use crate::Bind;

const TYPES: [&str; 13] = [
    "number(5,2)",
    "int",
    "float",
    "varchar(5)",
    "boolean",
    "date",
    "time(3)",
    "timestamp_ntz",
    "timestamp_ltz",
    "timestamp_tz(3)",
    "binary(4)",
    "variant",
    "array",
];

const VALUES: [&str; 40] = [
    "",
    " ",
    "  12  ",
    "+5",
    "-0",
    "1e3",
    "1E-2",
    "123456789012345678901234567890123456789",
    "12.345",
    "99999",
    ".5",
    "5.",
    "1,000",
    "abc",
    "toolongvalue",
    "NULL",
    "\\N",
    "true",
    "yes",
    "on",
    "0",
    "NaN",
    "-inf",
    "2024-01-31",
    "01/31/2024",
    "31-Jan-2024",
    "2024-02-30",
    "0001-01-01",
    "10000-01-01",
    "12:34:56.123456789",
    "2024-01-31 12:34:56 +0900",
    "2024-01-31T12:34:56Z",
    "9999-12-31 23:59:59.999999999",
    "1700000000",
    "deadBEEF",
    "xyz",
    "{\"a\":1}",
    "[1,2]",
    "\u{1}x",
    "é🎉",
];

/// What `sql` answers with a text array for each `?`: its rows, or its error.
fn answer(f: &Fixture, sql: &str, columns: &[&[Option<&str>]]) -> String {
    let binds: BTreeMap<usize, Bind> = columns
        .iter()
        .enumerate()
        .map(|(i, values)| {
            let values = values.iter().map(|v| v.map(str::to_string)).collect();
            (i + 1, Bind::array("TEXT", values))
        })
        .collect();
    match f.svc.execute_with_binds(&f.token, sql, &binds) {
        Err(e) => {
            let e = e.error;
            format!(
                "ERR {} {} {}",
                e.code,
                e.sqlstate,
                e.message.replace('\n', "\\n")
            )
        }
        Ok(out) => {
            let cell = |v: &Value| match v {
                Value::Text(t) => format!("{t:?}"),
                Value::Null => "NULL".into(),
                v => format!("{v:?}"),
            };
            let rows: Vec<String> = out
                .rows
                .iter()
                .map(|row| row.iter().map(cell).collect::<Vec<_>>().join(", "))
                .collect();
            rows.join(" | ")
        }
    }
}

#[test]
fn every_odd_value_into_every_type() {
    let f = Fixture::new();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    let mut seen = String::new();
    for ty in TYPES {
        f.run(&format!("create or replace table t (c {ty})"));
        for value in VALUES {
            f.run("truncate table t");
            let done = answer(&f, "insert into t values (?)", &[&[Some(value)]]);
            let stored = answer(&f, "select c::varchar from t", &[]);
            writeln!(seen, "{ty} <- {value:?}: {done} => {stored}").unwrap();
        }
    }
    insta::assert_snapshot!(seen);
}

#[test]
fn what_is_around_the_values() {
    let f = Fixture::new();
    f.run("alter session set timezone = 'America/Los_Angeles'");
    f.run("create sequence seq start = 100");
    let mut seen = String::new();
    let mut step = |sql: &str, columns: &[&[Option<&str>]]| {
        let said = answer(&f, sql, columns);
        writeln!(seen, "> {sql}  {columns:?}\n{said}").unwrap();
    };
    let ids: &[Option<&str>] = &[Some("1"), Some("2"), Some("3")];
    let names: &[Option<&str>] = &[Some("a"), None, Some("toolongvalue")];
    let bad: &[Option<&str>] = &[Some("1"), Some("x"), Some("y")];
    let nulls: &[Option<&str>] = &[None, None, None];
    step(
        "create or replace table t (a int, b varchar(5), z int default 7)",
        &[],
    );
    step("insert into t values (?, ?, ?)", &[ids, ids, ids]);
    step("insert into t (b, a) values (?, ?)", &[ids, ids]);
    step("insert into t (a, b) values (?, ?)", &[ids, names]);
    step("insert into t (a, b) values (?, ?)", &[bad, names]);
    step("insert into t (a) values (?)", &[bad]);
    step("insert into t (a) values (?)", &[nulls]);
    step("insert into t (a, b) values (?)", &[ids]);
    step("insert into t (a) values (?, ?)", &[ids, ids]);
    step("insert into t values (?, ?)", &[ids, ids]);
    step("insert into t (nope) values (?)", &[ids]);
    step("insert into t (a, a) values (?, ?)", &[ids, ids]);
    step("insert into t (a, b) values (?, ?)", &[ids, &[Some("a")]]);
    step("insert into t (a) values (?)", &[&[]]);
    step("insert into t (a, b) values (?, 'const')", &[ids]);
    step("insert into t (a) values (? + 1)", &[ids]);
    step("select * from t order by a, b, z", &[]);
    step("insert overwrite into t (a) values (?)", &[ids]);
    step("select * from t order by a", &[]);
    step("begin", &[]);
    step("insert into t (a) values (?)", &[ids]);
    step("rollback", &[]);
    step("select count(*) from t", &[]);
    step(
        "create or replace table t (id int autoincrement, n int default seq.nextval, a int, \
         b varchar(5) default 'd', c int not null)",
        &[],
    );
    step("insert into t (a, c) values (?, ?)", &[ids, nulls]);
    step("insert into t (a, c) values (?, ?)", &[ids, ids]);
    step(
        "select count(*), count(distinct id), count(distinct n), min(id) from t",
        &[],
    );
    insta::assert_snapshot!(seen);
}

/// Every row arrives, past the number that one batch of the engine has.
#[test]
fn a_long_array_arrives_whole() {
    let f = Fixture::new();
    f.run("create table u (a int, b varchar)");
    let numbers: Vec<String> = (1..=30_000).map(|i| i.to_string()).collect();
    let column: Vec<Option<&str>> = numbers.iter().map(|n| Some(n.as_str())).collect();
    let done = answer(&f, "insert into u values (?, ?)", &[&column, &column]);
    let held = answer(
        &f,
        "select count(*), count(distinct a), sum(a), max(b) from u",
        &[],
    );
    insta::assert_snapshot!(format!("{done}\n{held}"));
}
