//! A table is replaced, dropped or renamed while a statement that writes to it
//! runs (#515).

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use snowmock_core::Value;

use crate::data_exec::CHANGE_ATTEMPTS;
use crate::stage_exec::tests::Fixture;

pub(super) type Change = Box<dyn FnOnce() + Send>;

/// By table name, what another session does before a statement looks at the
/// table again, and how many such looks pass before it. The tests run side by
/// side, so each has a table name of its own.
static MEANWHILE: Mutex<BTreeMap<String, (usize, Change)>> = Mutex::new(BTreeMap::new());

/// A test that failed does not fail the others.
fn waiting_changes() -> MutexGuard<'static, BTreeMap<String, (usize, Change)>> {
    MEANWHILE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs what another session does now, if a test has asked for it.
pub(crate) fn meanwhile(table: &str) {
    let mut waiting = waiting_changes();
    let change = match waiting.get_mut(table) {
        Some((0, _)) => waiting.remove(table),
        Some((looks, _)) => {
            *looks -= 1;
            None
        }
        None => None,
    };
    drop(waiting);
    if let Some((_, change)) = change {
        // The engine's threads can't start another statement themselves.
        let done = std::thread::spawn(change).join();
        assert!(done.is_ok(), "the other session failed");
    }
}

/// Lets another session run `change` after a statement has looked at `table`
/// again `looks` times.
pub(super) fn wait(f: &Fixture, table: &str, looks: usize, change: &[&str]) {
    let other = f.other_session();
    let change: Vec<String> = change.iter().map(ToString::to_string).collect();
    let run = move || {
        for sql in change {
            other.then(&sql);
        }
    };
    before_the_write(table, looks, Box::new(run));
}

/// As [`wait`], for anything that is done outside of the statement.
pub(super) fn before_the_write(table: &str, looks: usize, change: Change) {
    waiting_changes().insert(table.to_string(), (looks, change));
}

/// Runs `sql` with `change` as in [`wait`]. Gives the statement's first row.
pub(super) fn race(
    f: &Fixture,
    table: &str,
    looks: usize,
    change: &[&str],
    sql: &str,
) -> Vec<Value> {
    wait(f, table, looks, change);
    let mut done = f.then(sql);
    assert!(
        !waiting_changes().contains_key(table),
        "{sql}: the other session did not run"
    );
    done.rows.remove(0)
}

fn counts(row: &[Value]) -> Vec<i128> {
    row.iter()
        .filter_map(|v| match v {
            Value::Number { unscaled, .. } => Some(*unscaled),
            _ => None,
        })
        .collect()
}

/// Each statement on the table `R`, and the counts it returns.
fn statements(name: &str) -> Vec<(String, Vec<i128>)> {
    [
        ("insert into R select id + 5 from src", vec![2]),
        ("insert into R values (7)", vec![1]),
        ("insert overwrite into R select id from src", vec![2]),
        ("insert overwrite into R select id + 1 from R", vec![2]),
        ("delete from R where id = 1", vec![1]),
        ("delete from R", vec![2]),
        ("update R set id = 9", vec![2, 0]),
        (
            "merge into R using src on R.id = src.id when matched then delete",
            vec![2],
        ),
    ]
    .into_iter()
    .map(|(sql, counts)| (sql.replace('R', name), counts))
    .collect()
}

fn fixture(name: &str) -> Fixture {
    let f = Fixture::new();
    f.then("create table src (id number)");
    f.then("insert into src values (1), (2)");
    start(&f, name);
    f
}

fn start(f: &Fixture, name: &str) {
    f.then(&format!("create or replace table {name} (id number)"));
    f.then(&format!("insert into {name} values (1), (2)"));
}

fn ids(f: &Fixture, name: &str) -> Vec<Vec<String>> {
    f.texts(&format!("select id::varchar from {name} order by 1"))
}

