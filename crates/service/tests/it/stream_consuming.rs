//! Consuming an append-only stream (ADR 0020), beyond the recorded file
//! `append_only_stream_consumed.txt`: two sessions, a commit that fails and a server
//! that stops, which can't be recorded.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use snowmock_core::{SfError, Value};

use crate::stream_log::{Fixture, login, on_both};

/// The `ID`s of a table, in their order.
fn ids(f: &Fixture, table: &str) -> Vec<i128> {
    let sql = format!("select id from {table} order by id");
    let out = f.svc.execute(&f.token, &sql).unwrap();
    let id = |row: &Vec<Value>| match row[0] {
        Value::Number { unscaled, .. } => unscaled,
        _ => panic!("{row:?}"),
    };
    out.rows.iter().map(id).collect()
}

/// Both the rows and the offset, or neither, whichever change of the store fails.
#[test]
fn a_commit_that_fails_consumes_nothing() {
    let f = Fixture::on_disk();
    f.run("create table k (id int)");
    f.run("create table k2 (id int)");
    f.run("insert into t values (2, 'b'), (3, 'c')");
    let sqlite = f.sqlite.clone().unwrap();
    for sql in [
        "insert into k select id from s",
        "insert overwrite into k select id from s",
        "create or replace table k as select id from s",
        "insert all into k values (id) select id from s",
        "insert overwrite all into k values (id) into k2 values (id) select id from s",
        "merge into k using s on k.id = s.id when not matched then insert values (s.id)",
    ] {
        let mut failed = 0;
        for nth in 1.. {
            let refused = || Err(SfError::internal("refused"));
            sqlite.at_change(nth, refused).unwrap();
            if f.svc.execute(&f.token, sql).is_ok() {
                break;
            }
            failed += 1;
            assert_eq!(f.log("s"), "2-3/2", "{sql}, change {nth}");
            assert_eq!(ids(&f, "k"), [0; 0], "{sql}, change {nth}");
        }
        assert!(failed >= 2, "{sql}: the rows, and then the offset");
        // The hook that is left is for the change after the last one.
        let _ = f.svc.execute(&f.token, "create table hook (id int)");
        f.run("create or replace table hook (id int)");
        assert_eq!(
            (f.log("s").as_str(), ids(&f, "k")),
            ("", vec![2, 3]),
            "{sql}"
        );
        f.run("truncate table k");
        f.run("insert into t values (2, 'b'), (3, 'c')");
    }
}

/// A temporary table can't give back what it got, so the offset is moved first: when that
/// fails nothing is written.
#[test]
fn a_temporary_table_gets_the_rows_after_the_offset() {
    let f = Fixture::on_disk();
    f.run("create temporary table k (id int)");
    f.run("insert into t values (2, 'b')");
    let sqlite = f.sqlite.clone().unwrap();
    for sql in [
        "insert into k select id from s",
        "create or replace temporary table k as select id from s",
    ] {
        let refused = || Err(SfError::internal("refused"));
        sqlite.at_change(1, refused).unwrap();
        f.fails(sql);
        assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("2", vec![]), "{sql}");
        f.run(sql);
        assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("", vec![2]), "{sql}");
        f.run("truncate table k");
        f.run("insert into t values (2, 'b')");
    }
}

