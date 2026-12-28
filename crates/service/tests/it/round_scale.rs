//! `ROUND` and `TRUNC` of a `NUMBER` to places that aren't a literal (#251), as
//! recorded on Snowflake 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_computed_place_has_a_limit() {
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
    for (call, fails) in [
        // A literal has no such limit.
        ("round(1.5, -37)", false),
        ("round(1.5, (-37))", false),
        ("round(1.5, -17::int)", false),
        ("round(1.5, -18::int)", true),
        ("round(1.5, -18.5)", true),
        ("round(1.5, -18.0)", false),
        ("trunc(1.5, -18::int)", true),
        ("round(5, -18::int)", false),
        ("round(5, -19::int)", true),
        ("round(5::number(10,5), -13::int)", false),
        ("round(5::number(10,5), -14::int)", true),
        ("round(5::number(15,0), -19::int)", false),
        ("round(1.5::number(38,1), -35::int)", false),
        ("round(5::number(38,0), -37::int)", false),
    ] {
        for sql in [
            format!("select {call}"),
            // Also over rows.
            format!("select {call} from values (1), (2)"),
        ] {
            let code = svc.execute(&token, &sql).err().map(|e| e.error.code);
            let expected = fails.then_some("100050");
            if code.as_deref() != expected {
                wrong = format!("{wrong}\n{sql}\n  expected {expected:?}, got {code:?}");
            }
        }
    }
    // A sequence as the place advances once a row, as without the check.
    for sql in [
        "create database d",
        "create sequence d.public.s",
        "select round(1.555, d.public.s.nextval)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let next = svc.execute(&token, "select d.public.s.nextval").unwrap();
    let next = format!("{:?}", next.rows[0][0]);
    if next != "Number { unscaled: 2, scale: 0 }" {
        wrong = format!("{wrong}\nsequence: {next}");
    }
    // A `NULL` value or place gives `NULL`.
    for sql in [
        "select round(n, -37::int) from values (null::number(2,1)), (null) t(n)",
        "select round(1.5, k) from values (null::int) t(k)",
        "select count(round(n, -37::int)) from values (1.5) t(n) where n > 5",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            wrong = format!("{wrong}\n{sql}\n  {}", e.error.message);
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
