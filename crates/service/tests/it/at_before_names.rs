//! `at` and `before` as names: an alias of a table (recorded 2027-01-01,
//! `tests/recorded_time_travel/syntax.txt`) and a column, whose text stays.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_column_named_at_keeps_its_header() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("names".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let header = |sql: &str| {
        let out = svc.execute(&token, sql);
        let out = out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        let names: Vec<String> = out.columns.iter().map(|c| c.name.clone()).collect();
        names.join("|")
    };
    for sql in [
        "create database d",
        "create table t (at int, before int)",
        "insert into t (at, before) values (1, 2)",
    ] {
        header(sql);
    }
    assert_eq!(header("select at, before from t"), "AT|BEFORE");
    assert_eq!(header("select at + 1, before from t"), "AT + 1|BEFORE");
    assert_eq!(
        header("select case when at > 0 then at else before end from t where at = 1 order by at"),
        "CASE WHEN AT > 0 THEN AT ELSE BEFORE END"
    );
    assert_eq!(
        header("select at.at + 1, at.before from t at"),
        "AT.AT + 1|BEFORE"
    );
    assert_eq!(header("select before.at before from t before"), "BEFORE");
}
