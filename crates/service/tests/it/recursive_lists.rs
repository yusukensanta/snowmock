//! A column list after a recursive `WITH` query's reference to itself is ignored
//! (#1084), as Snowflake does (recorded 2026-12-28): each statement answers as it
//! does without the list.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The recursive part, with `{q}` for the reference's name and `{from}` for it.
const STEPS: [&str; 7] = [
    "select {q}.n + 1, {q}.k from {from} where {q}.n < 3",
    "select n + 1, k from {from} where n < 3",
    "select {q}.n + 1, {q}.k from {from} join (select 1 j) j on j.j = 1 where {q}.n < 3",
    "select {q}.n + 1, {q}.k from (select 1 j) j, {from} where {q}.n < 3",
    "select n + 1, {q}.* exclude n from {from} where n < 3",
    "select * replace (n + 1 as n) from {from} where n < 3",
    "select {q}.n + 1, k from {from} where k = 10 and {q}.n < 3",
];

const LISTS: [&str; 4] = ["(m)", "(m, p)", "(k, n)", "(m, p, q, z)"];

#[test]
fn a_column_list_after_the_self_reference_is_ignored() {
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
    let answer = |sql: &str| {
        svc.execute(&token, sql)
            .map(|out| {
                let columns: Vec<String> = out
                    .columns
                    .iter()
                    .map(|c| format!("{} {} {}", c.name, c.ty, c.nullable))
                    .collect();
                let mut rows: Vec<String> = out.rows.iter().map(|r| format!("{r:?}")).collect();
                rows.sort_unstable();
                format!("{columns:?} {rows:?}")
            })
            .map_err(|e| e.error.to_string())
    };
    let mut wrong = Vec::new();
    for step in STEPS {
        for (alias, q) in [("", "r"), (" x", "x"), (" as x", "x"), (" r", "r")] {
            for (anchor, columns) in [("select 1 n, 10 k", ""), ("select 1, 10", "(n, k)")] {
                for with in ["with", "with recursive"] {
                    let write = |list: &str| {
                        // A list needs an alias; without one it follows the name.
                        let from = format!("r{alias}{list}");
                        let step = step.replace("{from}", &from).replace("{q}", q);
                        format!("{with} r{columns} as ({anchor} union all {step}) select * from r")
                    };
                    let plain = write("");
                    let expected = answer(&plain);
                    assert!(
                        expected
                            .as_ref()
                            .is_ok_and(|a| a.matches("unscaled: 10,").count() == 3),
                        "{plain}: {expected:?}"
                    );
                    // A list takes an alias.
                    for list in LISTS.iter().take(if alias.is_empty() { 0 } else { 4 }) {
                        let sql = write(list);
                        let got = answer(&sql);
                        if got != expected {
                            wrong.push(format!("{sql}\n  got {got:?}\n  want {expected:?}"));
                        }
                    }
                }
            }
        }
    }
    // Its names name nothing.
    let sql = "with recursive r(n) as (select 1 union all select x.m + 1 from r x(m) \
               where x.n < 3) select * from r";
    let got = answer(sql);
    assert!(got.as_ref().is_err_and(|e| e.contains("000904")), "{got:?}");
    let count = wrong.len();
    wrong.truncate(5);
    assert!(wrong.is_empty(), "{count}:\n{}", wrong.join("\n"));
}
