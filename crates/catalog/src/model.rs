//! Catalog objects: databases, schemas and tables (metadata only).
//!
//! Names are stored in canonical form (see `snowmock_core::Ident`): unquoted
//! names upper-cased, quoted names exact.

use snowmock_core::{SfError, SfResult, SfType, Timestamp};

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
    /// `DATA_RETENTION_TIME_IN_DAYS`, when it was set.
    pub retention_days: Option<u64>,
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
    /// `DATA_RETENTION_TIME_IN_DAYS`, when it was set.
    pub retention_days: Option<u64>,
}

/// The kind of a table, as shown in `SHOW TABLES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableKind {
    /// A permanent table.
    Permanent,
    /// `CREATE TRANSIENT TABLE`.
    Transient,
    /// `CREATE TEMPORARY TABLE` (of a session; the service keeps it apart).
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
#[allow(clippy::struct_excessive_bools)] // one for each thing a column can be
pub struct ColumnDef {
    /// The column's id in its table: never reused there, so partitions written
    /// before a column was dropped and another of the same name added don't
    /// lend it their data. 0 until the catalog assigns one.
    pub id: u32,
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
    /// `AUTOINCREMENT` or `IDENTITY`: the column's own sequence, if it has one.
    pub identity: Option<Identity>,
    /// The type as the statement named it, in upper case (`INT`,
    /// `VARCHAR(20)`), when a statement did.
    pub declared: Option<String>,
    /// Whether `ADD COLUMN` added it to a table that had rows. Such a column
    /// keeps its DEFAULT, which those rows still read.
    pub added_to_rows: bool,
}

/// The sequence of an `AUTOINCREMENT` / `IDENTITY` column. Snowflake keeps
/// one for every such column; here it is part of the column's definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    /// The first value.
    pub start: i64,
    /// The step between two values; never 0.
    pub increment: i64,
    /// `ORDER` (`true`) or `NOORDER`, when the column was declared with one.
    pub order: Option<bool>,
    /// The next value to hand out.
    pub next: i64,
}

impl Identity {
    /// What `DESCRIBE TABLE` shows as the column's default.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "IDENTITY START {} INCREMENT {} {}",
            self.start,
            self.increment,
            if self.order == Some(true) {
                "ORDER"
            } else {
                "NOORDER"
            }
        )
    }
}

impl ColumnDef {
    /// A nullable column with no constraints.
    pub fn new(name: impl Into<String>, ty: SfType) -> Self {
        Self {
            id: 0,
            name: name.into(),
            ty,
            nullable: true,
            default: None,
            primary_key: false,
            unique: false,
            comment: None,
            identity: None,
            declared: None,
            added_to_rows: false,
        }
    }
}

/// When a table was last changed, and by whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    /// The last statement that changed the table or wrote to it. A `DELETE`
    /// that finds no row counts too.
    pub altered_on: Timestamp,
    /// The last statement that changed the table itself.
    pub ddl_on: Timestamp,
    /// The user of that statement.
    pub ddl_by: Option<String>,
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
    /// Its keys (`constraint.rs`).
    pub constraints: Vec<crate::constraint::Constraint>,
    /// The last changes; `None` for a table stored before they were kept.
    pub changed: Option<Changed>,
    /// Settings that are shown and change nothing.
    pub settings: TableSettings,
}

/// The settings of a table that snowmock keeps and shows and does nothing with.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
// Flags that have nothing to do with one another.
#[allow(clippy::struct_excessive_bools)]
pub struct TableSettings {
    /// The clustering key as `SHOW TABLES` has it.
    pub cluster_by: Option<String>,
    /// The statement wrote the `LINEAR` of [`Self::cluster_by`], which is added
    /// to a key without it. `GET_DDL` writes it only then. An older version
    /// kept no answer.
    #[serde(default)]
    pub linear_written: bool,
    /// The columns it reads, which can't be dropped.
    pub cluster_columns: Vec<String>,
    /// `SUSPEND RECLUSTER`.
    pub recluster_suspended: bool,
    /// `DATA_RETENTION_TIME_IN_DAYS`, when it was set.
    pub retention_days: Option<u64>,
    /// `CHANGE_TRACKING`, also turned on by a stream on the table. An older
    /// version kept no answer.
    #[serde(default)]
    pub change_tracking: bool,
    /// `ENABLE_SCHEMA_EVOLUTION`. As for [`Self::change_tracking`].
    #[serde(default)]
    pub schema_evolution: bool,
}

