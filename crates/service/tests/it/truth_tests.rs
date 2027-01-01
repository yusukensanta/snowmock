//! Snowflake has no `IS TRUE`, `IS FALSE` or `IS UNKNOWN`: each is a syntax
//! error there (recorded 2027-01-01, #1716).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_test_for_a_truth_value_is_a_syntax_error() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    svc.execute(&token, "create table t (b boolean)").unwrap();
    svc.execute(&token, "create stage s").unwrap();

    for sql in [
        "select true is true",
        "select b is not true from t",
        "select b is false from t",
        "select null is not false",
        "select b is unknown from t",
        "select b is not unknown from t",
        "select 1 from t where b is true",
        "select * from (select b from t) x where (x.b is not false)",
        "update t set b = true where b is true",
        "delete from t where b is not true",
        "insert into t select b is true from t",
        "create view v as select b is true c from t",
        "set x = (true is true)",
        "copy into @s from (select b is true from t)",
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("001003", "42000"),
            "{sql}"
        );
    }
    // What stays: the other uses of `IS`, and the words as values and names.
    for sql in [
        "select b is null, b is not null from t",
        "select b is distinct from true, b is not distinct from false from t",
        "select b = true, 'is true' from t",
        "select 1 \"IS TRUE\" from t -- is true",
    ] {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
}
