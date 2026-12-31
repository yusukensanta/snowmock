//! `PRIOR` inside brackets in `CONNECT BY` (#1269), as recorded on Snowflake
//! 2026-12-31.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn prior_in_brackets() {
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
        "create table h (id int, parent int, name varchar, prior int)",
        "insert into h values (1, null, 'a', 7), (2, 1, 'b', 7), (3, 1, 'c', 7), \
         (4, 2, 'd', 7), (5, null, 'e', 7)",
        "create view w as select id, level l from h start with id = 1 \
         connect by (parent = prior id and name <> 'c')",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
    let answer = |sql: &str| match svc.execute(&token, sql) {
        Ok(out) => {
            let cell = |v: &Value| match v {
                Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                other => format!("{other:?}"),
            };
            let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join(":");
            out.rows.iter().map(row).collect::<Vec<_>>().join(",")
        }
        Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
    };
    let all = "1:1,2:2,3:2,4:3";
    let mut wrong = String::new();
    for (by, expected) in [
        ("(parent = prior id and name <> 'c')", "1:1,2:2,4:3"),
        (
            "parent = prior id and (prior name <> 'b' or id < 3)",
            "1:1,2:2,3:2",
        ),
        (
            "(parent = prior id) or (prior id = 4 and id = 5)",
            "1:1,2:2,3:2,4:3,5:4",
        ),
        ("((parent = (prior id)))", all),
        ("parent = (prior id + 0)", all),
        ("(prior id) = parent", all),
        ("(parent = prior id and prior prior = 7)", all),
        ("(parent = prior h.id)", all),
        ("(parent = prior \"ID\")", all),
        ("parent = prior id and iff(prior id > 1, true, id > 0)", all),
        ("(parent = prior id::int)", all),
        (
            "parent = prior id and coalesce(prior name, 'z') <> 'b'",
            "1:1,2:2,3:2",
        ),
        ("(parent = -prior id * -1)", all),
    ] {
        let sql =
            format!("select id, level from h start with id = 1 connect by {by} order by id, level");
        let got = answer(&sql);
        if got != expected {
            wrong = format!("{wrong}\n{by}\n  expected {expected}\n  got      {got}");
        }
    }
    assert_eq!(answer("select * from w order by id"), "1:1,2:2,4:3");
    // A column named `prior` is one, also after the clause.
    let tree = "select id, prior from h start with id = 1 connect by parent = prior id";
    for sql in [
        format!("{tree} order by cast(prior as int), id"),
        format!("{tree} and (cast(prior as int) = 7) order by id"),
        format!("{tree} and (cast(h.prior as int) = 7) order by id"),
        format!("{tree} and (case when id > 0 then prior else 0 end) = 7 order by id"),
    ] {
        assert_eq!(answer(&sql), "1:7,2:7,3:7,4:7", "{sql}");
    }
    assert!(wrong.is_empty(), "{wrong}");
}
