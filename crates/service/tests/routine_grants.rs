//! Grants on functions and procedures (issue #432), as recorded on Snowflake,
//! 2026-12-27.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_function_and_a_procedure_take_grants() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    let code = |sql: &str| svc.execute(&token, sql).unwrap_err().error.code;
    for sql in [
        "create database d",
        "use schema d.public",
        "create role r",
        "create function f(a number, b varchar(10) default 'x') returns varchar as 'b'",
        "create function \"low f\"() returns number as '1'",
        "create procedure p(x float) returns variant language sql as 'begin return 1; end'",
        "grant usage on function f(number, varchar) to role r",
        "grant all on procedure p(float) to role r",
        "grant usage on all functions in schema d.public to role r",
    ] {
        run(sql);
    }
    let listed = |sql: &str| {
        let out = run(sql);
        let at = |name: &str| out.columns.iter().position(|c| c.name == name).unwrap();
        out.rows
            .iter()
            .map(|row| {
                ["privilege", "granted_on", "name"]
                    .map(|column| match &row[at(column)] {
                        Value::Text(text) => text.clone(),
                        other => format!("{other:?}"),
                    })
                    .join(" ")
            })
            .collect::<Vec<_>>()
    };
    let f = "USAGE FUNCTION D.PUBLIC.F(NUMBER, DEFAULT VARCHAR)";
    let low = "USAGE FUNCTION D.PUBLIC.\"low f\"()";
    let p = "USAGE PROCEDURE D.PUBLIC.P(FLOAT)";
    let to_role = listed("show grants to role r");
    for row in [f, low, p] {
        assert!(to_role.iter().any(|r| r == row), "{row}: {to_role:?}");
    }
    let on = listed("show grants on function f(number, varchar)");
    assert!(on.iter().any(|r| r == f), "{on:?}");
    assert!(
        on.iter()
            .any(|r| r.starts_with("OWNERSHIP FUNCTION D.PUBLIC.F("))
    );
    run("revoke usage on function f(number, varchar) from role r");
    assert!(!listed("show grants to role r").iter().any(|r| r == f));
    assert_eq!(code("grant usage on function f to role r"), "090208");
    assert_eq!(
        code("grant usage on function f(varchar) to role r"),
        "002003"
    );
    assert_eq!(
        code("grant usage on procedure f(number, varchar) to role r"),
        "002003"
    );
    assert_eq!(
        code("grant select on function f(number, varchar) to role r"),
        "003008"
    );
    // Also for those that are made later, a replaced one included.
    for sql in [
        "create schema s",
        "use schema d.public",
        "grant usage on future functions in schema d.s to role r",
        "grant usage on future procedures in schema d.s to role r",
        "create function s.g(a number) returns number as 'a'",
        "create procedure s.q() returns variant language sql as 'begin return 1; end'",
        "create or replace function s.g(a number) returns number as 'a'",
    ] {
        run(sql);
    }
    let later = listed("show grants to role r");
    for row in ["USAGE FUNCTION D.S.G(NUMBER)", "USAGE PROCEDURE D.S.Q()"] {
        assert!(later.iter().any(|r| r == row), "{row}: {later:?}");
    }
    let future = run("show future grants in schema d.s");
    let names = format!("{:?}", future.rows);
    assert!(
        names.contains("D.S.<FUNCTION>") && names.contains("D.S.<PROCEDURE>"),
        "{names}"
    );
    for kind in ["data metric", "external"] {
        let sql = format!("grant usage on future {kind} functions in schema d.s to role r");
        assert_eq!(code(&sql), "SNOWMOCK-0001", "{kind}");
    }
    // A function that is dropped takes its grants along.
    run("drop function \"low f\"()");
    assert!(!listed("show grants to role r").iter().any(|r| r == low));
}

/// Recorded: a privilege can be granted to a user, and is listed for the object
/// and for the user.
#[test]
fn a_user_takes_privileges() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    let listed = |sql: &str, columns: &[&str]| {
        let out = run(sql);
        let at = |name: &str| out.columns.iter().position(|c| c.name == name).unwrap();
        out.rows
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|column| match &row[at(column)] {
                        Value::Text(text) => text.clone(),
                        _ => "-".to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
    };
    for sql in [
        "create database d",
        "create table d.public.t (a int)",
        "create user u",
        "grant select on table d.public.t to user u",
    ] {
        run(sql);
    }
    let columns = ["privilege", "granted_on", "name", "role", "granted_to"];
    let row = "SELECT TABLE D.PUBLIC.T - USER".to_string();
    assert!(listed("show grants to user u", &columns).contains(&row));
    let on = listed(
        "show grants on table d.public.t",
        &["privilege", "granted_to", "grantee_name"],
    );
    assert!(on.contains(&"SELECT USER U".to_string()), "{on:?}");
    run("revoke select on table d.public.t from user u");
    assert!(!listed("show grants to user u", &columns).contains(&row));
}
