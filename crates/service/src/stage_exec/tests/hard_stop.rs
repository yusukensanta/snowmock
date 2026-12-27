//! A server that stops between two commits of one statement (#1070). The stop
//! is a load history that can't be written: whatever the statement committed
//! apart from it stays behind.

use std::sync::Arc;

use snowmock_catalog::SqliteStore;

use super::Fixture;

/// A fixture over SQLite, with `a.csv` of two rows on the stage.
fn staged() -> (Fixture, Arc<SqliteStore>) {
    let store = Arc::new(SqliteStore::in_memory().unwrap());
    let f = Fixture::over(store.clone());
    f.put("PUT file:///a.csv @s", "a.csv", "1,a\n2,b\n");
    (f, store)
}

const COPY: &str = "COPY INTO t FROM @s";
const NOTHING: [[&str; 1]; 1] = [["Copy executed with 0 files processed."]];

/// Runs `sql` with the history refusing every change.
fn cut(f: &Fixture, store: &SqliteStore, sql: &str) {
    store.refuse_history_changes(true).unwrap();
    f.error(sql);
    store.refuse_history_changes(false).unwrap();
}

#[test]
fn a_copy_that_is_cut_has_loaded_nothing() {
    let (f, store) = staged();
    cut(&f, &store, COPY);
    assert_eq!(f.texts("select count(*) from t"), [["0"]]);
    assert_eq!(f.texts(COPY)[0][1], "LOADED");
    assert_eq!(f.texts(COPY), NOTHING);
    assert_eq!(f.texts("select count(*) from t"), [["2"]]);
}

#[test]
fn an_overwrite_or_truncate_that_is_cut_keeps_rows_and_history() {
    let (f, store) = staged();
    f.run(COPY);
    for sql in [
        "INSERT OVERWRITE INTO t SELECT 9, 'z'",
        "INSERT OVERWRITE ALL INTO t VALUES (9, 'z') SELECT 1",
        "TRUNCATE TABLE t",
    ] {
        cut(&f, &store, sql);
        assert_eq!(f.texts("select count(*) from t"), [["2"]], "{sql}");
        assert_eq!(f.texts(COPY), NOTHING, "{sql}");
    }
}

#[test]
fn a_rollback_that_is_cut_keeps_rows_and_history() {
    let (f, store) = staged();
    f.run("BEGIN");
    f.run(COPY);
    cut(&f, &store, "ROLLBACK");
    assert_eq!(f.texts("select count(*) from t"), [["2"]]);
    assert_eq!(f.texts(COPY), NOTHING);
}
