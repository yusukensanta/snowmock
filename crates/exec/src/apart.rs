//! Each written call of `RANDOM()` without a seed, `UUID_STRING()` or `UUIDV7()` in an
//! aggregate, a window function or a scalar subquery has its own values on Snowflake
//! (recorded 2026-12-31). The engine computes two equal aggregates or subqueries once, so
//! [`apart`] and [`subqueries_apart`] number the calls to make them unequal.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, LogicalPlan, ScalarUDF};

use crate::ltz::map_named;
use crate::{null_args, random, uuid_string, uuid_v7};

fn new_call() -> u64 {
    static CALLS: AtomicU64 = AtomicU64::new(1);
    CALLS.fetch_add(1, Ordering::Relaxed)
}

/// `function` without the wrapper of [`null_args`], which changes nothing for a call without
/// arguments and would give two numbers one column name.
fn unwrapped(function: &ScalarUDF) -> &ScalarUDF {
    null_args::wrapped(function).unwrap_or(function)
}

/// The number that the written call in `function` has, if it is one that gives new values.
fn call_of(function: &ScalarUDF) -> Option<u64> {
    let function = unwrapped(function);
    uuid_v7::call_of(function)
        .or_else(|| uuid_string::call_of(function))
        .or_else(|| random::call_of(function))
}

/// `function` as call number `call`, under a name of its own if `named`.
fn numbered(function: &ScalarUDF, call: u64, named: bool) -> Option<ScalarUDF> {
    let function = unwrapped(function);
    uuid_v7::numbered(function, call, named)
        .or_else(|| uuid_string::numbered(function, call, named))
        .or_else(|| random::numbered(function, call, named))
}

/// `expr` with the calls numbered as `number` says for the numbers they have.
fn with_calls(
    expr: Expr,
    named: bool,
    number: &mut dyn FnMut(u64) -> u64,
) -> Result<Transformed<Expr>> {
    expr.transform_up(|mut e| {
        if let Expr::ScalarFunction(f) = &mut e
            && f.args.is_empty()
            && let Some(call) = call_of(&f.func)
            && let Some(one) = numbered(&f.func, number(call), named)
        {
            f.func = Arc::new(one);
            return Ok(Transformed::yes(e));
        }
        Ok(Transformed::no(e))
    })
}

/// Makes the calls in `exprs`, the arguments of an aggregate or a window function, others than
/// those of any other one. They have names of their own too: the engine takes two columns of
/// one name for one.
///
/// In a statement with `copies`, an argument that was written twice, only those of `UUIDV7()`,
/// which is no number, are made others.
pub(crate) fn apart(exprs: &mut [Expr], copies: bool) -> Result<()> {
    for expr in exprs {
        *expr = expr_apart(std::mem::take(expr), copies)?;
    }
    Ok(())
}

fn expr_apart(expr: Expr, copies: bool) -> Result<Expr> {
    let uuids_only = |e: &Expr| matches!(e, Expr::ScalarFunction(f) if uuid_v7::call_of(unwrapped(&f.func)).is_some());
    if copies && !expr.exists(|e| Ok(uuids_only(e)))? {
        return Ok(expr);
    }
    Ok(with_calls(expr, true, &mut |_| new_call())?.data)
}

/// Whether `plan` has a call that [`subqueries_apart`] numbers.
fn any_call(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        node.apply_expressions(|expr| {
            found |= expr.exists(|e| {
                Ok(matches!(e, Expr::ScalarFunction(f)
                    if f.args.is_empty() && call_of(&f.func).is_some()))
            })?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(found)
}

/// `plan` with the calls in each scalar subquery others than those of any other one. A name
/// stays, as the subquery can read the column by it.
pub(crate) fn subqueries_apart(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !any_call(&plan)? {
        return Ok(plan);
    }
    let plan = plan.transform_up_with_subqueries(|node| {
        map_named(node, |expr| {
            expr.transform_up(|mut e| {
                let Expr::ScalarSubquery(sub) = &mut e else {
                    return Ok(Transformed::no(e));
                };
                // Two that were equal in it still are.
                let mut calls = HashMap::new();
                let inner = Arc::unwrap_or_clone(Arc::clone(&sub.subquery));
                let inner = inner.transform_up_with_subqueries(|node| {
                    map_named(node, |e| {
                        with_calls(e, false, &mut |call| {
                            *calls.entry(call).or_insert_with(new_call)
                        })
                    })
                })?;
                sub.subquery = Arc::new(inner.data);
                Ok(Transformed::new_transformed(e, inner.transformed))
            })
        })
    })?;
    Ok(plan.data)
}
