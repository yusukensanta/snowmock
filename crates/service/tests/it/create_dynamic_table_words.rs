//! What stands between the name of a new dynamic table and `AS` (#1456, recorded
//! 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const BASE: &str = "target_lag = '1 day' warehouse = w";

/// The code and the message of each statement, or `ok`.
fn session() -> impl Fn(&str) -> String {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tables".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t (a int)",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    move |clauses| {
        let sql = format!("create or replace dynamic table x {clauses} as select a from t");
        match svc.execute(&token, &sql) {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("{} {}", e.error.code, e.error.message),
        }
    }
}

#[test]
fn what_still_runs() {
    let run = session();
    for clauses in [
        "target_lag = downstream warehouse = \"W\"",
        "(a) target_lag = '1 day' warehouse = w refresh_mode = full initialize = on_schedule",
        "(a int comment 'k') lag = '1 minute' warehouse = w",
        "scheduler = disable initialization_warehouse = w warehouse = w",
        "target_lag = '1 day', warehouse = w, comment = 'c',",
        "warehouse = w cluster by linear (a) data_retention_time_in_days = 1 max_data_extension_time_in_days = 1",
        "warehouse = w copy grants copy tags copy = (comments, grants) require user",
        "warehouse = w row_timestamp = true data_metric_schedule = '60 minute' log_level = 'info'",
        "warehouse = w with tag (d.s.g = 'v') with row access policy d.s.p on (a)",
        "warehouse = w aggregation policy p entity key (a) with storage lifecycle policy s on (a)",
        "warehouse = w immutable where (a > 1)",
        "warehouse = w frozen where (a > 1) backfill from t at (offset => -60) start at (offset => -60)",
        "warehouse = w execute as user tables use secondary roles all",
        "warehouse = w execute as user tables use secondary roles a, b comment = 'c'",
        "warehouse = w with data metric function (snowflake.core.null_count on (a))",
        "warehouse = w with contact (steward = c)",
        "warehouse = w external_volume = 'v' catalog = 'SNOWFLAKE' base_location = 'x' target_file_size = '16MB'",
        "warehouse = w path_layout = flat iceberg_version = 3 partition by (a)",
    ] {
        assert_eq!(run(clauses), "ok", "{clauses}");
    }
}

#[test]
fn a_word_that_means_nothing() {
    let run = session();
    let from = format!("create or replace dynamic table x {BASE} ").len();
    for (clauses, at, found) in [
        ("garbage", "garbage ".len(), "as"),
        ("garbage rubbish", "garbage ".len(), "rubbish"),
        ("comment", "comment ".len(), "as"),
        (
            "comment = 'c' garbage",
            "comment = 'c' garbage ".len(),
            "as",
        ),
        ("require garbage", "require ".len(), "garbage"),
        ("'text'", 0, "'text'"),
    ] {
        let want = format!(
            "001003 SQL compilation error:\nsyntax error line 1 at position {} unexpected '{found}'.",
            from + at
        );
        assert_eq!(run(&format!("{BASE} {clauses}")), want, "{clauses}");
    }
}

#[test]
fn a_property_that_a_dynamic_table_does_not_have_or_has_twice() {
    let run = session();
    for (clauses, key) in [
        ("garbage = 1", "garbage"),
        ("zzz = 1 aaa = 2", "aaa"),
        ("change_tracking = true", "change_tracking"),
    ] {
        assert_eq!(
            run(&format!("{BASE} {clauses}")),
            format!("001420 SQL compilation error:\ninvalid property '{key}' for 'DYNAMIC_TABLE'"),
        );
    }
    assert_eq!(
        run(&format!(
            "{BASE} initialize = on_create initialize = on_schedule"
        )),
        "001424 SQL compilation error:\nduplicate property 'initialize';"
    );
}
