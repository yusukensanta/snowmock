//! Forms of a hierarchy that Snowflake refuses and that ran here (#1269,
//! recorded 2026-12-31).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn answer(sql: &str) -> String {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("views".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for setup in [
        "create database d",
        "create table h (id int, parent int, name varchar)",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    match svc.execute(&token, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => e.error.code,
    }
}

const BY: &str = "start with id = 1 connect by parent = prior id";

#[test]
fn a_view_fails_as_its_query_does() {
    for (code, sql) in [
        (
            "001003",
            "create view v as select id from h start with id = 1 connect by nocycle parent = prior id"
                .to_string(),
        ),
        (
            "001003",
            format!("create view v as select id from h {BY} group by id"),
        ),
        (
            "002139",
            format!("create view v as select max(sys_connect_by_path(name, '/')) c from h {BY}"),
        ),
    ] {
        assert_eq!(answer(&sql), code, "{sql}");
    }
}

#[test]
fn connect_by_root_takes_no_star() {
    for sql in [
        "select connect_by_root * from h".to_string(),
        "select id, connect_by_root * from h".to_string(),
        format!("select connect_by_root * from h {BY}"),
        format!("select connect_by_root h.* from h {BY}"),
    ] {
        assert_eq!(answer(&sql), "001003", "{sql}");
    }
}

#[test]
fn what_runs_on_snowflake_still_runs() {
    for sql in [
        format!("create view v as select id, sys_connect_by_path(name, '/') p from h {BY}"),
        format!("create view v as select max(level) l from (select level from h {BY})"),
        "select connect_by_root id from h".to_string(),
        "select 'connect_by_root *' as \"connect_by_root\" from h".to_string(),
        format!("select connect_by_root id r from h {BY}"),
    ] {
        assert_eq!(answer(&sql), "ok", "{sql}");
    }
}
