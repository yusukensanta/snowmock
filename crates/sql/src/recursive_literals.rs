//! The columns of a recursive CTE that its steps write as a number or a `NULL`.
//!
//! Snowflake gives such a column the type that holds the anchor's and the step's
//! (recorded 2026-12-31, #1550): `7` and `100` are a `NUMBER(3,0)`, `1.25` and `2.5` a
//! `NUMBER(3,2)`, and beside a `NULL` the anchor's type stays. The engine takes the
//! anchor's type alone, so where both are written, both are cast to that type.
//! Not where its own `SELECT` uses the column by its alias: `x / 3` beside `7 x` counts
//! with the number as it is written.
//! Any other column that a step doesn't just copy has 38 digits: whether it grows
//! is not seen in the text.

use std::ops::ControlFlow;

use sqlparser::ast::{
    CastKind, DataType, ExactNumberInfo, Expr, Ident, Select, SelectItem, SetExpr, UnaryOperator,
    Value,
};

/// What a term writes in a column.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Written {
    Null,
    /// A number, with its digits and places.
    Number(u8, u8),
}

fn written(expr: &Expr) -> Option<Written> {
    match expr {
        Expr::Nested(inner) => written(inner),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: inner,
        } => written(inner).filter(|w| *w != Written::Null),
        // Unary plus counts as `ABS` does (`NUMBER(max(p, s+2), s)`).
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr: inner,
        } => written(inner).map(plus),
        Expr::Value(value) => match &value.value {
            Value::Null => Some(Written::Null),
            Value::Number(text, _) => {
                crate::query::number_in_text(text).map(|(p, s)| Written::Number(p, s))
            }
            _ => None,
        },
        _ => None,
    }
}

/// What `+` makes of `written`.
fn plus(written: Written) -> Written {
    match written {
        Written::Null => Written::Number(2, 0),
        Written::Number(p, s) => Written::Number(p.max(s.saturating_add(2)).min(38), s),
    }
}

/// The type that holds both.
fn holds(a: (u8, u8), b: (u8, u8)) -> Option<(u8, u8)> {
    let scale = a.1.max(b.1);
    let whole = a.0.saturating_sub(a.1).max(b.0.saturating_sub(b.1));
    let precision = whole.checked_add(scale)?;
    (precision <= 38).then_some((precision, scale))
}

fn selects<'a>(body: &'a mut SetExpr, found: &mut Vec<&'a mut Select>) -> bool {
    match body {
        SetExpr::Select(select) => {
            found.push(select);
            true
        }
        SetExpr::SetOperation { left, right, .. } => selects(left, found) && selects(right, found),
        SetExpr::Query(query) => selects(&mut query.body, found),
        _ => false,
    }
}

fn item(select: &mut Select, at: usize) -> Option<&mut Expr> {
    match select.projection.get_mut(at)? {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    }
}

/// Whether `select` uses its item at `at` by the alias.
fn uses_alias(select: &Select, at: usize) -> bool {
    let Some(SelectItem::ExprWithAlias { alias, .. }) = select.projection.get(at) else {
        return false;
    };
    let canon = |ident: &Ident| {
        let mut ident = ident.clone();
        crate::query::canon_ident(&mut ident);
        ident.value
    };
    let alias = canon(alias);
    crate::walk::visit_expressions(select, |expr| match expr {
        Expr::Identifier(name) if canon(name) == alias => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// Casts the numbers of each column that all terms of a recursive CTE with the
/// anchor `anchor` and the steps `steps` write to the type that holds them. Whether
/// each of the `width` columns keeps the type that its anchor has now.
pub(crate) fn settle(anchor: &mut SetExpr, steps: &mut SetExpr, width: usize) -> Vec<bool> {
    let (mut first, mut later) = (Vec::new(), Vec::new());
    let mut kept = vec![false; width];
    if !selects(anchor, &mut first) || !selects(steps, &mut later) {
        return kept;
    }
    // A `*` puts the columns behind it at places of their own.
    let plain = |select: &&mut Select| {
        select.projection.len() == width
            && select.projection.iter().all(|item| {
                matches!(
                    item,
                    SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. }
                )
            })
    };
    if !first.iter().chain(&later).all(plain) {
        return kept;
    }
    for (at, kept) in kept.iter_mut().enumerate() {
        let of = |terms: &mut Vec<&mut Select>| -> Vec<Option<Written>> {
            terms
                .iter_mut()
                .map(|select| item(select, at).and_then(|expr| written(expr)))
                .collect()
        };
        let (anchors, steps) = (of(&mut first), of(&mut later));
        if anchors.len() == 1 && steps.iter().all(|w| *w == Some(Written::Null)) {
            *kept = true;
            continue;
        }
        let mut ty = None;
        let all = anchors.iter().chain(&steps).all(|w| match w {
            Some(Written::Null) => true,
            Some(Written::Number(p, s)) => {
                ty = match ty {
                    None => Some((*p, *s)),
                    Some(before) => match holds(before, (*p, *s)) {
                        Some(both) => Some(both),
                        None => return false,
                    },
                };
                true
            }
            None => false,
        });
        let (true, Some((precision, scale))) = (all, ty) else {
            continue;
        };
        if first.iter().chain(&later).any(|s| uses_alias(s, at)) {
            continue;
        }
        for select in first.iter_mut().chain(&mut later) {
            if let Some(expr) = item(select, at) {
                let own = std::mem::replace(expr, Expr::value(Value::Null));
                *expr = Expr::Cast {
                    kind: CastKind::Cast,
                    expr: Box::new(own),
                    data_type: DataType::Decimal(ExactNumberInfo::PrecisionAndScale(
                        precision.into(),
                        scale.into(),
                    )),
                    format: None,
                };
            }
        }
        *kept = true;
    }
    kept
}
