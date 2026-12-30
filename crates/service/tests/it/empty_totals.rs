//! No grand total of `ROLLUP`, `CUBE` or `GROUPING SETS` over no rows (#1503), as
//! recorded on Snowflake 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn no_total_over_no_rows() {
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
        "create table e (k int, v int)",
        "create table t (k int, v int)",
        "insert into t values (1, 10), (null, null)",
        "create view w as select k, count(*) c from e group by rollup(k)",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let mut wrong = String::new();
    for (sql, rows) in [
        ("select k, count(*) from e group by rollup(k)", 0),
        ("select k, count(*) from e group by cube(k)", 0),
        (
            "select k, count(*) from e group by grouping sets ((k), ())",
            0,
        ),
        ("select count(*) from e group by grouping sets (())", 0),
        (
            "select sum(v), grouping(k) from t where false group by rollup(k)",
            0,
        ),
        (
            "select count(*) from t where false group by rollup(k), cube(v)",
            0,
        ),
        (
            "select count(*) from e group by rollup(k) having count(*) = 0 or 1 = 1",
            0,
        ),
        (
            "select count(*) from e group by rollup(k) union all select count(*) from e",
            1,
        ),
        // A `HAVING` doesn't see the row.
        (
            "select count(*) from e group by rollup(k) having 1 / count(*) > 0",
            0,
        ),
        (
            "select \"snowmock_input_rows\" from (select k \"snowmock_input_rows\" from t) \
             group by rollup(\"snowmock_input_rows\")",
            3,
        ),
        ("select * from w", 0),
        ("select (select count(*) from w)", 1),
        // With rows, and without grouping sets, as before.
        ("select count(*) from e", 1),
        ("select k, count(*) from t group by rollup(k)", 3),
        ("select sum(v) from t group by grouping sets (())", 1),
        (
            "select count(v) from t where k is null group by rollup(k)",
            2,
        ),
        (
            "select count(*) from t group by rollup(k) having count(*) > 1 or count(*) < 0",
            1,
        ),
    ] {
        let got = match svc.execute(&token, sql) {
            Ok(out) => out.rows.len().to_string(),
            Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
        };
        if got != rows.to_string() {
            wrong = format!("{wrong}\n{sql}\n  expected {rows} rows\n  got      {got}");
        }
    }
    let error = svc
        .execute(&token, "select count(*) from t group by rollup(k) having k")
        .unwrap_err();
    assert_eq!(error.error.code, "002034", "{}", error.error.message);
    assert!(wrong.is_empty(), "{wrong}");
}
