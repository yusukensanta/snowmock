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
