//! Temporary tables: a session's own metadata store.
//!
//! What a table needs from the catalog (its definition, partitions, load
//! history, keys and grants) is what [`MemoryStore`] does for the tables of a
//! service without a data directory. A session has one for its temporary
//! tables, with the schemas that they are in. [`crate::txn::Recording`] asks
//! for the store of a table by its name: this one when it has the table, the
//! shared one otherwise.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, atomic::AtomicU64, atomic::Ordering};

use snowmock_catalog::constraint::Renamed;
use snowmock_catalog::{
    CreateMode, Created, MemoryStore, MetadataStore, ObjectKey, PartitionMeta, Table, TableKind,
    already_exists, does_not_exist,
    grant::{self, Grant, Securable},
};
use snowmock_core::{SfError, SfResult};
use snowmock_storage::stage::StageStore;

/// A table's database, schema and name.
type Name<'n> = (&'n str, &'n str, &'n str);

fn poisoned() -> SfError {
    SfError::internal("temporary tables poisoned")
}

/// The stores of all sessions, by a number: the engine asks for the values of
/// an `AUTOINCREMENT` column on threads that know no session.
#[derive(Debug, Default)]
pub(crate) struct Sessions {
    next: AtomicU64,
    stores: Mutex<BTreeMap<u64, Arc<MemoryStore>>>,
}

impl Sessions {
    /// The store of the session with the number `id`.
    pub(crate) fn store(&self, id: &str) -> SfResult<Option<Arc<MemoryStore>>> {
        let stores = self.stores.lock().map_err(|_| poisoned())?;
        Ok(id.parse().ok().and_then(|id: u64| stores.get(&id).cloned()))
    }
}

/// The temporary tables of a session.
#[derive(Debug)]
pub(crate) struct Tables {
    id: u64,
    sessions: Arc<Sessions>,
    store: Arc<MemoryStore>,
    /// Where the stages of tables that are gone have their files.
    left: Mutex<Vec<String>>,
}

impl Drop for Tables {
    fn drop(&mut self) {
        if let Ok(mut stores) = self.sessions.stores.lock() {
            stores.remove(&self.id);
        }
    }
}

fn named(table: &Table) -> Name<'_> {
    (&table.database, &table.schema, &table.name)
}

/// The name of the table that `key` is, if it is one.
fn name_of(key: &ObjectKey) -> Option<Name<'_>> {
    let parent = key.database.as_deref().zip(key.schema.as_deref());
    parent
        .filter(|_| key.kind == grant::TABLE)
        .map(|(database, schema)| (database, schema, key.name.as_str()))
}

impl Tables {
    pub(crate) fn new(sessions: &Arc<Sessions>) -> Self {
        let id = sessions.next.fetch_add(1, Ordering::Relaxed);
        let store = Arc::new(MemoryStore::new());
        if let Ok(mut stores) = sessions.stores.lock() {
            stores.insert(id, Arc::clone(&store));
        }
        Self {
            id,
            sessions: Arc::clone(sessions),
            store,
            left: Mutex::default(),
        }
    }

    /// Drops the tables whose schema is gone, or another one by now.
    fn forget(&self, inner: &dyn MetadataStore) -> SfResult<()> {
        for own in self.store.schemas(None)? {
            let now = inner.schema(&own.database, &own.name)?;
            if now.is_none_or(|now| now.created_on != own.created_on) {
                for table in self.store.tables(Some(&own.database), Some(&own.name))? {
                    self.leave(&table)?;
                }
                self.store.drop_schema(&own.database, &own.name)?;
            }
        }
        Ok(())
    }

    /// Remembers the files in the stage of a table that goes.
    fn leave(&self, table: &Table) -> SfResult<()> {
        let root = crate::stage_exec::table_root(named(table), table.created_on);
        self.left.lock().map_err(|_| poisoned())?.push(root);
        Ok(())
    }

