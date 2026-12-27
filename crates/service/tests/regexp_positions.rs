//! A bad `REGEXP_*` position over a join (#631): the condition that is copied
//! below the join must neither drop a row that fails, nor fail for a row that
//! the join excludes.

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
        "create table d.public.a (id int, k varchar, p int, o int, f float)",
        "create table d.public.b (id int)",
        "insert into d.public.a values (1, 'aaa', 0, null, 1), (2, 'aaa', 1, 1, 1e19)",
        "insert into d.public.b values (1)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

const JOINED: &str = "select a.id from d.public.a a join d.public.b b on a.id = b.id where";

#[test]
fn a_null_occurrence_keeps_the_row_that_fails() {
    let (svc, token) = session();
    for condition in [
        "regexp_instr(a.k, 'a', a.p, a.o) > 0",
        "not regexp_instr(a.k, 'a', a.p, a.o) > 0",
        "regexp_instr(a.k, 'a', a.p, 1, a.o) > 0",
        "regexp_substr(a.k, 'a', a.p, a.o) = 'a'",
        "regexp_replace(a.k, 'a', 'b', a.p, a.o) = 'a'",
    ] {
        let sql = format!("{JOINED} {condition}");
        let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
        assert_eq!(error.as_deref(), Some("100050"), "{sql}");
    }
}

#[test]
fn a_position_in_an_unjoined_row_is_not_read() {
    let (svc, token) = session();
    for condition in [
        "regexp_count(a.k, 'a', a.f) > 0",
        "regexp_instr(a.k, 'a', 1, a.f) > 0",
    ] {
        let sql = format!("{JOINED} {condition}");
        let rows = svc.execute(&token, &sql).map(|out| out.rows.len());
        assert_eq!(rows.map_err(|e| e.error.code), Ok(1), "{sql}");
    }
}
