//! `COMMENT ON` and `ALTER TABLE | VIEW` where they differed from Snowflake
//! (issue #565), as recorded 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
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
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t (id int, name string comment 'of t')",
        "create view v as select id, name from t",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

fn run(svc: &Service, token: &str, sql: &str) {
    svc.execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
}

fn fails(svc: &Service, token: &str, sql: &str) -> (String, String, String) {
    let error = svc.execute(token, sql).map(|_| ()).unwrap_err().error;
    (error.code, error.sqlstate, error.message)
}

/// `<column>:<comment>` of `DESCRIBE`.
fn comments(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    let out = svc.execute(token, sql).unwrap();
    let at = out
        .columns
        .iter()
        .position(|c| c.name == "comment")
        .unwrap();
    out.rows
        .iter()
        .map(|row| match (&row[0], &row[at]) {
            (Value::Text(name), Value::Text(comment)) => format!("{name}:{comment}"),
            (Value::Text(name), _) => format!("{name}:-"),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn a_missing_database_is_named() {
    let (svc, token) = session();
    for sql in [
        "alter table nodb.s.t set comment = 'x'",
        "alter table if exists nodb.s.t set comment = 'x'",
        "alter view if exists nodb.s.v set comment = 'x'",
        "comment on table nodb.s.t is 'x'",
        "comment if exists on view nodb.s.v is 'x'",
        "comment on column nodb.s.t.c is 'x'",
        "alter view nodb.s.v alter column c comment 'x'",
    ] {
        let (code, state, message) = fails(&svc, &token, sql);
        assert_eq!(
            (code.as_str(), state.as_str()),
            ("002003", "02000"),
            "{sql}"
        );
        assert!(
            message.contains("Database 'NODB' does not exist"),
            "{sql}: {message}"
        );
    }
}

#[test]
fn if_exists_and_secure_do_not_go_together() {
    let (svc, token) = session();
    for sql in [
        "alter view if exists v set secure",
        "alter view if exists nope unset secure",
    ] {
        let (code, state, message) = fails(&svc, &token, sql);
        assert_eq!(
            (code.as_str(), state.as_str()),
            ("000002", "0A000"),
            "{sql}"
        );
        assert_eq!(
            message,
            "Unsupported feature 'IF EXISTS in ALTER VIEW SET/UNSET SECURE'."
        );
    }
    run(&svc, &token, "alter view v set secure");
}

#[test]
fn alter_view_comments_its_columns() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "alter view v alter column id comment 'of id', name comment 'n'",
    );
    assert_eq!(
        comments(&svc, &token, "describe view v"),
        ["ID:of id", "NAME:n"]
    );
    run(&svc, &token, "alter view v modify id unset comment");
    assert_eq!(
        comments(&svc, &token, "describe view v"),
        ["ID:-", "NAME:n"]
    );
    // It changes a table too.
    run(&svc, &token, "alter view t alter column id comment 'x'");
    assert_eq!(
        comments(&svc, &token, "describe table t"),
        ["ID:x", "NAME:of t"]
    );
    let (code, state, message) = fails(&svc, &token, "alter view v alter column nope comment 'x'");
    assert_eq!((code.as_str(), state.as_str()), ("000904", "42000"));
    assert!(message.ends_with("invalid identifier 'NOPE'"), "{message}");
    run(
        &svc,
        &token,
        "alter view if exists nope alter column id comment 'x'",
    );
}

#[test]
fn alter_table_renames_a_view() {
    let (svc, token) = session();
    let (code, state, _) = fails(&svc, &token, "alter table v rename to t");
    assert_eq!((code.as_str(), state.as_str()), ("002002", "42710"));
    run(&svc, &token, "alter table v rename to w");
    run(&svc, &token, "select id from w");
    run(&svc, &token, "alter table if exists w rename to v");
    run(&svc, &token, "select id from v");
}

#[test]
fn a_temporary_table_hides_neither_the_view_nor_its_name() {
    let (svc, token) = session();
    run(&svc, &token, "create temporary table v (id int)");
    run(
        &svc,
        &token,
        "alter view v alter column id comment 'of the view'",
    );
    assert_eq!(comments(&svc, &token, "describe table v"), ["ID:-"]);
    run(&svc, &token, "drop table v");
    assert_eq!(
        comments(&svc, &token, "describe view v"),
        ["ID:of the view", "NAME:-"]
    );
    run(&svc, &token, "create temporary table w (id int)");
    run(&svc, &token, "alter view v rename to w");
}
