//! A `VARIANT` read as text has the greatest length, as on Snowflake (recorded
//! 2027-01-01, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_variant_read_as_text_has_the_greatest_length() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;

    let row = svc
        .execute(
            &token,
            "select system$typeof(s || v), system$typeof(coalesce(s, v)), \
             system$typeof(upper(v)), system$typeof(left(v, 2)), \
             system$typeof(s || s), system$typeof(v::varchar(10)) \
             from (select 'a'::varchar(20) s, to_variant('q') v)",
        )
        .unwrap()
        .rows
        .remove(0);
    let text = |t: &str| Value::Text(t.into());
    let greatest = text("VARCHAR(134217728)[LOB]");
    assert_eq!(
        row,
        [
            greatest.clone(),
            greatest.clone(),
            greatest.clone(),
            greatest,
            // What stays: two strings, and a length that was written.
            text("VARCHAR(40)[LOB]"),
            text("VARCHAR(10)[LOB]"),
        ]
    );
}
