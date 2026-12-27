//! Which views still give the columns they were made with, so that a statement
//! doesn't plan each view it reads a second time to find out (`check_columns`
//! in `data_exec.rs`).
//!
//! The answer depends only on what [`shape`] writes down: the view, the views it
//! reads and the columns of the tables. So one set for the process is right for
//! every service in it.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::{LazyLock, Mutex};

use snowmock_catalog::{CatalogObject, MetadataStore};

use crate::views::{self, Full};

static SEEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// Emptied when it has this many.
const MOST: usize = 4096;

/// How deep views are followed.
const DEEPEST: usize = 64;

pub(crate) fn contains(key: &str) -> bool {
    SEEN.lock().is_ok_and(|seen| seen.contains(key))
}

pub(crate) fn insert(key: String) {
    if let Ok(mut seen) = SEEN.lock() {
        if seen.len() >= MOST {
            seen.clear();
        }
        seen.insert(key);
    }
}

/// All that decides the columns that the query of `view` gives, or `None` when
/// that can't be told from definitions: it reads something that is neither a
/// table nor a view, a table function or a `PIVOT`.
pub(crate) fn shape(
    store: &dyn MetadataStore,
    view: &CatalogObject,
    name: &Full,
) -> Option<String> {
    let mut out = String::new();
    // Each view once: views that share what they read would else be walked
    // again for every way to it.
    let mut written = HashSet::new();
    write(store, view, name, &mut written, 0, &mut out)?;
    Some(out)
}

fn write(
    store: &dyn MetadataStore,
    view: &CatalogObject,
    name: &Full,
    written: &mut HashSet<Full>,
    depth: usize,
    out: &mut String,
) -> Option<()> {
    let definition = view.definition.as_deref()?;
    let query = snowmock_sql::view_definition(definition).ok()?.query;
    if depth > DEEPEST || !query.reads_only_relations() {
        return None;
    }
    written.insert(name.clone());
    let _ = writeln!(out, "view {name:?} {definition:?}");
    for read in query.tables() {
        let full = views::within([&name[0], &name[1]], &read);
        let [database, schema, table] = &full;
        match store.table(database, schema, table).ok()? {
            Some(table) => {
                let columns: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
                let _ = writeln!(out, "table {full:?} {columns:?}");
            }
            None if written.contains(&full) => {
                let _ = writeln!(out, "again {full:?}");
            }
            None => {
                let inner = views::object(store, &full).ok()??;
                write(store, &inner, &full, written, depth + 1, out)?;
            }
        }
    }
    Some(())
}