impl Table {
    /// Gives each column without an id the next one after the largest in use,
    /// in column order. A table whose ids were never stored gets `1..=n`.
    pub fn assign_column_ids(&mut self) {
        let mut next = self.columns.iter().map(|c| c.id).max().unwrap_or(0);
        for c in self.columns.iter_mut().filter(|c| c.id == 0) {
            next += 1;
            c.id = next;
        }
    }

    /// Fails for a table with a column whose type this version doesn't know,
    /// which can only be listed, renamed around and dropped.
    ///
    /// # Errors
    /// `SNOWMOCK-0001`.
    pub fn check_types(&self) -> SfResult<()> {
        check_types(&self.columns, || {
            format!("{}.{}.{}", self.database, self.schema, self.name)
        })
    }
}

/// [`Table::check_types`] for the `columns` of the table or view `name`.
pub(crate) fn check_types(columns: &[ColumnDef], name: impl Fn() -> String) -> SfResult<()> {
    let unknown = columns.iter().find_map(|c| match c.ty {
        SfType::Unknown(ty) => Some((ty, &c.name)),
        _ => None,
    });
    unknown.map_or(Ok(()), |(ty, column)| {
        Err(SfError::not_supported(format!(
            "the type {ty} of the column {column} of {}, which another version of snowmock wrote,",
            name()
        )))
    })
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

/// `UNDROP` of a name under which nothing is kept (090025 / 02000).
#[must_use]
pub fn not_to_restore(kind: &str, name: &str) -> SfError {
    SfError::new(
        "090025",
        "02000",
        format!("{kind} {name} did not exist or was purged."),
    )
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The settings that 0.16.0 stored.
    const BEFORE_THE_FLAGS: &str = r#"{"cluster_by":null,"linear_written":false,"cluster_columns":[],"recluster_suspended":false,"retention_days":3}"#;

    #[test]
    fn settings_of_an_older_catalog_have_the_flags_off() {
        let read: TableSettings = serde_json::from_str(BEFORE_THE_FLAGS).unwrap();
        assert!(!read.change_tracking && !read.schema_evolution);
        assert_eq!(read.retention_days, Some(3));
    }

    /// 0.16.0 reads what is written now: this is its struct, which takes
    /// fields that it doesn't know.
    #[test]
    fn settings_written_now_are_read_by_0_16_0() {
        #[derive(serde::Deserialize)]
        struct AsOf0160 {
            cluster_by: Option<String>,
            #[serde(default)]
            linear_written: bool,
            cluster_columns: Vec<String>,
            recluster_suspended: bool,
            retention_days: Option<u64>,
        }
        let written = serde_json::to_string(&TableSettings {
            retention_days: Some(3),
            change_tracking: true,
            schema_evolution: true,
            ..TableSettings::default()
        })
        .unwrap();
        let old: AsOf0160 = serde_json::from_str(&written).unwrap();
        assert_eq!(old.retention_days, Some(3));
        assert_eq!(old.cluster_by, None);
        assert!(!old.linear_written && !old.recluster_suspended && old.cluster_columns.is_empty());
    }

    #[test]
    fn column_ids_are_assigned_after_the_largest_in_use() {
        let mut t = Table {
            database: "D".into(),
            schema: "S".into(),
            name: "T".into(),
            kind: TableKind::Permanent,
            created_on: Timestamp::from_micros(0),
            owner: "SYSADMIN".into(),
            comment: None,
            columns: vec![
                ColumnDef::new("A", SfType::INTEGER),
                ColumnDef::new("B", SfType::INTEGER),
            ],
            constraints: Vec::new(),
            changed: None,
            settings: crate::TableSettings::default(),
        };
        t.assign_column_ids();
        let ids = |t: &Table| t.columns.iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(ids(&t), [1, 2]);
        // Dropping the first and adding one gives the new column a fresh id.
        t.columns.remove(0);
        t.columns.push(ColumnDef::new("A", SfType::INTEGER));
        t.assign_column_ids();
        assert_eq!(ids(&t), [2, 3]);
    }
}