/// Many sessions that consume one stream while rows are added: each row is given once.
/// They read a second stream too, in another order, and some change the table that they
/// read, so that they wait for each other in every way there is.
#[test]
fn each_row_is_given_once() {
    on_both(|f| {
        f.run("create stream s2 on table t append_only = true");
        f.run("create table k (id int, n int)");
        f.run("create table o (id int, n int)");
        f.run("create table a (id int, n int)");
        f.run("create table m (id int, n int, twice boolean)");
        f.run("create transient table made (id int, n int)");
        let done = AtomicBool::new(false);
        let consumers = [
            "insert into k select id, n from (select id, 1 n from s union all select id, 2 from s2)",
            "insert into k select id, n from (select id, 2 n from s2 union all select id, 1 from s)",
            "insert overwrite into o select id, n from o union all select id, 1 from s \
             union all select id, 2 from s2",
            "insert overwrite into o select id, n from o union all select id, 2 from s2 \
             union all select id, 1 from s",
            "merge into m using (select id, 1 n from s union all select id, 2 from s2) x \
             on m.id = x.id and m.n = x.n \
             when matched then update set twice = true \
             when not matched then insert values (x.id, x.n, false)",
            "insert all into k values (id, n) into m values (id + 1000, n, false) \
             select id, 2 n from s2 union all select id, 1 from s",
            "create or replace transient table made copy grants comment = 'c' as \
             select id, 1 n from s union all select id, 2 from s2",
        ];
        std::thread::scope(|scope| {
            let (f, done) = (&f, &done);
            let running: Vec<_> = consumers
                .iter()
                .map(|sql| {
                    scope.spawn(move || {
                        let token = login(&f.svc);
                        loop {
                            let last = done.load(Ordering::SeqCst);
                            if sql.starts_with("create") {
                                // What the table has goes with the next one.
                                f.run_as(&token, "begin insert into a select id, n from made; end");
                            }
                            f.run_as(&token, sql);
                            if sql.starts_with("create") && last {
                                f.run_as(&token, "insert into a select id, n from made");
                            }
                            if last {
                                break;
                            }
                        }
                    })
                })
                .collect();
            let token = login(&f.svc);
            for id in 100..160 {
                f.run_as(&token, &format!("insert into t values ({id}, 'x')"));
            }
            done.store(true, Ordering::SeqCst);
            for one in running {
                one.join().unwrap();
            }
        });
        let sql = "select id * 10 + n from k union all select id * 10 + n from o \
                   union all select id * 10 + n from a \
                   union all select id * 10 + n from m where id < 1000";
        let mut given: BTreeMap<i128, u32> = BTreeMap::new();
        for row in f.svc.execute(&f.token, sql).unwrap().rows {
            let Value::Number { unscaled, .. } = row[0] else {
                panic!("{row:?}")
            };
            *given.entry(unscaled).or_default() += 1;
        }
        let all = (100..160).flat_map(|id| [(id * 10 + 1, 1), (id * 10 + 2, 1)]);
        assert_eq!(given, all.collect());
        assert_eq!(
            f.svc
                .execute(&f.token, "select id from m where twice")
                .unwrap()
                .rows
                .len(),
            0
        );
        assert_eq!((f.log("s"), f.log("s2")), (String::new(), String::new()));
    });
}

/// A statement that ends lets the others in, also when it fails.
#[test]
fn a_statement_that_fails_lets_the_stream_go() {
    on_both(|f| {
        f.run("create table k (id int)");
        f.run("insert into t values (2, 'b')");
        assert_eq!(f.fails("insert into k select 1 / 0 from s"), "100051");
        let token = login(&f.svc);
        f.run_as(&token, "insert into k select id from s");
        assert_eq!(ids(&f, "k"), [2]);
    });
}

/// However it is run, and with a `SELECT` of the rows or without.
#[test]
fn every_way_to_run_an_insert_consumes() {
    on_both(|f| {
        f.run("create table k (id int, n int)");
        f.run("create view w as select * from s");
        f.run("create stage g");
        f.run("create function f() returns number as $$ select count(*) from s $$");
        for sql in [
            "insert into k select id, 0 from w",
            "insert into k select 1, 1 where exists (select 1 from s where false)",
            "insert overwrite into k select id, f() from t",
            "execute immediate 'insert into k select id, 0 from s'",
            "execute immediate 'begin insert into k select id, 0 from s; end'",
            "begin create or replace table made as select * from w; end",
            "insert into k with c as (select id from s) select 1, 1",
            "insert all into k values (id, 1) select id from w",
            "insert all when (select count(*) from s) > 9 then into k values (1, 1) select 1 x",
            "insert first when id < 0 then into k values (id, 1) select id from s",
            "update k set n = 5 where id in (select id from s)",
            "update k set n = x.id from w x where k.id = -1",
            "update k set n = f() where false",
            "delete from k where exists (select 1 from s where false)",
            "delete from k using s where k.id = s.id",
            "merge into k using w on k.id = w.id when matched then update set n = 1",
            "merge into k using t on k.id = t.id and exists (select 1 from s) \
             when matched then delete",
            "copy into @g/a from s overwrite = true",
            "copy into @g/b from (select 1 where exists (select 1 from w where false)) \
             overwrite = true",
            "execute immediate 'begin delete from k where id in (select id from s); end'",
        ] {
            f.run("insert into t values (2, 'b')");
            assert_eq!(f.log("s"), "2");
            f.run(sql);
            assert_eq!(f.log("s"), "", "{sql}");
        }
        // None of these does.
        f.run("insert into t values (2, 'b')");
        for sql in [
            "explain insert into k select id, 0 from s",
            "explain merge into k using s on k.id = s.id when matched then delete",
            "explain update k set n = 1 where id in (select id from s)",
            "explain delete from k using s where k.id = s.id",
            "delete from k where system$stream_has_data('s') and id = -1",
            "explain create table x as select id from s",
            "explain create or replace table made copy grants data_retention_time_in_days = 0 \
             as select id from s",
            "insert into k select iff(system$stream_has_data('s'), 1, 0), 0",
            "create or replace view w as select * from s",
            "create table if not exists k as select id from s",
            "create or replace table made like w",
            "execute immediate 'declare c cursor for select id from s; begin open c; end'",
        ] {
            f.run(sql);
            assert_eq!(f.log("s"), "2", "{sql}");
        }
    });
}

