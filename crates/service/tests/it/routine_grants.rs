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

/// Privileges for a database role (issue #433), as recorded on Snowflake,
/// 2026-12-27.
#[test]
fn a_database_role_takes_privileges() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_400_000_000_000));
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
    let listed = |sql: &str| {
        let out = run(sql);
        let at = |name: &str| out.columns.iter().position(|c| c.name == name).unwrap();
        out.rows
            .iter()
            .map(|row| {
                [
                    "privilege",
                    "granted_on",
                    "name",
                    "granted_to",
                    "grantee_name",
                ]
                .map(|column| match &row[at(column)] {
                    Value::Text(text) => text.clone(),
                    other => format!("{other:?}"),
                })
                .join(" ")
            })
            .collect::<Vec<_>>()
    };
    for sql in [
        "create database d",
        "create database other",
        "create table d.public.t (a int)",
        "create table other.public.t (a int)",
        "create database role d.r",
    ] {
        run(sql);
    }
    // It holds USAGE on its database from the start.
    let usage = "USAGE DATABASE D DATABASE_ROLE R";
    assert_eq!(listed("show grants to database role d.r"), [usage]);

    run("grant select, insert on table d.public.t to database role d.r with grant option");
    run("use database d");
    run("grant usage on schema public to database role r");
    assert_eq!(
        listed("show grants to database role r"),
        [
            usage,
            "USAGE SCHEMA D.PUBLIC DATABASE_ROLE R",
            "INSERT TABLE D.PUBLIC.T DATABASE_ROLE R",
            "SELECT TABLE D.PUBLIC.T DATABASE_ROLE R",
        ]
    );
    let on = listed("show grants on table d.public.t");
    assert!(
        on.contains(&"SELECT TABLE D.PUBLIC.T DATABASE_ROLE R".to_string()),
        "{on:?}"
    );
    run("revoke insert on table d.public.t from database role d.r");
    assert_eq!(listed("show grants to database role d.r").len(), 3);
    // No account role holds it.
    run("create role a");
    assert_eq!(listed("show grants to role a"), Vec::<String>::new());

    assert_eq!(code("show grants to database role d.none"), "002003");
    assert_eq!(
        code("grant select on table d.public.t to database role d.none"),
        "002003"
    );
    // Not outside its database.
    for sql in [
        "grant select on table other.public.t to database role d.r",
        "grant usage on database other to database role d.r",
        "grant create database on account to database role d.r",
        "grant select on future tables in database d to database role d.r",
        "grant ownership on table d.public.t to database role d.r",
        // Also when there is nothing there.
        "grant select on all views in database other to database role d.r",
    ] {
        assert_eq!(code(sql), "SNOWMOCK-0001", "{sql}");
    }
    // Snowflake calls it a role here, with its database (recorded).
    let refused = svc
        .execute(&token, "grant ownership on table d.public.t to role a")
        .unwrap_err()
        .error
        .message;
    assert!(refused.contains("to role 'D.R' exists"), "{refused}");
}

