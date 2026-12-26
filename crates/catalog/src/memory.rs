//! In-memory metadata store, for tests and runs without a data directory.

use std::collections::BTreeMap;
use std::sync::Mutex;

use snowmock_core::{SfError, SfResult, Timestamp};

use crate::constraint::{Renamed, follow};
use crate::grant::{self, Grant, NewOwner, Revoke};
use crate::load::LoadedFile;
use crate::model::{
    CreateMode, Created, Database, Schema, Table, already_exists, does_not_exist, not_to_restore,
};
use crate::object::{CatalogObject, ObjectKey};
use crate::partition::PartitionMeta;
use crate::store::{DroppedVersion, MetadataStore};

#[derive(Debug, Default)]
struct SchemaEntry {
    info: Option<Schema>,
    tables: BTreeMap<String, Table>,
    /// Partitions per table name; dropped together with the table or schema.
    partitions: BTreeMap<String, Vec<PartitionMeta>>,
    /// Load history per table name; goes where the table's partitions go.
    loads: BTreeMap<String, Vec<LoadedFile>>,
    /// The tables that `UNDROP` can restore, in the order they were dropped.
    dropped: Vec<DroppedTable>,
}

#[derive(Debug)]
struct DroppedTable {
    table: Table,
    partitions: Vec<PartitionMeta>,
    loads: Vec<LoadedFile>,
    grants: Vec<Grant>,
    at: Timestamp,
}

impl SchemaEntry {
    /// Takes the table `name` out, and keeps it for `UNDROP` with `grants`
    /// unless its retention time is 0.
    fn set_aside(&mut self, name: &str, grants: Vec<Grant>, at: Timestamp) -> bool {
        let partitions = self.partitions.remove(name).unwrap_or_default();
        let loads = self.loads.remove(name).unwrap_or_default();
        let Some(table) = self.tables.remove(name) else {
            return false;
        };
        if table.settings.retention_days != Some(0) {
            self.dropped.push(DroppedTable {
                table,
                partitions,
                loads,
                grants,
                at,
            });
        }
        true
    }
}

fn dropped_tables(
    dbs: &mut BTreeMap<String, DatabaseEntry>,
) -> impl Iterator<Item = &mut DroppedTable> {
    dbs.values_mut()
        .flat_map(|db| db.schemas.values_mut())
        .flat_map(|s| &mut s.dropped)
}

#[derive(Debug)]
struct DatabaseEntry {
    info: Database,
    schemas: BTreeMap<String, SchemaEntry>,
}

/// A generic object and, once dropped, when.
#[derive(Debug, Clone)]
struct ObjectEntry {
    object: CatalogObject,
    dropped_on: Option<Timestamp>,
    /// The grants on it when it was dropped, for `UNDROP`.
    grants: Vec<Grant>,
}

/// A [`MetadataStore`] that keeps everything in memory.
///
/// Lock order: `dbs` before `objects` before `grants`.
#[derive(Debug, Default)]
pub struct MemoryStore {
    dbs: Mutex<BTreeMap<String, DatabaseEntry>>,
    objects: Mutex<Vec<ObjectEntry>>,
    grants: Mutex<Vec<Grant>>,
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> SfResult<std::sync::MutexGuard<'_, BTreeMap<String, DatabaseEntry>>> {
        self.dbs
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    /// The role or user `key`, which this store doesn't have, is gone or has
    /// the name `new` now: grants to it go or follow.
    ///
    /// # Errors
    /// Only on internal failures.
    pub fn follow_grantee(&self, key: &ObjectKey, new: Option<&ObjectKey>) -> SfResult<()> {
        let mut dbs = self.lock()?;
        grantee_changed(dropped_tables(&mut dbs).map(|d| &mut d.grants), key, new);
        let mut grants = self.lock_grants()?;
        match new {
            Some(new) => grant::renamed(&mut grants, key, new),
            None => grant::dropped(&mut grants, key),
        }
        Ok(())
    }

    fn lock_objects(&self) -> SfResult<std::sync::MutexGuard<'_, Vec<ObjectEntry>>> {
        self.objects
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    fn lock_grants(&self) -> SfResult<std::sync::MutexGuard<'_, Vec<Grant>>> {
        self.grants
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    /// Removes every object (live or dropped) inside a database, or one schema
    /// of it, and the grants on it and on what was in it.
    fn purge_objects(&self, database: &str, schema: Option<&str>) -> SfResult<()> {
        grant::dropped_container(&mut *self.lock_grants()?, database, schema);
        self.lock_objects()?.retain(|e| {
            let k = &e.object.key;
            !(k.database.as_deref() == Some(database)
                && schema.is_none_or(|s| k.schema.as_deref() == Some(s)))
        });
        Ok(())
    }
}