#[test]
fn a_table_that_took_the_name_is_not_written() {
    let f = fixture("RACE_REPLACED");
    // With rows, and empty: an empty table looks like one that the statement
    // read when it was empty.
    for rows in [true, false] {
        for (sql, expected) in statements("RACE_REPLACED") {
            start(&f, "RACE_REPLACED");
            let mut change = vec!["create or replace table race_replaced (id number)"];
            if rows {
                change.push("insert into race_replaced values (100)");
            }
            let row = race(&f, "RACE_REPLACED", 0, &change, &sql);
            assert_eq!(counts(&row), expected, "{sql}");
            let left = ids(&f, "RACE_REPLACED");
            let kept: &[[&str; 1]] = if rows { &[["100"]] } else { &[] };
            assert_eq!(left, kept, "{sql}");
        }
    }
}

#[test]
fn a_statement_succeeds_when_its_table_is_dropped() {
    let f = fixture("RACE_DROPPED");
    for (sql, expected) in statements("RACE_DROPPED") {
        start(&f, "RACE_DROPPED");
        let row = race(&f, "RACE_DROPPED", 0, &["drop table race_dropped"], &sql);
        assert_eq!(counts(&row), expected, "{sql}");
        assert_eq!(f.error("select * from race_dropped").code, "002003");
    }
}

#[test]
fn a_renamed_table_is_written_under_its_new_name() {
    let f = fixture("RACE_RENAMED");
    let change = [
        "alter table race_renamed rename to race_moved",
        "create table race_renamed (id number)",
    ];
    let sql = "insert into race_renamed values (3)";
    race(&f, "RACE_RENAMED", 0, &change, sql);
    assert_eq!(ids(&f, "RACE_MOVED"), [["1"], ["2"], ["3"]]);
    assert_eq!(ids(&f, "RACE_RENAMED"), Vec::<Vec<String>>::new());
}

#[test]
fn a_renamed_table_is_written_when_its_definition_changed_too() {
    let f = Fixture::new();
    // Before the engine takes the values of the column, and after it.
    for looks in [0, 1] {
        f.then("create table race_numbered (n number autoincrement, id number)");
        f.then("insert into race_numbered (id) values (10)");
        let change = [
            "alter table race_numbered rename to race_counted",
            "alter table race_counted add column more number",
            "create table race_numbered (n number autoincrement, id number)",
        ];
        let sql = "insert into race_numbered (id) select 20";
        race(&f, "RACE_NUMBERED", looks, &change, sql);
        let rows = f.texts("select n::varchar, id::varchar from race_counted order by 1");
        assert_eq!(rows, [["1", "10"], ["2", "20"]], "{looks}");
        // The new table has its own values.
        f.then("insert into race_numbered (id) values (30)");
        let rows = f.texts("select n::varchar, id::varchar from race_numbered");
        assert_eq!(rows, [["1", "30"]], "{looks}");
        f.then("drop table race_numbered");
        f.then("drop table race_counted");
    }
    // Dropped before the engine takes the values.
    f.then("create table race_numbered (n number autoincrement, id number)");
    let sql = "insert into race_numbered (id) values (1), (2)";
    let row = race(&f, "RACE_NUMBERED", 0, &["drop table race_numbered"], sql);
    assert_eq!(counts(&row), [2]);
}

#[test]
fn a_statement_that_starts_again_reads_the_renamed_table() {
    let f = fixture("RACE_BOTH");
    for (sql, left) in [
        (
            "insert overwrite into race_both select id + 10 from race_both",
            ["11", "12", "13"].as_slice(),
        ),
        (
            "delete from race_both where id in (select max(id) from race_both)",
            &["1", "2"],
        ),
    ] {
        start(&f, "RACE_BOTH");
        let change = [
            "insert into race_both values (3)",
            "alter table race_both rename to race_first",
            "create table race_both (id number)",
            "insert into race_both values (100)",
        ];
        race(&f, "RACE_BOTH", 0, &change, sql);
        let rows: Vec<[&str; 1]> = left.iter().map(|id| [*id]).collect();
        assert_eq!(ids(&f, "RACE_FIRST"), rows, "{sql}");
        assert_eq!(ids(&f, "RACE_BOTH"), [["100"]], "{sql}");
        f.then("drop table race_first");
    }
}

