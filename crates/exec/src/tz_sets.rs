//! Set operations that mix a `TIMESTAMP_TZ` with a `TIMESTAMP_LTZ`, a
//! `TIMESTAMP_NTZ`, a `DATE` or a string (recorded on Snowflake 2026-12-27,
//! #918).
//!
//! The result is a `TIMESTAMP_TZ` of the largest scale among the timestamps, and
//! the other values are converted as `::TIMESTAMP_TZ` converts them. Only the
//! branches of a chain of one `UNION` operator are converted together; a set
//! operation further in gets its own types first. The plan has lost the
//! parentheses, so `(a UNION ALL b) UNION ALL c` counts as the chain unless the
//! statement is planned again ([`crate::set_types`]). Reading the
//! branches from the left, the first timestamp has to be the `TIMESTAMP_TZ`:
//! after a `TIMESTAMP_LTZ` or `TIMESTAMP_NTZ` it fails with `001790`.

use std::cell::RefCell;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::tree_node::Transformed;
use datafusion::common::{Column, DFSchema, ScalarValue};
use datafusion::error::Result;
use datafusion::logical_expr::{
    Distinct, Expr, Join, LogicalPlan, Projection, ScalarUDF, Union, lit,
};

use crate::format_funcs::scale_of;
use crate::instants::{is_ltz, is_ntz, is_ntz_or_ltz};
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::{ltz, mixed_bytes, plan_widths};
use snowmock_sql::BranchColumn;

/// The set operations of `plan` whose first branch isn't the timestamp that they are:
/// the number of its chain, if the statement's text marks it
/// ([`snowmock_sql::wrap_first_branches`]), and how its columns are converted. What
/// reads such a set operation was planned for the branch's type.
pub(crate) fn mistyped(plan: &LogicalPlan) -> Result<Vec<Mistyped>> {
    let mut found = Vec::new();
    roots(plan.clone(), |node, operator| {
        let mut all = Vec::new();
        branches(&node, operator, &mut all);
        let scales = scales(&all)?;
        if let Some(first) = all.first() {
            let mark = marked(first);
            let written = mark.map(|(_, columns)| columns);
            let columns = first.schema().fields().iter().enumerate();
            let columns = columns.map(|(at, field)| {
                let scale = scales.as_ref().and_then(|scales| *scales.get(at)?);
                let own = field.data_type();
                let call = match scale {
                    Some(_) if is_timestamp_tz(own) => None,
                    Some(scale) => Some(format!("{}({{}}, {scale}, false)", timestamp_tz::NAME)),
                    // `INTERSECT` and `EXCEPT` keep the type of the first.
                    None if operator == Operator::Join => None,
                    None => {
                        let types: Vec<_> = all.iter().map(|i| type_within(i, at)).collect();
                        // One further in that is to be a `TIMESTAMP_TZ` comes first.
                        let settled = !types.iter().any(|t| is_timestamp_tz(t));
                        // Beside an untyped `NULL` the engine takes the type of the next.
                        let own = if own.is_null() {
                            node.schema().field(at).data_type()
                        } else {
                            own
                        };
                        let function = settled.then(|| ltz::branch_function(own, types)).flatten();
                        function.map(|function| format!("{function}({{}})"))
                    }
                };
                BranchColumn {
                    name: field.name().clone(),
                    call,
                    missing: written.is_some_and(|written| at >= written),
                }
            });
            let columns: Vec<_> = columns.collect();
            if columns.iter().any(|c| c.call.is_some()) {
                found.push((mark.map(|(number, _)| number), columns));
            }
        }
        Ok(Transformed::no(node))
    })?;
    Ok(found)
}

/// The number of a mistyped chain, and the columns of its first branch.
pub(crate) type Mistyped = (Option<usize>, Vec<BranchColumn>);

