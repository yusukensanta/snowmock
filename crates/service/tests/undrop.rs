//! `UNDROP TABLE` (issue #658), as recorded on Snowflake, 2026-12-26.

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

#[test]
fn a_dropped_table_comes_back_with_what_it_had() {
    both(|s| {
        s.run("create role r");
        s.run("create table t (a int autoincrement order, v int) cluster by (v) comment = 'c'");
        s.run("insert into t (v) values (1)");
        s.run("grant select on table t to role r");
        s.run("create stage g file_format = (type = csv compression = none)");
        s.run("copy into @g/f from (select 7, 7)");
        s.run("copy into t from @g");
        let shown = "show tables like 't'";
        let columns = [
            "created_on",
            "comment",
            "cluster_by",
            "automatic_clustering",
            "rows",
        ];
        let before = s.cells(shown, &columns);
        s.run("drop table t");
        assert_eq!(s.code("select * from t"), "002003");
        assert_eq!(s.status("undrop table t"), "Table T successfully restored.");
        assert_eq!(s.cells(shown, &columns), before);
        // The load history is back: the file isn't loaded again.
        s.run("copy into t from @g");
        s.run("insert into t (v) values (2)");
        assert_eq!(
            s.rows("select a, v from t order by a"),
            ["1|1", "2|2", "7|7"]
        );
        let grants = s.cells("show grants on table t", &["privilege", "grantee_name"]);
        assert!(grants.contains(&"SELECT|R".to_string()), "{grants:?}");
    });
}

#[test]
fn the_last_dropped_one_comes_back_first() {
    both(|s| {
        let comment = |t: &str| s.cells(&format!("show tables like '{t}'"), &["comment"]);
        s.run("create table s (v int) comment = 'one'");
        s.run("drop table s");
        s.run("create table s (v int) comment = 'two'");
        s.run("drop table s");
        s.run("undrop table s");
        assert_eq!(comment("s"), ["two"]);
        assert_eq!(
            s.error("undrop table s"),
            (
                "002002".into(),
                "42710".into(),
                "SQL compilation error:\nObject 'S' already exists.".into()
            )
        );
        s.run("alter table s rename to s2");
        s.run("undrop table s");
        assert_eq!(comment("s"), ["one"]);
        assert_eq!(s.code("undrop table s2"), "002002");
        // A replaced table is a dropped one.
        s.run("create or replace table s (v int) comment = 'three'");
        assert_eq!(s.code("undrop table s"), "002002");
        s.run("alter table s rename to s3");
        s.run("undrop table s");
        assert_eq!(comment("s"), ["one"]);
    });
}

#[test]
fn what_cannot_come_back() {
    both(|s| {
        assert_eq!(
            s.error("undrop table nope"),
            (
                "090025".into(),
                "02000".into(),
                "Table NOPE did not exist or was purged.".into()
            )
        );
        s.run("create table r0 (a int) data_retention_time_in_days = 0");
        s.run("drop table r0");
        assert_eq!(s.code("undrop table r0"), "090025");
        s.run("create transient table tr (a int)");
        s.run("drop table tr");
        s.run("undrop table tr");
        s.run("alter table tr set data_retention_time_in_days = 0");
        s.run("drop table tr");
        assert_eq!(s.code("undrop table tr"), "090025");
        assert_eq!(s.code("undrop table nope.t"), "002003");
        assert_eq!(s.code("undrop table if exists nope"), "001003");
        assert_eq!(s.code("undrop table"), "001003");
        s.run("create view v as select 1 a");
        assert_eq!(s.code("undrop table v"), "002002");
        // It goes with its schema.
        s.run("create schema x");
        s.run("create table x.t (a int)");
        s.run("drop table x.t");
        s.run("create or replace schema x");
        assert_eq!(s.code("undrop table x.t"), "090025");
    });
}

#[test]
fn foreign_keys_do_not_come_back() {
    both(|s| {
        let imported = |t: &str| s.cells(&format!("show imported keys in table {t}"), &["fk_name"]);
        s.run("create table pa (id int primary key, u int unique)");
        s.run("create table ch (a int references pa (id), k int unique)");
        assert_eq!(imported("ch").len(), 1);
        s.run("drop table ch");
        s.run("undrop table ch");
        assert_eq!(imported("ch"), Vec::<String>::new());
        assert_eq!(
            s.cells("show unique keys in table ch", &["column_name"]),
            ["K"]
        );
        s.run("create or replace table ch (a int references pa (id))");
        s.run("drop table pa");
        assert_eq!(imported("ch"), Vec::<String>::new());
        s.run("undrop table pa");
        assert_eq!(imported("ch"), Vec::<String>::new());
        assert_eq!(
            s.cells("show primary keys in table pa", &["column_name"]),
            ["ID"]
        );
    });
}

