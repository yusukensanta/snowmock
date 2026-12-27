//! Lets a `FLATTEN` read the row beside it, and a `SPLIT_TO_TABLE`, which is
//! written the same way.
//!
//! `snowmock_sql` writes `FROM t, LATERAL FLATTEN(INPUT => t.v)` as a lateral
//! subquery that unnests lists made from `t.v` ([`super::flatten`]). The
//! engine plans such a subquery, as a join whose right side refers to the
//! left one's row, but can't run it. That right side is always the same
//! chain here: projections and an unnest over a relation of one row. So
//! [`decorrelate`] puts the join's left side in the place of that one row and
//! lets every left column pass through the chain: each left row is then
//! unnested into its own rows, which is what the join meant.
//!
//! A row whose value gives no rows disappears, as from an inner join; `OUTER
//! => TRUE` makes `snowmock_flatten` give it one row of NULLs instead. Only a
//! comma, `CROSS JOIN` or `INNER JOIN` is written this way; another kind of
//! join with a `FLATTEN` is refused. Where other joins stand between the
//! `FLATTEN` and the row it reads, [`rotated`] first takes them in another
//! order.
//!
//! A subquery that computes one row from the row beside it, without a table
//! (`LATERAL (SELECT t.a + 1 AS x)`), is the same chain without the unnest.
//!
//! In a subquery of an expression, `(SELECT COUNT(*) FROM TABLE(FLATTEN(t.v)))`,
//! a `FLATTEN` can't read the outer row of a table on Snowflake either
//! (`002031`, recorded 2026-12-25).

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, TableReference};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{Expr, Join, JoinType, LogicalPlan, LogicalPlanBuilder, Subquery};
use snowmock_core::SfError;

use super::gives_lists;

fn refused(what: &str) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::not_supported(what)))
}

/// Whether an expression of `plan` or of a plan under it calls
/// `snowmock_flatten` or a split.
fn flattens(plan: &LogicalPlan) -> Result<bool> {
    any_flatten(plan, |_| true)
}

/// Whether one of them reads a row of a plan around `plan`.
fn reads_outside(plan: &LogicalPlan) -> Result<bool> {
    any_flatten(plan, |f| f.args.iter().any(Expr::contains_outer))
}

fn any_flatten(plan: &LogicalPlan, which: impl Fn(&ScalarFunction) -> bool) -> Result<bool> {
    let mut found = false;
    plan.apply(|node| {
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                found |=
                    matches!(e, Expr::ScalarFunction(f) if gives_lists(f.func.name()) && which(f));
                Ok(TreeNodeRecursion::Continue)
            })
        })?;
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// The lateral subquery that is one side of a join, and the name it has
/// there.
fn subquery_of(side: &LogicalPlan) -> Option<(Option<TableReference>, &Subquery)> {
    let (alias, inner) = match side {
        LogicalPlan::SubqueryAlias(alias) => (Some(alias.alias.clone()), alias.input.as_ref()),
        other => (None, other),
    };
    match inner {
        LogicalPlan::Subquery(subquery) => Some((alias, subquery)),
        _ => None,
    }
}

/// Whether `plan` only computes values, for one row: `LATERAL (SELECT t.a + 1)`. The
/// call of a table function whose body reads no table is one.
fn is_row(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::EmptyRelation(empty) => empty.produce_one_row,
        LogicalPlan::Projection(projection) => is_row(&projection.input),
        _ => false,
    }
}

