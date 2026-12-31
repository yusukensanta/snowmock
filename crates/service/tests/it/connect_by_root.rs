//! `CONNECT_BY_ROOT` in a query without `CONNECT BY` (recorded 2026-12-31).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The column names and the rows that `sql` gives, or the error's code.
fn run(sql: &str) -> Result<(Vec<String>, Vec<Vec<String>>), String> {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("root".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for setup in [
        "create database d",
        "create table t (id int, name varchar)",
        "insert into t values (1, 'a'), (2, 'b')",
        "create view v as select connect_by_root name from t",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    let out = svc.execute(&token, sql).map_err(|e| e.error.code)?;
    let names = out.columns.iter().map(|c| c.name.clone()).collect();
    let rows = out
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|value| match value {
                    Value::Number { unscaled, .. } => unscaled.to_string(),
                    Value::Text(text) => text.clone(),
                    other => format!("{other:?}"),
                })
                .collect()
        })
        .collect();
    Ok((names, rows))
}

fn strings(rows: &[&[&str]]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect()
}

#[test]
fn an_item_of_it_is_the_column() {
    let (names, rows) = run(
        "select id, connect_by_root name, connect_by_root ((name)), \
         connect_by_root t.name as q, connect_by_root \"ID\" from t order by 1",
    )
    .unwrap();
    assert_eq!(names, ["ID", "NAME", "NAME", "Q", "ID"]);
    assert_eq!(
        rows,
        strings(&[&["1", "a", "a", "a", "1"], &["2", "b", "b", "b", "2"]])
    );
}

#[test]
fn it_is_read_so_in_subqueries_groups_and_views() {
    for sql in [
        "select * from (select connect_by_root name from t) order by 1",
        "with c as (select connect_by_root name from t) select * from c order by 1",
        "select connect_by_root name from t group by 1 order by 1",
        "select distinct connect_by_root name from t order by 1",
        "select * from v order by 1",
    ] {
        let (names, rows) = run(sql).unwrap();
        assert_eq!(names, ["NAME"], "{sql}");
        assert_eq!(rows, strings(&[&["a"], &["b"]]), "{sql}");
    }
    let (_, rows) = run("select id + 10 as a, connect_by_root a from t order by 1").unwrap();
    assert_eq!(rows, strings(&[&["11", "11"], &["12", "12"]]));
}

#[test]
fn a_name_that_is_no_column_is_unknown() {
    assert_eq!(
        run("select connect_by_root nope from t").unwrap_err(),
        "000904"
    );
}

#[test]
fn anywhere_else_it_stays_refused() {
    // Snowflake refuses these too.
    for sql in [
        "select connect_by_root name || 'x' from t",
        "select upper(connect_by_root name) from t",
        "select connect_by_root (id + 1) from t",
        "select connect_by_root current_user from t",
        "select id from t where connect_by_root name = 'a'",
        "select id from t order by connect_by_root name",
    ] {
        assert!(run(sql).is_err(), "{sql}");
    }
}
