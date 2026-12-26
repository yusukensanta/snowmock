//! A staged location that a `MERGE`, an `UPDATE` or a `DELETE` reads itself:
//! `MERGE INTO t USING @s x ON t.id = x.$1 …`.
//!
//! The query of an `UPDATE` or a `DELETE` has its sources where the statement's
//! names are read, so `staged.rs` finds the columns. That of a `MERGE` takes
//! `x.*` of its source, and a `*` has nothing to show of a location. So the
//! location becomes a subquery there, `(SELECT x.$1 AS "$1", … FROM @s x) x`,
//! with the columns that the statement reads.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Ident, Query, SetExpr, Statement, TableAlias, TableFactor, TableWithJoins, Value, Visit,
    Visitor,
};

use crate::limits;
use crate::names::{ObjName, canon};
use crate::query::parts;
use crate::stage::source::is_staged;
use crate::staged::{DEFAULT_ALIAS, METADATA, number};

/// Whether `factor` is a staged location.
pub(crate) fn is_location(factor: &TableFactor) -> bool {
    matches!(factor, TableFactor::Table { name, .. } if is_staged(&ObjName(parts(name))))
}

/// The location that stands alone in the brackets that `factor` is.
fn alone(factor: &TableFactor) -> Option<TableFactor> {
    let TableFactor::NestedJoin {
        table_with_joins, ..
    } = factor
    else {
        return None;
    };
    let inner = &table_with_joins.relation;
    if !table_with_joins.joins.is_empty() {
        None
    } else if is_location(inner) {
        Some(inner.clone())
    } else {
        alone(inner)
    }
}

/// Takes the brackets off a location that stands alone in them (`(@s) x`), and
/// gives the ones without an alias the one that Snowflake does.
pub(crate) fn name_locations(sources: &mut [TableWithJoins]) {
    for tables in sources {
        let joined = tables.joins.iter_mut().map(|join| &mut join.relation);
        for factor in std::iter::once(&mut tables.relation).chain(joined) {
            if let Some(mut location) = alone(factor) {
                if let TableFactor::NestedJoin { alias: outer, .. } = factor
                    && outer.is_some()
                    && let TableFactor::Table { alias, .. } = &mut location
                {
                    *alias = outer.take();
                }
                *factor = location;
            }
            if is_location(factor)
                && let TableFactor::Table { alias, .. } = factor
                && alias.is_none()
            {
                *alias = Some(TableAlias {
                    explicit: true,
                    name: Ident::with_quote('"', DEFAULT_ALIAS),
                    columns: Vec::new(),
                    at: None,
                });
            }
        }
    }
}

/// The fields and `METADATA$` columns that expressions read of the source
/// `alias`: those with its name before them, and those without a name that can
/// be its own. None may be missing: `$3` would be the third of the columns that
/// were found. One too many does no harm.
struct Read {
    alias: String,
    /// For each subquery that the cursor is in, whether it reads a location,
    /// which has every `$n` itself.
    subqueries: Vec<bool>,
    columns: BTreeSet<String>,
}

/// Whether a location is among the sources of the `SELECT` that `query` is.
fn reads_location(query: &Query) -> bool {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return false;
    };
    select.from.iter().any(|tables| {
        let joined = tables.joins.iter().map(|join| &join.relation);
        std::iter::once(&tables.relation)
            .chain(joined)
            .any(is_location)
    })
}

impl Read {
    fn add(&mut self, name: &str) {
        if number(name).is_some() || METADATA.contains(&name) {
            self.columns.insert(name.to_string());
        }
    }
}

impl Visitor for Read {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.subqueries.push(reads_location(query));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.subqueries.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        let own = !self.subqueries.contains(&true);
        match expr {
            Expr::CompoundIdentifier(ids) => {
                if let [qualifier, name] = ids.as_slice()
                    && canon(qualifier) == self.alias
                {
                    self.add(&canon(name));
                }
            }
            Expr::Identifier(name) if own => self.add(&canon(name)),
            Expr::Value(value) if own => {
                if let Value::Placeholder(name) = &value.value {
                    self.add(name);
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// The location `source`, whose name is `alias`, as a subquery with the columns
/// that `expressions` read of it.
pub(crate) fn as_subquery<'a>(
    source: &TableFactor,
    alias: &Ident,
    expressions: impl Iterator<Item = &'a Expr>,
) -> SfResult<TableFactor> {
    let mut read = Read {
        alias: canon(alias),
        subqueries: Vec::new(),
        columns: BTreeSet::new(),
    };
    for expr in expressions {
        let _ = Visit::visit(expr, &mut read);
    }
    if read.columns.is_empty() {
        // The rows count, whatever is in them.
        read.add("METADATA$FILE_ROW_NUMBER");
    }
    let items: Vec<String> = read
        .columns
        .iter()
        .map(|name| format!("{alias}.\"{name}\" AS \"{name}\""))
        .collect();
    let text = format!("SELECT {} FROM {source}", items.join(", "));
    let Some(Statement::Query(subquery)) = limits::parse(&text)?.pop() else {
        return Err(SfError::internal("the subquery of a staged location"));
    };
    Ok(TableFactor::Derived {
        lateral: false,
        subquery,
        alias: Some(TableAlias {
            explicit: true,
            name: alias.clone(),
            columns: Vec::new(),
            at: None,
        }),
        sample: None,
    })
}
