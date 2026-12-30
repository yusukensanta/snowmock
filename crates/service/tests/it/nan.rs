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

/// `ASOF JOIN` with `FLOAT` keys (#1300), as recorded on Snowflake 2026-12-30:
/// `NaN` matches `NaN` and `-0` matches `0`, NULL matches nothing, and a
/// `NUMBER` beside a `FLOAT` is compared as one.
#[test]
fn asof_join_on_a_float() {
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
        "create table l (t int, k float, i int)",
        "insert into l select column1, column2::float, column3 from values (10, '1.5', 1), \
         (20, 'NaN', 2), (30, null, 3), (40, '0', 4), (50, 'inf', 5)",
        "create table r (t int, k float, v varchar)",
        "insert into r select column1, column2::float, column3 from values (5, '1.5', 'a'), \
         (6, 'NaN', 'n'), (7, null, 'c'), (8, '-0', 'z'), (9, 'inf', 'p')",
        // A `NUMBER` beside a `FLOAT`: 2^53+1 and 2^53 are one `FLOAT`.
        "create table ln (t int, k int)",
        "insert into ln values (10, 9007199254740993)",
        "create table rf (t int, k float, v varchar)",
        "insert into rf select 5, '9007199254740992'::float, 'big'",
        "insert into rf select 6, 'NaN'::float, 'nan'",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let asof = "from l asof join r match_condition (l.t >= r.t)";
    let mut wrong = String::new();
    for (sql, expected) in [
        (
            format!("select r.v {asof} on l.k = r.k order by l.t"),
            "a; n; NULL; z; p",
        ),
        (
            format!("select r.v {asof} using (k) order by l.t"),
            "a; n; NULL; z; p",
        ),
        (
            "select b.v from ln a asof join (select 5 t, '9007199254740992'::float k, 'u' v) b \
             match_condition (a.t >= b.t) using (k)"
                .to_owned(),
            "u",
        ),
        // `inf - inf` is a computed `NaN`.
        (
            format!("select r.v {asof} on l.k - l.k = r.k order by l.t"),
            "z; n; NULL; z; n",
        ),
        (
            format!("select r.v {asof} on l.i = r.k order by l.t"),
            "NULL; NULL; NULL; NULL; NULL",
        ),
        (
            "select b.v from ln a asof join rf b match_condition (a.t >= b.t) on a.k = b.k".to_owned(),
            "big",
        ),
        (
            "select b.v from ln a asof join rf b match_condition (a.k >= b.k)".to_owned(),
            "big",
        ),
        (
            "select b.v from ln a asof join rf b match_condition (a.k > b.k)".to_owned(),
            "NULL",
        ),
        (
            "select b.v from ln a asof join rf b match_condition (a.k <= b.k)".to_owned(),
            "big",
        ),
        (
            "select b.v from (select 10 i) a asof join (select 'NaN'::float k, 'n' v) b match_condition (a.i <= b.k)".to_owned(),
            "n",
        ),
    ] {
        let got = match svc.execute(&token, &sql) {
            Ok(out) => {
                let cell = |v: &Value| match v {
                    Value::Null => "NULL".into(),
                    Value::Text(text) => text.clone(),
                    other => format!("{other:?}"),
                };
                let rows = out.rows.iter().map(|r| cell(&r[0]));
                rows.collect::<Vec<_>>().join("; ")
            }
            Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
        };
        if got != expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
