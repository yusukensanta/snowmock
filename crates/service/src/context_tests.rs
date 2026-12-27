//! The context functions of #656, compared with recordings from a real
//! Snowflake account of 2026-12-26. The values are made up.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_000_000));
    let service = Service::new(Arc::new(clock));
    let user = Credentials {
        account: Some("acme".into()),
        user: Some("alice".into()),
    };
    let requested = RequestedContext {
        client: Some("PythonConnector 5.0.0".into()),
        ip_address: Some("192.0.2.7".into()),
        ..RequestedContext::default()
    };
    let token = service.login(&user, &requested).unwrap().session_token;
    (service, token)
}

fn run((service, token): &(Service, String), sql: &str) {
    service
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
}

/// The one row of `sql`, its values separated by `|`.
fn row((service, token): &(Service, String), sql: &str) -> Result<String, SfError> {
    let result = service.execute(token, sql).map_err(|e| e.error)?;
    let text = |v: &Value| match v {
        Value::Null => "NULL".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Text(t) => t.clone(),
        other => format!("{other:?}"),
    };
    Ok(result.rows[0]
        .iter()
        .map(text)
        .collect::<Vec<_>>()
        .join("|"))
}

fn check(session: &(Service, String), sql: &str, want: &str) {
    assert_eq!(row(session, sql).as_deref(), Ok(want), "{sql}");
}

#[test]
fn the_values_of_the_session() {
    let s = session();
    check(
        &s,
        "select current_region(), current_account_name(), current_organization_name(), \
         current_client(), current_ip_address(), current_role_type(), invoker_role()",
        "SNOWMOCK|ACME|SNOWMOCK|PythonConnector 5.0.0|192.0.2.7|ROLE|PUBLIC",
    );
}

#[test]
fn the_current_statement_has_no_leading_comment() {
    let s = session();
    check(
        &s,
        "  /* lead */ -- x\n SELECT CURRENT_STATEMENT() AS s -- tail\n",
        "SELECT CURRENT_STATEMENT() AS s -- tail\n",
    );
}

