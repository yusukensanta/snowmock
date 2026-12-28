//! Snowflake Scripting as Snowflake ran it: each statement of
//! `tests/recorded_scripting/*.txt` runs again (see `replay/mod.rs`).
//!
//! Recorded on 2026-12-26 against Snowflake 10.44.

#![allow(clippy::unwrap_used)]

use crate::replay::{self, replay};
use snowmock_core::Value;
use snowmock_service::Bind;

#[test]
fn execute_immediate() {
    replay(
        "execute_immediate",
        include_str!("../recorded_scripting/execute_immediate.txt"),
    );
}

#[test]
fn blocks() {
    replay("blocks", include_str!("../recorded_scripting/blocks.txt"));
}

#[test]
fn exceptions() {
    replay(
        "exceptions",
        include_str!("../recorded_scripting/exceptions.txt"),
    );
}

#[test]
fn loops() {
    replay("loops", include_str!("../recorded_scripting/loops.txt"));
}

#[test]
fn for_each() {
    replay(
        "for_each",
        include_str!("../recorded_scripting/for_each.txt"),
    );
}

#[test]
fn cursors() {
    replay("cursors", include_str!("../recorded_scripting/cursors.txt"));
}

#[test]
fn calls() {
    replay("calls", include_str!("../recorded_scripting/calls.txt"));
}

#[test]
fn functions() {
    replay(
        "functions",
        include_str!("../recorded_scripting/functions.txt"),
    );
}

/// Binds of a driver, which the recordings don't have.
#[test]
fn a_bind_can_be_the_text_and_belongs_to_the_text() {
    let (svc, token) = replay::session();
    let run = |sql: &str, binds: &[Bind]| {
        let binds = (1..).zip(binds.iter().cloned()).collect();
        svc.execute_with_binds(&token, sql, &binds)
            .map(|out| out.rows)
            .map_err(|e| e.error.code)
    };
    let text = |v: &str| Bind::new("TEXT", Some(v));
    let one = |v: &str| Ok(vec![vec![Value::text(v)]]);
    assert_eq!(run("execute immediate ?", &[text("select 'a'")]), one("a"));
    assert_eq!(
        run("execute immediate :2", &[text("x"), text("select ?")]),
        one("x")
    );
    assert_eq!(run("execute immediate 'select ?'", &[text("b")]), one("b"));
    let null = Bind::new("TEXT", None);
    assert_eq!(run("execute immediate ?", &[null]), Err("092238".into()));
    for sql in ["put file:///tmp/a @~", " /* a */ GET @~ file:///tmp/"] {
        let refused = run("execute immediate ?", &[text(sql)]);
        assert_eq!(refused, Err("SNOWMOCK-0001".into()), "{sql}");
    }
}

/// `--` in the path of a stage is no comment.
#[test]
fn a_query_in_brackets_can_read_a_stage() {
    let (svc, token) = replay::session();
    let run = |sql: &str| svc.execute(&token, sql).map(|out| out.rows).unwrap();
    run("create stage s");
    run(
        "copy into @s/a--b.csv from (select 7) single=true file_format=(type=csv compression=none)",
    );
    let rows = run("execute immediate (select $1 from @s/a--b.csv) ;");
    assert_eq!(rows, [[Value::text("7")]]);
}

/// Describing runs nothing, and gives the columns of the statement in the text.
#[test]
fn a_description_is_that_of_the_text() {
    let (svc, token) = replay::session();
    let none = std::collections::BTreeMap::new();
    let out = svc.describe(&token, "execute immediate 'select ? as a, 2 as b'", &none);
    let out = out.unwrap();
    let names: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!((names, out.bind_count), (vec!["A", "B"], 1));
    svc.describe(&token, "execute immediate 'create table t (a int)'", &none)
        .unwrap();
    assert!(svc.execute(&token, "select * from t").is_err());
}

/// Forms of `IDENTIFIER` that the recordings don't have.
#[test]
fn identifier_names_what_a_statement_calls() {
    let (svc, token) = replay::session();
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .map(|out| out.rows)
            .map_err(|e| e.error.code)
    };
    run("create schema if not exists d.public").unwrap();
    run(
        "create procedure d.public.p() returns table (x int) language sql as \
         'declare r resultset; begin r := (select 1); return table(r); end'",
    )
    .unwrap();
    run("set t = 'd.public.p'").unwrap();
    let one = Ok(vec![vec![Value::Number {
        unscaled: 1,
        scale: 0,
    }]]);
    for sql in [
        "call identifier /* c */ ($t)()",
        "call identifier -- c\n ( /* c */ 'd.public.p' // c\n )()",
        "select * from table(identifier($t)())",
        "select * from table(identifier('d.public.p')())",
    ] {
        assert_eq!(run(sql), one, "{sql}");
    }
}