#[test]
fn a_table_that_a_temporary_one_hides_by_now_is_an_error() {
    let f = fixture("RACE_HIDDEN");
    f.then("create temporary table race_front (id number)");
    let other = ["alter table race_hidden rename to race_front"];
    wait(&f, "RACE_HIDDEN", 0, &other);
    let error = f.error("insert into race_hidden values (3)");
    assert_eq!(error.code, "SNOWMOCK-0001");
    assert_eq!(ids(&f, "RACE_FRONT"), Vec::<Vec<String>>::new());
    f.then("drop table race_front");
    assert_eq!(ids(&f, "RACE_FRONT"), [["1"], ["2"]]);
}

#[test]
fn truncate_leaves_a_new_table_alone() {
    let f = fixture("RACE_TRUNCATED");
    let change = [
        "create or replace table race_truncated (id number)",
        "insert into race_truncated values (100)",
    ];
    race(
        &f,
        "RACE_TRUNCATED",
        0,
        &change,
        "truncate table race_truncated",
    );
    assert_eq!(ids(&f, "RACE_TRUNCATED"), [["100"]]);
}

#[test]
fn a_statement_that_starts_again_does_not_take_another_table() {
    let f = fixture("RACE_AGAIN");
    for sql in [
        "insert overwrite into race_again select id + 10 from race_again",
        "update race_again set id = id + 10",
    ] {
        // The table changes, so the statement starts again and reads the change.
        start(&f, "RACE_AGAIN");
        let insert = "insert into race_again values (3)";
        race(&f, "RACE_AGAIN", 0, &[insert], sql);
        assert_eq!(ids(&f, "RACE_AGAIN"), [["11"], ["12"], ["13"]], "{sql}");

        // It is replaced before the statement reads it again.
        start(&f, "RACE_AGAIN");
        let replace = [
            "create or replace table race_again (id number)",
            "insert into race_again values (100)",
        ];
        let third = f.other_session();
        let other = f.other_session();
        let change = move || {
            other.then(insert);
            wait(&third, "RACE_AGAIN", 0, &replace);
        };
        waiting_changes().insert("RACE_AGAIN".into(), (0, Box::new(change)));
        let row = f.then(sql).rows.remove(0);
        // What the first attempt computed.
        assert_eq!(counts(&row)[0], 2, "{sql}");
        assert!(!waiting_changes().contains_key("RACE_AGAIN"), "{sql}");
        assert_eq!(ids(&f, "RACE_AGAIN"), [["100"]], "{sql}");
    }
}

#[test]
fn copy_leaves_a_table_that_took_the_name_alone() {
    let replace = "create or replace table race_copied (id number)";
    for (options, looks) in [
        ("", 0),
        ("", 1),
        ("on_error = continue", 0),
        ("on_error = continue", 1),
    ] {
        let f = fixture("RACE_COPIED");
        f.put("put file:///tmp/r.csv @s", "r.csv", "5\n6\n");
        let from = if looks == 0 {
            "@s"
        } else {
            "(select $1 + 0 from @s)"
        };
        let copy = format!("copy into race_copied from {from} {options}");
        race(&f, "RACE_COPIED", looks, &[replace], &copy);
        assert_eq!(ids(&f, "RACE_COPIED"), Vec::<Vec<String>>::new(), "{looks}");
        // It has no load history either: the file is loaded.
        f.then(&copy);
        assert_eq!(ids(&f, "RACE_COPIED"), [["5"], ["6"]], "{looks}");
    }
}

