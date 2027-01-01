//! Forms of a hierarchy that Snowflake refuses and that ran here (#1269,
//! recorded 2026-12-31).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn answer(sql: &str) -> String {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("views".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for setup in [
        "create database d",
        "create table h (id int, parent int, name varchar)",
    ] {
        svc.execute(&token, setup).unwrap();
    }
    match svc.execute(&token, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => e.error.code,
    }
}

const BY: &str = "start with id = 1 connect by parent = prior id";

#[test]
fn a_view_fails_as_its_query_does() {
    for (code, sql) in [
        (
            "001003",
            "create view v as select id from h start with id = 1 connect by nocycle parent = prior id"
                .to_string(),
        ),
        (
            "001003",
            format!("create view v as select id from h {BY} group by id"),
        ),
        (
            "002139",
            format!("create view v as select max(sys_connect_by_path(name, '/')) c from h {BY}"),
        ),
    ] {
        assert_eq!(answer(&sql), code, "{sql}");
    }
}

#[test]
fn connect_by_root_takes_no_star() {
    for sql in [
        "select connect_by_root * from h".to_string(),
        "select id, connect_by_root * from h".to_string(),
        format!("select connect_by_root * from h {BY}"),
        format!("select connect_by_root h.* from h {BY}"),
    ] {
        assert_eq!(answer(&sql), "001003", "{sql}");
    }
}

#[test]
fn a_star_with_options_is_no_operand_of_connect_by_root() {
    let by_root = format!("from h {BY}");
    for (code, sql) in [
        // The star multiplies a column `CONNECT_BY_ROOT` by a column `EXCLUDE`.
        (
            "000904",
            "select connect_by_root * exclude name from h".to_string(),
        ),
        (
            "000904",
            "select connect_by_root * exclude (name) from h".to_string(),
        ),
        (
            "000904",
            format!("select connect_by_root * exclude name {by_root}"),
        ),
        (
            "000904",
            format!("create view v as select connect_by_root * exclude name {by_root}"),
        ),
        (
            "001003",
            "select connect_by_root * ilike 'n%' from h".to_string(),
        ),
        (
            "001003",
            format!("select connect_by_root * ilike 'n%' {by_root}"),
        ),
        (
            "001003",
            "create view v as select connect_by_root * ilike 'n%' from h".to_string(),
        ),
        (
            "001003",
            "select connect_by_root * replace (1 as id) from h".to_string(),
        ),
        (
            "001003",
            "select connect_by_root * rename (name as q) from h".to_string(),
        ),
        (
            "001003",
            format!("select connect_by_root h.* exclude name {by_root}"),
        ),
    ] {
        assert_eq!(answer(&sql), code, "{sql}");
    }
}

#[test]
fn connect_by_root_of_a_bracketed_star_is_no_function() {
    for sql in [
        "select connect_by_root (*) from h".to_string(),
        "select count(connect_by_root (*)) from h".to_string(),
        format!("select connect_by_root (*) from h {BY}"),
        format!("create view v as select connect_by_root (*) from h {BY}"),
    ] {
        assert_eq!(answer(&sql), "002139", "{sql}");
    }
}

#[test]
fn a_view_with_order_siblings_by_is_a_syntax_error() {
    for sql in [
        format!("create view v as select id from h {BY} order siblings by id"),
        "create view v as select id from h order siblings by id".to_string(),
        "create view v as select * from (select id from h Order Siblings By id)".to_string(),
        "create view v as select id from h union all select id from h order /* c */ siblings by id"
            .to_string(),
    ] {
        assert_eq!(answer(&sql), "001003", "{sql}");
    }
}

#[test]
fn a_column_of_the_word_still_multiplies() {
    let from = "from (select 2 as connect_by_root, 3 as exclude, 4 as rename)";
    for sql in [
        format!("select 1 {from} where connect_by_root * exclude > 1"),
        format!("select (connect_by_root * rename) {from}"),
        format!("select 1 {from} order by connect_by_root * exclude"),
    ] {
        assert_eq!(answer(&sql), "ok", "{sql}");
    }
}

#[test]
fn what_runs_on_snowflake_still_runs() {
    for sql in [
        format!("create view v as select id, sys_connect_by_path(name, '/') p from h {BY}"),
        format!("create view v as select max(level) l from (select level from h {BY})"),
        "select connect_by_root id from h".to_string(),
        "select 'connect_by_root *' as \"connect_by_root\" from h".to_string(),
        format!("select connect_by_root id r from h {BY}"),
        format!("select connect_by_root (id) r from h {BY}"),
        "create view v as select 'order siblings by' as t from h order by id".to_string(),
        "create view v as select id as siblings from h order by siblings".to_string(),
        "create view v as select id as \"ORDER\" from h order by \"ORDER\", name".to_string(),
    ] {
        assert_eq!(answer(&sql), "ok", "{sql}");
    }
}
