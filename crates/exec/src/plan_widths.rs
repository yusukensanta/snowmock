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
//! The number columns of set operations ([`crate::set_numbers`]) and the
//! lengths and nullability of recursive CTEs' columns
//! ([`crate::recursive_types`]) are typed by the same walk.

use std::sync::Arc;

use arrow::datatypes::Field;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, DFSchemaRef, JoinType, NullEquality};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Alias, WindowFunction};
use datafusion::logical_expr::{
    Cast, Expr, Join, LogicalPlan, Projection, Union, Window, WindowFunctionDefinition,
};

use crate::instants::is_temporal;
use crate::ltz::{input_schema, map_named};
use crate::widths::{self, Rule, Width};
use crate::{outer_refs, recursive_types, set_numbers};

/// `plan` with each set operation's columns, and each `LAG` and `LEAD`, as
/// wide as its widest branch, and each recursive CTE's columns typed.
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
    let plan = set_numbers::flatten(plan)?;
    outer_refs::transform_up(plan, |node| {
        Ok(Transformed::yes(
            match retagged(set_numbers::as_texts(node)?)?.recompute_schema()? {
                LogicalPlan::Union(union) => {
                    let union = set_numbers::union(union)?;
                    LogicalPlan::Union(Union {
                        schema: widened(&union.schema, |i| {
                            union
                                .inputs
                                .iter()
                                .map(|p| p.schema().field(i).as_ref())
                                .collect()
                        })?,
                        inputs: union.inputs,
                    })
                }
                LogicalPlan::Values(values) => LogicalPlan::Values(set_numbers::values(values)),
                LogicalPlan::Join(join) if set_operation(&join) => {
                    let join = set_numbers::join(join)?;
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
                    LogicalPlan::RecursiveQuery(recursive_types::typed(&tag, query)?)
                }
                other => other,
            },
        ))
    })
    .map(|t| t.data)
}

/// `node`, over inputs already widened, with the scales of its conditionals
/// read again ([`widths::retagged`]).
fn retagged(node: LogicalPlan) -> Result<LogicalPlan> {
    // Every node: a scalar subquery gives a time to a node whose inputs have
    // none.
    let schema = input_schema(&node)?;
    map_named(node, |e| e.transform_up(|e| widths::retagged(e, &schema))).map(|t| t.data)
}

/// `plan` with the branches of its `UNION`s cast to the type of a time or
/// timestamp column whose scale is known, and with that scale. The casts that
/// the engine would add have none, so that such a branch (a `NULL`, a `DATE`)
/// would count as `TIMESTAMP_NTZ(9)`.
pub(crate) fn branches_cast(plan: LogicalPlan) -> Result<LogicalPlan> {
    let tag = Arc::new(widths::tag_function());
    plan.transform_up_with_subqueries(|node| {
        let LogicalPlan::Union(Union { inputs, schema }) = node else {
            return Ok(Transformed::no(node));
        };
        let scales: Vec<_> = schema
            .fields()
            .iter()
            .enumerate()
            .map(|(i, to)| {
                let branches: Vec<_> = inputs
                    .iter()
                    .map(|p| p.schema().field(i).as_ref())
                    .collect();
                is_temporal(to.data_type())
                    .then(|| common(to, &branches))
                    .flatten()
                    .flatten()
            })
            .collect();
        let inputs = inputs
            .into_iter()
            .map(|input| {
                let mut cast = false;
                let columns = input
                    .schema()
                    .iter()
                    .zip(schema.fields().iter().zip(&scales))
                    .map(|(from, (to, scale))| {
                        let column = Expr::from(from);
                        if from.1.data_type() == to.data_type() || scale.is_none() {
                            return column;
                        }
                        cast = true;
                        let (qualifier, field) = from;
                        let column =
                            Expr::Cast(Cast::new(Box::new(column), to.data_type().clone()));
                        widths::tag(&tag, column, *scale)
                            .alias_qualified(qualifier.cloned(), field.name())
                    })
                    .collect();
                Ok(if cast {
                    Arc::new(LogicalPlan::Projection(Projection::try_new(
                        columns, input,
                    )?))
                } else {
                    input
                })
            })
            .collect::<Result<_>>()?;
        Ok(Transformed::yes(LogicalPlan::Union(Union {
            inputs,
            schema,
        })))
    })
    .map(|t| t.data)
}