/// Whether `plan` reads rows of tables, filters them and computes values from each with
/// the row beside it: `LATERAL (SELECT t.a + u.b FROM u)`. The engine moves a filter
/// on that row to the join, but can't run a `SELECT` list that reads it (#359).
fn is_over_tables(plan: &LogicalPlan) -> Result<bool> {
    let mut node = plan;
    let mut computed = false;
    loop {
        node = match node {
            LogicalPlan::Projection(projection) => {
                computed |= projection.expr.iter().any(Expr::contains_outer);
                &projection.input
            }
            LogicalPlan::Filter(filter) => &filter.input,
            // What is below reads nothing from beside it, and gives rows of its own.
            // A grouping or a window function is left to the engine.
            tables @ (LogicalPlan::SubqueryAlias(_)
            | LogicalPlan::TableScan(_)
            | LogicalPlan::Join(_)) => {
                let reads = tables.exists(|node| Ok(node.contains_outer_reference()))?;
                return Ok(computed && !reads);
            }
            _ => return Ok(false),
        };
    }
}

/// Whether a column of the tables that `chain` reads is called like one of `left`,
/// table and all, so that the two couldn't be told apart in one row.
fn shares_a_name(chain: &LogicalPlan, left: &LogicalPlan) -> bool {
    let mut tables = chain;
    while let LogicalPlan::Projection(_) | LogicalPlan::Filter(_) = tables {
        let Some(input) = tables.inputs().first().copied() else {
            break;
        };
        tables = input;
    }
    let left = left.schema();
    (tables.schema().columns().iter()).any(|column| left.has_column(column))
}

/// The subquery of a `FLATTEN` that is the right side of a join, and the name
/// it has there.
fn flatten_side(right: &LogicalPlan) -> Result<Option<(Option<TableReference>, &LogicalPlan)>> {
    let Some((alias, subquery)) = subquery_of(right) else {
        return Ok(None);
    };
    if subquery.outer_ref_columns.is_empty()
        || !(is_row(&subquery.subquery)
            || flattens(&subquery.subquery)?
            || is_over_tables(&subquery.subquery)?)
    {
        return Ok(None);
    }
    Ok(Some((alias, subquery.subquery.as_ref())))
}

/// `expr` reading the columns of the row beside it as its own input's.
fn inner_columns(expr: Expr) -> Result<Expr> {
    expr.transform(|e| {
        Ok(match e {
            Expr::OuterReferenceColumn(_, column) => Transformed::yes(Expr::Column(column)),
            other => Transformed::no(other),
        })
    })
    .map(|t| t.data)
}

/// `chain` over `left` instead of its one row, with `left`'s columns passed
/// through. `name` is given to the columns of the chain's last projection.
fn over(
    chain: &LogicalPlan,
    left: &Arc<LogicalPlan>,
    passed: &[Column],
    name: Option<&TableReference>,
) -> Result<LogicalPlan> {
    match chain {
        LogicalPlan::EmptyRelation(empty) if empty.produce_one_row => Ok(left.as_ref().clone()),
        LogicalPlan::Projection(projection) => {
            let input = over(&projection.input, left, passed, None)?;
            let mut exprs: Vec<Expr> = passed.iter().cloned().map(Expr::Column).collect();
            for expr in &projection.expr {
                let expr = inner_columns(expr.clone())?;
                exprs.push(match name {
                    Some(name) => {
                        // A column goes by its own name, without its table's.
                        let column = expr.qualified_name().1;
                        expr.unalias().alias_qualified(Some(name.clone()), column)
                    }
                    None => expr,
                });
            }
            LogicalPlanBuilder::from(input).project(exprs)?.build()
        }
        LogicalPlan::Filter(filter) => {
            let input = over(&filter.input, left, passed, None)?;
            let predicate = inner_columns(filter.predicate.clone())?;
            LogicalPlanBuilder::from(input).filter(predicate)?.build()
        }
        // The tables that the chain reads; each row of `left` with each of theirs.
        tables @ (LogicalPlan::SubqueryAlias(_)
        | LogicalPlan::TableScan(_)
        | LogicalPlan::Join(_)) => LogicalPlanBuilder::from(left.as_ref().clone())
            .cross_join(tables.clone())?
            .build(),
        LogicalPlan::Unnest(unnest) => {
            let input = over(&unnest.input, left, passed, None)?;
            LogicalPlanBuilder::from(input)
                .unnest_columns_with_options(unnest.exec_columns.clone(), unnest.options.clone())?
                .build()
        }
        _ => Err(refused("a FLATTEN in this place")),
    }
}

