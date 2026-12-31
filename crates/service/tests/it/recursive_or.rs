//! A recursive query whose step joins by `OR`, with a column that is `NOT NULL`
//! in the anchor (#1269), as `CONNECT BY` with `OR` writes one.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_step_joined_by_or() {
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
        "create table h (id int, parent int, name varchar)",
        "insert into h values (1, null, 'a'), (2, 1, 'b'), (3, 1, 'c'), (4, null, 'd'), \
         (5, 4, 'e')",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let mut wrong = String::new();
    for (sql, expected) in [
        (
            "with recursive r as (select id, '' p from h where id = 1 union all \
             select h.id, r.p || h.name from r join h on r.id = h.parent or r.id = h.id - 3) \
             select id, p from r order by 1, 2",
            "1 ; 2 b; 3 c; 4 d; 5 be; 5 de",
        ),
        (
            "select id, level from h start with id = 1 connect by prior id = parent \
             or prior id = id - 3 order by id, level",
            "1 1; 2 2; 3 2; 4 2; 5 3; 5 3",
        ),
        (
            "select id, sys_connect_by_path(name, '/') from h start with id = 1 \
             connect by prior id = parent or prior id = id - 3 order by 1, 2",
            "1 /a; 2 /a/b; 3 /a/c; 4 /a/d; 5 /a/b/e; 5 /a/d/e",
        ),
    ] {
        let got = match svc.execute(&token, sql) {
            Ok(out) => {
                let cell = |v: &Value| match v {
                    Value::Text(text) => text.clone(),
                    Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                    other => format!("{other:?}"),
                };
                let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join(" ");
                out.rows.iter().map(row).collect::<Vec<_>>().join("; ")
            }
            Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
        };
        if got != expected {
            wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got      {got}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}
