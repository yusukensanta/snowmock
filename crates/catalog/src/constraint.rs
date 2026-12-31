//! Primary, unique and foreign keys.
//!
//! Snowflake keeps these constraints as metadata and enforces none of them:
//! tools read them to draw a data model or to choose join keys. The rules and
//! codes here are recorded (2026-12-25).

use snowmock_core::{SfError, SfResult, Timestamp};

use crate::MetadataStore;
use crate::model::Table;

/// A table's full name: database, schema, name.
pub type TableName = [String; 3];

/// What a constraint says.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ConstraintKind {
    /// `PRIMARY KEY`
    PrimaryKey,
    /// `UNIQUE`
    Unique,
    /// `FOREIGN KEY`
    ForeignKey {
        /// The table it refers to.
        table: TableName,
        /// The name of the key there.
        key: String,
        /// The columns there, one for each of the constraint's own.
        columns: Vec<String>,
        /// When that key was made, in microseconds: another one of the same
        /// name, as after `CREATE OR REPLACE TABLE`, isn't the one that this
        /// refers to.
        made: i64,
    },
}

/// How the name of a constraint begins that no statement named.
pub const SYSTEM_NAME: &str = "SYS_CONSTRAINT_";

/// A name for a constraint that no statement named. `id` is unique.
#[must_use]
pub fn system_name(id: &str) -> String {
    format!("{SYSTEM_NAME}{id}")
}

/// A constraint of a table.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Constraint {
    /// Its name, canonical. One that the statement didn't name has a name of
    /// the system's.
    pub name: String,
    /// What it says.
    pub kind: ConstraintKind,
    /// The table's columns, in the order of the constraint.
    pub columns: Vec<String>,
    /// Creation time in microseconds.
    created_on: i64,
    /// `RELY`: a query may count on the key.
    #[serde(default)]
    pub rely: bool,
    /// `COMMENT`
    #[serde(default)]
    pub comment: Option<String>,
}

impl Constraint {
    /// A constraint made at `at`.
    #[must_use]
    pub fn new(name: String, kind: ConstraintKind, columns: Vec<String>, at: Timestamp) -> Self {
        Self {
            name,
            kind,
            columns,
            created_on: at.as_micros(),
            rely: false,
            comment: None,
        }
    }

    /// The constraint with `RELY` if `rely`, and a comment.
    #[must_use]
    pub fn described(self, rely: bool, comment: Option<String>) -> Self {
        Self {
            rely,
            comment,
            ..self
        }
    }

    /// Creation time.
    #[must_use]
    pub fn created_on(&self) -> Timestamp {
        Timestamp::from_micros(self.created_on)
    }

    /// Whether this is a primary or a unique key, which a foreign key can
    /// refer to.
    #[must_use]
    pub fn is_key(&self) -> bool {
        !matches!(self.kind, ConstraintKind::ForeignKey { .. })
    }
}

fn error(code: &str, text: &str) -> SfError {
    SfError::new(code, "42601", format!("SQL compilation error:\n{text}"))
}

/// `001450`: no constraint of this name, or no primary key.
#[must_use]
pub fn no_constraint(name: &str) -> SfError {
    error("001450", &format!("constraint '{name}' does not exist"))
}

/// `002001`: no constraint for an `ALTER TABLE … ALTER` (recorded 2026-12-26).
#[must_use]
pub fn none_to_alter(name: &str) -> SfError {
    SfError::new(
        "002001",
        "02000",
        format!("SQL compilation error:\nObject '{name}' does not exist or not authorized."),
    )
}

/// Adds `constraint` to `table`, whose columns it names. A primary key takes
/// the place of a unique key over the same columns, and the foreign keys that
/// referred to that one refer to it (recorded 2026-12-26). Returns what the
/// caller then has to tell the other tables
/// ([`MetadataStore::follow_renamed`]).
///
/// # Errors
/// `001451` for a second primary key, `001452` for a name that is taken,
/// `001455` for a second unique key over the same columns and `001459` for
/// one over those of the primary key. The order of the columns counts.
pub fn add(table: &mut Table, constraint: Constraint) -> SfResult<Option<Renamed>> {
    if constraint.kind == ConstraintKind::PrimaryKey
        && table
            .constraints
            .iter()
            .any(|c| c.kind == ConstraintKind::PrimaryKey)
    {
        return Err(error(
            "001451",
            &format!("primary key already exists for table '{}'", table.name),
        ));
    }
    if table.constraints.iter().any(|c| c.name == constraint.name) {
        return Err(name_taken(table, &constraint.name));
    }
    let same = |c: &&Constraint| c.is_key() && c.columns == constraint.columns;
    let other = table.constraints.iter().find(same);
    let mut replaced = None;
    match (&constraint.kind, other.map(|c| &c.kind)) {
        (ConstraintKind::Unique, Some(ConstraintKind::PrimaryKey)) => {
            return Err(error(
                "001459",
                "Primary Key with the signature already exists on the table",
            ));
        }
        (ConstraintKind::Unique, Some(_)) => {
            return Err(error(
                "001455",
                &format!(
                    "constraint with the same signature already exists on table '{}'",
                    table.name
                ),
            ));
        }
        (ConstraintKind::PrimaryKey, Some(_)) => {
            replaced = other.map(|unique| (unique.name.clone(), unique.created_on));
        }
        _ => {}
    }
    let replaced = replaced.map(|(name, made)| {
        table.constraints.retain(|c| c.name != name);
        let at = [&table.database, &table.schema, &table.name].map(Clone::clone);
        Renamed {
            old: at.clone(),
            new: at,
            key: Some((name, constraint.name.clone())),
            column: None,
            made: vec![made],
            remade: Some(constraint.created_on),
        }
    });
    table.constraints.push(constraint);
    if let Some(replaced) = &replaced {
        follow(&mut table.constraints, replaced);
    }
    mark_keys(table);
    Ok(replaced)
}

