//! The length of a text that `LAG` or `LEAD` gives beside a written `NULL` default
//! (recorded 2027-01-02, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_written_null_default_makes_a_text_as_long_as_can_be() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let login = svc.login(
        &Credentials {
            account: Some("acme".into()),
            user: Some("tester".into()),
        },
        &RequestedContext::default(),
    );
    let token = login.unwrap().session_token;
    let from = "from (select 1 i, 'a'::varchar(20) s, 1::number(5,2) n)";
    let mut wrong = Vec::new();
    for (call, want) in [
        ("lead(s, 1, null)", "VARCHAR(134217728)"),
        ("lag(s, 1, null)", "VARCHAR(134217728)"),
        ("lag(s, 0, null)", "VARCHAR(134217728)"),
        ("lead(s, 1, (null))", "VARCHAR(134217728)"),
        ("lead(upper(s), 1, null)", "VARCHAR(134217728)"),
        ("lead(s)", "VARCHAR(20)"),
        ("lead(s, 1, 'x')", "VARCHAR(20)"),
        ("lead(s, 1, null::varchar(3))", "VARCHAR(20)"),
        ("lead(n, 1, null)", "NUMBER(5,2)"),
    ] {
        let sql = format!("select system$typeof({call} over (order by i)) {from}");
        let got = match &svc.execute(&token, &sql).unwrap().rows[0][0] {
            Value::Text(text) => text.clone(),
            other => format!("{other:?}"),
        };
        if got.split('[').next() != Some(want) {
            wrong.push(format!("{call}: {got}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
