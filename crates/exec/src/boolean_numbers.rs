//! A `BOOLEAN` compared with a number (#1373).
//!
//! Snowflake reads the number as a `BOOLEAN`, whichever side it is on: TRUE if
//! it is not zero, also `NaN` (recorded 2026-12-30,
//! `crates/service/tests/it/boolean_numbers.rs`). In `=`, `<`, `BETWEEN` and a
//! subquery each pair is read by itself; in `IN (…)`, `CASE x WHEN` and
//! `DECODE` one `BOOLEAN` among the values makes all of them one. The engine
//! compares neither. A list of tuples stays refused: Snowflake reads each of
//! its columns alike.

use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, JoinConstraint, NullEquality, ScalarValue};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Between, Case, Cast, InSubquery, SetComparison};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{
    Expr, LogicalPlan, LogicalPlanBuilder, Operator, Subquery, binary_expr, lit,
};

use crate::comparisons::is_comparison;
use crate::ltz::input_schema;
use crate::typing::TypeOf as _;

fn is_number(ty: &DataType) -> bool {
    ty.is_integer() || ty.is_floating() || matches!(ty, DataType::Decimal128(..))
}

/// Whether one of the two is a `BOOLEAN` and the other a number.
pub(crate) fn mixed(a: &DataType, b: &DataType) -> bool {
    (*a == DataType::Boolean && is_number(b)) || (is_number(a) && *b == DataType::Boolean)
}

/// Makes `value`, of the type `ty`, a `BOOLEAN` if it is a number.
pub(crate) fn read(value: &mut Expr, ty: &DataType) {
    if let DataType::Decimal128(precision, scale) = ty {
        // The engine casts no `NUMBER` to a `BOOLEAN`.
        let zero = lit(ScalarValue::Decimal128(Some(0), *precision, *scale));
        *value = binary_expr(value.clone(), Operator::NotEq, zero);
    } else if is_number(ty) {
        *value = Expr::Cast(Cast::new(Box::new(value.clone()), DataType::Boolean));
    }
}

/// Reads the number of a comparison of `left` with `right`, if the other is a
/// `BOOLEAN`, and whether it did.
pub(crate) fn pair(left: &mut Expr, right: &mut Expr, schema: &DFSchema) -> Result<bool> {
    let (a, b) = (left.type_of(schema)?, right.type_of(schema)?);
    if !mixed(&a, &b) {
        return Ok(false);
    }
    read(left, &a);
    read(right, &b);
    Ok(true)
}

/// [`pair`] for the values of one list, which are read alike.
pub(crate) fn list<'a>(
    values: impl IntoIterator<Item = &'a mut Expr>,
    schema: &DFSchema,
) -> Result<bool> {
    let mut typed = Vec::new();
    for value in values {
        let ty = value.type_of(schema)?;
        typed.push((value, ty));
    }
    let has = |found: fn(&DataType) -> bool| typed.iter().any(|(_, ty)| found(ty));
    // A list with a value of a third type is left to what reads that.
    let others = has(|ty| !(*ty == DataType::Boolean || *ty == DataType::Null || is_number(ty)));
    if others || !has(|ty| *ty == DataType::Boolean) || !has(is_number) {
        return Ok(false);
    }
    for (value, ty) in typed {
        read(value, &ty);
    }
    Ok(true)
}

/// The conditions of a `DECODE` with several searches, each a comparison of its
/// value with one of them: one of a `BOOLEAN` makes the others of numbers so.
pub(crate) fn alike<'a>(
    conditions: impl IntoIterator<Item = &'a mut Expr>,
    schema: &DFSchema,
) -> Result<()> {
    let mut pairs = Vec::new();
    for condition in conditions {
        // Another form compares values that are neither.
        let Expr::BinaryExpr(b) = condition else {
            return Ok(());
        };
        pairs.push(&mut b.left);
        pairs.push(&mut b.right);
    }
    list(pairs.into_iter().map(Box::as_mut), schema).map(drop)
}