/// Whether every column that `subquery` reads from the row beside it is one,
/// and only one, of `left`.
fn reads_only(subquery: &Subquery, left: &LogicalPlan) -> bool {
    let schema = left.schema();
    subquery.outer_ref_columns.iter().all(|e| match e {
        Expr::OuterReferenceColumn(_, column) => {
            let named = schema.qualified_fields_with_unqualified_name(&column.name);
            schema.has_column(column) && (column.relation.is_some() || named.len() == 1)
        }
        _ => false,
    })
}

/// Whether a `FLATTEN` in the joins of `right` reads a row that is not in
/// them, where the row of a join with `right` can be put beside it.
fn reads_further(right: &LogicalPlan) -> Result<bool> {
    let mut further = false;
    let mut outer = false;
    let mut node = right;
    while let LogicalPlan::Join(join) = node {
        match join.join_type {
            JoinType::Inner => {}
            JoinType::Left => outer = true,
            _ => return Ok(false),
        }
        if flatten_side(&join.right)?.is_some()
            && let Some((_, subquery)) = subquery_of(&join.right)
        {
            further |= !reads_only(subquery, &join.left);
        }
        node = &join.left;
    }
    if flatten_side(node)?.is_some() {
        // Snowflake has no outer join after a lateral view (`001072`).
        return Ok(!outer);
    }
    Ok(further)
}

/// `plan`, which is one or more joins, with `first` joined before the first of
/// their tables.
fn joined_first(first: &LogicalPlan, plan: &LogicalPlan) -> Result<LogicalPlan> {
    match plan {
        LogicalPlan::Join(join) => {
            let mut join = join.clone();
            join.left = Arc::new(joined_first(first, &join.left)?);
            LogicalPlan::Join(join).recompute_schema()
        }
        table => LogicalPlanBuilder::from(first.clone())
            .cross_join(table.clone())?
            .build(),
    }
}

/// `t, LATERAL FLATTEN(…) f JOIN u ON …` joins `f` with `u` first, and that
/// with `t`; `t, u JOIN LATERAL FLATTEN(t.v) f` joins `u` with `f` first. An
/// inner join can be taken before the joins of its right side, so `join`
/// becomes `(t, f) JOIN u` and `(t, u), f`, where `t` is beside the `FLATTEN`.
fn rotated(join: Join) -> Result<Transformed<LogicalPlan>> {
    let inner = join.join_type == JoinType::Inner && join.on.is_empty();
    if !inner || !matches!(*join.right, LogicalPlan::Join(_)) || !reads_further(&join.right)? {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    }
    let plan = joined_first(&join.left, &join.right)?;
    Ok(Transformed::yes(match join.filter {
        Some(filter) => LogicalPlanBuilder::from(plan).filter(filter)?.build()?,
        None => plan,
    }))
}

fn correlated() -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(
        "002031",
        "42601",
        "SQL compilation error:\nUnsupported subquery type cannot be evaluated",
    )))
}

const PLACE: &str =
    "a FLATTEN that reads a table which is not beside it in a comma, CROSS JOIN or INNER JOIN";