/// The number of the chain whose first branch `plan` is, as the text marks it:
/// the branch is the wrapper's `SELECT` itself. A mark further in is another
/// chain's. With it, how many columns the branch has in the text.
fn marked(plan: &LogicalPlan) -> Option<(usize, usize)> {
    let columns = plan.schema().fields().len();
    match plan {
        LogicalPlan::Projection(projection) => match projection.input.as_ref() {
            LogicalPlan::SubqueryAlias(alias) => alias
                .alias
                .table()
                .strip_prefix(snowmock_sql::FIRST_BRANCH)
                .and_then(|number| Some((number.parse().ok()?, columns))),
            // The planner names the columns of a `WITH RECURSIVE` table so, and puts those
            // of a `UNION BY NAME` in order, also over the same chain before a branch.
            LogicalPlan::Projection(_) | LogicalPlan::Union(_) | LogicalPlan::Distinct(_) => {
                marked(&projection.input)
            }
            _ => None,
        },
        LogicalPlan::SubqueryAlias(alias) => {
            match alias.alias.table().strip_prefix(snowmock_sql::FIRST_BRANCH) {
                // A wrapper's `SELECT *` can leave no node of its own.
                Some(number) => Some((number.parse().ok()?, columns)),
                // The planner tells the two sides of a join apart so.
                None => marked(&alias.input),
            }
        }
        LogicalPlan::Distinct(Distinct::All(input)) => marked(input),
        LogicalPlan::Union(union) => marked(union.inputs.first()?),
        _ => None,
    }
}

/// The order of the types that a [`BranchColumn::call`] makes: each is what a chain gets
/// that has it and a lower one.
pub(crate) fn rank(call: &str) -> u8 {
    match call {
        call if call.starts_with(timestamp_tz::NAME) => 2,
        call if call.starts_with(ltz::LTZ_BRANCH) => 1,
        _ => 0,
    }
}

