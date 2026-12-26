//! Temporary stages and file formats: what a session makes with
//! `CREATE TEMPORARY STAGE` is its own, hides a permanent object of the same
//! name, and goes when the session ends.
//!
//! They are not in the metadata store. [`Temporary`] is part of the session,
//! and [`crate::txn::Recording`], the store that the session's statements
//! use, asks it first. How they behave beside permanent objects is recorded
//! (2026-12-25, `docs/internals/stages.md`).

use std::sync::{Mutex, MutexGuard};

use snowmock_catalog::{
    CatalogObject, CreateMode, Created, MetadataStore, ObjectKey, already_exists, does_not_exist,
};
use snowmock_core::{SfError, SfResult, Timestamp};
use snowmock_storage::stage::StageStore;

/// The types whose temporary objects belong to a session.
const KINDS: &[&str] = &["STAGE", "FILE FORMAT"];

#[derive(Debug)]
struct Entry {
    object: CatalogObject,
    /// When it was dropped; `UNDROP` finds it again.
    dropped_on: Option<Timestamp>,
}

/// The temporary objects of a session.
#[derive(Debug, Default)]
pub(crate) struct Temporary {
    entries: Mutex<Vec<Entry>>,
}

/// Whether `object` was created with `TEMPORARY`.
fn is_temporary(object: &CatalogObject) -> bool {
    let words = object.properties.get("MODIFIERS");
    let mut words = words.into_iter().flat_map(|words| words.split(' '));
    KINDS.contains(&&*object.key.kind) && words.any(|w| w == "TEMPORARY" || w == "TEMP")
}

/// Whether the schema that `object` was made in is still there: a new one of
/// its name is another schema.
fn has_schema(inner: &dyn MetadataStore, object: &CatalogObject) -> SfResult<bool> {
    let (Some(database), Some(schema)) = (&object.key.database, &object.key.schema) else {
        return Ok(true);
    };
    let schema = inner.schema(database, schema)?;
    Ok(schema.is_some_and(|s| s.created_on <= object.created_on))
}

