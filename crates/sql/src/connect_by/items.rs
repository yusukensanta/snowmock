//! Items of the SELECT list that take a column's name, or one that the
//! hierarchy can read (#1269, recorded 2026-12-28).
//!
//! - `PRIOR x` reads the item named `x`, not the column: the item is written in
//!   its place, over the parent's row.
//! - `WHERE x` is `002025` where the table has a column `x` too, which
//!   `unnamed.rs` finds, as the columns aren't known here.
//! - Everything else reads the column.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use snowmock_core::SfResult;
use sqlparser::ast::{Expr, Ident, Query, Select, SelectItem, SetExpr, VisitorMut};

use super::{
    LEVEL, Qualify, SOURCE, canonical, is_qualified_level, own_column, quoted, unsupported,
};
use crate::aliases::Kind;
use crate::ambiguous::date_part;
use crate::walk::VisitMut;

/// Stands for the parent's level under `PRIOR`, in an item that reads `LEVEL`.
pub(super) const PRIOR_LEVEL: &str = "\u{1d}PRIOR_LEVEL";

/// Starts the name of a column in `WHERE` that an item of the list has too.
pub(crate) const HIDDEN_COLUMN: &str = "\u{1d}WHERE";

/// An item whose name doesn't stand for the column of that name.
pub(super) struct Item {
    name: String,
    expr: Expr,
    /// `CONNECT_BY_ROOT x` under the name `x`: `WHERE` reads the root's value.
    root: bool,
    /// `WHERE` reads the column beside an aggregate (recorded 2026-12-28).
    aggregate: bool,
}

fn is_root_of(expr: &Expr, name: &str, table: &str) -> bool {
    match expr {
        Expr::Nested(inner) => is_root_of(inner, name, table),
        Expr::Prefixed { prefix, value } => {
            prefix.value.eq_ignore_ascii_case("CONNECT_BY_ROOT")
                && own_column(value, table).is_some_and(|c| canonical(&c) == name)
        }
        _ => false,
    }
}

/// The items of `select`, over `table`, that take a name other than their
/// column's.
/// `aggregated` says that the names of the list may repeat.
pub(super) fn renaming(select: &Select, table: &str, aggregated: bool) -> Vec<Item> {
    let named: Vec<(String, &Expr)> = select
        .projection
        .iter()
        .filter_map(|item| match item {
            SelectItem::ExprWithAlias { expr, alias } => Some((canonical(alias), expr)),
            SelectItem::UnnamedExpr(expr @ Expr::Prefixed { value, .. }) => {
                Some((canonical(&own_column(value, table)?), expr))
            }
            SelectItem::UnnamedExpr(expr) => Some((canonical(&own_column(expr, table)?), expr)),
            _ => None,
        })
        .collect();
    named
        .iter()
        .filter(|(name, expr)| {
            // `LEVEL` has its own rules.
            let column = own_column(expr, table).is_some_and(|c| canonical(&c) == *name);
            // A name that two items have fails with `002025` as it is.
            let repeats = named.iter().filter(|(other, _)| other == name).count() > 1;
            name != LEVEL && !column && (aggregated || !repeats)
        })
        .map(|(name, expr)| Item {
            root: is_root_of(expr, name, table),
            aggregate: aggregates(expr),
            name: name.clone(),
            expr: (*expr).clone(),
        })
        .collect()
}

fn aggregates(expr: &Expr) -> bool {
    let mut kind = Kind::default();
    let _ = crate::walk::Visit::visit(expr, &mut kind);
    kind.aggregate
}

/// Reads each column and `LEVEL` of an item from the parent's row.
struct OfParent<'a>(&'a str);

impl VisitorMut for OfParent<'_> {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        let level = matches!(expr, Expr::Identifier(id) if canonical(id) == LEVEL)
            || matches!(expr, Expr::CompoundIdentifier(_) if is_qualified_level(expr, self.0));
        if level {
            *expr = Expr::Prior(Box::new(Expr::Identifier(quoted(PRIOR_LEVEL))));
        } else if matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
            && own_column(expr, self.0).is_some()
        {
            *expr = Expr::Prior(Box::new(expr.clone()));
        }
        ControlFlow::Continue(())
    }
}

/// Writes each `PRIOR x` of a condition as the item named `x`, over the
/// parent's row.
struct Priors<'a> {
    items: &'a [Item],
    table: &'a str,
    failed: bool,
}

