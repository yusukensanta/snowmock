//! `(a, b) IN ((c, d), …)` as `a = c AND b = d OR …`.
//!
//! The engine compares two tuples as one value: a `NULL` in them is a value
//! like any other, and a `TIMESTAMP_LTZ` never equals a `DATE`. Snowflake
//! compares them part by part, so `(1, 2) NOT IN ((3, NULL))` is true and
//! `(3, 1) NOT IN ((3, NULL))` is `NULL`, and each part converts as in any
//! comparison (recorded 2026-12-26, #303). Writing the comparisons out gives
//! both. A list that neither can change is left to the engine, which looks a
//! value up in it: no part may be `NULL`, and no part mixes dates, times and
//! timestamps.
//!
//! A list of more than [`MOST`] parts isn't written out: the comparisons of a
//! long one take minutes to plan, and overflow the stack in `UPDATE`, `DELETE`
//! and correlated subqueries. Nor is one with `BINARY` or semi-structured
//! parts, or with a volatile value. Where the engine's answer for such a list
//! can differ from Snowflake's, the statement is refused: a part of the list
//! may be `NULL`, dates, times and timestamps are mixed, or a part of the value
//! may be `NULL` under `NOT IN` or anywhere but a condition that keeps rows. In
//! such a condition `FALSE` and `NULL` are the same, so a long `IN` over
//! nullable columns with constants stays.

use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{Expr, ExprSchemable, LogicalPlan, Operator, lit};
use snowmock_core::SfError;

use crate::boolean_numbers;
use crate::instants::{is_ntz_or_ltz, ltz_type};
use crate::ltz::{input_schema, map_named, meet};
use crate::timestamp_tz::is_timestamp_tz;
use crate::typing::{IsBytes as _, TypeOf as _};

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
    matches!(ty, DataType::Date32 | DataType::Time64(_)) || is_ntz_or_ltz(ty)
}

/// Whether a part is bytes or semi-structured: Snowflake converts the whole row
/// there, and its errors name it, so the list stays as it is.
fn converts_rows(values: &[Expr], items: &[&[Expr]], schema: &DFSchema) -> Result<bool> {
    let parts = values
        .iter()
        .chain(items.iter().flat_map(|item| item.iter()));
    for part in parts {
        let ty = part.type_of(schema)?;
        if ty.is_bytes() || ty.is_nested() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where the engine's comparison of whole tuples can differ from Snowflake's.
#[derive(Default)]
struct Differences {
    /// A part of the value may be `NULL`.
    value: bool,
    /// A part of the list may be `NULL`, or a place mixes dates, times and
    /// timestamps.
    list: bool,
}

fn differences(values: &[Expr], items: &[&[Expr]], schema: &DFSchema) -> Result<Differences> {
    let mut found = Differences::default();
    for (place, value) in values.iter().enumerate() {
        let ty = value.type_of(schema)?;
        found.value |= value.nullable(schema)?;
        for item in items {
            let Some(other) = item.get(place) else {
                continue;
            };
            let kind = other.type_of(schema)?;
            found.list |=
                other.nullable(schema)? || (kind != ty && (temporal(&ty) || temporal(&kind)));
        }
    }
    Ok(found)
}

/// A tuple `IN` list: its values, its tuples and whether it is `NOT IN`.
struct TupleList<'a> {
    values: &'a [Expr],
    items: Vec<&'a [Expr]>,
    negated: bool,
}

fn tuple_list(expr: &Expr) -> Option<TupleList<'_>> {
    let Expr::InList(list) = expr else {
        return None;
    };
    let values = tuple(&list.expr)?;
    let items: Option<Vec<&[Expr]>> = list.list.iter().map(tuple).collect();
    let items = items?;
    (items.iter().all(|item| item.len() == values.len())).then_some(TupleList {
        values,
        items,
        negated: list.negated,
    })
}

/// Whether the list is one that [`written_out`] writes.
fn writable(values: &[Expr], items: &[&[Expr]], schema: &DFSchema) -> Result<bool> {
    // A volatile value would be computed once for each tuple of the list.
    Ok(items.len().saturating_mul(values.len()) <= MOST
        && !values.iter().any(Expr::is_volatile)
        && !converts_rows(values, items, schema)?)
}

