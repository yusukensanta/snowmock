//! Two sources of one `FROM` can't have one name: Snowflake fails with `002027`,
//! also for two tables of different schemas, where the engine would read a
//! column that the table's name qualifies from either (recorded 2026-12-26).
//! An alias is a source's name, and a table without one has the last part of
//! its own.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use crate::walk::Visit;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{ObjectNamePart, Select, TableFactor, TableWithJoins, Visitor};

use crate::names::{ObjName, canon};
use crate::stage::source::is_staged;

pub(crate) fn check(tree: &impl Visit) -> SfResult<()> {
    match tree.visit(&mut SourceNames) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(name) => Err(SfError::new(
            "002027",
            "42601",
            format!("SQL compilation error:\nduplicate alias '{name}'"),
        )),
    }
}

/// The name that qualifies the columns of `factor`, when it has one.
fn name(factor: &TableFactor) -> Option<String> {
    match factor {
        TableFactor::Table { alias: Some(a), .. }
        | TableFactor::Derived { alias: Some(a), .. }
        | TableFactor::Function { alias: Some(a), .. }
        | TableFactor::TableFunction { alias: Some(a), .. }
        | TableFactor::NestedJoin { alias: Some(a), .. }
        | TableFactor::Pivot { alias: Some(a), .. }
        | TableFactor::Unpivot { alias: Some(a), .. } => Some(canon(&a.name)),
        TableFactor::Table {
            name, args: None, ..
        } => {
            let parts: Vec<String> = name
                .0
                .iter()
                .filter_map(ObjectNamePart::as_ident)
                .map(canon)
                .collect();
            let parts = ObjName(parts);
            // Staged locations are told apart where they are read.
            (!is_staged(&parts))
                .then(|| parts.0.last().cloned())
                .flatten()
        }
        _ => None,
    }
}

/// The first name that a source of `tables` has again.
fn repeated(tables: &TableWithJoins, seen: &mut BTreeSet<String>) -> Option<String> {
    let joined = tables.joins.iter().map(|join| &join.relation);
    for factor in std::iter::once(&tables.relation).chain(joined) {
        let found = match factor {
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => repeated(table_with_joins, seen),
            _ => name(factor).filter(|name| !seen.insert(name.clone())),
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

struct SourceNames;

impl Visitor for SourceNames {
    type Break = String;

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<String> {
        let mut seen = BTreeSet::new();
        match select.from.iter().find_map(|t| repeated(t, &mut seen)) {
            Some(name) => ControlFlow::Break(name),
            None => ControlFlow::Continue(()),
        }
    }
}
