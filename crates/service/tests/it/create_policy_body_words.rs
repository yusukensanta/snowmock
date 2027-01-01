//! A word behind the body of the policy kinds whose body is only kept as text is refused,
//! as for a masking policy (#1456, recorded 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const KINDS: [(&str, &str); 5] = [
    (
        "aggregation policy",
        "as () returns aggregation_constraint -> no_aggregation_constraint()",
    ),
    (
        "projection policy",
        "as () returns projection_constraint -> projection_constraint(allow => true)",
    ),
    (
        "join policy",
        "as () returns join_constraint -> join_constraint(join_required => true)",
    ),
    (
        "privacy policy",
        "as () returns privacy_budget -> privacy_budget(budget_name => 'b')",
    ),
    (
        "storage lifecycle policy",
        "as (d date) returns boolean -> d < '2020-01-01'",
    ),
];

#[test]
fn a_word_behind_the_body() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("policies".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    for (kind, body) in KINDS {
        let create = format!("create or replace {kind} d.public.p {body}");
        for behind in ["", " comment = 'c'", " comment = 'garbage';", " -- garbage"] {
            let sql = format!("{create}{behind}");
            assert!(svc.execute(&token, &sql).is_ok(), "{sql}");
        }
        // Where the statement ends, and of several words at the second.
        for (behind, at, found) in [
            (" garbage", create.len() + 8, "<EOF>"),
            (" garbage rubbish", create.len() + 9, "rubbish"),
        ] {
            let sql = format!("{create}{behind}");
            let error = svc.execute(&token, &sql).unwrap_err().error;
            assert_eq!(
                (error.code.as_str(), error.message),
                (
                    "001003",
                    format!(
                        "SQL compilation error:\nsyntax error line 1 at position {at} unexpected '{found}'."
                    )
                ),
                "{sql}"
            );
        }
    }
}

/// What stands behind the body is a list of properties and tags (recorded 2027-01-01).
#[test]
fn what_stands_behind_a_property() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("policies".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    for (kind, body) in KINDS {
        let create = format!("create or replace {kind} d.public.p {body}");
        for behind in [
            "comment = 'c',",
            "with comment = 'c'",
            "comment = 'c' with tag (d.public.g = 'v')",
        ] {
            let sql = format!("{create} {behind}");
            // A comma at the end is refused, and the other two run.
            assert_eq!(
                svc.execute(&token, &sql).is_ok(),
                !behind.ends_with(','),
                "{sql}"
            );
        }
        let from = create.len() + 1;
        for (behind, at, found) in [
            ("comment = 'c' nonsense", 22, "<EOF>"),
            ("comment = 'c' nonsense rubbish", 23, "rubbish"),
            ("with", 4, "<EOF>"),
            ("comment = 'c' with", 18, "<EOF>"),
            ("comment = 'c',", 14, "<EOF>"),
            ("comment = 'c' 'x'", 14, "'x'"),
        ] {
            let sql = format!("{create} {behind}");
            let error = svc.execute(&token, &sql).unwrap_err().error;
            assert_eq!(
                error.message,
                format!(
                    "SQL compilation error:\nsyntax error line 1 at position {} unexpected '{found}'.",
                    from + at
                ),
                "{sql}"
            );
        }
        let sql = format!("{create} comment = 'a', comment = 'b'");
        let error = svc.execute(&token, &sql).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            (
                "001424",
                "SQL compilation error:\nduplicate property 'comment';"
            ),
        );
    }
    // The clauses of a storage lifecycle policy, and a body that names a comment.
    for sql in [
        "create or replace storage lifecycle policy d.public.s as (d date) returns boolean -> d < '2020-01-01' archive_tier = cold archive_for_days = 180 comment = 'c'",
        "create or replace storage lifecycle policy d.public.s as (comment string) returns boolean -> comment = 'x'",
        "create or replace storage lifecycle policy d.public.s as (comment string, b boolean) returns boolean -> b and comment = 'x' comment = 'c'",
        "create or replace storage lifecycle policy d.public.s as (comment string) returns boolean -> case when comment = 'x' then true else false end",
        "create or replace storage lifecycle policy d.public.s as (d date) returns boolean -> d < '2020-01-01'::timestamp with time zone",
        "create or replace storage lifecycle policy d.public.s as (d date) returns boolean -> d < '2020-01-01'::timestamp with local time zone and d > '2000-01-01' comment = 'c'",
    ] {
        assert!(svc.execute(&token, sql).is_ok(), "{sql}");
    }
}

/// These policies have a comment, and a storage lifecycle policy its archive, and
/// nothing stands behind their tags (recorded 2027-01-01).
#[test]
fn a_property_that_the_policy_does_not_have() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("policies".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let message = |sql: &str| svc.execute(&token, sql).unwrap_err().error.message;
    for (kind, body) in KINDS {
        let create = format!("create or replace {kind} d.public.p {body}");
        let named = kind.to_ascii_uppercase().replace(' ', "_");
        for (behind, key) in [
            ("exempt_other_policies = true", "exempt_other_policies"),
            ("zzz = 1 comment = 'c' aaa = 2", "aaa"),
            ("comment = 5 Garbage = x", "Garbage"),
            (
                "data_retention_time_in_days = 1",
                "data_retention_time_in_days",
            ),
        ] {
            let want = format!("SQL compilation error:\ninvalid property '{key}' for '{named}'");
            assert_eq!(
                message(&format!("{create} {behind}")),
                want,
                "{kind} {behind}"
            );
        }
        assert_eq!(
            message(&format!("{create} comment = true")),
            "SQL compilation error:\ninvalid value [true] for parameter 'comment'"
        );
        let behind_tags = format!("{create} with tag (d.public.g = 'v') comment = 'c'");
        assert!(
            message(&behind_tags).contains("unexpected 'comment'"),
            "{kind}"
        );
    }
    // A type of two words, whose second stands in front of `=`.
    let sql = "create or replace storage lifecycle policy d.public.s as (d double) returns boolean -> d::double precision = 1.0";
    for behind in ["", ";", " -- x;", " comment = 'c'", " comment = 'c';"] {
        assert!(
            svc.execute(&token, &format!("{sql}{behind}")).is_ok(),
            "{behind}"
        );
    }
}
