//! What the log of the streams holds after each statement (ADR 0020). Reading
//! a stream is still refused, so the catalog is asked. What an append-only
//! stream gives was recorded on 2026-12-31
//! (`tests/recorded/append_only_streams.txt`).

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use snowmock_catalog::{MemoryStore, MetadataStore, ObjectKey, SqliteStore, StreamRows};
use snowmock_core::{Timestamp, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};
use snowmock_storage::PartitionStore;

static DIRS: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    svc: Service,
    catalog: Arc<dyn MetadataStore>,
    token: String,
    clock: Arc<VirtualClock>,
    /// The same store as `catalog`, for a test that has it fail.
    sqlite: Option<Arc<SqliteStore>>,
    /// The data directory, for a store that has one.
    dir: Option<PathBuf>,
}

impl Fixture {
    fn over(catalog: Arc<dyn MetadataStore>, dir: Option<PathBuf>) -> Self {
        let start = Timestamp::from_micros(1_798_200_000_000_000);
        let clock = Arc::new(VirtualClock::starting_at(start));
        let files = match &dir {
            Some(dir) => PartitionStore::local(dir).unwrap(),
            None => PartitionStore::in_memory(),
        };
        let svc = Service::with_storage(clock.clone(), Arc::clone(&catalog), files);
        let token = login(&svc);
        Self {
            svc,
            catalog,
            token,
            clock,
            sqlite: None,
            dir,
        }
    }

