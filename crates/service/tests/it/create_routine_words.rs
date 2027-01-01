//! What `CREATE FUNCTION` and `CREATE PROCEDURE` take between the arguments and
//! `AS` (#1716), as recorded on Snowflake, 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn code(svc: &Service, token: &str, sql: &str) -> Option<String> {
    svc.execute(token, sql).err().map(|e| e.error.code)
}

#[test]
#[allow(clippy::too_many_lines)] // One list of statements and what each answers.
fn a_routine_takes_and_refuses_the_words_as_snowflake_does() {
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
    for sql in ["create database d", "use schema d.public"] {
        svc.execute(&token, sql).unwrap();
    }
    for clauses in [
        "returns int",
        "returns int not null",
        "returns int null",
        "returns number(38, 0) language sql",
        "returns double precision",
        "returns timestamp(3) with time zone",
        "returns timestamp with local time zone",
        "returns interval year to month",
        "returns interval day",
        "returns int comment = 'as ), garbage'",
        "returns int comment = x",
        "returns int comment = 'x' comment = 'y'",
        "returns int comment = 'x', comment = 'y'",
        "returns int language sql called on null input volatile",
        "returns int strict immutable comment = 'c'",
        "returns int returns null on null input",
        "returns int memoizable",
        "returns int volatile copy = (grants)",
        "copy grants returns int",
        "returns int language python runtime_version = '3.11' packages = () handler = 'f'",
        "returns int language java handler = 'A.f' target_path = '@~/a.jar'",
        "returns int language javascript",
    ] {
        let sql = format!("create or replace function f(x int) {clauses} as $$ null $$;");
        assert_eq!(code(&svc, &token, &sql), None, "{sql}");
    }
    for clauses in [
        "returns int language sql execute as caller",
        "returns int not null language sql comment = 'c' execute as owner",
        "returns int language sql strict volatile execute as restricted caller",
        "returns table (a int, b varchar) language sql",
    ] {
        let sql = format!("create or replace procedure p() {clauses} as 'begin return 1; end'");
        assert_eq!(code(&svc, &token, &sql), None, "{sql}");
    }
    for (clauses, expected) in [
        ("nonsense", "001003"),
        ("comment 'x'", "001003"),
        (", comment = 'x'", "001003"),
        ("comment = 'x',", "001003"),
        ("strict, comment = 'x'", "001003"),
        ("()", "001003"),
        ("with", "001003"),
        ("1", "001003"),
        ("copy grants", "001003"),
        ("copy tags", "001003"),
        ("with tag (t = 'x')", "001003"),
        ("cluster by (x)", "001003"),
        ("immutable strict", "001003"),
        (
            "language python runtime_version = '3.11' handler = 'f' strict",
            "001003",
        ),
        ("strict strict", "001003"),
        ("comment = 'c' strict", "001003"),
        ("immutable language sql", "001003"),
        ("start = 5", "001003"),
        ("comment = 1", "001008"),
        ("data_retention_time_in_days = '1'", "001008"),
        ("data_retention_time_in_days = 1", "001009"),
        ("default_ddl_collation = 'en'", "001009"),
        ("nonsense = 1", "001420"),
        ("handler = 'x'", "001420"),
        ("compression = nope", "001420"),
        ("change_tracking = true", "001420"),
        ("language nope", "002072"),
        ("execute as caller", "090243"),
    ] {
        let sql = format!("create or replace function f(x int) returns int {clauses} as 'x'");
        assert_eq!(code(&svc, &token, &sql).as_deref(), Some(expected), "{sql}");
    }
    for clauses in [
        "language sql not null",
        "language sql language sql",
        "comment = 'c' language sql",
        "language sql execute as caller comment = 'c'",
    ] {
        let sql = format!(
            "create or replace procedure p() returns int {clauses} as 'begin return 1; end'"
        );
        assert_eq!(code(&svc, &token, &sql).as_deref(), Some("001003"), "{sql}");
    }
}