fn rewrite(join: Join) -> Result<Transformed<LogicalPlan>> {
    let Some((name, chain)) = flatten_side(&join.right)? else {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    };
    if is_row(chain) {
        let beside = subquery_of(&join.right).is_some_and(|(_, s)| reads_only(s, &join.left));
        let is_plan = matches!(chain, LogicalPlan::Projection(_));
        if join.join_type != JoinType::Inner || !join.on.is_empty() || !beside || !is_plan {
            // The engine refuses it.
            return Ok(Transformed::no(LogicalPlan::Join(join)));
        }
        let passed = join.left.schema().columns();
        let plan = over(chain, &join.left, &passed, name.as_ref())?;
        return Ok(Transformed::yes(match join.filter {
            Some(filter) => LogicalPlanBuilder::from(plan).filter(filter)?.build()?,
            None => plan,
        }));
    }
    if is_over_tables(chain)? {
        let beside = subquery_of(&join.right).is_some_and(|(_, s)| reads_only(s, &join.left));
        if join.join_type != JoinType::Inner
            || !join.on.is_empty()
            || !beside
            || shares_a_name(chain, &join.left)
        {
            // The engine refuses it.
            return Ok(Transformed::no(LogicalPlan::Join(join)));
        }
        let passed = join.left.schema().columns();
        let plan = over(chain, &join.left, &passed, name.as_ref())?;
        return Ok(Transformed::yes(match join.filter {
            Some(filter) => LogicalPlanBuilder::from(plan).filter(filter)?.build()?,
            None => plan,
        }));
    }
    if join.join_type != JoinType::Inner || !join.on.is_empty() || join.filter.is_some() {
        return Err(DataFusionError::External(Box::new(SfError::new(
            "000002",
            "0A000",
            "Unsupported feature 'lateral table function called with OUTER JOIN syntax or a join predicate (ON clause)'.",
        ))));
    }
    // Every row it reads must be the one beside it.
    if subquery_of(&join.right).is_some_and(|(_, subquery)| !reads_only(subquery, &join.left)) {
        return Err(refused(PLACE));
    }
    if !matches!(chain, LogicalPlan::Projection(_)) {
        return Err(refused("a FLATTEN in this place"));
    }
    let passed = join.left.schema().columns();
    over(chain, &join.left, &passed, name.as_ref()).map(Transformed::yes)
}

/// `plan` with each `FLATTEN` that reads the row beside it planned as an
/// unnest of that row.
pub(super) fn decorrelate(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !flattens_anywhere(&plan)? {
        return Ok(plan);
    }
    let plan = plan
        .transform_down_with_subqueries(|node| match node {
            LogicalPlan::Join(join) => rotated(join),
            other => Ok(Transformed::no(other)),
        })?
        .data
        .transform_up_with_subqueries(|node| match node {
            LogicalPlan::Join(join) => rewrite(join),
            other => Ok(Transformed::no(other)),
        })?
        .data;
    // What is left in a subquery of an expression reads the outer row, and
    // anything else a row that is not beside it in a join.
    plan.apply_with_subqueries(|node| {
        node.apply_expressions(|expr| {
            expr.apply(|e| match e {
                Expr::ScalarSubquery(s) if reads_outside(&s.subquery)? => Err(correlated()),
                Expr::Exists(e) if reads_outside(&e.subquery.subquery)? => Err(correlated()),
                Expr::InSubquery(e) if reads_outside(&e.subquery.subquery)? => Err(correlated()),
                _ => Ok(TreeNodeRecursion::Continue),
            })
        })?;
        match node {
            LogicalPlan::Subquery(subquery) if reads_outside(&subquery.subquery)? => {
                Err(refused(PLACE))
            }
            _ => Ok(TreeNodeRecursion::Continue),
        }
    })?;
    Ok(plan)
}

/// Whether an expression of `node` itself calls one of the functions.
fn node_flattens(node: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    node.apply_expressions(|expr| {
        expr.apply(|e| {
            found |= matches!(e, Expr::ScalarFunction(f) if gives_lists(f.func.name()));
            Ok(TreeNodeRecursion::Continue)
        })
    })?;
    Ok(found)
}

fn flattens_anywhere(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found |= match node {
            LogicalPlan::Subquery(subquery) => {
                !subquery.outer_ref_columns.is_empty()
                    && (is_row(&subquery.subquery) || is_over_tables(&subquery.subquery)?)
            }
            // The nodes below are looked at too.
            other => node_flattens(other)?,
        };
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}
