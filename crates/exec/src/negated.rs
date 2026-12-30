//! A `NOT` in a condition over `= ANY` or `IN` of a subquery keeps every row for
//! which the comparison isn't `TRUE`, as Snowflake does (#1438). That is the
//! `NOT EXISTS` of the rows that match, not `NOT IN`.
//!
//! And `NULL op ALL (…)` over literal `VALUES` without a `NULL` is `FALSE` on
//! Snowflake, not unknown, so a `NOT` over it keeps the row (#1449).

use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Result, ScalarValue};
use datafusion::logical_expr::expr::{InSubquery, SetComparison, SetQuantifier};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{BinaryExpr, Case, Expr, JoinType, LogicalPlan, Operator, lit};

use crate::iff;

/// The plan with those comparisons of every condition read as `FALSE` where they
/// are unknown: of a `WHERE`, `HAVING`, `QUALIFY` and `JOIN … ON`, and of each
/// `WHEN` and `IFF` wherever it is (#1450).
///
/// Only under `NOT`, and `AND` and `OR` below it: `ALL`, `NOT IN`, a value such
/// as that of a select list, of an argument or of a `CASE` result, and
/// `(x = ANY …) IS NULL` keep the unknown answer (recorded 2026-12-30). Snowflake
/// drops a `CASE` whose condition it finds always true, also from the statistics
/// of a table, and reads its result as the condition around it; snowmock keeps
/// the `CASE`.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|plan| {
        let plan = of_literals(plan)?;
        let names = NamePreserver::new(&plan);
        let whens = plan.map_expressions(|expr| {
            let name = names.save(&expr);
            expr.transform_up(|e| Ok(when_conditions(e)))
                .map(|t| t.update_data(|e| name.restore(e)))
        })?;
        let mut changed = whens.transformed;
        let plan = match whens.data {
            LogicalPlan::Filter(mut filter) => {
                let predicate = two_valued(filter.predicate.clone(), false);
                changed |= predicate != filter.predicate;
                filter.predicate = predicate;
                LogicalPlan::Filter(filter)
            }
            // The engine plans no `IS TRUE` over a correlated subquery in the
            // condition of an outer join, so that stays as it was.
            LogicalPlan::Join(mut join)
                if join.join_type == JoinType::Inner
                    || !join.filter.as_ref().is_some_and(correlated) =>
            {
                let filter = join.filter.clone().map(|f| two_valued(f, false));
                changed |= filter != join.filter;
                join.filter = filter;
                LogicalPlan::Join(join)
            }
            other => other,
        };
        if changed {
            plan.recompute_schema().map(Transformed::yes)
        } else {
            Ok(Transformed::no(plan))
        }
    })
    .map(|t| t.data)
}

/// Whether `expr` has a subquery that reads the row around it.
fn correlated(expr: &Expr) -> bool {
    expr.exists(|e| {
        Ok(matches!(
            e,
            Expr::InSubquery(InSubquery { subquery, .. })
            | Expr::SetComparison(SetComparison { subquery, .. })
                if !subquery.outer_ref_columns.is_empty()
        ))
    })
    .unwrap_or(false)
}

/// A `CASE WHEN`, which `IFF` is too, with its conditions read so.
fn when_conditions(expr: Expr) -> Transformed<Expr> {
    let Expr::Case(mut case) = expr else {
        return Transformed::no(expr);
    };
    let mut changed = false;
    // With an operand, a `WHEN` is a value that is compared with it.
    if case.expr.is_none() {
        for (when, _) in &mut case.when_then_expr {
            let read = two_valued(when.as_ref().clone(), false);
            if read != **when {
                **when = read;
                changed = true;
            }
        }
    }
    Transformed::new_transformed(Expr::Case(case), changed)
}

/// `plan` with each `ALL` over a set of literals, in a filter or a SELECT list,
/// `FALSE` where its left side is `NULL`.
fn of_literals(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !matches!(plan, LogicalPlan::Filter(_) | LogicalPlan::Projection(_)) {
        return Ok(plan);
    }
    let inputs: Vec<LogicalPlan> = plan.inputs().into_iter().cloned().collect();
    let names = NamePreserver::new(&plan);
    let changed = plan.map_expressions(|expr| {
        let name = names.save(&expr);
        let changed = expr.transform_up(|e| {
            let Expr::SetComparison(s) = &e else {
                return Ok(Transformed::no(e));
            };
            // A constant `NULL` stays unknown, as under `= ANY`.
            if s.quantifier != SetQuantifier::All
                || s.expr.column_refs().is_empty()
                || s.expr.is_volatile()
                || inputs
                    .first()
                    .is_some_and(|input| constant_null(&s.expr, input))
                || !s.subquery.outer_ref_columns.is_empty()
                || !literals_without_null(&s.subquery.subquery, 0)
            {
                return Ok(Transformed::no(e));
            }
            // Not a `CASE`, whose result the engine can't always write as a text.
            let present = s.expr.as_ref().clone().is_not_null();
            Ok(Transformed::yes(present.and(e)))
        })?;
        Ok(changed.update_data(|e| name.restore(e)))
    })?;
    if changed.transformed {
        changed.data.recompute_schema()
    } else {
        Ok(changed.data)
    }
}

