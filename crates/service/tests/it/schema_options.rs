//! Repeated properties of `CREATE SCHEMA` (recorded 2026-12-30, #1342).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_property_written_twice_is_refused() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error);
    run("create database d").unwrap();
    run("create schema d.there").unwrap();
    for (sql, name) in [
        ("create schema d.s comment='a' comment='b'", "comment"),
        (
            "create schema d.s Comment='a' comment='b' Comment='c'",
            "Comment",
        ),
        (
            "create schema d.s data_retention_time_in_days=1 data_retention_time_in_days=0",
            "data_retention_time_in_days",
        ),
        // Before anything is looked up.
        ("create schema d.there COMMENT='a' COMMENT='b'", "COMMENT"),
        (
            &format!("create schema d.s{}", " comment='x'".repeat(20_000)),
            "comment",
        ),
    ] {
        let error = run(sql).err().unwrap();
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("001424", "22023")
        );
        assert_eq!(
            error.message,
            format!("SQL compilation error:\nduplicate property '{name}';")
        );
    }
    // Two statements stay two statements, each with a comment of its own.
    let two = run("create schema d.s comment='a'; create schema d.t comment='b'");
    assert_eq!(two.err().unwrap().code, "000008");
    // Spelled otherwise it is taken, and the first one counts here. Snowflake picks
    // by the spellings, not by the places.
    run("create schema d.s comment='a' Comment='b' data_retention_time_in_days=0").unwrap();
    let shown = run("show schemas like 's' in database d").unwrap();
    let column = |name: &str| shown.columns.iter().position(|c| c.name == name).unwrap();
    assert_eq!(shown.rows[0][column("comment")], Value::text("a"));
}
