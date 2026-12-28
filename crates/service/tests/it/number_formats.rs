//! `TO_NUMBER` and `TO_DOUBLE` with a format: every call of
//! `recorded/number_formats.lst` runs again here and has to give the value or
//! the error code that Snowflake gave (recorded 2026-12-26). A call that
//! snowmock refuses as unsupported has `snowmock: ERR SNOWMOCK-0001` on the
//! next line.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn as_recorded() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let mut wrong = String::new();
    let mut lines = include_str!("../recorded/number_formats.lst")
        .lines()
        .peekable();
    while let Some(line) = lines.next() {
        let (call, recorded) = line.split_once(" => ").unwrap();
        let differs = lines.next_if(|l| l.starts_with("snowmock: "));
        let expected = differs.map_or(recorded, |l| &l["snowmock: ".len()..]);
        let got = match svc.execute(&token, &format!("select ({call})::varchar")) {
            Ok(out) => match &out.rows[0][0] {
                Value::Text(text) => text.clone(),
                Value::Null => "-".into(),
                other => panic!("{call}: {other:?}"),
            },
            Err(e) => format!("ERR {}", e.error.code.trim_start_matches('0')),
        };
        if got != expected {
            writeln!(wrong, "{line}\nsnowmock: {got}").unwrap();
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
