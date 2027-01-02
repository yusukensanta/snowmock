//! The log of the tables' changes (ADR 0022), in each store.

use std::sync::Arc;

use rusqlite::Connection;
use snowmock_core::{SfType, Timestamp, VirtualClock};

use crate::{
    Added, Author, ColumnDef, CreateMode, Database, History, Identity, MemoryStore, MetadataStore,
    PartitionMeta, Partitions, Schema, SqliteStore, Table, TableChange, TableEvent, TableHistory,
    TableKind, TablePast, TableSettings, TransactionEnd, constraint::Constraint,
    constraint::ConstraintKind, constraint::Renamed,
};

const T: (&str, &str, &str) = ("D", "S", "T");

fn time(at: i64) -> Timestamp {
    Timestamp::from_micros(at)
}

fn clock(at: i64) -> Arc<VirtualClock> {
    Arc::new(VirtualClock::starting_at(time(at)))
}

fn table(name: &str, made: i64) -> Table {
    Table {
        database: "D".into(),
        schema: "S".into(),
        name: name.into(),
        kind: TableKind::Permanent,
        created_on: time(made),
        owner: "R".into(),
        comment: None,
        columns: vec![ColumnDef {
            default: Some("D.S.SEQ.NEXTVAL".into()),
            identity: Some(Identity {
                start: 1,
                increment: 1,
                order: None,
                next: 1,
            }),
            ..ColumnDef::new("ID", SfType::INTEGER)
        }],
        constraints: Vec::new(),
        changed: None,
        settings: TableSettings::default(),
    }
}

/// `D.S` with the table `T`, made at 10.
fn filled(store: &dyn MetadataStore) {
    let database = Database {
        name: "D".into(),
        created_on: time(1),
        owner: "R".into(),
        comment: None,
        transient: false,
        retention_days: None,
    };
    store.create_database(database, CreateMode::Fail).unwrap();
    store.create_schema(schema(), CreateMode::Fail).unwrap();
    by("made", 10, || {
        store
            .create_table(table("T", 10), CreateMode::Fail)
            .unwrap();
    });
}

fn schema() -> Schema {
    Schema {
        database: "D".into(),
        name: "S".into(),
        created_on: time(1),
        owner: "R".into(),
        comment: None,
        transient: false,
        retention_days: None,
    }
}

fn parts(paths: &str) -> Vec<PartitionMeta> {
    let part = |path: char| PartitionMeta {
        path: path.into(),
        row_count: 1,
        bytes: 2,
        created_on: time(3),
        columns: Vec::new(),
    };
    paths.chars().map(part).collect()
}

/// What `run` changes is the statement's.
fn by<R>(statement: &str, at: i64, run: impl FnOnce() -> R) -> R {
    let _writing = Author {
        statement: Some(statement.into()),
        nameable: statement != "made",
        transaction: None,
        clock: clock(at),
    }
    .enter();
    run()
}

/// The same in the transaction with this mark.
fn within<R>(mark: u32, at: i64, run: impl FnOnce() -> R) -> R {
    let _writing = Author {
        statement: Some(format!("of {mark}")),
        nameable: true,
        transaction: Some(mark),
        clock: clock(at),
    }
    .enter();
    run()
}

fn add(store: &dyn MetadataStore, table: (&str, &str, &str), paths: &str) {
    store
        .add_partitions(table, parts(paths), Added::none())
        .unwrap();
}

fn replace(store: &dyn MetadataStore, table: (&str, &str, &str), paths: &str) {
    let partitions = Partitions::Replace {
        expected: None,
        parts: parts(paths),
        added: Added::none(),
    };
    let done = store.write_table(table, partitions, History::Add(Vec::new()));
    assert!(done.unwrap());
}

fn past(store: &dyn MetadataStore, table: (&str, &str, &str)) -> (TablePast, TableHistory) {
    let past = store.past(table).unwrap().unwrap();
    let history = past.history.clone().unwrap();
    (past, history)
}

/// The paths of the table as of the version `version`.
fn paths_at(store: &dyn MetadataStore, table: (&str, &str, &str), version: u64) -> String {
    let (past, history) = past(store, table);
    let stays = |c: &TableChange| c.committed.is_some_and(|m| m.version <= version);
    let was = history.undone(past.partitions, &stays).unwrap();
    was.iter().map(|p| p.path.as_str()).collect()
}

