//! A correlated scalar subquery inside an aggregate or a `GROUP BY` key (#1076)
//! answers as it does computed in a subquery of `FROM`, which is Snowflake's
//! answer on the sample recorded 2026-12-28.
//!
//! CI runs one statement in 7. For all of them:
//!
//! ```sh
//! SNOWMOCK_SUBQUERIES=1 cargo test -p snowmock-service --test it subquery_in_aggregate
//! ```

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The subqueries, each over a row of `y`.
const SUBQUERIES: [&str; 10] = [
    "select max(a.id) from a where a.id = y.id",
    "select max(a.id) from a where false and a.id = y.id",
    "select count(*) from a where a.id = y.id",
    "select count(*) from a where a.id = y.id and a.id > 1",
    "select count(a.id) + 1 from a where a.id = y.q",
    "select sum(a.v) from a where a.id = y.id",
    "select min(a.v) from a where a.id <= y.id",
    "select max(a.name) from a where a.id = y.id",
    "select max(a.id) from a where a.id = y.id having count(*) > 0",
    "select max(a.id) from a where a.id = 1",
];

/// Statements with the subquery `{s}`, and the same with its value as `c`.
const SHAPES: [(&str, &str); 18] = [
    ("select max({s}) from y", "select max(c) from {t}"),
    (
        "select min({s}), count({s}) from y",
        "select min(c), count(c) from {t}",
    ),
    (
        "select count(distinct {s}), count(*) from y",
        "select count(distinct c), count(*) from {t}",
    ),
    (
        "select avg({s}), sum({s}), count(*) from y",
        "select avg(c), sum(c), count(*) from {t}",
    ),
    (
        "select {s} k, grouping({s}), count(*) from y group by rollup(k) order by 1, 2, 3",
        "select c k, grouping(c), count(*) from {t} group by rollup(c) order by 1, 2, 3",
    ),
    (
        "select max(coalesce({s}, y.r, y.q)) from y",
        "select max(coalesce(c, r, q)) from {t}",
    ),
    (
        "select q, max({s}), sum(r) from y group by q order by 1",
        "select q, max(c), sum(r) from {t} group by q order by 1",
    ),
    (
        "select count(*) from y group by {s} order by 1 desc limit 1",
        "select count(*) from {t} group by c order by 1 desc limit 1",
    ),
    (
        "select {s} k, count(*) from y group by {s} order by 1, 2",
        "select c k, count(*) from {t} group by c order by 1, 2",
    ),
    (
        "select {s} k, count(*) from y group by all order by 1, 2",
        "select c k, count(*) from {t} group by all order by 1, 2",
    ),
    (
        "select {s} k, count(*) from y group by k order by 1, 2",
        "select c k, count(*) from {t} group by k order by 1, 2",
    ),
    (
        "select {s} k, count(*) from y group by 1 order by 1, 2",
        "select c k, count(*) from {t} group by 1 order by 1, 2",
    ),
    (
        "select y.q from y group by y.q having max({s}) is not null order by 1",
        "select q from {t} group by q having max(c) is not null order by 1",
    ),
    (
        "select y.q from y group by y.q order by max({s}), 1",
        "select q from {t} group by q order by max(c), 1",
    ),
    (
        "select listagg({s}, ',') within group (order by y.id) from y",
        "select listagg(c, ',') within group (order by id) from {t}",
    ),
    (
        "select max({s}) + count(*), min({s}) from y where y.id is not null",
        "select max(c) + count(*), min(c) from {t} where id is not null",
    ),
    (
        "select (select max({s}) from y) from y order by 1",
        "select (select max(c) from {t}) from y order by 1",
    ),
    (
        "with o as (select max({s}) m from y) select m from o",
        "with o as (select max(c) m from {t}) select m from o",
    ),
];

