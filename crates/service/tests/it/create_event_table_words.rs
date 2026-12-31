//! `CREATE EVENT TABLE` takes no words that mean nothing (#1456, recorded
//! 2026-12-31).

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
        user: Some("events".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    clauses
        .iter()
        .map(|clause| {
            let sql = format!("create or replace event table d.public.e {clause}");
            match svc.execute(&token, &sql) {
                Ok(_) => "ok".to_string(),
                Err(e) => e.error.code,
            }
        })
        .collect()
}

#[test]
fn what_snowflake_refuses() {
    let clauses = [
        "garbage",
        "comment = 'c' garbage",
        "cluster by (timestamp) comment 'c'",
        "cluster by timestamp",
        "(a int)",
        "change_tracking false",
        ", change_tracking = true",
        "cluster by (timestamp), change_tracking = true",
        "copy grants, change_tracking = true",
        "change_tracking = true, garbage",
        "with tag (d.public.t = 'v'), comment = 'c'",
        "with row access policy d.public.p on (timestamp), comment = 'c'",
    ];
    for (clause, got) in clauses.iter().zip(answers(&clauses)) {
        assert_eq!(got, "001003", "{clause}");
    }
}

#[test]
fn what_it_takes() {
    let clauses = [
        "",
        ";",
        "comment = 'c', cluster by (timestamp) change_tracking = true copy grants",
        "with comment = 'c' cluster by (timestamp) data_retention_time_in_days = 0",
        "cluster by linear (timestamp) change_tracking = true",
        "change_tracking = true,",
        "with change_tracking = true",
        "default_ddl_collation = 'en' max_data_extension_time_in_days = 1",
        "comment = d.x.y change_tracking = true",
        "with tag (d.public.t = 'v') change_tracking = false",
        "with storage lifecycle policy d.public.p on (timestamp)",
        "with row access policy identifier('d.public.p') on (timestamp) comment = 'c'",
    ];
    for (clause, got) in clauses.iter().zip(answers(&clauses)) {
        assert_eq!(got, "ok", "{clause}");
    }
}