fn statements(history: &TableHistory) -> Vec<&str> {
    let changes = history.changes.iter();
    changes
        .map(|c| c.statement.as_deref().unwrap_or("-"))
        .collect()
}

fn versions(store: &dyn MetadataStore) {
    filled(store);
    let (_, history) = past(store, T);
    assert_eq!(history.since, store.last_moment().unwrap());
    assert_eq!(history.since.time, time(10));
    assert_eq!(history.changes, []);
    let made = history.since.version;

    let mut lists = vec![(made, String::new())];
    let mut note = |paths: &str| {
        let last = store.last_moment().unwrap().version;
        assert!(last > lists.last().unwrap().0, "{paths}: no version");
        lists.push((last, paths.to_string()));
    };
    by("one", 20, || add(store, T, "abc"));
    note("abc");
    by("two", 30, || replace(store, T, "axc"));
    note("axc");
    by("three", 40, || add(store, T, "d"));
    note("axcd");
    by("four", 50, || replace(store, T, ""));
    note("");
    by("five", 60, || replace(store, T, "bx"));
    note("bx");
    for (version, paths) in &lists {
        // In the order that the table had.
        assert_eq!(paths_at(store, T, *version), *paths, "{version}");
    }
    let (past, history) = past(store, T);
    assert_eq!(past.table, store.table("D", "S", "T").unwrap().unwrap());
    assert_eq!(
        statements(&history),
        ["one", "two", "three", "four", "five"]
    );
    let times = history.changes.iter().map(|c| c.committed.unwrap().time);
    let times: Vec<_> = times.collect();
    assert_eq!(times, [20, 30, 40, 50, 60].map(time));
    assert!(history.changes.iter().all(|c| c.nameable));
    // What was taken out is all there.
    assert_eq!(history.changes[1].removed, [(1, parts("b").remove(0))]);

    // Nothing is no version, nor is the same list again.
    let last = store.last_moment().unwrap();
    by("none", 70, || {
        add(store, T, "");
        replace(store, T, "bx");
    });
    assert_eq!(store.last_moment().unwrap(), last);
    // The clock is set back, and the time of the versions isn't.
    by("early", 5, || add(store, T, "e"));
    let moment = store.last_moment().unwrap();
    assert_eq!((moment.version, moment.time), (last.version + 1, last.time));
}

fn definitions(store: &dyn MetadataStore) {
    filled(store);
    by("one", 20, || add(store, T, "a"));
    // Only what an `INSERT` moves.
    let last = store.last_moment().unwrap();
    let mut now = store.table("D", "S", "T").unwrap().unwrap();
    now.columns[0].identity.as_mut().unwrap().next = 9;
    now.comment = Some("c".into());
    by("insert", 21, || store.update_table(T, now.clone()).unwrap());
    store.touch_table(T, time(22)).unwrap();
    assert_eq!(store.last_moment().unwrap(), last);

    let mut renamed = now.clone();
    renamed.name = "U".into();
    renamed.columns[0].name = "NR".into();
    renamed.constraints = vec![Constraint::new(
        "FK".into(),
        ConstraintKind::ForeignKey {
            table: ["D", "S", "P"].map(String::from),
            key: "PK".into(),
            columns: vec!["ID".into()],
            made: 5,
        },
        vec!["NR".into()],
        time(30),
    )];
    by("alter", 30, || {
        store.update_table(T, renamed.clone()).unwrap();
    });
    let u = ("D", "S", "U");
    let (_, history) = past(store, u);
    assert_eq!(statements(&history), ["one", "alter"]);
    let before = history.changes[1].before.clone().unwrap();
    assert_eq!(before.name, ["D", "S", "T"]);
    assert_eq!(before.columns, now.columns);
    assert_eq!(before.constraints, []);
    assert_eq!(paths_at(store, u, history.since.version), "");

    // A rename of what the definitions name rewrites them, and is no change.
    let mut plain = renamed;
    plain.constraints = Vec::new();
    plain.columns[0].default = None;
    by("plain", 40, || store.update_table(u, plain).unwrap());
    let last = store.last_moment().unwrap();
    store
        .replace_defaults("D.S.SEQ.NEXTVAL", "D.S.OTHER.NEXTVAL")
        .unwrap();
    store
        .follow_renamed(&Renamed {
            old: ["D", "S", "P"].map(String::from),
            new: ["D", "S", "Q"].map(String::from),
            made: vec![5],
            key: None,
            remade: None,
            column: None,
        })
        .unwrap();
    assert_eq!(store.last_moment().unwrap(), last);
    let (_, history) = past(store, u);
    assert_eq!(statements(&history), ["one", "alter", "plain"]);
    for change in &history.changes[1..] {
        let before = change.before.as_ref().unwrap();
        let default = before.columns[0].default.as_deref();
        assert_eq!(default, Some("D.S.OTHER.NEXTVAL"));
    }
    let keys = &history.changes[2].before.as_ref().unwrap().constraints;
    let ConstraintKind::ForeignKey { table, .. } = &keys[0].kind else {
        panic!("{keys:?}");
    };
    assert_eq!(table[2], "Q");
}

