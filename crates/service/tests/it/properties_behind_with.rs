//! A property behind `WITH` in a `CREATE` is kept (#1667, recorded 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Runs a statement, and gives its rows as text.
fn session() -> impl Fn(&str) -> Vec<Vec<String>> {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("with".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = move |sql: &str| {
        let done = svc
            .execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        let text = |value: &Value| match value {
            Value::Text(t) => t.clone(),
            other => format!("{other:?}"),
        };
        done.rows
            .iter()
            .map(|row| row.iter().map(text).collect())
            .collect()
    };
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t (a int)",
        "create stage st",
    ] {
        run(sql);
    }
    run
}

/// The comment that `SHOW <kind>` gives for `name`.
fn comment(run: &impl Fn(&str) -> Vec<Vec<String>>, kind: &str, name: &str) -> String {
    let rows = run(&format!(
        "show {kind} like '{name}' ->> select \"comment\" from $1"
    ));
    rows[0][0].clone()
}

#[test]
fn the_comment_is_kept() {
    let run = session();
    let copy = "as copy into t from @st";
    for (create, kind, name) in [
        (
            format!("create pipe p1 with comment = 'kept' {copy}"),
            "pipes",
            "p1",
        ),
        (
            format!("create pipe p2 auto_ingest = false with comment = 'kept' {copy}"),
            "pipes",
            "p2",
        ),
        (
            format!("create pipe p3 with auto_ingest = false comment = 'kept' {copy}"),
            "pipes",
            "p3",
        ),
        (
            format!("create pipe p4 with comment = 'kept' with auto_ingest = false {copy}"),
            "pipes",
            "p4",
        ),
        (
            format!("create pipe p5 with comment = 'kept' with tag (d.s.g = 'v') {copy}"),
            "pipes",
            "p5",
        ),
        (
            format!("create pipe p6 with tag (d.s.g = 'v') with comment = 'kept' {copy}"),
            "pipes",
            "p6",
        ),
        (
            "create tag g1 with comment = 'kept'".to_string(),
            "tags",
            "g1",
        ),
        (
            "create tag g2 allowed_values 'a' with comment = 'kept'".to_string(),
            "tags",
            "g2",
        ),
        (
            "create event table e with comment = 'kept'".to_string(),
            "event tables",
            "e",
        ),
        (
            "create materialized view m with comment = 'kept' as select a from t".to_string(),
            "materialized views",
            "m",
        ),
    ] {
        run(&create);
        assert_eq!(comment(&run, kind, name), "kept", "{create}");
    }
}

#[test]
fn get_ddl_writes_the_pipe_and_the_tag() {
    let run = session();
    run("create pipe p with comment = 'kept' as copy into t from @st");
    let ddl = run("select get_ddl('pipe', 'p')");
    assert_eq!(
        ddl[0][0],
        "create or replace pipe P auto_ingest=false comment='kept' as copy into t from @st;"
    );
    run("create tag g allowed_values 'a' with comment = 'kept'");
    let ddl = run("select get_ddl('tag', 'g')");
    assert_eq!(
        ddl[0][0],
        "create or replace tag G  allowed_values  'a' COMMENT='kept'\n;"
    );
}

#[test]
fn with_is_no_part_of_the_body_of_a_policy() {
    let run = session();
    for (kind, returns, body) in [
        ("masking policy", "string", "v"),
        ("row access policy", "boolean", "v = 'a'"),
    ] {
        run(&format!(
            "create or replace {kind} d.s.p as (v string) returns {returns} -> {body} with comment = 'c'"
        ));
        let described = run(&format!("desc {kind} p ->> select \"body\" from $1"));
        assert_eq!(described[0][0], body, "{kind}");
        let ddl = run("select get_ddl('policy', 'p')");
        let upper = returns.to_ascii_uppercase().replace("STRING", "VARCHAR");
        assert_eq!(
            ddl[0][0],
            format!(
                "create or replace {kind} P as (V VARCHAR) \nreturns {upper} ->\n{body}\nCOMMENT='c'\n;"
            )
        );
        run(&format!("drop {kind} p"));
    }
}

/// As without `WITH` (recorded 2027-01-01, `391930`).
#[test]
fn a_tag_behind_with_is_checked() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("with".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    let refused = svc.execute(&token, "create tag d.public.g with multi_value = false");
    assert_eq!(refused.unwrap_err().error.code, "391930");
}
