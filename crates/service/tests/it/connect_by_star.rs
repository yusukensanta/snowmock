//! A `*` as an argument of a function beside `CONNECT BY` (recorded
//! 2026-12-31): it stands for the table's columns, not the hierarchy's own.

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
        user: Some("star".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for setup in [
        "create database d",
        "create table h (id int, parent int, name varchar)",
        "insert into h values (1, null, 'root'), (2, 1, 'a'), (3, 2, 'b')",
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
                    Value::Text(text) => text.split_whitespace().collect(),
                    other => format!("{other:?}"),
                })
                .collect()
        })
        .collect();
    Ok((names, rows))
}

const BY: &str = "start with id = 1 connect by parent = prior id";

#[test]
fn it_stands_for_the_columns_of_the_table() {
    let whole = r#"{"ID":2,"NAME":"a","PARENT":1}"#;
    let (names, rows) = run(&format!(
        "select object_construct(*), {{h.*}} as b, coalesce(object_construct(*), null) as d, {{* exclude (id, parent)}} as e \
         from h as h where id = 2 {BY}"
    ))
    .unwrap();
    assert_eq!(names, ["OBJECT_CONSTRUCT(*)", "B", "D", "E"]);
    assert_eq!(rows, [[whole, whole, whole, r#"{"NAME":"a"}"#]]);
}

#[test]
fn it_stands_for_them_beside_what_the_hierarchy_adds() {
    let (_, rows) = run(&format!(
        "select object_construct(*) as o, hash(*) = hash(id, parent, name) as same, \
         connect_by_root id as r, sys_connect_by_path(name, '/') as p, level as l from h {BY} order by l"
    ))
    .unwrap();
    let whole = r#"{"ID":3,"NAME":"b","PARENT":2}"#;
    assert_eq!(rows[2], [whole, "Boolean(true)", "1", "/root/a/b", "3"]);
}

#[test]
fn elsewhere_it_stays_refused() {
    for sql in [
        format!("select (select array_construct(*) from (select 9 z)) as q from h {BY}"),
        format!("select hash_agg(*) as q from h {BY}"),
        format!("select hash(*, 1) as q from h {BY}"),
        format!("select {{* ilike 'i%'}} as q from h {BY}"),
        "select object_construct(*) as o from h join h as g on g.id = h.id \
         start with h.id = 1 connect by h.parent = prior h.id"
            .to_string(),
    ] {
        assert_eq!(run(&sql).unwrap_err(), "SNOWMOCK-0001", "{sql}");
    }
}
