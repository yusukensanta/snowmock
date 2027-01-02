//! `ROUND(x, k, mode)`. Each answer was asked on Snowflake on 2027-01-02 (#1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The value of each expression, or the code of its error.
fn check(cases: &[(&str, &str)]) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("rounding".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let table = "create table t as select 2::int i, 2.5::number(5, 2) n, 1.5::float f, \
        2::variant v, '12'::varchar s, '2024-01-31'::date d";
    svc.execute(&token, table).unwrap();
    for (call, expected) in cases {
        let got = match svc.execute(&token, &format!("select ({call})::varchar from t")) {
            Ok(out) => match &out.rows[0][0] {
                Value::Null => "null".to_string(),
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            },
            Err(e) => e.error.code,
        };
        assert_eq!(got, *expected, "{call}");
    }
}

#[test]
fn halves_go_to_the_even_neighbour() {
    check(&[
        ("round(2.5, 0, 'HALF_TO_EVEN')", "2"),
        ("round(3.5, 0, 'HALF_TO_EVEN')", "4"),
        ("round(-2.5, 0, 'HALF_TO_EVEN')", "-2"),
        ("round(0.5, 0, 'HALF_TO_EVEN')", "0"),
        ("round(-0.5, 0, 'HALF_TO_EVEN')", "0"),
        ("round(2.45, 1, 'HALF_TO_EVEN')", "2.4"),
        ("round(2.55, 1, 'HALF_TO_EVEN')", "2.6"),
        ("round(2.451, 1, 'HALF_TO_EVEN')", "2.5"),
        ("round(25, -1, 'HALF_TO_EVEN')", "20"),
        ("round(35, -1, 'HALF_TO_EVEN')", "40"),
        ("round(250, -2, 'HALF_TO_EVEN')", "200"),
        ("round(5, -1, 'HALF_TO_EVEN')", "0"),
        ("round(99.5, 0, 'HALF_TO_EVEN')", "100"),
        ("round(n, 0, 'half_to_even')", "2"),
        ("round(i + 0.5, i - 2, 'HALF_TO_EVEN')", "2.0"),
        ("round(i + 0.5, i, 'HALF_TO_EVEN')", "2.5"),
        ("round(s, 0, 'HALF_TO_EVEN')", "12"),
        ("round('2.5', 0, 'HALF_TO_EVEN')", "2"),
        ("round(2.55, '1', 'HALF_TO_EVEN')", "2.6"),
        ("round('1e2', 0, 'HALF_TO_EVEN')", "100"),
        ("round('2.25e1', 0, 'HALF_TO_EVEN')", "22"),
        ("round('2.5e0', 0, 'HALF_TO_EVEN')", "2"),
        ("round('1.5e-20', 0, 'HALF_TO_EVEN')", "0"),
        ("round(s || '.5', 0, 'HALF_TO_EVEN')", "12"),
        ("round(2.5, 0, upper('half_to_even'))", "2"),
        ("round(2.5, 0, 'HALF_AWAY_FROM_ZERO')", "3"),
        ("round(-2.5, 0, 'half_away_from_zero')", "-3"),
    ]);
}

#[test]
fn what_a_mode_is_refused_with() {
    check(&[
        ("round(1, 2, 'x')", "000937"),
        ("round(1, 2, 'HALF_TO_EVEN ')", "000937"),
        ("round(1, 2, s)", "001015"),
        ("round(2.5, 0, 1)", "001015"),
        ("round(f, 0, 'x')", "000939"),
        ("round(f, 0, 'HALF_AWAY_FROM_ZERO')", "000939"),
        ("round(2.5, 0::float, 'HALF_TO_EVEN')", "000939"),
        ("round('2.5', s, 'HALF_TO_EVEN')", "000939"),
        ("round('2.5', '0', 'HALF_TO_EVEN')", "000939"),
        ("round(v, 0, 'HALF_TO_EVEN')", "000939"),
        ("round(d, 0, 'HALF_TO_EVEN')", "001044"),
        ("round('1e50', 0, 'HALF_TO_EVEN')", "100038"),
        (
            "round('12345678901234567890123456789012345678901.5', 0, 'HALF_TO_EVEN')",
            "100038",
        ),
        ("round(1, 2, 'HALF_TO_EVEN', 3)", "000939"),
        ("trunc(2.5, 0, 'HALF_TO_EVEN')", "000939"),
        ("round(1.5, -38, 'HALF_TO_EVEN')", "100050"),
        (
            "round(99999999999999999999999999999999999995, -1, 'HALF_TO_EVEN')",
            "100046",
        ),
    ]);
}

#[test]
fn a_null_comes_before_the_mode() {
    check(&[
        ("round(null, 0, 'x')", "null"),
        ("round(2.5, null, 'x')", "null"),
        ("round(2.5, 0, null)", "null"),
        ("round(2.5, 0, null::varchar)", "null"),
        ("round(max(n), null, 'HALF_TO_EVEN')", "null"),
        ("round(null::number(5, 2), 0, 'HALF_TO_EVEN')", "null"),
    ]);
}

/// The value is planned once at each level. Twice would be over a billion here.
#[test]
fn calls_in_each_other_are_planned_once() {
    let nested = (0..30).fold("2.5".to_string(), |x, _| {
        format!("round({x} + 0, 1, 'HALF_TO_EVEN')")
    });
    check(&[(&nested, "2.5")]);
}
