//! The metadata store interface.
//!
//! Snowflake keeps all object metadata in a transactional key-value store in its
//! cloud services layer (FoundationDB). snowmock hides its store behind this
//! trait: [`crate::MemoryStore`] for tests and in-memory runs,
//! [`crate::SqliteStore`] when a data directory is set.
//!
//! Every implementation must pass the same conformance tests (`tests` module of
//! this crate), so the two never drift apart.

use snowmock_core::SfResult;

use crate::model::{CreateMode, Created, Database, Schema, Table};

/// Storage for catalog objects. Names passed in are canonical.
pub trait MetadataStore: Send + Sync + std::fmt::Debug {
    /// Creates a database. Errors with 002002 if it exists and `mode` is [`CreateMode::Fail`].
    fn create_database(&self, db: Database, mode: CreateMode) -> SfResult<Created>;
    /// Drops a database and everything in it. Returns whether it existed.
    fn drop_database(&self, name: &str) -> SfResult<bool>;
    /// Looks up a database.
    fn database(&self, name: &str) -> SfResult<Option<Database>>;
    /// All databases, ordered by name.
    fn databases(&self) -> SfResult<Vec<Database>>;

    /// Creates a schema. Errors with 002003 if the database does not exist.
    fn create_schema(&self, schema: Schema, mode: CreateMode) -> SfResult<Created>;
    /// Drops a schema and its tables. Returns whether it existed.
    fn drop_schema(&self, database: &str, name: &str) -> SfResult<bool>;
    /// Looks up a schema.
    fn schema(&self, database: &str, name: &str) -> SfResult<Option<Schema>>;
    /// Schemas of one database, or of all databases, ordered by database then name.
    fn schemas(&self, database: Option<&str>) -> SfResult<Vec<Schema>>;

    /// Creates a table. Errors with 002003 if the schema does not exist.
    fn create_table(&self, table: Table, mode: CreateMode) -> SfResult<Created>;
    /// Drops a table. Returns whether it existed.
    fn drop_table(&self, database: &str, schema: &str, name: &str) -> SfResult<bool>;
    /// Looks up a table.
    fn table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>>;
    /// Tables in a database and/or schema (or all), ordered by database, schema, name.
    fn tables(&self, database: Option<&str>, schema: Option<&str>) -> SfResult<Vec<Table>>;
    /// Replaces an existing table's definition (for `ALTER TABLE`), possibly under a new name.
    /// Errors with 002003 if the old table is missing and 002002 if the new name is taken.
    fn update_table(&self, old_name: (&str, &str, &str), table: Table) -> SfResult<()>;
}
