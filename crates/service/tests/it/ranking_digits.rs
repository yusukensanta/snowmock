//! `ROW_NUMBER`, `RANK`, `DENSE_RANK` and `NTILE` count with 18 digits, also in
//! what is computed from them (#1594), as recorded on Snowflake 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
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
    for sql in ["create database d", "use schema d.public"] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    (svc, token)
}

/// The name and type of each column of the table that `query` makes.
fn types(svc: &Service, token: &str, query: &str) -> Vec<String> {
    let create = format!("create or replace table r as {query}");
    if let Err(e) = svc.execute(token, &create) {
        panic!("{query}: {} {}", e.error.code, e.error.message);
    }
    let described = svc.execute(token, "desc table r");
    let text = |v: &Value| match v {
        Value::Text(text) => text.clone(),
        other => format!("{other:?}"),
    };
    let rows = described.unwrap().rows;
    rows.iter()
        .map(|row| format!("{} {}", text(&row[0]), text(&row[1])))
        .collect()
}

#[test]
fn ranks_in_arithmetic() {
    let (svc, token) = session();
    let query = "select row_number() over (order by 1) + 1 a, \
         rank() over (order by 1) * rank() over (order by 1) b, \
         dense_rank() over (order by 1) - 1 c, ntile(3) over (order by 1) + 1 d, \
         row_number() over (order by 1) * 1.5 e, -row_number() over (order by 1) f, \
         row_number() over (order by 1) / 3 g, least(rank() over (order by 1), 5) h, \
         coalesce(dense_rank() over (order by 1), 0) i, \
         iff(true, ntile(2) over (order by 1), 100) j, row_number() over (order by 1) k \
         from values (1), (2)";
    assert_eq!(
        types(&svc, &token, query),
        [
            "A NUMBER(19,0)",
            "B NUMBER(36,0)",
            "C NUMBER(19,0)",
            "D NUMBER(19,0)",
            "E NUMBER(20,1)",
            "F NUMBER(18,0)",
            "G NUMBER(24,6)",
            "H NUMBER(18,0)",
            "I NUMBER(18,0)",
            "J NUMBER(18,0)",
            "K NUMBER(18,0)",
        ]
    );
}

#[test]
fn ranks_of_a_subquery_and_their_values() {
    let (svc, token) = session();
    let query = "with q as (select row_number() over (order by v) rn, v \
         from values (1), (2) t(v)) \
         select sum(rn) a, max(rn) + 1 b, avg(rn) c, max(rn * v) d from q";
    assert_eq!(
        types(&svc, &token, query),
        [
            "A NUMBER(30,0)",
            "B NUMBER(19,0)",
            "C NUMBER(36,6)",
            "D NUMBER(19,0)",
        ]
    );
    let rows = svc.execute(
        &token,
        "select row_number() over (order by v) a, rank() over (order by v) b, \
         dense_rank() over (order by v) c, ntile(2) over (order by v) d \
         from values (1), (1), (2) t(v) order by a",
    );
    let numbers: Vec<Vec<i128>> = rows
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Value::Number { unscaled, scale: 0 } => *unscaled,
                    other => panic!("{other:?}"),
                })
                .collect()
        })
        .collect();
    assert_eq!(numbers, [[1, 1, 1, 1], [2, 1, 1, 1], [3, 3, 2, 2]]);
}