fn transactions(store: &dyn MetadataStore) {
    filled(store);
    let other = ("D", "S", "O");
    by("made", 11, || {
        store
            .create_table(table("O", 11), CreateMode::Fail)
            .unwrap();
    });
    by("one", 20, || add(store, T, "a"));
    let before = store.last_moment().unwrap();
    within(1, 30, || {
        add(store, T, "b");
        add(store, other, "x");
        replace(store, T, "bc");
    });
    within(2, 31, || add(store, other, "y"));
    // Nobody else has a version of it yet, and its own changes are told apart.
    assert_eq!(store.last_moment().unwrap(), before);
    let (_, history) = past(store, other);
    let marks: Vec<_> = history.changes.iter().map(|c| c.transaction).collect();
    assert_eq!(marks, [Some(1), Some(2)]);
    assert!(history.changes.iter().all(|c| c.committed.is_none()));
    // A change of the definition doesn't wait.
    within(1, 32, || {
        let mut now = store.table("D", "S", "O").unwrap().unwrap();
        now.columns[0].name = "NR".into();
        store.update_table(other, now).unwrap();
    });
    let altered = store.last_moment().unwrap();
    assert_eq!(altered.version, before.version + 1);

    store
        .settle_changes(1, &*clock(40), TransactionEnd::Committed)
        .unwrap();
    let committed = store.last_moment().unwrap();
    assert_eq!(
        (committed.version, committed.time),
        (altered.version + 1, time(40))
    );
    let (_, history) = past(store, T);
    let moments: Vec<_> = history.changes.iter().map(|c| c.committed).collect();
    assert_eq!(moments, [Some(before), Some(committed), Some(committed)]);
    assert_eq!(paths_at(store, T, before.version), "a");
    assert_eq!(paths_at(store, other, altered.version), "");
    assert_eq!(paths_at(store, other, committed.version), "x");

    // What undoes them has the mark too.
    within(2, 50, || {
        add(store, T, "z");
        replace(store, other, "x");
        replace(store, T, "bc");
    });
    let end = TransactionEnd::RolledBack { kept: &[] };
    store.settle_changes(2, &*clock(50), end).unwrap();
    assert_eq!(store.last_moment().unwrap(), committed);
    assert_eq!(past(store, T).1.changes.len(), 3);
    let (now, history) = past(store, other);
    assert_eq!(statements(&history), ["of 1", "of 1"]);
    assert_eq!(now.partitions, parts("x"));

    // One that can't be undone stays, and the others don't.
    within(3, 60, || {
        add(store, T, "k");
        add(store, other, "l");
        replace(store, other, "x");
    });
    let end = TransactionEnd::RolledBack { kept: &[time(10)] };
    store.settle_changes(3, &*clock(61), end).unwrap();
    let kept = store.last_moment().unwrap();
    assert_eq!((kept.version, kept.time), (committed.version + 1, time(61)));
    let (_, history) = past(store, T);
    assert_eq!(history.changes.last().unwrap().committed, Some(kept));
    assert_eq!(past(store, other).1.changes.len(), 2);
    // One that has changed nothing.
    store
        .settle_changes(4, &*clock(70), TransactionEnd::Committed)
        .unwrap();
    assert_eq!(store.last_moment().unwrap(), kept);
}

