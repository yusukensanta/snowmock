//! `TO_CHAR` of a written `NULL` takes no format (#762, recorded 2026-12-31).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Bind, Credentials, RequestedContext, Service};

#[test]
fn a_written_null_takes_no_format() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let error = |sql: &str| match svc.execute(&token, sql) {
        Ok(_) => String::new(),
        Err(e) => format!("{} {}", e.error.code, e.error.message),
    };
    for (sql, position, call) in [
        ("select to_char(null, '999')", 7, "TO_CHAR(NULL, '999')"),
        (
            "select to_varchar(null, '999')",
            7,
            "TO_VARCHAR(NULL, '999')",
        ),
        ("select to_char((null), 'YYYY')", 7, "TO_CHAR(NULL, 'YYYY')"),
    ] {
        let want = format!(
            "000939 SQL compilation error: error line 1 at position {position}\n\
             too many arguments for function [{call}] expected 1, got 2"
        );
        assert_eq!(error(sql), want, "{sql}");
    }
    for sql in [
        "select to_char(null)",
        "select to_char(null::number, '999')",
        "create database d",
        "create function d.public.f(n number) returns varchar as 'to_char(n, \\'999\\')'",
        "select d.public.f(null)",
        "execute immediate $$ declare v number; begin return (select to_char(:v, '999')); end $$",
        "execute immediate $$ declare v number default null; s varchar; begin s := to_char(v, '999'); return s; end $$",
    ] {
        assert_eq!(error(sql), "", "{sql}");
    }
    let binds = BTreeMap::from([(1, Bind::new("FIXED", None))]);
    svc.execute_with_binds(&token, "select to_char(?, '999')", &binds)
        .unwrap();
    let binds = BTreeMap::from([(1, Bind::new("ANY", None))]);
    svc.execute_with_binds(&token, "select to_char(?, '999')", &binds)
        .unwrap();
}
