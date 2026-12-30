//! Temporary tables (`tables.rs`), views, stages and file formats: what a
//! session makes with `CREATE TEMPORARY` is its own, hides a permanent object
//! of the same name (a view also hides a table), and goes when the session ends.
//!
//! They are not in the metadata store. [`Temporary`] is part of the session,
//! and [`crate::txn::Recording`], the store that the session's statements
//! use, asks it first. How they behave beside permanent objects is recorded
//! (`docs/internals/stages.md`, `views-and-ctas.md`).

mod tables;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use snowmock_catalog::grant::{self, Grant, Securable};
use snowmock_catalog::{
    CatalogObject, CreateMode, Created, MetadataStore, ObjectKey, already_exists, does_not_exist,
};
use snowmock_core::{SfError, SfResult, Timestamp};
use snowmock_storage::stage::StageStore;

pub(crate) use self::tables::{Sessions, Tables};

/// The types whose temporary objects belong to a session.
const KINDS: &[&str] = &["STAGE", "FILE FORMAT", "VIEW"];

#[derive(Debug)]
struct Entry {
    object: CatalogObject,
    /// The grants on it.
    grants: Vec<Grant>,
    /// When its schema was created: a new one of the same name is another.
    schema_on: Option<Timestamp>,
    /// When it was dropped; `UNDROP` finds it again.
    dropped_on: Option<Timestamp>,
    /// Whether its schema is gone, and it with it. Only its files are left.
    gone: bool,
}

/// The temporary objects of a session.
#[derive(Debug)]
pub(crate) struct Temporary {
    entries: Mutex<Vec<Entry>>,
    pub(crate) tables: Tables,
}

/// Whether a modifier of `CREATE` makes the object temporary. `VOLATILE` does
/// for a view (recorded); for a routine it says something else.
pub(crate) fn makes_temporary(kind: &str, word: &str) -> bool {
    word == "TEMPORARY" || word == "TEMP" || (kind == "VIEW" && word == "VOLATILE")
}

/// Whether an object of this type and these properties was created temporary.
pub(crate) fn is_temporary(kind: &str, properties: &BTreeMap<String, String>) -> bool {
    let words = properties.get("MODIFIERS");
    let mut words = words.into_iter().flat_map(|words| words.split(' '));
    words.any(|word| makes_temporary(kind, word))
}

/// When the schema of `key` was created.
fn schema_on(inner: &dyn MetadataStore, key: &ObjectKey) -> SfResult<Option<Timestamp>> {
    let (Some(database), Some(schema)) = (&key.database, &key.schema) else {
        return Ok(None);
    };
    Ok(inner.schema(database, schema)?.map(|s| s.created_on))
}

/// The grants that a new object gets from the future grants of its schema.
fn future_grants(
    inner: &dyn MetadataStore,
    key: &ObjectKey,
    at: Timestamp,
) -> SfResult<Vec<Grant>> {
    let mut grants = inner.grants()?;
    // Not those on a permanent object of its name.
    grants.retain(|g| !is_on(g, key));
    // A temporary table keeps its creator as the owner (not recorded).
    grants
        .retain(|g| !(g.privilege == grant::OWNERSHIP && matches!(g.on, Securable::Future { .. })));
    grant::created(&mut grants, key, at);
    grants.retain(|g| is_on(g, key));
    Ok(grants)
}

/// Removes the files of a stage, as many as can be; the first error.
fn remove_files(stages: &StageStore, root: &str) -> SfResult<()> {
    let files = stages.list(root)?;
    let removed = files.iter().map(|file| stages.remove(&file.key));
    removed.fold(Ok(()), Result::and)
}

fn is_on(grant: &Grant, key: &ObjectKey) -> bool {
    matches!(&grant.on, Securable::Object(on) if on == key)
}

/// The object `key` that isn't dropped.
fn live<'e>(entries: &'e mut [Entry], key: &ObjectKey) -> Option<&'e mut Entry> {
    entries
        .iter_mut()
        .find(|e| &e.object.key == key && e.dropped_on.is_none() && !e.gone)
}

impl Temporary {
    pub(crate) fn new(sessions: &Arc<Sessions>) -> Self {
        Self {
            entries: Mutex::default(),
            tables: Tables::new(sessions),
        }
    }

