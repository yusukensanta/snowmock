//! The status of `CREATE STAGE` (#1367), recorded on a real account on 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn create_stage_says_stage_area() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("stages".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    for (sql, status) in [
        ("create stage s", "Stage area S successfully created."),
        (
            "create stage if not exists s",
            "S already exists, statement succeeded.",
        ),
        (
            "create or replace temporary stage \"low s\"",
            "Stage area low s successfully created.",
        ),
        ("drop stage s", "S successfully dropped."),
    ] {
        let out = svc.execute(&token, sql).unwrap();
        assert_eq!(out.rows[0][0], Value::text(status), "{sql}");
    }
}
