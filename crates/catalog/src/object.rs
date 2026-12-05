//! Generic catalog objects: every object type that is not a database, schema
//! or table (see [`crate::object_types`]).

use std::collections::BTreeMap;

use snowmock_core::Timestamp;

/// What identifies an object. Names are canonical.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObjectKey {
    /// Storage type, e.g. `WAREHOUSE` or `INTEGRATION` (see `ObjectType::storage_name`).
    pub kind: String,
    /// Database, for database- and schema-level objects.
    pub database: Option<String>,
    /// Schema, for schema-level objects.
    pub schema: Option<String>,
    /// Object name.
    pub name: String,
    /// Argument types for functions and procedures, e.g. `(NUMBER, VARCHAR)`;
    /// empty for other types.
    pub signature: String,
}

impl ObjectKey {
    /// The qualified name as Snowflake prints it in messages.
    #[must_use]
    pub fn qualified(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        parts.extend(self.database.as_deref());
        parts.extend(self.schema.as_deref());
        parts.push(&self.name);
        format!("{}{}", parts.join("."), self.signature)
    }
}

/// A stored object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogObject {
    /// Identity.
    pub key: ObjectKey,
    /// The type it was created as when that differs from `key.kind`, e.g.
    /// `STORAGE INTEGRATION` stored as `INTEGRATION`.
    pub subtype: Option<String>,
    /// Creation time.
    pub created_on: Timestamp,
    /// Owning role.
    pub owner: String,
    /// Comment, if any.
    pub comment: Option<String>,
    /// `KEY = value` properties from CREATE and `ALTER ... SET`, keys upper-case,
    /// values as written (string literals unquoted).
    pub properties: BTreeMap<String, String>,
    /// Anything after the properties that snowmock keeps but does not interpret
    /// (a view's query, a procedure's body), as written.
    pub definition: Option<String>,
}
