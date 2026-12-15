//! The lengths and scales of plan nodes with several branches: set
//! operations, `LAG` and `LEAD` with a default, and recursive CTEs.
//!
//! The engine builds the fields of a `UNION` from its branches by position and
//! keeps the metadata of only one of them; an `INTERSECT` or `EXCEPT` (planned
//! as a semi or anti join) keeps its left side's, and `LAG` or `LEAD` its
//! first argument's, whatever the default. Snowflake gives each the widest of
//! its branches (recorded in #191 and #177): `t2 UNION ALL t5` over `TIME(2)`
//! and `TIME(5)` columns is `TIME(5)`, and so is `t2 INTERSECT t5`;
//! `LAG(u, 1, 'abcdefghij')` over a `VARCHAR(5)` is `VARCHAR(10)`.
//!
//! [`widest`] rewrites those nodes' schemas after planning ([`crate::widths`]),
//! in subqueries too; their parents rebuild theirs from them, so the types
//! reach the result.
//!
//! A recursive CTE's columns have no length or scale: a recursive step may
//! grow past the anchor's (`v || 'b'`), and the engine requires both terms'
//! fields, metadata included, to be the same. So [`widest`] clears them from
//! the output of both terms.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, DFSchemaRef, JoinType, NullEquality};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Alias, WindowFunction};
use datafusion::logical_expr::{
    Expr, Join, LogicalPlan, Projection, RecursiveQuery, ScalarUDF, Union, Window,
    WindowFunctionDefinition,
};

use crate::widths::{self, Rule, Width};

/// `plan` with each set operation's columns, and each `LAG` and `LEAD`, as
/// wide as its widest branch, and each recursive CTE's columns unsized.
pub(crate) fn widest(plan: LogicalPlan) -> Result<LogicalPlan> {
    // Subqueries in expressions (`IN`, `EXISTS`, scalar) are plans of their
    // own, which the plain walks don't enter.
    let mut any = false;
    plan.apply_with_subqueries(|node| {
        any = touched(node);
        Ok(if any {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    if !any {
        return Ok(plan);
    }
    let tag = Arc::new(widths::tag_function());
    plan.transform_up_with_subqueries(|node| {
        Ok(Transformed::yes(match node.recompute_schema()? {
            LogicalPlan::Union(union) => LogicalPlan::Union(Union {
                schema: widened(&union.schema, |i| {
                    union
                        .inputs
                        .iter()
                        .map(|p| p.schema().field(i).as_ref())
                        .collect()
                })?,
                inputs: union.inputs,
            }),
            LogicalPlan::Join(join) if set_operation(&join) => {
                let schema = widened(&join.schema, |i| {
                    vec![
                        join.left.schema().field(i).as_ref(),
                        join.right.schema().field(i).as_ref(),
                    ]
                })?;
                LogicalPlan::Join(Join { schema, ..join })
            }
            LogicalPlan::Window(window) => LogicalPlan::Window(window_widened(window)?),
            LogicalPlan::RecursiveQuery(query) => {
                LogicalPlan::RecursiveQuery(RecursiveQuery::try_new(
                    query.name,
                    cleared(&tag, query.static_term)?,
                    cleared(&tag, query.recursive_term)?,
                    query.is_distinct,
                )?)
            }
            other => other,
        }))
    })
    .map(|t| t.data)
}

/// Whether `node` is one this pass rewrites.
fn touched(node: &LogicalPlan) -> bool {
    match node {
        LogicalPlan::Union(_) | LogicalPlan::Window(_) | LogicalPlan::RecursiveQuery(_) => true,
        LogicalPlan::Join(join) => set_operation(join),
        _ => false,
    }
}

/// Whether `join` is an `INTERSECT` or `EXCEPT`: the SQL planner makes them
/// semi and anti joins of every column, with NULLs equal. Subqueries become
/// such joins only later, when the plan is optimised.
fn set_operation(join: &Join) -> bool {
    matches!(join.join_type, JoinType::LeftSemi | JoinType::LeftAnti)
        && join.null_equality == NullEquality::NullEqualsNull
        && join.filter.is_none()
        && join.left.schema().fields().len() == join.right.schema().fields().len()
        && join.on.len() == join.left.schema().fields().len()
}

/// `term` with its columns' lengths and scales cleared.
fn cleared(tag: &Arc<ScalarUDF>, term: Arc<LogicalPlan>) -> Result<Arc<LogicalPlan>> {
    let exprs = term
        .schema()
        .iter()
        .map(|(qualifier, field)| {
            let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
            widths::tag(tag, column, None).alias_qualified(qualifier.cloned(), field.name())
        })
        .collect();
    Ok(Arc::new(LogicalPlan::Projection(Projection::try_new(
        exprs, term,
    )?)))
}

/// `schema` with column `i` as wide as the widest of `branches(i)`.
fn widened<'a>(
    schema: &DFSchemaRef,
    branches: impl Fn(usize) -> Vec<&'a arrow::datatypes::Field>,
) -> Result<DFSchemaRef> {
    let fields = schema
        .iter()
        .enumerate()
        .map(|(i, (qualifier, field))| {
            let widths: Vec<_> = branches(i).into_iter().map(Width::of_field).collect();
            // Without a common width, no branch's length or scale stands.
            let field = widths::field_with(field, widths::widest(&widths, Rule::Union));
            (qualifier.cloned(), Arc::new(field))
        })
        .collect();
    Ok(Arc::new(DFSchema::new_with_metadata(
        fields,
        schema.metadata().clone(),
    )?))
}

/// `window` with each `LAG` or `LEAD` that has a default as wide as the wider
/// of its value and its default.
fn window_widened(window: Window) -> Result<Window> {
    let input = window.input.schema();
    let offset = input.fields().len();
    let mut fields: Vec<_> = window
        .schema
        .iter()
        .map(|(q, f)| (q.cloned(), Arc::clone(f)))
        .collect();
    for (j, expr) in window.window_expr.iter().enumerate() {
        let Some([value, _, default, ..]) = shift_args(expr) else {
            continue;
        };
        let widths = [
            Width::of_expr(value, input)?,
            Width::of_expr(default, input)?,
        ];
        if let Some((_, field)) = fields.get_mut(offset + j) {
            *field = Arc::new(widths::field_with(
                field,
                widths::widest(&widths, Rule::Union),
            ));
        }
    }
    Ok(Window {
        schema: Arc::new(DFSchema::new_with_metadata(
            fields,
            window.schema.metadata().clone(),
        )?),
        ..window
    })
}

/// The arguments of a `LAG` or `LEAD` call.
fn shift_args(expr: &Expr) -> Option<&[Expr]> {
    let expr = match expr {
        Expr::Alias(Alias { expr, .. }) => expr,
        other => other,
    };
    let Expr::WindowFunction(f) = expr else {
        return None;
    };
    let WindowFunction { fun, params } = f.as_ref();
    let WindowFunctionDefinition::WindowUDF(udf) = fun else {
        return None;
    };
    matches!(udf.name(), "lag" | "lead").then_some(params.args.as_slice())
}