    fn locked(&self) -> SfResult<MutexGuard<'_, Vec<Entry>>> {
        self.entries
            .lock()
            .map_err(|_| SfError::internal("temporary objects poisoned"))
    }

    /// The objects, after noting which of them went with their schemas.
    fn entries(&self, inner: &dyn MetadataStore) -> SfResult<MutexGuard<'_, Vec<Entry>>> {
        let mut entries = self.locked()?;
        for entry in entries.iter_mut().filter(|e| !e.gone) {
            let now = schema_on(inner, &entry.object.key)?;
            entry.gone = now.is_none() || now != entry.schema_on;
        }
        Ok(entries)
    }

    /// The temporary object `key`.
    pub(crate) fn object(
        &self,
        inner: &dyn MetadataStore,
        key: &ObjectKey,
    ) -> SfResult<Option<CatalogObject>> {
        Ok(live(&mut self.entries(inner)?, key).map(|e| e.object.clone()))
    }

    /// Whether there is a temporary view of this name, which hides a table of
    /// the name.
    pub(crate) fn has_view(
        &self,
        inner: &dyn MetadataStore,
        (database, schema, name): (&str, &str, &str),
    ) -> SfResult<bool> {
        let named = |e: &Entry| {
            let key = &e.object.key;
            e.dropped_on.is_none()
                && !e.gone
                && key.kind == "VIEW"
                && key.name == name
                && key.database.as_deref() == Some(database)
                && key.schema.as_deref() == Some(schema)
        };
        // Every look for a table asks: the schemas are read only when needed.
        if !self.locked()?.iter().any(named) {
            return Ok(false);
        }
        Ok(self.entries(inner)?.iter().any(named))
    }

    /// The permanent objects of a type in `database` that temporary ones hide.
    pub(crate) fn hidden(
        &self,
        inner: &dyn MetadataStore,
        kind: &str,
        database: &str,
    ) -> SfResult<Vec<CatalogObject>> {
        let keys: Vec<ObjectKey> = self
            .entries(inner)?
            .iter()
            .filter(|e| e.dropped_on.is_none() && !e.gone)
            .map(|e| &e.object.key)
            .filter(|key| key.kind == kind && key.database.as_deref() == Some(database))
            .cloned()
            .collect();
        let mut hidden = Vec::new();
        for key in keys {
            hidden.extend(inner.object(&key)?);
        }
        Ok(hidden)
    }

    /// Puts the temporary objects of a type among the permanent ones
    /// (`found`), instead of those that they hide.
    pub(crate) fn among(
        &self,
        inner: &dyn MetadataStore,
        (kind, database, schema): (&str, Option<&str>, Option<&str>),
        mut found: Vec<CatalogObject>,
    ) -> SfResult<Vec<CatalogObject>> {
        for entry in self.entries(inner)?.iter() {
            let key = &entry.object.key;
            if entry.dropped_on.is_none()
                && !entry.gone
                && key.kind == kind
                && database.is_none_or(|d| key.database.as_deref() == Some(d))
                && schema.is_none_or(|s| key.schema.as_deref() == Some(s))
            {
                match found.binary_search_by(|object| object.key.cmp(key)) {
                    Ok(at) => found[at] = entry.object.clone(),
                    Err(at) => found.insert(at, entry.object.clone()),
                }
            }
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
        let kind = &*object.key.kind;
        if !KINDS.contains(&kind) || !is_temporary(kind, &object.properties) {
            return Ok(Err(object));
        }
        let key = &object.key;
        let schema_on = schema_on(inner, key)?;
        if let Some(database) = &key.database
            && inner.database(database)?.is_none()
        {
            return Err(does_not_exist("Database", database));
        }
        if schema_on.is_none() {
            let parts = key.database.iter().chain(&key.schema);
            let name: Vec<&str> = parts.map(String::as_str).collect();
            return Err(does_not_exist("Schema", &name.join(".")));
        }
        let grants = future_grants(inner, key, object.created_on)?;
        let mut entries = self.entries(inner)?;
        let mut created = Created::New;
        if let Some(old) = live(&mut entries, key) {
            match mode {
                CreateMode::Fail => return Err(already_exists(&key.qualified())),
                CreateMode::IfNotExists => return Ok(Ok(Created::AlreadyExisted)),
                CreateMode::Replace => created = Created::Replaced,
            }
            old.dropped_on = Some(object.created_on);
        }
        entries.push(Entry {
            object,
            grants,
            schema_on,
            dropped_on: None,
            gone: false,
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
        let mut entries = self.entries(inner)?;
        let Some(entry) = live(&mut entries, key) else {
            return Ok(false);
        };
        // Its grants stay with it, for UNDROP.
        entry.dropped_on = Some(at);
        Ok(true)
    }

    /// Restores the temporary object of this name that was dropped last;
    /// false if there is none. It comes before a permanent one that was
    /// dropped later (recorded).
    pub(crate) fn undrop(&self, inner: &dyn MetadataStore, key: &ObjectKey) -> SfResult<bool> {
        let mut entries = self.entries(inner)?;
        let dropped = entries
            .iter_mut()
            .filter(|e| &e.object.key == key && e.dropped_on.is_some() && !e.gone)
            .max_by_key(|e| e.dropped_on);
        Ok(dropped.map(|entry| entry.dropped_on = None).is_some())
    }

    /// Replaces the temporary object `old`, possibly under a new name; false
    /// if there is none. The name of a permanent object is taken, while a
    /// permanent one can get the name of a temporary one; and a temporary
    /// stage or file format stays in its schema, where a view moves
    /// (recorded).
    pub(crate) fn update(
        &self,
        inner: &dyn MetadataStore,
        old: &ObjectKey,
        object: &CatalogObject,
    ) -> SfResult<bool> {
        let mut entries = self.entries(inner)?;
        if live(&mut entries, old).is_none() {
            return Ok(false);
        }
        let key = &object.key;
        if key != old && (live(&mut entries, key).is_some() || inner.object(key)?.is_some()) {
            return Err(already_exists(&key.qualified()));
        }
        let moved = (&key.database, &key.schema) != (&old.database, &old.schema);
        let new_schema_on = schema_on(inner, key)?;
        if moved && key.kind == "VIEW" && new_schema_on.is_none() {
            let parts = key.database.iter().chain(&key.schema);
            let name: Vec<&str> = parts.map(String::as_str).collect();
            return Err(does_not_exist("Schema", &name.join(".")));
        }
        if moved && key.kind != "VIEW" {
            let kind = if key.kind == "STAGE" {
                "Stage"
            } else {
                "File format"
            };
            return Err(does_not_exist(kind, &key.qualified()));
        }
        if let Some(entry) = live(&mut entries, old) {
            if key != old {
                grant::renamed(&mut entry.grants, old, key);
            }
            entry.object = object.clone();
            entry.schema_on = new_schema_on;
        }
        Ok(true)
    }

    /// Whether `on` is a temporary object.
    pub(crate) fn has(&self, inner: &dyn MetadataStore, on: &Securable) -> SfResult<bool> {
        match on {
            Securable::Object(key) => Ok(self.object(inner, key)?.is_some()),
            _ => Ok(false),
        }
    }

    /// Changes the grants on the temporary object `key` by `change`, which
    /// also gets its owner.
    pub(crate) fn change_grants<T>(
        &self,
        inner: &dyn MetadataStore,
        key: &ObjectKey,
        change: impl FnOnce(&mut Vec<Grant>, &mut String) -> T,
    ) -> SfResult<Option<T>> {
        let mut entries = self.entries(inner)?;
        let entry = live(&mut entries, key);
        Ok(entry.map(|e| change(&mut e.grants, &mut e.object.owner)))
    }

    /// The grants on the temporary objects beside the others (`grants`),
    /// instead of those on permanent objects that they hide.
    pub(crate) fn with_grants(
        &self,
        inner: &dyn MetadataStore,
        mut grants: Vec<Grant>,
    ) -> SfResult<Vec<Grant>> {
        grants = self.tables.with_grants(inner, grants)?;
        let entries = self.entries(inner)?;
        let live = entries.iter().filter(|e| e.dropped_on.is_none() && !e.gone);
        for entry in live {
            grants.retain(|g| !is_on(g, &entry.object.key));
            grants.extend_from_slice(&entry.grants);
        }
        Ok(grants)
    }

    /// The permanent object `key` is gone, or has the name `new` now: a role,
    /// a database role or a user can hold grants on the temporary objects.
    pub(crate) fn follow(&self, key: &ObjectKey, new: Option<&ObjectKey>) -> SfResult<()> {
        if !grant::is_grantee_kind(&key.kind) {
            return Ok(());
        }
        self.tables.follow(key, new)?;
        for entry in self.locked()?.iter_mut() {
            match new {
                Some(new) => grant::renamed(&mut entry.grants, key, new),
                None => grant::dropped(&mut entry.grants, key),
            }
        }
        Ok(())
    }

    /// Everything the role `from` owns gets the owner `to`.
    pub(crate) fn reassign(&self, from: &str, to: &str) -> SfResult<()> {
        self.tables.reassign(from, to)?;
        for entry in self.locked()?.iter_mut() {
            if entry.object.owner == from {
                entry.object.owner = to.to_string();
            }
        }
        Ok(())
    }

    /// Forgets them all and removes the files of the stages: the session ends.
    ///
    /// # Errors
    /// The first one, after trying to remove every file.
    pub(crate) fn end(&self, stages: &StageStore) -> SfResult<()> {
        let entries = std::mem::take(&mut *self.locked()?);
        let mut done = Ok(());
        for entry in entries.iter().filter(|e| e.object.key.kind == "STAGE") {
            let root = crate::stage_exec::named_root(&entry.object.key, entry.object.created_on);
            done = done.and(remove_files(stages, &root));
        }
        done.and(self.tables.end(stages))
    }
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
        assert_eq!(f.texts("list @s").len(), 0);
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
        assert_eq!(f.texts("list @tq").len(), 0);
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
        assert_eq!(f.stage_files("named"), 1);

        // Another session neither sees them nor loses its own.
        let other = f.other_session();
        assert_eq!(code(&other, "list @ts"), "002003");
        other.then("create temporary stage ts");
        assert_eq!(other.texts("list @ts").len(), 0);
        assert_eq!(names(&other, "show file formats"), Vec::<String>::new());

        f.close();
        assert_eq!(f.stage_files("named"), 0);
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
        f.then("create temporary stage sc.other");
        f.then("alter stage sc.other rename to sc.ts");
        assert_eq!(names(&f, "show stages in schema sc"), ["TS"]);
        // It stays in its schema (recorded).
        assert_eq!(code(&f, "alter stage sc.ts rename to public.ts"), "002003");
    }

    /// Recorded 2026-12-26.
    #[test]
    fn undrop_restores_the_temporary_one_first() {
        let f = Fixture::new();
        f.then("create temporary stage u");
        f.put("PUT file:///x @u", "t.csv", "1\n");
        f.then("drop stage u");
        f.then("create stage u");
        f.then("drop stage u");
        f.then("undrop stage u");
        assert_eq!(f.texts("list @u").len(), 1);
    }

    #[test]
    fn grants_on_a_temporary_object_are_not_on_the_permanent_one() {
        let f = Fixture::new();
        f.run("create role r");
        f.run("grant read on stage s to role r");
        let before = f.texts("show grants on stage s");
        f.then("create temporary stage s");
        f.then("create temporary file format ff type = csv");
        assert_eq!(f.texts("show grants on stage s").len(), 1);
        f.run("grant read on stage s to role r");
        f.run("grant write on stage s to role r");
        assert_eq!(f.texts("show grants on stage s").len(), 3);
        f.run("revoke write on stage s from role r");
        f.then("alter stage s rename to s9");
        assert_eq!(f.texts("show grants on stage s9").len(), 2);
        f.then("alter stage s9 rename to u");
        f.run("revoke read on stage u from role r");
        f.run("grant ownership on stage u to role r");
        f.run("grant ownership on all file formats in schema db.public to role r");
        assert_eq!(f.texts("show grants on stage s"), before);
        assert_eq!(f.texts("show grants on stage u").len(), 1);
    }

    #[test]
    fn grants_and_owners_follow_roles() {
        let f = Fixture::new();
        f.run("create role r");
        f.then("create temporary stage ts");
        f.run("grant read on stage ts to role r");
        f.run("grant ownership on stage ts to role r copy current grants");
        f.run("alter role r rename to r2");
        let grants = f.texts("show grants on stage ts");
        assert!(
            grants.iter().all(|row| row.contains(&"R2".to_string())),
            "{grants:?}"
        );
        assert_eq!(grants.len(), 2);
        f.run("drop role r2");
        let grants = f.texts("show grants on stage ts");
        assert_eq!(grants.len(), 1);
        assert!(!grants[0].contains(&"R2".to_string()), "{grants:?}");
        // They come back with a replaced stage.
        f.run("create role r");
        f.run("grant read on stage ts to role r");
        f.then("create or replace temporary stage ts");
        f.then("alter stage ts rename to ts2");
        assert_eq!(f.texts("show grants on stage ts2").len(), 1);
        f.then("undrop stage ts");
        assert_eq!(f.texts("show grants on stage ts").len(), 2);
        f.then("drop stage ts");
        f.then("undrop stage ts");
        assert_eq!(f.texts("show grants on stage ts").len(), 2);
        // Nor does a permanent one lose them.
        f.run("create stage lasting");
        f.run("grant read on stage lasting to role r");
        f.run("create temporary stage lasting");
        f.run("drop stage lasting");
        assert_eq!(f.texts("show grants on stage lasting").len(), 2);
    }

    #[test]
    fn a_variable_is_set_from_what_the_session_sees() {
        let f = Fixture::new();
        f.then("create temporary stage ts");
        let count = "(select count(*) from information_schema.stages)";
        f.run(&format!("set n = {count}"));
        assert_eq!(f.texts("select $n"), [["2"]]);
    }
}