impl VisitorMut for Priors<'_> {
    type Break = ();

    // After its parts, so that what is written here isn't read again.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        let Expr::Prior(inner) = expr else {
            return ControlFlow::Continue(());
        };
        let mut read = inner.as_mut();
        while let Expr::Cast { expr, .. } | Expr::Nested(expr) = read {
            read = expr;
        }
        let Some(column) = own_column(read, self.table) else {
            return ControlFlow::Continue(());
        };
        let name = canonical(&column);
        let Some(item) = self.items.iter().find(|item| item.name == name) else {
            return ControlFlow::Continue(());
        };
        let mut value = item.expr.clone();
        let _ = VisitMut::visit(&mut value, &mut OfParent(self.table));
        // Only what a condition can have: `CONNECT_BY_ROOT`, paths, aggregates
        // and other functions aren't.
        let mut check = Qualify::new(self.table, SOURCE);
        if check.expr(&mut value.clone()).is_err() || !check.subqueries.is_empty() {
            self.failed = true;
            return ControlFlow::Break(());
        }
        *read = Expr::Nested(Box::new(value));
        *expr = Expr::Nested(std::mem::replace(
            inner,
            Box::new(Expr::Identifier(quoted(PRIOR_LEVEL))),
        ));
        ControlFlow::Continue(())
    }
}

/// Marks each `LEVEL` of `WHERE` that no table's name stands before, outside the
/// queries in it, which have their own. An item of the list has that name.
pub(super) fn mark_level(selection: &mut Expr) {
    struct Level(usize);
    impl VisitorMut for Level {
        type Break = ();
        fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.0 += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.0 -= 1;
            ControlFlow::Continue(())
        }
        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if self.0 == 0
                && let Expr::Identifier(id) = expr
                && canonical(id) == LEVEL
            {
                id.value = format!("{HIDDEN_COLUMN}{LEVEL}");
                id.quote_style = id.quote_style.or(Some('"'));
            }
            ControlFlow::Continue(())
        }
    }
    let _ = VisitMut::visit(selection, &mut Level(0));
}

/// `condition` with each `PRIOR` of an item's name reading the item.
pub(super) fn read_priors(condition: &mut Expr, items: &[Item], table: &str) -> SfResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut priors = Priors {
        items,
        table,
        failed: false,
    };
    let _ = VisitMut::visit(condition, &mut priors);
    if priors.failed {
        return Err(unsupported(
            "with PRIOR of a name that an item of the SELECT list has, which it can't read",
        ));
    }
    Ok(())
}

/// Marks the columns of `WHERE` whose names items have, also those that a
/// subquery reads of the hierarchy.
struct Mark<'a> {
    items: &'a [Item],
    table: &'a str,
    /// For each query around the place, whether it has a `FROM`.
    queries: Vec<bool>,
    /// The arguments that name a part of a date, which are no columns.
    date_parts: BTreeSet<*const Expr>,
    refused: Option<&'static str>,
}

impl VisitorMut for Mark<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let from = matches!(&*query.body, SetExpr::Select(select) if !select.from.is_empty());
        self.queries.push(from);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.queries.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::Function(function) = expr {
            let part = date_part(function).map(std::ptr::from_ref);
            self.date_parts.extend(part);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if self.date_parts.contains(&std::ptr::from_ref(&*expr)) {
            return ControlFlow::Continue(());
        }
        let qualified = matches!(expr, Expr::CompoundIdentifier(_));
        if own_column(expr, self.table).is_none() {
            return ControlFlow::Continue(());
        }
        let id: Option<&mut Ident> = match expr {
            Expr::Identifier(id) => Some(id),
            Expr::CompoundIdentifier(parts) => parts.last_mut(),
            _ => None,
        };
        let Some(id) = id else {
            return ControlFlow::Continue(());
        };
        let name = canonical(id);
        let Some(item) = (self.items.iter()).find(|item| item.name == name && !item.aggregate)
        else {
            return ControlFlow::Continue(());
        };
        // A subquery's name without a table may be its own, where it has one
        // to read from.
        if !qualified && self.queries.last() == Some(&true) {
            self.refused =
                Some("with a name in a subquery of WHERE that an item of the SELECT list has");
        } else if item.root {
            self.refused = Some("with WHERE of a column that CONNECT_BY_ROOT names too");
        } else {
            // Where it is written stays, which the alias of an item is read by.
            id.value = format!("{HIDDEN_COLUMN}{name}");
        }
        ControlFlow::Continue(())
    }
}

/// Marks what `WHERE` reads under a name that an item has.
pub(super) fn mark_where(selection: &mut Expr, items: &[Item], table: &str) -> SfResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut mark = Mark {
        items,
        table,
        queries: Vec::new(),
        date_parts: BTreeSet::new(),
        refused: None,
    };
    let _ = VisitMut::visit(selection, &mut mark);
    mark.refused.map_or(Ok(()), |what| Err(unsupported(what)))
}
