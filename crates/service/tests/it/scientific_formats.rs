//! `TO_CHAR` with `EEEE` after one digit and its decimals (#1716). Recorded on
//! Snowflake 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn one_digit_and_an_exponent() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for (value, format, recorded) in [
        ("3", "9.99EEEE", " 3.  E+00"),
        ("12.50", "9.99EEEE", " 1.25E+01"),
        ("-0.05", "9.99EEEE", "-5.  E-02"),
        ("-1.5::float", "9.99EEEE", "-1.5 E+00"),
        ("9.999", "9.99EEEE", " 1.  E+01"),
        ("-12345", "9.99EEEE", "-1.23E+04"),
        ("0.000125", "9.99EEEE", " 1.25E-04"),
        ("1.005::float", "9.99EEEE", " 1.01E+00"),
        ("1e100::float", "9.99EEEE", " 1.  E+##"),
        ("-1e-100::float", "9.9EEEE", "-1. E-##"),
        ("12", "9EEEE", " 1E+01"),
        ("12", "9.EEEE", " 1.E+01"),
        ("12", "9.00EEEE", " 1.20E+01"),
        ("12", "9.99eeee", " 1.2 e+01"),
        ("10", "FM9.99EEEE", "1.E+01"),
        ("0", "FM9.00EEEE", "0.00E+00"),
        (
            "99999999999999999999999999999999999999",
            "9.99EEEE",
            " 1.  E+38",
        ),
    ] {
        let sql = format!("select to_char({value}, '{format}')");
        let out = svc.execute(&token, &sql).map_err(|e| e.error).unwrap();
        assert_eq!(out.rows[0][0], Value::Text(recorded.into()), "{sql}");
    }
}
