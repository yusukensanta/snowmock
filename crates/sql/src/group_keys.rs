//! `GROUP BY` of keys that differ only by their casts (#671).
//!
//! The engine names an expression without the casts in it, so it took `v::INT`
//! and `v::FLOAT` for one name and refused the statement, or read one key where
//! the other was written. Such a key is wrapped in [`NAMED_KEY`], which the
//! engine names with its casts, wherever the statement writes it. Keys that are
//! equal stay as they are: the engine groups by them once.

use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, GroupByExpr, GroupByWithModifier, OrderBy, OrderByKind, Query, Select, SelectItem,
    SetExpr, Value, Visit, VisitMut, Visitor, VisitorMut, visit_expressions_mut,
};

/// The function that gives its argument as it is, under a name of its own.
pub const NAMED_KEY: &str = "snowmock_named_key";

/// Wraps the keys of each `GROUP BY` in `query` that need a name of their own.
pub(crate) fn name_apart(query: &mut Query) {
    let _ = VisitMut::visit(query, &mut Queries);
}

struct Queries;

impl VisitorMut for Queries {
    type Break = ();

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        body(&mut query.body, query.order_by.as_mut());
        ControlFlow::Continue(())
    }
}

/// The selects of `body`; what is in brackets is a query of its own.
fn body(of: &mut SetExpr, order_by: Option<&mut OrderBy>) {
    match of {
        SetExpr::Select(select) => select_keys(select, order_by),
        SetExpr::SetOperation { left, right, .. } => {
            body(left, None);
            body(right, None);
        }
        _ => {}
    }
}

/// The expressions that `group_by` groups by, those of its `ROLLUP`, `CUBE` and
/// `GROUPING SETS` one by one.
fn keys(group_by: &GroupByExpr) -> Vec<&Expr> {
    fn add<'a>(expr: &'a Expr, to: &mut Vec<&'a Expr>) {
        match expr {
            Expr::Rollup(sets) | Expr::Cube(sets) | Expr::GroupingSets(sets) => {
                sets.iter().flatten().for_each(|e| add(e, to));
            }
            Expr::Nested(inner) => add(inner, to),
            other => to.push(other),
        }
    }
    let GroupByExpr::Expressions(exprs, modifiers) = group_by else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for expr in exprs {
        add(expr, &mut keys);
    }
    for modifier in modifiers {
        if let GroupByWithModifier::GroupingSets(expr) = modifier {
            add(expr, &mut keys);
        }
    }
    keys
}

/// What `key` stands for: the item of a position, or of an alias.
fn meant<'a>(key: &'a Expr, items: &'a [SelectItem]) -> &'a Expr {
    let item = match key {
        Expr::Value(value) => match &value.value {
            Value::Number(n, _) => n
                .parse::<usize>()
                .ok()
                .and_then(|n| items.get(n.checked_sub(1)?)),
            _ => None,
        },
        Expr::Identifier(id) => items.iter().find(|item| {
            matches!(item, SelectItem::ExprWithAlias { alias, .. } if alias.value == id.value)
        }),
        _ => None,
    };
    match item {
        Some(SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) => expr,
        _ => key,
    }
}

/// `expr` as the engine names it: without its casts and brackets.
fn uncast(expr: &Expr) -> Expr {
    let mut expr = expr.clone();
    let _ = visit_expressions_mut(&mut expr, |e| {
        while let Expr::Cast { expr: inner, .. } | Expr::Nested(inner) = e {
            *e = std::mem::replace(inner.as_mut(), Expr::Identifier("".into()));
        }
        ControlFlow::<()>::Continue(())
    });
    expr
}

fn has_cast(expr: &Expr) -> bool {
    struct Casts(bool);
    impl Visitor for Casts {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            self.0 |= matches!(expr, Expr::Cast { .. });
            ControlFlow::Continue(())
        }
    }
    let mut casts = Casts(false);
    let _ = Visit::visit(expr, &mut casts);
    casts.0
}

/// `key` with each alias of `items` in it replaced by what it stands for.
fn expanded(key: &Expr, items: &[SelectItem]) -> Expr {
    let mut expr = key.clone();
    let _ = visit_expressions_mut(&mut expr, |e| {
        if matches!(e, Expr::Identifier(_)) {
            *e = meant(e, items).clone();
        }
        ControlFlow::<()>::Continue(())
    });
    expr
}

fn select_keys(select: &mut Select, order_by: Option<&mut OrderBy>) {
    let items = &select.projection;
    // Each key as the statement writes it, or the item that it stands for, and
    // what it groups by.
    let written: Vec<(&Expr, Expr)> = keys(&select.group_by)
        .into_iter()
        .map(|key| {
            let key = meant(key, items);
            (key, expanded(key, items))
        })
        .collect();
    if written.len() < 2 || !written.iter().any(|(_, key)| has_cast(key)) {
        return;
    }
    let names: Vec<Expr> = written.iter().map(|(_, key)| uncast(key)).collect();
    let apart: Vec<Expr> = written
        .iter()
        .zip(&names)
        .filter(|((_, key), name)| {
            let mut others = written.iter().zip(&names);
            has_cast(key) && others.any(|((_, other), n)| n == *name && other != key)
        })
        .map(|((at, _), _)| (*at).clone())
        .collect();
    if apart.is_empty() {
        return;
    }
    let mut wrap = Wrap {
        keys: apart,
        depth: 0,
        wrapped_at: None,
    };
    for item in &mut select.projection {
        let _ = VisitMut::visit(item, &mut wrap);
    }
    if let GroupByExpr::Expressions(exprs, modifiers) = &mut select.group_by {
        let _ = VisitMut::visit(exprs, &mut wrap);
        let _ = VisitMut::visit(modifiers, &mut wrap);
    }
    let _ = VisitMut::visit(&mut select.having, &mut wrap);
    let _ = VisitMut::visit(&mut select.qualify, &mut wrap);
    if let Some(by) = order_by.and_then(|order| match &mut order.kind {
        OrderByKind::Expressions(by) => Some(by),
        OrderByKind::All(_) => None,
    }) {
        let _ = VisitMut::visit(by, &mut wrap);
    }
}

/// Wraps each of `keys`, from the outside in: what is in a wrapped one stays.
struct Wrap {
    keys: Vec<Expr>,
    depth: usize,
    wrapped_at: Option<usize>,
}

impl VisitorMut for Wrap {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        self.depth += 1;
        if self.wrapped_at.is_none() && self.keys.contains(expr) {
            self.wrapped_at = Some(self.depth);
            let key = std::mem::replace(expr, Expr::Identifier("".into()));
            *expr = crate::query::call(NAMED_KEY, vec![key]);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, _: &mut Expr) -> ControlFlow<()> {
        if self.wrapped_at == Some(self.depth) {
            self.wrapped_at = None;
        }
        self.depth -= 1;
        ControlFlow::Continue(())
    }
}
