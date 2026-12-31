//! A data directory that a later version of snowmock wrote, with a column type
//! that this one doesn't know (ADR 0019): only the table and the view that have
//! it fail, and nothing changes what is stored.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::Arc;

use snowmock_catalog::{MetadataStore, ObjectKey, SqliteStore, Table};
use snowmock_core::{SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};
use snowmock_storage::PartitionStore;

/// No type of Snowflake or of snowmock.
const TYPE: &str = "HOLOGRAM(7)";

struct Dir {
    path: PathBuf,
    svc: Service,
    token: String,
}

impl Dir {
    /// `d.s` has `bad` with a column of the unknown type, `good`, and `child`,
    /// which refers to `bad`. The view `d.o.v` has such a column too.
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("snowmock-unknown-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
        let catalog = Arc::new(SqliteStore::open(&path.join("metadata.sqlite3")).unwrap());
        let files = PartitionStore::local(&path).unwrap();
        let svc = Service::with_storage(Arc::new(clock), catalog.clone(), files);
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let token = svc
            .login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token;
        let this = Self { path, svc, token };
        for sql in [
            "create database d",
            "create database e",
            "create table e.public.t (a int)",
            "create schema d.s",
            "create schema d.o",
            "create role r",
            "create table d.s.bad (id varchar(36) primary key, n int)",
            "create table d.s.good (a int)",
            "insert into d.s.good values (1)",
            "create table d.s.child (id varchar(36), foreign key (id) references d.s.bad (id))",
            "create view d.o.v as select id from d.s.bad",
        ] {
            this.run(sql);
        }
        let mut bad = catalog.table("D", "S", "BAD").unwrap().unwrap();
        bad.columns[0].ty = SfType::stored(TYPE);
        catalog.update_table(("D", "S", "BAD"), bad).unwrap();
        let mut view = catalog.object(&view_key()).unwrap().unwrap();
        for text in view.properties.values_mut() {
            *text = text.replace("VARCHAR(36)", TYPE);
        }
        catalog.update_object(&view_key(), view).unwrap();
        this
    }