fn dropped(store: &dyn MetadataStore) {
    filled(store);
    by("one", 20, || add(store, T, "a"));
    let since = past(store, T).1.since;
    by("drop", 30, || {
        assert!(store.drop_table("D", "S", "T", time(30)).unwrap());
    });
    assert_eq!(store.past(T).unwrap(), None);
    by("made", 40, || {
        store
            .create_table(table("T", 40), CreateMode::Fail)
            .unwrap();
        add(store, T, "n");
        store
            .create_table(table("T", 41), CreateMode::Replace)
            .unwrap();
    });
    // Another table of that name has a past of its own.
    let (_, history) = past(store, T);
    assert!(history.since > since && history.changes.is_empty());
    by("drop", 42, || {
        store.drop_table("D", "S", "T", time(42)).unwrap()
    });
    for _ in 0..2 {
        by("undrop", 50, || store.undrop_table("D", "S", "T").unwrap());
        by("away", 51, || {
            let mut away = store.table("D", "S", "T").unwrap().unwrap();
            away.name = format!("T{}", away.created_on.as_micros());
            store.update_table(T, away).unwrap();
        });
    }
    let (_, replaced) = past(store, ("D", "S", "T40"));
    assert_eq!(statements(&replaced)[..2], ["made", "made"]);
    assert_eq!(replaced.changes[1].event, Some(TableEvent::Dropped));
    by("undrop", 60, || store.undrop_table("D", "S", "T").unwrap());
    let (_, history) = past(store, T);
    assert_eq!(history.since, since);
    assert_eq!(statements(&history), ["one", "drop", "undrop"]);
    let events: Vec<_> = history.changes.iter().map(|c| c.event).collect();
    assert_eq!(
        events,
        [None, Some(TableEvent::Dropped), Some(TableEvent::Restored)]
    );
    assert_eq!(paths_at(store, T, since.version), "");

    // What a transaction still does to a dropped table is in its past as well.
    within(7, 70, || add(store, T, "b"));
    by("drop", 71, || {
        store.drop_table("D", "S", "T", time(71)).unwrap()
    });
    within(7, 72, || {
        let amended = store.amend_dropped(T, time(10), &mut |version| {
            version.partitions = parts("a");
        });
        assert!(amended.unwrap());
    });
    let end = TransactionEnd::RolledBack { kept: &[] };
    store.settle_changes(7, &*clock(72), end).unwrap();
    by("undrop", 73, || store.undrop_table("D", "S", "T").unwrap());
    let (now, history) = past(store, T);
    assert_eq!(now.partitions, parts("a"));
    assert_eq!(statements(&history)[3..], ["drop", "undrop"]);

    // A schema that goes and comes back changes no table in it.
    let last = store.last_moment().unwrap();
    store.drop_schema("D", "S").unwrap();
    store.undrop_schema("D", "S").unwrap();
    store.drop_database("D").unwrap();
    within(8, 74, || {
        let amended = store.amend_dropped(T, time(10), &mut |version| {
            version.partitions = parts("ac");
        });
        assert!(amended.unwrap());
    });
    store.undrop_database("D").unwrap();
    assert_eq!(store.last_moment().unwrap(), last);
    let (_, now) = past(store, T);
    assert_eq!(now.changes[..history.changes.len()], history.changes);
    assert_eq!(now.changes.last().unwrap().transaction, Some(8));

    // Without retention nothing is kept.
    let mut short = table("SHORT", 80);
    short.settings.retention_days = Some(0);
    by("made", 80, || {
        store.create_table(short, CreateMode::Fail).unwrap();
    });
    let last = store.last_moment().unwrap();
    by("drop", 81, || {
        store.drop_table("D", "S", "SHORT", time(81)).unwrap()
    });
    assert_eq!(store.last_moment().unwrap(), last);
    assert_eq!(store.past(("D", "S", "SHORT")).unwrap(), None);
}

/// The time is that of the change, and not that of the statement's start.
fn waited(store: &dyn MetadataStore) {
    filled(store);
    let clock = clock(20);
    let author = Author {
        statement: None,
        nameable: true,
        transaction: None,
        clock: clock.clone(),
    };
    let _writing = author.enter();
    clock.advance_micros(5);
    add(store, T, "a");
    assert_eq!(store.last_moment().unwrap().time, time(25));
}

