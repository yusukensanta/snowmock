//! `CREATE TAG` takes no words that mean nothing (#1456, recorded 2026-12-31).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn answers(clauses: &[&str]) -> Vec<String> {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tags".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    clauses
        .iter()
        .map(|clause| {
            let sql = format!("create or replace tag d.public.t {clause}");
            match svc.execute(&token, &sql) {
                Ok(_) => "ok".to_string(),
                Err(e) => e.error.code,
            }
        })
        .collect()
}

#[test]
fn what_snowflake_refuses() {
    for (code, clauses) in [
        (
            "001003",
            &[
                "garbage",
                "comment = 'c' garbage",
                "comment = 'c' allowed_values 'a'",
                "multi_value = true allowed_values 'a'",
                "allowed_values 'a', comment = 'c'",
                "allowed_values 'a' 'b'",
                "allowed_values 'a',",
                "allowed_values propagate = on_dependency",
                "with allowed_values 'a'",
                "comment 'c'",
                "copy grants",
                ", comment = 'c'",
                "comment = 'c',",
                "with tag (d.public.t2 = 'v')",
                "foo = 1 garbage",
            ][..],
        ),
        ("001424", &["comment = 'a' comment = 'b'"]),
        (
            "001420",
            &[
                "allowed_values = 'a'",
                "foo = 1",
                "foo = 1 foo = 2",
                "foo = a.b",
                "foo = (a = 1)",
            ],
        ),
    ] {
        for (clause, got) in clauses.iter().zip(answers(clauses)) {
            assert_eq!(got, code, "{clause}");
        }
    }
}

#[test]
fn what_it_takes() {
    let clauses = [
        "",
        ";",
        "allowed_values 'a', 'b' comment = 'c'",
        "allowed_values 'a', 'b' with comment = 'c';",
        "allowed_values $$a$$",
        "allowed_values ('a', 'b')",
        "with comment = 'c'",
        "comment = c",
        "comment = d.x",
        "comment = a.b.c",
        "allowed_values X'41'",
        "comment = 'c', multi_value = true",
        "propagate = on_dependency on_conflict = allowed_values_sequence",
        // As `GET_DDL` writes a tag without values.
        "allowed_values ;",
        "allowed_values COMMENT='c'\n;",
    ];
    for (clause, got) in clauses.iter().zip(answers(&clauses)) {
        assert_eq!(got, "ok", "{clause}");
    }
}
