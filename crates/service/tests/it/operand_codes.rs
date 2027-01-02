//! An operator over types that it doesn't take is `001044`, as on Snowflake
//! (recorded 2027-01-01, #1716). What ran before still runs.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn an_operator_over_types_it_does_not_take_has_snowflakes_code() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    run("create database d").unwrap();
    run(
        "create table t (n int, s varchar, b boolean, d date, ts timestamp_ntz, \
         bi binary, a array, o object, v variant)",
    )
    .unwrap();

    for expr in [
        "a + a",
        "o * 2",
        "n - bi",
        "s / b",
        "b % v",
        "a || null",
        "null and a",
        "ts or null",
        "not a",
        "-b",
        "d + d",
    ] {
        let error = run(&format!("select {expr} from t")).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("001044", "42P13"),
            "{expr}"
        );
    }
    // What stays: a difference of two timestamps is an INTERVAL on Snowflake.
    run("create table u (ts timestamp_ntz, ltz timestamp_ltz, tz timestamp_tz)").unwrap();
    for expr in [
        "ts - ts", "ts - ltz", "ts - tz", "tz - ts", "ltz - tz", "tz - tz",
    ] {
        let error = run(&format!("select {expr} from u")).unwrap_err().error;
        assert_eq!(error.code, "SNOWMOCK-0001", "{expr}");
    }
    for expr in [
        "n + s",
        "d + n",
        "d - d",
        "v + n",
        "s || v",
        "not b",
        "b and n > 0",
        "-n",
    ] {
        run(&format!("select {expr} from t")).unwrap_or_else(|e| panic!("{expr}: {}", e.error));
    }
}

/// An aggregate that adds or squares refuses a type that is no number (recorded
/// 2027-01-02, #1716).
#[test]
fn an_aggregate_over_a_type_it_doesnt_take_is_001044() {
    let from = "from (select true b, current_date d, '1:00'::time t, '2024-01-01'::timestamp_ntz \
                n, '2024-01-01'::timestamp_ltz l, '2024-01-01 +01:00'::timestamp_tz z, \
                to_binary('00') y, object_construct() o, array_construct() a, 1 i)";
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let login = svc.login(
        &Credentials {
            account: Some("acme".into()),
            user: Some("tester".into()),
        },
        &RequestedContext::default(),
    );
    let token = login.unwrap().session_token;
    let mut wrong = Vec::new();
    for column in ["b", "d", "t", "n", "l", "z", "y", "o", "a"] {
        for call in [
            "sum({c})",
            "sum(distinct {c})",
            "sum({c}) over ()",
            "avg({c})",
            "stddev({c})",
            "stddev_pop({c})",
            "variance({c})",
            "var_samp({c})",
            "var_pop({c})",
            "regr_r2({c}, i)",
            "regr_r2(i, {c})",
        ] {
            let sql = format!("select {} {from}", call.replace("{c}", column));
            let code = match svc.execute(&token, &sql) {
                Ok(_) => "answered".into(),
                Err(e) => e.error.code,
            };
            if code != "001044" {
                wrong.push(format!("{code}: {call} of {column}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