fn name_taken(table: &Table, name: &str) -> SfError {
    error(
        "001452",
        &format!(
            "constraint '{name}' already exists for table '{}'",
            table.name
        ),
    )
}

/// Whether the key that a foreign key refers to is still there. Snowflake
/// removes a foreign key with the key or the table that it refers to
/// (recorded 2026-12-25); here it stays, and isn't shown. `true` for any other
/// constraint.
///
/// # Errors
/// Metadata store failures.
pub fn is_alive(store: &dyn MetadataStore, constraint: &Constraint) -> SfResult<bool> {
    let ConstraintKind::ForeignKey {
        table, key, made, ..
    } = &constraint.kind
    else {
        return Ok(true);
    };
    let [database, schema, name] = table;
    let has = |parent: Table| {
        let mut keys = parent.constraints.iter().filter(|c| c.is_key());
        keys.any(|c| c.name == *key && c.created_on == *made)
    };
    // The one it means can be behind a temporary table.
    let parent = store.listed_table(database, schema, name)?;
    Ok(parent.is_some_and(has) || store.hidden_table(database, schema, name)?.is_some_and(has))
}

/// Takes the foreign keys out of `table` whose key is gone ([`is_alive`]), so
/// that a change of the table finds none that Snowflake doesn't have. One into
/// a schema or database that is dropped stays: `UNDROP` brings its key back
/// (recorded 2026-12-26).
///
/// # Errors
/// Metadata store failures.
pub fn drop_dead(store: &dyn MetadataStore, table: &mut Table) -> SfResult<()> {
    let mut alive = Vec::with_capacity(table.constraints.len());
    for constraint in std::mem::take(&mut table.constraints) {
        let away = match &constraint.kind {
            ConstraintKind::ForeignKey { table, .. } => {
                store.schema(&table[0], &table[1])?.is_none()
            }
            _ => false,
        };
        if away || is_alive(store, &constraint)? {
            alive.push(constraint);
        }
    }
    table.constraints = alive;
    Ok(())
}

/// A table, or a key or a column of it, that got another name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renamed {
    /// The table's name before.
    pub old: TableName,
    /// The table's name now.
    pub new: TableName,
    /// A key's name before and now.
    pub key: Option<(String, String)>,
    /// A column's name before and now.
    pub column: Option<(String, String)>,
    /// When its keys were made, in microseconds: a temporary table can have
    /// the name of a permanent one, whose foreign keys are not for it.
    pub made: Vec<i64>,
    /// When the key that the foreign keys refer to from now on was made, if it
    /// is another one than before.
    pub remade: Option<i64>,
}

impl Renamed {
    /// `table`, which has its new name, was `old` before.
    #[must_use]
    pub fn new(old: TableName, table: &Table, key: Option<(String, String)>) -> Self {
        let keys = table.constraints.iter().filter(|c| c.is_key());
        Self {
            old,
            new: [&table.database, &table.schema, &table.name].map(Clone::clone),
            key,
            column: None,
            made: keys.map(|c| c.created_on).collect(),
            remade: None,
        }
    }
}

/// Has the foreign keys among `constraints` that refer to a renamed table or
/// key refer to it by its new name, as on Snowflake (recorded 2026-12-25).
/// Returns whether there was one.
pub(crate) fn follow(constraints: &mut [Constraint], renamed: &Renamed) -> bool {
    let mut changed = false;
    for constraint in constraints {
        if let ConstraintKind::ForeignKey {
            table,
            key,
            columns,
            made,
        } = &mut constraint.kind
            && *table == renamed.old
            && renamed.made.contains(made)
        {
            table.clone_from(&renamed.new);
            if let Some((_, now)) = renamed.key.as_ref().filter(|(before, _)| before == key) {
                key.clone_from(now);
                *made = renamed.remade.unwrap_or(*made);
            }
            if let Some((before, now)) = &renamed.column {
                for name in columns.iter_mut().filter(|c| *c == before) {
                    name.clone_from(now);
                }
            }
            changed = true;
        }
    }
    changed
}

