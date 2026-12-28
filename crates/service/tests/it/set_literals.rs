//! A literal that a `UNION` branch reads through subqueries and CTEs has the
//! type it has written in the branch (#231), as Snowflake does (recorded
//! 2026-12-28).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const LITERALS: [&str; 7] = ["1", "-12", "100", "'2'", "'2.50'", "null", "1.5"];

/// Branches that give the literal `{l}` as `x`.
const WRAPPED: [&str; 8] = [
    "select x from (select {l} x)",
    "select x from (select x from (select {l} x))",
    "select * from (select {l} x)",
    "select x from (select {l} x) where 1 = 1",
    "select x from (select {l} x order by 1 limit 1)",
    "select x from (select distinct {l} x)",
    "with a as (select {l} x) select x from a",
    "select t.x from (select {l} x) t",
];

const OTHERS: [&str; 5] = ["1", "1.5", "2.25", "'3'", "null"];

#[test]
fn a_literal_keeps_its_digits_through_subqueries() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let answer = |sql: &str| match svc.execute(&token, sql) {
        Ok(out) => {
            let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
            let mut rows: Vec<String> = out.rows.iter().map(|r| format!("{r:?}")).collect();
            rows.sort_unstable();
            format!("{types:?} {rows:?}")
        }
        Err(e) => format!("ERR {}", e.error.code),
    };
    let mut wrong = Vec::new();
    for literal in LITERALS {
        for wrapped in WRAPPED {
            for other in OTHERS {
                // Two texts, or a text and a `NULL`, make a column of texts,
                // whose length isn't this test's.
                let numeric = |l: &str| !l.starts_with('\'') && l != "null";
                if !numeric(literal) && !numeric(other) {
                    continue;
                }
                let wrapped = wrapped.replace("{l}", literal);
                let sql = format!("{wrapped} union all select {other}");
                let same = format!("select {literal} x union all select {other}");
                let (got, want) = (answer(&sql), answer(&same));
                if got != want {
                    wrong.push(format!("{sql}\n  got {got}\n  want {want}"));
                }
            }
        }
    }
    let count = wrong.len();
    wrong.truncate(6);
    assert!(wrong.is_empty(), "{count}:\n{}", wrong.join("\n"));
}
