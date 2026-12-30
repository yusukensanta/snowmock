//! The pipe operator `->>` (#1404), as recorded on Snowflake 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn number(n: i128) -> Value {
    Value::Number {
        unscaled: n,
        scale: 0,
    }
}

#[test]
fn a_statement_reads_the_results_before_it() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        let done = svc.execute(&token, sql);
        done.map(|out| out.rows).map_err(|e| e.error)
    };
    run("create database d").unwrap();
    run("create table t (x int)").unwrap();

    for (sql, rows) in [
        ("select 1 a ->> select * from $1", vec![vec![number(1)]]),
        ("select 1 a ->> select $1 from $1", vec![vec![number(1)]]),
        (
            "select 1 a ->> select 2 b ->> select (select * from $1), (select * from $2)",
            vec![vec![number(2), number(1)]],
        ),
        (
            "select 1 a ->> select p.a, q.a from $1 p, $1 q",
            vec![vec![number(1), number(1)]],
        ),
        (
            "select 1 a ->> with c as (select * from $1) select * from c",
            vec![vec![number(1)]],
        ),
        (
            "select 1 a -- c ->> x\n->> select '->>' s, a from $1;",
            vec![vec![Value::text("->>"), number(1)]],
        ),
        (
            "insert into t values (1), (2) ->> select * from $1",
            vec![vec![number(2)]],
        ),
        (
            "select x from t ->> delete from t where x in (select x from $1 where x = 1) ->> select * from $1",
            vec![vec![number(1)]],
        ),
        (
            "show tables in schema d.public ->> select \"name\" from $1",
            vec![vec![Value::text("T")]],
        ),
        (
            "select 7 a ->> update t set x = s.a from $1 s ->> select x from t",
            vec![vec![number(7)]],
        ),
        (
            "select 7 a ->> delete from t using $1 s where t.x = s.a ->> select count(*) from t",
            vec![vec![number(0)]],
        ),
        ("select 1 a ->> select * from ($1)", vec![vec![number(1)]]),
        (
            "select 1 a ->> select x.a from $1 x join $1 y on x.a = y.a, $1 z",
            vec![vec![number(1)]],
        ),
        (
            "with q as procedure() returns int language sql as $$ begin return 4; end $$ call q() ->> select * from $1",
            vec![vec![number(4)]],
        ),
        (
            "select 1 task ->> create or replace table c2 as select task from $1 ->> select * from c2",
            vec![vec![number(1)]],
        ),
        (
            "select 1 a ->> create task tk as select 1 ->> select 2 ->> select count(*) from c2",
            vec![vec![Value::text("Task TK successfully created.")]],
        ),
        // What a task runs is all of the text, also when it is changed.
        (
            "alter task tk modify as select 2 ->> select 3",
            vec![vec![Value::text("Statement executed successfully.")]],
        ),
        (
            "begin ->> insert into t values (9) ->> rollback ->> select count(*) from t",
            vec![vec![number(0)]],
        ),
        (
            "select 5 a ->> create table c as select * from $1 ->> select a from c",
            vec![vec![number(5)]],
        ),
    ] {
        let found = run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(found, rows, "{sql}");
    }
}

#[test]
fn a_failing_link_ends_the_chain() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| {
        let done = svc.execute(&token, sql);
        done.map(|out| out.rows).map_err(|e| e.error)
    };
    run("create database d").unwrap();
    run("create table t (x int)").unwrap();

    // The error is the failing statement's, with the place it begins at.
    for (sql, code, start) in [
        (
            "select * from nope ->> select 1",
            "002003",
            "on line 1 at position 0 : SQL compilation error:",
        ),
        (
            "select 1 a ->>\n  /* c */\n  select * from nope",
            "002003",
            "on line 3 at position 2 : SQL compilation error:",
        ),
        (
            "select 1 a ->> select * from $2",
            "000709",
            "on line 1 at position 15 : Statement null not found",
        ),
    ] {
        let error = run(sql).unwrap_err();
        assert_eq!(error.code, code, "{sql}: {error}");
        let start = format!("Uncaught exception of type 'STATEMENT_ERROR' {start}");
        assert!(error.message.starts_with(&start), "{sql}: {error}");
    }

    // What ran before the failure stays; wrong syntax runs nothing.
    run("insert into t values (1) ->> select * from nope").unwrap_err();
    let error = run("insert into t values (2) ->> selec 1").unwrap_err();
    assert_eq!(error.code, "001003", "{error}");
    run("select 1 ->> select 2 ->>").unwrap_err();
    assert_eq!(run("select x from t").unwrap(), vec![vec![number(1)]]);

    // Each is a statement of its own, the last with the request's id.
    let last = svc.execute(&token, "select 1 a ->> select 2 b").unwrap();
    let ids = run("select last_query_id(), last_query_id(-2)").unwrap();
    assert_eq!(ids[0][0], Value::text(&last.query_id));
    assert_eq!(
        run(&format!("select * from table(result_scan('{}'))", {
            let Value::Text(first) = &ids[0][1] else {
                panic!("no id")
            };
            first
        }))
        .unwrap(),
        vec![vec![number(1)]]
    );
}

#[test]
fn a_deep_link_does_not_overflow() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let sql = format!("select 1 ->> select 1{}", " union all select 1".repeat(500));
    assert_eq!(svc.execute(&token, &sql).unwrap().rows.len(), 501);
}
