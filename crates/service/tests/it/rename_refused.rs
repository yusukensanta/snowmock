//! No pipe, secret or network rule gets another name (#1660, recorded 2027-01-01).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// `ok`, or the code and the message.
fn session() -> impl Fn(&str) -> String {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("renames".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let run = move |sql: &str| match svc.execute(&token, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{} {}", e.error.code, e.error.message),
    };
    for sql in [
        "create database d",
        "create schema d.s",
        "use schema d.s",
        "create table t (a int)",
        "create stage st",
        "create pipe p as copy into t from @st",
        "create secret se type = generic_string secret_string = 'x'",
        "create network rule nr type = ipv4 mode = ingress value_list = ('1.1.1.1')",
        "create network rule nr3 type = ipv4 mode = ingress value_list = ('1.1.1.1')",
    ] {
        assert_eq!(run(sql), "ok", "{sql}");
    }
    run
}

fn syntax(line: usize, position: usize, found: &str) -> String {
    format!(
        "001003 SQL compilation error:\nsyntax error line {line} at position {position} unexpected '{found}'."
    )
}

#[test]
fn a_pipe_and_a_secret_have_no_rename() {
    let run = session();
    for (sql, position) in [
        ("alter pipe p rename to q", 13),
        ("alter pipe nosuch rename to x", 18),
        ("alter pipe if exists nosuch rename to x", 28),
        ("alter pipe nosuch rename x", 18),
        ("alter secret se rename to x", 16),
        ("alter secret if exists nosuch rename to x", 30),
        ("alter secret nosuch rename", 20),
    ] {
        assert_eq!(run(sql), syntax(1, position, "rename"), "{sql}");
    }
    assert_eq!(
        run("Alter\n  Pipe \"Lower Name\" Rename To x"),
        syntax(2, 20, "Rename")
    );
    assert_eq!(
        run(
            "execute immediate $$\nbegin\n  alter pipe nosuch rename to x;\n  return 'ok';\nend\n$$"
        ),
        syntax(3, 20, "rename")
    );
    assert_eq!(run("alter pipe p set comment = 'rename to'"), "ok");
    assert_eq!(run("alter secret se set comment = 'c'"), "ok");
}

#[test]
fn a_network_rule_says_that_it_is_not_renamed() {
    let run = session();
    let unsupported = "000002 Unsupported feature 'renaming NETWORK_RULE'.";
    for sql in [
        "alter network rule nr rename to nr2",
        "alter network rule if exists nr rename to nr2",
        "alter network rule if exists nosuch rename to x",
    ] {
        assert_eq!(run(sql), unsupported, "{sql}");
    }
    // What is wrong with the names comes first.
    for (sql, code) in [
        ("alter network rule nosuch rename to x", "002003"),
        ("alter network rule nr rename to nr", "002002"),
        ("alter network rule nr rename to nr3", "002002"),
        ("alter network rule nr rename to nosuch_db.s.n", "002003"),
        ("alter network rule nr rename to nosuch_schema.n", "002003"),
    ] {
        assert!(run(sql).starts_with(code), "{sql}: {}", run(sql));
    }
    assert_eq!(run("alter network rule nr set comment = 'c'"), "ok");
    assert_eq!(run("describe network rule nr"), "ok");
}
