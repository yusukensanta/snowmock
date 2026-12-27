//! A `TEMPORARY` view belongs to its session (#941).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn login(svc: &Service) -> String {
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    svc.execute(&token, "use schema d.public").ok();
    token
}

fn service() -> Service {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    Service::new(Arc::new(clock))
}

/// The first column of the rows, or the error's code.
fn texts(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    match svc.execute(token, sql) {
        Ok(out) => out
            .rows
            .iter()
            .map(|row| match &row[0] {
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            })
            .collect(),
        Err(e) => vec![e.error.code],
    }
}

#[test]
fn another_session_does_not_see_it_and_it_goes_with_its_session() {
    let svc = service();
    let setup = login(&svc);
    texts(&svc, &setup, "create database d");
    texts(&svc, &setup, "create view d.public.v as select 'perm' x");
    let (a, b) = (login(&svc), login(&svc));
    texts(
        &svc,
        &a,
        "create or replace temporary view v as select 'a' x",
    );
    texts(&svc, &a, "create temporary view only_a as select 'a' x");
    assert_eq!(texts(&svc, &a, "select * from v"), ["a"]);
    assert_eq!(texts(&svc, &b, "select * from v"), ["perm"]);
    assert_eq!(texts(&svc, &b, "select * from only_a"), ["002003"]);
    let listed = "select table_name from d.information_schema.tables \
                  where table_schema = 'PUBLIC' order by 1";
    assert_eq!(texts(&svc, &b, listed), ["V"]);
    assert_eq!(texts(&svc, &a, listed), ["ONLY_A", "V", "V"]);
    // Each session has its own.
    texts(&svc, &b, "create temporary view only_a as select 'b' x");
    assert_eq!(texts(&svc, &b, "select * from only_a"), ["b"]);
    svc.close(&a).unwrap();
    assert_eq!(texts(&svc, &b, "select * from v"), ["perm"]);
    assert_eq!(texts(&svc, &b, "select * from only_a"), ["b"]);
}

#[test]
fn show_lists_the_temporary_view_alone_under_its_name() {
    let svc = service();
    let token = login(&svc);
    for sql in [
        "create database d",
        "create table t (a int)",
        "create view v as select 1 x",
        "create temporary view t as select 1 y",
        "create temporary view v as select 2 x",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let kinds = |sql: &str| -> Vec<String> {
        let out = svc.execute(&token, sql).unwrap();
        let at = |name: &str| out.columns.iter().position(|c| c.name == name).unwrap();
        let (name, kind) = (at("name"), at("kind"));
        out.rows
            .iter()
            .map(|row| match (&row[name], &row[kind]) {
                (Value::Text(n), Value::Text(k)) => format!("{n} {k}"),
                other => format!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(
        kinds("show objects in schema d.public"),
        ["T TEMP VIEW", "V TEMP VIEW"]
    );
    assert_eq!(kinds("show tables in schema d.public"), ["T TABLE"]);
    assert_eq!(
        svc.execute(&token, "show views in schema d.public")
            .unwrap()
            .rows
            .len(),
        2
    );
}

#[test]
fn a_clone_leaves_temporary_views_out() {
    let svc = service();
    let token = login(&svc);
    for sql in [
        "create database d",
        "create view v as select 'perm' x",
        "create temporary view v as select 'temp' x",
        "create temporary view only_temp as select 1 x",
        "create schema d.copy clone d.public",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    assert_eq!(texts(&svc, &token, "select * from d.copy.v"), ["perm"]);
    assert_eq!(
        texts(&svc, &token, "select * from d.copy.only_temp"),
        ["002003"]
    );
}

fn run(svc: &Service, token: &str, statements: &[&str]) {
    for sql in statements {
        if let Err(e) = svc.execute(token, sql) {
            panic!("{sql}: {}", e.error);
        }
    }
}

/// Recorded 2026-12-27: `CREATE TEMPORARY VIEW` commits, also over a view of
/// its name.
#[test]
fn creating_one_over_a_view_of_its_name_commits() {
    let svc = service();
    let token = login(&svc);
    run(
        &svc,
        &token,
        &[
            "create database d",
            "create table base (a int)",
            "create view pv as select 'perm' x",
            "begin",
            "insert into base values (1)",
            "create temporary view pv as select 'temp' x",
            "rollback",
            "create temporary view only_temp as select 1 x",
            "begin",
            "insert into base values (2)",
            "create view only_temp as select 2 y",
            "rollback",
        ],
    );
    let count = "select count(*)::string from base";
    assert_eq!(texts(&svc, &token, count), ["2"]);
}

#[test]
fn the_grants_of_a_hidden_table_are_its_own() {
    let svc = service();
    let token = login(&svc);
    run(
        &svc,
        &token,
        &[
            "create database d",
            "create role r",
            "create table g (a int)",
            "grant select on table g to role r",
            "create temporary view g as select 1 x",
            "create or replace table g (a int) copy grants",
            "grant ownership on all tables in schema d.public to role r copy current grants",
            "drop view g",
        ],
    );
    let grants = svc.execute(&token, "show grants on table g").unwrap();
    let at = |name: &str| grants.columns.iter().position(|c| c.name == name).unwrap();
    let mut privileges: Vec<String> = grants
        .rows
        .iter()
        .filter(|row| row[at("grantee_name")] == Value::Text("R".into()))
        .map(|row| format!("{:?}", row[at("privilege")]))
        .collect();
    privileges.sort();
    assert_eq!(privileges, [r#"Text("OWNERSHIP")"#, r#"Text("SELECT")"#]);
}

/// Recorded 2026-12-27: the text of a schema has both, the temporary one
/// first, so running it leaves the permanent one.
#[test]
fn get_ddl_of_a_schema_keeps_the_view_that_is_hidden() {
    let svc = service();
    let token = login(&svc);
    run(
        &svc,
        &token,
        &[
            "create database d",
            "create view hv as select 'perm' x",
            "create temporary view hv as select 'temp' x",
        ],
    );
    let text = texts(&svc, &token, "select get_ddl('schema', 'd.public')").join("");
    let at = |part: &str| text.find(part).unwrap_or_else(|| panic!("{text}"));
    assert!(at("'temp'") < at("'perm'"), "{text}");
}
