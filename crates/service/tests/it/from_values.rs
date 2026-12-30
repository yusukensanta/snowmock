//! `FROM a, VALUES (…)` without parentheses around the rows, as recorded on
//! Snowflake on 2026-12-30 (#1460).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn values_behind_a_comma_is_a_table() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_600_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("values".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let rows = |sql: &str| -> Vec<String> {
        let out = svc
            .execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error.message));
        out.rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .map(|cell| match cell {
                        Value::Text(text) => text.clone(),
                        Value::Number { unscaled, .. } => unscaled.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect();
                cells.join(" ")
            })
            .collect()
    };
    rows("create database d");
    rows("use schema d.public");
    rows("create table t(a int, s string) as select * from values (1,'x'),(3,'y')");
    for (sql, expected) in [
        (
            "select (s), column1 from t, values (1) order by 1",
            vec!["x 1", "y 1"],
        ),
        (
            "select * from t, values (10), (20) order by 1, 3",
            vec!["1 x 10", "1 x 20", "3 y 10", "3 y 20"],
        ),
        (
            "select * from t, values (10) as v(k), values (20) v2 order by 1",
            vec!["1 x 10 20", "3 y 10 20"],
        ),
        (
            "select * from t, values (10), (20) as v(k), lateral (select t.a + v.k as z) \
             order by 1, 3",
            vec!["1 x 10 11", "1 x 20 21", "3 y 10 13", "3 y 20 23"],
        ),
        (
            "select * from t, values (10), (20) join values (1) w on true order by 1, 3",
            vec!["1 x 10 1", "1 x 20 1", "3 y 10 1", "3 y 20 1"],
        ),
    ] {
        assert_eq!(rows(sql), expected, "{sql}");
    }
    // The items of a list are still named as they are written.
    let out = svc
        .execute(
            &token,
            "select a+1, (select max(column1) from t, values (1)) from t",
        )
        .unwrap();
    assert_eq!(out.columns[0].name, "A+1");
    rows("create view v as select (s), column1 from t, values (1)");
    assert_eq!(rows("select * from v order by 1"), ["x 1", "y 1"]);
    // Snowflake refuses a table behind rows without an alias.
    for sql in [
        "select * from t, values (10), t u",
        "select * from t, values (10), values (20)",
    ] {
        assert_eq!(svc.execute(&token, sql).unwrap_err().error.code, "001003");
    }
}
