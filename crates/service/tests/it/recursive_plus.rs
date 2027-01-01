//! A number with a plus sign in a recursive CTE's column counts in the column's
//! type (#1594), as recorded on Snowflake 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn signed_numbers_of_a_recursive_cte() {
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
        "create table r as with recursive r (a, b, c, d, e, k) as (\
         select +7, 7, +1.5, -(+7), +null, 1 \
         union all select +100, +(100), -(+2.25), +8, 5, k + 1 from r where k < 2) \
         select * from r",
    ] {
        if let Err(e) = svc.execute(&token, sql) {
            panic!("{sql}: {} {}", e.error.code, e.error.message);
        }
    }
    let text = |v: &Value| match v {
        Value::Text(text) => text.clone(),
        other => format!("{other:?}"),
    };
    let described = svc.execute(&token, "desc table r").unwrap();
    let types: Vec<String> = described
        .rows
        .iter()
        .map(|row| format!("{} {}", text(&row[0]), text(&row[1])))
        .collect();
    assert_eq!(
        types,
        [
            "A NUMBER(3,0)",
            "B NUMBER(3,0)",
            "C NUMBER(4,2)",
            "D NUMBER(2,0)",
            "E NUMBER(2,0)",
            "K NUMBER(38,0)",
        ]
    );
    let rows = svc.execute(&token, "select a, b, c, d, e from r order by k");
    let values: Vec<String> = rows
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .map(|v| match v {
                    Value::Number { unscaled, scale } => format!("{unscaled}e-{scale}"),
                    other => format!("{other:?}"),
                })
                .collect();
            cells.join(", ")
        })
        .collect();
    assert_eq!(
        values,
        [
            "7e-0, 7e-0, 150e-2, -7e-0, Null",
            "100e-0, 100e-0, -225e-2, 8e-0, 5e-0",
        ]
    );
}
