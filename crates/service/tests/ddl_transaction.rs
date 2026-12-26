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
