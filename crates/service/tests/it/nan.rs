//! One `NaN` (#794): `'NaN'::FLOAT`, `inf - inf` and `inf * 0` are one value,
//! larger than every number (recorded on Snowflake 2026-12-26).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn computed_nans_are_one_value() {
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
        "create table n (x float, k int)",
        "insert into n select 'NaN'::float, 1",
        "insert into n select 'inf'::float - 'inf'::float, 2",
        "insert into n select -('NaN'::float), 3",
        "insert into n select 'inf'::float * 0, 4",
        "insert into n select 1.0, 5",
        "create table i (p float, q float, k int)",
        "insert into i select 'inf'::float, 'inf'::float, 1",
        "insert into i select 'NaN'::float, 1, 2",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let mut wrong = String::new();
    for (sql, expected) in [
        ("select count(*) from n group by x order by 1", "1; 4"),
        ("select count(distinct x) from n", "2"),
        ("select count(*) from (select distinct x from n)", "2"),
        ("select count(*) from n a join n b on a.x = b.x", "17"),
        ("select k from n order by x, k", "5; 1; 2; 3; 4"),
        ("select min(x)::varchar from n", "1"),
        ("select count(*) from i group by p - q", "2"),
        (
            "select count(*) from (select p - q as y from i) group by y",
            "2",
        ),
        ("select count(*) from i where p - q > 0", "2"),
        ("select sum(k) from i group by -(p - q)", "3"),
        (
            "select count(*) from n group by rollup(x * 1) order by 1",
            "1; 4; 5",
        ),
        (
            "select count(*) from n group by cube(-x) order by 1",
            "1; 4; 5",
        ),
        (
            "select count(*) from n group by grouping sets ((x + 1), (k)) order by 1",
            "1; 1; 1; 1; 1; 1; 4",
        ),
        (
            "select grouping(x + 1) from n group by rollup(x + 1) order by 1",
            "0; 0; 1",
        ),
        (
            "select sum(k * x) from n where k = 5 group by rollup(x + x) order by 1",
            "Float(5.0); Float(5.0)",
        ),
        (
            "select (x + 1) * 2 from n where k = 5 group by rollup(x + 1) order by 1",
            "Float(4.0); Null",
        ),
    ] {
        let got = match svc.execute(&token, sql) {
            Ok(out) => {
                let cell = |row: &Vec<Value>| match &row[0] {
                    Value::Number { unscaled, .. } => unscaled.to_string(),
                    Value::Text(text) => text.clone(),
                    other => format!("{other:?}"),
                };
                out.rows.iter().map(cell).collect::<Vec<_>>().join("; ")
            }
            Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
        };
        if got != expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
