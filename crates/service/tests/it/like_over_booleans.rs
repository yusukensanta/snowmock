//! `LIKE` reads a `BOOLEAN` as `'true'` or `'false'`, recorded on Snowflake
//! 2026-12-26 (#762).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_boolean_is_matched_as_text() {
    let start = Timestamp::from_micros(0);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(start)));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let from = "from (select column1::boolean b, column2 s \
                from values ('true', 't%'), ('false', '%se'), (null, '%')) t";
    // The values of the rows `true` and `false`.
    for (condition, first, second) in [
        ("b like 't%'", true, false),
        ("b not like 't%'", false, true),
        ("b ilike 'T%'", true, false),
        ("b like 'TRUE'", false, false),
        ("b like any ('t%', 'x')", true, false),
        ("b like all ('%e')", true, true),
        ("b rlike 't.*'", true, false),
        ("s like b", false, false),
        ("'true' like b", true, false),
        ("b like 'f\\\\%' escape '\\\\'", false, false),
    ] {
        let sql = format!("select {condition} {from}");
        let result = svc.execute(&token, &sql).map_err(|e| e.error);
        let rows = result.unwrap().rows;
        let got: Vec<Value> = rows.into_iter().flatten().collect();
        let wanted = [Value::Boolean(first), Value::Boolean(second), Value::Null];
        assert_eq!(got, wanted, "{condition}");
    }
}