/// `GRANT DATABASE ROLE` (issue #433), as recorded on Snowflake, 2026-12-27.
#[test]
#[allow(clippy::too_many_lines)]
fn a_database_role_is_granted_to_roles() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_400_000_000_000));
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
    let listed = |sql: &str, columns: &[&str]| {
        let out = run(sql);
        let at = |name: &str| out.columns.iter().position(|c| c.name == name).unwrap();
        out.rows
            .iter()
            .map(|row| {
                let cells = columns.iter().map(|column| match &row[at(column)] {
                    Value::Text(text) => text.clone(),
                    other => format!("{other:?}"),
                });
                cells.collect::<Vec<_>>().join(" ")
            })
            .collect::<Vec<_>>()
    };
    for sql in [
        "create database d",
        "create database other",
        "create role a",
        "create database role d.r",
        "create database role d.s",
        "create database role other.o",
        "grant database role d.r to database role d.s",
        "grant database role d.r to role a",
        "grant database role d.r to role a",
    ] {
        run(sql);
    }
    let of = ["role", "granted_to", "grantee_name"];
    assert_eq!(
        listed("show grants of database role d.r", &of),
        ["D.R ROLE A", "D.R DATABASE_ROLE S"]
    );
    let held = [
        "privilege",
        "granted_on",
        "name",
        "granted_to",
        "grantee_name",
    ];
    assert_eq!(
        listed("show grants to role a", &held),
        ["USAGE DATABASE_ROLE D.R ROLE A"]
    );
    assert_eq!(
        listed("show grants to database role d.s", &held),
        [
            "USAGE DATABASE D DATABASE_ROLE S",
            "USAGE DATABASE_ROLE D.R DATABASE_ROLE S",
        ]
    );
    let mut on = listed("show grants on database role d.r", &held);
    on.sort();
    assert_eq!(
        on[1..],
        [
            "USAGE DATABASE_ROLE D.R DATABASE_ROLE S",
            "USAGE DATABASE_ROLE D.R ROLE A",
        ]
    );
    assert!(
        on[0].starts_with("OWNERSHIP DATABASE_ROLE D.R ROLE "),
        "{on:?}"
    );

    for sql in [
        "grant database role d.s to database role d.r",
        "grant database role d.r to database role d.r",
    ] {
        assert_eq!(code(sql), "003010", "{sql}");
    }
    for sql in [
        "grant database role d.none to role a",
        "grant database role d.r to database role d.none",
        "show grants of database role d.none",
        "show grants on database role d.none",
    ] {
        assert_eq!(code(sql), "002003", "{sql}");
    }
    // Neither is recorded; Snowflake has no such grant.
    for sql in [
        "grant database role d.r to database role other.o",
        "grant database role d.r to user tester",
    ] {
        assert_eq!(code(sql), "SNOWMOCK-0001", "{sql}");
    }
    // The grant option is given and taken back (recorded).
    let option = ["grantee_name", "grant_option"];
    run("grant database role d.r to role a with grant option");
    let to_a = "show grants to role a";
    assert_eq!(listed(to_a, &option), ["A true"]);
    run("revoke grant option for database role d.r from role a");
    assert_eq!(listed(to_a, &option), ["A false"]);
    // Revoking one that was not granted succeeds.
    run("revoke database role d.r from role a");
    run("revoke database role d.r from role a");
    assert_eq!(
        listed("show grants of database role d.r", &of),
        ["D.R DATABASE_ROLE S"]
    );
    run("drop database role d.r");
    assert_eq!(
        listed("show grants to database role d.s", &held),
        ["USAGE DATABASE D DATABASE_ROLE S"]
    );
}

/// `SHOW DATABASE ROLES` (issue #433): its columns and counts as recorded on
/// Snowflake, 2026-12-27.
#[test]
fn show_database_roles_counts_the_grants() {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_400_000_000_000));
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
    for sql in [
        "create database d",
        "create role a",
        "create database role d.r comment = 'c'",
        "create database role d.s",
        "create database role d.u",
        "grant database role d.r to database role d.s",
        "grant database role d.s to role a",
    ] {
        run(sql);
    }
    let shown = || {
        let out = run("show database roles in database d");
        let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "created_on",
                "name",
                "is_default",
                "is_current",
                "is_inherited",
                "granted_to_roles",
                "granted_to_database_roles",
                "granted_database_roles",
                "owner",
                "comment",
                "owner_role_type",
            ]
        );
        out.rows
            .iter()
            .map(|row| {
                let cells = row[1..8].iter().map(|cell| match cell {
                    Value::Text(text) => text.clone(),
                    Value::Number { unscaled, .. } => unscaled.to_string(),
                    other => format!("{other:?}"),
                });
                cells.collect::<Vec<_>>().join(" ")
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(), ["R N N N 0 1 0", "S N N N 1 0 1", "U N N N 0 0 0"]);
    // The session has what its role holds, directly or through another.
    run("use role a");
    assert_eq!(shown(), ["R N N Y 0 1 0", "S N N Y 1 0 1", "U N N N 0 0 0"]);
    let refused = svc
        .execute(&token, "show database roles")
        .unwrap_err()
        .error;
    assert_eq!(
        (refused.code.as_str(), refused.sqlstate.as_str()),
        ("000004", "0A000")
    );
    // A name alone is a database; the schema and account forms are errors.
    run("use database d");
    run("create database e");
    assert_eq!(run("show database roles in e").rows.len(), 0);
    assert_eq!(run("show database roles in d").rows.len(), 3);
    for (sql, code) in [
        ("show database roles in d.public", "002043"),
        ("show database roles in schema d.public", "002041"),
        ("show database roles in schema", "002041"),
        ("show database roles in account", "391839"),
        ("show database roles in none", "002003"),
    ] {
        let refused = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(refused.code, code, "{sql}");
    }
    let missing = svc
        .execute(&token, "show database roles in database none")
        .unwrap_err();
    assert_eq!(missing.error.code, "002003");
}