#[test]
fn copy_writes_its_rows_and_its_load_history_in_one_step() {
    for options in ["", "on_error = continue"] {
        let f = fixture("RACE_ONE_STEP");
        f.put("put file:///tmp/r.csv @s", "r.csv", "5\n6\n");
        // It looks at the table when it reads it again and when it writes, and
        // a change after that would come between the rows and the history.
        wait(&f, "RACE_ONE_STEP", 2, &["truncate table race_one_step"]);
        let copy = format!("copy into race_one_step from @s {options}");
        f.then(&copy);
        let left = waiting_changes().remove("RACE_ONE_STEP");
        assert!(matches!(left, Some((0, _))), "{options}");
        f.then(&copy);
        let rows = [["1"], ["2"], ["5"], ["6"]];
        assert_eq!(ids(&f, "RACE_ONE_STEP"), rows, "{options}");
    }
}

#[test]
fn a_new_schema_of_the_name_is_not_written() {
    let f = fixture("RACE_OUTSIDE");
    f.then("create schema other");
    for kind in ["", "temporary"] {
        let table = "db.other.race_schema";
        f.then(&format!("create {kind} table {table} (id number)"));
        let change = [
            "create or replace schema db.other",
            "create table db.other.race_schema (id number)",
        ];
        let sql = format!("insert into {table} values (1)");
        race(&f, "RACE_SCHEMA", 0, &change, &sql);
        assert_eq!(ids(&f, table), Vec::<Vec<String>>::new(), "{kind}");
        f.then(&format!("drop table {table}"));
    }
}

/// Runs `sql` with `change` as in [`race`], also in a transaction that is
/// rolled back, and checks the rows of the tables in `left` after it.
fn race_as(name: &str, change: &[&str], sql: &str, left: &[(&str, &[&str])]) {
    let f = Fixture::new();
    for transaction in [false, true] {
        for (table, _) in left {
            f.then(&format!("drop table if exists {table}"));
        }
        start(&f, name);
        if transaction {
            f.then("begin");
        }
        race(&f, name, 0, change, sql);
        f.then("rollback");
        for (table, rows) in left {
            let rows: Vec<[&str; 1]> = rows.iter().map(|id| [*id]).collect();
            assert_eq!(ids(&f, table), rows, "{table}, {transaction}: {sql}");
        }
    }
}

/// Recorded 2026-12-26.
#[test]
fn create_or_replace_as_takes_the_name_and_leaves_the_other_table() {
    let sql = "create or replace table race_ctas as select 7::number id";
    let replace = [
        "create or replace table race_ctas (id number)",
        "insert into race_ctas values (100)",
    ];
    let new: (&str, &[&str]) = ("RACE_CTAS", &["7"]);
    race_as("RACE_CTAS", &replace, sql, &[new]);
    race_as("RACE_CTAS", &["drop table race_ctas"], sql, &[new]);
    let rename = ["alter table race_ctas rename to race_ctas_moved"];
    let moved: (&str, &[&str]) = ("RACE_CTAS_MOVED", &["1", "2"]);
    race_as("RACE_CTAS", &rename, sql, &[new, moved]);
}

/// Recorded 2026-12-26.
#[test]
fn create_as_leaves_a_table_that_took_the_name_alone() {
    let f = Fixture::new();
    let other = [
        "create table race_made (id number)",
        "insert into race_made values (100)",
    ];
    for begin in ["select 1", "begin"] {
        f.then(begin);
        wait(&f, "RACE_MADE", 0, &other);
        let error = f.error("create table race_made as select 7::number id");
        assert_eq!(error.code, "002002");
        assert_eq!(ids(&f, "RACE_MADE"), [["100"]]);
        f.then("rollback");
        f.then("drop table race_made");
        let sql = "create table if not exists race_made as select 7::number id";
        let done = race(&f, "RACE_MADE", 0, &other, sql);
        let kept = "RACE_MADE already exists, statement succeeded.";
        assert_eq!(done, [Value::text(kept)]);
        assert_eq!(ids(&f, "RACE_MADE"), [["100"]]);
        f.then("drop table race_made");
    }
}

