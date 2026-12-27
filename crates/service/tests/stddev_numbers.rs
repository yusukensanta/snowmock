//! `STDDEV` of fixed-point numbers is the square root of their variance, which
//! is a rounded `NUMBER` (#1066), as recorded on Snowflake 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_root_of_the_rounded_variance() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let t = "from values (1),(2),(4) t(x)";
    let twice = "from values (1),(1),(2),(4) t(x)";
    let mut wrong = String::new();
    for (sql, expected) in [
        (format!("select stddev(x) {t}"), "1.5275251225429978"),
        (format!("select stddev_pop(x) {t}"), "1.2472193070987956"),
        (
            format!("select stddev_samp(x) over () {t} limit 1"),
            "1.5275251225429978",
        ),
        (
            format!("select stddev(x::number(10,2)) {t}"),
            "1.527525231641036",
        ),
        // Floats are as they are.
        (format!("select stddev(x::float) {t}"), "1.527525231651946"),
        // With `DISTINCT`, also beside other aggregates and in a window.
        (
            format!("select stddev(distinct x), count(*) {twice}"),
            "1.5275251225429978",
        ),
        (
            format!("select stddev(distinct x), stddev(distinct x + 1) {twice}"),
            "1.5275251225429978",
        ),
        (
            format!("select stddev(distinct x) over () {twice} limit 1"),
            "1.5275251225429978",
        ),
        (
            "select stddev(distinct x), count(*) from values ('1'),('1'),('2'),('4') t(x)".into(),
            "1.527525231651946",
        ),
        ("select stddev(x) from values (1) t(x)".into(), "-"),
        (
            "select stddev(x) from values (0),(100000000000000000000) t(x)".into(),
            "100046",
        ),
    ] {
        let got = match svc.execute(&token, &sql) {
            Ok(out) => match &out.rows[0][0] {
                Value::Float(f) => format!("{f:?}"),
                Value::Null => "-".into(),
                other => format!("{other:?}"),
            },
            Err(e) => e.error.code,
        };
        // A `FLOAT` one can differ in the last digit, which depends on the order.
        let near = expected.len() > 10 && got.starts_with(&expected[..expected.len() - 1]);
        if got != expected && !near {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
