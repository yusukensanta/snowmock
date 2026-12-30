//! What `CREATE TASK` takes behind `AFTER` (recorded on Snowflake 2026-12-30,
//! #1520).

#![allow(clippy::unwrap_used)]

use crate::get_ddl_tests::{run, session};

fn refused(sql: &str) -> (String, String, String) {
    let s = session();
    run(&s, "create task r schedule = '60 minute' as select 1");
    let Err(failed) = s.0.execute(&s.1, sql) else {
        panic!("{sql}: taken")
    };
    let e = failed.error;
    (e.code, e.sqlstate, e.message)
}

fn unexpected(sql: &str, at: &str, found: &str) {
    let position = sql.find(at).unwrap();
    let message = format!(
        "SQL compilation error:\nsyntax error line 1 at position {position} unexpected '{found}'."
    );
    assert_eq!(
        refused(sql),
        ("001003".into(), "42000".into(), message),
        "{sql}"
    );
}

#[test]
fn only_when_and_as_stand_behind_after() {
    for property in [
        "finalize",
        "comment",
        "warehouse",
        "schedule",
        "config",
        "nope",
        "with",
        "tag",
        "after",
        "copy",
        "then",
    ] {
        let sql = format!("create task t after r {property} = r as select 1");
        unexpected(&sql, &format!("{property} ="), property);
    }
    unexpected("create task t after r, comment = 'c' as select 1", "=", "=");
    unexpected("create task t after as select 1", "as select", "as");
    unexpected("create task t after r when as select 1", "as select", "as");
    unexpected(
        "create task t after r when 1 = 1 comment = 'c' as select 1",
        "comment",
        "comment",
    );
    unexpected(
        "create task t when 1 = 1 finalize = r as select 1",
        "finalize",
        "finalize",
    );
    unexpected(
        "create task t after r when 1 = 1 execute as user u as select 1",
        "execute",
        "execute",
    );
    unexpected(
        "create task t execute as user u after r as select 1",
        "after",
        "after",
    );
}

#[test]
fn a_clause_behind_a_condition_or_tags_is_found() {
    for (sql, found) in [
        (
            "create task t after r when true comment = 'c' as select 1",
            "comment",
        ),
        (
            "create task t after r when 1 = 1 with tag (k = 'v') as select 1",
            "with",
        ),
        (
            "create task t after r when 1 = 1 timezone = 'UTC' as select 1",
            "timezone",
        ),
        (
            "create task t with tag (k = 'v') after r finalize = r as select 1",
            "finalize",
        ),
        (
            "create task t with tag (k = 'v') comment = 'c' when 1 = 1 schedule = 'x' as select 1",
            "schedule",
        ),
    ] {
        unexpected(sql, &format!("{found} "), found);
    }
}

#[test]
fn a_statement_that_ends_early_is_a_syntax_error() {
    for sql in [
        "create task t after",
        "create task t after r as",
        "create task t after r when",
        "create task t after r when 1 = 1",
        "create task t when 1 = 1",
    ] {
        let message = format!(
            "SQL compilation error:\nsyntax error line 1 at position {} unexpected '<EOF>'.",
            sql.len()
        );
        let want = ("001003".into(), "42000".into(), message);
        assert_eq!(refused(sql), want, "{sql}");
    }
    unexpected(
        "create task t when 1 = 1 after r as select 1",
        "after",
        "after",
    );
    unexpected("create task t after r, as select 1", "as select", "as");
}

#[test]
fn a_task_behind_after_needs_its_statement() {
    let want = (
        "091076".into(),
        "42601".into(),
        "Task definition is missing, add statement.".into(),
    );
    assert_eq!(refused("create task t after r"), want);
    assert_eq!(refused("create task t after r;"), want);
}

#[test]
fn conditions_and_users_are_still_taken() {
    let s = session();
    run(&s, "create task r schedule = '60 minute' as select 1");
    for sql in [
        "create task t1 after r when system$stream_has_data('s') as select 1",
        "create task t2 after r when cast(1 as int) = 1 and 'comment' = 'x' as select 1",
        "create task t3 after r execute as user alice as select 1",
        "create task t4 comment = 'c' when 1 = 1 as select 1",
        "create task d.public.r2 as select 1",
        "create task d.public.t5 after d..r2 as select 1",
        "create task t6 when case when 1 = 1 then true end = true as select 1",
    ] {
        run(&s, sql);
    }
}
