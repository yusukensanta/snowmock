//! Primary, unique and foreign keys.
//!
//! Snowflake keeps these constraints as metadata and enforces none of them:
//! tools read them to draw a data model or to choose join keys. The rules and
//! codes here are recorded (2026-12-25).

use snowmock_core::{SfError, SfResult, Timestamp};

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
    },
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

/// Adds `constraint` to `table`, whose columns it names.
///
/// # Errors
/// `001451` for a second primary key, `001452` for a name that is taken.
pub fn add(table: &mut Table, constraint: Constraint) -> SfResult<()> {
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
    table.constraints.push(constraint);
    mark_keys(table);
    Ok(())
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
/// only one with as many columns. Returns its name and its columns, in the
/// order of `referred`.
///
/// # Errors
/// `001475` for another number of columns, `001456` when there is no such key,
/// `001458` when there are several.
pub fn referred_key(
    parent: &Table,
    referred: &[String],
    count: usize,
) -> SfResult<(String, Vec<String>)> {
    if !referred.is_empty() && referred.len() != count {
        return Err(error(
            "001475",
            "Number of columns in foreign key specification does not match number of columns in foreign key reference\n",
        ));
    }
    let mut keys = parent.constraints.iter().filter(|c| {
        c.is_key()
            && c.columns.len() == count
            && (referred.is_empty() || referred.iter().all(|r| c.columns.contains(r)))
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
    Ok((key.name.clone(), columns))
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