#[test]
fn a_temporary_table_comes_back_in_its_session() {
    both(|s| {
        s.run("create temporary table tt (a int)");
        s.run("insert into tt values (1)");
        s.run("drop table tt");
        let other = Session::login(&s.svc);
        let undrop = s.svc.execute(&other, "undrop table d.public.tt");
        assert_eq!(
            undrop.map(|_| ()).map_err(|e| e.error.code),
            Err("090025".into())
        );
        s.run("undrop table tt");
        assert_eq!(s.rows("select a from tt"), ["1"]);
    });
}

#[test]
fn a_rename_of_a_sequence_and_a_dropped_role_reach_dropped_tables() {
    both(|s| {
        s.run("create sequence q");
        s.run("create table t (a int default q.nextval, v int)");
        s.run("create role r");
        s.run("grant select on table t to role r");
        s.run("drop table t");
        s.run("alter sequence q rename to q2");
        s.run("drop role r");
        s.run("undrop table t");
        s.run("insert into t (v) values (1)");
        let grants = s.cells("show grants on table t", &["grantee_name"]);
        assert!(!grants.contains(&"R".to_string()), "{grants:?}");
    });
}

/// What another session rolls back is gone from a table that was dropped or
/// replaced meanwhile, too.
#[test]
fn a_rollback_reaches_a_dropped_table() {
    // A table is known by the time it was made, so the clock moves.
    let clock = clock();
    let memory = Session::with(Service::new(clock.clone()));
    let sqlite = Arc::new(SqliteStore::in_memory().unwrap());
    let stored = Session::with(Service::with_catalog(clock.clone(), sqlite));
    for s in [memory, stored] {
        s.run("create stage g file_format = (type = csv compression = none)");
        s.run("copy into @g/f from (select 5)");
        s.run("create table t (a int)");
        s.run("insert into t values (1)");
        let other = Session::login(&s.svc);
        let elsewhere = |sql: &str| {
            s.svc.execute(&other, "use schema d.public").unwrap();
            s.svc.execute(&other, sql).unwrap();
        };
        for drop in ["drop table t", "create or replace table t (b int)"] {
            clock.advance_micros(1);
            s.run("begin");
            s.run("insert into t values (2)");
            s.run("copy into t from @g");
            s.run("delete from t where a = 1");
            clock.advance_micros(1);
            elsewhere(drop);
            s.run("rollback");
            if drop.starts_with("create") {
                elsewhere("alter table t rename to replacement");
            }
            elsewhere("undrop table t");
            assert_eq!(s.rows("select a from t order by a"), ["1"], "{drop}");
            // Nor is the file remembered as loaded.
            s.run("copy into t from @g");
            assert_eq!(s.rows("select count(*) from t"), ["2"], "{drop}");
            s.run("delete from t where a = 5");
            s.run("truncate table t");
            s.run("insert into t values (1)");
        }
    }
}

#[test]
fn a_temporary_table_does_not_keep_a_dropped_role() {
    both(|s| {
        s.run("create role r");
        s.run("create temporary table tt (a int)");
        s.run("grant select on table tt to role r");
        s.run("drop table tt");
        s.run("drop role r");
        s.run("undrop table tt");
        let grants = s.cells("show grants on table tt", &["grantee_name"]);
        assert!(!grants.contains(&"R".to_string()), "{grants:?}");
    });
}

#[test]
fn foreign_keys_of_a_hidden_table_do_not_come_back() {
    both(|s| {
        s.run("create table pa (id int primary key)");
        s.run("create table ch (a int references pa (id))");
        s.run("create temporary table ch (x int)");
        s.run("drop table pa");
        s.run("undrop table pa");
        s.run("drop table ch");
        assert_eq!(
            s.cells("show imported keys in table ch", &["fk_name"]),
            Vec::<String>::new()
        );
    });
}
