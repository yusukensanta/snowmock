//! `CREATE` of a routine takes no `COLLATE` on an argument (#1328), as
//! recorded on Snowflake 2026-12-30.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn an_argument_has_no_collation() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).map(|_| ()).map_err(|e| e.error);
    run("create database d").unwrap();
    for sql in [
        "create function f(x varchar collate 'en-ci') returns varchar as 'x'",
        "create or replace function f(x collate 'en-ci') returns varchar as 'x'",
        "create function if not exists f(a int, x string collate 'en-ci') returns varchar as 'x'",
        "create secure function f(x varchar(5) Collate 'en' default 'a') returns varchar as 'x'",
        "create procedure p(x varchar collate 'en-ci') returns varchar language sql \
         as 'begin return x; end'",
        "create or replace procedure p(x collate 'en-ci') returns varchar language sql \
         as 'begin return x; end'",
        "create procedure if not exists p(x varchar collate 'en-ci') returns varchar \
         language javascript as 'return X;'",
        "create external function e(x varchar collate 'en-ci') returns variant \
         api_integration = i as 'https://example.com/a'",
        "create or replace external function e(x collate 'en-ci') returns variant \
         api_integration = i as 'https://example.com/a'",
        "create function f(default varchar collate 'en-ci') returns varchar as 'x'",
    ] {
        let error = run(sql).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("001003", "42000"),
            "{sql}: {error}"
        );
    }
    let error = run(
        "CREATE FUNCTION SNOWMOCK_CLAUDE_DB.VERIFY_SQL.F(x VARCHAR COLLATE 'en-ci') \
                     RETURNS VARCHAR AS 'x'",
    )
    .unwrap_err();
    assert_eq!(
        error.message.lines().nth(1),
        Some("syntax error line 1 at position 58 unexpected 'COLLATE'."),
        "{error}"
    );
    // A name, a default and a string are no clause, and `DROP` is as it was.
    for sql in [
        "create function g(\"COLLATE\" varchar, y varchar default 'collate') returns varchar as 'y'",
        "create function h(x varchar default collate('a', 'en')) returns varchar as 'x'",
        "create function i(x array default ['a', collate('x', 'en')]) returns array as 'x'",
        "create function j(x object default {'a': 'b', 'c': collate('x', 'en')}) \
         returns object as 'x'",
        // Snowflake takes one behind a default.
        "create function k(x varchar default 'a' collate 'en-ci') returns varchar as 'x'",
        "drop function if exists f(varchar collate 'en-ci')",
    ] {
        run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}
