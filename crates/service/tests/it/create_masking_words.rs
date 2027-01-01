//! What stands behind the body of `CREATE MASKING POLICY` and `CREATE ROW ACCESS
//! POLICY` (#1716), as recorded on Snowflake, 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_policy_takes_and_refuses_the_words_as_snowflake_does() {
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
    let policy = |body: &str| {
        format!("create or replace masking policy m as (v varchar) returns varchar -> {body}")
    };
    for body in [
        "v",
        "v;",
        "v comment = 'x' exempt_other_policies = true",
        "v with comment = x",
        "case when current_role() in ('A', 'B') then v else '*' end",
        "case when v is not null then v else 'at (1), copy grants' end",
        "iff(v not like 'a%', v, null)",
        "v::varchar /* order */",
        "coalesce(v, 'row access')",
    ] {
        let sql = policy(body);
        svc.execute(&token, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    // Names that are words of another statement, behind words that ask for a name.
    for sql in [
        "create or replace masking policy n as (v varchar, language varchar) returns varchar -> \
         case language when 'ja' then v else '*' end",
        "create or replace row access policy r as (strict boolean) returns boolean -> not strict",
        "create or replace row access policy r as (copy boolean) returns boolean -> \
         copy is null and not copy",
    ] {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    for (body, code) in [
        ("v ,", "001003"),
        ("v 1", "001003"),
        ("v copy grants", "001003"),
        ("v copy tags", "001003"),
        ("v with", "001003"),
        ("v cluster by (id)", "001003"),
        ("v strict", "001003"),
        ("v not null", "001003"),
        ("v at (offset => 0)", "001003"),
        ("v language sql", "001003"),
        ("v execute as caller", "001003"),
        ("v row access policy p on (id)", "001003"),
        ("v comment 'x'", "001003"),
        ("v comment = 1", "001008"),
        ("v comment = 'x' comment = 'y'", "001424"),
        ("v nonsense = 1", "001420"),
    ] {
        let sql = policy(body);
        let failed = svc.execute(&token, &sql).err();
        let failed = failed.unwrap_or_else(|| panic!("{sql} ran"));
        assert_eq!(failed.error.code, code, "{sql}: {}", failed.error);
    }
}