    fn run(&self, sql: &str) -> Vec<Vec<Value>> {
        self.svc
            .execute(&self.token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
            .rows
    }

    /// The texts of the rows, for a search.
    fn shown(&self, sql: &str) -> String {
        format!("{:?}", self.run(sql))
    }

    fn refused(&self, sql: &str) {
        let error = self.svc.execute(&self.token, sql).unwrap_err().error;
        assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {error}");
        assert!(error.message.contains(TYPE), "{sql}: {error}");
    }

    /// `bad` as the catalog on disk has it.
    fn stored(&self) -> Table {
        let catalog = SqliteStore::open(&self.path.join("metadata.sqlite3")).unwrap();
        let mut tables = catalog.tables(Some("D"), Some("S")).unwrap().into_iter();
        tables.find(|t| t.name == "BAD").unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn view_key() -> ObjectKey {
    ObjectKey {
        kind: "VIEW".into(),
        database: Some("D".into()),
        schema: Some("O".into()),
        name: "V".into(),
        signature: String::new(),
    }
}

#[test]
fn what_uses_the_table_or_the_view_is_refused() {
    let d = Dir::new("refused");
    for sql in [
        "select * from d.s.bad",
        "select n from d.s.bad",
        "insert into d.s.bad (n) values (1)",
        "insert into d.s.bad values ('a', 1)",
        "update d.s.bad set n = 1",
        "delete from d.s.bad",
        "truncate table d.s.bad",
        "merge into d.s.bad b using d.s.good g on b.n = g.a when matched then delete",
        "describe table d.s.bad",
        "show columns in table d.s.bad",
        "alter table d.s.bad add column x int",
        "alter table d.s.bad rename to d.s.other",
        "create table d.s.copy as select * from d.s.bad",
        "create table d.s.copy like d.s.bad",
        "create table d.s.copy clone d.s.bad",
        "create schema d.copy clone d.s",
        "create database copy clone d",
        "select get_ddl('table', 'd.s.bad')",
        "select get_ddl('schema', 'd.s')",
        "select * from d.o.v",
        "describe view d.o.v",
        "create table d.s.copy like d.o.v",
    ] {
        d.refused(sql);
    }
    assert_eq!(d.stored().columns[0].ty.to_string(), TYPE);
}

#[test]
fn lists_show_the_table_and_go_on() {
    let d = Dir::new("lists");
    for sql in [
        "show tables in schema d.s",
        "show tables in database d",
        "show tables in account",
        "show objects in schema d.s",
        "show primary keys in database d",
        "select table_name from d.information_schema.tables",
        "select table_name from d.information_schema.table_constraints",
        "show grants to role public",
    ] {
        let shown = d.shown(sql);
        assert!(shown.contains("BAD"), "{sql}: {shown}");
    }
    for sql in [
        "show columns in schema d.s",
        "show columns in database d",
        "show columns in account",
    ] {
        let shown = d.shown(sql);
        let ty = r#"{\"type\":\"HOLOGRAM(7)\",\"nullable\":"#;
        assert!(shown.contains(ty), "{sql}: {shown}");
        assert!(shown.contains("GOOD"), "{sql}: {shown}");
    }
    let types = d.shown(
        "select table_name, data_type, numeric_precision, character_maximum_length \
         from d.information_schema.columns where column_name = 'ID' order by 1",
    );
    assert_eq!(types.matches(r#"Text("HOLOGRAM"), Null, Null"#).count(), 2);
    // The foreign key of a table that is all right.
    assert!(
        d.shown("show imported keys in table d.s.child")
            .contains("BAD")
    );
    assert!(
        d.shown("select get_ddl('table', 'd.s.child')")
            .contains("BAD")
    );
    d.run("show grants to role r");
    d.run("grant select on all tables in schema d.s to role r");
    d.run("create schema d.o2 clone d.o");
}

#[test]
fn other_tables_are_renamed_and_the_type_stays() {
    let d = Dir::new("renames");
    for sql in [
        "alter table e.public.t rename to e.public.t2",
        "alter table e.public.t2 rename column a to b",
        "alter table d.s.good rename to d.s.better",
        "alter table d.s.child rename to d.s.child2",
        "select b from e.public.t2",
        "select a from d.s.better",
        "create sequence d.s.q",
        "alter sequence d.s.q rename to d.s.q2",
    ] {
        d.run(sql);
    }
    assert_eq!(d.stored().columns[0].ty.to_string(), TYPE);
    d.run("drop table d.s.bad");
    assert!(!d.shown("show tables in schema d.s").contains("BAD"));
    d.run("undrop table d.s.bad");
    assert_eq!(d.stored().columns[0].ty.to_string(), TYPE);
    d.refused("select * from d.s.bad");
    d.run("drop view d.o.v");
    d.run("drop schema d.s");
    d.run("undrop schema d.s");
    assert_eq!(d.stored().columns[0].ty.to_string(), TYPE);
}

/// A temporary table can hide the one with the type.
#[test]
fn a_temporary_table_hides_it() {
    let d = Dir::new("hidden");
    d.run("create temporary table d.s.bad (x int)");
    d.run("insert into d.s.bad values (5)");
    assert!(d.shown("select x from d.s.bad").contains('5'));
    d.run("show tables in database d");
    let types = "select data_type from d.information_schema.columns where table_name = 'BAD'";
    let shown = d.shown(types);
    assert!(shown.contains("HOLOGRAM"), "{shown}");
    assert!(shown.contains("NUMBER"), "{shown}");
    d.refused("create schema d.copy clone d.s");
    d.refused("create database copy clone d");
    d.run("drop table d.s.bad");
    d.refused("select * from d.s.bad");
    assert_eq!(d.stored().columns[0].ty.to_string(), TYPE);
}

/// Grants need the table's name and owner alone.
#[test]
fn roles_and_grants_go_on() {
    let d = Dir::new("grants");
    for sql in [
        "grant select on table d.s.bad to role r",
        "show grants on table d.s.bad",
        "revoke select on table d.s.bad from role r",
        "grant ownership on all tables in schema d.s to role r copy current grants",
        "create or replace role r",
        "drop role r",
        "create table if not exists d.s.bad (a int)",
        "show as resource tables in schema d.s",
        "show as resource views in database d",
    ] {
        d.run(sql);
    }
    assert_eq!(d.stored().columns[0].ty.to_string(), TYPE);
    let error = |sql: &str| d.svc.execute(&d.token, sql).unwrap_err().error.code;
    assert_eq!(error("create table d.s.bad (a int)"), "002002");
    d.run("create or replace table d.s.bad (a int)");
    assert_eq!(d.shown("select * from d.s.bad"), "[]");
}
