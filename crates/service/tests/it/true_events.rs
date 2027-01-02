//! What `CONDITIONAL_TRUE_EVENT` takes as a condition (recorded 2027-01-02, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_float_is_a_condition_and_a_date_is_none() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let login = svc.login(
        &Credentials {
            account: Some("acme".into()),
            user: Some("tester".into()),
        },
        &RequestedContext::default(),
    );
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    run("create database d").unwrap();
    run("create table t (i int, f float)").unwrap();
    run("insert into t values (1, 0), (2, 0.5), (3, null), (4, -1)").unwrap();
    let result = run("select conditional_true_event(f) over (order by i) from t order by i");
    let counts: Vec<Value> = result.unwrap().rows.iter().map(|r| r[0].clone()).collect();
    let number = |unscaled| Value::Number { unscaled, scale: 0 };
    assert_eq!(counts, [number(0), number(1), number(1), number(2)]);
    let from = "from (select current_date d, '1:00'::time t, '2024-01-01'::timestamp_ntz n, \
                '2024-01-01'::timestamp_ltz l, '2024-01-01 +01:00'::timestamp_tz z, \
                to_binary('00') y, object_construct() o, array_construct() a, 1 i)";
    for column in ["d", "t", "n", "l", "z", "y", "o", "a"] {
        let error = run(&format!(
            "select conditional_true_event({column}) over (order by i) {from}"
        ))
        .unwrap_err()
        .error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("001044", "42P13"),
            "{column}"
        );
    }
}
