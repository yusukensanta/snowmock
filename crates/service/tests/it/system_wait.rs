//! `SYSTEM$WAIT` (#1360), as tried on a real account on 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("waits".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    (svc, token)
}

#[test]
fn it_says_how_long_it_waited() {
    let (svc, token) = session();
    for (arguments, said) in [
        ("0", "waited 0 seconds"),
        ("-1", "waited -1 seconds"),
        ("'0'", "waited 0 seconds"),
        ("0.0", "waited 0 seconds"),
        ("0, 'DAYS'", "waited 0 days"),
        ("-5, 'NANOSECONDS'", "waited -5 nanoseconds"),
        ("2, 'MILLISECONDS'", "waited 2 milliseconds"),
    ] {
        let sql = format!("select system$wait({arguments})");
        let out = svc.execute(&token, &sql).unwrap();
        assert_eq!(out.rows, [[Value::text(said)]], "{sql}");
    }
    let sql = "select 1 from (select system$wait(0))";
    assert_eq!(svc.execute(&token, sql).unwrap().rows.len(), 1);
}

#[test]
fn what_it_does_not_take_fails_as_on_snowflake() {
    let (svc, token) = session();
    for (arguments, code) in [
        ("", "000938"),
        ("0, 'SECONDS', 1", "000939"),
        ("null", "000005"),
        ("1, null", "000005"),
        ("2.5", "001015"),
        ("'abc'", "001015"),
        ("1, 'weeks'", "002107"),
        ("1, 'seconds'", "002107"),
        ("x", "001015"),
        ("x + 0", "001015"),
        ("(x), 'SECONDS'", "001015"),
        ("1 + 1", "001015"),
    ] {
        let sql = format!("select system$wait({arguments}) from (select 0 as x)");
        let err = svc.execute(&token, &sql).unwrap_err();
        assert_eq!(err.error.code, code, "{sql}: {}", err.error.message);
    }
}

#[test]
fn a_cancel_ends_the_wait() {
    let (svc, token) = session();
    let svc = Arc::new(svc);
    let waiting = {
        let (svc, token) = (Arc::clone(&svc), token.clone());
        std::thread::spawn(move || svc.execute(&token, "select system$wait(1, 'DAYS')"))
    };
    let credentials = Credentials {
        account: None,
        user: Some("waits".into()),
    };
    let other = svc.login(&credentials, &RequestedContext::default());
    let other = other.unwrap().session_token;
    let (session, _) = svc.identify(&token).unwrap();
    let cancel = format!("select system$cancel_all_queries({session})");
    while !waiting.is_finished() {
        svc.execute(&other, &cancel).unwrap();
        std::thread::yield_now();
    }
    let err = waiting.join().unwrap().unwrap_err();
    assert_eq!(err.error.code, "000604");
}

#[test]
fn call_answers_in_a_column_of_the_function_s_name() {
    let (svc, token) = session();
    for sql in ["call system$wait(0)", "call system$wait(0, 'SECONDS');"] {
        let out = svc.execute(&token, sql).unwrap();
        assert_eq!(out.columns[0].name, "SYSTEM$WAIT", "{sql}");
        assert_eq!(out.rows, [[Value::text("waited 0 seconds")]], "{sql}");
    }
    let block = "begin call system$wait(0); return 1; end";
    svc.execute(&token, block).unwrap();
}

#[test]
fn a_clause_that_cannot_wait_says_so() {
    let (svc, token) = session();
    for sql in [
        "create table t (a int, s varchar)",
        "insert into t values (2, 'a'), (1, 'b')",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    for sql in [
        "insert into t values (1, system$wait(0))",
        "select a from t order by system$wait(0)",
    ] {
        let err = svc.execute(&token, sql).unwrap_err();
        assert_eq!(err.error.code, "SNOWMOCK-0001", "{sql}");
        assert!(
            err.error.message.contains("SYSTEM$WAIT in this place"),
            "{sql}"
        );
    }
}