/// Checks that an object's database and schema exist.
fn check_parent(dbs: &BTreeMap<String, DatabaseEntry>, key: &ObjectKey) -> SfResult<()> {
    let Some(db) = key.database.as_deref() else {
        return Ok(());
    };
    let entry = dbs.get(db).ok_or_else(|| does_not_exist("Database", db))?;
    if let Some(schema) = key.schema.as_deref()
        && entry.schemas.get(schema).is_none_or(|s| s.info.is_none())
    {
        return Err(does_not_exist("Schema", &format!("{db}.{schema}")));
    }
    Ok(())
}

/// The owner of an object of any kind, to read or change.
fn owner_of<'a>(
    dbs: &'a mut BTreeMap<String, DatabaseEntry>,
    objects: &'a mut [ObjectEntry],
    key: &ObjectKey,
) -> Option<&'a mut String> {
    let database = key.database.as_deref().unwrap_or_default();
    match key.kind.as_str() {
        grant::DATABASE => dbs.get_mut(&key.name).map(|d| &mut d.info.owner),
        grant::SCHEMA => dbs
            .get_mut(database)
            .and_then(|d| d.schemas.get_mut(&key.name))
            .and_then(|s| s.info.as_mut())
            .map(|s| &mut s.owner),
        grant::TABLE => dbs
            .get_mut(database)
            .and_then(|d| d.schemas.get_mut(key.schema.as_deref()?))
            .and_then(|s| s.tables.get_mut(&key.name))
            .map(|t| &mut t.owner),
        _ => live(objects, key).map(|e| &mut e.object.owner),
    }
}

/// Everything `from` owns goes to `to`, dropped objects included.
fn reassign_all(
    dbs: &mut BTreeMap<String, DatabaseEntry>,
    objects: &mut [ObjectEntry],
    from: &str,
    to: &str,
) {
    let give = |owner: &mut String| {
        if owner == from {
            *owner = to.to_string();
        }
    };
    for d in dbs.values_mut() {
        give(&mut d.info.owner);
        for s in d.schemas.values_mut() {
            if let Some(info) = &mut s.info {
                give(&mut info.owner);
            }
            s.tables.values_mut().for_each(|t| give(&mut t.owner));
            s.dropped.iter_mut().for_each(|d| give(&mut d.table.owner));
        }
    }
    for e in objects {
        give(&mut e.object.owner);
    }
}

/// The role or user `key` is gone, or has the name `new` now: it can hold grants on
/// dropped objects.
fn grantee_changed<'a>(
    kept: impl Iterator<Item = &'a mut Vec<Grant>>,
    key: &ObjectKey,
    new: Option<&ObjectKey>,
) {
    if !matches!(key.kind.as_str(), grant::ROLE | grant::USER) {
        return;
    }
    for grants in kept {
        match new {
            Some(new) => grant::renamed(grants, key, new),
            None => grant::dropped(grants, key),
        }
    }
}

fn live<'a>(objects: &'a mut [ObjectEntry], key: &ObjectKey) -> Option<&'a mut ObjectEntry> {
    objects
        .iter_mut()
        .find(|e| e.dropped_on.is_none() && &e.object.key == key)
}

fn decide(exists: bool, mode: CreateMode, name: &str) -> SfResult<Option<Created>> {
    match (exists, mode) {
        (false, _) => Ok(None),
        (true, CreateMode::Fail) => Err(already_exists(name)),
        (true, CreateMode::IfNotExists) => Ok(Some(Created::AlreadyExisted)),
        (true, CreateMode::Replace) => Ok(Some(Created::Replaced)),
    }
}

impl MetadataStore for MemoryStore {
    fn create_database(&self, db: Database, mode: CreateMode) -> SfResult<Created> {
        let mut dbs = self.lock()?;
        let outcome = decide(dbs.contains_key(&db.name), mode, &db.name)?;
        if outcome == Some(Created::AlreadyExisted) {
            return Ok(Created::AlreadyExisted);
        }
        self.purge_objects(&db.name, None)?;
        dbs.insert(
            db.name.clone(),
            DatabaseEntry {
                info: db,
                schemas: BTreeMap::new(),
            },
        );
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_database(&self, name: &str) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let existed = dbs.remove(name).is_some();
        self.purge_objects(name, None)?;
        Ok(existed)
    }

