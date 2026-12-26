//! `CREATE <type> … CLONE` of other objects than tables, schemas and databases
//! (issue #867). Recorded on Snowflake, 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

struct Session {
    svc: Service,
    token: String,
}

impl Session {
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
}

fn session() -> Session {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let s = Session::of(Service::new(Arc::new(clock)));
    for sql in ["create database d", "use schema d.public"] {
        s.run(sql);
    }
    s
}

#[test]
fn a_file_format_clone_has_the_sources_options() {
    let s = session();
    s.run(
        "create file format ff type = csv field_delimiter = '|' skip_header = 1 comment = 'mine'",
    );
    s.run("create file format same clone ff");
    s.run("create file format own clone ff comment = 'own'");
    s.run("create file format more clone ff skip_header = 2");
    assert_eq!(
        s.cells("show file formats", &["name", "comment"]),
        ["FF|mine", "MORE|mine", "OWN|own", "SAME|mine"]
    );
    let options = |name: &str| s.cells(&format!("desc file format {name}"), &["property", "value"]);
    // Its name and comment apart.
    assert_eq!(options("same")[5..], options("ff")[5..]);
    assert!(options("more").contains(&"skip_header|2".to_string()));
    assert!(options("more").contains(&"field_delimiter||".to_string()));
    // Over itself.
    s.run("create or replace file format ff clone ff");
    assert_eq!(options("ff")[5..], options("same")[5..]);
    assert_eq!(s.code("create file format same clone ff"), "002002");
    assert_eq!(s.code("create file format x clone nope"), "002003");
    assert_eq!(
        s.code("create file format if not exists same clone nope"),
        "002003"
    );
}

#[test]
fn a_sequence_clone_goes_on_from_the_sources_next_value() {
    let s = session();
    s.run("create sequence sq start = 5 increment = 3 comment = 'mine'");
    assert_eq!(s.rows("select sq.nextval, sq.nextval"), ["5|8"]);
    s.run("create sequence sq2 clone sq");
    assert_eq!(s.rows("select sq2.nextval, sq2.nextval"), ["11|14"]);
    assert_eq!(s.rows("select sq.nextval"), ["11"]);
    assert_eq!(
        s.cells("show sequences like 'sq2'", &["interval", "comment"]),
        ["3|mine"]
    );
    for clause in ["increment = 10", "comment = 'own'"] {
        let sql = format!("create sequence sq3 clone sq {clause}");
        assert_eq!(s.code(&sql), "001003", "{sql}");
    }
}

#[test]
fn what_cannot_be_cloned_is_an_error_and_makes_nothing() {
    let s = session();
    for sql in [
        "create view v as select 1 a",
        "create function f(x int) returns int as 'x + 1'",
        "create procedure p() returns int language sql as 'begin return 1; end'",
        "create stage st",
        "create stage ext url = 's3://bucket/path'",
        "create warehouse w",
    ] {
        s.run(sql);
    }
    for (sql, code) in [
        ("create view v2 clone v", "001003"),
        ("create function f2 clone f", "001003"),
        ("create procedure p2 clone p", "001003"),
        ("create stage st2 clone st", "000002"),
        ("create stage ext2 clone ext", "SNOWMOCK-0001"),
        ("create stage st2 clone nope", "002003"),
        ("create warehouse w2 clone w", "SNOWMOCK-0001"),
        (
            "create warehouse w2 warehouse_size = 'small' clone w",
            "SNOWMOCK-0001",
        ),
        ("create role r clone public", "SNOWMOCK-0001"),
        ("create stream s clone x", "SNOWMOCK-0001"),
        ("create task t clone x", "SNOWMOCK-0001"),
        ("create materialized view mv clone v", "SNOWMOCK-0001"),
    ] {
        assert_eq!(s.code(sql), code, "{sql}");
    }
    assert_eq!(
        s.cells("show views like 'v%' in schema d.public", &["name"]),
        ["V"]
    );
    assert_eq!(s.cells("show warehouses like 'w%'", &["name"]), ["W"]);
    // The word is still a name and a value.
    s.run("create table clone (a int)");
    for sql in [
        "create stream s1 on table clone",
        "create stream s2 on table clone append_only = true",
        "create task after_it after clone as select 1",
        "create external table et location = @clone file_format = (type = csv)",
        "create service sv in compute pool clone from specification 'x'",
    ] {
        s.run(sql);
    }
    s.run("create warehouse clone");
    s.run("create task t2 warehouse = clone as select 1");
}

/// As a `CREATE` that finds its object, a clone that does leaves the open
/// transaction open.
#[test]
fn a_clone_that_finds_its_object_keeps_the_transaction() {
    let s = session();
    for sql in [
        "create table t (a int)",
        "create sequence sq",
        "create sequence other",
        "begin",
        "insert into t values (1)",
        "create sequence if not exists sq clone other",
    ] {
        s.run(sql);
    }
    assert_eq!(s.code("create sequence sq clone other"), "002002");
    s.run("rollback");
    assert_eq!(s.rows("select count(*) from t"), ["0"]);
}
