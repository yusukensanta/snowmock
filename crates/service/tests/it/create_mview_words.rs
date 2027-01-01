//! What stands between the name of a new materialized view and `AS` (#1456, recorded
//! 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The code and the message of each statement, or `ok`.
fn session() -> impl Fn(&str) -> String {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("views".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t (a int)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    move |clauses| {
        let sql = format!("create or replace materialized view m {clauses} as select a from t");
        match svc.execute(&token, &sql) {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("{} {}", e.error.code, e.error.message),
        }
    }
}

#[test]
fn what_still_runs() {
    let run = session();
    for clauses in [
        "",
        "comment = 'c'",
        "with comment = 'c'",
        "(a) comment = 'c' cluster by (a)",
        "(a comment 'k') cluster by (a, a) comment = 'c',",
        "comment = 'c', cluster by (a)",
        "copy grants comment = 'c'",
        "copy = (grants)",
        "data_retention_time_in_days = 1",
        "cluster by linear (a)",
        "data_metric_schedule = '5 minute'",
        "row access policy identifier('p') on (a)",
        "with tag (d.s.g = 'v')",
        "tag (d.s.g = 'v') comment = 'c'",
        "with contact (steward = c)",
        "row access policy d.s.p on (a)",
        "with row access policy p on (a) with aggregation policy q",
        "aggregation policy q entity key (a) cluster by (a)",
        "with data metric function (snowflake.core.row_count on (a))",
    ] {
        assert_eq!(run(clauses), "ok", "{clauses}");
    }
}

#[test]
fn a_word_that_means_nothing() {
    let run = session();
    let from = "create or replace materialized view m ".len();
    for (clauses, at, found) in [
        ("garbage", "garbage ".len(), "as"),
        ("garbage rubbish", "garbage ".len(), "rubbish"),
        ("comment", "comment ".len(), "as"),
        ("comment 'c'", "comment ".len(), "'c'"),
        (
            "comment = 'c' garbage",
            "comment = 'c' garbage ".len(),
            "as",
        ),
        (
            "cluster by (a) garbage",
            "cluster by (a) garbage ".len(),
            "as",
        ),
        ("secure", 0, "secure"),
    ] {
        let want = format!(
            "001003 SQL compilation error:\nsyntax error line 1 at position {} unexpected '{found}'.",
            from + at
        );
        assert_eq!(run(clauses), want, "{clauses}");
    }
}

#[test]
fn a_property_that_a_materialized_view_does_not_have_or_has_twice() {
    let run = session();
    for (clauses, key) in [
        ("garbage = 1", "garbage"),
        ("zzz = 1 aaa = 2", "aaa"),
        ("cluster by (a) garbage = 1", "garbage"),
        ("target_lag = '1 day'", "target_lag"),
    ] {
        assert_eq!(
            run(clauses),
            format!("001420 SQL compilation error:\ninvalid property '{key}' for 'TABLE'"),
        );
    }
    assert_eq!(
        run("comment = 'a' comment = 'b'"),
        "001424 SQL compilation error:\nduplicate property 'comment';"
    );
}