fn unclaimed(store: &dyn MetadataStore) {
    filled(store);
    by("one", 20, || add(store, T, "a"));
    add(store, T, "b");
    assert_eq!(store.past(T).unwrap().unwrap().history, None);
    // The next one knows from just before itself.
    by("three", 30, || add(store, T, "c"));
    let (_, history) = past(store, T);
    assert_eq!(statements(&history), ["three"]);
    assert_eq!(paths_at(store, T, history.since.version), "ab");
    store
        .create_table(table("N", 40), CreateMode::Fail)
        .unwrap();
    let n = ("D", "S", "N");
    assert_eq!(store.past(n).unwrap().unwrap().history, None);
    store.begin_histories(time(50)).unwrap();
    assert_eq!(past(store, n).1.since, store.last_moment().unwrap());
    assert_eq!(past(store, T).1, history);
    // A table that is out of sight doesn't begin one.
    add(store, T, "d");
    store.drop_schema("D", "S").unwrap();
    by("amended", 55, || {
        let amended = store.amend_dropped(T, time(10), &mut |version| {
            version.partitions = parts("a");
        });
        assert!(amended.unwrap());
    });
    store.undrop_schema("D", "S").unwrap();
    assert_eq!(store.past(T).unwrap().unwrap().history, None);
    by("claimed", 56, || add(store, T, "e"));
    // A drop that nobody claims.
    store.drop_table("D", "S", "T", time(60)).unwrap();
    by("amended", 65, || {
        let amended = store.amend_dropped(T, time(10), &mut |version| {
            version.partitions = parts("a");
        });
        assert!(amended.unwrap());
    });
    by("undrop", 70, || store.undrop_table("D", "S", "T").unwrap());
    assert_eq!(statements(&past(store, T).1), ["undrop"]);
}

const DAY: i64 = 86_400_000_000;

/// The period that applies when the table is written decides what stays, and a day at
/// the least. It is done when the first change is a tenth of the period older.
fn cleaned(store: &dyn MetadataStore) {
    filled(store);
    let (k, later) = (("D", "S", "K"), DAY / 10);
    by("made", DAY, || {
        let made = table("K", DAY);
        store.create_table(made, CreateMode::Fail).unwrap();
    });
    let since = past(store, k).1.since;
    let at = |statement: &str, at: i64| by(statement, at, || add(store, k, statement));
    let left = || past(store, k).1;
    for (statement, time) in [
        ("a", 1),
        ("b", later),
        ("c", later + 2),
        ("d", DAY + later + 1),
    ] {
        at(statement, DAY + time);
    }
    assert_eq!(statements(&left()), ["a", "b", "c", "d"]);
    store.set_retention("D", Some("S"), Some(2)).unwrap();
    at("e", 2 * DAY + later + 2);
    assert_eq!(left().since, since);
    // 0 days are one. `c` is a day old to the microsecond: it can still be read.
    store.set_retention("D", Some("S"), Some(0)).unwrap();
    by("f", 2 * DAY + later + 2, || replace(store, k, "f"));
    let history = left();
    assert_eq!(statements(&history), ["c", "d", "e", "f"]);
    assert_eq!(history.since.time, time(DAY + later));
    assert_eq!(history.since.version, since.version + 2);
    assert_eq!(paths_at(store, k, history.since.version), "ab");
    assert_eq!(paths_at(store, k, history.since.version + 3), "abcde");
    // What an open transaction has changed stays, and holds up nothing.
    within(77, 3 * DAY, || add(store, k, "g"));
    at("h", 3 * DAY + 1);
    at("i", 9 * DAY);
    assert_eq!(statements(&left()), ["of 77", "i"]);
    assert_eq!(left().since.time, time(3 * DAY + 1));
    let end = TransactionEnd::Committed;
    store.settle_changes(77, &*clock(9 * DAY), end).unwrap();
    at("j", 9 * DAY + 1);
    assert_eq!(statements(&left()), ["of 77", "i", "j"]);
    at("l", 12 * DAY);
    assert_eq!(statements(&left()), ["l"]);
    // The table's own period comes first, and a change of the columns cleans too.
    let mut own = store.table("D", "S", "K").unwrap().unwrap();
    own.settings.retention_days = Some(5);
    by("m", 12 * DAY, || {
        store.update_table(k, own.clone()).unwrap();
    });
    at("n", 16 * DAY);
    assert_eq!(statements(&left()), ["l", "n"]);
    own.columns[0].nullable = !own.columns[0].nullable;
    by("o", 20 * DAY, || store.update_table(k, own).unwrap());
    assert_eq!(statements(&left()), ["n", "o"]);
    store.set_retention("D", Some("S"), None).unwrap();
}

