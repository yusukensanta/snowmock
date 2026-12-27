//! Values that are too long together for one batch of rows (#497).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const TOO_MUCH: &str = "SNOWMOCK-0001 a batch of rows with more than 2 GB of ";

#[test]
fn more_than_a_batch_holds_is_an_error_and_no_panic() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| match svc.execute(&token, sql) {
        Ok(out) => format!("{:?}", out.rows),
        Err(e) => format!("{} {}", e.error.code, e.error.message),
    };
    for sql in [
        "create database d",
        "use schema d.public",
        "create table big as select seq4() i from table(generator(rowcount => 300))",
        "create table one as select 1 k, repeat('a', 8000000) x",
        "create table few as select seq4() i from table(generator(rowcount => 3))",
    ] {
        run(sql);
    }
    // The engine writes the constant out for each row.
    for sql in [
        "select max(repeat('a', 8000000)) = 'a' from big",
        "select max(length(x)) from (select distinct i, repeat('a', 8000000) x from big)",
        "select max(length(x)) from big join one on i >= 0 * k",
    ] {
        let out = run(sql);
        assert!(out.starts_with(TOO_MUCH), "{sql}: {out}");
    }
    let out = run("select \"offset overflow\" from few");
    assert!(out.starts_with("000904 "), "{out}");
    // What is cut off doesn't count, neither for the batch nor for the longest string.
    let number = |n: u64| format!("[[Number {{ unscaled: {n}, scale: 0 }}]]");
    for (sql, length) in [
        (
            "select max(length(repeat(repeat('a', 10000000), 0.01 + i - i))) from big",
            100_000,
        ),
        (
            "select max(length(repeat(repeat('é', 1000), 1.1 + i - i))) from few",
            1_100,
        ),
        (
            "select length(repeat(repeat('a', 100000000), 1.1))",
            110_000_000,
        ),
    ] {
        assert_eq!(run(sql), number(length), "{sql}");
    }
    let out = run("select length(repeat(repeat('a', 1000000), 134.3))");
    assert!(out.starts_with("100078 "), "{out}");
    let out = run("select max(repeat(repeat('a', 10000000), 1.5 + i - i)) from big");
    assert!(out.starts_with(TOO_MUCH), "{out}");
}
