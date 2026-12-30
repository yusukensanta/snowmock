//! A written list can't name a column `"$1"` (#1335), as recorded on Snowflake
//! 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_place_is_no_name_in_a_written_list() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).map(|_| ()).map_err(|e| e.error);
    run("create database d").unwrap();
    run("create table t (x int, y text)").unwrap();
    for (sql, name) in [
        ("create table n (\"$1\" int)", "$1"),
        ("create table n (\"$01\" int)", "$01"),
        (
            "create temporary table n (a int, \"$2\" int, \"$3\" int)",
            "$2",
        ),
        ("create or alter table n (\"$1\" int)", "$1"),
        // Before anything is looked up.
        ("create table if not exists t (\"$1\" int)", "$1"),
        ("create table nowhere.n (\"$1\" int)", "$1"),
        ("alter table if exists nope add column \"$1\" int", "$1"),
        (
            "alter table t add column if not exists x int, \"$7\" int",
            "$7",
        ),
        ("create view v (\"$1\", b) as select 1", "$1"),
        (
            "create materialized view m (\"$1\") as select x from t",
            "$1",
        ),
        ("create table n (\"$1\") as select 1", "$1"),
        ("create table n (a, \"$2\" int) as select 1, 2", "$2"),
        // Also beside clauses that are kept or refused on their own.
        ("create table n (\"$1\" int) change_tracking = true", "$1"),
        ("create table n (\"$1\" int) cluster by (\"$1\")", "$1"),
        ("create or replace table n (\"$1\" int) copy grants", "$1"),
        (
            "create table n (\"$1\" int) data_retention_time_in_days = 1",
            "$1",
        ),
        (
            "create or replace view v (\"$1\") copy grants as select 1",
            "$1",
        ),
        (
            "create materialized view m (a, \"$2\") cluster by (a) as select x, y from t",
            "$2",
        ),
    ] {
        let error = run(sql).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("002044", "42601"),
            "{sql}: {error}"
        );
        assert_eq!(
            error.message,
            format!("SQL compilation error:\nUnsupported column name '{name}'"),
            "{sql}"
        );
    }
    // Other names with `$`, a renamed column, and one that a query names.
    for sql in [
        "create table a (\"$A\" int, \"$1a\" int, \"A$1\" int, \"$\" int)",
        "alter table t rename column y to \"$6\"",
        "create table q as select 1 as \"$1\"",
        "create view w as select 1 as \"$1\"",
        "create table l like q",
        "insert into q (\"$1\") values (2)",
        "select \"$1\" from w",
    ] {
        run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}
