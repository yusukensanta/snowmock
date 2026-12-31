//! `ORDER BY` after `CONNECT BY` reads the result, and the columns that `WHERE`
//! and `CONNECT BY` read (recorded 2026-12-31).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The column names and the rows that `sql` gives, or the error's code.
fn run(sql: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("order".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for setup in [
        "create database d",
        "create table h (id int, parent int, name varchar)",
        "insert into h values (1, null, 'root'), (2, 1, 'c'), (3, 1, 'b'), (4, 2, 'a')",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    let out = svc.execute(&token, sql).map_err(|e| e.error.code)?;
    let names = out.columns.iter().map(|c| c.name.clone()).collect();
    // The first column of each row.
    let rows = out
        .rows
        .iter()
        .map(|row| match &row[0] {
            Value::Number { unscaled, .. } => unscaled.to_string(),
            Value::Text(text) => text.split_whitespace().collect(),
            other => format!("{other:?}"),
        })
        .collect();
    Ok((names, rows))
}

const BY: &str = "start with id = 1 connect by parent = prior id";

#[test]
fn it_reads_a_column_that_the_conditions_read() {
    for (sql, names, rows) in [
        (
            format!("select name from h {BY} order by id desc"),
            vec!["NAME"],
            vec!["a", "b", "c", "root"],
        ),
        (
            format!("select name from h {BY} order by parent desc nulls last, id desc"),
            vec!["NAME"],
            vec!["a", "b", "c", "root"],
        ),
        (
            format!("select name from h {BY} order by id * -1"),
            vec!["NAME"],
            vec!["a", "b", "c", "root"],
        ),
        (
            format!("select id from h where name <> 'zz' {BY} order by name"),
            vec!["ID"],
            vec!["4", "3", "2", "1"],
        ),
        (
            format!("select id from h where name <> 'zz' {BY} order by upper(name) desc"),
            vec!["ID"],
            vec!["1", "2", "3", "4"],
        ),
        (
            format!("select id from h {BY} and prior name <> 'zz' order by name desc"),
            vec!["ID"],
            vec!["1", "2", "3", "4"],
        ),
        (
            format!("select h.name from h where h.name <> 'zz' {BY} order by upper(name)"),
            vec!["NAME"],
            vec!["a", "b", "c", "root"],
        ),
        (
            format!("select * exclude name from h where name <> 'zz' {BY} order by name"),
            vec!["ID", "PARENT"],
            vec!["4", "3", "2", "1"],
        ),
        (
            format!("select level as l from h {BY} order by id desc"),
            vec!["L"],
            vec!["3", "2", "2", "1"],
        ),
    ] {
        let out = run(&sql).unwrap_or_else(|code| panic!("{code}: {sql}"));
        assert_eq!(out.0, names, "{sql}");
        assert_eq!(out.1, rows, "{sql}");
    }
}

#[test]
fn it_reads_one_behind_a_star_in_a_call() {
    let (names, rows) = run(&format!(
        "select object_construct(h.*) as o from h as h {BY} order by id desc"
    ))
    .unwrap();
    assert_eq!(names, ["O"]);
    assert_eq!(rows[0], r#"{"ID":4,"NAME":"a","PARENT":2}"#);
    let (names, rows) = run(&format!(
        "select object_construct(* exclude id) as o from h {BY} order by id desc"
    ))
    .unwrap();
    assert_eq!(names, ["O"]);
    assert_eq!(rows[0], r#"{"NAME":"a","PARENT":2}"#);
}

#[test]
fn it_reads_no_other_column() {
    for sql in [
        format!("select id from h {BY} order by name"),
        format!("select upper(name) as u from h {BY} order by name"),
        format!("select sys_connect_by_path(name, '/') as p from h {BY} order by name"),
        format!("select object_construct(*) as o from h {BY} order by name"),
        format!("select name as n from h {BY} order by id, name"),
        "select id from h start with name = 'root' connect by parent = prior id order by name"
            .to_string(),
        format!("select id from h {BY} order by level"),
        format!("select h.name from h {BY} order by h.id"),
    ] {
        assert_eq!(run(&sql).unwrap_err(), "000904", "{sql}");
    }
}

#[test]
fn what_ran_still_runs() {
    for (sql, names) in [
        (
            format!("select * exclude (id, parent, name), * from h {BY} order by id"),
            vec!["ID", "PARENT", "NAME"],
        ),
        (
            format!(
                "select * exclude (parent, name), * exclude (id, parent) from h {BY} order by id"
            ),
            vec!["ID", "NAME"],
        ),
        (
            format!(
                "select id from h where datediff(day, current_date, current_date) = 0 {BY} \
                 order by dateadd(day, id, current_date)"
            ),
            vec!["ID"],
        ),
        (
            format!(
                "select id from h where time_slice(current_date, 1, day) is not null {BY} \
                 order by time_slice(current_date, 1, day), id"
            ),
            vec!["ID"],
        ),
    ] {
        let out = run(&sql).unwrap_or_else(|code| panic!("{code}: {sql}"));
        assert_eq!(out.0, names, "{sql}");
    }
}