    fn database(&self, name: &str) -> SfResult<Option<Database>> {
        Ok(self.lock()?.get(name).map(|e| e.info.clone()))
    }

    fn databases(&self) -> SfResult<Vec<Database>> {
        Ok(self.lock()?.values().map(|e| e.info.clone()).collect())
    }

    fn create_schema(&self, schema: Schema, mode: CreateMode) -> SfResult<Created> {
        let mut dbs = self.lock()?;
        let db = dbs
            .get_mut(&schema.database)
            .ok_or_else(|| does_not_exist("Database", &schema.database))?;
        let qualified = format!("{}.{}", schema.database, schema.name);
        let exists = db
            .schemas
            .get(&schema.name)
            .is_some_and(|s| s.info.is_some());
        let outcome = decide(exists, mode, &qualified)?;
        if outcome == Some(Created::AlreadyExisted) {
            return Ok(Created::AlreadyExisted);
        }
        self.purge_objects(&schema.database, Some(&schema.name))?;
        grant::created(
            &mut *self.lock_grants()?,
            &grant::schema_key(&schema.database, &schema.name),
            schema.created_on,
        );
        db.schemas.insert(
            schema.name.clone(),
            SchemaEntry {
                info: Some(schema),
                ..SchemaEntry::default()
            },
        );
        Ok(outcome.unwrap_or(Created::New))
    }

