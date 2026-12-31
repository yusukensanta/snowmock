//! A function refuses its arguments also where the type of what holds the call
//! doesn't follow from it, such as `IS NULL` (#1630). Recorded on Snowflake
//! 2026-12-31.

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
        "create table t (id int, ts timestamp_ntz)",
        "insert into t values (1, '2020-01-02 03:04:05')",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

#[test]
fn an_argument_that_is_refused_is_refused_under_is_null() {
    let (svc, token) = session();
    for (sql, code) in [
        (
            "select id from t where current_date('x') is not null",
            "000939",
        ),
        ("select id from t where getdate(1) is null", "000939"),
        ("select sysdate(1) is null", "000939"),
        (
            "select id from t where current_timestamp('x') is null",
            "001046",
        ),
        ("select id from t where current_time(10) is null", "001815"),
        (
            "select 1 from t a join t b on systimestamp(1) is not null",
            "000939",
        ),
        (
            "select count(*) from t having sysdate(1) is not null",
            "000939",
        ),
        ("select iff(getdate(1) is null, 1, 2) from t", "000939"),
        ("select 1 from (values (getdate(1) is null)) v(a)", "000939"),
        (
            "select 1 where exists (select 1 where getdate(1) is null)",
            "000939",
        ),
        ("delete from t where getdate(1) is null", "000939"),
        ("update t set id = 2 where getdate(1) is null", "000939"),
        (
            "merge into t using (select 1 i) s on getdate(1) is null when matched then delete",
            "000939",
        ),
        ("create table t2 as select getdate(1) is null x", "000939"),
        ("select id from t where array_size(ts) is null", "001044"),
        ("select id from t where collation(id, id) is null", "000939"),
    ] {
        let found = svc.execute(&token, sql).map_err(|e| e.error.code.clone());
        assert_eq!(found.err().as_deref(), Some(code), "{sql}");
    }
}

#[test]
fn a_call_that_snowflake_runs_still_runs() {
    let (svc, token) = session();
    let sql = "select id from t where current_timestamp(3) is not null \
               and current_time(0) is not null and localtime(9) is not null \
               and current_timestamp(2.0) is not null and localtimestamp is not null \
               and current_date is not null and sysdate() is not null \
               and getdate() is not null and systimestamp() is not null";
    svc.execute(&token, sql).map_err(|e| e.error).unwrap();
}

#[test]
fn a_view_and_a_default_refuse_when_they_are_used() {
    let (svc, token) = session();
    for sql in [
        "create view v as select 1 a where getdate(1) is not null",
        "create table u (a int, b boolean default (getdate(1) is null))",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    for sql in ["select * from v", "insert into u (a) values (1)"] {
        let found = svc.execute(&token, sql).map_err(|e| e.error.code.clone());
        assert_eq!(found.err().as_deref(), Some("000939"), "{sql}");
    }
}
