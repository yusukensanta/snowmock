//! Words that mean nothing behind the body of a policy (#1456, recorded 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// What a statement answers: nothing, or the code and the message.
fn session() -> impl Fn(&str) -> Result<(), (String, String)> {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("policies".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in ["create database d", "create schema d.s", "use schema d.s"] {
        svc.execute(&token, sql).unwrap();
    }
    move |sql| match svc.execute(&token, sql) {
        Ok(_) => Ok(()),
        Err(e) => Err((e.error.code, e.error.message)),
    }
}

/// `001003` at `position` of the first line, where `found` stands.
fn syntax(position: usize, found: &str) -> Result<(), (String, String)> {
    Err((
        "001003".into(),
        format!(
            "SQL compilation error:\nsyntax error line 1 at position {position} unexpected '{found}'."
        ),
    ))
}

const MASKING: &str = "create or replace masking policy m as (v string) returns string -> ";

#[test]
fn a_word_behind_the_body_of_a_new_policy() {
    let run = session();
    for body in [
        "v garbage",
        "v garbage;",
        "v \"Q\"",
        "upper(v) garbage",
        "v || 'x' garbage",
        "case when v = 'a' then v end garbage",
        "nosuchcol garbage",
        "v comment = 'c' garbage",
    ] {
        let sql = format!("{MASKING}{body}");
        let end = sql.trim_end_matches(';').len();
        assert_eq!(run(&sql), syntax(end, "<EOF>"), "{sql}");
    }
    // Of several, the second is wrong.
    let sql = format!("{MASKING}v garbage rubbish");
    assert_eq!(run(&sql), syntax(sql.len() - "rubbish".len(), "rubbish"));
    for sql in [
        "create row access policy r as (v string) returns boolean -> true garbage",
        "create row access policy r as (v string) returns boolean -> true comment = 'c' garbage",
        "create masking policy nosuch.s.m as (v string) returns string -> v garbage",
    ] {
        assert_eq!(run(sql), syntax(sql.len(), "<EOF>"), "{sql}");
    }
}

#[test]
fn a_word_behind_a_new_body() {
    let run = session();
    run(&format!("{MASKING}v")).unwrap();
    let sql = "alter masking policy m set body -> v garbage";
    assert_eq!(run(sql), syntax(sql.find("garbage").unwrap(), "garbage"));
    assert_eq!(run("alter masking policy m set body -> upper(v)"), Ok(()));
}

#[test]
fn bodies_that_end_in_a_word_still_run() {
    let run = session();
    for body in [
        "v",
        "v::varchar(10)",
        "v is not null",
        "case when v = 'a' then v else null end",
        "v exempt_other_policies = true comment = 'c'",
        "v comment = 'c'",
        "v::double precision",
        "v::character varying",
        "v collate 'en'",
        "v = 'a' and true",
        "current_date",
        "d.s.v",
    ] {
        let sql = format!("{MASKING}{body}");
        assert_eq!(run(&sql), Ok(()), "{sql}");
    }
}
