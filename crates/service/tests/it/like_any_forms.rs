//! `LIKE ANY` and `LIKE ALL` outside a plain query, and what is refused (#617).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("like".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t (s varchar)",
        "insert into t values ('abc'), ('xyz'), (null)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
    svc.execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error.message))
}

fn texts(out: &QueryOutcome) -> Vec<String> {
    out.rows
        .iter()
        .map(|row| match &row[0] {
            Value::Text(text) => text.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn works_in_views_dml_and_long_lists() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "create view v as select s from t where s like any ('a%', 'q')",
    );
    assert_eq!(texts(&run(&svc, &token, "select * from v")), ["abc"]);
    let out = run(
        &svc,
        &token,
        "select s like all ('a%') from t where s = 'abc'",
    );
    assert_eq!(out.columns[0].name, "S LIKE ALL ('A%')");
    let patterns: Vec<String> = (0..3000).map(|i| format!("'p{i}%'")).collect();
    for (word, expected) in [("any", "xyz"), ("all", "")] {
        let sql = format!(
            "select s from t where s like {word} ({}, 'x%')",
            patterns.join(", ")
        );
        assert_eq!(texts(&run(&svc, &token, &sql)).join(""), expected, "{word}");
    }
    run(&svc, &token, "set p = 'x%'");
    assert_eq!(
        texts(&run(
            &svc,
            &token,
            "select s from t where s like any ($p, 'q')"
        )),
        ["xyz"]
    );
    run(
        &svc,
        &token,
        "update t set s = 'upd' where s ilike any ('X%', 'q')",
    );
    run(&svc, &token, "delete from t where s like any ('a%', 'q')");
    assert_eq!(
        texts(&run(&svc, &token, "select s from t where s is not null")),
        ["upd"]
    );
}

#[test]
fn refuses_what_it_cannot_answer() {
    let (svc, token) = session();
    for sql in [
        "select s like any (select s from t) from t",
        "select s like all (select s from t) from t",
        "select uuid_string() like any ('a%', 'b%')",
        "select concat(s, ?) like any ('a%', 'b%') from t",
        "select s like any ('a%', 'b%') escape ? from t",
        "select iff(s like any ('a%', 'b%'), 'x', 'y') like any ('a%', 'b%') from t",
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {}", error.message);
    }
    for sql in [
        "select s like some ('a%') from t",
        "select s not like any ('a%') from t",
        "select s like all () from t",
    ] {
        let error = svc.execute(&token, sql).unwrap_err().error;
        assert_eq!(error.code, "001003", "{sql}: {}", error.message);
    }
}

#[test]
fn null_patterns_keep_the_value() {
    let (svc, token) = session();
    let out = run(
        &svc,
        &token,
        "select s like any (null), s like all (null, null) from t where s = 'abc'",
    );
    assert_eq!(out.rows[0], [Value::Null, Value::Null]);
    for sql in [
        "select nope like any (null) from t",
        "select nofunc() like all (null)",
    ] {
        assert!(svc.execute(&token, sql).is_err(), "{sql}");
    }
}