    fn on_disk() -> Self {
        let nth = DIRS.fetch_add(1, Ordering::Relaxed);
        let name = format!("snowmock-stream-log-{}-{nth}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let catalog = SqliteStore::open(&dir.join("metadata.sqlite3")).unwrap();
        let catalog = Arc::new(catalog);
        let mut this = Self::over(catalog.clone(), Some(dir));
        this.sqlite = Some(catalog);
        this.with_table()
    }

    fn in_memory() -> Self {
        Self::over(Arc::new(MemoryStore::new()), None).with_table()
    }

    /// The table `t` with a row from before its stream `s`.
    fn with_table(self) -> Self {
        for sql in [
            "create database if not exists d",
            "create table t (id int, v varchar)",
            "insert into t values (1, 'before')",
            "create stream s on table t append_only = true",
        ] {
            self.run(sql);
        }
        self
    }

    /// The server is stopped and started again, without an end of its sessions.
    fn stopped(mut self) -> Self {
        let dir = self.dir.take().unwrap();
        drop(self);
        let catalog = SqliteStore::open(&dir.join("metadata.sqlite3")).unwrap();
        let this = Self::over(Arc::new(catalog), Some(dir));
        this.run("use database d");
        this
    }

    fn run_as(&self, token: &str, sql: &str) {
        // A transaction knows a table by the time it was made.
        self.clock.advance_micros(1_000);
        if let Err(e) = self.svc.execute(token, sql) {
            panic!("{sql}: {}", e.error);
        }
    }

    fn run(&self, sql: &str) {
        self.run_as(&self.token, sql);
    }

    fn fails(&self, sql: &str) -> String {
        self.svc.execute(&self.token, sql).unwrap_err().error.code
    }

    /// The smallest and largest `ID` and the number of rows of each partition
    /// that a stream has to give, or why it can't.
    fn log(&self, stream: &str) -> String {
        let key = ObjectKey {
            kind: "STREAM".into(),
            database: Some("D".into()),
            schema: Some("PUBLIC".into()),
            name: stream.to_uppercase(),
            signature: String::new(),
        };
        let parts = match self.catalog.stream_rows(&key).unwrap() {
            StreamRows::Since(parts) => parts,
            other => return format!("{other:?}"),
        };
        let shown = parts.iter().map(|p| {
            let id = p.columns.iter().find(|c| c.name == "ID").unwrap();
            let (min, max) = (id.min.as_deref(), id.max.as_deref());
            let (min, max) = (min.unwrap_or("null"), max.unwrap_or("null"));
            if p.row_count == 1 {
                min.to_string()
            } else {
                format!("{min}-{max}/{}", p.row_count)
            }
        });
        shown.collect::<Vec<_>>().join(" ")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn login(svc: &Service) -> String {
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let context = RequestedContext {
        database: Some("D".into()),
        ..RequestedContext::default()
    };
    svc.login(&credentials, &context).unwrap().session_token
}

/// Runs a test on both stores.
fn on_both(test: impl Fn(Fixture)) {
    test(Fixture::in_memory());
    test(Fixture::on_disk());
}

#[test]
fn each_statement_logs_the_rows_it_adds() {
    on_both(|f| {
        assert_eq!(f.log("s"), "");
        f.run("insert into t values (2, 'b'), (3, 'c')");
        f.run("insert into t select 4, 'd'");
        assert_eq!(f.log("s"), "2-3/2 4");
        // What was added stays as it was added (recorded).
        f.run("update t set v = 'B', id = 20 where id = 2");
        f.run("delete from t where id = 3");
        f.run("truncate table t");
        assert_eq!(f.log("s"), "2-3/2 4");
        f.run("insert overwrite into t values (7, 'g'), (8, 'h')");
        f.run("insert overwrite into t select * from t");
        assert_eq!(f.log("s"), "2-3/2 4 7-8/2 7-8/2");
        // A MERGE adds what it inserts, and not what it updates (recorded).
        f.run("create stream m on table t append_only = true");
        f.run(
            "merge into t using (select 7 id union all select 30 union all select 31) u \
             on t.id = u.id when matched then update set v = 'm' \
             when not matched then insert values (u.id, 'n')",
        );
        assert_eq!(f.log("m"), "30-31/2");
        f.run(
            "merge into t using (select 7 id) u on t.id = u.id \
             when matched then update set v = 'x'",
        );
        assert_eq!(f.log("m"), "30-31/2");
        f.run("insert all into t values (id, 'a') select 40 id");
        f.run("insert overwrite all into t values (id, 'a') select 41 id");
        f.run("create stage g");
        f.run("copy into @g/f from (select 50, 'x') file_format = (type = csv)");
        f.run("copy into t from @g/f file_format = (type = csv)");
        assert_eq!(f.log("m"), "30-31/2 40 41 50");
        // Neither a failure nor nothing is logged.
        f.fails("insert into t select 1 / 0, 'x'");
        f.run("insert into t select 1, 'x' where 1 = 0");
        assert_eq!(f.log("m"), "30-31/2 40 41 50");
        // Each stream for itself, and reading is still refused.
        f.run("create or replace stream m on table t append_only = true");
        assert_eq!(f.log("m"), "");
        assert_eq!(f.fails("select * from m"), "SNOWMOCK-0001");
        assert_eq!(
            f.fails("insert into t select id, v from m"),
            "SNOWMOCK-0001"
        );
    });
}

/// The rows of a `MERGE` are in the order they always were.
#[test]
fn a_merge_keeps_the_order_of_the_rows() {
    let f = Fixture::in_memory();
    f.run("insert into t values (2, 'b')");
    f.run(
        "merge into t using (select 2 id union all select 3) u on t.id = u.id \
         when matched then update set v = 'm' when not matched then insert values (u.id, 'n')",
    );
    let rows = f.svc.execute(&f.token, "select id, v from t").unwrap().rows;
    let shown: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    let at = |text: &str| shown.iter().position(|r| r.contains(text)).unwrap();
    assert_eq!((at("before"), at("\"m\""), at("\"n\"")), (0, 1, 2));
}

#[test]
fn a_transaction_logs_at_its_commit() {
    on_both(|f| {
        let other = login(&f.svc);
        f.run("begin");
        f.run("insert into t values (2, 'b'), (3, 'c')");
        f.run("update t set v = 'x'");
        assert_eq!(f.log("s"), "", "not before the commit (recorded)");
        // Another session's rows come first, and its new stream is not past
        // what isn't committed yet.
        f.run_as(&other, "insert into t values (9, 'other')");
        f.run_as(&other, "create stream late on table t append_only = true");
        f.run("insert overwrite into t values (4, 'd')");
        f.run("commit");
        assert_eq!(f.log("s"), "9 2-3/2 4");
        assert_eq!(f.log("late"), "2-3/2 4");

        f.run("begin");
        f.run("insert into t values (5, 'e')");
        f.run("insert overwrite into t values (6, 'f')");
        f.run("rollback");
        assert_eq!(f.log("late"), "2-3/2 4");
        // DDL commits, and so does turning AUTOCOMMIT on.
        f.run("begin");
        f.run("insert into t values (7, 'g')");
        f.run("create table u (a int)");
        f.run("rollback");
        f.run("alter session set autocommit = false");
        f.run("insert into t values (8, 'h')");
        assert_eq!(f.log("late"), "2-3/2 4 7");
        f.run("alter session set autocommit = true");
        assert_eq!(f.log("late"), "2-3/2 4 7 8");
    });
}

/// The rows of a table that a `ROLLBACK` can't undo stay, so they are logged.
#[test]
fn a_rollback_that_keeps_a_table_keeps_its_entries() {
    on_both(|f| {
        let other = login(&f.svc);
        f.run("create table u (id int, v varchar)");
        f.run("create stream su on table u append_only = true");
        f.run("begin");
        f.run("insert into t values (2, 'b')");
        f.run("insert into u values (3, 'c')");
        f.run_as(&other, "update t set v = 'other'");
        assert_eq!(f.fails("rollback"), "SNOWMOCK-0001");
        assert_eq!(f.log("s"), "2");
        assert_eq!(f.log("su"), "");
    });
}

/// Of a table that was dropped or hidden meanwhile the rows are undone too.
#[test]
fn a_rollback_undoes_what_is_out_of_sight() {
    on_both(|f| {
        let other = login(&f.svc);
        for (gone, back) in [
            ("drop table d.public.t", "undrop table d.public.t"),
            ("drop schema d.x", "undrop schema d.x"),
        ] {
            f.run("create schema if not exists x");
            f.run("create or replace table x.y (id int)");
            f.run("create or replace stream d.public.sy on table d.x.y append_only = true");
            f.run("begin");
            f.run("insert into d.public.t values (2, 'b')");
            f.run("insert into d.x.y values (3)");
            f.run_as(&other, gone);
            f.run("rollback");
            f.run_as(&other, back);
            assert_eq!((f.log("s"), f.log("sy")), (String::new(), String::new()));
        }
        f.run("insert into d.x.y values (4)");
        f.run("insert into d.public.t values (5, 'e')");
        assert_eq!((f.log("s"), f.log("sy")), ("5".into(), "4".into()));
    });
}

#[test]
fn a_stream_follows_its_table() {
    on_both(|f| {
        f.run("insert into t values (2, 'b')");
        f.run("alter table t rename to t2");
        f.run("create table t (id int, v varchar)");
        f.run("insert into t values (100, 'another table')");
        f.run("insert into t2 values (3, 'c')");
        assert_eq!(f.log("s"), "2 3");
        f.run("drop table t2");
        assert_eq!(f.log("s"), "Gone");
        f.run("undrop table t2");
        assert_eq!(f.log("s"), "2 3");
        f.run("drop schema public");
        f.run("undrop schema public");
        f.run("alter stream s set comment = 'x'");
        f.run("insert into t2 values (4, 'd')");
        assert_eq!(f.log("s"), "2 3 4");
        f.run("create or replace table t2 (id int)");
        assert_eq!(f.log("s"), "Gone");
    });
}

/// Only an append-only stream on a table has an offset.
#[test]
fn which_streams_have_an_offset() {
    on_both(|f| {
        f.run("create view w as select * from t");
        f.run("create temporary table tmp (id int)");
        f.run("set c = 'text'");
        for (made, has) in [
            ("on table t append_only = true", true),
            ("on table d.public.t append_only = TRUE comment = 'c'", true),
            (
                "on table t append_only = true, show_initial_rows = false",
                true,
            ),
            ("on table t append_only = true comment = $c", true),
            ("on table t", false),
            ("on table t append_only = false", false),
            (
                "on table t append_only = true show_initial_rows = true",
                false,
            ),
            ("on table t at (offset => -1) append_only = true", false),
            ("on view w append_only = true", false),
            ("on table tmp append_only = true", false),
        ] {
            f.run(&format!("create or replace stream x {made}"));
            let expected = if has { "" } else { "NoOffset" };
            assert_eq!(f.log("x"), expected, "{made}");
        }
        // One that is there already keeps its offset.
        f.run("insert into t values (2, 'b')");
        f.run("create stream if not exists s on table t append_only = true");
        assert_eq!(f.log("s"), "2");
        f.run("drop stream s");
        assert_eq!(f.log("s"), "NoOffset");
    });
}

/// The triggers that notice an older version run for this one too: none of its
/// statements may look like one.
#[test]
fn no_statement_looks_like_an_older_version() {
    let f = Fixture::on_disk();
    f.run("create sequence q");
    f.run("create table i (id int identity, v varchar not null, w int default q.nextval)");
    f.run("create stream si on table i append_only = true");
    for sql in [
        "insert into i (v) values ('a'), ('b')",
        "update i set v = 'c' where id = 1",
        "delete from i where id = 2",
        "merge into i using (select 'n' v) u on i.v = u.v when not matched then insert (v) values (u.v)",
        "insert into i (v) select 'd'",
        "insert overwrite into i (v) values ('e')",
        "alter table i add column extra int default 5",
        "alter table i rename column extra to more",
        "alter table i alter column v drop not null",
        "alter table i alter column more set data type number(38, 0)",
        "alter table i drop column more",
        "alter table i cluster by (id)",
        "alter sequence q rename to q2",
        "comment on table i is 'x'",
        "create or replace table c clone i",
        "truncate table i",
        "begin",
        "insert into i (v) values ('f')",
        "update i set v = 'g'",
        "rollback",
        "drop table i",
        "undrop table i",
        "alter table i rename to j",
        "alter table j rename to i",
        "drop schema public",
        "undrop schema public",
        "drop database d",
        "undrop database d",
        "use schema d.public",
        "insert into i (v) values ('last')",
    ] {
        f.run(sql);
        let log = f.log("si");
        assert!(!log.contains("Unlogged"), "{sql}: {log}");
    }
    // The numbers of the identity column are taken before the rows are written.
    f.fails("insert into i (v) select to_varchar(1 / 0)");
    let log = f.log("si");
    assert!(
        !log.contains("Unlogged") && log.split(' ').count() == 5,
        "{log}"
    );
}

/// A dropped column's values must not show through one that is added later: the
/// log has them, although the table has no rows any more.
#[test]
fn a_new_column_has_an_id_that_the_log_does_not_have() {
    on_both(|f| {
        f.run("insert into t values (2, 'old')");
        f.run("alter table t drop column v");
        f.run("truncate table t");
        f.run("alter table t add column v varchar");
        let table = f.catalog.table("D", "PUBLIC", "T").unwrap().unwrap();
        let logged = f.catalog.logged_partitions(("D", "PUBLIC", "T")).unwrap();
        let id = table.columns[1].id;
        assert_eq!(logged.len(), 1);
        assert!(logged[0].columns.iter().all(|c| c.id != id), "{logged:?}");
    });
}

/// What an open transaction wrote stays when the server stops (ADR 0013), so
/// its rows are in the stream.
#[test]
fn a_server_that_stops_in_a_transaction() {
    let f = Fixture::on_disk();
    let other = login(&f.svc);
    f.run("begin");
    f.run("insert into t values (2, 'b')");
    f.run_as(&other, "insert into t values (3, 'c')");
    assert_eq!(f.log("s"), "3");
    let f = f.stopped();
    assert_eq!(f.log("s"), "3 2");
    f.run("insert into t values (4, 'd')");
    assert_eq!(f.log("s"), "3 2 4");
}

/// The end of a transaction that can't be written leaves it open, and it can be ended
/// again.
#[test]
fn an_end_that_fails_can_be_tried_again() {
    let f = Fixture::on_disk();
    let sqlite = f.sqlite.clone().unwrap();
    let refuse = |nth| {
        let refused = || Err(snowmock_core::SfError::internal("refused"));
        sqlite.at_change(nth, refused).unwrap();
    };
    f.run("begin");
    f.run("insert into t values (2, 'b')");
    refuse(1);
    f.fails("commit");
    assert_eq!(f.log("s"), "");
    f.run("commit");
    assert_eq!(f.log("s"), "2");
    // The change of the table, and then that of the log.
    for nth in [1, 2] {
        f.run("begin");
        f.run("insert into t values (3, 'c')");
        refuse(nth);
        f.fails("rollback");
        let rows = f.svc.execute(&f.token, "select id from t").unwrap().rows;
        assert_eq!(rows.len(), 3, "{nth}: nothing is undone");
        f.run("rollback");
        let rows = f.svc.execute(&f.token, "select id from t").unwrap().rows;
        assert_eq!(rows.len(), 2, "{nth}");
        assert_eq!(f.log("s"), "2");
    }
}

/// The tables in memory can't be put back, so a `ROLLBACK` that fails hasn't undone them.
#[test]
fn a_rollback_that_fails_leaves_temporary_tables() {
    let f = Fixture::on_disk();
    let count = |table: &str| {
        let sql = format!("select id from {table}");
        f.svc.execute(&f.token, &sql).unwrap().rows.len()
    };
    f.run("create temporary table a_first (id int)");
    f.run("begin");
    f.run("insert into a_first values (1)");
    f.run("insert into t values (2, 'b')");
    let refused = || Err(snowmock_core::SfError::internal("refused"));
    f.sqlite.as_ref().unwrap().at_change(1, refused).unwrap();
    f.fails("rollback");
    assert_eq!((count("a_first"), count("t")), (1, 2));
    f.run("rollback");
    assert_eq!((count("a_first"), count("t")), (0, 1));
}

/// A block that ends with its transaction open rolls it back. When that fails, no
/// transaction is left for what the session does next.
#[test]
fn a_block_whose_rollback_fails_leaves_no_transaction() {
    let f = Fixture::on_disk();
    f.run("create table plain (id int)");
    // The first change is the INSERT's, the second the ROLLBACK's.
    let refused = || Err(snowmock_core::SfError::internal("refused"));
    f.sqlite.as_ref().unwrap().at_change(2, refused).unwrap();
    f.fails("begin begin transaction; insert into plain values (1); end");
    f.run("insert into plain values (2)");
    f.run("rollback");
    let rows = f.svc.execute(&f.token, "select id from plain").unwrap();
    assert_eq!(rows.rows.len(), 2);
}

/// Beside another server that writes, a transaction that did nothing ends at once.
#[test]
fn an_empty_transaction_waits_for_nobody() {
    let f = Fixture::on_disk();
    let file = f.dir.as_ref().unwrap().join("metadata.sqlite3");
    let other = SqliteStore::open(&file).unwrap();
    let writing = other.atomically(&mut || {
        for end in ["rollback", "commit"] {
            f.run("begin");
            f.run(end);
        }
        Ok(())
    });
    writing.unwrap();
}

/// A stream is stored with its offset or not at all, and one that it replaces stays.
#[test]
fn a_stream_without_its_offset_is_not_made() {
    let f = Fixture::on_disk();
    f.run("insert into t values (2, 'b')");
    let refused = || Err(snowmock_core::SfError::internal("refused"));
    f.sqlite.as_ref().unwrap().at_change(2, refused).unwrap();
    f.fails("create or replace stream s on table t append_only = true");
    assert_eq!(f.log("s"), "2");
}

/// What only temporary tables have is undone without the file: another server
/// can be writing to it.
#[test]
fn a_rollback_of_temporary_tables_waits_for_nobody() {
    let f = Fixture::on_disk();
    let file = f.dir.as_ref().unwrap().join("metadata.sqlite3");
    f.run("create temporary table a (id int)");
    f.run("begin");
    f.run("insert into a values (1)");
    let other = SqliteStore::open(&file).unwrap();
    let writing = other.atomically(&mut || {
        f.run("rollback");
        Ok(())
    });
    writing.unwrap();
    let rows = f.svc.execute(&f.token, "select id from a").unwrap().rows;
    assert_eq!(rows.len(), 0);
}

/// Two tables that sessions make at the same moment are told apart, whatever
/// name they get later.
#[test]
fn a_commit_tells_tables_apart_that_were_made_at_once() {
    on_both(|f| {
        let other = made_at_once(&f);
        f.run("begin");
        f.run("insert into t1 values (1)");
        f.run_as(&other, "alter table t1 rename to away");
        f.run_as(&other, "alter table u1 rename to t1");
        f.run_as(&other, "create stream su on table t1 append_only = true");
        f.run_as(&other, "create stream st on table away append_only = true");
        f.run("commit");
        assert_eq!((f.log("su").as_str(), f.log("st").as_str()), ("", "1"));
    });
}

/// The same for a `ROLLBACK`, also of a table that was dropped.
#[test]
fn a_rollback_tells_tables_apart_that_were_made_at_once() {
    on_both(|f| {
        let other = made_at_once(&f);
        let ids = |table: &str| {
            let sql = format!("select id from {table}");
            let rows = f.svc.execute(&f.token, &sql).unwrap().rows;
            rows.len()
        };
        f.run("insert into u1 values (7), (8)");
        f.run("begin");
        f.run("insert into t1 values (1)");
        f.run_as(&other, "alter table t1 rename to away");
        f.run_as(&other, "alter table u1 rename to t1");
        f.run("rollback");
        assert_eq!((ids("away"), ids("t1")), (0, 2));
        f.run("begin");
        f.run("insert into away values (1)");
        f.run_as(&other, "drop table away");
        f.run_as(&other, "alter table t1 rename to away");
        f.run("rollback");
        assert_eq!(ids("away"), 2);
        f.run_as(&other, "alter table away rename to t1");
        f.run_as(&other, "undrop table away");
        assert_eq!((ids("away"), ids("t1")), (0, 2));
    });
}

/// Makes `t1` and `u1` at the same moment, and gives a second session.
fn made_at_once(f: &Fixture) -> String {
    for sql in ["create table t1 (id int)", "create table u1 (id int)"] {
        f.svc.execute(&f.token, sql).unwrap();
    }
    login(&f.svc)
}
