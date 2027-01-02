//! That every statement's change of a table is in the log (ADR 0022), so that each
//! older version can be made out of the current one.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_catalog::{SqliteStore, TableChange, TableHistory};
use snowmock_core::{Timestamp, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

struct Server {
    svc: Service,
    clock: VirtualClock,
    token: String,
}

/// The paths of each table at a version: by when the table was made, for its name
/// can change.
type Lists = BTreeMap<i64, Vec<String>>;

impl Server {
    fn new(sqlite: bool) -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_000_000));
        let svc = if sqlite {
            let store = SqliteStore::in_memory().unwrap();
            Service::with_catalog(Arc::new(clock.clone()), Arc::new(store))
        } else {
            Service::new(Arc::new(clock.clone()))
        };
        let token = Self::login(&svc);
        Self { svc, clock, token }
    }

    fn login(svc: &Service) -> String {
        let credentials = Credentials {
            account: None,
            user: Some("writer".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        login.unwrap().session_token
    }

    /// Runs a statement a second after the one before, and gives its id.
    fn run(&self, sql: &str) -> String {
        self.run_as(&self.token, sql)
    }

    fn run_as(&self, token: &str, sql: &str) -> String {
        self.clock.advance_micros(1_000_000);
        let out = self.svc.execute(token, sql);
        out.unwrap_or_else(|e| panic!("{sql}: {}", e.error))
            .query_id
    }

    fn lists(&self) -> Lists {
        let tables = self.svc.catalog.tables(None, None).unwrap();
        let of = tables.iter().map(|t| {
            let parts = self
                .svc
                .catalog
                .partitions((&t.database, &t.schema, &t.name))
                .unwrap();
            let paths = parts.into_iter().map(|p| p.path).collect();
            (t.created_on.as_micros(), paths)
        });
        of.collect()
    }

    fn past(&self, name: &str) -> (Vec<String>, TableHistory) {
        let past = self.svc.catalog.past(("D", "PUBLIC", name)).unwrap();
        let past = past.unwrap_or_else(|| panic!("no table {name}"));
        let paths = past.partitions.iter().map(|p| p.path.clone()).collect();
        let history = past.history.unwrap_or_else(|| panic!("{name}: no history"));
        (paths, history)
    }
}

/// Everything here outside a transaction. `T` is made first, and lives to the end.
const STATEMENTS: &[&str] = &[
    "create table t (id int autoincrement, v varchar, n int default 1)",
    "insert into t (v) values ('a'), ('b')",
    "insert into t (v, n) select 'c', 3",
    "update t set v = 'B' where id = 2",
    "delete from t where id = 1",
    "alter table t add column w int default 7",
    "merge into t using (select 3 id union all select 9) s on t.id = s.id \
     when matched then update set v = 'm' when not matched then insert (v) values ('new')",
    "create stage s",
    "copy into @s/x from (select v, n from t)",
    "copy into t (v, n) from @s/x",
    "insert overwrite into t (v) select 'over'",
    "create table other (id int, v varchar)",
    "insert all into t (v) values (v) into other (id) values (id) select 5 id, 'all' v",
    "alter table t rename column w to ww",
    "alter table t drop column ww",
    "create table copy clone t",
    "insert into copy (v) values ('of the clone')",
    "create table made as select * from t",
    "delete from made",
    "alter table t rename to t2",
    "drop table t2",
    "undrop table t2",
    "alter table t2 set comment = 'c'",
    "truncate table t2",
    "insert into t2 (v) values ('last')",
    "create or replace table other (id int)",
    "create table t (id int)",
    "insert into t values (1)",
    "create schema away",
    "alter table public.t2 rename to away.t3",
    "insert into away.t3 (v) values ('there')",
    "drop schema away",
    "undrop schema away",
    "execute immediate $$begin insert into away.t3 (v) values ('x'); update away.t3 set v = 'y'; end$$",
    "delete from away.t3 where v = 'y'",
];

#[test]
fn every_version_can_be_made_again() {
    for sqlite in [false, true] {
        let s = Server::new(sqlite);
        s.run("create database d");
        let mut versions = Vec::new();
        for sql in STATEMENTS {
            s.run(sql);
            versions.push((*sql, s.svc.catalog.last_moment().unwrap(), s.lists()));
        }
        let (mut checked, mut changed) = (0, 0);
        for table in s.svc.catalog.tables(None, None).unwrap() {
            let name = (&*table.database, &*table.schema, &*table.name);
            let past = s.svc.catalog.past(name).unwrap().unwrap();
            let history = past.history.unwrap_or_else(|| panic!("{name:?}: none"));
            changed += history.changes.len();
            for (sql, moment, lists) in &versions {
                let Some(then) = lists.get(&table.created_on.as_micros()) else {
                    continue;
                };
                assert!(history.since <= *moment, "{name:?} after {sql}");
                let stays = |c: &TableChange| c.committed.unwrap() <= *moment;
                let was = history.undone(past.partitions.clone(), &stays).unwrap();
                let was: Vec<_> = was.into_iter().map(|p| p.path).collect();
                assert_eq!(was, *then, "{name:?} after {sql}");
                checked += 1;
            }
            // Each has the statement that made it.
            assert!(history.changes.iter().all(|c| c.statement.is_some()));
        }
        assert!(checked > 80 && changed > 25, "{checked} {changed}");
    }
}

#[test]
fn a_change_has_its_statement_and_time() {
    let s = Server::new(true);
    s.run("create database d");
    s.run("create table t (id int)");
    let (_, history) = s.past("T");
    assert_eq!(history.since.time, s.clock_now());
    let insert = s.run("insert into t values (1)");
    let at = s.clock_now();
    let alter = s.run("alter table t add column v int");
    let truncate = s.run("truncate table t");
    let (_, history) = s.past("T");
    let of: Vec<_> = history
        .changes
        .iter()
        .map(|c| (c.statement.clone().unwrap(), c.nameable))
        .collect();
    assert_eq!(of, [(insert, true), (alter, false), (truncate, true)]);
    assert_eq!(history.changes[0].committed.unwrap().time, at);
    // A statement that changes no row, or only the clock of the table.
    let last = s.svc.catalog.last_moment().unwrap();
    for sql in [
        "update t set v = 1 where false",
        "select * from t",
        "alter table t set comment = 'c'",
        "drop table if exists none",
    ] {
        s.run(sql);
    }
    assert_eq!(s.svc.catalog.last_moment().unwrap(), last);
}

impl Server {
    fn clock_now(&self) -> Timestamp {
        use snowmock_core::Clock as _;
        self.clock.now()
    }
}

#[test]
fn a_transaction_is_one_version() {
    for sqlite in [false, true] {
        let s = Server::new(sqlite);
        for sql in [
            "create database d",
            "create table t (id int)",
            "create table u (id int)",
            "insert into t values (1)",
        ] {
            s.run(sql);
        }
        let before = s.svc.catalog.last_moment().unwrap();
        s.run("begin");
        s.run("insert into t values (2)");
        s.run("insert into u select id from t");
        s.run("update t set id = 3 where id = 2");
        assert_eq!(s.svc.catalog.last_moment().unwrap(), before);
        assert_eq!(s.past("U").1.changes[0].committed, None);
        s.run("commit");
        let committed = s.svc.catalog.last_moment().unwrap();
        assert_eq!(committed.version, before.version + 1);
        assert_eq!(committed.time, s.clock_now());
        for name in ["T", "U"] {
            let (_, history) = s.past(name);
            let last = history.changes.last().unwrap();
            assert_eq!((last.committed, last.transaction), (Some(committed), None));
        }

        let (rows, _) = s.past("T");
        s.run("begin");
        s.run("delete from t");
        s.run("insert into t values (9)");
        s.run("rollback");
        let (paths, history) = s.past("T");
        assert_eq!(history.changes.len(), 3, "{history:?}");
        assert_eq!(paths, rows);
        assert_eq!(s.svc.catalog.last_moment().unwrap(), committed);

        // DDL commits what is open, and so does AUTOCOMMIT.
        s.run("begin");
        s.run("insert into t values (4)");
        s.run("create table v (id int)");
        let (_, history) = s.past("T");
        assert!(history.changes.iter().all(|c| c.committed.is_some()));
        s.run("alter session set autocommit = false");
        s.run("insert into t values (5)");
        assert_eq!(s.past("T").1.changes.last().unwrap().committed, None);
        s.run("alter session set autocommit = true");
        let (_, history) = s.past("T");
        assert!(history.changes.iter().all(|c| c.committed.is_some()));
    }
}

#[test]
fn a_rollback_keeps_what_others_did_and_what_it_cannot_undo() {
    let s = Server::new(true);
    let other = Server::login(&s.svc);
    for sql in [
        "create database d",
        "create table t (id int)",
        "create table u (id int)",
    ] {
        s.run(sql);
    }
    s.run_as(&other, "use schema d.public");
    s.run("begin");
    s.run("insert into t values (1)");
    s.run("insert into u values (1)");
    s.run_as(&other, "insert into t values (2)");
    // It rewrites the open row of the transaction.
    s.run_as(&other, "update u set id = 5");
    s.clock.advance_micros(1_000_000);
    let failed = s.svc.execute(&s.token, "rollback");
    assert_eq!(failed.unwrap_err().error.code, "SNOWMOCK-0001");
    let (paths, history) = s.past("T");
    assert_eq!((paths.len(), history.changes.len()), (1, 1));
    let (_, history) = s.past("U");
    assert_eq!(history.changes.len(), 2);
    assert!(history.changes.iter().all(|c| c.committed.is_some()));
    assert!(history.changes[0].committed > history.changes[1].committed);
}

#[test]
fn temporary_tables_have_a_log_too() {
    let s = Server::new(true);
    for sql in [
        "create database d",
        "create temporary table t (id int)",
        "insert into t values (1)",
        "begin",
        "insert into t values (2)",
        "commit",
        "begin",
        "delete from t",
        "rollback",
        "alter session set autocommit = false",
        "insert into t values (3)",
        "alter session set autocommit = true",
    ] {
        s.run(sql);
    }
    let (partitions, history) = s.temporary("T");
    assert_eq!(partitions, 3);
    let changes = history.changes;
    assert_eq!(changes.len(), 3, "{changes:?}");
    assert!(changes.iter().all(|c| c.committed.is_some()));
}

impl Server {
    /// What is known of a temporary table: how many partitions, and for each change
    /// whether it is committed.
    fn temporary(&self, name: &str) -> (usize, TableHistory) {
        let sessions = self.svc.sessions.read().unwrap();
        let session = sessions.get(&self.token).unwrap();
        let session = session.session.try_lock().unwrap();
        let name = ("D", "PUBLIC", name);
        let past = session.temporary.tables.past(name).unwrap().unwrap();
        (past.partitions.len(), past.history.unwrap())
    }
}

/// A temporary table is in memory, where nothing can be put back: it is settled when
/// what the store has of the transaction is kept.
#[test]
fn a_commit_that_fails_leaves_both_stores_open() {
    let store = Arc::new(SqliteStore::in_memory().unwrap());
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_000_000));
    let svc = Service::with_catalog(Arc::new(clock.clone()), store.clone());
    let token = Server::login(&svc);
    let s = Server { svc, clock, token };
    for sql in [
        "create database d",
        "create table t (id int)",
        "create temporary table tt (id int)",
        "begin",
        "insert into t values (1)",
        "insert into tt values (1)",
    ] {
        s.run(sql);
    }
    let open = |history: &TableHistory| {
        let changes = history.changes.iter();
        changes.filter(|c| c.committed.is_none()).count()
    };
    for (end, sql) in ["commit", "rollback"].into_iter().enumerate() {
        let fail = || Err(snowmock_core::SfError::internal("no space"));
        store.at_change(1, fail).unwrap();
        assert!(s.svc.execute(&s.token, sql).is_err(), "{sql} {end}");
        assert_eq!(open(&s.past("T").1), 1, "{sql}");
        let (partitions, history) = s.temporary("TT");
        assert_eq!((partitions, open(&history)), (1, 1), "{sql}");
    }
    s.run("rollback");
    let (partitions, history) = s.temporary("TT");
    assert_eq!((partitions, history.changes.len()), (0, 0));
    let (paths, history) = s.past("T");
    assert_eq!((paths.len(), history.changes.len()), (0, 0));
}

/// A session that ends without a `COMMIT` leaves nothing of it.
#[tokio::test]
async fn the_end_of_a_session_undoes_its_changes_in_the_log() {
    let s = Server::new(true);
    s.run("create database d");
    s.run("create table t (id int)");
    s.run("insert into t values (1)");
    s.run("begin");
    s.run("insert into t values (2)");
    s.svc.close(&s.token).unwrap();
    let (paths, history) = s.past("T");
    assert_eq!((paths.len(), history.changes.len()), (1, 1));
}