/// `node`, over inputs already widened, with the lengths and scales that
/// [`widest`] will give its columns, if it is a set operation or has a `LAG` or
/// `LEAD`. Until then the engine gives a column one branch's, which can be
/// narrower than the values.
pub(crate) fn as_wide(node: LogicalPlan) -> Result<LogicalPlan> {
    Ok(match node {
        LogicalPlan::Union(union) => LogicalPlan::Union(Union {
            schema: widened(&union.schema, |i| {
                let inputs = union.inputs.iter();
                inputs.map(|p| p.schema().field(i).as_ref()).collect()
            })?,
            inputs: union.inputs,
        }),
        LogicalPlan::Join(join) if set_operation(&join) => {
            let schema = widened(&join.schema, |i| {
                let (left, right) = (join.left.schema(), join.right.schema());
                vec![left.field(i).as_ref(), right.field(i).as_ref()]
            })?;
            LogicalPlan::Join(Join { schema, ..join })
        }
        LogicalPlan::Window(window) => LogicalPlan::Window(window_widened(window)?),
        other => other,
    })
}

/// Whether `node` is one this pass rewrites.
fn touched(node: &LogicalPlan) -> bool {
    match node {
        LogicalPlan::Union(_) | LogicalPlan::Window(_) | LogicalPlan::RecursiveQuery(_) => true,
        LogicalPlan::Join(join) => set_operation(join),
        LogicalPlan::Values(values) => set_numbers::casts_floats(values),
        _ => false,
    }
}

/// Whether `join` is an `INTERSECT` or `EXCEPT`: the SQL planner makes them
/// semi and anti joins of every column, with NULLs equal. Subqueries become
/// such joins only later, when the plan is optimised.
pub(crate) fn set_operation(join: &Join) -> bool {
    matches!(join.join_type, JoinType::LeftSemi | JoinType::LeftAnti)
        && join.null_equality == NullEquality::NullEqualsNull
        && join.filter.is_none()
        && join.left.schema().fields().len() == join.right.schema().fields().len()
        && join.on.len() == join.left.schema().fields().len()
}

/// The length or scale of `field`, a column of a set operation over `branches`;
/// `None` if no branch records one. They all have the default one then, and
/// recording it for the column alone would give the engine's plan of the node a
/// schema its branches don't have.
#[allow(clippy::option_option)]
fn common(field: &Field, branches: &[&Field]) -> Option<Option<Width>> {
    if branches.iter().all(|f| !widths::recorded(f)) {
        return None;
    }
    // Text that becomes a time or timestamp has no scale of its own (recorded
    // 2026-12-26): `t3 UNION ALL '01:02:05'` is `TIME(3)`.
    let moment = is_temporal(field.data_type());
    let width = |branch: &&Field| match Width::of_field(branch) {
        Width::Text(_) if moment => Width::Null,
        width => width,
    };
    let widths: Vec<_> = branches.iter().map(width).collect();
    // Without a common width, no branch's length or scale stands.
    Some(widths::widest(&widths, Rule::Union))
}

/// `schema` with column `i` as wide as the widest of `branches(i)`.
fn widened<'a>(
    schema: &DFSchemaRef,
    branches: impl Fn(usize) -> Vec<&'a Field>,
) -> Result<DFSchemaRef> {
    let fields = schema
        .iter()
        .enumerate()
        .map(|(i, (qualifier, field))| {
            let branches = branches(i);
            let field = match common(field, &branches) {
                Some(width) => widths::field_with(field, width),
                None => field.as_ref().clone(),
            };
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
        // Beside a written `NULL` a text is as long as can be, as in a conditional; one
        // with a type of its own has that type's length (recorded 2027-01-02).
        let rule = match default {
            Expr::Literal(null, _) if null.is_null() => Rule::Conditional,
            _ => Rule::Union,
        };
        if let Some((_, field)) = fields.get_mut(offset + j) {
            *field = Arc::new(widths::field_with(field, widths::widest(&widths, rule)));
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
