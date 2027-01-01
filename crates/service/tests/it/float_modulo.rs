//! The remainder of a `FLOAT`, as Snowflake answers (recorded 2027-01-01, #1716):
//! `x - trunc(x / y) * y`, and not the exact remainder of Rust's `%`.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_float_remainder_takes_the_rounded_quotient() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let row = |sql: &str| svc.execute(&token, sql).unwrap().rows.remove(0);
    let float = |v| Value::Float(v);

    // A constant divisor, which the engine's own operator took.
    assert_eq!(
        row("select 1.0::float % 0.1, mod(-1.5::float, -0.05), 0.3::float % 0.1::float"),
        [float(0.0), float(0.0), float(0.099_999_999_999_999_98)]
    );
    // Beside a string and a VARIANT, and a quotient too large for a FLOAT.
    assert_eq!(
        row("select '1.0' % 0.1::float, to_variant(1.0::float) % 0.1, \
             mod(1e300::float, 1e-300::float)"),
        [float(0.0), float(0.0), float(f64::NEG_INFINITY)]
    );
    // What stays: a whole quotient, decimals, and an infinite divisor.
    assert_eq!(
        row(
            "select -7.5::float % 2, 7::float % 2.5, 1.0 % 0.1, (1.0::float % 'inf'::float)::varchar"
        ),
        [
            float(-1.5),
            float(2.0),
            Value::Number {
                unscaled: 0,
                scale: 1
            },
            Value::Text("NaN".into()),
        ]
    );
}

/// What `%` by a constant had as one of the engine's operators stays.
#[test]
fn a_float_remainder_stays_not_null_and_chains() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).unwrap();

    let result = run("select 7::float % 2, mod(7::float, 2)");
    assert!(
        result.columns.iter().all(|c| !c.nullable),
        "{:?}",
        result.columns
    );

    // A long chain is one call while it is planned, and has the values of its steps.
    let chain = " % 7.5 % 5 % 3.25 + 1".repeat(70);
    let columns = " % y".repeat(40);
    let sql = format!("select x{chain}, x{columns} from (select 100::float x, 7 y)");
    assert_eq!(run(&sql).rows[0], [Value::Float(72.5), Value::Float(2.0)]);
}
