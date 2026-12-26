//! A table is replaced, dropped or renamed while a statement that writes to it
//! runs (#515).

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use snowmock_core::Value;

use crate::stage_exec::tests::Fixture;

type Change = Box<dyn FnOnce() + Send>;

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
fn wait(f: &Fixture, table: &str, looks: usize, change: &[&str]) {
    let other = f.other_session();
    let change: Vec<String> = change.iter().map(ToString::to_string).collect();
    let run = move || {
        for sql in change {
            other.then(&sql);
        }
    };
    waiting_changes().insert(table.to_string(), (looks, Box::new(run)));
}

/// Runs `sql` with `change` as in [`wait`]. Gives the statement's first row.
fn race(f: &Fixture, table: &str, looks: usize, change: &[&str], sql: &str) -> Vec<Value> {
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