/// A session with the tables `y` and `a`.
fn tables() -> (Service, String) {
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
    for setup in [
        "create database d",
        "use schema d.public",
        "create table y(id int, q int, r number(5,1))",
        "insert into y values (1,1,2.5), (2,3,null), (3,null,1), (1,3,0), (null,1,4)",
        "create table a(id int, v number(6,2), name varchar)",
        "insert into a values (1,1.5,'a'), (2,null,'b'), (2,7,null), (9,0,'z')",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    (svc, token)
}

#[test]
fn recorded_answers_over_a_subquery_in_an_aggregate() {
    let (svc, token) = tables();
    // Recorded on Snowflake over these rows.
    let rows = |sql: &str| {
        let out = svc.execute(&token, sql).unwrap();
        let text = |v: &Value| match v {
            Value::Null => "NULL".to_string(),
            Value::Text(text) => text.clone(),
            Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
            // None of them is negative.
            Value::Number { unscaled, scale } => {
                let one = 10_i128.pow(u32::from(*scale));
                let places = usize::from(*scale);
                format!("{}.{:0places$}", unscaled / one, unscaled % one)
            }
            other => format!("{other:?}"),
        };
        let row = |r: &Vec<Value>| r.iter().map(text).collect::<Vec<_>>().join(" ");
        out.rows.iter().map(row).collect::<Vec<_>>().join(", ")
    };
    for (sql, expected) in [
        (
            "select min((select count(*) from a where a.id = y.id and a.id > 1)), \
             count((select count(*) from a where a.id = y.id and a.id > 1)) from y",
            "0 5",
        ),
        (
            "select sum((select sum(a.v) from a where a.id = y.id)), \
             min((select sum(a.v) from a where a.id = y.id)), \
             max((select max(a.name) from a where a.id = y.id)) from y",
            "10.00 1.50 b",
        ),
        (
            "select count(distinct (select max(a.id) from a where a.id = y.id)), \
             max(coalesce((select max(a.id) from a where a.id = y.id), y.r, y.q)), \
             (select max((select count(*) from a where a.id = y.id)) from y) from y",
            "2 4.0 2",
        ),
        (
            "select (select count(*) from a where a.id = y.id and a.id > 1) k, count(*) \
             from y group by (select count(*) from a where a.id = y.id and a.id > 1) \
             order by 1, 2",
            "0 4, 2 1",
        ),
        (
            "select y.q from y group by y.q \
             order by max((select count(*) from a where a.id = y.id)), 1",
            "NULL, 1, 3",
        ),
        (
            "select listagg((select max(a.id) from a where a.id = y.id), ',') \
             within group (order by y.id) from y",
            "1,1,2",
        ),
        (
            "select percentile_disc(0.5) within group (order by \
             (select count(*) from a where a.id = y.id)), \
             max_by(y.id, (select count(*) from a where a.id = y.id)) from y",
            "1 2",
        ),
    ] {
        assert_eq!(rows(sql), expected, "{sql}");
    }
    // Snowflake refuses this one, and it fails here as before.
    let ordered = "select listagg(y.id, ',') within group \
                   (order by (select sum(a.v) from a where a.id = y.id)) from y";
    assert!(svc.execute(&token, ordered).is_err());
}

#[test]
fn a_subquery_in_an_aggregate_is_computed_for_each_row() {
    let every = std::env::var("SNOWMOCK_SUBQUERIES").map_or(7, |n| n.parse().unwrap());
    let (svc, token) = tables();
    let answer = |sql: &str| match svc.execute(&token, sql) {
        Ok(out) => {
            let types: Vec<String> = out
                .columns
                .iter()
                .map(|c| format!("{} {}", c.ty, c.nullable))
                .collect();
            let rows: Vec<String> = out.rows.iter().map(|r| format!("{r:?}")).collect();
            format!("{types:?} {rows:?}")
        }
        // Which value an error names depends on the order of the rows.
        Err(e) => format!("ERR {}", e.error.code),
    };
    let all: Vec<(&str, &str, &str)> = SUBQUERIES
        .iter()
        .flat_map(|s| SHAPES.iter().map(move |(got, want)| (*s, *got, *want)))
        .collect();
    let mut wrong = Vec::new();
    for (subquery, shape, same) in all.into_iter().step_by(every) {
        let subquery = format!("({subquery})");
        let sql = shape.replace("{s}", &subquery);
        let table = format!("(select y.*, {subquery} c from y) y");
        let same = same.replace("{t}", &table);
        let (got, want) = (answer(&sql), answer(&same));
        if got != want {
            wrong.push(format!("{sql}\n  got {got}\n  want {want}"));
        }
    }
    let count = wrong.len();
    wrong.sort_by_key(String::len);
    wrong.truncate(6);
    assert!(wrong.is_empty(), "{count}:\n{}", wrong.join("\n"));
}
