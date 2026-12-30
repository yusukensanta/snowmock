//! What `FINALIZE` of a task refuses (recorded on Snowflake 2026-12-30).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_catalog::{MemoryStore, MetadataStore};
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

fn no_predecessors(task: &str) -> String {
    format!("Task D.PUBLIC.{task} cannot have predecessors as a finalizer task.")
}

fn no_children(task: &str) -> String {
    format!("Task D.PUBLIC.{task} cannot have children as a finalizer task.")
}

fn no_schedule(task: &str) -> String {
    format!("Task {task} cannot have a schedule and be a finalizer task.")
}

fn not_replaced(task: &str) -> String {
    format!(
        "Cannot replace task D.PUBLIC.{task} with a non-root task because it has a finalizer \
         task. Please remove the finalizer task first."
    )
}

const NO_CHILD: &str = "This task has a finalizer and cannot be made a child task. Please remove \
                        the finalizer before adding a predecessor.";

#[test]
fn a_finalizer_has_no_schedule() {
    let s = Session::new();
    let n = no_schedule("N");
    s.refused(
        "create task n finalize = a schedule = '60 minute' as select 1",
        "091470",
        "42601",
        &n,
    );
    // Before the predecessors, and before a second finalizer.
    s.run("create task f finalize = a as select 1");
    s.refused(
        "create task n finalize = a schedule = '60 minute' after r as select 1",
        "091470",
        "42601",
        &n,
    );
    // After the task itself.
    s.refused(
        "create or replace task r finalize = r schedule = '60 minute' as select 1",
        "091466",
        "22000",
        "Task R cannot finalize itself.",
    );
    for sql in [
        "alter task f set schedule = '60 minute'",
        "alter task f set schedule = '60 minute', finalize = r",
    ] {
        s.refused(sql, "091470", "42601", &no_schedule("F"));
    }
    s.run("create task h schedule = '60 minute' as select 1");
    s.refused(
        "alter task h set finalize = r",
        "091470",
        "42601",
        &no_schedule("H"),
    );
}

#[test]
fn a_finalizer_has_no_predecessor_and_none_comes_after_it() {
    let s = Session::new();
    s.run("create task f finalize = a as select 1");
    for sql in [
        "create task n finalize = r after r as select 1",
        "create task n finalize = a after f as select 1",
    ] {
        s.refused(sql, "091468", "42601", &no_predecessors("N"));
    }
    s.refused(
        "alter task c set finalize = r",
        "091468",
        "42601",
        &no_predecessors("C"),
    );
    s.refused(
        "alter task f add after r",
        "091468",
        "42601",
        &no_predecessors("F"),
    );
    for sql in [
        "create task n after f as select 1",
        "alter task c add after f",
        "alter task f add after f",
        "create or replace task a after f as select 1",
    ] {
        s.refused(sql, "091469", "42601", &no_children("F"));
    }
    s.refused(
        "create task n schedule = '60 minute' after f as select 1",
        "091400",
        "42601",
        "Task N cannot have both a schedule and a predecessor.",
    );
}

#[test]
fn a_task_with_followers_is_no_finalizer() {
    let s = Session::new();
    s.run("alter task a unset schedule");
    for sql in [
        "alter task a set finalize = r",
        "create or replace task a finalize = r as select 1",
    ] {
        s.refused(sql, "091469", "42601", &no_children("A"));
    }
    s.run("drop task c");
    s.run("alter task a set finalize = r");
}

#[test]
fn a_root_with_a_finalizer_gets_no_predecessor() {
    let s = Session::new();
    s.run("create task r2 schedule = '60 minute' as select 1");
    s.run("create task f finalize = r as select 1");
    for sql in [
        "create or replace task r after r2 as select 1",
        "create or replace task r finalize = r2 as select 1",
    ] {
        s.refused(sql, "091498", "42601", &not_replaced("R"));
    }
    // With a schedule, and without.
    for sql in ["alter task r add after r2", "alter task r add after r"] {
        s.refused(sql, "091856", "55000", NO_CHILD);
    }
    s.run("alter task r unset schedule");
    s.refused("alter task r add after r2", "091856", "55000", NO_CHILD);
    // The finalizer itself can be replaced by a task after its root.
    s.run("create or replace task f after r as select 1");
    s.run("alter task r add after r2");
}

/// Up to v0.23.0 a finalizer could have a schedule, and kept `FINALIZE` when
/// its root was dropped. Both are put in the catalog as it wrote them.
#[test]
fn what_an_older_version_stored_stays_usable() {
    let store = Arc::new(MemoryStore::default());
    let service = crate::get_ddl_tests::session_on(store.clone());
    let s = Session(service.0, service.1);
    for sql in [
        "create task x schedule = '60 minute' as select 1",
        "create task a schedule = '60 minute' as select 1",
        "create task f finalize = a as select 1",
    ] {
        s.run(sql);
    }
    let tasks = store.objects("TASK", Some("D"), Some("S")).unwrap();
    let of = |name: &str| tasks.iter().find(|t| t.key.name == name).unwrap().clone();
    let mut scheduled = of("F");
    let schedule = ("SCHEDULE".to_string(), "60 minute".to_string());
    scheduled.properties.extend([schedule]);
    let key = scheduled.key.clone();
    store.update_object(&key, scheduled).unwrap();
    assert!(s.relations("f").contains("FinalizedRootTask"));
    s.run("alter task f set comment = 'kept'");
    s.refused(
        "alter task f set schedule = '5 minute'",
        "091470",
        "42601",
        &no_schedule("F"),
    );
    // The root goes, and `f` still names it: nothing is replaced.
    store
        .drop_object(&of("A").key, Timestamp::from_micros(1))
        .unwrap();
    s.run("create task a after x as select 1");
    s.run("drop task f");
}
