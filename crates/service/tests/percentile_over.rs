//! `PERCENTILE_CONT` over a partition (#621), as recorded on Snowflake
//! 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn over_a_partition() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let t = "from values (1,1),(1,2),(1,4),(2,10),(2,null),(3,null) t(g, v)";
    let mut wrong = String::new();
    for (call, expected) in [
        (
            "percentile_cont(0.5) within group (order by v) over (partition by g)",
            "2000 2000 2000 10000 10000 -",
        ),
        (
            "percentile_cont(0.25) within group (order by v desc) over (partition by g)",
            "3000 3000 3000 10000 10000 -",
        ),
        (
            "percentile_cont((0.25)) within group (order by v desc) over (partition by g)",
            "3000 3000 3000 10000 10000 -",
        ),
        (
            "percentile_cont(0.5) within group (order by v) over ()",
            "3000 3000 3000 3000 3000 3000",
        ),
        (
            "percentile_cont(0.5) within group (order by v) over (order by v)",
            "ERR 002303",
        ),
        (
            "percentile_cont(1.5) within group (order by v) over ()",
            "ERR 100050",
        ),
        (
            "percentile_cont(1.5) within group (order by v desc) over ()",
            "ERR 100050",
        ),
    ] {
        let sql = format!("select {call} {t} order by g, v");
        let got = match svc.execute(&token, &sql) {
            Ok(out) => {
                let cell = |row: &Vec<Value>| match &row[0] {
                    Value::Number { unscaled, .. } => unscaled.to_string(),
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
