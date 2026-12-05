//! In-memory metadata store, for tests and runs without a data directory.

use std::collections::BTreeMap;
use std::sync::Mutex;

use snowmock_core::{SfError, SfResult};

use crate::model::{CreateMode, Created, Database, Schema, Table, already_exists, does_not_exist};
use crate::store::MetadataStore;

#[derive(Debug, Default)]
struct SchemaEntry {
    info: Option<Schema>,
    tables: BTreeMap<String, Table>,
}

#[derive(Debug)]
struct DatabaseEntry {
    info: Database,
    schemas: BTreeMap<String, SchemaEntry>,
}

/// A [`MetadataStore`] that keeps everything in memory.
#[derive(Debug, Default)]
pub struct MemoryStore {
    dbs: Mutex<BTreeMap<String, DatabaseEntry>>,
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
        Ok(self.lock()?.remove(name).is_some())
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
        db.schemas.insert(
            schema.name.clone(),
            SchemaEntry {
                info: Some(schema),
                tables: BTreeMap::new(),
            },
        );
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_schema(&self, database: &str, name: &str) -> SfResult<bool> {
        Ok(self
            .lock()?
            .get_mut(database)
            .and_then(|db| db.schemas.remove(name))
            .is_some())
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

    fn create_table(&self, table: Table, mode: CreateMode) -> SfResult<Created> {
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
        schema.tables.insert(table.name.clone(), table);
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_table(&self, database: &str, schema: &str, name: &str) -> SfResult<bool> {
        Ok(self
            .lock()?
            .get_mut(database)
            .and_then(|db| db.schemas.get_mut(schema))
            .and_then(|s| s.tables.remove(name))
            .is_some())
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

    fn update_table(&self, old: (&str, &str, &str), table: Table) -> SfResult<()> {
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
        if let Some(s) = dbs.get_mut(db).and_then(|d| d.schemas.get_mut(sc)) {
            s.tables.remove(name);
        }
        if let Some(s) = dbs
            .get_mut(&table.database)
            .and_then(|d| d.schemas.get_mut(&table.schema))
        {
            s.tables.insert(table.name.clone(), table);
        }
        Ok(())
    }
}