/// What is consumed stays consumed after a stop.
#[test]
fn an_offset_is_in_the_data_directory() {
    let f = Fixture::on_disk();
    f.run("create table k (id int)");
    f.run("insert into t values (2, 'b')");
    f.run("insert into k select id from s");
    f.run("insert into t values (3, 'c')");
    let f = f.stopped();
    assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("3", vec![2]));
}

/// `CREATE TABLE` commits, and is no part of a transaction (recorded).
#[test]
fn a_new_table_is_no_part_of_a_transaction() {
    on_both(|f| {
        f.run("insert into t values (2, 'b')");
        for begin in ["begin", "alter session set autocommit = false"] {
            f.run(begin);
            f.run("create or replace table made as select id from s");
            f.run("rollback");
            assert_eq!((f.log("s").as_str(), ids(&f, "made")), ("", vec![2]));
            f.run("insert into t values (2, 'b')");
            f.run("commit");
        }
        f.run("create table k (id int)");
        // One that doesn't compile leaves the transaction as it is.
        f.run("alter session set autocommit = true");
        f.run("begin");
        f.run("insert into k values (7)");
        assert_eq!(
            f.fails("create table made_not as select nosuch from s"),
            "000904"
        );
        f.run("rollback");
        assert_eq!(ids(&f, "k"), [0; 0]);
    });
}

/// While it is open the others see the rows and can't consume them: the ADR's table.
#[test]
fn another_session_beside_an_open_transaction() {
    on_both(|f| {
        f.run("create table k (id int)");
        f.run("insert into t values (2, 'b')");
        let other = login(&f.svc);
        let consume = "insert into k select id from s";
        let refused = |sql: &str| f.svc.execute(&other, sql).unwrap_err().error;
        for (end, left) in [("rollback", "2 3 4"), ("commit", "3 4 4")] {
            f.run("begin");
            f.run(consume);
            assert_eq!(f.log("s"), if end == "commit" { "2 3 4" } else { "2" });
            for sql in [consume, "create or replace table x as select id from s"] {
                let e = refused(sql);
                assert_eq!(e.code, "SNOWMOCK-0001", "{sql}");
                assert!(e.message.contains("D.PUBLIC.S"), "{}", e.message);
            }
            // An `EXPLAIN`, a query and rows for the stream don't wait for it.
            f.run_as(&other, "explain insert into k select id from s");
            if end == "rollback" {
                f.run_as(&other, "insert into t values (3, 'c')");
            }
            f.run_as(&other, "insert into t values (4, 'd')");
            f.run(consume);
            f.run(end);
            if end == "rollback" {
                assert_eq!(f.log("s"), left);
                assert_eq!(ids(&f, "k"), [0; 0]);
            } else {
                assert_eq!(f.log("s"), "4");
                assert_eq!(ids(&f, "k"), [2, 2, 3, 3, 4, 4]);
            }
        }
        f.run_as(&other, consume);
        assert_eq!(f.log("s"), "");
    });
}

/// Also one that had nothing to give when it was consumed: what comes later is not for
/// others until the transaction has ended.
#[test]
fn an_empty_stream_is_consumed_too() {
    on_both(|f| {
        f.run("create table k (id int)");
        let other = login(&f.svc);
        f.run("begin");
        f.run("insert into k select id from s");
        f.run_as(&other, "insert into t values (2, 'b')");
        let consume = "insert into k select id from s";
        let e = f.svc.execute(&other, consume).unwrap_err().error;
        assert_eq!(e.code, "SNOWMOCK-0001");
        f.run("rollback");
        f.run_as(&other, consume);
        assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("", vec![2]));
    });
}

