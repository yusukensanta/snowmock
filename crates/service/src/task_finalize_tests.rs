//! What `FINALIZE` of a task refuses (recorded on Snowflake 2026-12-30).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

struct Session(Service, String);

impl Session {
    /// A schema with a scheduled root `a`, `c` after it, and another root `r`.
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let service = Service::new(Arc::new(clock));
        let user = Credentials {
            account: None,
            user: Some("alice".into()),
        };
        let login = service.login(&user, &RequestedContext::default());
        let s = Self(service, login.unwrap().session_token);
        for sql in [
            "create database d",
            "use schema d.public",
            "create task a schedule = '60 minute' as select 1",
            "create task c after a as select 1",
            "create task r schedule = '60 minute' as select 1",
        ] {
            s.run(sql);
        }
        s
    }

    fn run(&self, sql: &str) -> Vec<Vec<Value>> {
        let out = self.0.execute(&self.1, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error)).rows
    }

    fn refused(&self, sql: &str, code: &str, sqlstate: &str, message: &str) {
        let Err(failed) = self.0.execute(&self.1, sql) else {
            panic!("{sql}: taken")
        };
        let e = failed.error;
        assert_eq!(
            (e.code.as_str(), e.sqlstate.as_str(), e.message.as_str()),
            (code, sqlstate, message),
            "{sql}"
        );
    }

    /// The `task_relations` of the task `name`.
    fn relations(&self, name: &str) -> String {
        let sql = format!("describe task {name}");
        let out = self.0.execute(&self.1, &sql).unwrap();
        let at = out.columns.iter().position(|c| c.name == "task_relations");
        match &out.rows[0][at.unwrap()] {
            Value::Text(text) => text.clone(),
            other => panic!("{other:?}"),
        }
    }
}

fn non_root(finalizer: &str, root: &str) -> String {
    format!("Task D.PUBLIC.{finalizer} cannot finalize a non-root task D.PUBLIC.{root}.")
}

fn has_finalizer(task: &str, finalizer: &str) -> String {
    format!(
        "Task 'D.PUBLIC.{task}' already has finalizer task 'D.PUBLIC.{finalizer}' and cannot \
         itself be made a finalizer. Remove its finalizer first."
    )
}

#[test]
fn a_root_that_is_no_task_or_not_a_root_is_refused() {
    let s = Session::new();
    let unknown = |name: &str| format!("Invalid finalized root task {name} was specified.");
    for (root, name) in [
        ("nope", "NOPE"),
        ("\"Nope\"", "\"Nope\""),
        ("g", "G"),
        ("public.nope", "PUBLIC.NOPE"),
        ("nodb.nope.nope", "NODB.NOPE.NOPE"),
    ] {
        let sql = format!("create task g finalize = {root} as select 1");
        s.refused(&sql, "091471", "42601", &unknown(name));
    }
    s.refused(
        "create task g finalize = c as select 1",
        "091497",
        "42601",
        &non_root("G", "C"),
    );
    // A predecessor that isn't there is looked for first.
    let missing = "Invalid predecessor NOPE was specified.";
    s.refused(
        "create task g finalize = nope after nope as select 1",
        "091085",
        "42601",
        missing,
    );
    // A finalizer is no root either.
    s.run("create task f finalize = a as select 1");
    s.refused(
        "create task g finalize = f as select 1",
        "091497",
        "42601",
        &non_root("G", "F"),
    );
    s.refused(
        "alter task f set finalize = f",
        "091497",
        "42601",
        &non_root("F", "F"),
    );
    s.refused(
        "alter task r set finalize = r",
        "091466",
        "22000",
        "Task R cannot finalize itself.",
    );
    s.refused(
        "create or replace task r finalize = r as select 1",
        "091466",
        "22000",
        "Task R cannot finalize itself.",
    );
    // The name is that error first, and nothing is checked of what is kept.
    assert!(
        s.0.execute(&s.1, "create task a finalize = nope as select 1")
            .is_err_and(|e| e.error.code == "002002")
    );
    s.run("create task if not exists a finalize = nope as select 1");
}

#[test]
fn a_root_has_one_finalizer_and_a_root_with_one_is_none() {
    let s = Session::new();
    s.run("create task f finalize = a as select 1");
    let taken = "Finalize target A already have finalizer.";
    s.refused(
        "create task g finalize = a as select 1",
        "091472",
        "42601",
        taken,
    );
    // Neither the finalizer itself nor the replaced root makes a second one.
    s.run("create or replace task f finalize = a as select 2");
    s.run("alter task f set finalize = a");
    s.run("create or replace task a schedule = '60 minute' as select 3");
    s.refused(
        "create task g finalize = a as select 1",
        "091472",
        "42601",
        taken,
    );
    for root in ["r", "a", "c"] {
        let sql = format!("alter task a set finalize = {root}");
        s.refused(&sql, "091788", "55000", &has_finalizer("A", "F"));
    }
    s.run("create task h finalize = r as select 1");
    s.refused("alter task h set finalize = a", "091472", "42601", taken);
    s.run("alter task f unset finalize");
    s.run("alter task h set finalize = a");
    s.run("alter task f set finalize = r");
}

#[test]
fn a_dropped_root_leaves_its_finalizer_an_ordinary_task() {
    let s = Session::new();
    s.run("create task f finalize = a as select 1");
    s.run("drop task a");
    s.run("create task a schedule = '60 minute' as select 1");
    assert_eq!(s.relations("f"), "{\"Predecessors\":[]}");
    s.run("create task g finalize = a as select 1");
    assert!(
        s.relations("g")
            .contains("\"FinalizedRootTask\":\"D.PUBLIC.A\"")
    );
}