/// Fails for a list in `expr` that isn't written out and whose answer can
/// differ. `keeps` if `expr` is a condition that only keeps the rows for which
/// it is true, with nothing but `AND` and `OR` above the list.
fn refuse(expr: &Expr, schema: &DFSchema, keeps: bool) -> Result<()> {
    if let Expr::BinaryExpr(b) = expr
        && matches!(b.op, Operator::And | Operator::Or)
    {
        refuse(&b.left, schema, keeps)?;
        return refuse(&b.right, schema, keeps);
    }
    if let Some(TupleList {
        values,
        items,
        negated,
    }) = tuple_list(expr)
        && !writable(values, &items, schema)?
    {
        let found = differences(values, &items, schema)?;
        if found.list || (found.value && (negated || !keeps)) {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                "a tuple IN list of more than 100 pairs, or with BINARY or \
                 semi-structured values, whose answer depends on a NULL or a \
                 conversion between dates and timestamps",
            ))));
        }
    }
    expr.apply_children(|child| {
        refuse(child, schema, false)?;
        Ok(TreeNodeRecursion::Continue)
    })
    .map(|_| ())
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
fn written_out(expr: &Expr, schema: &DFSchema, time_zone: &str) -> Result<Option<Expr>> {
    let Some(TupleList {
        values,
        items,
        negated,
    }) = tuple_list(expr)
    else {
        return Ok(None);
    };
    // Not written out with a `BOOLEAN` beside a number: its comparisons would then
    // be read pair by pair (`boolean_numbers`), and Snowflake reads each column
    // of the list alike.
    for item in &items {
        for (a, b) in values.iter().zip(*item) {
            if boolean_numbers::mixed(&a.type_of(schema)?, &b.type_of(schema)?) {
                return Ok(None);
            }
        }
    }
    if !writable(values, &items, schema)? {
        return Ok(None);
    }
    let found = differences(values, &items, schema)?;
    if !found.value && !found.list {
        return Ok(None);
    }
    let mut rows = Vec::with_capacity(items.len());
    for item in &items {
        let mut equal = Vec::with_capacity(values.len());
        for (a, b) in values.iter().zip(*item) {
            let (mut a, mut b) = (a.clone(), b.clone());
            meet(&mut [&mut a, &mut b], schema, time_zone)?;
            equal.push(a.eq(b));
        }
        rows.extend(balanced(equal, Expr::and));
    }
    let Some(any) = balanced(rows, Expr::or) else {
        return Ok(Some(lit(false)));
    };
    Ok(Some(if negated { !any } else { any }))
}

/// Makes each `TIMESTAMP_TZ` part of a tuple `IN` list its instant, by which
/// Snowflake compares it: the engine would compare the offsets too.
fn instants(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let Expr::InList(list) = &mut expr else {
        return Ok(Transformed::no(expr));
    };
    if tuple(&list.expr).is_none() {
        return Ok(Transformed::no(expr));
    }
    let mut changed = false;
    for row in std::iter::once(list.expr.as_mut()).chain(&mut list.list) {
        let Expr::ScalarFunction(f) = row else {
            continue;
        };
        for part in &mut f.args {
            if is_timestamp_tz(&part.type_of(schema)?) {
                *part = Expr::Cast(Cast::new(Box::new(std::mem::take(part)), ltz_type()));
                changed = true;
            }
        }
    }
    Ok(Transformed::new_transformed(expr, changed))
}

/// `plan` with those lists written out. It comes after [`crate::typed_texts`],
/// which reads the strings of a list as it was written.
pub(crate) fn rewrite(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let node = map_named(node, |e| e.transform_up(|e| instants(e, &schema)))?.data;
        let condition = match &node {
            LogicalPlan::Filter(filter) => Some(&filter.predicate),
            LogicalPlan::Join(join) => join.filter.as_ref(),
            _ => None,
        };
        node.apply_expressions(|e| {
            refuse(e, &schema, condition == Some(e))?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        map_named(node, |e| {
            e.transform_up(|e| {
                Ok(match written_out(&e, &schema, time_zone)? {
                    Some(written) => Transformed::yes(written),
                    None => Transformed::no(e),
                })
            })
        })
    })
    .map(|t| t.data)
}
