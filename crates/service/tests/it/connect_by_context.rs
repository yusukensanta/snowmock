//! The time and the user in a `CONNECT BY` condition, which have one value in a
//! statement (#1269, recorded 2026-12-31: they run there).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn they_run() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_767_225_600_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("context".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for setup in [
        "create database d",
        "create table h (id int, parent int)",
        "insert into h values (1, null), (2, 1), (3, 1), (4, 2)",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    for (condition, rows) in [
        (
            "current_timestamp > '2000-01-01' and current_date > '2000-01-01'",
            4,
        ),
        ("current_time is not null and localtime is not null", 4),
        (
            "localtimestamp > '2000-01-01' and current_timestamp(3) is not null",
            4,
        ),
        (
            "current_date() > '2000-01-01' and getdate() > '2000-01-01'",
            4,
        ),
        (
            "sysdate() > '2000-01-01' and systimestamp() > '2000-01-01'",
            4,
        ),
        ("current_user = 'CONTEXT' and current_user() <> 'zz'", 4),
        (
            "current_account() <> 'zz' or current_warehouse() <> 'zz'",
            4,
        ),
        ("current_date < '2000-01-01'", 1),
    ] {
        let sql = format!(
            "select id from h start with id = 1 connect by parent = prior id and {condition}"
        );
        let out = svc.execute(&token, &sql);
        let got = out.map(|o| o.rows.len()).map_err(|e| e.error.message);
        assert_eq!(got, Ok(rows), "{condition}");
    }
}

/// The engine drops what a time function is given, so it stays refused.
#[test]
fn a_time_function_takes_no_values() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("context".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for setup in ["create database d", "create table h (id int, parent int)"] {
        svc.execute(&token, setup).unwrap();
    }
    for condition in [
        "current_date('x') is not null",
        "sysdate(1) is not null",
        "getdate(id) is not null",
        "systimestamp(3) is not null",
        "current_timestamp(10) is not null",
        "localtime(3.5) is not null",
    ] {
        let sql = format!(
            "select id from h start with id = 1 connect by parent = prior id and {condition}"
        );
        let code = svc.execute(&token, &sql).err().map(|e| e.error.code);
        assert_eq!(code.as_deref(), Some("SNOWMOCK-0001"), "{condition}");
    }
}
