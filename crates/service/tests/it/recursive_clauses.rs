//! A `WITH` query that doesn't read itself keeps its `ORDER BY`, `LIMIT` and `WITH`
//! beside a recursive one (#1159), against a model of the rows. Snowflake's answers
//! for such statements were recorded 2026-12-28.
//!
//! CI runs one statement in 17. For all of them:
//!
//! ```sh
//! SNOWMOCK_CLAUSES=1 cargo test -p snowmock-service --test it recursive_clauses
//! ```

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The body of the `WITH` query `o`, without its clauses, and its rows.
const BODIES: [(&str, &[i64]); 9] = [
    (
        "select 2 x union all select 3 union all select 1",
        &[2, 3, 1],
    ),
    ("select 2 x union select 3 union select 2", &[2, 3]),
    ("select 2 x union all by name select 1 x", &[2, 1]),
    (
        "(select 2 x union all select 3) union all select 3",
        &[2, 3, 3],
    ),
    (
        "select column1 x from values (1), (2), (3) except select 2",
        &[1, 3],
    ),
    (
        "select column1 x from values (1), (2), (3) intersect select 3",
        &[3],
    ),
    ("select column1 x from values (1), (3), (2)", &[1, 3, 2]),
    (
        "with a as (select 4 v) select v x from a union all select v + 1 from a",
        &[4, 5],
    ),
    (
        "select column1 x from values (1), (2) union all select column1 from values (3)",
        &[1, 2, 3],
    ),
];

/// A clause after a body, and what it leaves of its rows.
type Clause = (&'static str, fn(&mut Vec<i64>));

fn descending(rows: &mut [i64]) {
    rows.sort_unstable_by(|a, b| b.cmp(a));
}

fn cut(rows: &mut Vec<i64>, offset: usize, limit: usize) {
    *rows = rows.iter().copied().skip(offset).take(limit).collect();
}

const CLAUSES: [Clause; 7] = [
    ("", |_| {}),
    (" order by 1", |_| {}),
    (" order by 1 desc limit 1", |r| {
        descending(r);
        cut(r, 0, 1);
    }),
    (" order by x limit 2 offset 1", |r| {
        r.sort_unstable();
        cut(r, 1, 2);
    }),
    (" order by x desc fetch first 2 rows only", |r| {
        descending(r);
        cut(r, 0, 2);
    }),
    (" order by x offset 1 rows fetch next 1 rows only", |r| {
        r.sort_unstable();
        cut(r, 1, 1);
    }),
    (" order by -x limit 2", |r| {
        descending(r);
        cut(r, 0, 2);
    }),
];

const RECURSION: &str = "r(n) as (select 1 union all select n + 1 from r where n < 2)";

/// The statement and its rows.
fn statement(
    body: usize,
    clause: usize,
    list: bool,
    context: usize,
    reader: usize,
) -> (String, Vec<Vec<i64>>) {
    let (body, rows) = BODIES[body];
    let (clause, apply) = CLAUSES[clause];
    let mut rows = rows.to_vec();
    apply(&mut rows);
    let list = if list { "(x)" } else { "" };
    let o = format!("o{list} as ({body}{clause})");
    let (with, has_r) = match context {
        0 => (format!("with recursive {o}"), false),
        1 => (format!("with recursive {RECURSION}, {o}"), true),
        2 => (format!("with {o}, {RECURSION}"), true),
        3 => (format!("with recursive {o}, {RECURSION}"), true),
        _ => (format!("with {o}"), false),
    };
    rows.sort_unstable();
    let one = |r: &[i64]| r.iter().map(|&v| vec![v]).collect::<Vec<_>>();
    let (select, mut expected) = match reader {
        0 => ("select x from o".to_string(), one(&rows)),
        1 => (
            "select count(*) from o".to_string(),
            vec![vec![i64::try_from(rows.len()).unwrap()]],
        ),
        2 => ("select * from (select * from o)".to_string(), one(&rows)),
        3 => {
            let (other, more): (&str, Vec<i64>) = if has_r {
                ("select x, n from o, r", vec![1, 2])
            } else {
                ("select o.x, p.x from o, o p", rows.clone())
            };
            let pairs = rows
                .iter()
                .flat_map(|&a| more.iter().map(move |&b| vec![a, b]));
            (other.to_string(), pairs.collect())
        }
        _ => {
            let mut kept: Vec<i64> = (1..=5).filter(|v| rows.contains(v)).collect();
            kept.sort_unstable();
            (
                "select column1 from values (1), (2), (3), (4), (5) \
                 where column1 in (select x from o)"
                    .to_string(),
                one(&kept),
            )
        }
    };
    expected.sort_unstable();
    (format!("{with} {select}"), expected)
}

#[test]
fn clauses_of_a_with_query_beside_a_recursive_one() {
    let every = std::env::var("SNOWMOCK_CLAUSES").map_or(17, |n| n.parse().unwrap());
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
    let mut all = Vec::new();
    for body in 0..BODIES.len() {
        for clause in 0..CLAUSES.len() {
            for list in [false, true] {
                for context in 0..5 {
                    for reader in 0..5 {
                        all.push((body, clause, list, context, reader));
                    }
                }
            }
        }
    }
    let mut wrong = Vec::new();
    for &(body, clause, list, context, reader) in all.iter().step_by(every) {
        let (sql, expected) = statement(body, clause, list, context, reader);
        let got = svc.execute(&token, &sql).map(|out| {
            let number = |v: &Value| match v {
                Value::Number {
                    unscaled, scale: 0, ..
                } => i64::try_from(*unscaled).unwrap(),
                other => panic!("{sql}: {other:?}"),
            };
            let mut rows: Vec<Vec<i64>> = out
                .rows
                .iter()
                .map(|row| row.iter().map(number).collect())
                .collect();
            rows.sort_unstable();
            rows
        });
        match got {
            Ok(rows) if rows == expected => {}
            Ok(rows) => wrong.push(format!("{sql}\n  got {rows:?}\n  want {expected:?}")),
            Err(e) => wrong.push(format!("{sql}\n  {}", e.error)),
        }
    }
    wrong.sort_by_key(String::len);
    let count = wrong.len();
    wrong.truncate(5);
    assert!(wrong.is_empty(), "{count}:\n{}", wrong.join("\n"));
}
