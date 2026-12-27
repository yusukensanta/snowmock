//! `DATA_RETENTION_TIME_IN_DAYS` of databases, schemas and tables, and what
//! inherits it (#1011). Recorded on 2026-12-27, but for what a database gives.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

struct Session(Service, String);

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let service = Service::new(Arc::new(clock));
        let credentials = Credentials {
            account: None,
            user: Some("retention".into()),
        };
        let login = service.login(&credentials, &RequestedContext::default());
        let session = Self(service, login.unwrap().session_token);
        session.run("create database d");
        session.run("create schema d.s");
        session
    }

    fn run(&self, sql: &str) {
        self.0.execute(&self.1, sql).unwrap();
    }

    fn error(&self, sql: &str) -> (String, String) {
        match self.0.execute(&self.1, sql) {
            Ok(_) => ("ok".to_string(), String::new()),
            Err(failed) => (failed.error.code, failed.error.message),
        }
    }

    /// `name=value` of each row, in the order of the names.
    fn pairs(&self, sql: &str, name: &str, value: &str) -> String {
        let out = self.0.execute(&self.1, sql).unwrap();
        let at = |column: &str| out.columns.iter().position(|c| c.name == column).unwrap();
        let text = |v: &Value| match v {
            Value::Text(text) => text.clone(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let (name, value) = (at(name), at(value));
        let mut pairs: Vec<String> = out
            .rows
            .iter()
            .map(|row| format!("{}={}", text(&row[name]), text(&row[value])))
            .collect();
        pairs.sort();
        pairs.join(" ")
    }

    /// What `SHOW TABLES` says of the tables of `d.s`.
    fn tables(&self) -> String {
        self.pairs("show tables in schema d.s", "name", "retention_time")
    }

    fn schema(&self) -> String {
        self.pairs(
            "show schemas like 's' in database d",
            "name",
            "retention_time",
        )
    }

    fn database(&self) -> String {
        self.pairs("show databases like 'd'", "name", "retention_time")
    }
}

#[test]
fn a_table_without_its_own_follows_its_schema() {
    let s = Session::new();
    s.run("create or replace schema d.s data_retention_time_in_days = 5");
    s.run("create table d.s.p (a int)");
    s.run("create transient table d.s.tr (a int)");
    s.run("create temporary table d.s.tm (a int)");
    s.run("create table d.s.own (a int) data_retention_time_in_days = 0");
    assert_eq!(s.schema(), "S=5");
    assert_eq!(s.tables(), "OWN=0 P=5 TM=1 TR=1");
    let info = "select table_name, retention_time from d.information_schema.tables \
                where table_schema = 'S'";
    assert_eq!(
        s.pairs(info, "TABLE_NAME", "RETENTION_TIME"),
        "OWN=0 P=5 TM=0 TR=1"
    );
    let schemata = "select schema_name, retention_time from d.information_schema.schemata \
                    where schema_name = 'S'";
    assert_eq!(s.pairs(schemata, "SCHEMA_NAME", "RETENTION_TIME"), "S=5");

    s.run("alter schema d.s set data_retention_time_in_days = 3");
    assert_eq!(s.tables(), "OWN=0 P=3 TM=1 TR=1");
    s.run("alter schema d.s unset data_retention_time_in_days");
    assert_eq!(
        (s.schema().as_str(), s.tables().as_str()),
        ("S=1", "OWN=0 P=1 TM=1 TR=1")
    );
    s.run("alter schema d.s set data_retention_time_in_days = 0");
    assert_eq!(s.tables(), "OWN=0 P=0 TM=0 TR=0");
}

#[test]
fn a_schema_without_its_own_follows_its_database() {
    let s = Session::new();
    s.run("create table d.s.p (a int)");
    s.run("create transient schema d.t");
    s.run("alter database d set data_retention_time_in_days = 4");
    assert_eq!((s.database().as_str(), s.schema().as_str()), ("D=4", "S=4"));
    assert_eq!(s.tables(), "P=4");
    let transient = s.pairs(
        "show schemas like 't' in database d",
        "name",
        "retention_time",
    );
    assert_eq!(transient, "T=1");
    let databases = "select database_name, retention_time from d.information_schema.databases \
                     where database_name = 'D'";
    assert_eq!(s.pairs(databases, "DATABASE_NAME", "RETENTION_TIME"), "D=4");
    s.run("alter database d unset data_retention_time_in_days");
    assert_eq!((s.database().as_str(), s.tables().as_str()), ("D=1", "P=1"));

    s.run("create database z data_retention_time_in_days = 0");
    s.run("create table z.public.p (a int)");
    let z = s.pairs("show tables in schema z.public", "name", "retention_time");
    assert_eq!(z, "P=0");
}

#[test]
fn values_out_of_range() {
    let s = Session::new();
    s.run("create transient schema d.t");
    let long = "SQL compilation error:\nExceeds maximum allowable retention time (90 day(s)).";
    let invalid = |shown: &str| {
        format!(
            "SQL compilation error:\ninvalid value [{shown}] for parameter \
             'DATA_RETENTION_TIME_IN_DAYS'"
        )
    };
    for (sql, code, message) in [
        (
            "alter schema d.s set data_retention_time_in_days = 91",
            "001048",
            long.to_string(),
        ),
        (
            "alter schema d.s set data_retention_time_in_days = -1",
            "001008",
            invalid("-1"),
        ),
        (
            "alter schema d.s set data_retention_time_in_days = 1.5",
            "001008",
            invalid("1.5"),
        ),
        (
            "alter schema d.s set data_retention_time_in_days = '4'",
            "001008",
            invalid("'4'"),
        ),
        (
            "alter schema d.t set data_retention_time_in_days = 2",
            "001008",
            invalid("2"),
        ),
        (
            "create transient schema d.u data_retention_time_in_days = 2",
            "001008",
            invalid("2"),
        ),
        (
            "create schema d.u data_retention_time_in_days = 91",
            "001048",
            long.to_string(),
        ),
        (
            "create transient database y data_retention_time_in_days = 2",
            "001008",
            invalid("2"),
        ),
    ] {
        assert_eq!(s.error(sql), (code.to_string(), message), "{sql}");
    }
    s.run("alter schema if exists d.nothing set data_retention_time_in_days = 1");
    let missing = s.error("alter schema d.nothing unset data_retention_time_in_days");
    assert_eq!(missing.0, "002003");
    for sql in [
        "alter schema d.s set comment = 'x'",
        "alter schema d.s set data_retention_time_in_days = 1 comment = 'x'",
    ] {
        assert_ne!(s.error(sql).0, "ok", "{sql}");
    }
}

/// A table with no Time Travel can't be restored, also when it has that from
/// its schema.
#[test]
fn a_table_that_inherits_no_retention_is_not_kept() {
    let s = Session::new();
    s.run("alter schema d.s set data_retention_time_in_days = 0");
    s.run("create table d.s.p (a int)");
    s.run("drop table d.s.p");
    assert_eq!(s.error("undrop table d.s.p").0, "090025");
    s.run("create table d.s.q (a int) data_retention_time_in_days = 1");
    s.run("drop table d.s.q");
    s.run("undrop table d.s.q");
    // The schema itself comes back.
    s.run("drop schema d.s");
    s.run("undrop schema d.s");
    assert_eq!(s.schema(), "S=0");
}

#[test]
fn a_clone_keeps_what_its_source_had_set() {
    let s = Session::new();
    s.run("alter schema d.s set data_retention_time_in_days = 6");
    s.run("create schema d.c clone d.s");
    s.run("create transient schema d.t clone d.s");
    let of = |name: &str| {
        let sql = format!("show schemas like '{name}' in database d");
        s.pairs(&sql, "name", "retention_time")
    };
    assert_eq!((of("c"), of("t")), ("C=6".to_string(), "T=1".to_string()));
}

/// The session's own tables go by what their schema says now.
#[test]
fn a_temporary_table_follows_its_schema_as_it_is_now() {
    let s = Session::new();
    s.run("alter schema d.s set data_retention_time_in_days = 0");
    s.run("create temporary table d.s.p (a int)");
    s.run("alter schema d.s set data_retention_time_in_days = 1");
    s.run("drop table d.s.p");
    s.run("undrop table d.s.p");
    s.run("alter schema d.s set data_retention_time_in_days = 0");
    s.run("drop table d.s.p");
    assert_eq!(s.error("undrop table d.s.p").0, "090025");
}

#[test]
fn an_alter_takes_nothing_behind_its_value() {
    let s = Session::new();
    s.run("create table d.s.t (a int)");
    for sql in [
        "alter schema d.s set data_retention_time_in_days = 1; drop table d.s.t",
        "alter schema d.s set data_retention_time_in_days = 1 0",
        "alter schema d.s unset data_retention_time_in_days; drop table d.s.t",
    ] {
        assert_ne!(s.error(sql).0, "ok", "{sql}");
    }
    assert_eq!((s.schema().as_str(), s.tables().as_str()), ("S=1", "T=1"));
    s.run("alter schema d.s set data_retention_time_in_days = 2;");
    assert_eq!(s.schema(), "S=2");
}
