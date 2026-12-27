//! `SELECT DISTINCT` sorted by an expression of what it selects (#304), as
//! recorded on Snowflake 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn order_by_what_is_selected() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let t = "from values (3),(1),(3) t(n)";
    let mut wrong = String::new();
    for (sql, expected) in [
        (format!("select distinct n+1 {t} order by n+1"), "2 4"),
        (
            format!("select distinct n+1 {t} order by t.n+1 desc"),
            "4 2",
        ),
        (
            format!("select distinct n+1 as x {t} order by (n+1)"),
            "2 4",
        ),
        (
            format!("select distinct n+1 {t} order by (n+1) * -1"),
            "4 2",
        ),
        (
            format!("select distinct abs(n) {t} order by 1, abs(n) + abs(n)"),
            "1 3",
        ),
        (
            format!("select distinct n::varchar {t} order by N::VARCHAR desc"),
            "3 1",
        ),
        (
            format!("select distinct count(*) {t} group by n order by count(*)"),
            "1 2",
        ),
        (format!("select distinct n {t} order by n+1"), "1 3"),
        // Parentheses that change the value make another expression.
        (
            "select distinct (a+b)*c, a, b, c from values (1,0,10),(0,2,1) t(a,b,c) \
             order by a+b*c"
                .into(),
            "10 2",
        ),
        (
            format!("select distinct (n+1)*2 {t} order by n+1*2"),
            "ERR 002024",
        ),
        // A position is no expression, also beside a constant in parentheses.
        (format!("select distinct n, (1) {t} order by 1 desc"), "3 1"),
        (format!("select distinct n+1 {t} order by n"), "ERR 002024"),
        (
            format!("select distinct n+1 {t} order by 1+n"),
            "ERR 002024",
        ),
        (
            format!("select distinct n+1 {t} order by abs(n)"),
            "ERR 002024",
        ),
    ] {
        let got = match svc.execute(&token, &sql) {
            Ok(out) => {
                let cell = |row: &Vec<Value>| match &row[0] {
                    Value::Number { unscaled, .. } => unscaled.to_string(),
                    Value::Text(text) => text.clone(),
                    _ => "-".into(),
                };
                out.rows.iter().map(cell).collect::<Vec<_>>().join(" ")
            }
            Err(e) => format!("ERR {}", e.error.code),
        };
        if got != expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
