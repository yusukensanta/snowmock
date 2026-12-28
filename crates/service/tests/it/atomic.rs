//! A multi-table `INSERT` and a `CLONE` of a schema or database are there
//! wholly or not at all (#1071). The metadata store is cut at each change that
//! such a statement makes, and another session reads in the middle of one.

#![allow(clippy::unwrap_used)]

use std::sync::{Arc, mpsc};
use std::thread;

use snowmock_catalog::SqliteStore;
use snowmock_core::{SfError, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

#[derive(Clone)]
struct Session {
    svc: Arc<Service>,
    token: String,
}

impl Session {
    fn login(svc: &Arc<Service>) -> Self {
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let token = svc
            .login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token;
        Self {
            svc: Arc::clone(svc),
            token,
        }
    }

    /// The rows, each with its cells joined by `|`, or the message.
    fn try_rows(&self, sql: &str) -> Result<Vec<String>, String> {
        let shown = |v: &Value| match v {
            Value::Text(t) => t.clone(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let out = self.svc.execute(&self.token, sql);
        let out = out.map_err(|e| e.error.message)?;
        Ok(out
            .rows
            .iter()
            .map(|row| row.iter().map(shown).collect::<Vec<_>>().join("|"))
            .collect())
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        self.try_rows(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }
}

/// A service over SQLite with a schema `D.A` of two tables and a role that
/// may read one, and the empty tables `D.PUBLIC.X`, `Y` and `Z`.
fn source() -> (Session, Arc<SqliteStore>) {
    let (s, store, _) = source_at();
    (s, store)
}

/// [`source`], with its clock.
fn source_at() -> (Session, Arc<SqliteStore>, VirtualClock) {
    let store = Arc::new(SqliteStore::in_memory().unwrap());
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Arc::new(Service::with_catalog(
        Arc::new(clock.clone()),
        store.clone(),
    ));
    let s = Session::login(&svc);
    for sql in [
        "create database d",
        "create schema d.a",
        "create table d.a.p (id int)",
        "create table d.a.q (id int)",
        "insert into d.a.p values (1)",
        "create role r",
        "grant select on table d.a.p to role r",
        "create table d.public.x (id int)",
        "create table d.public.y (id int)",
        "create table d.public.z (id int)",
    ] {
        s.rows(sql);
    }
    (s, store, clock)
}

/// What a session sees of everything the statements under test can change.
fn seen(s: &Session) -> Vec<String> {
    let mut seen = Vec::new();
    for sql in [
        "select (select count(*) from d.public.x), (select count(*) from d.public.y), \
         (select count(*) from d.public.z)",
        "select schema_name from d.information_schema.schemata order by 1",
        "select table_schema, table_name from d.information_schema.tables \
         where table_schema <> 'INFORMATION_SCHEMA' order by 1, 2",
        "select database_name from d.information_schema.databases order by 1",
        "show grants to role r",
    ] {
        let rows = s.rows(sql);
        // A grant's time and its place in the list are what they are.
        seen.push(format!("{}: {}", rows.len(), rows.join(",")));
    }
    seen
}

const INSERT: &str = "insert all into d.public.x into d.public.y into d.public.z select 1";

/// Cuts `sql` at its first change of the store, then at its second, and so on
/// until it succeeds. Returns how many cuts it took.
fn cut_everywhere(s: &Session, store: &SqliteStore, sql: &str) -> u64 {
    let before = seen(s);
    for nth in 1.. {
        store
            .at_change(nth, || Err(SfError::internal("cut")))
            .unwrap();
        if s.try_rows(sql).is_ok() {
            assert_ne!(seen(s), before, "{sql}");
            return nth - 1;
        }
        assert_eq!(seen(s), before, "{sql}: cut at change {nth}");
    }
    unreachable!()
}

#[test]
fn a_cut_multi_table_insert_writes_no_table() {
    let (s, store) = source();
    assert_eq!(cut_everywhere(&s, &store, INSERT), 3);
    // Two rows in the place of one.
    let overwrite = "insert overwrite all into d.public.x into d.public.y into d.public.z \
                     select * from values (1), (2)";
    assert_eq!(cut_everywhere(&s, &store, overwrite), 3);
}

#[test]
fn a_cut_clone_of_a_schema_makes_nothing() {
    let (s, store) = source();
    let cuts = cut_everywhere(&s, &store, "create schema d.b clone d.a");
    assert!(cuts >= 3, "{cuts}");
}

#[test]
fn a_cut_clone_that_replaces_keeps_the_old_schema() {
    let (s, store) = source();
    s.rows("create schema d.b");
    s.rows("create table d.b.kept (id int)");
    let cuts = cut_everywhere(&s, &store, "create or replace schema d.b clone d.a");
    assert!(cuts >= 3, "{cuts}");
}

#[test]
fn a_cut_clone_that_replaces_keeps_temporary_objects() {
    let (s, store, clock) = source_at();
    s.rows("create schema d.b");
    s.rows("create temporary view d.b.tv as select 1 as a");
    s.rows("create temporary table d.b.p (id int)");
    s.rows("insert into d.b.p values (9)");
    // The new schema is made later than the old one, as by a server's clock.
    clock.advance_micros(1_000_000);
    for nth in 1.. {
        store
            .at_change(nth, || Err(SfError::internal("cut")))
            .unwrap();
        if s.try_rows("create or replace schema d.b clone d.a").is_ok() {
            break;
        }
        assert_eq!(s.rows("select a from d.b.tv"), ["1"], "cut at change {nth}");
        assert_eq!(s.rows("select id from d.b.p"), ["9"], "cut at change {nth}");
    }
}

#[test]
fn a_cut_clone_of_a_database_makes_nothing() {
    let (s, store) = source();
    let cuts = cut_everywhere(&s, &store, "create database c clone d");
    assert!(cuts >= 6, "{cuts}");
}

#[test]
fn a_cut_statement_leaves_the_transaction_as_it_was() {
    let (s, store) = source();
    s.rows("begin");
    s.rows("insert into d.public.x values (7)");
    let count = "select (select count(*) from d.public.x), (select count(*) from d.public.y)";
    for nth in 1..=3 {
        store
            .at_change(nth, || Err(SfError::internal("cut")))
            .unwrap();
        s.try_rows(INSERT).unwrap_err();
        assert_eq!(s.rows(count), ["1|0"], "cut at change {nth}");
    }
    s.rows(INSERT);
    assert_eq!(s.rows(count), ["2|1"]);
    // Both statements are of the transaction, and nothing of the cut ones.
    s.rows("rollback");
    assert_eq!(s.rows(count), ["0|0"]);
}

#[test]
fn another_session_waits_and_sees_the_whole_insert() {
    let (s, store) = source();
    let other = Session::login(&s.svc);
    let count = "select (select count(*) from d.public.x), (select count(*) from d.public.z)";
    let (done, result) = mpsc::channel();
    let watched = Arc::clone(&store);
    // Before the last table's change: two are written and not kept.
    store
        .at_change(3, move || {
            let reader = thread::spawn(move || done.send(other.rows(count)));
            while watched.waiting() == 0 {
                assert!(!reader.is_finished(), "the reader didn't wait");
                thread::yield_now();
            }
            Ok(())
        })
        .unwrap();
    s.rows(INSERT);
    assert_eq!(result.recv().unwrap(), ["1|1"]);
}
