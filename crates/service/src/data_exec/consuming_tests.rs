//! What another session does between the read of a stream and the commit of the
//! statement that consumes it (ADR 0020). Not recorded: the recording tool has one
//! session.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use snowmock_catalog::{
    Added, History, MetadataStore, Partitions, SqliteStore, StreamRead, StreamRows,
};
use snowmock_core::{Timestamp, Value};

use super::replaced_tests::{before_the_write, race, wait};
use crate::stage_exec::tests::Fixture;

/// `<name>` with the rows 1 and 2, its stream `<name>_s`, and the empty table
/// `<name>_k`. The tests run side by side, and `race` knows a table by its name.
fn fixture(name: &str) -> Fixture {
    with_tables(Fixture::new(), name)
}

fn with_tables(f: Fixture, name: &str) -> Fixture {
    for sql in [
        format!("create table {name} (id int)"),
        format!("create stream {name}_s on table {name} append_only = true"),
        format!("create table {name}_k (id int)"),
        format!("insert into {name} values (1), (2)"),
    ] {
        // A table is known by the time it was made.
        f.then(&sql);
    }
    f
}

fn ids(f: &Fixture, from: &str) -> Vec<i128> {
    let rows = f.run(&format!("select id from {from} order by id")).rows;
    let id = |row: Vec<Value>| match row[..] {
        [Value::Number { unscaled, .. }] => unscaled,
        _ => panic!("{row:?}"),
    };
    rows.into_iter().map(id).collect()
}

/// Rows that are added after the read are given to the next one.
#[test]
fn rows_added_meanwhile_stay_in_the_stream() {
    let f = fixture("C_ADDED");
    race(
        &f,
        "C_ADDED_K",
        0,
        &["insert into C_ADDED values (3)"],
        "insert into C_ADDED_K select id from C_ADDED_S",
    );
    assert_eq!(ids(&f, "C_ADDED_K"), [1, 2]);
    assert_eq!(ids(&f, "C_ADDED_S"), [3]);
    race(
        &f,
        "C_ADDED_K",
        0,
        &["insert into C_ADDED values (4)"],
        "create or replace table C_ADDED_K as select id from C_ADDED_S",
    );
    assert_eq!(ids(&f, "C_ADDED_K"), [3]);
    assert_eq!(ids(&f, "C_ADDED_S"), [4]);
}

/// An overwrite that reads its table starts again when that has changed, and reads
/// of the stream what it read before.
#[test]
fn an_overwrite_that_starts_again_consumes_once() {
    let f = fixture("C_AGAIN");
    f.run("insert into C_AGAIN_K values (10)");
    race(
        &f,
        "C_AGAIN_K",
        0,
        &[
            "insert into C_AGAIN values (3)",
            "insert into C_AGAIN_K values (11)",
        ],
        "insert overwrite into C_AGAIN_K \
         select id from C_AGAIN_K union all select id from C_AGAIN_S",
    );
    assert_eq!(ids(&f, "C_AGAIN_K"), [1, 2, 10, 11]);
    assert_eq!(ids(&f, "C_AGAIN_S"), [3]);
}

/// A stream that is made anew begins at its own offset, and one that is gone has none.
#[test]
fn a_stream_that_is_replaced_meanwhile_keeps_its_own_offset() {
    let f = fixture("C_NEW");
    race(
        &f,
        "C_NEW_K",
        0,
        &[
            "create or replace stream C_NEW_S on table C_NEW append_only = true",
            "insert into C_NEW values (3)",
        ],
        "insert into C_NEW_K select id from C_NEW_S",
    );
    assert_eq!(ids(&f, "C_NEW_K"), [1, 2]);
    assert_eq!(ids(&f, "C_NEW_S"), [3]);
    race(
        &f,
        "C_NEW_K",
        0,
        &["drop stream C_NEW_S"],
        "insert into C_NEW_K select id from C_NEW_S",
    );
    assert_eq!(ids(&f, "C_NEW_K"), [1, 2, 3]);
}