    /// The store of the temporary table `name`, if there is one.
    pub(crate) fn of(
        &self,
        inner: &dyn MetadataStore,
        (database, schema, name): Name<'_>,
    ) -> SfResult<Option<&dyn MetadataStore>> {
        // Nearly always.
        if self.store.table(database, schema, name)?.is_none() {
            return Ok(None);
        }
        self.forget(inner)?;
        let found = self.store.table(database, schema, name)?;
        Ok(found.map(|_| self.store.as_ref() as &dyn MetadataStore))
    }

    /// The store of what `key` is, if that is a temporary table.
    pub(crate) fn of_key(
        &self,
        inner: &dyn MetadataStore,
        key: &ObjectKey,
    ) -> SfResult<Option<&dyn MetadataStore>> {
        name_of(key).map_or(Ok(None), |name| self.of(inner, name))
    }

    /// The store of what a grant is on, if that is a temporary table.
    pub(crate) fn of_grant(
        &self,
        inner: &dyn MetadataStore,
        on: &Securable,
    ) -> SfResult<Option<&dyn MetadataStore>> {
        match on {
            Securable::Object(key) => self.of_key(inner, key),
            _ => Ok(None),
        }
    }

    /// What the engine calls the session of the temporary table `name`.
    /// The statement has looked it up.
    pub(crate) fn session(&self, (d, s, t): Name<'_>) -> SfResult<Option<String>> {
        let found = self.store.table(d, s, t)?;
        Ok(found.map(|_| self.id.to_string()))
    }

    /// Puts the schema of a table here too.
    fn add_schema(&self, inner: &dyn MetadataStore, database: &str, name: &str) -> SfResult<()> {
        self.forget(inner)?;
        let found = inner
            .database(database)?
            .ok_or_else(|| does_not_exist("Database", database))?;
        let schema = inner
            .schema(database, name)?
            .ok_or_else(|| does_not_exist("Schema", &format!("{database}.{name}")))?;
        self.store.create_database(found, CreateMode::IfNotExists)?;
        self.store.create_schema(schema, CreateMode::IfNotExists)?;
        Ok(())
    }

    /// Creates `table` here if it is temporary, or gives it back.
    pub(crate) fn create(
        &self,
        inner: &dyn MetadataStore,
        table: Table,
        mode: CreateMode,
    ) -> SfResult<Result<Created, Table>> {
        if table.kind != TableKind::Temporary {
            return Ok(Err(table));
        }
        let (database, schema, name) = named(&table);
        self.add_schema(inner, database, schema)?;
        let key = grant::table_key(database, schema, name);
        let old = self.store.table(database, schema, name)?;
        let at = table.created_on;
        let created = self.store.create_table(table, mode)?;
        if created == Created::AlreadyExisted {
            return Ok(Ok(created));
        }
        if let Some(old) = old {
            self.leave(&old)?;
        }
        self.store.grant(super::future_grants(inner, &key, at)?)?;
        Ok(Ok(created))
    }

    /// Replaces the temporary table `old`, possibly under a new name, or gives
    /// the new definition back when there is none. It can't get the name of a
    /// permanent table, while such a one can get the name of a temporary one
    /// (recorded 2026-12-26).
    pub(crate) fn update(
        &self,
        inner: &dyn MetadataStore,
        old: Name<'_>,
        table: Table,
    ) -> SfResult<Option<Table>> {
        if self.of(inner, old)?.is_none() {
            return Ok(Some(table));
        }
        let (database, schema, name) = named(&table);
        if named(&table) != old {
            if inner.table(database, schema, name)?.is_some() {
                return Err(already_exists(name));
            }
            self.add_schema(inner, database, schema)?;
        }
        self.store.update_table(old, table)?;
        Ok(None)
    }

