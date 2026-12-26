//! The time to plan a long chain of arithmetic (issue #868).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// 300 terms took half a minute when every pass that asked for a type had the
/// engine write the names of all calls below. They take some seconds in a test
/// build now; the bound is generous for a slow or busy machine.
#[test]
fn a_sum_of_hundreds_of_terms_is_planned_in_seconds() {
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
    let sql = format!("select {}", ["1"; 300].join(" + "));
    // The test measures the time itself, which no clock of the server's can.
    #[allow(clippy::disallowed_methods)]
    let started = std::time::Instant::now();
    let out = svc
        .execute(&token, &sql)
        .unwrap_or_else(|e| panic!("{}", e.error));
    assert_eq!(out.rows.len(), 1);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(25), "{took:?}");
}
