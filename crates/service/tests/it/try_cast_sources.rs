//! Which values `TRY_CAST` takes by their type (#1716). Recorded on Snowflake
//! 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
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
        "create table t (i int, n number(10,2), s number(10,0), f float, bo boolean, \
         bi binary(8), d date, txt varchar, v variant, o object, a array)",
        "insert into t select 3, 12.50, 7, 0.5, true, to_binary('4865', 'HEX'), '2024-01-01', \
         '12', parse_json('7'), parse_json('{}'), parse_json('[]')",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

/// `ok` or the error code of `select <call> from t`.
fn answer(svc: &Service, token: &str, call: &str) -> String {
    match svc.execute(token, &format!("select {call} from t")) {
        Ok(_) => "ok".into(),
        Err(e) => e.error.code.clone(),
    }
}

#[test]
fn a_value_that_is_no_text_stays_in_its_type() {
    let (svc, token) = session();
    for (call, recorded) in [
        ("try_cast(i as int)", "ok"),
        ("try_cast(i as number(38,0))", "ok"),
        ("try_cast(i as number(10,0))", "001065"),
        ("try_cast(s as number(10,0))", "ok"),
        ("try_cast(s as int)", "001065"),
        ("try_cast(n as number(10,2))", "ok"),
        ("try_cast(n as number(12,2))", "001065"),
        ("try_cast(n as int)", "001065"),
        ("try_cast(i as varchar)", "001065"),
        ("try_cast(i as date)", "001007"),
        ("try_cast(f as float)", "ok"),
        ("try_cast(f as boolean)", "001007"),
        ("try_cast(bo as boolean)", "ok"),
        ("try_cast(bo as float)", "001007"),
        ("try_cast(bi as binary(8))", "ok"),
        ("try_cast(bi as binary(16))", "ok"),
        ("try_cast(bi as binary)", "ok"),
        ("try_cast(bi as binary(4))", "001065"),
        ("try_cast(bi as varchar)", "001065"),
        ("try_cast(d as date)", "ok"),
        ("try_cast(txt as number)", "ok"),
        ("try_cast(txt as date)", "ok"),
        ("try_cast(null as number)", "ok"),
    ] {
        assert_eq!(answer(&svc, &token, call), recorded, "{call}");
    }
}

/// A `FLOAT` in a row of `VALUES` is rounded by a `TRY_CAST` that nobody wrote.
#[test]
fn a_float_is_still_stored_in_a_number() {
    let (svc, token) = session();
    for sql in [
        "insert into t (n) values (1.5::float)",
        "insert into t (n) values (1.5::float), ('2')",
        "insert into t (i) values (pi()), (2)",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
}

#[test]
fn a_semi_structured_target() {
    let (svc, token) = session();
    for (call, recorded) in [
        ("try_cast(v as variant)", "ok"),
        ("try_cast(o as variant)", "ok"),
        ("try_cast(a as variant)", "ok"),
        ("try_cast(o as object)", "ok"),
        ("try_cast(a as array)", "ok"),
        ("try_cast(null as variant)", "ok"),
        ("try_cast(null as object)", "ok"),
        ("try_cast(null as array)", "ok"),
        ("try_cast(i as variant)", "001065"),
        ("try_cast(txt as array)", "001065"),
        ("try_cast(txt as object)", "001007"),
        ("try_cast(v as object)", "001065"),
        ("try_cast(a as object)", "001007"),
        ("try_cast(o as array)", "001065"),
        // `CAST` is as before.
        ("cast(i as variant)", "ok"),
        ("cast(v as object)", "100071"),
        ("cast(txt as array)", "ok"),
    ] {
        assert_eq!(answer(&svc, &token, call), recorded, "{call}");
    }
}
