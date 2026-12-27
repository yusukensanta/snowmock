//! `SET` from a query without rows (issue #245), as recorded on Snowflake,
//! 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn no_rows_make_every_variable_null() {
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
    run("set p = 1");
    run("set (p, q) = (select 1, 'x' where false)");
    let out = run("select $p, $q");
    assert_eq!(out.rows, [[Value::Null, Value::Null]]);
}
