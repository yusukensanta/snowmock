//! A `G` before every digit of a number format is a blank until a digit stands
//! before it (#1716). Recorded on Snowflake 2027-01-01 and 2027-01-02.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_leading_g() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let text = |sql: &str| match svc.execute(&token, sql) {
        Ok(out) => match &out.rows[0][0] {
            Value::Text(text) => text.clone(),
            Value::Null => "NULL".to_string(),
            other => panic!("{sql}: {other:?}"),
        },
        Err(e) => e.error.code.clone(),
    };
    for (call, recorded) in [
        ("to_char(3, 'G999D9')", "    3. "),
        ("to_char(12, 'G0999')", "  0012"),
        ("to_char(1234, 'G999')", "  ###"),
        ("to_char(3, '$G999')", "    $3"),
        ("to_char(3, 'FMG999D9')", "3."),
        ("to_char(-3.25, 'g999d99')", "   -3.25"),
        ("to_char(1234, 'G9G999')", "  1,234"),
        ("try_to_number('12.5', 'G999D9', 10, 2)::varchar", "12.50"),
        ("try_to_number(',12.5', 'G999D9', 10, 2)::varchar", "NULL"),
        // Not understood yet.
        ("to_char(3, ',999')", "SNOWMOCK-0001"),
        ("to_char(3, 'GG999')", "SNOWMOCK-0001"),
    ] {
        assert_eq!(text(&format!("select {call}")), recorded, "{call}");
    }
}