impl Temporary {
    fn entries(&self) -> SfResult<MutexGuard<'_, Vec<Entry>>> {
        self.entries
            .lock()
            .map_err(|_| SfError::internal("temporary objects poisoned"))
    }

    /// The temporary object `key`.
    pub(crate) fn object(
        &self,
        inner: &dyn MetadataStore,
        key: &ObjectKey,
    ) -> SfResult<Option<CatalogObject>> {
        let mut entries = self.entries()?;
        let Some(object) = live(&mut entries, key).map(|e| e.object.clone()) else {
            return Ok(None);
        };
        Ok(has_schema(inner, &object)?.then_some(object))
    }

    /// Puts the temporary objects of a type among the permanent ones
    /// (`found`), instead of those that they hide.
    pub(crate) fn among(
        &self,
        inner: &dyn MetadataStore,
        (kind, database, schema): (&str, Option<&str>, Option<&str>),
        mut found: Vec<CatalogObject>,
    ) -> SfResult<Vec<CatalogObject>> {
        let mut own = Vec::new();
        for entry in self.entries()?.iter() {
            let key = &entry.object.key;
            if entry.dropped_on.is_none()
                && key.kind == kind
                && database.is_none_or(|d| key.database.as_deref() == Some(d))
                && schema.is_none_or(|s| key.schema.as_deref() == Some(s))
                && has_schema(inner, &entry.object)?
            {
                own.push(entry.object.clone());
            }
        }
        if !own.is_empty() {
            found.retain(|object| !own.iter().any(|o| o.key == object.key));
            found.append(&mut own);
            found.sort_by(|a, b| a.key.cmp(&b.key));
        }
        Ok(found)
    }

    /// Creates `object` here if it is temporary, or gives it back.
    pub(crate) fn create(
        &self,
        inner: &dyn MetadataStore,
        object: CatalogObject,
        mode: CreateMode,
    ) -> SfResult<Result<Created, CatalogObject>> {
        if !is_temporary(&object) {
            return Ok(Err(object));
        }
        if !has_schema(inner, &object)? {
            let (database, schema) = (&object.key.database, &object.key.schema);
            let parts = database.iter().chain(schema);
            let name: Vec<&str> = parts.map(String::as_str).collect();
            return Err(does_not_exist("Schema", &name.join(".")));
        }
        let there = self.object(inner, &object.key)?.is_some();
        let created = match (there, mode) {
            (true, CreateMode::Fail) => return Err(already_exists(&object.key.qualified())),
            (true, CreateMode::IfNotExists) => return Ok(Ok(Created::AlreadyExisted)),
            (true, CreateMode::Replace) => Created::Replaced,
            (false, _) => Created::New,
        };
        let mut entries = self.entries()?;
        if let Some(old) = live(&mut entries, &object.key) {
            old.dropped_on = Some(object.created_on);
        }
        entries.push(Entry {
            object,
            dropped_on: None,
        });
        Ok(Ok(created))
    }

    /// Drops the temporary object `key`; false if there is none.
    pub(crate) fn drop(
        &self,
        inner: &dyn MetadataStore,
        key: &ObjectKey,
        at: Timestamp,
    ) -> SfResult<bool> {
        if self.object(inner, key)?.is_none() {
            return Ok(false);
        }
        let mut entries = self.entries()?;
        Ok(live(&mut entries, key)
            .map(|e| e.dropped_on = Some(at))
            .is_some())
    }

    /// Restores the temporary object of this name that was dropped last;
    /// false if there is none.
    pub(crate) fn undrop(&self, inner: &dyn MetadataStore, key: &ObjectKey) -> SfResult<bool> {
        let mut entries = self.entries()?;
        let dropped = entries
            .iter_mut()
            .filter(|e| &e.object.key == key && e.dropped_on.is_some())
            .max_by_key(|e| e.dropped_on);
        match dropped {
            Some(entry) if has_schema(inner, &entry.object)? => {
                entry.dropped_on = None;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Replaces the temporary object `old`, possibly under a new name; false
    /// if there is none. The name of a permanent object is taken (recorded),
    /// while a permanent one can get the name of a temporary one.
    pub(crate) fn update(
        &self,
        inner: &dyn MetadataStore,
        old: &ObjectKey,
        object: &CatalogObject,
    ) -> SfResult<bool> {
        if self.object(inner, old)?.is_none() {
            return Ok(false);
        }
        let key = &object.key;
        if key != old && (self.object(inner, key)?.is_some() || inner.object(key)?.is_some()) {
            return Err(already_exists(&key.qualified()));
        }
        if !has_schema(inner, object)? {
            // Another schema than its own, which has to exist.
            let (database, schema) = (key.database.as_deref(), key.schema.as_deref());
            let (database, schema) = (database.unwrap_or_default(), schema.unwrap_or_default());
            if inner.schema(database, schema)?.is_none() {
                return Err(does_not_exist("Schema", &format!("{database}.{schema}")));
            }
        }
        let mut entries = self.entries()?;
        if let Some(entry) = live(&mut entries, old) {
            entry.object = object.clone();
        }
        Ok(true)
    }

    /// Forgets them all and removes the files of the stages: the session ends.
    pub(crate) fn end(&self, stages: &StageStore) -> SfResult<()> {
        let entries = std::mem::take(&mut *self.entries()?);
        for entry in entries.iter().filter(|e| e.object.key.kind == "STAGE") {
            let root = crate::stage_exec::named_root(&entry.object.key, entry.object.created_on);
            for file in stages.list(&root)? {
                stages.remove(&file.key)?;
            }
        }
        Ok(())
    }
}

/// The object `key` that isn't dropped.
fn live<'e>(entries: &'e mut [Entry], key: &ObjectKey) -> Option<&'e mut Entry> {
    entries
        .iter_mut()
        .find(|e| &e.object.key == key && e.dropped_on.is_none())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use crate::stage_exec::tests::Fixture;

    fn names(f: &Fixture, sql: &str) -> Vec<String> {
        let rows = f.texts(sql);
        rows.into_iter().map(|mut row| row.remove(1)).collect()
    }

    fn code(f: &Fixture, sql: &str) -> String {
        f.error(sql).code
    }

    /// Recorded 2026-12-25.
    #[test]
    fn a_temporary_stage_hides_a_permanent_one() {
        let f = Fixture::new();
        f.put("PUT file:///x @s", "x.csv", "1,permanent\n");
        f.then("create temporary stage s");
        assert!(f.run("list @s").rows.is_empty());
        f.put("PUT file:///x @s", "y.csv", "2,temporary\n");
        assert_eq!(f.texts("list @s").len(), 1);
        assert_eq!(names(&f, "show stages"), ["S"]);
        // One of each, whichever comes first.
        assert_eq!(code(&f, "create temporary stage s"), "002002");
        f.then("create temp stage t2");
        f.then("create stage if not exists t2");
        assert_eq!(code(&f, "create stage t2"), "002002");
        // DROP takes the temporary one, and then the permanent one.
        f.then("drop stage t2");
        f.then("drop stage t2");
        assert_eq!(code(&f, "drop stage t2"), "002003");
        f.then("drop stage s");
        let rows = f.texts("list @s");
        assert_eq!(rows.len(), 1);
        assert!(rows[0][0].contains("x.csv"), "{rows:?}");
    }

    /// Recorded 2026-12-25.
    #[test]
    fn a_dropped_temporary_stage_comes_back_with_its_files() {
        let f = Fixture::new();
        f.then("create temporary stage tq");
        f.put("PUT file:///x @tq", "x.csv", "1\n");
        f.then("drop stage tq");
        f.then("undrop stage tq");
        assert_eq!(f.texts("list @tq").len(), 1);
        f.then("create or replace temporary stage tq");
        assert!(f.run("list @tq").rows.is_empty());
    }

    /// Recorded 2026-12-25.
    #[test]
    fn a_temporary_stage_is_renamed_beside_permanent_ones() {
        let f = Fixture::new();
        f.then("create temporary stage tq1");
        f.put("PUT file:///x @tq1", "t.csv", "1\n");
        assert_eq!(code(&f, "alter stage tq1 rename to s"), "002002");
        f.then("alter stage tq1 rename to tq2");
        assert_eq!(f.texts("list @tq2").len(), 1);
        // A permanent one can get its name, and is hidden then.
        f.put("PUT file:///x @s", "p.csv", "1\n");
        f.then("alter stage s rename to tq2");
        assert_eq!(names(&f, "show stages"), ["TQ2"]);
        assert!(f.texts("list @tq2")[0][0].contains("t.csv"));
        f.then("drop stage tq2");
        assert!(f.texts("list @tq2")[0][0].contains("p.csv"));
    }

    #[test]
    fn temporary_objects_go_with_the_session() {
        let f = Fixture::new();
        f.then("create temporary stage ts");
        f.put("PUT file:///x @ts", "x.csv", "1|a\n");
        f.then("create temporary file format pipes type = csv field_delimiter = '|'");
        f.run("copy into t from @ts file_format = (format_name = pipes)");
        assert_eq!(f.texts("select id, name from t"), [["1", "a"]]);
        assert_eq!(names(&f, "show file formats"), ["PIPES"]);
        assert!(f.has_files());

        // Another session neither sees them nor loses its own.
        let other = f.other_session();
        assert_eq!(code(&other, "list @ts"), "002003");
        other.then("create temporary stage ts");
        assert!(other.run("list @ts").rows.is_empty());
        assert_eq!(names(&other, "show file formats"), Vec::<String>::new());

        f.close();
        assert!(!f.has_files());
        assert_eq!(names(&other, "show stages"), ["S", "TS"]);
    }

    #[test]
    fn a_temporary_stage_goes_with_its_schema() {
        let f = Fixture::new();
        f.then("create schema sc");
        f.then("create temporary stage sc.ts");
        assert_eq!(code(&f, "create temporary stage nope.ts"), "002003");
        f.then("drop schema sc");
        f.then("create schema sc");
        assert_eq!(code(&f, "list @sc.ts"), "002003");
        f.then("create temporary stage sc.ts");
    }
}
