//! A precision or a scale that no `NUMBER` has, in a type that a statement writes (#1303,
//! recorded on Snowflake 2026-12-29).

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// A statement, the code it fails with and a part of the message.
const REFUSED: &[(&str, &str, &str)] = &[
    (
        "select cast(1.5 as decimal(38,-1))",
        "001812",
        "Invalid number scale: -1. Must be between 0 and 37.",
    ),
    (
        "select '15'::decimal(38,-1)",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "select try_cast('1.5' as decimal(38,-1))",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "select avg(distinct cast(1.5 as decimal(38,-2147483649)))",
        "001812",
        "Invalid number scale: -2,147,483,649.",
    ),
    (
        "create view v as select cast(15 as decimal(38,-1)) c",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "create table c as select cast(15 as decimal(38,-1)) c",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "create table t (x decimal(10,-1))",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "select cast(1 as decimal(39,0))",
        "001811",
        "Invalid number precision: 39. Must be between 0 and 38.",
    ),
    (
        "create table t (x number(39))",
        "001811",
        "Invalid number precision: 39.",
    ),
    (
        "select cast(1 as decimal(5,6))",
        "000922",
        "invalid data type specification (6>5)",
    ),
    (
        "create table t (x number(5,6))",
        "000922",
        "invalid data type specification (6>5)",
    ),
    (
        "create function f(x number(38,-1)) returns number as 'x'",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "create function f(x number) returns decimal(38,-1) as 'x'",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "create function f() returns table(x decimal(38,-1)) as 'select 1'",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "copy into n from (select $1::decimal(38,-1) from @s)",
        "001812",
        "Invalid number scale: -1.",
    ),
    (
        "alter table n add column y decimal(38,39)",
        "001812",
        "Invalid number scale: 39. Must be between 0 and 37.",
    ),
];

#[test]
fn a_type_outside_the_range_is_refused() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "use schema d.public",
        "create stage s",
        "create table n (x int)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let mut wrong = String::new();
    for &(sql, code, message) in REFUSED {
        match svc.execute(&token, sql) {
            Err(e)
                if e.error.code == code
                    && e.error.sqlstate == "42601"
                    && e.error.message.contains(message) => {}
            other => writeln!(wrong, "{sql}: {other:?}").unwrap(),
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
    for sql in [
        "select cast(0.5 as decimal(38,37))",
        // Snowflake refuses a scale of 38; see `docs/internals/casts.md`.
        "select cast(0.5 as decimal(38,38))",
        "create table t (x decimal(38,37), y number(38), z decimal(1,1))",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
}