/// Whether `expr`, over `input`, is a column that is `NULL` whatever the tables hold:
/// that stays unknown, as a written `NULL` does (recorded 2026-12-30).
fn constant_null(expr: &Expr, input: &LogicalPlan) -> bool {
    let mut expr = expr;
    while let Expr::Cast(c) = expr {
        expr = &c.expr;
    }
    match expr {
        Expr::Column(c) => input
            .schema()
            .maybe_index_of_column(c)
            .is_some_and(|at| null_column(input, at)),
        Expr::Alias(a) => constant_null(&a.expr, input),
        Expr::Literal(value, _) => value.is_null(),
        _ => false,
    }
}

/// [`constant_null`] for column `at` of `plan`.
fn null_column(plan: &LogicalPlan, at: usize) -> bool {
    match plan {
        LogicalPlan::Values(v) => v
            .values
            .iter()
            .all(|row| row.get(at).is_some_and(|cell| constant_null(cell, plan))),
        LogicalPlan::Projection(p) => p
            .expr
            .get(at)
            .is_some_and(|expr| constant_null(expr, &p.input)),
        LogicalPlan::SubqueryAlias(_) | LogicalPlan::Filter(_) | LogicalPlan::Sort(_) => {
            matches!(plan.inputs().as_slice(), [input] if null_column(input, at))
        }
        _ => false,
    }
}

/// Whether column `at` of `plan` is that of a `VALUES` of two rows or more, all
/// of them literals and none `NULL`.
fn literals_without_null(plan: &LogicalPlan, at: usize) -> bool {
    match plan {
        LogicalPlan::Values(v) => {
            v.values.len() > 1
                && v.values.iter().all(|row| {
                    let mut cell = row.get(at);
                    while let Some(Expr::Cast(c)) = cell {
                        cell = Some(&c.expr);
                    }
                    matches!(cell, Some(Expr::Literal(value, _)) if !value.is_null())
                })
        }
        LogicalPlan::SubqueryAlias(a) => literals_without_null(&a.input, at),
        LogicalPlan::Projection(p) => {
            let mut expr = p.expr.get(at);
            while let Some(Expr::Alias(a)) = expr {
                expr = Some(&a.expr);
            }
            let Some(Expr::Column(c)) = expr else {
                return false;
            };
            p.input
                .schema()
                .index_of_column(c)
                .is_ok_and(|at| literals_without_null(&p.input, at))
        }
        _ => false,
    }
}

/// `expr`, a condition or a part of one, under a `NOT` if `negated`.
fn two_valued(expr: Expr, negated: bool) -> Expr {
    match expr {
        Expr::Not(inner) => Expr::Not(Box::new(two_valued(*inner, true))),
        Expr::BinaryExpr(BinaryExpr {
            left,
            op: op @ (Operator::And | Operator::Or),
            right,
        }) => Expr::BinaryExpr(BinaryExpr::new(
            Box::new(two_valued(*left, negated)),
            op,
            Box::new(two_valued(*right, negated)),
        )),
        // The condition of an `IFF` is passed through this function.
        Expr::ScalarFunction(mut f) if f.name() == iff::CONDITION => {
            if let Some(condition) = f.args.first_mut() {
                *condition = two_valued(std::mem::take(condition), negated);
            }
            Expr::ScalarFunction(f)
        }
        e if negated && of_many_rows(&e) => whether_true(e),
        other => other,
    }
}

/// `e IS TRUE`, but unknown where its left side is a constant `NULL`, which
/// Snowflake keeps as unknown (recorded 2026-12-30).
fn whether_true(e: Expr) -> Expr {
    let left = match &e {
        Expr::InSubquery(s) => &s.expr,
        Expr::SetComparison(s) => &s.expr,
        _ => return e,
    };
    if !left.column_refs().is_empty() || left.contains_outer() || left.is_volatile() {
        return Expr::IsTrue(Box::new(e));
    }
    let unknown = lit(ScalarValue::Boolean(None));
    Expr::Case(Case::new(
        None,
        vec![(Box::new(left.as_ref().clone().is_null()), Box::new(unknown))],
        Some(Box::new(Expr::IsTrue(Box::new(e)))),
    ))
}

/// Whether this is `= ANY` or `IN` of a subquery that reads as a set.
fn of_many_rows(expr: &Expr) -> bool {
    let (Expr::InSubquery(InSubquery {
        subquery,
        negated: false,
        ..
    })
    | Expr::SetComparison(SetComparison {
        subquery,
        quantifier: SetQuantifier::Any,
        ..
    })) = expr
    else {
        return false;
    };
    // Snowflake compares with a subquery that can only give one row as with
    // a value (recorded 2026-12-30).
    !(subquery.outer_ref_columns.is_empty() && one_row(&subquery.subquery))
}

/// Whether the plan gives at most one row whatever the tables hold.
fn one_row(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Aggregate(a) => a.group_expr.is_empty(),
        LogicalPlan::EmptyRelation(_) => true,
        LogicalPlan::Values(v) => v.values.len() <= 1,
        LogicalPlan::Projection(_)
        | LogicalPlan::Filter(_)
        | LogicalPlan::Sort(_)
        | LogicalPlan::Limit(_)
        | LogicalPlan::Distinct(_)
        | LogicalPlan::SubqueryAlias(_) => match plan.inputs().as_slice() {
            [input] => one_row(input),
            _ => false,
        },
        _ => false,
    }
}
