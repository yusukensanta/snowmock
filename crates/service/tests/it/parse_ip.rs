//! `PARSE_IP`, recorded on Snowflake 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let start = Timestamp::from_micros(0);
    let svc = Service::new(Arc::new(VirtualClock::starting_at(start)));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    (svc, token)
}

/// The text of `TO_JSON` of `call`, or the code and message of its error.
fn answer(svc: &Service, token: &str, call: &str) -> String {
    match svc.execute(token, &format!("select to_json({call})")) {
        Ok(result) => match result.rows.into_iter().flatten().next() {
            Some(Value::Text(text)) => text,
            Some(Value::Null) => "NULL".to_string(),
            other => format!("{other:?}"),
        },
        Err(e) => format!("{} {}", e.error.code, e.error.message),
    }
}

#[test]
fn as_recorded() {
    let (svc, token) = session();
    let mut wrong = Vec::new();
    for line in include_str!("../parse_ip.txt").lines() {
        let (call, expected) = line.split_once(" => ").unwrap();
        let got = answer(&svc, &token, call);
        if got != expected {
            wrong.push(format!("{call} => {got}\n  wanted {expected}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_column_of_addresses_and_a_path() {
    let (svc, token) = session();
    let sql = "select parse_ip(column1, 'inet'):ipv4::varchar \
               from values ('1.2.3.4'), (null), ('10.0.0.1/8') order by 1";
    let rows = svc.execute(&token, sql).map_err(|e| e.error).unwrap().rows;
    let got: Vec<Value> = rows.into_iter().flatten().collect();
    let text = |t: &str| Value::Text(t.to_string());
    assert_eq!(got, [text("167772161"), text("16909060"), Value::Null]);
}
