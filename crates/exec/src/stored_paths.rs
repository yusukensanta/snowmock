//! `payload:type::VARCHAR(2)` over a stored column, which Snowflake answers
//! with the whole value in a column of length 2 (recorded 2026-12-26, #721).
//!
//! It doesn't check the length of a string, a number or a boolean that a path
//! reads from a column of a table: directly, or through subqueries, `WITH`,
//! joins and filters. It does of a whole column, of an object or an array, of a
//! value that was parsed or built, and behind a `UNION` or `DISTINCT`. So the casts that are
//! such are marked here, before `VARIANT` paths become text, and all others
//! stay as they are.

use datafusion::common::Column;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::datasource::source_as_provider;
use datafusion::error::Result;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{Expr, JoinType, LogicalPlan, lit};

use crate::sized;
use crate::table::SnowTable;

/// `plan` with the casts of paths into stored columns marked.
pub(crate) fn mark(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let read: Vec<(Column, bool)> = node.inputs().into_iter().flat_map(columns).collect();
        let stored = |column: &Column| {
            read.iter().any(|(known, stored)| {
                *stored
                    && known.name == column.name
                    && (column.relation.is_none() || known.relation == column.relation)
            })
        };
        let names = NamePreserver::new(&node);
        node.map_expressions(|expr| {
            let name = names.save(&expr);
            let marked = expr.transform_up(|e| Ok(marked(e, &stored)))?;
            Ok(marked.update_data(|e| name.restore(e)))
        })
    })
    .map(|t| t.data)
}

/// Whether the column at `at` of `plan` is a marked cast and nothing else, also
/// through aliases, subqueries, filters and sorts. Anything computed from one,
/// as `COALESCE` with a default, is another value.
pub(crate) fn is_cast(plan: &LogicalPlan, at: usize) -> bool {
    match plan {
        LogicalPlan::Projection(projection) => {
            projection
                .expr
                .get(at)
                .is_some_and(|expr| match expr.clone().unalias() {
                    Expr::Column(column) => projection
                        .input
                        .schema()
                        .maybe_index_of_column(&column)
                        .is_some_and(|at| is_cast(&projection.input, at)),
                    Expr::ScalarFunction(f) => {
                        f.func.name() == "snowmock_cast_varchar"
                            && f.args.get(2) == Some(&lit(sized::STORED_PATH))
                    }
                    _ => false,
                })
        }
        LogicalPlan::SubqueryAlias(alias) => is_cast(&alias.input, at),
        LogicalPlan::Filter(filter) => is_cast(&filter.input, at),
        LogicalPlan::Sort(sort) => is_cast(&sort.input, at),
        LogicalPlan::Limit(limit) => is_cast(&limit.input, at),
        _ => false,
    }
}

/// `expr`, with the mark if it is a sized cast of a path into a stored column.
fn marked(expr: Expr, stored: &dyn Fn(&Column) -> bool) -> Transformed<Expr> {
    match expr {
        Expr::ScalarFunction(mut f)
            if f.func.name() == "snowmock_cast_varchar"
                && f.args.first().is_some_and(|value| is_path(value, stored))
                && f.args.get(2) == Some(&lit(false)) =>
        {
            f.args[2] = lit(sized::STORED_PATH);
            Transformed::yes(Expr::ScalarFunction(f))
        }
        other => Transformed::no(other),
    }
}

/// Whether `expr` is a path, or a path of a path, into a stored column.
fn is_path(expr: &Expr, stored: &dyn Fn(&Column) -> bool) -> bool {
    let Expr::ScalarFunction(ScalarFunction { func, args }) = expr else {
        return false;
    };
    matches!(func.name(), "get" | "get_path")
        && match args.first() {
            Some(Expr::Column(column)) => stored(column),
            Some(inner) => is_path(inner, stored),
            None => false,
        }
}

/// The columns of `plan`, each with whether it is a table's as stored.
fn columns(plan: &LogicalPlan) -> Vec<(Column, bool)> {
    let stored: Vec<bool> = match plan {
        LogicalPlan::TableScan(scan) => {
            let table = source_as_provider(&scan.source).is_ok_and(|p| p.is::<SnowTable>());
            vec![table; scan.projected_schema.fields().len()]
        }
        LogicalPlan::SubqueryAlias(alias) => flags(&alias.input),
        LogicalPlan::Filter(filter) => flags(&filter.input),
        LogicalPlan::Limit(limit) => flags(&limit.input),
        LogicalPlan::Repartition(repartition) => flags(&repartition.input),
        // The columns that a window function adds are none of them.
        LogicalPlan::Window(window) => flags(&window.input),
        LogicalPlan::Projection(projection) => {
            let input = columns(&projection.input);
            let schema = projection.input.schema();
            projection
                .expr
                .iter()
                .map(|e| match e.clone().unalias() {
                    Expr::Column(column) => schema
                        .maybe_index_of_column(&column)
                        .is_some_and(|at| input[at].1),
                    _ => false,
                })
                .collect()
        }
        LogicalPlan::Join(join) => match join.join_type {
            JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full => {
                let mut both = flags(&join.left);
                both.extend(flags(&join.right));
                both
            }
            JoinType::LeftSemi | JoinType::LeftAnti => flags(&join.left),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    plan.schema()
        .columns()
        .into_iter()
        .enumerate()
        .map(|(at, column)| (column, stored.get(at).copied().unwrap_or(false)))
        .collect()
}

fn flags(plan: &LogicalPlan) -> Vec<bool> {
    columns(plan)
        .into_iter()
        .map(|(_, stored)| stored)
        .collect()
}
