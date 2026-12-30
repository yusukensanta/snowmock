//! What `SHOW TASKS` and `DESCRIBE TASK` show of a task, and what `CREATE TASK`
//! refuses, as Snowflake answered (recorded 2026-12-27). snowmock runs no task.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

struct Session(Service, String);

fn session() -> Session {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let s = Session(svc, login.unwrap().session_token);
    for sql in [
        "create database d",
        "create schema d.other",
        "create task d.other.o schedule = '1 hour' as select 1",
        "use schema d.public",
        "create task a warehouse = w schedule = '1 hour' as\n  select 1 -- c\n",
        "create task \"b c\" schedule = '1 hour' as select 2",
        "create task c comment = 'x' after \"b c\", a when 1 = 1 as select 3",
    ] {
        s.run(sql);
    }
    s
}

impl Session {
    fn run(&self, sql: &str) -> QueryOutcome {
        self.0
            .execute(&self.1, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    /// The text of `column` in each row of `sql`, `-` for NULL.
    fn column(&self, sql: &str, column: &str) -> Vec<String> {
        let out = self.run(sql);
        let at = out.columns.iter().position(|c| c.name == column).unwrap();
        out.rows
            .iter()
            .map(|row| match &row[at] {
                Value::Null => "-".to_string(),
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    }
}

#[test]
fn a_task_shows_its_predecessors_condition_and_body() {
    let s = session();
    for sql in ["show tasks", "describe task c"] {
        let names: Vec<String> = s.run(sql).columns.into_iter().map(|c| c.name).collect();
        assert_eq!(
            names.join(" "),
            "created_on name id database_name schema_name owner comment warehouse schedule \
             predecessors state definition condition allow_overlapping_execution \
             error_integration last_committed_on last_suspended_on owner_role_type config \
             task_relations last_suspended_reason success_integration scheduling_mode \
             target_completion_interval execute_as_user overlap_policy created_by_user"
        );
    }
    let c = |column: &str| s.column("describe task c", column).remove(0);
    assert_eq!(
        c("predecessors"),
        "[\n  \"D.PUBLIC.\\\"b c\\\"\",\n  \"D.PUBLIC.A\"\n]"
    );
    assert_eq!(c("condition"), "1 = 1");
    assert_eq!(c("definition"), "select 3");
    assert_eq!(c("comment"), "x");
    assert_eq!(c("schedule"), "-");
    assert_eq!(c("allow_overlapping_execution"), "null");
    assert_eq!(c("state"), "suspended");
    let a = |column: &str| s.column("describe task a", column).remove(0);
    assert_eq!(a("predecessors"), "[]");
    assert_eq!(a("condition"), "-");
    assert_eq!(a("definition"), "select 1");
    assert_eq!(a("warehouse"), "W");
    assert_eq!(a("schedule"), "1 hour");
    assert_eq!(a("allow_overlapping_execution"), "false");
    assert_eq!(a("overlap_policy"), "NO_OVERLAP");
    assert_eq!(
        s.column("show tasks in schema d.public", "name"),
        ["A", "C", "b c"]
    );
    assert_eq!(
        s.column("show tasks like 'c' in schema d.public", "name"),
        ["C"]
    );
}

#[test]
fn create_task_refuses_what_snowflake_refuses() {
    let s = session();
    for (sql, code, state, message) in [
        (
            "create task d after nope as select 1",
            "091085",
            "42601",
            "Invalid predecessor NOPE was specified.",
        ),
        (
            "create task d after a, d.public.\"no pe\" as select 1",
            "091085",
            "42601",
            "Invalid predecessor D.PUBLIC.\"no pe\" was specified.",
        ),
        // A predecessor that isn't there is found before the schedule.
        (
            "create task d schedule = '1 hour' after nope as select 1",
            "091085",
            "42601",
            "Invalid predecessor NOPE was specified.",
        ),
        (
            "create task d schedule = '1 hour' after a as select 1",
            "091400",
            "42601",
            "Task D cannot have both a schedule and a predecessor.",
        ),
        (
            "create task d after d as select 1",
            "091085",
            "42601",
            "Invalid predecessor D was specified.",
        ),
        (
            "create or replace task a after d.public.a as select 1",
            "091402",
            "22000",
            "Task D.PUBLIC.A cannot use itself as its predecessor.",
        ),
        (
            "create task d after d.other.o as select 1",
            "091413",
            "42601",
            "Cannot have predecessor O from a different schema.",
        ),
        (
            "alter task c set schedule = '1 hour'",
            "091400",
            "42601",
            "Task C cannot have both a schedule and a predecessor.",
        ),
        (
            "alter task c set schedule = '1 hour', comment = 'y'",
            "091400",
            "42601",
            "Task C cannot have both a schedule and a predecessor.",
        ),
    ] {
        let error = s.0.execute(&s.1, sql).map(|_| ()).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            (code, state),
            "{sql}: {error}"
        );
        assert!(error.message.ends_with(message), "{sql}: {}", error.message);
    }
    // Nothing changed, and these are taken.
    assert_eq!(
        s.column("show tasks in schema d.public", "name"),
        ["A", "C", "b c"]
    );
    assert_eq!(s.column("describe task c", "comment"), ["x"]);
    s.run("create task if not exists a after nope as select 1");
    s.run("alter task c set comment = 'y'");
    s.run("alter task c unset schedule");
    s.run("alter task a set schedule = '2 hour'");
}

/// Dropping a predecessor cuts the link (recorded 2026-12-27).
#[test]
fn a_dropped_task_is_no_predecessor() {
    let s = session();
    s.run("drop task a");
    s.run("drop task \"b c\"");
    for column in ["predecessors", "task_relations"] {
        let got = s.column("describe task c", column).remove(0);
        assert!(
            got == "[]" || got == "{\"Predecessors\":[]}",
            "{column}: {got}"
        );
    }
    let ddl = s.run("select get_ddl('task', 'c')");
    let Value::Text(ddl) = &ddl.rows[0][0] else {
        panic!("{ddl:?}");
    };
    assert!(!ddl.contains("after"), "{ddl}");
    s.run(ddl);
    s.run("alter task c set schedule = '1 hour'");
}

/// `ALTER TASK` changes what is shown, and a dropped task doesn't come back as
/// a predecessor when one is made under its name (recorded 2026-12-27).
#[test]
fn predecessors_follow_alter_and_drop() {
    let s = session();
    let shown = || s.column("describe task c", "predecessors").remove(0);
    s.run("create task m schedule = '1 hour' as select 1");
    s.run("create task z schedule = '1 hour' as select 1");
    s.run("alter task c remove after \"b c\"");
    s.run("alter task c add after z");
    s.run("alter task c add after m");
    // By name, whatever the order they were added in.
    assert_eq!(
        shown(),
        "[\n  \"D.PUBLIC.A\",\n  \"D.PUBLIC.M\",\n  \"D.PUBLIC.Z\"\n]"
    );
    s.run("create or replace task m schedule = '1 hour' as select 2");
    assert!(shown().contains("D.PUBLIC.M"));
    s.run("drop task m");
    s.run("create task m schedule = '1 hour' as select 3");
    assert_eq!(shown(), "[\n  \"D.PUBLIC.A\",\n  \"D.PUBLIC.Z\"\n]");
    let ddl = s.run("select get_ddl('task', 'c')");
    let Value::Text(ddl) = &ddl.rows[0][0] else {
        panic!("{ddl:?}");
    };
    assert!(ddl.contains("after D.PUBLIC.A, D.PUBLIC.Z\n"), "{ddl}");
}

/// Snowflake has no rename of a task. Here one that moves to another schema
/// leaves its predecessors behind, which have to be in its own.
#[test]
fn a_task_moved_to_another_schema_has_no_predecessors() {
    let s = session();
    s.run("alter task c rename to d.other.c");
    assert_eq!(s.column("describe task d.other.c", "predecessors"), ["[]"]);
    let ddl = s.run("select get_ddl('task', 'd.other.c')");
    let Value::Text(ddl) = &ddl.rows[0][0] else {
        panic!("{ddl:?}");
    };
    assert!(!ddl.contains("after"), "{ddl}");
}

/// The root of a finalizer is in its schema (recorded 2026-12-30, #1332).
#[test]
fn a_finalizer_of_a_root_in_another_schema_is_refused() {
    let s = session();
    let refused = |sql: &str, named: &str| {
        let error = s.0.execute(&s.1, sql).map(|_| ()).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str()),
            ("091479", "42601"),
            "{sql}: {error}"
        );
        assert_eq!(
            error.message,
            format!("Cannot finalize graph {named} in a different schema."),
            "{sql}"
        );
    };
    refused(
        "create task f finalize = d.other.o as select 2",
        "D.OTHER.O",
    );
    refused(
        "create or replace task d.public.f finalize = d.\"OTHER\".o as select 2",
        "D.OTHER.O",
    );
    // Named as written.
    refused("create task f finalize = other.o as select 2", "OTHER.O");
    refused(
        "create task f schedule = '1 hour' finalize = other.o as select 2",
        "OTHER.O",
    );
    // A name that is taken stays that error.
    let sql = "create task a finalize = d.other.o as select 2";
    let error = s.0.execute(&s.1, sql).map(|_| ()).unwrap_err().error;
    assert_eq!(error.code, "002002");
    // A task whose clauses aren't read may have predecessors.
    s.run("create task d.other.u execute as user tester after d.other.o as select 2");
    s.run("create task f0 finalize = d.other.u as select 2");
    // A finalizer in a database that is not there stays that error.
    let sql = "create task nodb.public.f finalize = d.other.o as select 2";
    let error = s.0.execute(&s.1, sql).map(|_| ()).unwrap_err().error;
    assert_eq!(error.code, "002003");
    s.run("use schema d.other");
    refused("create task d.public.f finalize = o as select 2", "O");
    s.run("use schema d.public");
    s.run("create task f finalize = a as select 2");
    refused("alter task f set finalize = d.other.o", "D.OTHER.O");
    // Nothing is made, so nothing is refused.
    s.run("create task if not exists a finalize = d.other.o as select 2");
    // No such task, and one that is no root, come before the schema.
    s.run("create task d.other.k after d.other.o as select 2");
    for (root, code) in [("d.other.nope", "091471"), ("d.other.k", "091497")] {
        let sql = format!("create task g finalize = {root} as select 2");
        let error = s.0.execute(&s.1, &sql).map(|_| ()).unwrap_err().error;
        assert_eq!(error.code, code, "{sql}");
    }
    // A task beside the finalizer is its root, wherever the session is. A
    // root has one finalizer, so each gives it up for the next.
    s.run("alter task f unset finalize");
    s.run("use schema d.other");
    s.run("create task d.public.i finalize = a as select 2");
    s.run("alter task d.public.i unset finalize");
    s.run("create task d.public.j finalize = public.a as select 2");
    s.run("alter task d.public.j unset finalize");
    s.run("alter task d.public.f set finalize = d.public.a");
}

/// A finalizer and its root name each other, and the finalizer says nothing
/// about overlapping runs (recorded 2026-12-30, #1352).
#[test]
fn a_finalizer_and_its_root_are_in_task_relations() {
    let s = session();
    s.run("create task f finalize = d.public.a as select 2");
    let shown = |sql: &str| {
        let [relations, overlapping, policy] = [
            "task_relations",
            "allow_overlapping_execution",
            "overlap_policy",
        ]
        .map(|column| s.column(sql, column).remove(0));
        format!("{relations} {overlapping} {policy}")
    };
    let root = r#"{"Predecessors":[],"FinalizerTask":"D.PUBLIC.F"} false NO_OVERLAP"#;
    let finalizer = r#"{"FinalizedRootTask":"D.PUBLIC.A","Predecessors":[]} null -"#;
    assert_eq!(shown("describe task a"), root);
    assert_eq!(shown("describe task f"), finalizer);
    // Also when the other one is not listed.
    assert_eq!(shown("show tasks like 'a'"), root);
    assert_eq!(shown("show tasks like 'f'"), finalizer);
    // Without its root a finalizer is a task like any other.
    s.run("drop task a");
    assert_eq!(
        shown("describe task f"),
        r#"{"Predecessors":[]} false NO_OVERLAP"#
    );
}