/// Reads `expr`, or the only column of `query`, whichever is the number.
fn subquery(expr: &mut Expr, query: &mut Subquery, schema: &DFSchema) -> Result<bool> {
    let plan = query.subquery.as_ref();
    let column = plan.schema().field(0);
    let (name, to) = (column.name().clone(), column.data_type().clone());
    let from = expr.type_of(schema)?;
    if !mixed(&from, &to) {
        return Ok(false);
    }
    if is_number(&to) {
        let mut only = Expr::Column(plan.schema().columns()[0].clone());
        read(&mut only, &to);
        let plan = LogicalPlanBuilder::from(plan.clone())
            .project(vec![only.alias(name)])?
            .build()?;
        query.subquery = plan.into();
    } else {
        read(expr, &from);
    }
    Ok(true)
}

/// `value BETWEEN low AND high` as its two comparisons, each read by itself.
fn between(between: &Between, schema: &DFSchema) -> Result<Option<Expr>> {
    let value = between.expr.type_of(schema)?;
    // One with a new value each time can't be written twice.
    if between.expr.is_volatile() {
        return Ok(None);
    }
    if !mixed(&value, &between.low.type_of(schema)?)
        && !mixed(&value, &between.high.type_of(schema)?)
    {
        return Ok(None);
    }
    let compare = |op, bound: &Expr| -> Result<Expr> {
        let (mut value, mut bound) = (between.expr.as_ref().clone(), bound.clone());
        pair(&mut value, &mut bound, schema)?;
        Ok(binary_expr(value, op, bound))
    };
    let within =
        compare(Operator::GtEq, &between.low)?.and(compare(Operator::LtEq, &between.high)?);
    Ok(Some(if between.negated {
        Expr::Not(Box::new(within))
    } else {
        within
    }))
}

/// Reads each condition of a searched `CASE` that is a whole `NUMBER`, such as
/// a `LENGTH`, and whether there was one. The engine casts none to a
/// `BOOLEAN`, and reads its own integers so by itself. Snowflake refuses the
/// `CASE` (`001038`), but runs such a condition on a later clause of a
/// `MERGE`, which is a `CASE` here (recorded 2026-12-31).
fn conditions(case: &mut Case, schema: &DFSchema) -> bool {
    let mut changed = false;
    for (condition, _) in &mut case.when_then_expr {
        // A comparison of types that a later step reads has no type yet.
        if let Ok(ty @ DataType::Decimal128(_, 0)) = condition.type_of(schema) {
            read(condition, &ty);
            changed = true;
        }
    }
    changed
}

/// `expr` itself with its comparisons read so.
fn expression(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let changed = match &mut expr {
        Expr::BinaryExpr(b) if is_comparison(b.op) => pair(&mut b.left, &mut b.right, schema)?,
        Expr::Between(b) => {
            return Ok(match between(b, schema)? {
                Some(read) => Transformed::yes(read),
                None => Transformed::no(expr),
            });
        }
        Expr::InList(l) => list(std::iter::once(l.expr.as_mut()).chain(&mut l.list), schema)?,
        Expr::Case(c) => match &mut c.expr {
            Some(value) => {
                let whens = c.when_then_expr.iter_mut().map(|(when, _)| when.as_mut());
                list(std::iter::once(value.as_mut()).chain(whens), schema)?
            }
            None => conditions(c, schema),
        },
        Expr::InSubquery(InSubquery {
            expr, subquery: q, ..
        })
        | Expr::SetComparison(SetComparison {
            expr, subquery: q, ..
        }) => subquery(expr, q, schema)?,
        _ => false,
    };
    Ok(if changed {
        Transformed::yes(expr)
    } else {
        Transformed::no(expr)
    })
}

/// `plan` with every number that is compared with a `BOOLEAN` read as one.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|mut node| {
        let schema = input_schema(&node)?;
        let mut joined = false;
        // `EXCEPT` and `INTERSECT` are joins too, of columns as they are.
        if let LogicalPlan::Join(join) = &mut node
            && join.join_constraint == JoinConstraint::On
            && join.null_equality == NullEquality::NullEqualsNothing
        {
            for (left, right) in &mut join.on {
                joined |= pair(left, right, &schema)?;
            }
        }
        let names = NamePreserver::new(&node);
        let node = node.map_expressions(|expr| {
            let name = names.save(&expr);
            let done = expr.transform_up(|e| expression(e, &schema))?;
            Ok(if done.transformed {
                done.update_data(|e| name.restore(e))
            } else {
                done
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