#[test]
fn a_table_replaced_by_a_query_is_not_written() {
    let change = ["create or replace table race_query as select 100::number id"];
    for sql in [
        "insert into race_query values (3)",
        "insert overwrite into race_query select id + 1 from race_query",
        "delete from race_query",
        "update race_query set id = 9",
    ] {
        race_as("RACE_QUERY", &change, sql, &[("RACE_QUERY", &["100"])]);
    }
}

#[test]
fn a_rollback_undoes_what_was_written_to_the_new_table_too() {
    let f = fixture("RACE_UNDONE");
    let other = f.other_session();
    f.then("begin");
    f.then("insert into race_undone values (3)");
    f.then("delete from race_undone where id = 1");
    other.then("create or replace table race_undone as select 100::number id");
    f.then("insert into race_undone values (4)");
    f.then("rollback");
    assert_eq!(ids(&f, "RACE_UNDONE"), [["100"]]);
}

#[test]
fn a_rollback_undoes_what_went_to_a_renamed_table() {
    let f = fixture("RACE_BACK");
    f.then("begin");
    let rename = ["alter table race_back rename to race_away"];
    race(
        &f,
        "RACE_BACK",
        0,
        &rename,
        "insert into race_back values (3)",
    );
    f.then("rollback");
    assert_eq!(ids(&f, "RACE_AWAY"), [["1"], ["2"]]);
}

/// A statement that starts again reads its table by the old name, whatever has
/// that name now.
#[test]
fn a_statement_that_starts_again_reads_its_table_through_views_too() {
    let moved = [
        "insert into race_viewed values (3)",
        "alter table race_viewed rename to race_base",
    ];
    let hidden = [
        moved[0],
        moved[1],
        "create view race_viewed as select id from race_base where id > 1",
    ];
    let plain = "insert overwrite into race_viewed select id + 10 from race_viewed";
    let joined = "insert overwrite into race_viewed \
                  select t.id + 10 from race_viewed t join one on one.n = 1";
    let through = "insert overwrite into race_viewed select id + 10 from over_it";
    let merged = "merge into race_viewed t using (select id + 10 as id from race_viewed) s \
                  on t.id = s.id when not matched then insert all by name";
    let all = ["1", "11", "12", "13", "2", "3"];
    for (change, sql, left) in [
        (&hidden[..], plain, ["11", "12", "13"].as_slice()),
        (&moved, plain, &["11", "12", "13"]),
        (&moved, joined, &["11", "12", "13"]),
        (&moved, through, &["11", "12", "13"]),
        (&moved, merged, &all),
        (&hidden, merged, &all),
    ] {
        let f = fixture("RACE_VIEWED");
        f.then("create view one as select 1 n");
        f.then("create view over_it as select id from race_viewed");
        race(&f, "RACE_VIEWED", 0, change, sql);
        let rows: Vec<[&str; 1]> = left.iter().map(|id| [*id]).collect();
        assert_eq!(ids(&f, "RACE_BASE"), rows, "{sql}");
    }
}

#[test]
fn a_rollback_finds_a_table_that_was_renamed_away_and_back() {
    let f = fixture("RACE_AWAY_AND_BACK");
    let other = f.other_session();
    f.then("begin");
    f.then("insert into race_away_and_back values (3)");
    other.then("alter table race_away_and_back rename to race_old");
    other.then("create table race_away_and_back (id number)");
    f.then("insert into race_away_and_back values (4)");
    other.then("drop table race_away_and_back");
    other.then("alter table race_old rename to race_away_and_back");
    f.then("rollback");
    assert_eq!(ids(&f, "RACE_AWAY_AND_BACK"), [["1"], ["2"]]);
}