/// It is the same stream under another name: the next one waits, and nothing is written
/// twice, also where a write can't be taken back.
#[test]
fn a_stream_that_is_renamed_meanwhile() {
    let f = fixture("C_NAME");
    f.then("create table C_NAME_L (id int)");
    let (name, other) = (f.other_session(), f.other_session());
    let rename = move || {
        name.rename_stream("C_NAME_S", "C_NAME_S9");
        std::thread::spawn(move || {
            other.then("insert into C_NAME_L select id from C_NAME_S9");
        });
        std::thread::sleep(Duration::from_millis(150));
    };
    before_the_write("C_NAME_K", 0, Box::new(rename));
    f.then("insert into C_NAME_K select id from C_NAME_S");
    assert_eq!(ids(&f, "C_NAME_K"), [1, 2]);
    // The other one consumes nothing, whether it has ended by now or not.
    f.then("insert into C_NAME_K select id from C_NAME_S9");
    assert_eq!(ids(&f, "C_NAME_K"), [1, 2]);
    assert_eq!(ids(&f, "C_NAME_L"), [0; 0]);
}

/// A temporary table can't be made in a schema that is gone, and then nothing is consumed.
#[test]
fn a_schema_that_is_dropped_meanwhile_consumes_nothing() {
    let f = fixture("C_GOES");
    f.then("create schema C_GOES_SCHEMA");
    f.then("use schema PUBLIC");
    let gone = ["drop schema C_GOES_SCHEMA"];
    wait(&f, "C_GOES_N", 0, &gone);
    f.error("create temporary table C_GOES_SCHEMA.C_GOES_N as select id from C_GOES_S");
    assert_eq!(ids(&f, "C_GOES_S"), [1, 2]);
}

/// The table that gets the rows is gone: the statement succeeds, as it does without
/// a stream (recorded for that, #515), so it has consumed.
#[test]
fn a_target_that_is_gone_consumes() {
    let f = fixture("C_GONE");
    race(
        &f,
        "C_GONE_K",
        0,
        &["drop table C_GONE_K"],
        "insert into C_GONE_K select id from C_GONE_S",
    );
    assert_eq!(ids(&f, "C_GONE_S"), [0; 0]);
}

/// Another session makes the table first: nothing is written, and nothing consumed.
#[test]
fn a_table_that_was_made_meanwhile_consumes_nothing() {
    let f = fixture("C_MADE");
    let made = "create table C_MADE_N (id int)";
    for sql in ["create table if not exists", "create table"] {
        wait(&f, "C_MADE_N", 0, &[made]);
        let sql = format!("{sql} C_MADE_N as select id from C_MADE_S");
        if sql.contains("exists") {
            f.run(&sql);
        } else {
            assert_eq!(f.error(&sql).code, "002002");
        }
        assert_eq!(ids(&f, "C_MADE_S"), [1, 2], "{sql}");
        assert_eq!(ids(&f, "C_MADE_N"), [0; 0], "{sql}");
        f.run("drop table C_MADE_N");
    }
}

/// A statement waits for the one that consumes its stream, and then reads what that one
/// left: here a row that came while it waited. It starts over from its text, with the
/// clauses that are taken off that.
#[test]
fn a_statement_waits_for_the_stream() {
    let f = fixture("C_WAIT");
    f.run("create stream C_WAIT_S2 on table C_WAIT append_only = true");
    for (n, sql) in [
        "insert into C_WAIT_K select id from C_WAIT_S",
        "insert into C_WAIT_K select id from C_WAIT_S2 where id < 0 union select id from C_WAIT_S",
        "insert overwrite into C_WAIT_K select id from C_WAIT_K where false \
         union all select id from C_WAIT_S",
        "create or replace table C_WAIT_K copy grants comment = 'c' as select id from C_WAIT_S",
    ]
    .iter()
    .enumerate()
    {
        let busy = f.busy_stream("C_WAIT_S");
        let other = f.other_session();
        let waiting = std::thread::spawn(move || drop(other.run(sql)));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!waiting.is_finished(), "{sql}");
        // It holds nothing while it waits.
        drop(f.busy_stream("C_WAIT_S2"));
        drop(f.busy("C_WAIT_K"));
        f.run(&format!("insert into C_WAIT values ({})", n + 3));
        drop(busy);
        waiting.join().unwrap();
        let came = i128::try_from(n + 3).unwrap();
        assert!(ids(&f, "C_WAIT_K").contains(&came), "{sql}");
        assert_eq!(ids(&f, "C_WAIT_S"), [0; 0], "{sql}");
    }
    let comment = f.run("show tables like 'C_WAIT_K'");
    let at = comment.columns.iter().position(|c| c.name == "comment");
    assert_eq!(comment.rows[0][at.unwrap()], Value::Text("c".into()));
}

