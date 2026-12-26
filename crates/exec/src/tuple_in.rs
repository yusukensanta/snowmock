//! `(a, b) IN ((c, d), …)` as `a = c AND b = d OR …`.
//!
//! The engine compares two tuples as one value: a `NULL` in them is a value
//! like any other, and a `TIMESTAMP_LTZ` never equals a `DATE`. Snowflake
//! compares them part by part, so `(1, 2) NOT IN ((3, NULL))` is true and
//! `(3, 1) NOT IN ((3, NULL))` is `NULL`, and each part converts as in any
//! comparison (recorded 2026-12-26, #303). Writing the comparisons out gives
//! both. A list that neither can change is left to the engine, which looks a
//! value up in it: no part may be `NULL`, and no part mixes dates, times and
//! timestamps. A list of more than [`MOST`] parts is left to it too: the
//! comparisons of a long one take minutes to plan, and overflow the stack in
//! `UPDATE`, `DELETE` and correlated subqueries.

use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, ExprSchemable, LogicalPlan, lit};

use crate::ltz::{input_schema, map_named};

/// The most parts of a list that is written out: 100 pairs. The stack
/// overflowed at about 1,000 parts.
const MOST: usize = 200;

/// The values of a tuple.
fn tuple(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == "struct" => Some(&f.args),
        _ => None,
    }
}

fn temporal(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Date32 | DataType::Time64(_) | DataType::Timestamp(..)
    )
}

/// Whether a part is bytes or semi-structured: Snowflake converts the whole row
/// there, and its errors name it, so the list stays as it is.
fn converts_rows(values: &[Expr], items: &[&[Expr]], schema: &DFSchema) -> Result<bool> {
    let parts = values
        .iter()
        .chain(items.iter().flat_map(|item| item.iter()));
    for part in parts {
        let ty = part.get_type(schema)?;
        if ty.is_binary() || ty.is_nested() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the engine's comparison of whole tuples can differ from Snowflake's.
fn differs(values: &[Expr], items: &[&[Expr]], schema: &DFSchema) -> Result<bool> {
    for (place, value) in values.iter().enumerate() {
        let ty = value.get_type(schema)?;
        if value.nullable(schema)? {
            return Ok(true);
        }
        for item in items {
            let Some(other) = item.get(place) else {
                continue;
            };
            let kind = other.get_type(schema)?;
            if other.nullable(schema)? || (kind != ty && (temporal(&ty) || temporal(&kind))) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The terms joined by `join`, as a tree of the least depth.
fn balanced(mut terms: Vec<Expr>, join: fn(Expr, Expr) -> Expr) -> Option<Expr> {
    while terms.len() > 1 {
        let mut pairs = Vec::with_capacity(terms.len().div_ceil(2));
        let mut rest = terms.into_iter();
        while let Some(left) = rest.next() {
            pairs.push(match rest.next() {
                Some(right) => join(left, right),
                None => left,
            });
        }
        terms = pairs;
    }
    terms.pop()
}

/// The comparisons that `expr` stands for, if it is such a list.
fn written_out(expr: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    let Expr::InList(list) = expr else {
        return Ok(None);
    };
    let Some(values) = tuple(&list.expr) else {
        return Ok(None);
    };
    let items: Option<Vec<&[Expr]>> = list.list.iter().map(tuple).collect();
    let Some(items) = items else {
        return Ok(None);
    };
    // A volatile value would be computed once for each tuple of the list.
    if items.len().saturating_mul(values.len()) > MOST
        || items.iter().any(|item| item.len() != values.len())
        || values.iter().any(Expr::is_volatile)
        || converts_rows(values, &items, schema)?
        || !differs(values, &items, schema)?
    {
        return Ok(None);
    }
    let rows = items.iter().filter_map(|item| {
        let parts = values.iter().zip(*item);
        let equal = parts.map(|(a, b)| a.clone().eq(b.clone())).collect();
        balanced(equal, Expr::and)
    });
    let Some(any) = balanced(rows.collect(), Expr::or) else {
        return Ok(Some(lit(false)));
    };
    Ok(Some(if list.negated { !any } else { any }))
}

/// `plan` with those lists written out. It comes after [`crate::typed_texts`],
/// which reads the strings of a list as it was written.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        map_named(node, |e| {
            e.transform_up(|e| {
                Ok(match written_out(&e, &schema)? {
                    Some(written) => Transformed::yes(written),
                    None => Transformed::no(e),
                })
            })
        })
    })
    .map(|t| t.data)
}