/// Whether what is above each set operation that [`mistyped`] finds to be a
/// `TIMESTAMP_TZ` only passes its columns on.
pub(crate) fn passed_on(plan: &LogicalPlan) -> Result<bool> {
    let found = mistyped(plan)?;
    let mut calls = found
        .iter()
        .flat_map(|(_, columns)| columns.iter().filter_map(|c| c.call.as_deref()));
    if !calls.any(|call| rank(call) == 2) {
        return Ok(true);
    }
    let passes = match plan {
        LogicalPlan::Union(_)
        | LogicalPlan::Distinct(Distinct::All(_))
        | LogicalPlan::Sort(_)
        | LogicalPlan::Limit(_)
        | LogicalPlan::SubqueryAlias(_) => true,
        LogicalPlan::Join(join) => plan_widths::set_operation(join),
        LogicalPlan::Projection(projection) => projection
            .expr
            .iter()
            .all(|expr| matches!(expr.clone().unalias(), Expr::Column(_))),
        _ => false,
    };
    if !passes {
        return Ok(false);
    }
    for input in plan.inputs() {
        if !passed_on(input)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `plan` with the branches of such set operations converted.
pub(crate) fn rewrite(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    let cast = Arc::new(timestamp_tz::function(time_zone));
    roots(plan, |node, operator| converted(node, operator, &cast))
}

/// `plan` with `f` over the root of each chain of set operations, from the inside
/// out.
fn roots(
    plan: LogicalPlan,
    mut f: impl FnMut(LogicalPlan, Operator) -> Result<Transformed<LogicalPlan>>,
) -> Result<LogicalPlan> {
    // A branch of another type changes the schemas above it.
    let mut changed = false;
    // What the nodes above the one that is visited say about it.
    let above = RefCell::new(Vec::<Above>::new());
    plan.transform_down_up_with_subqueries(
        |node| {
            let mut above = above.borrow_mut();
            let frame = Above::of(&node, above.last_mut());
            above.push(frame);
            Ok(Transformed::no(node))
        },
        |node| {
            let inner = above.borrow_mut().pop().is_some_and(|frame| frame.inner);
            let node = match operator(&node) {
                Some(operator) if !inner => f(node, operator)?,
                _ => Transformed::no(node),
            };
            changed |= node.transformed;
            if !changed {
                return Ok(node);
            }
            match node.data {
                // The engine keeps the types that a `UNION` had.
                LogicalPlan::Union(union) => Union::try_new_with_loose_types(union.inputs)
                    .map(|u| Transformed::yes(LogicalPlan::Union(u))),
                other => other.recompute_schema().map(Transformed::yes),
            }
        },
    )
    .map(|t| t.data)
}

/// A node above the one that is visited.
struct Above {
    /// A `DISTINCT` that makes the `UNION ALL` under it a `UNION`.
    distinct: bool,
    /// The operator of the chain that the first input goes on with.
    chains: Option<Operator>,
    /// An `INTERSECT` or `EXCEPT`, over whose first input the planner puts a
    /// `DISTINCT` of its own.
    join: bool,
    /// How many inputs were visited.
    seen: usize,
    /// Its set operation is converted by a node above, or is none of its own.
    inner: bool,
}

impl Above {
    fn of(node: &LogicalPlan, parent: Option<&mut Above>) -> Self {
        let (first, under_distinct, chains, after_join) = match parent {
            Some(parent) => {
                let first = parent.seen == 0;
                parent.seen += 1;
                (first, parent.distinct, parent.chains, parent.join && first)
            }
            None => (false, false, None, false),
        };
        let distinct = matches!(node, LogicalPlan::Distinct(Distinct::All(_)));
        let union = matches!(node, LogicalPlan::Union(_));
        // The planner's `DISTINCT` is no `UNION`.
        let planned = distinct && after_join;
        Self {
            distinct: distinct && !planned,
            chains: union.then_some(if under_distinct {
                Operator::Union
            } else {
                Operator::UnionAll
            }),
            join: matches!(node, LogicalPlan::Join(join) if plan_widths::set_operation(join)),
            seen: 0,
            // Under a `DISTINCT` a `UNION ALL` is part of its `UNION`.
            inner: planned
                || union && under_distinct
                || first && chains.is_some() && chains == operator(node),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    UnionAll,
    Union,
    /// `INTERSECT`, `EXCEPT` or `MINUS`.
    Join,
}

fn operator(node: &LogicalPlan) -> Option<Operator> {
    match node {
        LogicalPlan::Union(_) => Some(Operator::UnionAll),
        LogicalPlan::Distinct(Distinct::All(input))
            if matches!(input.as_ref(), LogicalPlan::Union(_)) =>
        {
            Some(Operator::Union)
        }
        LogicalPlan::Join(join) if plan_widths::set_operation(join) => Some(Operator::Join),
        _ => None,
    }
}

/// The branches that `node` converts together, from the left: those of a chain of
/// one `UNION` operator, which the engine nests two by two. Any other set operation
/// further in is a branch of its own, computed with its own types. `INTERSECT` and
/// `EXCEPT` take two at a time (all recorded 2026-12-27).
fn branches<'a>(node: &'a LogicalPlan, of: Operator, all: &mut Vec<&'a LogicalPlan>) {
    let mut chain = |inputs: &'a [Arc<LogicalPlan>]| {
        for (at, input) in inputs.iter().enumerate() {
            if at == 0 && operator(input) == Some(of) {
                branches(input, of, all);
            } else {
                all.push(input);
            }
        }
    };
    match node {
        LogicalPlan::Union(union) => chain(&union.inputs),
        LogicalPlan::Distinct(Distinct::All(input)) => {
            if let LogicalPlan::Union(union) = input.as_ref() {
                chain(&union.inputs);
            }
        }
        LogicalPlan::Join(join) => {
            all.push(operand(&join.left));
            all.push(&join.right);
        }
        _ => {}
    }
}

/// The left side of an `INTERSECT` or `EXCEPT` without the `DISTINCT` that the
/// planner puts over it.
fn operand(left: &LogicalPlan) -> &LogicalPlan {
    match left {
        LogicalPlan::Distinct(Distinct::All(input)) => input,
        other => other,
    }
}

/// The column `at` of `input`.
fn column(input: &LogicalPlan, at: usize) -> Expr {
    let (qualifier, field) = input.schema().qualified_field(at);
    Expr::Column(Column::new(qualifier.cloned(), field.name()))
}

/// [`column`] to name its type in an error: of a set operation that says another type than
/// it has ([`type_within`]), a value of that.
fn typed_column(input: &LogicalPlan, at: usize) -> Result<Expr> {
    let ty = type_within(input, at);
    if ty == input.schema().field(at).data_type() {
        return Ok(column(input, at));
    }
    Ok(Expr::Literal(ScalarValue::try_new_null(ty)?, None))
}

/// The order of the types in which a set operation settles on one.
fn height(ty: &DataType) -> u8 {
    match ty {
        ty if is_timestamp_tz(ty) => 3,
        ty if is_ltz(ty) => 2,
        ty if is_ntz(ty) => 1,
        _ => 0,
    }
}

/// The type of column `at` of `input`. A set operation says that of its first
/// branch until the engine has coerced them, so of one that mixes types this is
/// the timestamp among them.
fn type_of(input: &LogicalPlan, at: usize) -> &DataType {
    let own = input.schema().field(at).data_type();
    let inputs: Vec<&LogicalPlan> = match input {
        LogicalPlan::Union(union) => union.inputs.iter().map(AsRef::as_ref).collect(),
        LogicalPlan::Distinct(Distinct::All(input)) => vec![input],
        LogicalPlan::SubqueryAlias(alias) => vec![&alias.input],
        _ => Vec::new(),
    };
    inputs.iter().fold(own, |found, input| {
        let other = type_of(input, at);
        if height(other) > height(found) {
            other
        } else {
            found
        }
    })
}

/// [`type_of`], also of a column that comes from a set operation further in through nodes
/// that only pass it on.
fn type_within(input: &LogicalPlan, at: usize) -> &DataType {
    let own = input.schema().field(at).data_type();
    let mut at = at;
    let inputs: Vec<&LogicalPlan> = match input {
        LogicalPlan::Union(union) => union.inputs.iter().map(AsRef::as_ref).collect(),
        LogicalPlan::Distinct(Distinct::All(input)) => vec![input],
        LogicalPlan::SubqueryAlias(alias) => vec![&alias.input],
        LogicalPlan::Filter(filter) => vec![&filter.input],
        LogicalPlan::Sort(sort) => vec![&sort.input],
        LogicalPlan::Limit(limit) => vec![&limit.input],
        LogicalPlan::Projection(projection) => {
            // A column that is only passed on.
            let from = projection.expr.get(at).and_then(|expr| {
                let mut expr = expr;
                while let Expr::Alias(alias) = expr {
                    expr = &alias.expr;
                }
                let column = expr.try_as_col()?;
                projection.input.schema().maybe_index_of_column(column)
            });
            match from {
                Some(from) => {
                    at = from;
                    vec![&projection.input]
                }
                None => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    inputs.iter().fold(own, |found, input| {
        let other = type_within(input, at);
        if height(other) > height(found) {
            other
        } else {
            found
        }
    })
}

/// Whether a value of type `ty` becomes a `TIMESTAMP_TZ` beside one. Other types
/// are the engine's to refuse.
fn converts(ty: &DataType) -> bool {
    is_timestamp_tz(ty)
        || ty.is_string()
        || ty.is_null()
        || *ty == DataType::Date32
        || is_ntz_or_ltz(ty)
}

/// Converts the branches of the set operation `node`.
fn converted(
    node: LogicalPlan,
    of: Operator,
    cast: &Arc<ScalarUDF>,
) -> Result<Transformed<LogicalPlan>> {
    let mut all = Vec::new();
    branches(&node, of, &mut all);
    let Some(scales) = scales(&all)? else {
        return Ok(Transformed::no(node));
    };
    rebuilt(&node, of, &scales, cast).map(Transformed::yes)
}

/// The scale of the result for each column of `all` that becomes a
/// `TIMESTAMP_TZ`, or `None` if no branch has to be converted.
fn scales(all: &[&LogicalPlan]) -> Result<Option<Vec<Option<u8>>>> {
    let Some(columns) = all.first().map(|i| i.schema().fields().len()) else {
        return Ok(None);
    };
    let mut scales = vec![None; columns];
    let mut needed = false;
    for (at, scale) in scales.iter_mut().enumerate() {
        let Some(tz) = all.iter().find(|i| is_timestamp_tz(type_of(i, at))) else {
            continue;
        };
        let timestamp = |i: &&&LogicalPlan| {
            let ty = type_of(i, at);
            is_timestamp_tz(ty) || is_ntz_or_ltz(ty)
        };
        // One further in can still have the type of its first branch.
        let within = |i: &&&LogicalPlan| {
            let ty = type_within(i, at);
            is_timestamp_tz(ty) || is_ntz_or_ltz(ty)
        };
        if let Some(first) = all.iter().find(within)
            && !is_timestamp_tz(type_within(first, at))
        {
            return Err(mixed_bytes::unlike_columns(
                (&typed_column(first, at)?, first.schema()),
                (&typed_column(tz, at)?, tz.schema()),
            )?);
        }
        needed |= all.iter().any(|i| {
            let ty = type_of(i, at);
            !is_timestamp_tz(ty) && converts(ty)
        });
        *scale = all
            .iter()
            .filter(timestamp)
            .map(|i| scale_of(i.schema().field(at)))
            .max();
    }
    Ok(needed.then_some(scales))
}

/// `node` with the columns of its branches that `scales` names converted.
fn rebuilt(
    node: &LogicalPlan,
    of: Operator,
    scales: &[Option<u8>],
    cast: &Arc<ScalarUDF>,
) -> Result<LogicalPlan> {
    let branch = |input: &LogicalPlan| converted_branch(input, scales, cast).map(Arc::new);
    let chain = |union: &Union| {
        let inputs = union.inputs.iter().enumerate().map(|(at, input)| {
            if at == 0 && operator(input) == Some(of) {
                rebuilt(input, of, scales, cast).map(Arc::new)
            } else {
                branch(input)
            }
        });
        Union::try_new_with_loose_types(inputs.collect::<Result<_>>()?).map(LogicalPlan::Union)
    };
    Ok(match node {
        LogicalPlan::Union(union) => chain(union)?,
        LogicalPlan::Distinct(Distinct::All(input)) => match input.as_ref() {
            LogicalPlan::Union(union) => {
                LogicalPlan::Distinct(Distinct::All(Arc::new(chain(union)?)))
            }
            _ => node.clone(),
        },
        LogicalPlan::Join(join) => {
            let left = match join.left.as_ref() {
                LogicalPlan::Distinct(Distinct::All(input)) => {
                    Arc::new(LogicalPlan::Distinct(Distinct::All(branch(input)?)))
                }
                other => branch(other)?,
            };
            let join = Join {
                left,
                right: branch(&join.right)?,
                ..join.clone()
            };
            LogicalPlan::Join(join).recompute_schema()?
        }
        other => other.clone(),
    })
}

fn converted_branch(
    input: &LogicalPlan,
    scales: &[Option<u8>],
    cast: &Arc<ScalarUDF>,
) -> Result<LogicalPlan> {
    let schema: &DFSchema = input.schema();
    let mut changed = false;
    let exprs = scales
        .iter()
        .enumerate()
        .map(|(at, scale)| {
            let value = column(input, at);
            let (qualifier, field) = schema.qualified_field(at);
            let Some(scale) = scale else {
                return value;
            };
            let ty = type_of(input, at);
            if is_timestamp_tz(ty) || !converts(ty) {
                return value;
            }
            changed = true;
            let args = vec![value, lit(i64::from(*scale)), lit(false)];
            cast.call(args)
                .alias_qualified(qualifier.cloned(), field.name())
        })
        .collect();
    Ok(if changed {
        LogicalPlan::Projection(Projection::try_new(exprs, Arc::new(input.clone()))?)
    } else {
        input.clone()
    })
}
