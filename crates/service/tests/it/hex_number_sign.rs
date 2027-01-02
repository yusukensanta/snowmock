//! A format of hexadecimal digits alone takes no sign (#1716). Recorded on
//! Snowflake 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_signed_text_is_no_hexadecimal_number() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for text in ["-1F", "+1F", "- 1F", " +12", "-"] {
        for format in ["XX", "FMXX"] {
            let sql = format!("select to_number('{text}', '{format}')");
            let error = svc.execute(&token, &sql).map_err(|e| e.error.code.clone());
            assert_eq!(error.map(|_| ()), Err("100140".to_string()), "{sql}");
            let sql = format!("select try_to_number('{text}', '{format}', 12, 3)");
            let out = svc.execute(&token, &sql).map_err(|e| e.error).unwrap();
            assert_eq!(out.rows[0][0], Value::Null, "{sql}");
        }
    }
    // Without a sign it is read as before.
    let sql = "select to_number('1F', 'XX', 12, 3)::varchar";
    let out = svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    assert_eq!(out.rows[0][0], Value::Text("31.000".into()));
}
