//! What stands between the name of a new pipe and `AS` (#1456, recorded 2027-01-01).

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
        user: Some("pipes".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t (a int)",
        "create stage st",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    move |clauses| {
        let sql = format!("create or replace pipe p {clauses}");
        match svc.execute(&token, &sql) {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("{} {}", e.error.code, e.error.message),
        }
    }
}

const BODY: &str = "as copy into t from @st file_format = (type = csv) on_error = continue";

#[test]
fn what_snowflake_takes() {
    let run = session();
    for clauses in [
        "",
        "auto_ingest = false comment = 'c'",
        "comment = 'c', auto_ingest = false",
        "comment = 'c',",
        "with comment = 'c'",
        "error_integration = i aws_sns_topic = 'x' integration = 'I'",
        "pipe_execution_paused = true",
        "tag (d.s.g = 'v')",
        "with tag (d.s.g = 'v') comment = 'c'",
    ] {
        assert_eq!(run(&format!("{clauses} {BODY}")), "ok", "{clauses}");
    }
}

#[test]
fn a_word_that_means_nothing() {
    let run = session();
    // Where the clauses begin, and where the error is.
    let from = "create or replace pipe p ".len();
    for (clauses, at, found) in [
        ("garbage", "garbage ".len(), "as"),
        (
            "comment = 'c' garbage",
            "comment = 'c' garbage ".len(),
            "as",
        ),
        ("garbage rubbish", "garbage ".len(), "rubbish"),
        ("garbage, comment = 'c'", "garbage".len(), ","),
        (", comment = 'c'", 0, ","),
        ("comment 'c'", "comment ".len(), "'c'"),
        ("'text'", 0, "'text'"),
        ("copy grants", "copy ".len(), "grants"),
        ("auto_ingest false", "auto_ingest ".len(), "false"),
        ("zzz = 1 garbage", "zzz = 1 garbage ".len(), "as"),
    ] {
        let want = format!(
            "001003 SQL compilation error:\nsyntax error line 1 at position {} unexpected '{found}'.",
            from + at
        );
        assert_eq!(run(&format!("{clauses} {BODY}")), want, "{clauses}");
    }
    assert!(run("garbage").contains(&format!("position {} unexpected '<EOF>'", from + 7)));
}

#[test]
fn a_property_that_a_pipe_does_not_have() {
    let run = session();
    for (clauses, key) in [
        ("garbage = 1", "garbage"),
        ("success_integration = i", "success_integration"),
        ("zzz = 1 aaa = 2", "aaa"),
        ("comment = 'c' Garbage = 1", "Garbage"),
    ] {
        assert_eq!(
            run(&format!("{clauses} {BODY}")),
            format!("001420 SQL compilation error:\ninvalid property '{key}' for 'PIPE'"),
        );
    }
}