/// What another session consumes after the `BEGIN` is gone for the transaction, and so is
/// what came after it: no row is given twice.
#[test]
fn a_transaction_finds_what_another_session_left() {
    on_both(|f| {
        f.run("create table k (id int)");
        f.run("insert into t values (2, 'b')");
        let other = login(&f.svc);
        for end in ["rollback", "commit"] {
            f.run("begin");
            f.run_as(&other, "insert into t values (3, 'c')");
            f.run_as(&other, "insert into k select id from s");
            f.run_as(&other, "insert into t values (4, 'd')");
            f.run("insert into k select id + 100 from s");
            f.run(end);
            assert_eq!(f.log("s"), "4", "{end}");
            f.run("insert into k select id from s");
        }
        assert_eq!(ids(&f, "k"), [2, 3, 3, 4, 4]);
    });
}

/// The end of a transaction is written wholly or not at all, and can be tried again.
#[test]
fn an_end_that_fails_leaves_the_transaction_open() {
    let f = Fixture::on_disk();
    f.run("create table k (id int)");
    f.run("insert into t values (2, 'b')");
    let sqlite = f.sqlite.clone().unwrap();
    for (end, log, rows) in [("rollback", "2", vec![]), ("commit", "3", vec![2])] {
        f.run("begin");
        f.run("insert into k select id from s");
        f.run("insert into t values (3, 'c')");
        let mut failed = 0;
        for nth in 1.. {
            let refused = || Err(SfError::internal("refused"));
            sqlite.at_change(nth, refused).unwrap();
            if f.svc.execute(&f.token, end).is_ok() {
                break;
            }
            failed += 1;
            assert_eq!(ids(&f, "k"), [2], "{end}, change {nth}");
            let other = login(&f.svc);
            let consume = "insert into k select id from s";
            let e = f.svc.execute(&other, consume).unwrap_err().error;
            assert_eq!(e.code, "SNOWMOCK-0001", "{end}, change {nth}");
        }
        assert!(
            failed >= 2,
            "{end}: the rows of the log, and then the offset"
        );
        let _ = f.svc.execute(&f.token, "create table hook (id int)");
        f.run("create or replace table hook (id int)");
        assert_eq!((f.log("s").as_str(), ids(&f, "k")), (log, rows), "{end}");
    }
}

/// The rows that a `ROLLBACK` can't take out of a table stay, so they stay consumed. They
/// are given back when only another table has them.
#[test]
fn a_rollback_that_keeps_the_rows_keeps_the_offset() {
    on_both(|f| {
        f.run("create table k (id int)");
        f.run("create table l (id int)");
        f.run("create stream s2 on table t append_only = true");
        f.run("insert into t values (2, 'b')");
        let other = login(&f.svc);
        f.run("begin");
        f.run("insert into k select id from s");
        f.run("insert into l select id from s2");
        f.run_as(&other, "update k set id = 20");
        let e = f.svc.execute(&f.token, "rollback").unwrap_err().error;
        assert_eq!(e.code, "SNOWMOCK-0001");
        assert!(e.message.contains("D.PUBLIC.S stays"), "{}", e.message);
        assert_eq!((ids(&f, "k"), ids(&f, "l")), (vec![20], vec![]));
        assert_eq!((f.log("s").as_str(), f.log("s2").as_str()), ("", "2"));
        f.run("rollback");
        f.run_as(&other, "insert into l select id from s2");
        assert_eq!(ids(&f, "l"), [2]);
    });
}

/// The same when another session has renamed the stream between two statements that
/// consume it: whichever table can't be undone, it stays consumed under both names. No
/// statement renames a stream (#1654), so the store does.
#[test]
fn a_rollback_after_the_stream_was_renamed() {
    on_both(|f| {
        f.run("create table k (id int)");
        f.run("create table l (id int)");
        let other = login(&f.svc);
        let (mut now, mut next) = ("s", "s9");
        for rewritten in ["k", "l", ""] {
            f.run("insert into t values (2, 'b')");
            f.run("begin");
            f.run(&format!("insert into k select id from {now}"));
            f.rename_stream(now, next);
            f.run(&format!("insert into l select id from {next}"));
            if rewritten.is_empty() {
                f.run("rollback");
                assert_eq!(f.log(next), "2");
            } else {
                f.run_as(&other, &format!("update {rewritten} set id = 20"));
                assert_eq!(f.fails("rollback"), "SNOWMOCK-0001", "{rewritten}");
                assert_eq!(f.log(next), "", "{rewritten}");
            }
            let rows = ids(&f, "k").len() + ids(&f, "l").len();
            assert_eq!(rows, usize::from(!rewritten.is_empty()), "{rewritten}");
            f.run_as(&other, "truncate table k");
            f.run_as(&other, "truncate table l");
            std::mem::swap(&mut now, &mut next);
        }
    });
}

