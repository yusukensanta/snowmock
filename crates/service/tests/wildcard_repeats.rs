//! A `*` beside a column it already gives (#249), as recorded on Snowflake
//! 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_repeated_name_from_a_wildcard() {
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
    for (sql, expected) in [
        (
            "select *, a from (select 1 a) x, (select 2 b) y",
            "A=1 B=2 A=1",
        ),
        (
            "select *, b from (select 1 a) x join (select 2 b) y on true",
            "A=1 B=2 B=2",
        ),
        ("select *, a from (select * from (select 1 a))", "A=1 A=1"),
        (
            "with c as (select * from (select 1 a)) select *, a from c",
            "A=1 A=1",
        ),
        (
            "select *, a from (select *, 2 b from (select 1 a))",
            "A=1 B=2 A=1",
        ),
        (
            "with c as (select 1 a), d as (select 2 b) select *, b from c, d",
            "A=1 B=2 B=2",
        ),
        // As before: no name beside the wildcard.
        ("select * from (select 1 a) x, (select 2 a) y", "A=1 A=2"),
    ] {
        let got = match svc.execute(&token, sql) {
            Ok(out) => out
                .columns
                .iter()
                .zip(&out.rows[0])
                .map(|(c, v)| match v {
                    Value::Number { unscaled, .. } => format!("{}={unscaled}", c.name),
                    other => format!("{}={other:?}", c.name),
                })
                .collect::<Vec<_>>()
                .join(" "),
            Err(e) => format!("{} {}", e.error.code, e.error.message),
        };
        if got != expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    // Doubling `*`s are refused and not listed out.
    let mut sql = "select 1 a".to_string();
    for _ in 0..40 {
        sql = format!("select *, * from ({sql})");
    }
    assert!(svc.execute(&token, &sql).is_err());
    assert!(wrong.is_empty(), "{wrong}");
}
