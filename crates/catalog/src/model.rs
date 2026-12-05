//! Catalog objects: databases, schemas and tables (metadata only).
//!
//! Names are stored in canonical form (see `snowmock_core::Ident`): unquoted
//! names upper-cased, quoted names exact.

use snowmock_core::{SfError, SfType, Timestamp};

/// A database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Database {
    /// Canonical name.
    pub name: String,
    /// Creation time.
    pub created_on: Timestamp,
    /// Owning role.
    pub owner: String,
    /// Comment, if any.
    pub comment: Option<String>,
    /// `CREATE TRANSIENT DATABASE`: no Fail-safe.
    pub transient: bool,
}

/// A schema inside a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schema {
    /// Database the schema belongs to.
    pub database: String,
    /// Canonical name.
    pub name: String,
    /// Creation time.
    pub created_on: Timestamp,
    /// Owning role.
    pub owner: String,
    /// Comment, if any.
    pub comment: Option<String>,
    /// `CREATE TRANSIENT SCHEMA`.
    pub transient: bool,
}

/// The kind of a table, as shown in `SHOW TABLES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableKind {
    /// A permanent table.
    Permanent,
    /// `CREATE TRANSIENT TABLE`.
    Transient,
    /// `CREATE TEMPORARY TABLE` (session-scoped; scoping arrives later).
    Temporary,
}

impl TableKind {
    /// The `kind` column value in `SHOW TABLES`.
    #[must_use]
    pub fn as_show_kind(self) -> &'static str {
        match self {
            Self::Permanent => "TABLE",
            Self::Transient => "TRANSIENT",
            Self::Temporary => "TEMPORARY",
        }
    }

    fn from_show_kind(s: &str) -> Option<Self> {
        Some(match s {
            "TABLE" => Self::Permanent,
            "TRANSIENT" => Self::Transient,
            "TEMPORARY" => Self::Temporary,
            _ => return None,
        })
    }
}

/// One column of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    /// Canonical name.
    pub name: String,
    /// Data type.
    pub ty: SfType,
    /// Whether NULL is allowed.
    pub nullable: bool,
    /// The DEFAULT expression as SQL text, if any.
    pub default: Option<String>,
    /// Whether the column is (part of) the primary key.
    pub primary_key: bool,
    /// Whether the column has a UNIQUE constraint.
    pub unique: bool,
    /// Comment, if any.
    pub comment: Option<String>,
}

impl ColumnDef {
    /// A nullable column with no constraints.
    pub fn new(name: impl Into<String>, ty: SfType) -> Self {
        Self {
            name: name.into(),
            ty,
            nullable: true,
            default: None,
            primary_key: false,
            unique: false,
            comment: None,
        }
    }
}

/// A table (metadata only until the storage layer arrives in M2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// Database the table belongs to.
    pub database: String,
    /// Schema the table belongs to.
    pub schema: String,
    /// Canonical name.
    pub name: String,
    /// Permanent, transient or temporary.
    pub kind: TableKind,
    /// Creation time.
    pub created_on: Timestamp,
    /// Owning role.
    pub owner: String,
    /// Comment, if any.
    pub comment: Option<String>,
    /// Columns in order.
    pub columns: Vec<ColumnDef>,
}

/// What to do when an object being created already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateMode {
    /// Plain `CREATE`: fail.
    Fail,
    /// `CREATE ... IF NOT EXISTS`: keep the existing object.
    IfNotExists,
    /// `CREATE OR REPLACE`: drop the existing object (and its contents) first.
    Replace,
}

/// The result of a create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    /// The object did not exist and was created.
    New,
    /// The object existed and was left alone (`IF NOT EXISTS`).
    AlreadyExisted,
    /// The object existed and was replaced (`OR REPLACE`).
    Replaced,
}

/// `SQL compilation error: Object 'X' already exists.` (002002 / 42710).
#[must_use]
pub fn already_exists(name: &str) -> SfError {
    SfError::new(
        "002002",
        "42710",
        format!("SQL compilation error:\nObject '{name}' already exists."),
    )
}

/// `SQL compilation error: <Kind> 'X' does not exist or not authorized.` (002003 / 02000).
#[must_use]
pub fn does_not_exist(kind: &str, name: &str) -> SfError {
    SfError::new(
        "002003",
        "02000",
        format!("SQL compilation error:\n{kind} '{name}' does not exist or not authorized."),
    )
}

pub(crate) fn parse_kind(s: &str) -> Result<TableKind, SfError> {
    TableKind::from_show_kind(s)
        .ok_or_else(|| SfError::internal(format!("unknown table kind {s} in metadata store")))
}