    fn set_comment(&self, database: &str, schema: Option<&str>, comment: &str) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let Some(db) = dbs.get_mut(database) else {
            return Ok(false);
        };
        let own = match schema {
            Some(schema) => {
                let info = db.schemas.get_mut(schema).and_then(|s| s.info.as_mut());
                let Some(info) = info else { return Ok(false) };
                &mut info.comment
            }
            None => &mut db.info.comment,
        };
        *own = Some(comment.to_string());
        Ok(true)
    }

    fn drop_schema(&self, database: &str, name: &str) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let existed = dbs
            .get_mut(database)
            .and_then(|db| db.schemas.remove(name))
            .is_some();
        self.purge_objects(database, Some(name))?;
        Ok(existed)
    }

    fn schema(&self, database: &str, name: &str) -> SfResult<Option<Schema>> {
        Ok(self
            .lock()?
            .get(database)
            .and_then(|db| db.schemas.get(name))
            .and_then(|s| s.info.clone()))
    }

    fn schemas(&self, database: Option<&str>) -> SfResult<Vec<Schema>> {
        let dbs = self.lock()?;
        Ok(dbs
            .iter()
            .filter(|(name, _)| database.is_none_or(|d| d == name.as_str()))
            .flat_map(|(_, db)| db.schemas.values().filter_map(|s| s.info.clone()))
            .collect())
    }

    fn create_table(&self, mut table: Table, mode: CreateMode) -> SfResult<Created> {
        table.assign_column_ids();
        let mut dbs = self.lock()?;
        let qualified = format!("{}.{}", table.database, table.schema);
        let schema = dbs
            .get_mut(&table.database)
            .and_then(|db| db.schemas.get_mut(&table.schema))
            .ok_or_else(|| does_not_exist("Schema", &qualified))?;
        let outcome = decide(schema.tables.contains_key(&table.name), mode, &table.name)?;
        if outcome == Some(Created::AlreadyExisted) {
            return Ok(Created::AlreadyExisted);
        }
        // A replaced table starts empty, and without the grants on the old one.
        let key = grant::table_key(&table.database, &table.schema, &table.name);
        let mut grants = self.lock_grants()?;
        if outcome == Some(Created::Replaced) {
            let kept = grant::set_aside(&mut grants, &key);
            schema.set_aside(&table.name, kept, table.created_on);
        }
        grant::created(&mut grants, &key, table.created_on);
        drop(grants);
        schema.partitions.remove(&table.name);
        schema.loads.remove(&table.name);
        schema.tables.insert(table.name.clone(), table);
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_table(
        &self,
        database: &str,
        schema: &str,
        name: &str,
        at: Timestamp,
    ) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let kept = grant::set_aside(
            &mut *self.lock_grants()?,
            &grant::table_key(database, schema, name),
        );
        Ok(dbs
            .get_mut(database)
            .and_then(|db| db.schemas.get_mut(schema))
            .is_some_and(|s| s.set_aside(name, kept, at)))
    }

    fn dropped_on(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Timestamp>> {
        Ok(self
            .lock()?
            .get(database)
            .and_then(|db| db.schemas.get(schema))
            .and_then(|s| s.dropped.iter().rfind(|d| d.table.name == name))
            .map(|d| d.at))
    }

    fn amend_dropped(
        &self,
        (database, schema, name): (&str, &str, &str),
        created_on: Timestamp,
        amend: &mut dyn FnMut(&mut DroppedVersion),
    ) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let named = |d: &DroppedTable| {
            d.table.database == database && d.table.schema == schema && d.table.name == name
        };
        let mut made: Vec<&mut DroppedTable> = dropped_tables(&mut dbs)
            .filter(|d| d.table.created_on == created_on)
            .collect();
        let at = made
            .iter()
            .rposition(|d| named(d))
            .or(made.len().checked_sub(1));
        let Some(dropped) = at.map(|at| made.swap_remove(at)) else {
            return Ok(false);
        };
        let mut version = DroppedVersion {
            table: dropped.table.clone(),
            partitions: std::mem::take(&mut dropped.partitions),
            loads: std::mem::take(&mut dropped.loads),
        };
        amend(&mut version);
        dropped.table = version.table;
        dropped.partitions = version.partitions;
        dropped.loads = version.loads;
        Ok(true)
    }

    fn undrop_table(&self, database: &str, schema: &str, name: &str) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let entry = dbs
            .get_mut(database)
            .and_then(|db| db.schemas.get_mut(schema))
            .ok_or_else(|| does_not_exist("Schema", &format!("{database}.{schema}")))?;
        if entry.tables.contains_key(name) {
            return Err(already_exists(name));
        }
        let at = entry
            .dropped
            .iter()
            .rposition(|d| d.table.name == name)
            .ok_or_else(|| not_to_restore(name))?;
        let dropped = entry.dropped.remove(at);
        grant::restored(
            &mut *self.lock_grants()?,
            &grant::table_key(database, schema, name),
            dropped.grants,
        );
        entry
            .partitions
            .insert(name.to_string(), dropped.partitions);
        entry.loads.insert(name.to_string(), dropped.loads);
        entry.tables.insert(name.to_string(), dropped.table);
        Ok(())
    }

    fn table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
        Ok(self
            .lock()?
            .get(database)
            .and_then(|db| db.schemas.get(schema))
            .and_then(|s| s.tables.get(name))
            .cloned())
    }

    fn tables(&self, database: Option<&str>, schema: Option<&str>) -> SfResult<Vec<Table>> {
        let dbs = self.lock()?;
        Ok(dbs
            .iter()
            .filter(|(name, _)| database.is_none_or(|d| d == name.as_str()))
            .flat_map(|(_, db)| {
                db.schemas
                    .iter()
                    .filter(|(name, _)| schema.is_none_or(|s| s == name.as_str()))
                    .flat_map(|(_, s)| s.tables.values().cloned())
            })
            .collect())
    }

    fn replace_defaults(&self, old: &str, new: &str) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let replace = |table: &mut Table| {
            for column in &mut table.columns {
                if column.default.as_deref() == Some(old) {
                    column.default = Some(new.to_string());
                }
            }
        };
        dbs.values_mut()
            .flat_map(|db| db.schemas.values_mut())
            .flat_map(|s| s.tables.values_mut())
            .for_each(replace);
        dropped_tables(&mut dbs).for_each(|d| replace(&mut d.table));
        Ok(())
    }

    fn follow_renamed(&self, renamed: &Renamed) -> SfResult<()> {
        let mut dbs = self.lock()?;
        for table in dbs
            .values_mut()
            .flat_map(|db| db.schemas.values_mut())
            .flat_map(|s| s.tables.values_mut())
        {
            follow(&mut table.constraints, renamed);
        }
        Ok(())
    }

    fn touch_table(&self, table: (&str, &str, &str), at: Timestamp) -> SfResult<()> {
        let (db, sc, name) = table;
        if let Some(changed) = self
            .lock()?
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .and_then(|s| s.tables.get_mut(name))
            .and_then(|t| t.changed.as_mut())
        {
            changed.altered_on = changed.altered_on.max(at);
        }
        Ok(())
    }

    fn update_table(&self, old: (&str, &str, &str), mut table: Table) -> SfResult<()> {
        table.assign_column_ids();
        let mut dbs = self.lock()?;
        let (db, sc, name) = old;
        let exists = dbs
            .get(db)
            .and_then(|d| d.schemas.get(sc))
            .is_some_and(|s| s.tables.contains_key(name));
        if !exists {
            return Err(does_not_exist("Table", name));
        }
        let renamed = (
            table.database.as_str(),
            table.schema.as_str(),
            table.name.as_str(),
        ) != old;
        if renamed {
            let target = dbs
                .get(&table.database)
                .and_then(|d| d.schemas.get(&table.schema))
                .ok_or_else(|| {
                    does_not_exist("Schema", &format!("{}.{}", table.database, table.schema))
                })?;
            if target.tables.contains_key(&table.name) {
                return Err(already_exists(&table.name));
            }
        }
        if renamed {
            grant::renamed(
                &mut *self.lock_grants()?,
                &grant::table_key(db, sc, name),
                &grant::table_key(&table.database, &table.schema, &table.name),
            );
        }
        let mut parts = Vec::new();
        let mut loads = Vec::new();
        if let Some(s) = dbs.get_mut(db).and_then(|d| d.schemas.get_mut(sc)) {
            let old = s.tables.remove(name).and_then(|old| old.changed);
            if let (Some(old), Some(new)) = (old, table.changed.as_mut()) {
                new.altered_on = new.altered_on.max(old.altered_on);
            }
            parts = s.partitions.remove(name).unwrap_or_default();
            loads = s.loads.remove(name).unwrap_or_default();
        }
        if let Some(s) = dbs
            .get_mut(&table.database)
            .and_then(|d| d.schemas.get_mut(&table.schema))
        {
            // Partitions follow the table when it is renamed or moved.
            if !parts.is_empty() {
                s.partitions.insert(table.name.clone(), parts);
            }
            if !loads.is_empty() {
                s.loads.insert(table.name.clone(), loads);
            }
            s.tables.insert(table.name.clone(), table);
        }
        Ok(())
    }

    fn create_object(&self, object: CatalogObject, mode: CreateMode) -> SfResult<Created> {
        let mut dbs = self.lock()?;
        check_parent(&dbs, &object.key)?;
        let mut objects = self.lock_objects()?;
        let now = object.created_on;
        let existing = live(&mut objects, &object.key);
        let outcome = decide(existing.is_some(), mode, &object.key.qualified())?;
        match (outcome, existing) {
            (Some(Created::AlreadyExisted), _) => return Ok(Created::AlreadyExisted),
            (Some(Created::Replaced), Some(old)) => {
                old.dropped_on = Some(now);
                old.grants = grant::set_aside(&mut *self.lock_grants()?, &object.key);
                grantee_changed(
                    objects
                        .iter_mut()
                        .map(|e| &mut e.grants)
                        .chain(dropped_tables(&mut dbs).map(|d| &mut d.grants)),
                    &object.key,
                    None,
                );
            }
            _ => {}
        }
        grant::created(&mut *self.lock_grants()?, &object.key, now);
        objects.push(ObjectEntry {
            object,
            dropped_on: None,
            grants: Vec::new(),
        });
        Ok(outcome.unwrap_or(Created::New))
    }

    fn object(&self, key: &ObjectKey) -> SfResult<Option<CatalogObject>> {
        Ok(live(&mut self.lock_objects()?, key).map(|e| e.object.clone()))
    }

    fn objects(
        &self,
        kind: &str,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<CatalogObject>> {
        let mut found: Vec<CatalogObject> = self
            .lock_objects()?
            .iter()
            .filter(|e| {
                let k = &e.object.key;
                e.dropped_on.is_none()
                    && k.kind == kind
                    && database.is_none_or(|d| k.database.as_deref() == Some(d))
                    && schema.is_none_or(|s| k.schema.as_deref() == Some(s))
            })
            .map(|e| e.object.clone())
            .collect();
        found.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(found)
    }

    fn drop_object(&self, key: &ObjectKey, at: Timestamp) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let mut objects = self.lock_objects()?;
        let Some(entry) = live(&mut objects, key) else {
            return Ok(false);
        };
        entry.dropped_on = Some(at);
        entry.grants = grant::set_aside(&mut *self.lock_grants()?, key);
        grantee_changed(
            objects
                .iter_mut()
                .map(|e| &mut e.grants)
                .chain(dropped_tables(&mut dbs).map(|d| &mut d.grants)),
            key,
            None,
        );
        Ok(true)
    }

    fn undrop_object(&self, key: &ObjectKey) -> SfResult<()> {
        let mut objects = self.lock_objects()?;
        if live(&mut objects, key).is_some() {
            return Err(already_exists(&key.qualified()));
        }
        let latest = objects
            .iter_mut()
            .filter(|e| &e.object.key == key && e.dropped_on.is_some())
            .max_by_key(|e| e.dropped_on)
            .ok_or_else(|| does_not_exist("Object", &key.qualified()))?;
        latest.dropped_on = None;
        let kept = std::mem::take(&mut latest.grants);
        grant::restored(&mut *self.lock_grants()?, key, kept);
        Ok(())
    }

    fn update_object(&self, old: &ObjectKey, object: CatalogObject) -> SfResult<()> {
        let mut dbs = self.lock()?;
        check_parent(&dbs, &object.key)?;
        let mut objects = self.lock_objects()?;
        if live(&mut objects, old).is_none() {
            return Err(does_not_exist("Object", &old.qualified()));
        }
        if &object.key != old && live(&mut objects, &object.key).is_some() {
            return Err(already_exists(&object.key.qualified()));
        }
        if &object.key != old {
            grant::renamed(&mut *self.lock_grants()?, old, &object.key);
            grantee_changed(
                objects
                    .iter_mut()
                    .map(|e| &mut e.grants)
                    .chain(dropped_tables(&mut dbs).map(|d| &mut d.grants)),
                old,
                Some(&object.key),
            );
        }
        if let Some(entry) = live(&mut objects, old) {
            entry.object = object;
        }
        Ok(())
    }

    fn add_partitions(&self, table: (&str, &str, &str), parts: Vec<PartitionMeta>) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        schema
            .partitions
            .entry(name.to_string())
            .or_default()
            .extend(parts);
        Ok(())
    }

    fn replace_partitions(
        &self,
        table: (&str, &str, &str),
        expected: Option<&[String]>,
        parts: Vec<PartitionMeta>,
    ) -> SfResult<bool> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        let current = schema.partitions.entry(name.to_string()).or_default();
        if expected.is_some_and(|paths| !current.iter().map(|p| &p.path).eq(paths)) {
            return Ok(false);
        }
        *current = parts;
        Ok(true)
    }

    fn partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>> {
        let (db, sc, name) = table;
        Ok(self
            .lock()?
            .get(db)
            .and_then(|d| d.schemas.get(sc))
            .and_then(|s| s.partitions.get(name))
            .cloned()
            .unwrap_or_default())
    }

    fn record_loads(&self, table: (&str, &str, &str), files: Vec<LoadedFile>) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        schema
            .loads
            .entry(name.to_string())
            .or_default()
            .extend(files);
        Ok(())
    }

    fn clear_loads(&self, table: (&str, &str, &str)) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        schema.loads.remove(name);
        Ok(())
    }

    fn loads(&self, table: (&str, &str, &str)) -> SfResult<Vec<LoadedFile>> {
        let (db, sc, name) = table;
        Ok(self
            .lock()?
            .get(db)
            .and_then(|d| d.schemas.get(sc))
            .and_then(|s| s.loads.get(name))
            .cloned()
            .unwrap_or_default())
    }

    fn set_grants_on(&self, key: &ObjectKey, grants: Vec<Grant>) -> SfResult<()> {
        grant::set_on(&mut *self.lock_grants()?, key, grants);
        Ok(())
    }

    fn grant(&self, grants: Vec<Grant>) -> SfResult<()> {
        grant::add_all(&mut *self.lock_grants()?, grants);
        Ok(())
    }

    fn revoke(&self, revokes: &[Revoke]) -> SfResult<Vec<usize>> {
        Ok(grant::remove_all(&mut *self.lock_grants()?, revokes))
    }

    fn transfer(&self, transfers: &[NewOwner]) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut objects = self.lock_objects()?;
        for t in transfers {
            if owner_of(&mut dbs, &mut objects, &t.key).is_none() {
                return Err(does_not_exist("Object", &t.key.qualified()));
            }
        }
        let mut grants = self.lock_grants()?;
        for t in transfers {
            if let Some(owner) = owner_of(&mut dbs, &mut objects, &t.key) {
                let old = std::mem::replace(owner, t.owner.clone());
                grant::transferred(&mut grants, t, &old);
            }
        }
        Ok(())
    }

    fn reassign(&self, from: &str, to: &str) -> SfResult<()> {
        reassign_all(&mut *self.lock()?, &mut self.lock_objects()?, from, to);
        Ok(())
    }

    fn grants(&self) -> SfResult<Vec<Grant>> {
        Ok(self.lock_grants()?.clone())
    }
}