/// A session or a block that ends with its transaction open rolls it back, and lets the
/// stream go. In a block a temporary table is undone too (#1614), or its rows would be
/// given twice.
#[test]
fn a_session_or_a_block_that_ends_gives_the_rows_back() {
    on_both(|f| {
        f.run("create table k (id int)");
        f.run("create temporary table own (id int)");
        f.run("insert into t values (2, 'b')");
        let other = login(&f.svc);
        f.run_as(&other, "begin");
        f.run_as(&other, "insert into k select id from s");
        f.svc.close(&other).unwrap();
        assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("2", vec![]));
        let block = "begin begin transaction; insert into own select id from s; end";
        assert_eq!(f.fails(block), "090232");
        assert_eq!((f.log("s").as_str(), ids(&f, "own")), ("2", vec![]));
        f.run("insert into k select id from s");
        assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("", vec![2]));
    });
}

/// A server that stops with a transaction open keeps its rows, and the offset with them.
#[test]
fn a_stop_keeps_the_rows_and_the_offset() {
    let f = Fixture::on_disk();
    f.run("create table k (id int)");
    f.run("insert into t values (2, 'b')");
    f.run("begin");
    f.run("insert into k select id from s");
    f.run("insert into t values (3, 'c')");
    let f = f.stopped();
    assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("3", vec![2]));
    f.run("insert into k select id from s");
    assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("", vec![2, 3]));
}

/// A stream that is made anew while a transaction has consumed it begins at its own
/// offset, also after the `ROLLBACK`.
#[test]
fn a_stream_that_is_replaced_is_not_put_back() {
    on_both(|f| {
        f.run("create table k (id int)");
        f.run("insert into t values (2, 'b')");
        let other = login(&f.svc);
        f.run("begin");
        f.run("insert into k select id from s");
        f.run_as(
            &other,
            "create or replace stream s on table t append_only = true",
        );
        f.run_as(&other, "insert into t values (3, 'c')");
        f.run_as(&other, "insert into k select id from s");
        f.run("rollback");
        assert_eq!((f.log("s").as_str(), ids(&f, "k")), ("", vec![3]));
    });
}

/// Of an `INSERT` into several tables the temporary ones are written last, and each table
/// counts for what a `ROLLBACK` can take back.
#[test]
fn an_insert_into_several_tables() {
    on_both(|f| {
        f.run("create table k (id int)");
        f.run("create table l (id int)");
        f.run("create temporary table own (id int)");
        f.run("insert into t values (2, 'b')");
        let all = "insert all into k values (id) into own values (id) into l values (id) \
                   select id from s";
        let other = login(&f.svc);
        f.run("begin");
        f.run(all);
        f.run("rollback");
        let got = |f: &Fixture| (ids(f, "k"), ids(f, "own"), ids(f, "l"));
        assert_eq!(
            (f.log("s").as_str(), got(&f)),
            ("2", (vec![], vec![], vec![]))
        );
        f.run("begin");
        f.run(all);
        f.run_as(&other, "update l set id = 20");
        let e = f.svc.execute(&f.token, "rollback").unwrap_err().error;
        assert!(e.message.contains("D.PUBLIC.S stays"), "{}", e.message);
        assert_eq!(
            (f.log("s").as_str(), got(&f)),
            ("", (vec![], vec![], vec![20]))
        );
        f.run("insert into t values (3, 'c')");
        f.run("insert all into own values (id) select id from s");
        assert_eq!((f.log("s").as_str(), ids(&f, "own")), ("", vec![3]));
    });
}

/// The files of an unload stay when its transaction is rolled back, and the offset doesn't
/// (recorded). They go when the offset can't be moved.
#[test]
fn an_unload_consumes_after_its_files() {
    let f = Fixture::on_disk();
    f.run("create stage g");
    f.run("insert into t values (2, 'b')");
    let files = |f: &Fixture| f.svc.execute(&f.token, "list @g").unwrap().rows.len();
    let refused = || Err(SfError::internal("refused"));
    f.sqlite.as_ref().unwrap().at_change(1, refused).unwrap();
    f.fails("copy into @g/a from (select id from s)");
    assert_eq!((f.log("s").as_str(), files(&f)), ("2", 0));
    f.run("begin");
    f.run("copy into @g/a from (select id from s)");
    f.run("rollback");
    assert_eq!((f.log("s").as_str(), files(&f)), ("2", 1));
    f.run("copy into @g/b from (select id from s)");
    assert_eq!((f.log("s").as_str(), files(&f)), ("", 2));
}
