//! `UNDROP SCHEMA` and `UNDROP DATABASE` (issue #658). The schema form is as
//! recorded on Snowflake, 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_catalog::SqliteStore;
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

struct Session {
    svc: Service,
    token: String,
}

impl Session {
    fn new() -> Self {
        Self::with(Service::new(clock()))
    }

    /// One whose metadata is in SQLite.
    fn stored() -> Self {
        let catalog = SqliteStore::in_memory().unwrap();
        Self::with(Service::with_catalog(clock(), Arc::new(catalog)))
    }

    fn with(svc: Service) -> Self {
        let this = Self::of(svc);
        for sql in ["create database d", "use schema d.public"] {
            this.run(sql);
        }
        this
    }

    fn of(svc: Service) -> Self {
        let token = Self::login(&svc);
        Self { svc, token }
    }

    fn login(svc: &Service) -> String {
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        svc.login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token
    }

    fn run(&self, sql: &str) -> QueryOutcome {
        self.svc
            .execute(&self.token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn error(&self, sql: &str) -> (String, String, String) {
        let error = match self.svc.execute(&self.token, sql) {
            Ok(_) => panic!("{sql} succeeded"),
            Err(e) => e.error,
        };
        (error.code, error.sqlstate, error.message)
    }

    fn code(&self, sql: &str) -> String {
        self.error(sql).0
    }

    /// The rows, each with its cells joined by `|`.
    fn rows(&self, sql: &str) -> Vec<String> {
        let shown = |v: &Value| match v {
            Value::Null => "NULL".into(),
            Value::Text(t) => t.clone(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let out = self.run(sql);
        out.rows
            .iter()
            .map(|row| row.iter().map(shown).collect::<Vec<_>>().join("|"))
            .collect()
    }

    /// The named columns of every row of a `SHOW`, joined by `|`.
    fn cells(&self, sql: &str, names: &[&str]) -> Vec<String> {
        let out = self.run(sql);
        let at: Vec<usize> = names
            .iter()
            .map(|n| out.columns.iter().position(|c| c.name == *n).unwrap())
            .collect();
        out.rows
            .iter()
            .map(|row| {
                at.iter()
                    .map(|i| match &row[*i] {
                        Value::Null => "NULL".into(),
                        Value::Text(t) => t.clone(),
                        Value::Number { unscaled, .. } => unscaled.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    }

    fn status(&self, sql: &str) -> String {
        self.rows(sql).remove(0)
    }
}

fn clock() -> Arc<VirtualClock> {
    Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    )))
}

/// Every test runs with both metadata stores.
fn both(test: impl Fn(&Session)) {
    test(&Session::new());
    test(&Session::stored());
}

fn source(s: &Session) {
    for sql in [
        "create role r",
        "create schema d.a",
        "create table p (id int primary key)",
        "create table t (a int references p (id), n int autoincrement order)",
        "insert into t (a) values (1)",
        "create table early (x int)",
        "create view v as select a from t",
        "create sequence q",
        "create stage g file_format = (type = csv compression = none)",
        "copy into @g/f from (select 1)",
        "drop table early",
        "create table d.public.outside (a int references d.a.p (id))",
        "grant usage on schema d.a to role r",
        "grant select on table t to role r",
    ] {
        s.run(sql);
    }
}

fn held(s: &Session, on: &str) -> Vec<String> {
    let mut rows = s.cells(
        &format!("show grants on {on}"),
        &["privilege", "grantee_name"],
    );
    rows.retain(|row| !row.starts_with("OWNERSHIP"));
    rows
}

#[test]
fn a_dropped_schema_comes_back_with_everything() {
    both(|s| {
        source(s);
        s.run("drop schema d.a");
        assert_eq!(s.code("select * from d.a.t"), "002003");
        assert_eq!(s.code("undrop table d.a.t"), "002003");
        assert!(
            !s.cells("show schemas in database d", &["name"])
                .contains(&"A".into())
        );
        assert_eq!(s.cells("show tables in database d", &["name"]), ["OUTSIDE"]);
        assert_eq!(
            s.status("undrop schema d.a"),
            "Schema A successfully restored."
        );
        assert_eq!(s.cells("show tables in schema d.a", &["name"]), ["P", "T"]);
        assert_eq!(s.rows("select a from d.a.v"), ["1"]);
        s.run("insert into d.a.t (a) values (2)");
        assert_eq!(s.rows("select n from d.a.t order by n"), ["1", "2"]);
        assert_eq!(s.cells("show stages in schema d.a", &["name"]), ["G"]);
        assert_eq!(s.cells("show sequences in schema d.a", &["name"]), ["Q"]);
        assert_eq!(held(s, "schema d.a"), ["USAGE|R"]);
        assert_eq!(held(s, "table d.a.t"), ["SELECT|R"]);
        // Foreign keys into, out of and within the schema are all there.
        assert_eq!(
            s.cells("show imported keys in table d.a.t", &["fk_name"])
                .len(),
            1
        );
        assert_eq!(
            s.cells("show imported keys in table d.public.outside", &["fk_name"])
                .len(),
            1
        );
        // What was dropped before the schema can still come back.
        s.run("undrop table d.a.early");
    });
}

#[test]
fn a_dropped_database_comes_back_with_everything() {
    both(|s| {
        source(s);
        s.run("create schema d.gone");
        s.run("create table d.gone.x (a int)");
        s.run("drop schema d.gone");
        s.run("drop database d");
        assert_eq!(s.cells("show databases", &["name"]), Vec::<String>::new());
        assert_eq!(s.code("undrop schema d.a"), "002003");
        assert_eq!(
            s.status("undrop database d"),
            "Database D successfully restored."
        );
        assert_eq!(s.rows("select a from d.a.t"), ["1"]);
        assert_eq!(held(s, "schema d.a"), ["USAGE|R"]);
        assert_eq!(held(s, "table d.a.t"), ["SELECT|R"]);
        assert_eq!(
            s.cells("show imported keys in table d.public.outside", &["fk_name"])
                .len(),
            1
        );
        s.run("undrop schema d.gone");
        s.run("undrop table d.a.early");
        assert_eq!(s.rows("select count(*) from d.gone.x"), ["0"]);
    });
}

#[test]
fn replaced_and_missing_containers() {
    both(|s| {
        assert_eq!(
            s.error("undrop schema nope"),
            (
                "090025".into(),
                "02000".into(),
                "Schema NOPE did not exist or was purged.".into()
            )
        );
        assert_eq!(s.code("undrop database nope"), "090025");
        assert_eq!(s.code("undrop schema nodb.x"), "002003");
        assert_eq!(s.code("undrop schema if exists x"), "001003");
        s.run("create schema d.a");
        s.run("create table d.a.one (x int)");
        let (code, _, message) = s.error("undrop schema d.a");
        assert_eq!(code, "002002");
        assert!(message.ends_with("Object 'A' already exists."), "{message}");
        assert_eq!(s.code("undrop database d"), "002002");
        s.run("create or replace schema d.a");
        assert_eq!(s.code("undrop schema d.a"), "002002");
        s.run("drop schema d.a");
        // The last dropped one, then nothing is in the way of the one before
        // only after it is gone again.
        s.run("undrop schema d.a");
        assert_eq!(
            s.cells("show tables in schema d.a", &["name"]),
            Vec::<String>::new()
        );
        // Undrop does not make it current.
        s.run("use schema d.public");
        s.run("drop schema d.a");
        s.run("undrop schema d.a");
        assert_eq!(s.rows("select current_schema()"), ["PUBLIC"]);
        s.run("create or replace database d");
        s.run("drop database d");
        s.run("undrop database d");
        assert_eq!(
            s.cells("show tables in database d", &["name"]),
            Vec::<String>::new()
        );
    });
}

/// A transaction and an identity column reach a table of a dropped schema.
#[test]
fn a_rollback_reaches_a_dropped_schema() {
    let clock = clock();
    let memory = Session::with(Service::new(clock.clone()));
    let sqlite = Arc::new(SqliteStore::in_memory().unwrap());
    let stored = Session::with(Service::with_catalog(clock.clone(), sqlite));
    for s in [memory, stored] {
        s.run("create schema d.a");
        clock.advance_micros(1);
        s.run("create table d.a.t (a int)");
        s.run("insert into d.a.t values (1)");
        let other = Session::login(&s.svc);
        for drop in ["drop schema d.a", "drop database d"] {
            s.run("begin");
            s.run("insert into d.a.t values (2)");
            s.svc.execute(&other, drop).unwrap();
            s.run("rollback");
            let undrop = drop.replace("drop", "undrop");
            s.svc.execute(&other, &undrop).unwrap();
            assert_eq!(s.rows("select a from d.a.t"), ["1"], "{drop}");
        }
    }
}

/// Recorded: a change of a table meanwhile doesn't lose its key into a
/// dropped schema or database.
#[test]
fn an_alter_keeps_the_keys_into_a_dropped_schema() {
    both(|s| {
        s.run("create database other");
        s.run("create schema other.a");
        s.run("create table other.a.p (id int primary key)");
        s.run("create table d.public.c (x int references other.a.p (id))");
        for (drop, undrop) in [
            ("drop schema other.a", "undrop schema other.a"),
            ("drop database other", "undrop database other"),
        ] {
            s.run(drop);
            s.run(&format!(
                "alter table d.public.c add column {} int",
                drop.replace(['.', ' '], "_")
            ));
            s.run(undrop);
            assert_eq!(
                s.cells("show imported keys in table d.public.c", &["fk_name"])
                    .len(),
                1,
                "{drop}"
            );
        }
    });
}
