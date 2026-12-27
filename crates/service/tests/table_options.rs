//! `CHANGE_TRACKING` and `ENABLE_SCHEMA_EVOLUTION` as `SHOW TABLES` has them
//! (issue #625), as recorded on Snowflake, 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn show_tables_has_the_flags_of_a_table() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t1 (a int) change_tracking = true enable_schema_evolution = true",
        "create table t2 (a int) change_tracking = false",
        "create table t3 (a int)",
        "create stream s3 on table t3",
        "create table t5 like t1",
        "create table t6 clone t1",
        "create table t7 clone t1 change_tracking = false",
        "create table u (a int)",
        "create view w as select * from u",
        "create view x as select * from w",
        "create stream s on view x",
        "create schema c clone public",
    ] {
        run(sql);
    }
    let flags = |sql: &str| {
        let out = run(sql);
        let at = |name: &str| out.columns.iter().position(|c| c.name == name).unwrap();
        let cell = |row: &[Value], name: &str| match &row[at(name)] {
            Value::Text(text) => text.clone(),
            other => format!("{other:?}"),
        };
        out.rows
            .iter()
            .map(|row| {
                ["name", "change_tracking", "enable_schema_evolution"]
                    .map(|name| cell(row, name))
                    .join(" ")
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        flags("show tables in schema d.public"),
        [
            "T1 ON Y", "T2 OFF N", "T3 ON N", "T5 OFF N", "T6 ON N", "T7 OFF N", "U ON N"
        ]
    );
    assert_eq!(flags("show tables in schema d.c")[0], "T1 ON N");
}