/// What another session's `COPY` has loaded meanwhile is not loaded again
/// (#558). The second statement answers as if it had run after the first
/// (recorded 2026-12-26).
#[test]
fn a_copy_does_not_load_what_another_one_loaded_meanwhile() {
    let done = Value::text("Copy executed with 0 files processed.");
    for (options, from, looks) in [
        ("", "@s", 0),
        ("", "@s", 1),
        ("", "(select $1 + 0 from @s)", 1),
        ("purge = true", "@s", 1),
        ("on_error = continue", "@s", 0),
        ("on_error = continue", "@s", 1),
    ] {
        let f = fixture("RACE_TWICE");
        f.put("put file:///tmp/r.csv @s", "r.csv", "5\n6\n");
        let copy = format!("copy into race_twice from {from} {options}");
        let row = race(&f, "RACE_TWICE", looks, &[&copy], &copy);
        assert_eq!(row, std::slice::from_ref(&done), "{copy} {looks}");
        let rows = [["1"], ["2"], ["5"], ["6"]];
        assert_eq!(ids(&f, "RACE_TWICE"), rows, "{copy} {looks}");
    }
}

/// The first statement removed the file before the second one read it.
#[test]
fn a_copy_finds_that_another_one_purged_its_file() {
    for options in ["", "on_error = continue"] {
        let f = fixture("RACE_PURGED");
        f.put("put file:///tmp/r.csv @s", "r.csv", "5\n6\n");
        let other = format!("copy into race_purged from @s purge = true {options}");
        let copy = format!("copy into race_purged from @s {options}");
        let row = race(&f, "RACE_PURGED:picked", 0, &[&other], &copy);
        let done = Value::text("Copy executed with 0 files processed.");
        assert_eq!(row, [done], "{options}");
        let rows = [["1"], ["2"], ["5"], ["6"]];
        assert_eq!(ids(&f, "RACE_PURGED"), rows, "{options}");
    }
}

/// `FORCE` loads whatever the history has, but no file that is gone: the
/// statement starts again with the files that are left (#620).
#[test]
fn a_forced_copy_starts_again_when_a_file_was_purged() {
    for options in ["", "on_error = continue"] {
        let f = fixture("RACE_GONE");
        f.put("put file:///tmp/a.csv @s", "a.csv", "5\n");
        f.put("put file:///tmp/b.csv @s", "b.csv", "6\n");
        let other = format!("copy into race_gone from @s files = ('a.csv') purge = true {options}");
        let copy = format!("copy into race_gone from @s force = true {options}");
        wait(&f, "RACE_GONE:picked", 0, &[&other]);
        let rows = f.then(&copy).rows;
        let files: Vec<_> = rows.iter().map(|r| r[0].clone()).collect();
        assert_eq!(files, [Value::text("s/b.csv")], "{options}");
        // `a` by the other statement, `b` by this one.
        let all = [["1"], ["2"], ["5"], ["6"]];
        assert_eq!(ids(&f, "RACE_GONE"), all, "{options}");
    }
}

/// With `FILES`, the second statement says that it skipped the file, and it
/// still loads the files that the other one did not.
#[test]
fn a_copy_starts_again_with_the_files_that_are_left() {
    for options in ["", "on_error = continue"] {
        let f = fixture("RACE_LEFT");
        f.put("put file:///tmp/a.csv @s", "a.csv", "5\n");
        f.put("put file:///tmp/b.csv @s", "b.csv", "6\n");
        let other = format!("copy into race_left from @s files = ('a.csv') {options}");
        let copy = format!("copy into race_left from @s files = ('a.csv', 'b.csv') {options}");
        wait(&f, "RACE_LEFT", 1, &[&other]);
        let rows = f.then(&copy).rows;
        let status: Vec<_> = rows.iter().map(|r| r[1].clone()).collect();
        let expected = [Value::text("LOADED"), Value::text("LOAD_SKIPPED")];
        assert_eq!(status, expected, "{options}");
        let all = [["1"], ["2"], ["5"], ["6"]];
        assert_eq!(ids(&f, "RACE_LEFT"), all, "{options}");
    }
}

