//! `SHOW TABLES HISTORY`: dropped tables are listed too (recorded 2027-01-01,
//! `tests/recorded_time_travel/undrop.txt` and `dropped_and_retention.txt`).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_catalog::{MemoryStore, MetadataStore, SqliteStore};
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};
use snowmock_storage::PartitionStore;

struct Session(Service, String, VirtualClock);

impl Session {
    fn over(catalog: Arc<dyn MetadataStore>) -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_761_600_000_000));
        let files = PartitionStore::in_memory();
        let svc = Service::with_storage(Arc::new(clock.clone()), catalog, files);
        let credentials = Credentials {
            account: None,
            user: Some("history".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let session = Self(svc, login.unwrap().session_token, clock);
        session.run("create database d");
        session.run("create schema d.s");
        session
    }

    fn run(&self, sql: &str) -> QueryOutcome {
        self.2.advance_micros(1_000_000);
        let out = self.0.execute(&self.1, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    /// `name rows days live|dropped` of each table listed, in order.
    fn listed(&self, sql: &str) -> Vec<String> {
        let out = self.run(sql);
        let at = |column: &str| out.columns.iter().position(|c| c.name == column).unwrap();
        let text = |v: &Value| match v {
            Value::Text(text) => text.clone(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let places = ["name", "rows", "retention_time"].map(at);
        let dropped = at("dropped_on");
        out.rows
            .iter()
            .map(|row| {
                let mut cells: Vec<String> = places.iter().map(|&at| text(&row[at])).collect();
                let live = row[dropped] == Value::Null;
                cells.push(if live { "live" } else { "dropped" }.to_string());
                cells.join(" ")
            })
            .collect()
    }
}

fn each_store(test: impl Fn(&Session)) {
    test(&Session::over(Arc::new(MemoryStore::new())));
    test(&Session::over(Arc::new(SqliteStore::in_memory().unwrap())));
}

#[test]
fn dropped_and_replaced_tables_are_listed_before_the_live_one() {
    each_store(|s| {
        for sql in [
            "create table d.s.u (a int)",
            "insert into d.s.u values (1)",
            "drop table d.s.u",
            "create table d.s.u (a int)",
            "insert into d.s.u values (1), (2)",
            "create or replace table d.s.u (a int) data_retention_time_in_days = 5",
            "create table d.s.a (a int)",
            "create table d.public.other (a int)",
            "drop table d.public.other",
        ] {
            s.run(sql);
        }
        let all = ["A 0 1 live", "U 1 1 dropped", "U 2 1 dropped", "U 0 5 live"];
        assert_eq!(s.listed("show tables history in schema d.s"), all);
        assert_eq!(
            s.listed("show tables history like 'u' in schema d.s"),
            all[1..]
        );
        assert_eq!(
            s.listed("show tables history in schema d.s limit 2"),
            all[..2]
        );
        assert_eq!(
            s.listed("show tables history in database d"),
            [&["OTHER 0 1 dropped"][..], &all[..]].concat()
        );
        assert_eq!(s.run("show tables in schema d.s").rows.len(), 2);

        // `UNDROP` takes the one that was dropped last out of the list.
        s.run("alter table d.s.u rename to d.s.v");
        s.run("undrop table d.s.u");
        assert_eq!(
            s.listed("show tables history in schema d.s"),
            ["A 0 1 live", "U 1 1 dropped", "U 2 1 live", "V 0 5 live"]
        );
    });
}

#[test]
fn the_columns_are_those_of_show_tables_and_dropped_on() {
    each_store(|s| {
        s.run("create table d.s.t (a int)");
        s.run("drop table d.s.t");
        let names = |sql: &str| -> Vec<String> {
            let out = s.run(sql);
            out.columns.iter().map(|c| c.name.clone()).collect()
        };
        let mut plain = names("show tables in schema d.s");
        assert_eq!(plain[10], "retention_time");
        plain.insert(11, "dropped_on".into());
        assert_eq!(names("show tables history in schema d.s"), plain);
        // Without the time, but with the table.
        let terse = s.run("show terse tables history in schema d.s");
        assert_eq!(terse.columns.len(), 5);
        assert_eq!(terse.rows.len(), 1);
    });
}

#[test]
fn a_dropped_schema_takes_its_dropped_tables_out_of_the_list() {
    each_store(|s| {
        s.run("create table d.s.t (a int)");
        s.run("drop table d.s.t");
        let all = "show tables history in database d";
        assert_eq!(s.listed(all), ["T 0 1 dropped"]);
        s.run("drop schema d.s");
        assert_eq!(s.listed(all), [""; 0]);
        s.run("undrop schema d.s");
        assert_eq!(s.listed(all), ["T 0 1 dropped"]);
    });
}

#[test]
fn a_temporary_table_stands_for_the_one_that_it_hides() {
    each_store(|s| {
        for sql in [
            "create table d.s.t (a int)",
            "create or replace table d.s.t (a int)",
            "insert into d.s.t values (1)",
            "create temporary table d.s.t (a int)",
            "insert into d.s.t values (1), (2)",
            "create temporary table d.s.b (a int)",
            "create table d.s.z (a int)",
        ] {
            s.run(sql);
        }
        assert_eq!(
            s.listed("show tables history in schema d.s"),
            ["B 0 1 live", "T 0 1 dropped", "T 2 1 live", "Z 0 1 live"]
        );
    });
}

#[test]
fn no_resource_has_a_history() {
    each_store(|s| {
        let sql = "show as resource tables history in schema d.s";
        let error = s.0.execute(&s.1, sql).unwrap_err().error;
        assert_eq!(error.code, "SNOWMOCK-0001");
    });
}
