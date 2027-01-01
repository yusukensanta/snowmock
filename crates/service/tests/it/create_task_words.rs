//! What stands between the name of a new task and `AS` (#1456, recorded 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// The code and the message of each statement, or `ok`.
fn session() -> impl Fn(&str) -> String {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tasks".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create task base schedule = '60 minute' as select 1",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    move |clauses| {
        let sql = format!("create or replace task k {clauses}");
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
        "as select 1",
        "warehouse = w schedule = '60 minute' as select 1",
        "warehouse = \"W\", comment = 'c', query_tag = 'x' as select 1",
        "user_task_managed_initial_warehouse_size = 'XSMALL' config = $${}$$ overlap_policy = no_overlap as select 1",
        "user_task_timeout_ms = 1 suspend_task_after_num_failures = 1 task_auto_retry_attempts = 1 as select 1",
        "error_integration = i success_integration = i log_level = 'info' as select 1",
        "target_completion_interval = '5 minute' user_task_minimum_trigger_interval_in_seconds = 30 as select 1",
        "serverless_task_min_statement_size = 'xsmall' serverless_task_max_statement_size = 'small' as select 1",
        "allow_overlapping_execution = true autocommit = true timestamp_input_format = 'AUTO' as select 1",
        "statement_timeout_in_seconds = 1 python_profiler_modules = '' week_start = -1 as select 1",
        "finalize = d.s.base as select 1",
        "with tag (d.s.g = 'v') warehouse = w as select 1",
        "with contact (steward = c) warehouse = w as select 1",
        "comment = 'c' after base as select 1",
        "after base when true as select 1",
        "execute as user tasks as select 1",
        "warehouse = w /* garbage */ as select 1 -- garbage",
        "warehouse = w as select 'garbage = 1' as garbage",
    ] {
        assert_eq!(run(clauses), "ok", "{clauses}");
    }
}

#[test]
fn a_word_that_means_nothing() {
    let run = session();
    let from = "create or replace task k ".len();
    for (clauses, at, found) in [
        ("garbage as select 1", "garbage ".len(), "as"),
        (
            "comment = 'c' garbage as select 1",
            "comment = 'c' garbage ".len(),
            "as",
        ),
        ("garbage rubbish as select 1", "garbage ".len(), "rubbish"),
        (
            "schedule '1 minute' as select 1",
            "schedule ".len(),
            "'1 minute'",
        ),
        ("comment 'c' as select 1", 0, "comment"),
        ("with comment = 'c' as select 1", "with ".len(), "comment"),
        ("started as select 1", 0, "started"),
        (
            "warehouse = w with contact (steward = c) as select 1",
            "warehouse = w ".len(),
            "with",
        ),
        (", comment = 'c' as select 1", 0, ","),
        ("comment = 'c', as select 1", "comment = 'c', ".len(), "as"),
        (
            "warehouse = w,, comment = 'c' as select 1",
            "warehouse = w,".len(),
            ",",
        ),
        ("'text' as select 1", 0, "'text'"),
        ("a.b = 1 as select 1", "a".len(), "."),
    ] {
        let want = format!(
            "001003 SQL compilation error:\nsyntax error line 1 at position {} unexpected '{found}'.",
            from + at
        );
        assert_eq!(run(clauses), want, "{clauses}");
    }
    assert!(run("garbage").contains(&format!("position {} unexpected '<EOF>'", from + 7)));
}

#[test]
fn a_property_that_a_task_does_not_have_or_has_twice() {
    let run = session();
    for (clauses, key) in [
        ("garbage = 1 as select 1", "garbage"),
        ("runbook = 'x' as select 1", "runbook"),
        ("zzz = 1 aaa = (2) as select 1", "aaa"),
        ("comment = 'c' Garbage = a.b as select 1", "Garbage"),
        ("\"COMMENT\" = 'c' as select 1", "\"COMMENT\""),
        ("garbage = 1", "garbage"),
    ] {
        assert_eq!(
            run(clauses),
            format!("001420 SQL compilation error:\ninvalid property '{key}' for 'TASK'"),
        );
    }
    for (clauses, key) in [
        ("comment = 'a' comment = 'b' as select 1", "comment"),
        (
            "garbage = 1 comment = 'a' comment = 'b' as select 1",
            "comment",
        ),
        ("zzz = 1 zzz = 2 as select 1", "zzz"),
    ] {
        assert_eq!(
            run(clauses),
            format!("001424 SQL compilation error:\nduplicate property '{key}';"),
        );
    }
}

/// Neither for a new task nor with `OR REPLACE` (recorded 2027-01-01): `copy` is named
/// only right behind a property.
#[test]
fn a_task_takes_no_copy_grants() {
    let run = session();
    let from = "create or replace task k ".len();
    for (clauses, at, found) in [
        ("copy grants as select 1", "copy ".len(), "grants"),
        (
            "warehouse = w copy grants as select 1",
            "warehouse = w ".len(),
            "copy",
        ),
        (
            "comment = 'c', copy grants as select 1",
            "comment = 'c', copy ".len(),
            "grants",
        ),
        (
            "copy grants after base as select 1",
            "copy ".len(),
            "grants",
        ),
        ("copy as select 1", "copy ".len(), "as"),
    ] {
        let want = format!(
            "001003 SQL compilation error:\nsyntax error line 1 at position {} unexpected '{found}'.",
            from + at
        );
        assert_eq!(run(clauses), want, "{clauses}");
    }
}