/// Another server on the directory doesn't take turns with this one. That it was first is
/// found when the offset is moved; then nothing is written, and the statement starts over.
#[test]
fn another_server_is_first() {
    let name = format!("snowmock-consumed-first-{}.sqlite3", std::process::id());
    let file = std::env::temp_dir().join(name);
    let _ = std::fs::remove_file(&file);
    let store = Arc::new(SqliteStore::open(&file).unwrap());
    let f = with_tables(Fixture::over(store), "C_FIRST");
    let stream = f.stream("C_FIRST_S");
    let path = file.clone();
    let consume = move || {
        let other = SqliteStore::open(&path).unwrap();
        let StreamRows::Since { from, to, .. } =
            other.stream_rows(&stream.key, None, None).unwrap()
        else {
            panic!("the stream can't be read")
        };
        let read = StreamRead { stream, from, to };
        let at = Timestamp::from_micros(1);
        assert!(other.consume_stream(&read, at, None).unwrap());
    };
    before_the_write("C_FIRST_K", 0, Box::new(consume));
    f.run("insert into C_FIRST_K select id from C_FIRST_S");
    assert_eq!(ids(&f, "C_FIRST_K"), [0; 0]);
    f.run("insert into C_FIRST values (3)");
    f.run("insert into C_FIRST_K select id from C_FIRST_S");
    assert_eq!(ids(&f, "C_FIRST_K"), [3]);
    drop(f);
    let _ = std::fs::remove_file(&file);
}

/// Another server changes a table that an overwrite reads, after this one has looked at it
/// for the last time. Then nothing is written or consumed, and the statement starts again.
#[test]
fn another_server_changes_a_table_of_a_multi_table_overwrite() {
    let name = format!("snowmock-consumed-multi-{}.sqlite3", std::process::id());
    let file = std::env::temp_dir().join(name);
    let _ = std::fs::remove_file(&file);
    let store = Arc::new(SqliteStore::open(&file).unwrap());
    let f = with_tables(Fixture::over(store), "C_MULTI");
    f.then("create table C_MULTI_L (id int)");
    f.then("insert into C_MULTI_L values (20)");
    f.then("create stream C_MULTI_LS on table C_MULTI_L append_only = true");
    f.then("insert into C_MULTI_K values (10)");
    let schema = f.run("select current_database(), current_schema()").rows[0].clone();
    let [Value::Text(d), Value::Text(s)] = &schema[..] else {
        panic!("{schema:?}")
    };
    let (d, s, path) = (d.clone(), s.clone(), file.clone());
    let empty = move || {
        let other = SqliteStore::open(&path).unwrap();
        let nothing = Partitions::Replace {
            expected: None,
            parts: Vec::new(),
            added: Added::all(&[]),
        };
        let table = (d.as_str(), s.as_str(), "C_MULTI_K");
        let history = History::Add(Vec::new());
        assert!(other.write_table(table, nothing, history).unwrap());
    };
    before_the_write("C_MULTI_L was checked", 0, Box::new(empty));
    f.run("begin");
    f.run(
        "insert overwrite all into C_MULTI_L into C_MULTI_K \
         select id from C_MULTI_L union all select id from C_MULTI_K \
         union all select id from C_MULTI_S",
    );
    assert_eq!(ids(&f, "C_MULTI_L"), [1, 2, 20]);
    assert_eq!(ids(&f, "C_MULTI_K"), [1, 2, 20]);
    f.run("rollback");
    assert_eq!(ids(&f, "C_MULTI_L"), [20]);
    assert_eq!(ids(&f, "C_MULTI_K"), [0; 0]);
    assert_eq!(ids(&f, "C_MULTI_S"), [1, 2]);
    // What the first attempt had written is in no stream either.
    f.run("insert into C_MULTI_L values (21)");
    assert_eq!(ids(&f, "C_MULTI_LS"), [21]);
    drop(f);
    let _ = std::fs::remove_file(&file);
}

/// An overwrite starts again because its table changed, and then finds that it is gone:
/// it has consumed, as when it is gone at once.
#[test]
fn a_target_that_goes_while_an_overwrite_starts_again() {
    let f = fixture("C_LATE");
    let (writer, dropper) = (f.other_session(), f.other_session());
    let change = move || {
        writer.then("insert into C_LATE_K values (11)");
        let gone = move || drop(dropper.then("drop table C_LATE_K"));
        before_the_write("C_LATE_K", 0, Box::new(gone));
    };
    before_the_write("C_LATE_K", 0, Box::new(change));
    f.then(
        "insert overwrite into C_LATE_K \
         select id from C_LATE_K union all select id from C_LATE_S",
    );
    assert_eq!(f.error("select id from C_LATE_K").code, "002003");
    assert_eq!(ids(&f, "C_LATE_S"), [0; 0]);
}

