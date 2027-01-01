//! DDL that changes nothing leaves the open transaction open, as recorded on
//! Snowflake on 2026-12-26 (#712).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn only_ddl_that_does_something_commits() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("ddl".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t1 (id int)",
        "create table t2 (id int)",
        "create view v1 as select 1 a",
    ] {
        run(sql).unwrap();
    }
    // Whether the row that was inserted before `sql` is still there after a ROLLBACK.
    let commits = |sql: &str| {
        run("delete from t1").unwrap();
        run("begin").unwrap();
        run("insert into t1 values (1)").unwrap();
        let _ = run(sql);
        run("rollback").unwrap();
        run("select * from t1").unwrap().rows != Vec::<Vec<Value>>::new()
    };
    for sql in [
        "create table if not exists t2 as select * from t1",
        "create table if not exists t2 like t1",
        "create table if not exists t2 (a int)",
        "create table t2 (a int)",
        "create table t2 like t1",
        "create table v1 as select 1 a",
        "create table t3 like nope",
        "create table t3 as select nope from t1",
        "create table t3 as select * from nope",
        "create view if not exists v1 as select 2 a",
        "create schema if not exists d.s",
        "drop table nope",
        "alter table nope add column x int",
    ] {
        assert!(!commits(sql), "{sql}");
    }
    for sql in [
        "drop table if exists nope",
        "alter table t2 add column if not exists id int",
        "create table t3 as select 1 a",
        "create or replace table t2 (id int)",
    ] {
        assert!(commits(sql), "{sql}");
    }

    // A temporary table hides the permanent one of its name.
    run("create temporary table t2 (a int)").unwrap();
    for sql in [
        "create table if not exists t2 (a int)",
        "create temporary table if not exists t2 (a int)",
    ] {
        assert!(!commits(sql), "{sql}");
    }
    assert!(commits("drop table t2"), "the temporary table goes");
    assert!(!commits("create table if not exists t2 (a int)"));
}

/// A new name for an object in a schema leaves the open transaction as it is, also when
/// there is none to give it to (recorded 2027-01-01, #1635).
#[test]
fn a_rename_does_not_commit() {
    let start = Timestamp::from_micros(1_798_200_000_000_000);
    let clock = Arc::new(VirtualClock::starting_at(start));
    let svc = Service::new(clock.clone());
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("ddl".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    // A table is known by the time it was made.
    let run = |sql: &str| {
        clock.advance_micros(1);
        svc.execute(&token, sql)
    };
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table w (id int)",
        "create table t (id int)",
        "create table taken (id int)",
        "create view v as select 1 a",
        "create sequence q",
        "create file format f type = csv",
        "create stage st",
        "create function fn() returns int as '1'",
        "create procedure pr() returns int language sql as 'begin return 1; end'",
        "create tag g",
    ] {
        run(sql).unwrap();
    }
    let rows = |from: &str| {
        let sql = format!("select * from {from}");
        run(&sql).unwrap().rows.len()
    };
    for (sql, works) in [
        ("alter table t rename to t2", true),
        ("alter table if exists t2 rename to d.s.t3", true),
        ("alter view v rename to v2", true),
        ("alter table v2 rename to v3", true),
        ("alter sequence q rename to q2", true),
        ("alter file format f rename to f2", true),
        ("alter stage st rename to st2", true),
        ("alter function fn() rename to fn2", true),
        ("alter procedure pr() rename to pr2", true),
        ("alter tag g rename to g2", true),
        ("alter table if exists nope rename to nope2", true),
        ("alter table nope rename to nope2", false),
        ("alter table t3 rename to taken", false),
        ("alter view nope rename to nope2", false),
        ("alter sequence nope rename to nope2", false),
    ] {
        run("begin").unwrap();
        run("insert into w values (1)").unwrap();
        assert_eq!(run(sql).is_ok(), works, "{sql}");
        run("rollback").unwrap();
        assert_eq!(rows("w"), 0, "{sql}");
    }

    // The table that was written is renamed, and written again under its new name.
    run("begin").unwrap();
    run("insert into w values (1)").unwrap();
    run("alter table w rename to w2").unwrap();
    run("insert into w2 values (2)").unwrap();
    run("rollback").unwrap();
    assert_eq!(rows("w2"), 0);
    // Also to the name of a temporary table, which then hides it (recorded).
    for sql in [
        "create temporary table x (id int)",
        "create table w3 (id int)",
        "begin",
        "insert into w3 values (1)",
        "alter table w3 rename to x",
        "rollback",
        "drop table x",
    ] {
        run(sql).unwrap();
    }
    assert_eq!(rows("x"), 0, "the permanent one");
    // Anything else that alters a table commits as before.
    for sql in [
        "alter table w2 set comment = 'c'",
        "alter table w2 add column z int",
    ] {
        run("begin").unwrap();
        run("insert into w2 (id) values (1)").unwrap();
        run(sql).unwrap();
        run("rollback").unwrap();
    }
    assert_eq!(rows("w2"), 2);
}
