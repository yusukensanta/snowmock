//! A `BOOLEAN` compared with a string (#768), as recorded on Snowflake
//! 2026-12-26: a letter for each of the four rows, `t`, `f` or `-` for NULL.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const RECORDED: [(&str, &str); 35] = [
    ("b = 'true'", "tf-t"),
    ("'true' = b", "tf-t"),
    ("b = 'YES'", "tf-t"),
    ("b = ' f '", "ft-f"),
    ("b <> 'off'", "tf-t"),
    ("b < '1'", "ft-f"),
    ("b > '0'", "tf-t"),
    ("b >= 'n'", "tt-t"),
    ("b = 'abc'", "100037"),
    ("'abc' = b", "ff-f"),
    ("b = ''", "100037"),
    ("b = '2'", "100037"),
    ("b = 'tr'", "100037"),
    ("b = s", "tt-f"),
    ("s = b", "tf-f"),
    ("b is not distinct from s", "tttf"),
    ("b is distinct from s", "ffft"),
    ("b in ('true', 'x')", "100037"),
    ("b in ('false')", "ft-f"),
    ("b not in ('y')", "ft-f"),
    ("'true' in (b, false)", "tf-t"),
    ("'abc' in (b)", "ff-f"),
    ("b between 'false' and 'true'", "tt-t"),
    ("case b when 'yes' then true else false end", "tfft"),
    ("case 'yes' when b then true else false end", "ffff"),
    ("equal_null(b, 'on')", "tfft"),
    ("decode(b, 't', true, false)", "tfft"),
    ("b in (select s from t)", "tt-t"),
    ("s in (select b from t)", "t---"),
    ("b = any (select 'true')", "tf-t"),
    ("b = (select 'true')", "tf-t"),
    ("b = null", "----"),
    ("s = true", "tf-f"),
    ("b = iff(id > 0, 'true', 'false')", "tf-t"),
    ("lower('TRUE') = b", "tf-t"),
];

fn session() -> (Service, String) {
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
        "create table t (id int, b boolean, s varchar)",
        "insert into t values (1, true, 'true'), (2, false, ' N '), (3, null, null), \
         (4, true, 'off')",
    ] {
        svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    }
    (svc, token)
}

#[test]
fn as_recorded() {
    let (svc, token) = session();
    let mut wrong = String::new();
    for (condition, recorded) in RECORDED {
        let sql = format!("select ({condition})::varchar from t order by id");
        let got = match svc.execute(&token, &sql) {
            Ok(out) => out
                .rows
                .iter()
                .map(|row| match &row[0] {
                    Value::Text(text) => text[..1].to_string(),
                    _ => "-".to_string(),
                })
                .collect(),
            Err(e) if e.error.code.starts_with("SNOWMOCK") => e.error.message,
            Err(e) => e.error.code,
        };
        if got != recorded {
            writeln!(wrong, "{condition}: {got}, recorded {recorded}").unwrap();
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// Rows that another condition excludes don't fail, and joins and `PIVOT`.
#[test]
fn in_statements() {
    let (svc, token) = session();
    for (sql, rows) in [
        ("select id from t where b = 'true'", 2),
        ("select id from t where b = 'abc' and id > 99", 0),
        ("select 1 from t p join t q on p.b = q.s", 4),
    ] {
        let out = svc.execute(&token, sql).map(|o| o.rows.len());
        assert_eq!(out.map_err(|e| e.error), Ok(rows), "{sql}");
    }
    let pivot = "select \"'true'\"::varchar, \"'yes'\"::varchar from (select id, b, 1 v from t) \
                 pivot (sum(v) for b in ('true', 'yes')) order by id";
    let out = svc.execute(&token, pivot).map_err(|e| e.error).unwrap();
    let text = |v: &str| Value::Text(v.into());
    assert_eq!(
        out.rows,
        [
            [text("1"), Value::Null],
            [Value::Null, Value::Null],
            [Value::Null, Value::Null],
            [text("1"), Value::Null],
        ]
    );
}

/// A string column beside a boolean value of a `PIVOT` is read as a boolean.
#[test]
fn pivot_of_strings_by_booleans() {
    let (svc, token) = session();
    let sql = "select \"TRUE\"::varchar, \"FALSE\"::varchar from (select id, s, 1 v from t) \
               pivot (sum(v) for s in (true, false)) order by id";
    let out = svc.execute(&token, sql).map_err(|e| e.error).unwrap();
    let one = Value::Text("1".into());
    assert_eq!(
        out.rows,
        [
            [one.clone(), Value::Null],
            [Value::Null, one.clone()],
            [Value::Null, Value::Null],
            [Value::Null, one],
        ]
    );
}
