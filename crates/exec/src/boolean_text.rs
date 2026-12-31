//! A `BOOLEAN` compared with a string (#768).
//!
//! The value that decides a comparison says how the other is read (recorded on
//! Snowflake 2026-12-26, `crates/service/tests/it/boolean_comparisons.rs`): after
//! a `BOOLEAN`, a string is one of the words of a boolean (`100037` if it is
//! none), and after a string, a `BOOLEAN` is its text, so `'abc' = b` is FALSE.
//! The engine compares neither pair.

use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, NullEquality};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Cast, InSubquery, SetComparison};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{Expr, LogicalPlan, LogicalPlanBuilder, Operator, Subquery};

use crate::comparisons::{is_comparison, typed};
use crate::ltz::input_schema;
use crate::to_boolean;

/// Whether `error` is the engine's refusal of an `IS DISTINCT FROM` between the
/// two, which it types before it asks a planner: `variant::plan_again` then
/// writes it in a form that it asks about.
pub(crate) fn about(error: &DataFusionError) -> bool {
    let text = error.to_string();
    let compared = ["Utf8", "Int", "Float", "Decimal128"];
    text.contains("DISTINCT FROM")
        && text.contains("Boolean")
        && compared.iter().any(|ty| text.contains(ty))
}

/// `value`, of the type `to`, as `first`, the type that decides, reads it;
/// `None` where it is left as it is.
fn read_as(first: &DataType, value: &Expr, to: &DataType) -> Option<Expr> {
    if *first == DataType::Boolean && to.is_string() {
        Some(to_boolean::words(value.clone(), false))
    } else if first.is_string() && *to == DataType::Boolean {
        let value = Box::new(value.clone());
        Some(Expr::Cast(Cast::new(value, DataType::Utf8)))
    } else {
        None
    }
}

/// [`typed`], or `NOT`, `AND` or `OR`, which give a `BOOLEAN` whatever they are
/// over.
fn known(expr: &Expr) -> bool {
    match expr {
        Expr::Not(_) => true,
        Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or) => true,
        other => typed(other),
    }
}

/// [`known`] for the value that decides, which can also be a comparison or a
/// test for `NULL`: Snowflake refuses one of those behind a string, `'abc' =
/// (x > 1)` (recorded 2026-12-31).
fn deciding(expr: &Expr) -> bool {
    match expr {
        Expr::IsNull(_) | Expr::IsNotNull(_) => true,
        Expr::BinaryExpr(b) if is_comparison(b.op) => true,
        other => known(other),
    }
}

/// Reads `value` as `first` does, and whether that changed it.
pub(crate) fn pair(first: &Expr, value: &mut Expr, schema: &DFSchema) -> Result<bool> {
    if !(deciding(first) && known(value)) {
        return Ok(false);
    }
    let read = read_as(&first.type_of(schema)?, value, &value.type_of(schema)?);
    Ok(read.map(|read| *value = read).is_some())
}

/// `query`, whose only column is compared with `first`, with that column as
/// `first` reads it; `None` where it is left as it is.
fn column(first: &Expr, query: &Subquery, schema: &DFSchema) -> Result<Option<Subquery>> {
    let plan = query.subquery.as_ref();
    let only = Expr::Column(plan.schema().columns()[0].clone());
    let to = plan.schema().field(0).data_type();
    let Some(read) = read_as(&first.type_of(schema)?, &only, to) else {
        return Ok(None);
    };
    let name = plan.schema().field(0).name().clone();
    let plan = LogicalPlanBuilder::from(plan.clone())
        .project(vec![read.alias(name)])?
        .build()?;
    Ok(Some(Subquery {
        subquery: Arc::new(plan),
        ..query.clone()
    }))
}

/// `expr` itself with its comparisons read so.
fn expression(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let changed = match &mut expr {
        // The left value decides, whichever of the two is the boolean.
        Expr::BinaryExpr(b) if is_comparison(b.op) => pair(&b.left, &mut b.right, schema)?,
        Expr::Between(b) => {
            let low = pair(&b.expr, &mut b.low, schema)?;
            pair(&b.expr, &mut b.high, schema)? || low
        }
        Expr::InList(l) => {
            let mut changed = false;
            for value in &mut l.list {
                changed |= pair(&l.expr, value, schema)?;
            }
            changed
        }
        Expr::Case(c) => {
            let mut changed = false;
            if let Some(value) = &c.expr {
                for (when, _) in &mut c.when_then_expr {
                    changed |= pair(value, when, schema)?;
                }
            }
            changed
        }
        Expr::InSubquery(InSubquery { expr, subquery, .. })
        | Expr::SetComparison(SetComparison { expr, subquery, .. }) => {
            let read = column(expr, subquery, schema)?;
            read.map(|read| *subquery = read).is_some()
        }
        _ => false,
    };
    Ok(if changed {
        Transformed::yes(expr)
    } else {
        Transformed::no(expr)
    })
}

/// `plan` with every `BOOLEAN` that is compared with a string read as Snowflake
/// reads it.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|mut node| {
        let schema = input_schema(&node)?;
        let mut joined = false;
        // `EXCEPT` and `INTERSECT` are joins too, of columns as they are.
        if let LogicalPlan::Join(join) = &mut node
            && join.null_equality == NullEquality::NullEqualsNothing
        {
            for (left, right) in &mut join.on {
                joined |= pair(left, right, &schema)?;
            }
        }
        let names = NamePreserver::new(&node);
        let node = node.map_expressions(|expr| {
            let name = names.save(&expr);
            let read = expr.transform_up(|e| expression(e, &schema))?;
            Ok(if read.transformed {
                read.update_data(|e| name.restore(e))
            } else {
                read
            })
        })?;
        Ok(if joined || node.transformed {
            Transformed::yes(node.data.recompute_schema()?)
        } else {
            Transformed::no(node.data)
        })
    })
    .map(|t| t.data)
}
