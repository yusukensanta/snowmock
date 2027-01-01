//! What stands between the name of a new alert and `IF` (#1456, recorded 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const BODY: &str = "if (exists (select 1)) then select 1";

/// The code and the message of each statement, or `ok`.
fn session() -> impl Fn(&str) -> String {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("alerts".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in ["create database d", "create schema d.s", "use schema d.s"] {
        svc.execute(&token, sql).unwrap();
    }
    move |clauses| {
        let sql = format!("create or replace alert a {clauses} {BODY}");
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
        "warehouse = w schedule = '60 minute'",
        "warehouse = w, schedule = '1 minute', comment = 'c' config = '{}' runbook = 'r'",
        "suspend_alert_after_num_failures = 1 query_tag = 'x' statement_timeout_in_seconds = 5 log_level = 'info'",
        "with tag (d.s.g = 'v') warehouse = w",
        "tag (d.s.g = 'v') warehouse = w",
    ] {
        assert_eq!(run(clauses), "ok", "{clauses}");
    }
}

/// `001003` with a line at each of `places`.
fn syntax(places: &[(usize, &str)]) -> String {
    let lines: Vec<String> = places
        .iter()
        .map(|(at, found)| format!("syntax error line 1 at position {at} unexpected '{found}'."))
        .collect();
    format!("001003 SQL compilation error:\n{}", lines.join("\n"))
}

#[test]
fn a_word_that_means_nothing() {
    let run = session();
    let from = "create or replace alert a ".len();
    for (clauses, places) in [
        (
            "garbage",
            vec![("garbage ".len(), "if"), ("garbage if ".len(), "(")],
        ),
        (
            "warehouse = w garbage rubbish",
            vec![("warehouse = w garbage ".len(), "rubbish")],
        ),
        (
            "warehouse = w comment = 'c',",
            vec![("warehouse = w comment = 'c', if ".len(), "(")],
        ),
        (", warehouse = w", vec![(0, ",")]),
        (
            "warehouse = w with comment = 'c'",
            vec![("warehouse = w ".len(), "with")],
        ),
        (
            "warehouse = w with tag (d.s.g = 'v')",
            vec![("warehouse = w ".len(), "with")],
        ),
        ("with comment = 'c'", vec![("with ".len(), "comment")]),
        (
            "with contact (steward = c)",
            vec![("with ".len(), "contact"), ("with contact ".len(), "(")],
        ),
        (
            "warehouse = w comment",
            vec![("warehouse = w ".len(), "comment")],
        ),
        ("warehouse = w 'x'", vec![("warehouse = w ".len(), "'x'")]),
        ("copy grants", vec![("copy ".len(), "grants")]),
        (
            "warehouse = w copy grants",
            vec![("warehouse = w ".len(), "copy")],
        ),
        (
            "warehouse = w, copy grants",
            vec![("warehouse = w, copy ".len(), "grants")],
        ),
    ] {
        let places: Vec<(usize, &str)> = places
            .iter()
            .map(|&(at, found)| (from + at, found))
            .collect();
        assert_eq!(run(clauses), syntax(&places), "{clauses}");
    }
}

#[test]
fn a_property_that_an_alert_does_not_have_or_has_twice() {
    let run = session();
    for (clauses, key) in [
        ("garbage = 1", "garbage"),
        ("error_integration = i", "error_integration"),
        ("zzz = 1 aaa = 2", "aaa"),
        ("schedule = '1 minute' finalize = x", "finalize"),
    ] {
        assert_eq!(
            run(clauses),
            format!("001420 SQL compilation error:\ninvalid property '{key}' for 'ALERT'"),
        );
    }
    assert_eq!(
        run("comment = 'a' comment = 'b'"),
        "001424 SQL compilation error:\nduplicate property 'comment';"
    );
}
