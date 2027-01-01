//! A date, a time or a binary value from or to a type that Snowflake has no cast
//! to is `001007` (#1716). Recorded on Snowflake 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_cast_that_does_not_exist_fails() {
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
        "create table t (i int, f float, bo boolean, bi binary(8), d date, tm time, s varchar)",
        "insert into t select 3, 0.5, true, to_binary('4865', 'HEX'), '2024-01-01', '10:00', \
         '2024-01-01'",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    let answer = |call: &str| match svc.execute(&token, &format!("select {call} from t")) {
        Ok(_) => "ok".to_string(),
        Err(e) => e.error.code.clone(),
    };
    for (call, recorded) in [
        ("cast(i as date)", "001007"),
        ("i::time(0)", "001007"),
        ("cast(1704067200 as date)", "001007"),
        ("cast(1704067200 as binary)", "001007"),
        ("cast(f as binary)", "001007"),
        ("cast(bo as date)", "001007"),
        ("cast(bo as timestamp)", "001007"),
        ("cast(bo as timestamp_ltz)", "001007"),
        ("cast(tm as timestamp_ltz)", "001007"),
        ("cast(bi as timestamp_tz)", "001007"),
        ("cast(null::int as date)", "001007"),
        ("cast(d as timestamp_ltz)", "ok"),
        ("cast(i as timestamp_ltz)", "ok"),
        ("cast(s as timestamp_tz)", "ok"),
        ("cast(d as int)", "001007"),
        ("cast(d as boolean)", "001007"),
        ("cast(tm as date)", "001007"),
        ("cast(bi as number)", "001007"),
        // These are casts.
        ("cast(s as date)", "ok"),
        ("cast(d as date)", "ok"),
        ("cast(d as timestamp)", "ok"),
        ("cast(d as varchar)", "ok"),
        ("cast(tm as time(3))", "ok"),
        ("cast(bi as binary)", "ok"),
        ("cast(i as timestamp)", "ok"),
        ("cast(i as boolean)", "ok"),
        ("cast(bo as int)", "ok"),
        // The engine's own casts stay.
        ("not i", "ok"),
        ("i + 1", "ok"),
        ("d + 1", "ok"),
        ("datediff(day, d, '2024-02-01')", "ok"),
    ] {
        assert_eq!(answer(call), recorded, "{call}");
    }
}