/// What a statement writes in one commit is one version.
fn joined(store: &dyn MetadataStore) {
    filled(store);
    by("made", 15, || {
        store
            .create_table(table("K", 15), CreateMode::Fail)
            .unwrap();
    });
    let k = ("D", "S", "K");
    let before = store.last_moment().unwrap().version;
    by("both", 20, || {
        let mut work = || {
            add(store, T, "a");
            add(store, k, "b");
            Ok(())
        };
        store.atomically(&mut work).unwrap();
    });
    let moment = store.last_moment().unwrap();
    assert_eq!(moment.version, before + 1);
    let named = store.named_change("both").unwrap().unwrap();
    assert_eq!(named.committed, Some((moment.version, moment)));
    assert_eq!(past(store, T).1.changes[0].committed, Some(moment));
    // Two commits are two, and two statements in one are.
    by("both", 21, || {
        store
            .atomically(&mut || {
                add(store, T, "c");
                Ok(())
            })
            .unwrap();
    });
    assert_eq!(store.last_moment().unwrap().version, before + 2);
    let mut work = || {
        by("one", 22, || add(store, T, "d"));
        by("two", 22, || add(store, k, "e"));
        by("one", 22, || add(store, T, "f"));
        Ok(())
    };
    store.atomically(&mut work).unwrap();
    assert_eq!(store.last_moment().unwrap().version, before + 5);
    let named = store.named_change("one").unwrap().unwrap();
    assert_eq!(named.committed.unwrap().0, before + 3);
}

/// Each on a store of its own, of both kinds.
#[test]
fn every_store_keeps_the_same_log() {
    for run in [
        versions,
        definitions,
        transactions,
        dropped,
        cleaned,
        joined,
        unclaimed,
        waited,
    ] {
        run(&MemoryStore::new());
        run(&SqliteStore::in_memory().unwrap());
    }
}

/// A file that is deleted with the test.
struct File(std::path::PathBuf);

impl File {
    fn new(name: &str) -> Self {
        let file = format!("snowmock-history-{name}-{}.sqlite3", std::process::id());
        let file = std::env::temp_dir().join(file);
        let _ = std::fs::remove_file(&file);
        Self(file)
    }

    fn open(&self) -> SqliteStore {
        SqliteStore::open(&self.0).unwrap()
    }

    /// Changes the file as an older version does, which knows nothing of the log.
    fn older(&self, sql: &str) {
        let conn = Connection::open(&self.0).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_batch(sql).unwrap();
    }

