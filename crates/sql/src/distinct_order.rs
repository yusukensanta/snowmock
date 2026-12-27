//! `SELECT DISTINCT … ORDER BY` an expression of what is selected.
//!
//! Snowflake sorts such rows by any expression made of the items (recorded
//! 2026-12-27). The engine takes only their names, so a part of a sort key that
//! is written as an item becomes the item's name. Runs after the other
//! rewrites, so items and keys are written alike.

use std::ops::ControlFlow;

use sqlparser::ast::{
    Distinct, Expr, Ident, OrderByKind, Query, SelectItem, SetExpr, TableFactor, VisitorMut,
};

use crate::walk::VisitMut;

pub(crate) fn rewrite(query: &mut Query) {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return;
    };
    let Some(order_by) = &mut query.order_by else {
        return;
    };
    let (Some(Distinct::Distinct), OrderByKind::Expressions(keys)) =
        (&select.distinct, &mut order_by.kind)
    else {
        return;
    };
    // With one source, `t.n` and `n` are one column.
    let table = match select.from.as_slice() {
        [from] if from.joins.is_empty() => match &from.relation {
            TableFactor::Table { name, alias, .. } => alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .or_else(|| Some(name.0.last()?.as_ident()?.value.clone())),
            TableFactor::Derived { alias, .. } => alias.as_ref().map(|a| a.name.value.clone()),
            _ => None,
        },
        _ => None,
    };
    let names: Vec<&Ident> = select
        .projection
        .iter()
        .filter_map(|item| match item {
            SelectItem::ExprWithAlias { alias, .. } => Some(alias),
            _ => None,
        })
        .collect();
    let items: Vec<(Expr, Ident)> = select
        .projection
        .iter()
        .filter_map(|item| {
            let SelectItem::ExprWithAlias { expr, alias } = item else {
                return None;
            };
            let expr = bare(expr, table.as_deref());
            // A column is found by the engine; a constant is no column to sort by.
            let plain = matches!(
                expr,
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Value(_)
            );
            let repeated = names.iter().filter(|n| n.value == alias.value).count() > 1;
            (!plain && !repeated).then(|| (expr, alias.clone()))
        })
        .collect();
    if items.is_empty() {
        return;
    }
    let mut rename = Named {
        items,
        table: table.as_deref(),
        inside: 0,
    };
    for key in keys {
        let _ = key.expr.visit(&mut rename);
    }
}

/// `expr` without what doesn't change its value. The tree keeps what the
/// parentheses said.
fn bare(expr: &Expr, table: Option<&str>) -> Expr {
    let mut expr = expr.clone();
    let _ = expr.visit(&mut Bare(table));
    expr
}

/// Drops parentheses and the qualifier `0` from column names.
struct Bare<'a>(Option<&'a str>);

impl VisitorMut for Bare<'_> {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::Nested(inner) => *expr = inner.as_ref().clone(),
            Expr::CompoundIdentifier(parts) => {
                if let [table, column] = parts.as_slice()
                    && self.0 == Some(table.value.as_str())
                {
                    *expr = Expr::Identifier(column.clone());
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

struct Named<'a> {
    items: Vec<(Expr, Ident)>,
    table: Option<&'a str>,
    /// How many subqueries and lambdas the walk is in, where the same text can
    /// mean other columns.
    inside: usize,
}

impl VisitorMut for Named<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.inside += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.inside -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if matches!(expr, Expr::Lambda(_)) {
            self.inside += 1;
        } else if self.inside == 0 {
            let written = bare(expr, self.table);
            if let Some((_, name)) = self.items.iter().find(|(item, _)| *item == written) {
                *expr = Expr::Identifier(name.clone());
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if matches!(expr, Expr::Lambda(_)) {
            self.inside -= 1;
        }
        ControlFlow::Continue(())
    }
}
