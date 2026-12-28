//! What an `INSERT` of a `VALUES` list of constants answers. The snapshots were
//! taken when every such list went through the engine as a `VALUES` list
//! (#1192), so they hold whatever way is taken today to the same answers and
//! error texts. One answer differs since: a failed insert takes one sequence
//! number a row, where it took two.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, RequestedContext, Service};

const TYPES: [&str; 9] = [
    "number(10,2)",
    "int",
    "float",
    "varchar",
    "varchar(5)",
    "boolean",
    "date",
    "timestamp_ntz",
    "variant",
];

const LITERALS: [&str; 26] = [
    "NULL",
    "''",
    "'abc'",
    "'1.50'",
    "1.50",
    "1",
    "1.255",
    "-3",
    "TRUE",
    "'true'",
    "'2024-01-31'",
    "1e2",
    "123456789012345678901234567890",
    "0.000000000000000000000001",
    "'  7 '",
    "'2024-01-31'::date",
    "DEFAULT",
    "-0.0",
    // At the ends: one that rounds over `NUMBER(10,2)`, the longest numbers
    // there are and one digit more.
    "99999999.999",
    "9999999.999",
    "99999999999999999999999999999999999999",
    "123456789012345678901234567890123456789",
    // Below 1, which the compiler casts, and such casts as a user writes them.
    "0.5",
    "-.05",
    "0.5::decimal(2,1)",
    "0.55::decimal(2,1)",
];

struct Session {
    svc: Service,
    token: String,
}

impl Session {
    fn new() -> Self {
        let now = Timestamp::from_micros(1_710_072_000_000_000);
        let svc = Service::new(Arc::new(VirtualClock::starting_at(now)));
        let user = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let token = svc
            .login(&user, &RequestedContext::default())
            .unwrap()
            .session_token;
        let session = Self { svc, token };
        session.answer("create database d");
        session.answer("alter session set timezone = 'America/Los_Angeles'");
        session
    }

