//! What stands between the name of a new pipe and `AS` (#1456, recorded 2027-01-01).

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
        user: Some("pipes".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t (a int)",
        "create stage st",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    move |clauses| {
        let sql = format!("create or replace pipe p {clauses}");
        match svc.execute(&token, &sql) {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("{} {}", e.error.code, e.error.message),
        }
    }
}

const BODY: &str = "as copy into t from @st file_format = (type = csv) on_error = continue";

#[test]
fn what_snowflake_takes() {
    let run = session();
    for clauses in [
        "",
        "auto_ingest = false comment = 'c'",
        "comment = 'c', auto_ingest = false",
        "comment = 'c',",
        "with comment = 'c'",
        "error_integration = i aws_sns_topic = 'x' integration = 'I'",
        "pipe_execution_paused = true",
        "tag (d.s.g = 'v')",
        "with tag (d.s.g = 'v') comment = 'c'",
    ] {
        assert_eq!(run(&format!("{clauses} {BODY}")), "ok", "{clauses}");
    }
}

#[test]
fn a_word_that_means_nothing() {
    let run = session();
    // Where the clauses begin, and where the error is.
    let from = "create or replace pipe p ".len();
    for (clauses, at, found) in [
        ("garbage", "garbage ".len(), "as"),
        (
            "comment = 'c' garbage",
            "comment = 'c' garbage ".len(),
            "as",
        ),
        ("garbage rubbish", "garbage ".len(), "rubbish"),
        ("garbage, comment = 'c'", "garbage".len(), ","),
        (", comment = 'c'", 0, ","),
        ("comment 'c'", "comment ".len(), "'c'"),
        ("'text'", 0, "'text'"),
        ("copy grants", "copy ".len(), "grants"),
        ("auto_ingest false", "auto_ingest ".len(), "false"),
        ("zzz = 1 garbage", "zzz = 1 garbage ".len(), "as"),
    ] {
        let want = format!(
            "001003 SQL compilation error:\nsyntax error line 1 at position {} unexpected '{found}'.",
            from + at
        );
        assert_eq!(run(&format!("{clauses} {BODY}")), want, "{clauses}");
    }
    assert!(run("garbage").contains(&format!("position {} unexpected '<EOF>'", from + 7)));
}

#[test]
fn a_property_that_a_pipe_does_not_have() {
    let run = session();
    for (clauses, key) in [
        ("garbage = 1", "garbage"),
        ("success_integration = i", "success_integration"),
        ("zzz = 1 aaa = 2", "aaa"),
        ("comment = 'c' Garbage = 1", "Garbage"),
    ] {
        assert_eq!(
            run(&format!("{clauses} {BODY}")),
            format!("001420 SQL compilation error:\ninvalid property '{key}' for 'PIPE'"),
        );
    }
}

/// What follows `AS` is one `COPY` (recorded 2027-01-01).
#[test]
fn a_pipe_is_made_of_a_copy() {
    let run = session();
    let from = "create or replace pipe p ".len();
    for (rest, at, found) in [
        ("comment = 'c'", "comment = 'c'".len(), "<EOF>"),
        ("as", "as".len(), "<EOF>"),
        ("as select 1", "as ".len(), "select"),
        ("as garbage", "as ".len(), "garbage"),
        (
            "as copy into t from @st garbage",
            "as copy into t from @st garbage".len(),
            "<EOF>",
        ),
        (
            "as copy into t from @st on_error = continue garbage rubbish",
            "as copy into t from @st on_error = continue garbage ".len(),
            "rubbish",
        ),
    ] {
        let want = format!(
            "001003 SQL compilation error:\nsyntax error line 1 at position {} unexpected '{found}'.",
            from + at
        );
        assert_eq!(run(rest), want, "{rest}");
    }
    for rest in [
        "comment = 'c', as copy into t from @st;",
        "as copy into t from @st/path/garbage",
        "as copy into t from (select $1 from @st)",
        "as copy into t from @st file_format = (type = csv) on_error = skip_file",
        "as copy into t from @st match_by_column_name = case_insensitive purge = true",
        "auto_ingest = False comment = abc pipe_execution_paused = null as copy into t from @st",
    ] {
        assert_eq!(run(rest), "ok", "{rest}");
    }
}

#[test]
fn a_value_that_a_property_does_not_take() {
    let run = session();
    for (clauses, value, key) in [
        ("auto_ingest = maybe", "maybe", "auto_ingest"),
        ("AUTO_INGEST = Yes", "Yes", "AUTO_INGEST"),
        ("auto_ingest = 'true'", "'true'", "auto_ingest"),
        ("auto_ingest = 1", "1", "auto_ingest"),
        (
            "pipe_execution_paused = maybe",
            "maybe",
            "PIPE_EXECUTION_PAUSED",
        ),
        ("comment = 5", "5", "comment"),
        ("comment = true", "true", "comment"),
        ("comment = -1", "-1", "comment"),
        ("error_integration = 5", "5", "error_integration"),
        ("auto_ingest = maybe comment = 5", "5", "comment"),
    ] {
        assert_eq!(
            run(&format!("{clauses} {BODY}")),
            format!("001008 SQL compilation error:\ninvalid value [{value}] for parameter '{key}'"),
            "{clauses}"
        );
    }
}

/// A pipe loads. It is said behind a syntax error and before a property's (recorded
/// 2027-01-01).
#[test]
fn no_pipe_unloads() {
    let run = session();
    let want = "002076 SQL compilation error:\nInvalid query block: TOK_UNLOAD.";
    for rest in [
        "as copy into @st from t",
        "garbage = 1 as copy into @st from t",
        "auto_ingest = maybe as copy into @st/path/ from t",
        "as copy into 's3://bucket/x' from t",
    ] {
        assert_eq!(run(rest), want, "{rest}");
    }
    assert!(run("as copy into @st from t garbage").starts_with("001003"));
    // Without `FROM` it runs, as on Snowflake.
    assert_eq!(run("as copy into t"), "ok");
}
