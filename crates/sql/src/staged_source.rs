//! A staged location that a `MERGE`, an `UPDATE` or a `DELETE` reads itself:
//! `MERGE INTO t USING @s x ON t.id = x.$1 …`.
//!
//! The query of an `UPDATE` or a `DELETE` has its sources where the statement's
//! names are read, so `staged.rs` finds the columns. That of a `MERGE` takes
//! `x.*` of its source, more than once, and a `*` has nothing to show of a
//! location. So the location becomes a subquery there. While the names are
//! resolved, that subquery and those that take all of its columns count as the
//! location itself, which has every `$n`. Only then is it known which fields are
//! read, and the subquery gets them: `(SELECT x."$1" AS "$1", … FROM @s x) x`.

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Ident, Query, Select, SelectItem, SetExpr, Statement, TableAlias, TableFactor,
    TableWithJoins, Value, Visit, VisitMut, Visitor, VisitorMut,
};

use crate::limits;
use crate::names::{ObjName, canon};
use crate::query::parts;
use crate::stage::source::is_staged;
use crate::staged::{DEFAULT_ALIAS, METADATA, StagedRead, number};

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

/// The column that marks the subquery which stands for a location. The columns
/// that the query reads of the location take its place once they are known.
pub(crate) const MARKER: &str = "__SNOWMOCK_FIELDS";

/// What the names of the columns that a `MERGE`'s query has of its own start with.
pub(crate) const OWN: &str = "__SNOWMOCK_";

/// The location `source`, whose name is `alias`, as a subquery whose columns
/// [`with_fields`] fills in.
pub(crate) fn as_subquery(source: &TableFactor, alias: &Ident) -> SfResult<TableFactor> {
    let text = format!("SELECT TRUE AS \"{MARKER}\" FROM {source}");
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

fn is_marked(select: &Select) -> bool {
    matches!(select.projection.first(), Some(SelectItem::ExprWithAlias { alias, .. })
        if alias.value == MARKER)
}

/// The first `SELECT` of a query.
fn first_select(body: &SetExpr) -> Option<&Select> {
    match body {
        SetExpr::Select(select) => Some(select),
        SetExpr::SetOperation { left, .. } => first_select(left),
        SetExpr::Query(query) => first_select(&query.body),
        _ => None,
    }
}

/// The location that a subquery of a `MERGE`'s query stands for: the one that
/// [`as_subquery`] made, or one that takes all columns of such a subquery.
pub(crate) fn stands_for(factor: &TableFactor) -> Option<ObjName> {
    let TableFactor::Derived { subquery, .. } = factor else {
        return None;
    };
    let select = first_select(&subquery.body)?;
    let from = &select.from.first()?.relation;
    if is_marked(select) {
        return match from {
            TableFactor::Table { name, .. } => Some(ObjName(parts(name))),
            _ => None,
        };
    }
    match select.projection.first()? {
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => stands_for(from),
        _ => None,
    }
}

/// Gives the subqueries that [`as_subquery`] made the columns that the query
/// reads of their locations.
pub(crate) fn with_fields(query: &mut Query, reads: &[StagedRead]) {
    struct Fill<'a>(&'a [StagedRead]);
    impl VisitorMut for Fill<'_> {
        type Break = ();

        fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
            if is_marked(select)
                && let Some(TableFactor::Table {
                    name,
                    alias: Some(alias),
                    ..
                }) = select.from.first().map(|tables| &tables.relation)
                && let Some(read) = self.0.iter().find(|r| r.name.0 == parts(name))
            {
                let fields = read.fields.iter().map(|n| format!("${n}"));
                let names = fields.chain(read.metadata.iter().map(ToString::to_string));
                let items = names.map(|name| {
                    let name = Ident::with_quote('"', name);
                    SelectItem::ExprWithAlias {
                        expr: Expr::CompoundIdentifier(vec![alias.name.clone(), name.clone()]),
                        alias: name,
                    }
                });
                let items: Vec<_> = items.collect();
                if !items.is_empty() {
                    select.projection = items;
                }
            }
            ControlFlow::Continue(())
        }
    }
    let _ = VisitMut::visit(query, &mut Fill(reads));
}

/// The names of the locations among `sources`.
pub(crate) fn names_of_locations(sources: &[TableWithJoins]) -> Vec<String> {
    let mut names = Vec::new();
    for tables in sources {
        let joined = tables.joins.iter().map(|join| &join.relation);
        for factor in std::iter::once(&tables.relation).chain(joined) {
            match factor {
                TableFactor::Table {
                    alias: Some(alias), ..
                } if is_location(factor) => names.push(canon(&alias.name)),
                TableFactor::NestedJoin {
                    table_with_joins, ..
                } => names.extend(names_of_locations(std::slice::from_ref(table_with_joins))),
                _ => {}
            }
        }
    }
    names
}

/// Whether a new value is computed from a field of one of `locations`, outside
/// subqueries. A `VARIANT` column reads such a text as JSON, like a constant
/// (recorded 2026-12-26).
pub(crate) fn reads_location(value: &Expr, locations: &[String]) -> bool {
    struct Reads<'a> {
        locations: &'a [String],
        subqueries: usize,
    }
    impl Visitor for Reads<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.subqueries += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.subqueries -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            let special = |name: &str| number(name).is_some() || METADATA.contains(&name);
            let reads = match expr {
                Expr::CompoundIdentifier(ids) => {
                    matches!(ids.as_slice(), [q, name]
                        if self.locations.contains(&canon(q)) && special(&canon(name)))
                }
                Expr::Identifier(name) => special(&canon(name)),
                Expr::Value(value) => {
                    matches!(&value.value, Value::Placeholder(name) if number(name).is_some())
                }
                _ => false,
            };
            if reads && self.subqueries == 0 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    let mut reads = Reads {
        locations,
        subqueries: 0,
    };
    !locations.is_empty() && value.visit(&mut reads).is_break()
}