#[test]
fn the_search_path() {
    let s = session();
    check(&s, "select current_schemas()", "[]");
    run(&s, "create database d");
    run(&s, "use database d");
    check(&s, "select current_schemas()", r#"["D.PUBLIC"]"#);
    run(&s, "create schema s");
    check(&s, "select current_schemas()", r#"["D.S", "D.PUBLIC"]"#);
    run(&s, "use schema information_schema");
    check(
        &s,
        "select current_schemas()",
        r#"["D.INFORMATION_SCHEMA", "D.PUBLIC"]"#,
    );
    run(&s, "use schema s");
    run(&s, "drop schema d.public");
    check(&s, "select current_schemas()", r#"["D.S"]"#);
}

/// A schema whose name needs quotes has them in the search path, and a quote in
/// it isn't doubled (recorded 2026-12-27).
#[test]
fn the_search_path_quotes_a_schema_that_needs_it() {
    let s = session();
    run(&s, "create database d");
    run(&s, "use database d");
    for (name, shown) in [
        ("\"lower\"", r#"\"lower\""#),
        ("\"Mixed Case\"", r#"\"Mixed Case\""#),
        ("\"UPPER\"", "UPPER"),
        ("\"with.dot\"", r#"\"with.dot\""#),
        ("\"with\"\"quote\"", r#"\"with\"quote\""#),
        ("\"é\"", r#"\"é\""#),
        ("\"A$B\"", "A$B"),
        ("\"SELECT\"", "SELECT"),
    ] {
        run(&s, &format!("create schema {name}"));
        run(&s, &format!("use schema {name}"));
        let path = format!(r#"["D.{shown}", "D.PUBLIC"]"#);
        check(&s, "select current_schemas()", &path);
    }
}

#[test]
fn roles_of_the_session() {
    let s = session();
    check(&s, "select current_available_roles()", r#"[ "PUBLIC" ]"#);
    for sql in [
        "create role analyst",
        "create role reader",
        "create role other",
        "create role \"lower\"",
        "grant role reader to role analyst",
        "grant role analyst to user alice",
    ] {
        run(&s, sql);
    }
    check(
        &s,
        "select current_available_roles()",
        r#"[ "ANALYST", "PUBLIC", "READER" ]"#,
    );
    // The secondary roles are in the session, until they are turned off.
    let cases = "select is_role_in_session('PUBLIC'), is_role_in_session('public'), \
                 is_role_in_session('Analyst'), is_role_in_session('\"READER\"'), \
                 is_role_in_session('\"reader\"'), is_role_in_session(' PUBLIC '), \
                 is_role_in_session('other'), is_role_in_session('nothing'), \
                 is_role_in_session('')";
    check(
        &s,
        cases,
        "true|true|true|true|false|false|false|false|false",
    );
    run(&s, "use secondary roles none");
    check(&s, "select is_role_in_session('analyst')", "false");
    run(&s, "use role analyst");
    check(
        &s,
        "select is_role_in_session('analyst'), is_role_in_session('reader')",
        "true|true",
    );
    run(&s, "use role sysadmin");
    check(&s, "select is_role_in_session('useradmin')", "false");
    run(&s, "use role accountadmin");
    check(&s, "select is_role_in_session('useradmin')", "true");
}

#[test]
fn the_transactions_of_the_session() {
    let s = session();
    run(&s, "create database d");
    run(&s, "use database d");
    run(&s, "create table t (a int)");
    let id = |f: &str| row(&s, &format!("select {f}()")).unwrap();
    let current = || id("current_transaction");
    let last = || id("last_transaction");
    assert_eq!((current(), last()), ("NULL".into(), "NULL".into()));

    run(&s, "begin");
    let first = current();
    assert!(first.parse::<u64>().is_ok(), "{first}");
    run(&s, "insert into t values (1)");
    assert_eq!((current(), last()), (first.clone(), "NULL".into()));
    run(&s, "rollback");
    assert_eq!((current(), last()), ("NULL".into(), first.clone()));

    // A statement on its own that changes rows is a transaction, even if it
    // changes none or fails.
    let mut before = first;
    for sql in [
        "insert into t values (1)",
        "insert all into t values (b) select 1 as b",
        "update t set a = 2 where a = 9",
        "delete from t where a = 9",
        "truncate table t",
        "create table u as select 1 as a",
    ] {
        run(&s, sql);
        assert_ne!(last(), before, "{sql}");
        before = last();
    }
    assert!(row(&s, "insert into t values ('x')").is_err());
    assert_ne!(last(), before);
    before = last();
    // One that doesn't compile is none.
    for sql in [
        "insert into nothing values (1)",
        "insert into t values (1, 2)",
        "update t set nothing = 1",
        "create table t as select 1 as a",
    ] {
        assert!(row(&s, sql).is_err(), "{sql}");
        assert_eq!(last(), before, "{sql}");
    }
    for sql in ["create table v (a int)", "select * from t", "begin"] {
        run(&s, sql);
        assert_eq!(last(), before, "{sql}");
    }
    // DDL commits the open transaction.
    let open = current();
    run(&s, "create table w (a int)");
    assert_eq!((current(), last()), ("NULL".into(), open));
}

#[test]
fn what_they_look_like() {
    let s = session();
    let (service, token) = &s;
    let out = service
        .execute(
            token,
            "select current_region(), current_schemas(), is_role_in_session('public'), \
             current_transaction()",
        )
        .unwrap();
    let types: Vec<String> = out
        .columns
        .iter()
        .map(|c| format!("{:?} {}", c.ty, c.nullable))
        .collect();
    let text = "Varchar { length: 134217728 }";
    assert_eq!(
        types,
        [
            format!("{text} true"),
            format!("{text} false"),
            "Boolean false".into(),
            format!("{text} true"),
        ]
    );
}

#[test]
fn what_is_not_supported_fails() {
    let s = session();
    for sql in [
        "select current_region",
        "select current_region(1)",
        "select is_role_in_session()",
        "select is_role_in_session(null)",
        "select is_role_in_session(1)",
    ] {
        assert!(row(&s, sql).is_err(), "{sql}");
    }
}

/// `Session.close()` of Snowpark asks for this first.
#[test]
fn cancelling_the_queries_of_the_own_session_finds_none() {
    let s = session();
    let id = row(&s, "select current_session()").unwrap();
    check(
        &s,
        &format!("select system$cancel_all_queries({id})"),
        "0 cancelled.",
    );
    let other = row(&s, "select system$cancel_all_queries(0)").unwrap_err();
    assert_eq!(other.code, "SNOWMOCK-0001", "{other}");
}
