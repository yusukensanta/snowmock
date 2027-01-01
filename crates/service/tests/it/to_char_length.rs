//! `TO_CHAR` with a format gives a `VARCHAR` of the greatest length, as without
//! one (#1716). Recorded on Snowflake 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn the_text_has_the_greatest_length() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for call in [
        "to_char(12.5, '999')",
        "to_varchar(1e0, '999.9')",
        "to_char(7, 'TM9')",
        "to_char('2024-01-01'::date, 'YYYY')",
        "to_char('2024-01-01 10:00:00'::timestamp_ntz, 'HH24')",
        "to_char('10:00'::time, 'HH24')",
        // Without a format, as before.
        "to_char(12.5)",
    ] {
        let out = svc.execute(&token, &format!("select {call}"));
        let ty = out
            .unwrap_or_else(|e| panic!("{call}: {}", e.error))
            .columns[0]
            .ty;
        let recorded = SfType::Varchar {
            length: 134_217_728,
        };
        assert_eq!(ty, recorded, "{call}");
    }
}
