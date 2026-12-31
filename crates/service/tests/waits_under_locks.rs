//! Statements that wait for each other must all end (#1629).
//!
//! A test binary of its own: a deadlock holds locks of the whole process for
//! good, so every other test in the binary would hang with it instead of fail.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Long enough for a slow machine; a deadlock never ends.
const PATIENCE: Duration = Duration::from_secs(120);

fn login(service: &Service) -> String {
    let credentials = Credentials {
        account: None,
        user: Some("alice".into()),
    };
    let context = RequestedContext {
        database: Some("d".into()),
        schema: Some("public".into()),
        ..RequestedContext::default()
    };
    service.login(&credentials, &context).unwrap().session_token
}

fn run(service: &Service, token: &str, sql: &str) {
    service
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
}

#[test]
fn inserts_and_add_column_with_a_default_all_end() {
    let service = Arc::new(Service::new(Arc::new(VirtualClock::starting_at(
        Timestamp::from_micros(0),
    ))));
    let token = login(&service);
    run(&service, &token, "create database d");
    run(&service, &token, "use schema d.public");
    run(
        &service,
        &token,
        "create table t (id int autoincrement, a int)",
    );

    let done = Arc::new(AtomicBool::new(false));
    let (ended, ends) = mpsc::channel();
    // Not scoped: a scope would wait for the threads of a deadlock.
    for _ in 0..4 {
        let (service, done, ended) = (service.clone(), done.clone(), ended.clone());
        std::thread::spawn(move || {
            let token = login(&service);
            while !done.load(Ordering::SeqCst) {
                run(&service, &token, "insert into t (a) values (1)");
            }
            ended.send(()).unwrap();
        });
    }
    let alterer = service.clone();
    std::thread::spawn(move || {
        let token = login(&alterer);
        for _ in 0..50 {
            run(&alterer, &token, "alter table t add column z int default 5");
            run(&alterer, &token, "alter table t drop column z");
        }
        done.store(true, Ordering::SeqCst);
        ended.send(()).unwrap();
    });
    for _ in 0..5 {
        ends.recv_timeout(PATIENCE)
            .expect("the statements did not end: they wait for each other");
    }
}

/// A call of `SYSTEM$STREAM_HAS_DATA` inside another's argument leaves one
/// whose argument has to be evaluated while the statement holds the lock of
/// sequence values (#1629). A debug build panics if that waits for the engine.
#[test]
fn a_nested_stream_check_in_a_default_waits_for_no_engine_thread() {
    let service = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let token = login(&service);
    run(&service, &token, "create database d");
    run(&service, &token, "use schema d.public");
    run(&service, &token, "create table t (id int)");
    run(
        &service,
        &token,
        "create stream s on table t append_only = true",
    );
    let nested = "system$stream_has_data(system$stream_has_data('S')::varchar)";
    // The stream that the outer call asks for is the one named 'false'.
    let chosen = "system$stream_has_data(iff(system$stream_has_data('S'), 'NONE', 'S'))";
    run(&service, &token, "create table u (k int)");
    for statement in [
        format!("create table d1 (a boolean default {nested})"),
        format!("create or alter table u (k int, a boolean default {nested})"),
    ] {
        let failed = service.execute(&token, &statement).map(drop).unwrap_err();
        assert_eq!(failed.error.code, "001046", "{statement}: {}", failed.error);
        assert!(
            failed.error.message.contains("['false']"),
            "{}",
            failed.error
        );
    }
    run(
        &service,
        &token,
        &format!("create table d2 (a boolean default {chosen})"),
    );
    run(
        &service,
        &token,
        &format!("create or alter table u (k int, a boolean default {chosen})"),
    );
    // The session goes on.
    run(&service, &token, "create table e (k int)");
}

/// The error of `statement`, which has to end: run apart, so that one that
/// waits for itself fails the test.
fn failure_of(service: &Arc<Service>, token: &str, statement: &str) -> String {
    let (running, token, sql) = (service.clone(), token.to_string(), statement.to_string());
    let (ended, ends) = mpsc::channel();
    std::thread::spawn(move || {
        let failed = running.execute(&token, &sql).map(drop).unwrap_err();
        ended.send(failed.error.code).unwrap();
    });
    // As the server does, which stops what is past its timeout.
    let look = Duration::from_millis(100);
    for _ in 0..PATIENCE.as_millis() / look.as_millis() {
        if let Ok(code) = ends.recv_timeout(look) {
            return code;
        }
        service.expire_statements();
    }
    panic!("did not end: {statement}")
}

/// What is evaluated while the lock of sequence values is held takes no values,
/// which need that lock, and can be cancelled (#1629).
#[test]
fn a_constant_evaluated_under_the_lock_ends() {
    let service = Arc::new(Service::new(Arc::new(snowmock_core::SystemClock)));
    let token = login(&service);
    run(&service, &token, "create database d");
    run(&service, &token, "use schema d.public");
    run(&service, &token, "create sequence seq");
    run(&service, &token, "create table t (id int)");
    run(
        &service,
        &token,
        "create stream s on table t append_only = true",
    );
    let default = |other: &str| {
        format!(
            "create table x (a boolean default system$stream_has_data(\
             iff(system$stream_has_data('S'), 'S', {other})))"
        )
    };
    let take = default("snowmock_nextval('D', 'PUBLIC', 'SEQ')::varchar");
    assert_eq!(failure_of(&service, &token, &take), "001015");
    run(
        &service,
        &token,
        "alter session set statement_timeout_in_seconds = 1",
    );
    let wait = default("system$wait(3600)");
    assert_eq!(failure_of(&service, &token, &wait), "000630");
    run(&service, &token, "create table y (k int)");
}
