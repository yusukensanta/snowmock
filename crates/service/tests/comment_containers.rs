//! `COMMENT ON DATABASE | SCHEMA`. The schema forms and the errors were
//! recorded on Snowflake on 2026-12-26; a comment on a database that exists
//! wasn't.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

struct Session {
    svc: Service,
    token: String,
}

fn session() -> Session {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let user = Credentials {
        account: None,
        user: Some("comments".into()),
    };
    let login = svc.login(&user, &RequestedContext::default()).unwrap();
    let session = Session {
        token: login.session_token,
        svc,
    };
    session.run("create database d");
    session.run("create schema d.s");
    session
}

impl Session {
    fn run(&self, sql: &str) -> QueryOutcome {
        self.svc
            .execute(&self.token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn error(&self, sql: &str) -> (String, String) {
        match self.svc.execute(&self.token, sql) {
            Err(e) => (e.error.code, e.error.message),
            Ok(out) => panic!("{sql}: {:?}", out.rows),
        }
    }

    /// The comment that `SHOW <what>` gives for `name`.
    fn comment(&self, what: &str, name: &str) -> String {
        let out = self.run(&format!("show {what} like '{name}'"));
        let at = out.columns.iter().position(|c| c.name == "comment");
        match &out.rows[0][at.unwrap()] {
            Value::Text(t) => t.clone(),
            other => format!("{other:?}"),
        }
    }
}

#[test]
fn a_schema_and_a_database_get_a_comment() {
    let s = session();
    let done = [[Value::text("Statement executed successfully.")]];
    assert_eq!(s.run("comment on schema d.s is 'first'").rows, done);
    assert_eq!(s.comment("schemas", "s"), "first");
    s.run("use schema d.public");
    s.run("comment if exists on schema s is $$second$$");
    assert_eq!(s.comment("schemas", "s"), "second");
    s.run("comment on schema s is ''");
    assert_eq!(s.comment("schemas", "s"), "");
    assert_eq!(s.run("comment on database d is 'db'").rows, done);
    assert_eq!(s.comment("databases", "d"), "db");
}

#[test]
fn if_exists_is_about_the_named_object() {
    let s = session();
    for sql in [
        "comment if exists on schema d.nope is 'x'",
        "comment if exists on database nope is 'x'",
    ] {
        s.run(sql);
    }
    for (sql, code, what) in [
        (
            "comment on schema d.nope is 'x'",
            "002003",
            "Schema 'D.NOPE'",
        ),
        (
            "comment on database nope is 'x'",
            "002003",
            "Database 'NOPE'",
        ),
        (
            "comment on schema nope.s is 'x'",
            "002003",
            "Database 'NOPE'",
        ),
        (
            "comment if exists on schema nope.s is 'x'",
            "002003",
            "Database 'NOPE'",
        ),
        (
            "comment on schema d.information_schema is 'x'",
            "003001",
            "schema 'INFORMATION_SCHEMA'",
        ),
        ("comment on schema a.b.c is 'x'", "002043", "does not exist"),
        ("comment on database a.b is 'x'", "002043", "does not exist"),
    ] {
        let (got, message) = s.error(sql);
        assert_eq!(got, code, "{sql}: {message}");
        assert!(message.contains(what), "{sql}: {message}");
    }
}

#[test]
fn a_comment_commits_the_open_transaction() {
    let s = session();
    s.run("create table d.s.t (a int)");
    s.run("begin");
    s.run("insert into d.s.t values (1)");
    s.run("comment on schema d.s is 'x'");
    s.run("rollback");
    let count = s.run("select count(*) from d.s.t").rows;
    assert_eq!(
        count,
        [[Value::Number {
            unscaled: 1,
            scale: 0
        }]]
    );
}
