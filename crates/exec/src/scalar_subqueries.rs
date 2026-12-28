//! Correlated scalar subqueries, as Snowflake has them (recorded 2026-12-25).
//!
//! Snowflake takes a correlated scalar subquery only where it can join it to the
//! outer query, and refuses the others with `002031`: any that isn't a plain
//! aggregate (a `GROUP BY`, a `LIMIT`, a set operation, no aggregate at all, even if
//! there is only one row), and one with a `HAVING` over a join or over a condition
//! that isn't `<own value> = <outer column>`. [`check`] refuses the same. The engine
//! ran some of them and could repeat outer rows (#346).
//!
//! Where a `HAVING` isn't true, Snowflake has the value of the SELECT list over no
//! rows, as for an outer row that matches nothing: 0 for a `COUNT`, not NULL. The
//! engine has that value only for an outer row without a match, and forgets it over a
//! filter. So [`HavingInValue`] computes it (#345): `(SELECT f(COUNT(*)) … HAVING c)`
//! becomes `(SELECT CASE WHEN COUNT(*) > 0 AND c THEN f(COUNT(*)) ELSE f(0) END …)`.
//! The count tells the engine what to take over no rows, whatever `c` is. A condition
//! that reads the outer query stays: the engine makes a condition of the join of it,
//! which gives the same.

use crate::collecting;
use crate::typing::TypeOf as _;
use std::collections::HashMap;
use std::sync::Arc;

use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchemaRef, not_impl_err, plan_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions_aggregate::expr_fn::count;
use datafusion::logical_expr::expr::{Alias, Exists, InList, InSubquery, SetComparison};
use datafusion::logical_expr::simplify::SimplifyContext;
use datafusion::logical_expr::utils::{conjunction, split_conjunction, split_conjunction_owned};
use datafusion::logical_expr::{
    Aggregate, BinaryExpr, Distinct, Expr, ExprSchemable, Filter, LogicalPlan, Operator,
    Projection, Subquery, SubqueryAlias, Values, lit, when,
};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::simplify_expressions::ExprSimplifier;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};
use snowmock_core::SfError;

/// [`check`], and then [`below_aggregates`].
///
/// # Errors
/// Those of the two.
pub(crate) fn planned(plan: LogicalPlan) -> Result<LogicalPlan> {
    below_aggregates(check(plan)?)
}