    /// What `sql` answers: its rows, or its error.
    fn answer(&self, sql: &str) -> String {
        match self.svc.execute(&self.token, sql) {
            Err(e) => {
                let e = e.error;
                let message = e.message.replace('\n', "\\n");
                format!("ERR {} {} {message}", e.code, e.sqlstate)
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
}

/// Every pair of literals, in both orders, as the two rows of one column.
#[test]
fn two_rows_of_one_column() {
    let session = Session::new();
    let mut seen = String::new();
    for ty in TYPES {
        session.answer(&format!("create or replace table t (c {ty})"));
        for first in LITERALS {
            for second in LITERALS {
                session.answer("truncate table t");
                let done = session.answer(&format!("insert into t values ({first}), ({second})"));
                let stored = session.answer("select c::varchar from t");
                writeln!(seen, "{ty} <- {first}, {second}: {done} => {stored}").unwrap();
            }
        }
    }
    insta::assert_snapshot!(seen);
}

#[test]
fn other_shapes_of_a_list() {
    let session = Session::new();
    session.answer("create sequence seq start = 100");
    let mut seen = String::new();
    let mut step = |sql: &str| {
        let shown: String = sql.chars().take(120).collect();
        writeln!(seen, "> {shown}\n{}", session.answer(sql)).unwrap();
    };
    step("create or replace table t (a int, b varchar(5), z int default 7)");
    for sql in [
        "insert into t values (1, 'a', 2)",
        "insert into t (b, a) values ('a', 1), ('b', 2)",
        "insert into t (a, b) values (1, 'a'), (2, 'toolongvalue')",
        "insert into t (a, b) values (1, 'a'), ('x', 'b'), ('y', 'c')",
        "insert into t (a) values (NULL), (NULL)",
        "insert into t values (1, 'a')",
        "insert into t values (1, 'a', 2), (1, 'a')",
        "insert into t values (1, 'a'), (1, 'a', 2)",
        "insert into t (a) values (1, 2), (3, 4)",
        "insert into t (nope) values (1), (2)",
        "insert into t (a, a) values (1, 2)",
        "insert into t (a, b) values (1, 'it''s'), (2, 'é🎉'), (3, '\\n')",
        "insert into t (a, b) values (+5, $$x$$), (-5, N'y')",
        "insert into t (a, z) values (1, DEFAULT), (2, 3)",
        "insert into t (a, b) values (1 + 1, 'a'), (2, upper('b'))",
        "insert into t (a, b) values (seq.nextval, 'a'), (seq.nextval, 'b')",
        "insert into t values (1, 'a', 2), (2, 'b', 3) order by 1",
        "insert overwrite into t (a) values (1), (2)",
        "select * from t order by a, b, z",
        "begin",
        "insert into t (a) values (1), (2), (3)",
        "rollback",
        "select count(*) from t",
    ] {
        step(sql);
    }
    // The bad row far down, and first: the error names it the same way.
    let rows = |bad: usize| {
        (1..=5000)
            .map(|i| {
                if i == bad {
                    "('x')".to_string()
                } else {
                    format!("({i})")
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    step(&format!("insert into t (a) values {}", rows(1)));
    step(&format!("insert into t (a) values {}", rows(5000)));
    step(&format!("insert into t (a) values {}", rows(0)));
    step("select count(*), count(distinct a), sum(a) from t");
    step(
        "create or replace table t (id int autoincrement, n int default seq.nextval, a int, \
         b varchar(5) default 'd', c int not null)",
    );
    step("insert into t (a, c) values (1, NULL), (2, NULL)");
    step("insert into t (a, c) values (1, 1), (2, 2), (3, 3)");
    step("select count(*), count(distinct id), count(distinct n), min(id) from t");
    insta::assert_snapshot!(seen);
}

/// Array bindings that no placeholder uses decide what a list inserts, as they
/// did: a list of one row is repeated for each element, a longer one is
/// refused.
#[test]
fn a_list_sent_with_array_bindings() {
    let session = Session::new();
    session.answer("create table t (c int)");
    let values = vec![Some("7".to_string()); 3];
    let binds = BTreeMap::from([(1, Bind::array("TEXT", values))]);
    let run = |sql| {
        session
            .svc
            .execute_with_binds(&session.token, sql, &binds)
            .map_err(|e| e.error.code)
    };
    run("insert into t values (1)").unwrap();
    assert_eq!(session.answer("select count(*)::varchar from t"), "\"3\"");
    let refused = run("insert into t values (1), (2)").unwrap_err();
    assert_eq!(refused, "SNOWMOCK-0001");
}

/// The table that holds the values is not one that the statement reads.
#[test]
fn an_insert_of_literal_rows_scans_nothing() {
    let session = Session::new();
    session.answer("create table t (c int)");
    for sql in [
        "insert into t values (1), (2)",
        "insert overwrite into t values (3)",
    ] {
        let out = session.svc.execute(&session.token, sql).unwrap();
        assert_eq!(out.scan, None, "{sql}");
    }
}

/// Binary literals, as a driver writes `bytes`, alone, with each other and
/// with what else a column can hold, in both input formats.
#[test]
fn binary_literals() {
    let cells = [
        "NULL", "X''", "X'41'", "X'4142'", "x'6a6B'", "X'ABC'", "X'ZZ'", "'41'", "''", "1",
    ];
    let session = Session::new();
    let mut seen = String::new();
    for format in ["HEX", "BASE64"] {
        session.answer(&format!(
            "alter session set binary_input_format = '{format}'"
        ));
        for ty in ["binary", "binary(1)", "varchar", "number", "variant"] {
            session.answer(&format!("create or replace table t (c {ty})"));
            for first in cells {
                for second in cells {
                    session.answer("truncate table t");
                    let done =
                        session.answer(&format!("insert into t values ({first}), ({second})"));
                    let stored = session.answer("select c::varchar from t");
                    writeln!(
                        seen,
                        "{format} {ty} <- {first}, {second}: {done} => {stored}"
                    )
                    .unwrap();
                }
            }
        }
    }
    // The row that is too long, far down.
    session.answer("create or replace table t (id int, c binary(1) not null)");
    for bad in ["X'4142'", "NULL"] {
        let rows: Vec<String> = (0..5000)
            .map(|i| {
                let cell = if i == 4000 { bad } else { "X'41'" };
                format!("({i}, {cell})")
            })
            .collect();
        let done = session.answer(&format!("insert into t values {}", rows.join(", ")));
        let count = session.answer("select count(*) from t");
        writeln!(seen, "{bad} in row 4000: {done} => {count}").unwrap();
    }
    insta::assert_snapshot!(seen);
}

/// The bytes are stored as written whatever the output format is, as Snowflake
/// does (recorded 2026-12-28), by the engine's way for a `VALUES` list too,
/// which computed cells go (#1230).
#[test]
fn binary_literals_with_base64_output() {
    let session = Session::new();
    session.answer("create table t (c binary)");
    session.answer("alter session set binary_output_format = 'BASE64'");
    for cells in ["(X'41')", "(X'000000'), (NULL)"] {
        session.answer("truncate table t");
        session.answer(&format!("insert into t values {cells}"));
        let stored = session.answer("select hex_encode(c) from t where c is not null");
        let expected = if cells.contains("41") {
            "\"41\""
        } else {
            "\"000000\""
        };
        assert_eq!(stored, expected, "{cells}");
    }
    let hex = |cells: &str| {
        session.answer("truncate table t");
        let done = session.answer(&format!("insert into t values {cells}"));
        let stored = session.answer("select hex_encode(c) from t order by 1");
        (done, stored)
    };
    for (cells, expected) in [
        ("(coalesce(X'41', X'42'))", "\"41\""),
        (
            "(X'000000'), (to_binary('41', 'HEX'))",
            "\"000000\" | \"41\"",
        ),
        ("(iff(true, X'41', X'42')), (X'4142')", "\"41\" | \"4142\""),
    ] {
        let (done, stored) = hex(cells);
        assert_eq!(stored, expected, "{cells}: {done}");
    }
    // An odd number of digits is no literal (#1231).
    let (done, _) = hex("(X'ABC')");
    assert!(done.starts_with("ERR 001832"), "{done}");
}
