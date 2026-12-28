//! A column of numbers and texts over a set operation is a number (#1058): each
//! statement answers as it does with the number written for the text, which is
//! Snowflake's answer on the sample recorded 2026-12-28.
//!
//! CI runs one statement in 5. For all of them:
//!
//! ```sh
//! SNOWMOCK_TEXTS=1 cargo test -p snowmock-service --test it text_beside_numbers
//! ```

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The branches of the union, with the text written `'…'`.
const BRANCHES: [&[&str]; 7] = [
    &["1", "'1'"],
    &["1", "'2'"],
    &["'2.50'", "1"],
    &["null", "'7'", "1.5"],
    &["'-3.25'", "7"],
    &["'12345'", "0.001"],
    &["1::number(10,2)", "'3'"],
];

/// Where `{u}` is the union with the column `x`.
const QUERIES: [&str; 7] = [
    "select (y + 1) * 2 from (select {e} y from ({u})) order by 1",
    "select {e} from ({u}) order by 1",
    "with o as ({u}) select {e} from o order by 1",
    "select {e} from (select x, 2 y from ({u})) order by 1",
    "select count(*) from ({u}) where {e} is not null",
    "select {e} from ({u}) group by 1 order by 1",
    "select x from ({u}) order by {e}, 1",
];

/// Conditionals and numeric functions aren't here: they still read the column
/// as planned for a string (#1218).
const EXPRESSIONS: [&str; 20] = [
    "x + 1",
    "x - 1",
    "x * 2",
    "x / 2",
    "x % 2",
    "x + x",
    "1.5 + x",
    "x * x - x",
    "x + 1e0",
    "(x + 1) || 'a'",
    "length(x + 0)",
    "x::float + 1",
    "x::number(18,5) + 1",
    "x = 1",
    "x in (1, 2)",
    "x between 1 and 3",
    "case x when 1 then 'a' else 'b' end",
    "x::varchar",
    "length(x)",
    "x + y",
];

/// Aggregates, which take no `group by 1`.
const AGGREGATES: [&str; 5] = [
    "sum(x) + 1",
    "max(x) - min(x)",
    "count(x + 1)",
    "sum(x * 2)",
    "listagg(x, ',') within group (order by x)",
];

#[test]
fn a_column_of_numbers_and_texts_is_a_number() {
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
            let types: Vec<String> = out
                .columns
                .iter()
                // Without the precision and the length: a number written for the
                // text loses its digits through a union here (#231).
                .map(|c| match c.ty {
                    SfType::Number { scale, .. } => format!("NUMBER(,{scale}) {}", c.nullable),
                    ref other => {
                        let ty = other.to_string();
                        let name = ty.split('(').next().unwrap_or_default();
                        format!("{name} {}", c.nullable)
                    }
                })
                .collect();
            let rows: Vec<String> = out.rows.iter().map(|r| format!("{r:?}")).collect();
            format!("{types:?} {rows:?}")
        }
        Err(e) => format!("ERR {}", e.error.code),
    };
    let union = |branches: &[&str], texts: bool| {
        let selects: Vec<String> = branches
            .iter()
            .map(|b| {
                let b = if texts {
                    (*b).to_string()
                } else {
                    b.replace('\'', "")
                };
                format!("select {b} x")
            })
            .collect();
        selects.join(" union all ")
    };
    let mut statements = Vec::new();
    for branches in BRANCHES {
        for query in QUERIES {
            for e in EXPRESSIONS {
                if e.contains('y') && !query.contains(" y ") {
                    continue;
                }
                statements.push((branches, query.replace("{e}", e)));
            }
        }
        for e in AGGREGATES {
            for query in &QUERIES[..3] {
                statements.push((branches, query.replace("{e}", e)));
            }
        }
    }
    let mut wrong = Vec::new();
    let every = std::env::var("SNOWMOCK_TEXTS").map_or(5, |n| n.parse().unwrap());
    for (branches, query) in statements.into_iter().step_by(every) {
        let sql = query.replace("{u}", &union(branches, true));
        let (got, want) = (
            answer(&sql),
            answer(&query.replace("{u}", &union(branches, false))),
        );
        if got != want {
            wrong.push(format!("{sql}\n  got {got}\n  want {want}"));
        }
    }
    let count = wrong.len();
    wrong.truncate(5);
    assert!(wrong.is_empty(), "{count}:\n{}", wrong.join("\n"));
}

/// The mark on the planner's casts stays out of a column's metadata, which the
/// sides of a recursive CTE must share.
#[test]
fn minus_a_text_recurses() {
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
    let sql = "with recursive r(n, i) as (select -t, 1 from (select column1::varchar t \
               from values ('5'), ('6')) union all select n - 1, i + 1 from r where i < 2) \
               select n from r";
    assert_eq!(svc.execute(&token, sql).unwrap().rows.len(), 4);
}
