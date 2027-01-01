//! What `CREATE VIEW` takes between the name and `AS` (#1716), as recorded on
//! Snowflake, 2027-01-01.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[test]
fn a_view_takes_and_refuses_the_words_as_snowflake_does() {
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
    for sql in [
        "create database d",
        "use schema d.public",
        "create table t (id int, v varchar)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    for clauses in [
        "",
        "(a) comment = 'x'",
        "(a comment 'as ), garbage') comment = 'x',",
        "comment = 'a', change_tracking = false",
        "with comment = 'a' with change_tracking = false",
        "comment = x",
        "copy grants",
        "copy grants copy grants (a)",
        "copy tags comment = 'a' copy grants",
        "copy = (comments, grants)",
        "comment = 'x' (a)",
        "data_retention_time_in_days = 1",
        "with contact (support = c)",
    ] {
        let sql = format!("create or replace view w {clauses} as select id from t");
        svc.execute(&token, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        // A trailing semicolon, and a query that holds the words.
        let sql = format!("create or replace view w {clauses} as select id::int as id from t;");
        svc.execute(&token, &sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    for (clauses, code) in [
        ("garbage", "001003"),
        ("comment 'x'", "001003"),
        (", comment = 'x'", "001003"),
        ("copy grants,", "001003"),
        ("()", "001003"),
        ("with", "001003"),
        ("1", "001003"),
        ("secure", "001003"),
        ("change_tracking true", "001003"),
        ("cluster by (id)", "001003"),
        ("start = 5", "001003"),
        ("execute as caller", "001003"),
        ("comment = 1", "001008"),
        ("change_tracking = 'yes'", "001008"),
        ("data_retention_time_in_days = 1.5", "001008"),
        ("comment = 'x' comment = 'y'", "001424"),
        ("nonsense = 1", "001420"),
        ("comment = 'x', nonsense = 1", "001420"),
        ("file_format = (type = csv)", "001004"),
        ("enable_schema_evolution = 2", "001004"),
        ("auto_refresh = true", "001004"),
    ] {
        let sql = format!("create or replace view w {clauses} as select id from t");
        let failed = svc.execute(&token, &sql).err();
        let failed = failed.unwrap_or_else(|| panic!("{sql} ran"));
        assert_eq!(failed.error.code, code, "{sql}: {}", failed.error);
    }
}