#[test]
fn a_forced_copy_loads_what_another_one_loaded_meanwhile() {
    let f = fixture("RACE_FORCED");
    f.put("put file:///tmp/r.csv @s", "r.csv", "5\n");
    let copy = "copy into race_forced from @s force = true";
    race(&f, "RACE_FORCED", 1, &[copy], copy);
    assert_eq!(ids(&f, "RACE_FORCED"), [["1"], ["2"], ["5"], ["5"]]);
}

/// `RETURN_<n>_ROWS` reads files that were loaded before, too: its error is
/// not a sign that another statement loaded one meanwhile.
#[test]
fn a_validation_keeps_its_error_for_a_file_that_was_loaded() {
    let f = fixture("RACE_CHECKED");
    f.put("put file:///tmp/r.csv @s", "r.csv", "5\nx\n");
    f.then("copy into race_checked from @s on_error = continue");
    let error = f.error("copy into race_checked from @s validation_mode = return_2_rows");
    assert_eq!(error.code, "100038");
}

/// The history is that of the table the statement writes to, whatever has its
/// old name by now.
#[test]
fn a_copy_starts_again_when_its_table_was_renamed() {
    let f = fixture("RACE_MOVING");
    f.put("put file:///tmp/r.csv @s", "r.csv", "5\n");
    let change = [
        "copy into race_moving from @s",
        "alter table race_moving rename to race_moved_on",
        "create table race_moving (id number)",
    ];
    let copy = "copy into race_moving from @s";
    let row = race(&f, "RACE_MOVING", 1, &change, copy);
    let done = Value::text("Copy executed with 0 files processed.");
    assert_eq!(row, [done]);
    assert_eq!(ids(&f, "RACE_MOVED_ON"), [["1"], ["2"], ["5"]]);
    assert_eq!(ids(&f, "RACE_MOVING"), Vec::<Vec<String>>::new());
}

/// Other statements can load one file after another while a `COPY` of all of
/// them reads.
#[test]
fn a_copy_starts_again_as_often_as_files_are_taken_from_it() {
    const FILES: usize = CHANGE_ATTEMPTS + 4;
    let f = fixture("RACE_MANY");
    for n in 0..FILES {
        let put = "put file:///tmp/x.csv @s";
        f.put(put, &format!("f{n:02}.csv"), &format!("{n}\n"));
    }
    take_one_each_time(&f, 0, FILES - 1);
    f.then("copy into race_many from @s");
    waiting_changes().remove("RACE_MANY:picked");
    let count = f.texts("select count(*)::varchar from race_many");
    assert_eq!(count, [[(FILES + 2).to_string()]]);
}

/// Has another session load file `n` while the next attempt reads, and so on
/// up to `last`.
fn take_one_each_time(f: &Fixture, n: usize, last: usize) {
    let (other, next) = (f.other_session(), f.other_session());
    let change = move || {
        other.then(&format!(
            "copy into race_many from @s files = ('f{n:02}.csv')"
        ));
        // The other statement has looked for itself by now.
        if n + 1 < last {
            take_one_each_time(&next, n + 1, last);
        }
    };
    waiting_changes().insert("RACE_MANY:picked".into(), (0, Box::new(change)));
}

/// Has another session add a row every time a statement is about to write to
/// `table`, as often as `left` says.
fn add_at_each_write(f: &Fixture, table: &'static str, left: usize) {
    let (other, next) = (f.other_session(), f.other_session());
    let change = move || {
        other.then(&format!("insert into {table} values (100)"));
        // The statement reads the table again before its next write.
        if left > 1 {
            let again = move || add_at_each_write(&next, table, left - 1);
            waiting_changes().insert(table.into(), (0, Box::new(again)));
        }
    };
    waiting_changes().insert(table.into(), (0, Box::new(change)));
}

