//! The escapes of a string literal (#1401), as recorded on Snowflake
//! 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_literal_has_the_characters_of_its_escapes() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql);
    let one = |sql: &str| {
        let out = run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        out.rows[0][0].clone()
    };
    run("create database d").unwrap();
    run("create table t (v varchar)").unwrap();
    run(r"insert into t values ('\x41\101')").unwrap();
    for (sql, value) in [
        (r"select '\x41\101\u00e9\q\a\Z'", "AA\u{e9}qaZ"),
        ("select v from t", "AA"),
        // Also through the engine, where a backslash that is data stays one.
        (r"select '\134x41' || v from t", r"\x41AA"),
        (r"select v from t where v = '\101A'", "AA"),
        (r"execute immediate 'select \'\\x41\''", "A"),
        (
            r"execute immediate $$ begin return '\x41' || '\101'; end $$",
            "AA",
        ),
    ] {
        assert_eq!(one(sql), Value::text(value), "{sql}");
    }
    run(r"create view w as select '\x41' a").unwrap();
    assert_eq!(one("select a from w"), Value::text("A"));
    // The view's text stays as it was typed.
    let Value::Text(ddl) = one("select get_ddl('view', 'w')") else {
        panic!("no text")
    };
    assert!(ddl.contains(r"select '\x41' a"), "{ddl}");
    for (sql, code, position) in [
        (r"select '\x4'", "001830", 7),
        (r"select 1, '\u00' from t", "001831", 10),
        (r"select '\ud83d'", "001834", 7),
        (r"select '\ude00'", "001835", 7),
    ] {
        let error = run(sql).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            (code, "42601"),
            "{sql}"
        );
        let start = format!("SQL compilation error: error line 1 at position {position}\n");
        assert!(error.message.starts_with(&start), "{sql}: {error}");
    }
}
