//! A `CONNECT BY` condition that is, as a whole, no comparison with the row
//! before is `001108` (#1269). Recorded on Snowflake 2026-12-31.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create table h (id int, mgr int, name varchar)",
        "insert into h values (1, null, 'a'), (2, 1, 'b'), (3, 1, 'c'), (4, 2, 'd')",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

fn walk(condition: &str) -> String {
    format!("select id from h start with id = 1 connect by {condition}")
}

#[test]
fn a_condition_that_connects_nothing() {
    let (svc, token) = session();
    for condition in [
        "not (prior id <> mgr)",
        "not (not (prior id = mgr))",
        "not prior id <> mgr",
        "((not (prior id <> mgr)))",
        "(prior id = mgr) is not null",
        "prior id is null",
        "prior id is not null",
        "case when prior id = mgr then true else false end",
        "iff(prior id = mgr, true, false)",
        "prior id between mgr and mgr",
        "mgr between prior id and prior id",
        "prior id not between 9 and 10",
        "equal_null(prior id, mgr)",
        "nvl(prior id = mgr, false)",
        "boolor(prior id = mgr, false)",
    ] {
        let sql = walk(condition);
        let code = svc.execute(&token, &sql).map_err(|e| e.error.code.clone());
        assert_eq!(code.err().as_deref(), Some("001108"), "{sql}");
    }
}

#[test]
fn what_runs_on_snowflake_still_runs() {
    let (svc, token) = session();
    for condition in [
        "not (prior id <> mgr) and prior id = mgr",
        "prior id = mgr and not (prior id = 2)",
        "prior id in (mgr)",
        "coalesce(prior id, 0) = mgr",
        "(case when prior id = mgr then 1 else 0 end) = 1",
        "(prior id = mgr) = true",
    ] {
        let sql = walk(condition);
        let out = svc.execute(&token, &sql).map(|out| out.rows.len());
        assert!(out.is_ok(), "{sql}: {:?}", out.map_err(|e| e.error));
    }
}

/// As on Snowflake, no view of one is made.
#[test]
fn a_view_of_one_is_refused() {
    let (svc, token) = session();
    let sql = format!("create view v as {}", walk("prior id is null"));
    let made = svc.execute(&token, &sql).map_err(|e| e.error.code.clone());
    assert_eq!(made.err().as_deref(), Some("001108"));
}