    /// Drops the temporary table `name`; false if there is none.
    pub(crate) fn drop(&self, inner: &dyn MetadataStore, name: Name<'_>) -> SfResult<bool> {
        if self.of(inner, name)?.is_none() {
            return Ok(false);
        }
        if let Some(table) = self.store.table(name.0, name.1, name.2)? {
            self.leave(&table)?;
        }
        self.store.drop_table(name.0, name.1, name.2)
    }

    /// The temporary tables beside the permanent ones (`found`), instead of
    /// those that they hide.
    pub(crate) fn among(
        &self,
        inner: &dyn MetadataStore,
        (database, schema): (Option<&str>, Option<&str>),
        mut found: Vec<Table>,
    ) -> SfResult<Vec<Table>> {
        self.forget(inner)?;
        for table in self.store.tables(database, schema)? {
            match found.binary_search_by(|t| named(t).cmp(&named(&table))) {
                Ok(at) => found[at] = table,
                Err(at) => found.insert(at, table),
            }
        }
        Ok(found)
    }

    /// The permanent tables of `database` that temporary ones hide, with
    /// their partitions.
    pub(crate) fn hidden(
        &self,
        inner: &dyn MetadataStore,
        database: &str,
    ) -> SfResult<Vec<(Table, Vec<PartitionMeta>)>> {
        self.forget(inner)?;
        let mut hidden = Vec::new();
        for own in self.store.tables(Some(database), None)? {
            if let Some(table) = inner.table(database, &own.schema, &own.name)? {
                let partitions = inner.partitions(named(&table))?;
                hidden.push((table, partitions));
            }
        }
        Ok(hidden)
    }

    /// The grants on the temporary tables beside the others (`grants`),
    /// instead of those on permanent tables that they hide.
    pub(crate) fn with_grants(
        &self,
        inner: &dyn MetadataStore,
        mut grants: Vec<Grant>,
    ) -> SfResult<Vec<Grant>> {
        self.forget(inner)?;
        for table in self.store.tables(None, None)? {
            let key = grant::table_key(&table.database, &table.schema, &table.name);
            grants.retain(|g| !super::is_on(g, &key));
        }
        grants.append(&mut self.store.grants()?);
        Ok(grants)
    }

    /// Has the foreign keys here follow a renamed table or key. Returns
    /// whether it is a temporary one: those of permanent tables mean the
    /// permanent table of its name.
    pub(crate) fn follow_renamed(
        &self,
        inner: &dyn MetadataStore,
        renamed: &Renamed,
    ) -> SfResult<bool> {
        let [database, schema, name] = &renamed.new;
        let here = self.of(inner, (database, schema, name))?.is_some();
        // Only a permanent table can get the name of one on the other side.
        let own =
            here && (renamed.new == renamed.old || inner.table(database, schema, name)?.is_none());
        self.store.follow_renamed(renamed)?;
        Ok(own)
    }

    /// A sequence has another name.
    pub(crate) fn replace_defaults(&self, old: &str, new: &str) -> SfResult<()> {
        self.store.replace_defaults(old, new)
    }

    /// Everything the role `from` owns gets the owner `to`.
    pub(crate) fn reassign(&self, from: &str, to: &str) -> SfResult<()> {
        self.store.reassign(from, to)
    }

    /// The role or user `key` is gone, or has the name `new` now.
    pub(crate) fn follow(&self, key: &ObjectKey, new: Option<&ObjectKey>) -> SfResult<()> {
        self.store.follow_grantee(key, new)
    }

    /// Removes the files in the stages of the tables: the session ends.
    pub(crate) fn end(&self, stages: &StageStore) -> SfResult<()> {
        for table in self.store.tables(None, None)? {
            self.leave(&table)?;
            self.store
                .drop_table(&table.database, &table.schema, &table.name)?;
        }
        let left = std::mem::take(&mut *self.left.lock().map_err(|_| poisoned())?);
        left.iter()
            .map(|root| super::remove_files(stages, root))
            .fold(Ok(()), Result::and)
    }
}
