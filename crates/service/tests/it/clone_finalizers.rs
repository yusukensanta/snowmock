//! A clone's finalizer has the clone's root, as on Snowflake (recorded
//! 2026-12-30, #1325), however the root was named.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session(setup: &[&str]) -> (Service, String) {
    let service = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let login = service.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in setup {
        let out = service.execute(&token, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }
    (service, token)
}

/// The `finalize` of the task `name` in `schema`, as its object has it.
fn root_of((service, token): &(Service, String), schema: &str, name: &str) -> String {
    let sql = format!("show as resource tasks like '{name}' in schema {schema}");
    let out = service.execute(token, &sql).unwrap();
    let Value::Text(object) = &out.rows[0][0] else {
        panic!("{sql}: no text");
    };
    let object: serde_json::Value = serde_json::from_str(object).unwrap();
    let relations: serde_json::Value =
        serde_json::from_str(object["task_relations"].as_str().unwrap()).unwrap();
    format!(
        "{} {}",
        object["finalize"].as_str().unwrap_or("-"),
        relations["FinalizedRootTask"].as_str().unwrap_or("-")
    )
}

/// Three schemas, each with a root and a finalizer that names it in one way.
const SETUP: [&str; 9] = [
    "create database d",
    "create schema d.full",
    "create task d.full.a schedule = '1 minute' as select 1",
    "create task d.full.f finalize = d.full.a as select 2",
    "create schema d.part",
    "create task d.part.a schedule = '1 minute' as select 1",
    "create task d.part.f finalize = part.a as select 2",
    "create schema d.dotted",
    "create task d.dotted.\"x.y\" schedule = '1 minute' as select 1",
];

#[test]
fn a_database_clone_keeps_the_roots() {
    let mut setup = SETUP.to_vec();
    setup.push("create task d.dotted.f finalize = d.dotted.\"x.y\" as select 2");
    setup.push("create database e clone d");
    let session = session(&setup);
    for schema in ["full", "part", "dotted"] {
        let source = root_of(&session, &format!("d.{schema}"), "F");
        let clone = root_of(&session, &format!("e.{schema}"), "F");
        assert_ne!(source, "- -", "{schema}");
        assert!(!clone.ends_with(" -"), "{schema}: {clone}");
        assert!(clone.contains("E."), "{schema}: {clone}");
    }
}

#[test]
fn a_schema_clone_keeps_the_roots() {
    let mut setup = SETUP.to_vec();
    setup.push("create schema d.full2 clone d.full");
    setup.push("create schema d.part2 clone d.part");
    let session = session(&setup);
    for schema in ["full2", "part2"] {
        let clone = root_of(&session, &format!("d.{schema}"), "F");
        let shown = schema.to_uppercase();
        assert!(clone.ends_with(&format!(" D.{shown}.A")), "{clone}");
    }
}

/// A root in another schema, which Snowflake refuses (#1332), is left as it was
/// written: it doesn't become the clone's task of the same name.
#[test]
fn a_root_that_is_not_cloned_stays_as_written() {
    let mut setup = SETUP.to_vec();
    setup.push("create task d.dotted.a schedule = '1 minute' as select 1");
    // Only a root whose clauses aren't read is taken from another schema.
    setup.push("create task d.full.z execute as user tester after d.full.a as select 1");
    setup.push("create task d.dotted.g finalize = d.full.z as select 2");
    setup.push("create schema d.dotted2 clone d.dotted");
    let session = session(&setup);
    assert_eq!(root_of(&session, "d.dotted2", "G"), "- -");
}

/// The whole name of a task comes first, also one that reads as a qualified
/// name, before the clone and after it.
#[test]
fn a_name_with_a_dot_is_not_taken_apart() {
    let mut setup = SETUP.to_vec();
    setup.extend([
        "create task d.part.\"PART.A\" schedule = '1 minute' as select 1",
        "create task d.part.g finalize = \"PART.A\" as select 2",
        "create schema d.part2 clone d.part",
    ]);
    let whole = session(&setup);
    assert!(root_of(&whole, "d.part2", "G").contains("PART.A"));
    assert!(!root_of(&whole, "d.part2", "G").contains("PART2.PART2"));

    let mut setup = SETUP.to_vec();
    setup.extend([
        "create task d.part.\"PART2.A\" schedule = '1 minute' as select 1",
        "create schema d.part2 clone d.part",
    ]);
    let other = session(&setup);
    let root = root_of(&other, "d.part2", "F");
    assert!(root.ends_with(" D.PART2.A"), "{root}");
}
