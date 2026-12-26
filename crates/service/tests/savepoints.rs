//! Snowflake has no savepoints: `SQLAlchemy`'s `begin_nested()` fails there with
//! a syntax error, and here with the same (#871, recorded 2026-12-26).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_savepoint_is_a_syntax_error() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    for (sql, position, word) in [
        ("SAVEPOINT sa_savepoint_1", 0, "SAVEPOINT"),
        ("RELEASE SAVEPOINT sa_savepoint_1", 0, "RELEASE"),
        ("ROLLBACK TO SAVEPOINT sa_savepoint_1", 9, "TO"),
    ] {
        let error = svc.execute(&token, sql).err().unwrap().error;
        assert_eq!(
            (error.code.as_str(), error.message),
            (
                "001003",
                format!(
                    "SQL compilation error:\nsyntax error line 1 at position {position} unexpected '{word}'."
                )
            ),
            "{sql}"
        );
    }
}
