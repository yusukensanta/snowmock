//! `CREATE OR ALTER TABLE` over a table that exists (#1427): columns added at
//! its end, columns dropped and its comment, as one change. Anything else that
//! the statement says otherwise than the table is refused rather than lost
//! (recorded 2026-12-30).

use snowmock_catalog::constraint::{self, Constraint, ConstraintKind};
use snowmock_catalog::{ColumnDef, Table, TableKind, TableSettings, sequence};
use snowmock_core::{SfError, SfResult};
use snowmock_sql::{Compiled, NewConstraint, ObjName, TableChange};

use super::{CatalogExec, Output, SUCCESS, written_twice};

impl CatalogExec<'_> {
    /// The statement's answer, or `None` where there is no table to alter and
    /// it creates one.
    pub(super) fn alter_to(
        &mut self,
        name: &ObjName,
        kind: TableKind,
        definition: (Vec<ColumnDef>, Vec<NewConstraint>),
        comment: Option<&str>,
    ) -> SfResult<Option<Output>> {
        match self.changes_to(name, kind, definition, comment)? {
            None => Ok(None),
            Some(changes) if changes.is_empty() => Ok(Some(Output::status(SUCCESS))),
            Some(changes) => self.alter_table(name, false, changes).map(Some),
        }
    }

    /// Whether a `CREATE OR ALTER` of a table that exists needs no commit: it
    /// is refused or finds nothing to change (recorded 2026-12-30).
    pub(super) fn alters_nothing(&self, create: &Compiled) -> bool {
        let Compiled::CreateTable {
            name,
            kind,
            columns,
            constraints,
            comment,
            ..
        } = create
        else {
            return false;
        };
        let definition = (columns.clone(), constraints.clone());
        match self.changes_to(name, *kind, definition, comment.as_deref()) {
            Ok(changes) => changes.is_some_and(|c| c.is_empty()),
            Err(_) => true,
        }
    }

    /// What the statement changes of the table that exists; `None` where there
    /// is none to alter.
    pub(super) fn changes_to(
        &self,
        name: &ObjName,
        kind: TableKind,
        (columns, constraints): (Vec<ColumnDef>, Vec<NewConstraint>),
        comment: Option<&str>,
    ) -> SfResult<Option<Vec<TableChange>>> {
        let (database, schema, table) = self.resolve_table(name, "CREATE TABLE")?;
        // As `define` wants it; `alter_table` takes it again.
        let _alone = sequence::hold();
        let Some(mut stored) = self.store.table(&database, &schema, &table)? else {
            return Ok(None);
        };
        // A temporary table and another of its name are two.
        if (kind == TableKind::Temporary) != (stored.kind == TableKind::Temporary) {
            return Ok(None);
        }
        if kind != stored.kind {
            return Err(SfError::new(
                "001521",
                "55000",
                "SQL compilation error: Property 'TRANSIENT_DATA' cannot be changed in \
                 CREATE OR ALTER.",
            ));
        }
        // Before the columns are compared (recorded).
        if let Some(twice) = written_twice(&columns) {
            return Err(snowmock_sql::duplicate_column(twice));
        }
        constraint::drop_dead(self.store, &mut stored)?;
        let mut wanted = Table {
            kind,
            comment: comment.map(ToString::to_string),
            columns: columns.clone(),
            constraints: Vec::new(),
            settings: TableSettings::default(),
            ..stored.clone()
        };
        self.define(&mut wanted, constraints)?;
        self.set_options(&mut wanted)?;
        changes(&stored, &wanted, columns).map(Some)
    }
}

/// What makes `stored` into `wanted`, whose columns the statement wrote as
/// `written`.
fn changes(stored: &Table, wanted: &Table, written: Vec<ColumnDef>) -> SfResult<Vec<TableChange>> {
    let place = |name: &str| stored.columns.iter().position(|c| c.name == name);
    let kept: Vec<usize> = wanted
        .columns
        .iter()
        .filter_map(|c| place(&c.name))
        .collect();
    if !kept.is_sorted() {
        return Err(SfError::new(
            "002008",
            "55000",
            "SQL compilation error:\nInvalid operation column re-ordering is not possible in \
             CREATE OR ALTER TABLE",
        ));
    }
    if wanted
        .columns
        .iter()
        .skip_while(|c| place(&c.name).is_some())
        .any(|c| place(&c.name).is_some())
    {
        return Err(SfError::new(
            "000002",
            "0A000",
            "Unsupported feature 'CREATE OR ALTER TABLE column add before end of column list'.",
        ));
    }
    let same_column =
        |column: &ColumnDef| place(&column.name).is_none_or(|at| same(&stored.columns[at], column));
    let keys = |table: &Table| {
        let mut keys: Vec<String> = table.constraints.iter().map(key).collect();
        keys.sort();
        keys
    };
    let (old, new) = (&stored.settings, &wanted.settings);
    if !wanted.columns.iter().all(same_column)
        || keys(stored) != keys(wanted)
        || old.cluster_by != new.cluster_by
        || old.retention_days != new.retention_days
        || old.schema_evolution != new.schema_evolution
    {
        return Err(SfError::not_supported(
            "CREATE OR ALTER TABLE that changes a column, a constraint or a setting of a table",
        ));
    }
    let mut changes: Vec<TableChange> = written
        .into_iter()
        .filter(|c| place(&c.name).is_none())
        .map(|column| TableChange::AddColumn {
            column,
            keys: Vec::new(),
            if_not_exists: false,
        })
        .collect();
    let dropped: Vec<String> = stored
        .columns
        .iter()
        .filter(|c| !wanted.columns.iter().any(|w| w.name == c.name))
        .map(|c| c.name.clone())
        .collect();
    if !dropped.is_empty() {
        changes.push(TableChange::DropColumns {
            names: dropped,
            if_exists: false,
        });
    }
    if stored.comment != wanted.comment {
        changes.push(TableChange::SetComment(wanted.comment.clone()));
    }
    Ok(changes)
}

/// Whether the statement says of a column what the table has. An identity
/// column's next value moves with its rows.
fn same(stored: &ColumnDef, wanted: &ColumnDef) -> bool {
    let identity = |c: &ColumnDef| c.identity.map(|i| (i.start, i.increment, i.order));
    stored.ty == wanted.ty
        && stored.nullable == wanted.nullable
        && stored.default == wanted.default
        && stored.comment == wanted.comment
        && identity(stored) == identity(wanted)
}

/// What a statement says of a constraint. A name of the system's is made anew
/// each time, as are the time of the constraint and, in a foreign key of the
/// table's own, the name and time of the key it refers to.
fn key(constraint: &Constraint) -> String {
    let name = Some(&constraint.name).filter(|n| !n.starts_with(constraint::SYSTEM_NAME));
    let refers = match &constraint.kind {
        ConstraintKind::ForeignKey { table, columns, .. } => format!("{table:?} {columns:?}"),
        other => format!("{other:?}"),
    };
    format!(
        "{name:?} {refers} {:?} {} {:?}",
        constraint.columns, constraint.rely, constraint.comment
    )
}