/// The same for the statements that change a table's rows.
#[test]
fn a_target_that_goes_while_an_update_starts_again() {
    for (name, sql) in [
        (
            "C_LATE_U",
            "update C_LATE_U_K set id = 5 where id not in (select id from C_LATE_U_S)",
        ),
        (
            "C_LATE_D",
            "delete from C_LATE_D_K where id not in (select id from C_LATE_D_S)",
        ),
        (
            "C_LATE_M",
            "merge into C_LATE_M_K k using C_LATE_M_S s on k.id = s.id \
             when not matched then insert values (s.id)",
        ),
    ] {
        let f = fixture(name);
        let table = format!("{name}_K");
        f.then(&format!("insert into {table} values (10)"));
        let (writer, dropper) = (f.other_session(), f.other_session());
        let change = {
            let table = table.clone();
            move || {
                writer.then(&format!("insert into {table} values (11)"));
                let drop_it = format!("drop table {table}");
                let gone = move || drop(dropper.then(&drop_it));
                before_the_write(&table, 0, Box::new(gone));
            }
        };
        before_the_write(&table, 0, Box::new(change));
        f.then(sql);
        assert_eq!(f.error(&format!("select id from {table}")).code, "002003");
        assert_eq!(ids(&f, &format!("{name}_S")), [0; 0], "{sql}");
    }
}

/// A `CREATE TABLE ... AS` that has committed a transaction can be cancelled while it waits
/// for a stream: nothing of it is written yet. When it goes on instead, it still reads the
/// stream as it was in the transaction.
#[test]
fn a_statement_that_waits_after_a_commit() {
    let f = fixture("C_COMMITS");
    f.then("create table C_COMMITS_O (id int)");
    for cancelled in [true, false] {
        let busy = f.busy_stream("C_COMMITS_S");
        let session = f.other_session();
        let id = session.run("select current_session()").rows[0][0].clone();
        let Value::Text(id) = id else {
            panic!("{id:?}")
        };
        session.then("begin");
        session.then("insert into C_COMMITS_O values (1)");
        session.then("insert into C_COMMITS values (3)");
        let waiting = std::thread::spawn(move || {
            let sql = "create table C_COMMITS_N as select id from C_COMMITS_S";
            session.try_run(sql).map(drop)
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiting.is_finished());
        if cancelled {
            f.run(&format!("select system$cancel_all_queries({id})"));
            assert_eq!(waiting.join().unwrap().unwrap_err().code, "000604");
            drop(busy);
            assert_eq!(ids(&f, "C_COMMITS_O"), [1]);
            assert_eq!(ids(&f, "C_COMMITS_S"), [1, 2, 3]);
        } else {
            drop(busy);
            waiting.join().unwrap().unwrap();
            assert_eq!(ids(&f, "C_COMMITS_N"), [1, 2, 3]);
            assert_eq!(ids(&f, "C_COMMITS_S"), [3]);
        }
    }
}

/// The `BEGIN` of the transaction that a `CREATE` has committed is what was there before,
/// also when that waits for a stream afterwards.
#[test]
fn a_statement_that_waits_still_knows_what_it_has_committed() {
    let f = fixture("C_BEGAN");
    for waits in [false, true] {
        f.then("create or replace table C_BEGAN_O (id int)");
        f.then("insert into C_BEGAN values (3)");
        let busy = waits.then(|| f.busy_stream("C_BEGAN_S"));
        let session = f.other_session();
        session.then("insert into C_BEGAN_O values (1)");
        let begin = session.run("begin").query_id;
        session.then("insert into C_BEGAN_O values (2)");
        let create = std::thread::spawn(move || {
            session.then(&format!(
                "create or replace table C_BEGAN_N as select o.id from C_BEGAN_O \
                 at (statement => '{begin}') o where exists (select 1 from C_BEGAN_S)"
            ));
        });
        if waits {
            std::thread::sleep(Duration::from_millis(200));
            assert!(!create.is_finished());
        }
        drop(busy);
        create.join().unwrap();
        assert_eq!(ids(&f, "C_BEGAN_N"), [1], "{waits}");
    }
}