/// Renames a constraint of `table`.
///
/// # Errors
/// `001450` when there is none of the old name, `001452` when the new one is
/// taken.
pub fn rename(table: &mut Table, old: &str, new: &str) -> SfResult<()> {
    if table.constraints.iter().any(|c| c.name == new) {
        return Err(name_taken(table, new));
    }
    let found = table.constraints.iter_mut().find(|c| c.name == old);
    found.ok_or_else(|| no_constraint(old))?.name = new.to_string();
    Ok(())
}

/// Takes the constraints that `gone` picks out of `table`. Returns whether
/// there was one.
pub fn remove(table: &mut Table, gone: impl Fn(&Constraint) -> bool) -> bool {
    let before = table.constraints.len();
    table.constraints.retain(|c| !gone(c));
    mark_keys(table);
    table.constraints.len() < before
}

/// Says on each column whether it is in a primary or a unique key.
fn mark_keys(table: &mut Table) {
    let constraints = &table.constraints;
    for column in &mut table.columns {
        let within = |kind: &ConstraintKind| {
            constraints
                .iter()
                .any(|c| c.kind == *kind && c.columns.contains(&column.name))
        };
        let (primary, unique) = (
            within(&ConstraintKind::PrimaryKey),
            within(&ConstraintKind::Unique),
        );
        column.primary_key = primary;
        column.unique = unique;
    }
}

/// The key of `parent` that a foreign key over `count` columns refers to:
/// the one over `referred`, or, when the statement names no columns there, the
/// only one with as many columns. Returns it and its columns, in the
/// order of `referred`.
///
/// # Errors
/// `001475` for another number of columns, `001456` when there is no such key,
/// `001458` when there are several.
pub fn referred_key<'a>(
    parent: &'a Table,
    referred: &[String],
    count: usize,
) -> SfResult<(&'a Constraint, Vec<String>)> {
    if !referred.is_empty() && referred.len() != count {
        return Err(error(
            "001475",
            "Number of columns in foreign key specification does not match number of columns in foreign key reference\n",
        ));
    }
    let mut keys = parent.constraints.iter().filter(|c| {
        c.is_key()
            && c.columns.len() == count
            && (referred.is_empty() || c.columns.iter().all(|column| referred.contains(column)))
    });
    let Some(key) = keys.next() else {
        return Err(error(
            "001456",
            "primary or unique key does not exist for the columns referenced by the foreign key",
        ));
    };
    if referred.is_empty() && keys.next().is_some() {
        return Err(error(
            "001458",
            "Found more than one matching constraints for the foreign key",
        ));
    }
    let columns = if referred.is_empty() {
        key.columns.clone()
    } else {
        referred.to_vec()
    };
    Ok((key, columns))
}

/// Checks that the columns `own` of `table` can hold the values of `theirs` of
/// `parent`.
///
/// # Errors
/// `001462` for a type of another kind.
pub fn check_types(
    table: &Table,
    own: &[String],
    parent: &Table,
    theirs: &[String],
) -> SfResult<()> {
    let kind = |table: &Table, name: &String| {
        let column = table.columns.iter().find(|c| c.name == *name);
        column.map(|c| std::mem::discriminant(&c.ty))
    };
    if own
        .iter()
        .zip(theirs)
        .any(|(own, their)| kind(table, own) != kind(parent, their))
    {
        return Err(error(
            "001462",
            "Primary key and foreign key data type does not match",
        ));
    }
    Ok(())
}

/// The keys of a table that was stored before constraints were: its primary
/// key and one unique key for each column that has one.
pub(crate) fn from_marks(table: &Table) -> Vec<Constraint> {
    let columns = |of: fn(&crate::ColumnDef) -> bool| -> Vec<String> {
        let marked = table.columns.iter().filter(|c| of(c));
        marked.map(|c| c.name.clone()).collect()
    };
    let mut keys = Vec::new();
    let mut key = |kind, columns| {
        let name = format!("SYS_CONSTRAINT_{}", keys.len() + 1);
        keys.push(Constraint::new(name, kind, columns, table.created_on));
    };
    let primary = columns(|c| c.primary_key);
    if !primary.is_empty() {
        key(ConstraintKind::PrimaryKey, primary);
    }
    for column in columns(|c| c.unique) {
        key(ConstraintKind::Unique, vec![column]);
    }
    keys
}
