//! A table, a view and a dynamic, materialized or event table share their
//! names (issue #1089). Recorded on Snowflake, 2026-12-28.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Each kind: how one is made (after `create`, with `$` for its name) and how
/// Snowflake's message names it.
const KINDS: [(&str, &str, &str); 5] = [
    ("table", "table $ (a int)", "TABLE"),
    ("view", "view $ as select 1 a", "VIEW"),
    (
        "dynamic",
        "dynamic table $ target_lag = downstream warehouse = w as select a from base",
        "DYNAMIC_TABLE",
    ),
    (
        "materialized",
        "materialized view $ as select a from base",
        "MATERIALIZED_VIEW",
    ),
    ("event", "event table $", "EVENT_TABLE"),
];

struct Session(Service, String);

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let service = Service::new(Arc::new(clock));
        let user = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let token = service
            .login(&user, &RequestedContext::default())
            .unwrap()
            .session_token;
        let s = Self(service, token);
        for sql in [
            "create database d",
            "create schema d.s",
            "use schema d.s",
            "create table base (a int)",
        ] {
            s.run(sql);
        }
        s
    }

    fn run(&self, sql: &str) {
        self.0
            .execute(&self.1, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }

    fn fails(&self, sql: &str, code: &str, message: &str) {
        let error = match self.0.execute(&self.1, sql) {
            Ok(_) => panic!("{sql} succeeded"),
            Err(e) => e.error,
        };
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            (code, "42710"),
            "{sql}: {error}"
        );
        assert!(error.message.ends_with(message), "{sql}: {error}");
    }

    fn taken(&self, sql: &str, name: &str, kind: &str) {
        let message = format!("Object '{name}' already exists as {kind}");
        self.fails(sql, "001998", &message);
    }
}

#[test]
fn a_name_is_one_kinds() {
    for (first, make_first, shown) in KINDS {
        for (second, make_second, _) in KINDS {
            if first == second {
                continue;
            }
            let s = Session::new();
            s.run(&format!("create {}", make_first.replace('$', "x")));
            let second = make_second.replace('$', "x");
            s.taken(&format!("create {second}"), "X", shown);
            s.taken(&format!("create or replace {second}"), "X", shown);
            let (kind, rest) = second.split_once(" x").unwrap();
            s.taken(&format!("create {kind} if not exists x{rest}"), "X", shown);
        }
    }
}

#[test]
fn tables_made_from_others_are_refused_too() {
    let s = Session::new();
    s.run("create event table x");
    for sql in [
        "create table x as select 1 a",
        "create or replace table x like base",
        "create table if not exists x like base",
        "create or replace table x clone base",
        "create table if not exists x clone base",
    ] {
        s.taken(sql, "X", "EVENT_TABLE");
    }
}

#[test]
fn temporary_tables_and_views_share_no_name_with_them() {
    for (_, make, _) in &KINDS[2..] {
        for temporary in [
            "temporary table x (b int)",
            "temporary view x as select 1 b",
        ] {
            let s = Session::new();
            s.run(&format!("create {}", make.replace('$', "x")));
            s.run(&format!("create {temporary}"));
            let s = Session::new();
            s.run(&format!("create {temporary}"));
            s.run(&format!("create {}", make.replace('$', "x")));
        }
    }
}

#[test]
fn a_rename_or_undrop_onto_another_kind_fails() {
    let full = "Object 'D.S.X' already exists.";
    for (from, to) in [
        ("table", "dynamic"),
        ("table", "materialized"),
        ("view", "event"),
        ("dynamic", "table"),
        ("materialized", "table"),
        ("materialized", "view"),
        ("dynamic", "materialized"),
    ] {
        let s = Session::new();
        let kind = |k: &str| KINDS.iter().find(|x| x.0 == k).unwrap().1;
        s.run(&format!("create {}", kind(from).replace('$', "y")));
        s.run(&format!("create {}", kind(to).replace('$', "x")));
        let alter = match from {
            "table" => "table",
            "view" => "view",
            "dynamic" => "dynamic table",
            _ => "materialized view",
        };
        s.fails(&format!("alter {alter} y rename to x"), "002002", full);
    }
    for (dropped, other) in [("table", "event"), ("dynamic table", "table")] {
        let s = Session::new();
        let make = KINDS.iter().find(|x| dropped.starts_with(x.0)).unwrap().1;
        s.run(&format!("create {}", make.replace('$', "x")));
        s.run(&format!("drop {dropped} x"));
        let make = KINDS.iter().find(|x| x.0 == other).unwrap().1;
        s.run(&format!("create {}", make.replace('$', "x")));
        let message = "Object 'X' already exists.";
        s.fails(&format!("undrop {dropped} x"), "002002", message);
    }
}

/// Else the name of an event table could never be used again.
#[test]
fn drop_table_drops_event_and_dynamic_tables() {
    for (_, make, _) in [KINDS[2], KINDS[4]] {
        let s = Session::new();
        s.run(&format!("create {}", make.replace('$', "x")));
        s.run("drop table x");
        s.run("create table x (a int)");
    }
}

#[test]
fn dropping_one_with_drop_table_commits_like_any_ddl() {
    let s = Session::new();
    s.run("create event table x");
    s.run("begin");
    s.run("insert into base values (1)");
    s.run("drop table x");
    s.run("rollback");
    let rows = s.0.execute(&s.1, "select a from base").unwrap().rows;
    assert_eq!(rows.len(), 1);
}

#[test]
fn a_dropped_temporary_table_comes_back_beside_one_of_them() {
    let s = Session::new();
    s.run("create event table x");
    s.run("create temporary table x (a int)");
    s.run("drop table x");
    s.run("undrop table x");
}