    fn rows(&self, table: &str) -> i64 {
        let conn = Connection::open(&self.0).unwrap();
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn the_log_is_in_the_file() {
    let file = File::new("file");
    let before = {
        let store = file.open();
        filled(&store);
        by("one", 20, || add(&store, T, "ab"));
        by("two", 30, || replace(&store, T, "b"));
        past(&store, T)
    };
    let store = file.open();
    store.begin_histories(time(100)).unwrap();
    assert_eq!(past(&store, T), before);
    assert_eq!(store.last_moment().unwrap().time, time(30));
}

#[test]
fn what_an_older_version_writes_ends_the_history() {
    let insert = "INSERT INTO partitions \
         (database, schema, tbl, path, row_count, bytes, created_on, columns) \
         VALUES ('D', 'S', 'T', 'old', 1, 1, 0, '[]')";
    for sql in [
        insert,
        "DELETE FROM partitions",
        "UPDATE tables SET columns = replace(columns, 'ID', 'NR')",
        "UPDATE tables SET constraints = '[ ]'",
        "UPDATE tables SET name = 'N'; UPDATE tables SET name = 'T'",
    ] {
        let file = File::new("older");
        {
            let store = file.open();
            filled(&store);
            by("one", 20, || add(&store, T, "a"));
        }
        file.older(sql);
        let store = file.open();
        assert_eq!(store.past(T).unwrap().unwrap().history, None, "{sql}");
        // A write here doesn't hide it: what is known begins just before.
        by("two", 30, || add(&store, T, "b"));
        let (_, history) = past(&store, T);
        assert_eq!(statements(&history), ["two"], "{sql}");
        assert_eq!(history.since.time, time(30));
        file.older(insert);
        store.begin_histories(time(40)).unwrap();
        let (_, history) = past(&store, T);
        assert_eq!((history.since.time, history.changes.len()), (time(40), 0));
    }
}

#[test]
fn what_an_older_version_makes_and_drops_has_no_history() {
    let file = File::new("made");
    filled(&file.open());
    file.older(
        "INSERT INTO tables (database, schema, name, kind, created_on, owner, columns) \
             VALUES ('D', 'S', 'N', 'TABLE', 5, 'R', '[]'); \
         DELETE FROM tables WHERE name = 'T'",
    );
    let store = file.open();
    assert_eq!(store.past(("D", "S", "N")).unwrap().unwrap().history, None);
    store.begin_histories(time(40)).unwrap();
    assert_eq!(past(&store, ("D", "S", "N")).1.since.time, time(40));
    assert_eq!(file.rows("table_histories"), 1);
    // Out of sight and back is no change, in an older version too.
    file.older(
        "PRAGMA defer_foreign_keys = ON; BEGIN; \
         UPDATE schemas SET name = char(1) || '1'; UPDATE tables SET schema = char(1) || '1'; \
         UPDATE schemas SET name = 'S'; UPDATE tables SET schema = 'S'; COMMIT",
    );
    assert_eq!(past(&store, ("D", "S", "N")).1.changes, []);
}

#[test]
fn a_start_commits_what_a_stopped_server_left_open() {
    let file = File::new("open");
    let (since, kept) = {
        let store = file.open();
        filled(&store);
        by("one", 20, || add(&store, T, "a"));
        within(1, 30, || add(&store, T, "b"));
        // The file of a server that ends goes with it; its marks are left.
        (past(&store, T).1.since, store.last_moment().unwrap())
    };
    let store = file.open();
    store.begin_histories(time(60)).unwrap();
    let last = store.last_moment().unwrap();
    // Not when it was made: since then, versions were read without it.
    assert_eq!((last.version, last.time), (kept.version + 1, time(60)));
    let (now, history) = past(&store, T);
    assert_eq!(now.partitions, parts("ab"));
    assert_eq!(history.since, since);
    assert_eq!(history.changes[1].committed, Some(last));
}

#[test]
fn a_start_cleans_the_log() {
    let file = File::new("cleaned");
    let store = file.open();
    filled(&store);
    by("a", 20, || add(&store, T, "a"));
    by("b", DAY, || add(&store, T, "b"));
    assert_eq!(file.rows("changed_partitions"), 2);
    drop(store);
    let store = file.open();
    store.begin_histories(time(DAY + 21)).unwrap();
    assert_eq!(statements(&past(&store, T).1), ["a", "b"]);
    store.begin_histories(time(DAY + DAY / 10 + 21)).unwrap();
    assert_eq!(statements(&past(&store, T).1), ["b"]);
    assert_eq!(past(&store, T).1.since.time, time(20));
    assert_eq!(file.rows("changed_partitions"), 1);
}

/// A schema that an older release dropped counts as dropped at the next start.
#[test]
fn a_start_times_what_was_dropped_before() {
    let file = File::new("dropped-before");
    let store = file.open();
    filled(&store);
    store.drop_schema(T.0, T.1).unwrap();
    assert_eq!(file.rows("dropped_container_times"), 0);
    drop(store);
    let store = file.open();
    store.begin_histories(time(5 * DAY)).unwrap();
    store.begin_histories(time(9 * DAY)).unwrap();
    assert_eq!(file.rows("dropped_container_times"), 1);
    let undrop = |at| by("undrop", at, || store.undrop_schema(T.0, T.1));
    assert_eq!(undrop(6 * DAY + 1).unwrap_err().code, "090025");
    undrop(6 * DAY).unwrap();
    // The time goes with it, as the next one can have its id.
    assert_eq!(file.rows("dropped_container_times"), 0);
    assert!(store.table(T.0, T.1, T.2).unwrap().is_some());
}

#[test]
fn a_running_server_keeps_its_open_transactions() {
    let file = File::new("two");
    let first = file.open();
    filled(&first);
    within(1, 30, || add(&first, T, "a"));
    let second = file.open();
    second.begin_histories(time(30)).unwrap();
    let (_, seen) = past(&second, T);
    // Not its own, and not committed.
    assert_eq!(seen.changes[0].transaction, None);
    assert_eq!(seen.changes[0].committed, None);
    // The other one has a transaction with this number too.
    within(1, 31, || add(&second, T, "b"));
    let end = TransactionEnd::RolledBack { kept: &[] };
    second.settle_changes(1, &*clock(32), end).unwrap();
    first
        .settle_changes(1, &*clock(33), TransactionEnd::Committed)
        .unwrap();
    let (_, history) = past(&second, T);
    assert_eq!(history.changes.len(), 1);
    assert_eq!(history.changes[0].committed.unwrap().time, time(33));
}