/// Fails on a correlated scalar subquery that Snowflake refuses.
///
/// # Errors
/// The engine's error for a subquery that isn't an aggregate, which becomes `002031`.
fn check(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.apply_with_subqueries(|plan| {
        if let LogicalPlan::Values(list) = plan {
            values_without_subqueries(list)?;
        }
        plan.apply_expressions(|expr| {
            expr.apply(|expr| {
                if let Expr::ScalarSubquery(subquery) = expr
                    && !subquery.outer_ref_columns.is_empty()
                    && !outer_columns(&subquery.subquery)?.is_empty()
                    && !is_supported(&subquery.subquery)
                {
                    return plan_err!("Correlated scalar subquery must be aggregated");
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })
    })?;
    Ok(plan)
}

/// The start of the name that [`below_aggregates`] gives a subquery's value.
const VALUE: &str = "\u{1f}subquery";

/// Computes each correlated scalar subquery of an aggregate or a `GROUP BY` key
/// in a `SELECT` list below the aggregate, as the engine makes a join of one
/// only there and in a filter (#1076).
///
/// # Errors
/// The engine's, for an aggregate that can't be built again.
fn below_aggregates(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::Aggregate(aggregate) => below_aggregate(aggregate),
        node => Ok(Transformed::no(node)),
    })
    .map(|plan| plan.data)
}

fn has_subquery(expr: &Expr) -> bool {
    expr.exists(|expr| Ok(matches!(expr, Expr::ScalarSubquery(_))))
        .unwrap_or(true)
}

fn below_aggregate(aggregate: Aggregate) -> Result<Transformed<LogicalPlan>> {
    let mut subqueries: Vec<Expr> = Vec::new();
    for expr in aggregate.group_expr.iter().chain(&aggregate.aggr_expr) {
        expr.apply(|expr| {
            if let Expr::ScalarSubquery(subquery) = expr
                && !subquery.outer_ref_columns.is_empty()
                && !subqueries.contains(expr)
            {
                subqueries.push(expr.clone());
            }
            Ok(TreeNodeRecursion::Continue)
        })?;
    }
    // Snowflake refuses one in `WITHIN GROUP (ORDER BY …)` (recorded 2026-12-28),
    // so that stays as it is and fails.
    let orders = aggregate.aggr_expr.iter().any(|expr| {
        expr.exists(|expr| {
            Ok(matches!(expr, Expr::AggregateFunction(f)
                if f.params.order_by.iter().any(|sort| has_subquery(&sort.expr))
                    || collecting::listagg_keys(f).iter().any(has_subquery)))
        })
        // The closures never fail.
        .unwrap_or(true)
    });
    if subqueries.is_empty() || orders {
        return Ok(Transformed::no(LogicalPlan::Aggregate(aggregate)));
    }
    let replaced = |expr: Expr| {
        let replaced = expr.transform_down(|expr| {
            Ok(match subqueries.iter().position(|s| *s == expr) {
                Some(at) => {
                    Transformed::yes(Expr::Column(Column::from_name(format!("{VALUE}{at}"))))
                }
                None => Transformed::no(expr),
            })
        })?;
        Ok::<_, DataFusionError>(replaced.data)
    };
    let names = aggregate.schema.columns();
    let group_expr = aggregate
        .group_expr
        .into_iter()
        .map(replaced)
        .collect::<Result<Vec<_>>>()?;
    let aggr_expr = aggregate
        .aggr_expr
        .into_iter()
        .map(replaced)
        .collect::<Result<Vec<_>>>()?;
    let columns = aggregate.input.schema().columns().into_iter();
    let values = (subqueries.iter().enumerate())
        .map(|(at, subquery)| subquery.clone().alias(format!("{VALUE}{at}")));
    let below = Projection::try_new(
        columns.map(Expr::Column).chain(values).collect(),
        aggregate.input,
    )?;
    let below = Arc::new(LogicalPlan::Projection(below));
    let aggregate = Aggregate::try_new(below, group_expr, aggr_expr)?;
    // What is above reads the aggregate's columns by their names. The calls stay
    // bare, as the passes that type an `AVG` or a `MAX` look for them so.
    // Without the engine's number of a grouping set, which its own pass for
    // `GROUPING` takes away.
    let renamed = (aggregate.schema.columns().into_iter().zip(names))
        .filter(|(column, _)| column.name != Aggregate::INTERNAL_GROUPING_ID)
        .map(|(column, name)| {
            if column == name {
                Expr::Column(column)
            } else {
                Expr::Column(column).alias_qualified(name.relation, name.name)
            }
        })
        .collect::<Vec<_>>();
    let above = Projection::try_new(renamed, Arc::new(LogicalPlan::Aggregate(aggregate)))?;
    Ok(Transformed::yes(LogicalPlan::Projection(above)))
}

/// `002014` for a scalar subquery in a `VALUES` list of several rows (recorded,
/// #584). Snowflake runs it in a list of one row, which the engine can't.
fn values_without_subqueries(list: &Values) -> Result<()> {
    for cell in list.values.iter().flatten() {
        if !cell.exists(|e| Ok(matches!(e, Expr::ScalarSubquery(_))))? {
            continue;
        }
        let error = if list.values.len() > 1 {
            SfError::new(
                "002014",
                "22000",
                "SQL compilation error:\nInvalid expression [(SELECT …)] in VALUES clause",
            )
        } else {
            SfError::not_supported("a subquery in a VALUES clause")
        };
        return Err(DataFusionError::External(Box::new(error)));
    }
    Ok(())
}

/// The columns that `plan` reads from outside it. What a `LATERAL` in it reads from
/// the tables before it isn't among them, as it is in the engine's list.
fn outer_columns(plan: &LogicalPlan) -> Result<Vec<Column>> {
    let mut columns = Vec::new();
    plan.apply_expressions(|expr| {
        expr.apply(|expr| {
            match expr {
                Expr::OuterReferenceColumn(_, column) => columns.push(column.clone()),
                // It can also read the tables of `plan`.
                Expr::ScalarSubquery(subquery)
                | Expr::Exists(Exists { subquery, .. })
                | Expr::InSubquery(InSubquery { subquery, .. })
                | Expr::SetComparison(SetComparison { subquery, .. }) => {
                    let outer = outer_columns(&subquery.subquery)?.into_iter();
                    let inputs = plan.inputs();
                    columns
                        .extend(outer.filter(|c| !inputs.iter().any(|i| i.schema().has_column(c))));
                }
                _ => {}
            }
            Ok(TreeNodeRecursion::Continue)
        })
    })?;
    if let LogicalPlan::Join(join) = plan {
        columns.extend(outer_columns(&join.left)?);
        let right = outer_columns(&join.right)?;
        let left = join.left.schema();
        columns.extend(right.into_iter().filter(|c| !left.has_column(c)));
    } else {
        for input in plan.inputs() {
            columns.extend(outer_columns(input)?);
        }
    }
    Ok(columns)
}

fn is_supported(mut plan: &LogicalPlan) -> bool {
    let mut having = false;
    loop {
        plan = match plan {
            LogicalPlan::Projection(p) => &p.input,
            LogicalPlan::SubqueryAlias(a) => &a.input,
            LogicalPlan::Distinct(Distinct::All(input)) => input,
            LogicalPlan::Sort(sort) if sort.fetch.is_none() => &sort.input,
            LogicalPlan::Filter(filter) => {
                having = true;
                &filter.input
            }
            LogicalPlan::Aggregate(aggregate) => {
                return aggregate.group_expr.is_empty()
                    && (!having || joins_by_columns(&aggregate.input));
            }
            // Without a FROM.
            LogicalPlan::EmptyRelation(_) => return !having,
            _ => return false,
        }
    }
}

/// Whether `plan` reads one table, and the outer query only in conditions that compare
/// a value with an outer column.
fn joins_by_columns(plan: &LogicalPlan) -> bool {
    let joined = plan.exists(|plan| {
        Ok(match plan {
            LogicalPlan::Join(_) => true,
            LogicalPlan::Filter(filter) => split_conjunction(&filter.predicate)
                .into_iter()
                .any(|condition| condition.contains_outer() && !is_key(condition)),
            _ => false,
        })
    });
    joined.is_ok_and(|joined| !joined)
}

/// `u.id = t.id`, `u.id IN (t.id)`, or an `OR` with one in each branch. Snowflake
/// refuses other ways to write an equality (`BETWEEN t.id AND t.id`), and a cast of the
/// outer column.
fn is_key(condition: &Expr) -> bool {
    let compares = |a: &Expr, b: &Expr| {
        let is_outer = |e: &Expr| matches!(e, Expr::OuterReferenceColumn(..));
        (is_outer(a) && !b.contains_outer()) || (is_outer(b) && !a.contains_outer())
    };
    match condition {
        Expr::BinaryExpr(BinaryExpr {
            left,
            op: Operator::Eq,
            right,
        }) => compares(left, right),
        Expr::BinaryExpr(BinaryExpr {
            left,
            op: Operator::Or,
            right,
        }) => [left, right].into_iter().all(|branch| {
            let mut outer = split_conjunction(branch)
                .into_iter()
                .filter(|c| c.contains_outer())
                .peekable();
            outer.peek().is_some() && outer.all(is_key)
        }),
        Expr::InList(InList {
            expr,
            list,
            negated: false,
        }) => matches!(list.as_slice(), [one] if compares(expr, one)),
        _ => false,
    }
}

/// See the module's documentation. Runs before the engine makes joins of subqueries.
#[derive(Debug)]
pub(crate) struct HavingInValue;

impl OptimizerRule for HavingInValue {
    fn name(&self) -> &'static str {
        "snowmock_having_in_value"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::TopDown)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        plan.map_expressions(|expr| {
            expr.transform_down(|expr| match expr {
                Expr::ScalarSubquery(subquery) if !subquery.outer_ref_columns.is_empty() => {
                    if outer_columns(&subquery.subquery)?.is_empty() {
                        return Ok(Transformed::no(Expr::ScalarSubquery(subquery)));
                    }
                    Ok(match without_having(&subquery.subquery)? {
                        Some(plan) => Transformed::yes(Expr::ScalarSubquery(Subquery {
                            subquery: Arc::new(plan),
                            ..subquery
                        })),
                        None => Transformed::no(Expr::ScalarSubquery(subquery)),
                    })
                }
                expr => Ok(Transformed::no(expr)),
            })
        })
    }
}

