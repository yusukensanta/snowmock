//! A column that the step of a recursive CTE only copies keeps the anchor's
//! type (#231), as recorded on Snowflake 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_copied_column_keeps_its_type() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let mut wrong = String::new();
    for (sql, expected) in [
        // Copied by name, with and without the CTE's.
        (
            "with recursive r (n, d, e) as (select 1, 1.5, 2.5::number(5,1) union all \
             select n + 1, d, r.e from r where n < 3) select * from r",
            "NUMBER(38,0) NUMBER(2,1) NUMBER(5,1)",
        ),
        // Without a column list, and through the table's alias.
        (
            "with recursive r as (select 1 as n, 1.5 as d union all \
             select n + 1, x.d from r as x where n < 3) select * from r",
            "NUMBER(38,0) NUMBER(2,1)",
        ),
        // Computed, or another column: as wide as before.
        (
            "with recursive r (n, d, e) as (select 1, 1.5, 2.5 union all \
             select n + 1, e, d + 1 from r where n < 3) select * from r",
            "NUMBER(38,0) NUMBER(38,1) NUMBER(38,1)",
        ),
        // A step that may give another value widens: one that reads the CTE
        // through a subquery, and after a `*` anchor.
        (
            "with recursive r (n, d) as (select 1, 1.5 union all \
             select x.n + 1, x.d * 100 from (select * from r where n < 3) x) select * from r",
            "NUMBER(38,0) NUMBER(38,1)",
        ),
        (
            "with recursive r (n, d, e) as (select t.*, 1.5 from (select 1::number(38,0) n, 2.5::number(38,1) d) t \
             union all select n + 1, d, e + 100.5 from r where n < 3) select * from r",
            "NUMBER(38,0) NUMBER(38,1) NUMBER(38,1)",
        ),
    ] {
        match svc.execute(&token, sql) {
            Ok(out) => {
                let got: Vec<String> = out
                    .columns
                    .iter()
                    .map(|c| match c.ty {
                        snowmock_core::SfType::Number { precision, scale } => {
                            format!("NUMBER({precision},{scale})")
                        }
                        ref other => other.to_string(),
                    })
                    .collect();
                let got = got.join(" ");
                if got != expected || out.rows.len() != 3 {
                    let rows: Vec<&Vec<Value>> = out.rows.iter().collect();
                    wrong = format!("{wrong}\n{sql}\n  expected {expected}\n  got {got} {rows:?}");
                }
            }
            Err(e) => wrong = format!("{wrong}\n{sql}\n  {} {}", e.error.code, e.error.message),
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// A string function of a CTE column has its own length in the step (#231):
/// `LEFT` and `SUBSTR` don't grow, `UPPER` does.
#[test]
fn a_shortened_string_does_not_grow() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let sql = "with recursive r (n, a, b, c) as (select 1, 'abc'::varchar(3), 'abc'::varchar(3), \
               'xy' union all select n + 1, left(a, 1), substr(b, 1, 2), upper(c) from r \
               where n < 3) select a, b, c from r";
    let out = svc.execute(&token, sql).unwrap();
    let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
    assert_eq!(types, ["VARCHAR(3)", "VARCHAR(3)", "VARCHAR(134217728)"]);
    assert_eq!(out.rows.len(), 3);
    // `LOWER` can grow, so it stays as long as can be.
    let sql = "with recursive r (n, s) as (select 1, 'İİİ'::varchar(3) union all \
               select n + 1, left(lower(s), 9) from r where n < 3) select s from r";
    let out = svc.execute(&token, sql).unwrap();
    assert_eq!(out.columns[0].ty.to_string(), "VARCHAR(134217728)");
}