/// Rows that are added again and again don't make a statement fail (#573). It
/// writes over what it read, and the rows added since stay as they are.
#[test]
fn a_statement_finishes_while_rows_are_added() {
    for (sql, changed) in [
        ("update race_busy set id = id + 10", ["11", "12"].as_slice()),
        ("delete from race_busy where id < 100", &[]),
        (
            "insert overwrite into race_busy select id + 10 from race_busy where id < 100",
            &["11", "12"],
        ),
    ] {
        let f = fixture("RACE_BUSY");
        add_at_each_write(&f, "RACE_BUSY", 4 * CHANGE_ATTEMPTS);
        f.then(sql);
        waiting_changes().remove("RACE_BUSY");
        let rows = ids(&f, "RACE_BUSY");
        // Those added before the last attempt are rows that it read, too.
        let added = |row: &&Vec<String>| row[0] == "100" || row[0] == "110";
        let first: Vec<&str> = rows.iter().filter(|r| !added(r)).map(|r| &*r[0]).collect();
        assert_eq!(first, changed, "{sql}");
        // The one added during the last attempt stays as it is.
        assert!(rows.iter().any(|row| row[0] == "100"), "{sql}");
    }
}

/// Sessions that change one table at once take their turns, as on Snowflake
/// (recorded 2026-12-26).
#[test]
fn statements_that_change_one_table_wait_for_each_other() {
    const SESSIONS: usize = 8;
    const TIMES: usize = 25;
    let f = fixture("RACE_QUEUE");
    let threads: Vec<_> = (0..SESSIONS)
        .map(|n| {
            let other = f.other_session();
            std::thread::spawn(move || {
                let merge = "merge into race_queue t using (select 1 n) s on t.id >= 0 \
                             when matched then update set id = t.id + 1";
                let overwrite = "insert overwrite into race_queue select id + 1 from race_queue";
                let update = "update race_queue set id = id + 1";
                for _ in 0..TIMES {
                    other.run([update, merge, overwrite][n % 3]);
                }
            })
        })
        .collect();
    let failed = threads.into_iter().map(std::thread::JoinHandle::join);
    assert_eq!(failed.filter(Result::is_err).count(), 0);
    let added = SESSIONS * TIMES;
    let expected = [1 + added, 2 + added].map(|id| vec![id.to_string()]);
    assert_eq!(ids(&f, "RACE_QUEUE"), expected);
}

/// An overwrite empties the load history, so it must not keep rows that a
/// `COPY` added meanwhile: their file would be loaded a second time.
#[test]
fn an_overwrite_keeps_no_rows_whose_load_it_would_forget() {
    let f = fixture("RACE_FORGET");
    f.put("put file:///tmp/r.csv @s", "r.csv", "5\n");
    f.then("copy into race_forget from @s");
    add_at_each_write(&f, "RACE_FORGET", 4 * CHANGE_ATTEMPTS);
    let sql = "insert overwrite into race_forget select id from race_forget where id < 100";
    assert_eq!(f.error(sql).code, "SNOWMOCK-0500");
    waiting_changes().remove("RACE_FORGET");
    let done = Value::text("Copy executed with 0 files processed.");
    assert_eq!(f.then("copy into race_forget from @s").rows, [[done]]);
}

/// An `INSERT OVERWRITE ALL` that waits for its turn can find other columns in
/// its table then. Its values go to the columns that it names.
#[test]
fn a_multi_table_overwrite_finds_its_columns_anew() {
    let f = Fixture::new();
    f.run("create table MULTI_W (a int, b int, c int)");
    f.run("insert into MULTI_W values (1, 2, 3)");
    let sql = "insert overwrite all into MULTI_W (b, c) values (x, y) \
               select 10 x, 20 y from MULTI_W limit 1";
    let guard = f.busy("MULTI_W");
    let other = f.other_session();
    // The column goes while the statement waits for the table.
    let change = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        other.then("alter table MULTI_W drop column a");
        drop(guard);
    });
    f.then(sql);
    assert!(change.join().is_ok(), "the other session failed");
    assert_eq!(
        f.texts("select b::varchar, c::varchar from MULTI_W"),
        [["10", "20"]]
    );
}