/// `plan`, that of a scalar subquery, with its conditions above the aggregate in the
/// value. `None` if there is nothing to change.
fn without_having(plan: &LogicalPlan) -> Result<Option<LogicalPlan>> {
    let LogicalPlan::Projection(_) = plan else {
        return Ok(None);
    };
    let Some(counted) = counted(plan)? else {
        return Ok(None);
    };
    if counted.reads_outer && !counted.correlated && !are_null(&counted.empty, plan.schema())? {
        // The engine has NULL there.
        return not_impl_err!(
            "a scalar subquery that reads the outer query only in its HAVING and isn't NULL \
             over no rows"
        );
    }
    if !counted.changed {
        return Ok(None);
    }
    let LogicalPlan::Projection(mut projection) = counted.plan else {
        return Ok(None);
    };
    projection.expr.pop();
    Projection::try_new(projection.expr, projection.input)
        .map(|projection| Some(LogicalPlan::Projection(projection)))
}

/// Whether `values`, which read no column, are all NULL.
fn are_null(values: &[Expr], schema: &DFSchemaRef) -> Result<bool> {
    let context = SimplifyContext::builder()
        .with_schema(Arc::clone(schema))
        .build();
    let simplifier = ExprSimplifier::new(context);
    for value in values {
        match simplifier.simplify(value.clone())? {
            Expr::Literal(value, _) if value.is_null() => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// A part of a scalar subquery, from its aggregate up.
struct Counted {
    /// The plan with one more column at the end: the number of rows aggregated.
    plan: LogicalPlan,
    /// What each of its other columns is over no rows.
    empty: Vec<Expr>,
    /// Whether a condition was moved into the values.
    changed: bool,
    /// Whether a condition above the aggregate reads the outer query.
    reads_outer: bool,
    /// Whether anything below the aggregate does.
    correlated: bool,
}

impl Counted {
    /// `expr` over no rows.
    fn over_nothing(&self, expr: &Expr) -> Result<Expr> {
        let columns = self.plan.schema().columns();
        let values: HashMap<_, _> = columns.iter().zip(&self.empty).collect();
        let value = expr.clone().transform_up(|expr| {
            Ok(match &expr {
                Expr::Column(column) => match values.get(column) {
                    Some(value) => Transformed::yes((*value).clone()),
                    None => Transformed::no(expr),
                },
                _ => Transformed::no(expr),
            })
        })?;
        Ok(value.data.unalias())
    }

    fn count(&self) -> Expr {
        let last = self.empty.len();
        Expr::Column(Column::from(self.plan.schema().qualified_field(last)))
    }
}

/// The name of the added column.
const ROWS: &str = "\u{1f}rows";

fn counted(plan: &LogicalPlan) -> Result<Option<Counted>> {
    match plan {
        LogicalPlan::Aggregate(aggregate) if aggregate.group_expr.is_empty() => {
            let mut functions = aggregate.aggr_expr.clone();
            let mut empty = Vec::with_capacity(functions.len());
            for function in &functions {
                let value = function.clone().transform_up(|expr| {
                    Ok(match &expr {
                        Expr::AggregateFunction(f) => {
                            let of = expr.type_of(aggregate.input.schema())?;
                            Transformed::yes(Expr::Literal(f.func.default_value(&of)?, None))
                        }
                        _ => Transformed::no(expr),
                    })
                })?;
                empty.push(value.data.unalias());
            }
            functions.push(count(lit(1_i64)).alias(ROWS));
            let correlated = !outer_columns(&aggregate.input)?.is_empty();
            let aggregate = Aggregate::try_new(Arc::clone(&aggregate.input), vec![], functions)?;
            Ok(Some(Counted {
                plan: LogicalPlan::Aggregate(aggregate),
                empty,
                changed: false,
                reads_outer: false,
                correlated,
            }))
        }
        LogicalPlan::SubqueryAlias(alias) => {
            let Some(mut inner) = counted(&alias.input)? else {
                return Ok(None);
            };
            let aliased = SubqueryAlias::try_new(Arc::new(inner.plan), alias.alias.clone())?;
            inner.plan = LogicalPlan::SubqueryAlias(aliased);
            Ok(Some(inner))
        }
        LogicalPlan::Projection(projection) => project(projection),
        _ => Ok(None),
    }
}

/// A SELECT list with the conditions right below it.
fn project(projection: &Projection) -> Result<Option<Counted>> {
    let mut input = &projection.input;
    let mut conditions = Vec::new();
    while let LogicalPlan::Filter(filter) = input.as_ref() {
        conditions.push(filter.predicate.clone());
        input = &filter.input;
    }
    let Some(inner) = counted(input)? else {
        return Ok(None);
    };
    // The lowest first.
    let conditions = conditions
        .into_iter()
        .rev()
        .flat_map(split_conjunction_owned);
    let (mut outer, mut own) = (Vec::new(), Vec::new());
    for condition in conditions {
        if !condition.contains_outer() {
            own.push(condition);
        } else if let Some(before) = conjunction(own.clone()) {
            // Those before it guard it here too.
            outer.push(when(in_order(before), condition).otherwise(lit(false))?);
        } else {
            outer.push(condition);
        }
    }
    if own.iter().any(reads_a_set) {
        return not_impl_err!(
            "IN, EXISTS or ANY over a subquery in the HAVING of a correlated scalar subquery"
        );
    }
    let condition = match conjunction(own) {
        Some(own) => Some(when(inner.count().gt(lit(0_i64)), in_order(own)).otherwise(lit(false))?),
        None => None,
    };
    let schema = projection.input.schema();
    let (mut values, mut empty) = (Vec::new(), Vec::new());
    for expr in &projection.expr {
        let nothing = inner.over_nothing(expr)?;
        let value = match &condition {
            None => expr.clone(),
            Some(condition) => {
                let (relation, field) = expr.to_field(schema)?;
                let value =
                    when(condition.clone(), expr.clone().unalias()).otherwise(nothing.clone())?;
                Expr::Alias(
                    Alias::new(value, relation, field.name())
                        .with_metadata(Some(FieldMetadata::from(field.as_ref()))),
                )
            }
        };
        values.push(value);
        empty.push(nothing);
    }
    values.push(inner.count().alias(ROWS));
    let reads_outer = inner.reads_outer || !outer.is_empty();
    let changed = inner.changed || condition.is_some();
    let correlated = inner.correlated;
    let mut below = Arc::new(inner.plan);
    if let Some(outer) = conjunction(outer) {
        below = Arc::new(LogicalPlan::Filter(Filter::try_new(outer, below)?));
    }
    Ok(Some(Counted {
        plan: LogicalPlan::Projection(Projection::try_new(values, below)?),
        empty,
        changed,
        reads_outer,
        correlated,
    }))
}

/// The engine makes joins of these in a filter only.
fn reads_a_set(condition: &Expr) -> bool {
    let found = condition.exists(|expr| {
        Ok(matches!(
            expr,
            Expr::InSubquery(_) | Expr::Exists(_) | Expr::SetComparison(_)
        ))
    });
    found.unwrap_or(true)
}

/// `condition`, false where it is NULL, reading the right side of an `AND` or `OR` only
/// where the left one doesn't decide: a condition can guard a conversion or division
/// after it, which the engine sees to only in a filter.
fn in_order(condition: Expr) -> Expr {
    let Expr::BinaryExpr(BinaryExpr { left, op, right }) = condition else {
        return condition;
    };
    let (then, otherwise) = match op {
        Operator::And => (in_order(*right), lit(false)),
        Operator::Or => (lit(true), in_order(*right)),
        _ => return Expr::BinaryExpr(BinaryExpr { left, op, right }),
    };
    Expr::Case(datafusion::logical_expr::Case::new(
        None,
        vec![(Box::new(in_order(*left)), Box::new(then))],
        Some(Box::new(otherwise)),
    ))
}
