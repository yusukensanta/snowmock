//! `EXPLAIN`: the recorded columns and forms of 2026-12-26, with a plan of
//! snowmock's own in them. Nothing is run.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};

use crate::{Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let service = Service::new(Arc::new(clock));
    let user = Credentials {
        account: None,
        user: Some("alice".into()),
    };
    let login = service.login(&user, &RequestedContext::default());
    let s = (service, login.unwrap().session_token);
    for sql in [
        "create database d",
        "use schema d.public",
        "create table e (a int, b varchar)",
        "insert into e values (1, 'x'), (2, 'y')",
        "create view v as select a from e",
    ] {
        run(&s, sql);
    }
    s
}

fn run((service, token): &(Service, String), sql: &str) -> QueryOutcome {
    service
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
}

fn shown(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::Text(t) => t.clone(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        other => format!("{other:?}"),
    }
}

/// The rows without the bytes, which depend on how Parquet packs them.
fn plan(s: &(Service, String), sql: &str) -> Vec<String> {
    let out = run(s, sql);
    out.rows
        .iter()
        .map(|r| r[..9].iter().map(shown).collect::<Vec<_>>().join("|"))
        .collect()
}

fn count(s: &(Service, String), from: &str) -> String {
    shown(&run(s, &format!("select count(*) from {from}")).rows[0][0])
}

#[test]
fn the_columns_are_snowflakes() {
    let s = session();
    let out = run(&s, "explain select * from e");
    let columns: Vec<String> = out
        .columns
        .iter()
        .map(|c| format!("{} {} {}", c.name, c.ty, c.nullable))
        .collect();
    assert_eq!(
        columns,
        [
            "step NUMBER(9,0) true",
            "id NUMBER(9,0) true",
            "parentOperators VARCHAR(16777216) true",
            "operation VARCHAR(16777216) true",
            "objects VARCHAR(16777216) true",
            "alias VARCHAR(16777216) true",
            "expressions VARCHAR(16777216) true",
            "partitionsTotal NUMBER(38,0) true",
            "partitionsAssigned NUMBER(38,0) true",
            "bytesAssigned NUMBER(38,0) true",
        ]
    );
    assert!(matches!(out.rows[0][9], Value::Number { unscaled, .. } if unscaled > 0));
}

#[test]
fn a_plan_has_the_tables_it_reads() {
    let s = session();
    assert_eq!(
        plan(&s, "explain select * from e where a > 1"),
        [
            "-|-|-|GlobalStats|-|-|-|1|1",
            "1|0|[-1]|TableScan|D.PUBLIC.E|-|-|1|1",
        ]
    );
    // Through a view, the table under it.
    assert_eq!(
        plan(&s, "explain using tabular select * from v")[1],
        "1|0|[-1]|TableScan|D.PUBLIC.E|-|-|1|1"
    );
    assert_eq!(
        plan(&s, "explain select 1"),
        [
            "-|-|-|GlobalStats|-|-|-|0|0",
            "1|0|[-1]|Generator|-|-|1|-|-"
        ]
    );
    run(&s, "create table f (a int)");
    assert_eq!(
        plan(&s, "explain select * from e join f using (a)"),
        [
            "-|-|-|GlobalStats|-|-|-|1|1",
            "1|0|[-1]|Result|-|-|-|-|-",
            "1|1|[0]|TableScan|D.PUBLIC.E|-|-|1|1",
            "1|2|[0]|TableScan|D.PUBLIC.F|-|-|0|0",
        ]
    );
}

#[test]
fn statements_that_change_rows_are_not_run() {
    let s = session();
    assert_eq!(
        plan(&s, "explain insert into e values (9, 'z')"),
        [
            "-|-|-|GlobalStats|-|-|-|0|0",
            "1|0|-|Result|-|-|number of rows inserted|-|-",
            "1|1|[0]|Insert|D.PUBLIC.E|-|-|-|-",
            "1|2|[1]|Generator|-|-|-|-|-",
        ]
    );
    for sql in [
        "explain delete from e where a = 1",
        "explain update e set a = 0",
        "explain insert overwrite into e select * from e",
        "explain merge into e using (select 1 a) n on e.a = n.a when matched then delete",
    ] {
        run(&s, sql);
        assert_eq!(count(&s, "e"), "2", "{sql}");
    }
    run(&s, "explain create table g (a int)");
    assert!(s.0.execute(&s.1, "select * from g").is_err());
}

#[test]
fn as_text_and_as_json() {
    let s = session();
    let one = |sql: &str| {
        let out = run(&s, sql);
        assert_eq!(out.columns[0].name, "content");
        shown(&out.rows[0][0])
    };
    assert_eq!(
        one("explain using text select 1"),
        "GlobalStats:\n    partitionsTotal=0\n    partitionsAssigned=0\n    bytesAssigned=0\nOperations:\n1:0     ->Generator  1  \n"
    );
    assert_eq!(
        one("EXPLAIN USING JSON select 1"),
        "{\"GlobalStats\":{\"partitionsTotal\":0,\"partitionsAssigned\":0,\"bytesAssigned\":0},\"Operations\":[[{\"id\":0,\"operation\":\"Generator\",\"expressions\":[\"1\"],\"parentOperators\":[-1]}]]}"
    );
    let json = one("explain using json select * from e");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["Operations"][0][0]["objects"][0], "D.PUBLIC.E");
    assert_eq!(value["GlobalStats"]["partitionsAssigned"], 1);
    let text = one("explain using text delete from e where a = 9");
    assert!(
        text.ends_with(
            "1:0     ->Result  number of rows deleted  \n1:1          ->Delete  D.PUBLIC.E  \n"
        ),
        "{text}"
    );
}

#[test]
fn what_would_fail_fails() {
    let s = session();
    for sql in [
        "explain select * from nothing",
        "explain select nothing from e",
        "explain insert into e select * from nothing",
        "explain insert into e (nothing) values (1)",
        "explain delete from nothing",
        "explain using xml select 1",
        "explain explain select 1",
        "explain drop table e",
        "explain use schema d.public",
    ] {
        assert!(s.0.execute(&s.1, sql).is_err(), "{sql}");
    }
    assert_eq!(count(&s, "e"), "2");
}
