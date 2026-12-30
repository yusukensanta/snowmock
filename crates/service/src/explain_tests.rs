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
    assert_eq!(plan(&s, "explain show tables")[1], "1|0|-|Result|-|-|-|-|-");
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
fn explaining_takes_no_sequence_value() {
    let s = session();
    run(&s, "create sequence q");
    run(&s, "create table n (id int default q.nextval, a int)");
    for sql in [
        "explain select q.nextval",
        "explain insert into n (a) values (1)",
        "explain insert into n values (default, 1)",
        "explain update n set id = q.nextval",
        "explain merge into n using e on n.a = e.a when not matched then insert (a) values (e.a)",
    ] {
        run(&s, sql);
    }
    assert_eq!(shown(&run(&s, "select q.nextval").rows[0][0]), "1");
}

#[test]
fn a_describe_request_checks_too() {
    let (service, token) = session();
    let none = std::collections::BTreeMap::new();
    let describe = |sql: &str| service.describe(&token, sql, &none);
    assert!(describe("explain select nothing from e").is_err());
    let out = describe("explain select a from e").unwrap();
    assert_eq!(out.rows.len(), 0);
    assert_eq!(out.columns.len(), 10);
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
        "explain delete from e where nothing = 1",
        "explain update e set a = nothing",
        "explain update e set a = nofn(1)",
        "explain delete from e using nothing where 1 = 1",
        "explain merge into e using nothing n on e.a = n.a when matched then delete",
        "explain merge into e using (select 1 x) n on e.zz = n.x when matched then delete",
        "explain insert into e values (1)",
        "explain insert into e select 1",
        "explain create table e (a int)",
        "explain show tables in database nothing",
        "explain select $nope",
        "explain select get_ddl('table', 'nothing')",
    ] {
        assert!(s.0.execute(&s.1, sql).is_err(), "{sql}");
    }
    assert_eq!(count(&s, "e"), "2");
}

/// `id|parentOperators|operation|objects|expressions` of each operator.
fn operators(s: &(Service, String), sql: &str) -> Vec<String> {
    let rows = plan(s, sql);
    rows.iter()
        .skip(1)
        .map(|row| {
            let cells: Vec<&str> = row.split('|').collect();
            [cells[1], cells[2], cells[3], cells[4], cells[6]].join("|")
        })
        .collect()
}

#[test]
fn a_create_table_has_the_recorded_plan_and_creates_nothing() {
    // Recorded 2026-12-30.
    let s = session();
    for sql in [
        "create table u (a int not null default 1, b varchar) comment = 'c' cluster by (a)",
        "create or replace table e (z int)",
        "create table if not exists e (z int)",
        "create table if not exists e as select 1 a",
        "create table u like e",
        "create table u clone e",
        "create temporary table u (a int)",
    ] {
        assert_eq!(
            operators(&s, &format!("explain {sql}")),
            ["0|-|Result|-|-"],
            "{sql}"
        );
    }
    let ctas = "explain create or replace transient table u as select a + 1 x from e where a > 1";
    assert_eq!(
        operators(&s, ctas),
        [
            "0|-|Result|-|-",
            "1|[0]|CreateTableAsSelect|-|SNOWMOCK.D.PUBLIC.U",
            "2|[1]|TableScan|D.PUBLIC.E|-",
        ]
    );
    assert_eq!(
        operators(&s, "explain create table u as select 1 a")[2],
        "2|[1]|Generator|-|-"
    );
    assert_eq!(
        count(&s, "information_schema.tables where table_name = 'U'"),
        "0"
    );
    assert_eq!(count(&s, "e"), "2");
}

#[test]
fn a_create_table_that_would_fail_is_not_explained() {
    let s = session();
    for sql in [
        "create table e (a int)",
        "create table e as select 1 a",
        "create table u like nope",
        "create table u clone nope",
        "create table nope.u (a int)",
        "create table u (a int, a int)",
        "create table u (a nosuchtype)",
        "create table u (p, q) as select a from e",
        "create table u as select nope from e",
        "create table u (a int default nope.nextval)",
        "create table u (a int) data_retention_time_in_days = 91",
        "create table u (a date) as select true",
        "create or replace temporary table e (a int) copy grants",
    ] {
        let explained = s.0.execute(&s.1, &format!("explain {sql}"));
        let ran = s.0.execute(&s.1, sql);
        let (Err(explained), Err(ran)) = (explained, ran) else {
            panic!("{sql}: not refused by both")
        };
        assert_eq!(explained.error.code, ran.error.code, "{sql}");
        assert_eq!(explained.error.message, ran.error.message, "{sql}");
    }
}

#[test]
fn a_create_table_with_a_bind_is_explained_as_its_query_is() {
    let s = session();
    let sql = "explain create table u as select * from e where a = ?";
    assert_eq!(operators(&s, sql)[2], "2|[1]|TableScan|D.PUBLIC.E|-");
    assert_eq!(
        operators(&s, "explain create table u as select ? x")[2],
        "2|[1]|Generator|-|-"
    );
}
