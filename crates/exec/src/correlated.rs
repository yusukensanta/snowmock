//! Correlated subqueries that group by a converted value, or compare columns of
//! one name.
//!
//! The engine turns a correlated subquery over an aggregate into a join: it
//! moves the `=` that compares the subquery's rows with the outer row above the
//! aggregate, and adds the columns that side reads to the group keys. For
//! `y.n::DATE = x.d` that key is `y.n`, not the date, so two times on one day are
//! two groups, and the outer row comes back once for each
//! (<https://github.com/apache/datafusion/issues/26014>).
//!
//! [`ComputeCorrelatedKeys`] computes such a side in a projection below the
//! filter, so that the `=` compares a column and the engine groups by the value
//! compared. It runs between the engine's simplifier, which reduces forms such
//! as `x IN (y)` or `BETWEEN y AND y` to an `=`, and its decorrelation. It leaves
//! a subquery as written where the engine gives the right answer, and where it
//! could not turn the changed one into a join.
//!
//! The key is wrapped in [`Key`], a function that returns its argument but
//! calls itself volatile. With a plain column as the key, the engine takes a
//! condition on the outer column (`x.d >= '2024-05-01'`) to hold for the key as
//! well, and pushes it through the projection into the subquery's own filter,
//! where the conversion could read a row before that filter's guard excludes it.
//! It pushes no filter through a volatile expression, in the logical plan or the
//! physical one. It can still move the whole projection below that filter in the
//! physical plan, volatile or not, but leaves one that adds field metadata where
//! it is, so the key has some.
//!
//! The engine also finds the columns of a moved filter by name alone, without
//! the table (<https://github.com/apache/datafusion/issues/26234>). In `FROM y a,
//! y b WHERE a.n = x.n AND b.n = x.m` it compared `a.n` with both. The rule gives
//! such columns ([`repeated_names`]) a name of their own in the same projection.
//! They are plain columns there, not a [`Key`], so the engine moves conditions on
//! them as before (#338).

use crate::instants::is_temporal;
use crate::typing::TypeOf as _;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use arrow::datatypes::{DataType, FieldRef};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::nested_struct::is_injective_cast;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, ExprSchema, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{GroupingSet, ScalarFunction};
use datafusion::logical_expr::utils::{conjunction, split_conjunction, split_conjunction_owned};
use datafusion::logical_expr::{
    Aggregate, BinaryExpr, ColumnarValue, Distinct, Expr, FetchType, Filter, LogicalPlan, Operator,
    Projection, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Subquery,
    Volatility, Window, check_subquery_expr,
};
use datafusion::optimizer::decorrelate::PullUpCorrelatedExpr;
use datafusion::optimizer::optimizer::{ApplyOrder, Optimizer};
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};
use snowmock_core::SfError;

use crate::hidden_aliases::ProjectHiddenAliases;
use crate::in_names::NameInOutputs;
use crate::lateral_having::LiftConditions;
use crate::scalar_subqueries::HavingInValue;
use crate::set_subqueries::{SplitUnions, union_branches};

/// The engine's rules, with [`ProjectHiddenAliases`], [`DropTrueFilters`],
/// [`LiftConditions`], [`HavingInValue`], [`NameInOutputs`] and [`ComputeCorrelatedKeys`] before the first one that decorrelates.
pub(crate) fn optimizer_rules() -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    let mut rules = Optimizer::new().rules;
    let at = rules
        .iter()
        .position(|rule| rule.name() == "decorrelate_predicate_subquery")
        .unwrap_or(rules.len());
    rules.insert(at, Arc::new(ComputeCorrelatedKeys));
    rules.insert(at, Arc::new(SplitUnions));
    rules.insert(at, Arc::new(NameInOutputs));
    rules.insert(at, Arc::new(HavingInValue));
    rules.insert(at, Arc::new(LiftConditions));
    rules.insert(at, Arc::new(DropTrueFilters));
    rules.insert(at, Arc::new(ProjectHiddenAliases));
    rules
}

/// Removes filters that are always true, such as a `HAVING 1 = 1`.
///
/// The engine does so only after decorrelation, which forgets that a `COUNT` of
/// no rows is 0 when there is a `HAVING` that reads no aggregate (#339). An
/// always false filter has to stay: the empty relation the engine makes of it
/// has no outer column, and the engine can't plan such a `LATERAL`.
#[derive(Debug)]
struct DropTrueFilters;

impl OptimizerRule for DropTrueFilters {
    fn name(&self) -> &'static str {
        "snowmock_drop_true_filters"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::TopDown)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        Ok(match plan {
            LogicalPlan::Filter(Filter {
                predicate: Expr::Literal(ScalarValue::Boolean(Some(true)), _),
                input,
                ..
            }) => Transformed::yes(Arc::unwrap_or_clone(input)),
            plan => Transformed::no(plan),
        })
    }
}

/// See the module's documentation.
#[derive(Debug)]
struct ComputeCorrelatedKeys;

impl OptimizerRule for ComputeCorrelatedKeys {
    fn name(&self) -> &'static str {
        "snowmock_compute_correlated_keys"
    }

    // The engine calls the rule on the nodes of nested subqueries too.
    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::TopDown)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        // A `LATERAL` is a child of its join. The engine calls the rule on the
        // subqueries of expressions as such nodes as well, so `plan` itself may
        // be one that is not lateral.
        let plan = plan.map_children(|child| {
            let LogicalPlan::Subquery(lateral) = &child else {
                return Ok(Transformed::no(child));
            };
            let computed = computed(lateral, Kind::Lateral, config)?;
            Ok(match computed.filter(|p| decorrelates(p, Kind::Lateral)) {
                Some(computed) => {
                    Transformed::yes(LogicalPlan::Subquery(lateral.with_plan(Arc::new(computed))))
                }
                None => Transformed::no(child),
            })
        })?;
        let laterals = plan.transformed;
        let plan = plan.data;
        let mut subqueries = false;
        plan.apply_expressions(|expr| {
            subqueries |= expr.exists(|e| Ok(subquery_of(e).is_some()))?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        if !subqueries {
            return Ok(Transformed::new_transformed(plan, laterals));
        }
        let outer = plan.clone();
        let mut plan = plan.map_expressions(|expr| {
            expr.transform_up(|expr| {
                let Some((subquery, kind)) = subquery_of(&expr) else {
                    return Ok(Transformed::no(expr));
                };
                let Some(computed) = computed(subquery, kind, config)? else {
                    return Ok(Transformed::no(expr));
                };
                let subquery = subquery.with_plan(Arc::new(computed));
                let mut changed = expr.clone();
                match &mut changed {
                    Expr::Exists(e) => e.subquery = subquery.clone(),
                    Expr::InSubquery(e) => e.subquery = subquery.clone(),
                    Expr::ScalarSubquery(e) => *e = subquery.clone(),
                    _ => {}
                }
                // The engine takes a scalar subquery with a `GROUP BY` only
                // when its filter reads the columns grouped by.
                let taken = decorrelates(&subquery.subquery, kind)
                    && check_subquery_expr(&outer, &subquery.subquery, &changed).is_ok();
                Ok(if taken {
                    Transformed::yes(changed)
                } else {
                    Transformed::no(expr)
                })
            })
        })?;
        plan.transformed |= laterals;
        Ok(plan)
    }
}

/// `002031` for a subquery that Snowflake refuses (recorded 2026-12-26, #387).
pub(crate) fn unsupported() -> SfError {
    SfError::new(
        "002031",
        "42601",
        "SQL compilation error:\nUnsupported subquery type cannot be evaluated",
    )
}

/// Whether `plan` has an `EXISTS` or `IN` that reads the outer row in a form that
/// Snowflake refuses with [`unsupported`], whatever the rows are (recorded 2026-12-27,
/// #846): with a `LIMIT` over those rows, and in an `EXISTS` also with a `QUALIFY` or an
/// aggregate without `GROUP BY` and `HAVING`.
pub(crate) fn refused_in_the_outer_row(plan: &LogicalPlan) -> bool {
    let mut found = false;
    // The closure never fails.
    let _ = plan.apply_with_subqueries(|node| {
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                found |= match e {
                    Expr::Exists(e) => refuses(&e.subquery, true),
                    Expr::InSubquery(e) => refuses(&e.subquery, false),
                    _ => false,
                };
                Ok(TreeNodeRecursion::Continue)
            })
        })
    });
    found
}

/// [`refused_in_the_outer_row`] for one query, of an `EXISTS` or of an `IN`.
fn refuses(query: &Subquery, exists: bool) -> bool {
    if query.outer_ref_columns.is_empty() {
        return false;
    }
    let reads = |plan: &LogicalPlan| {
        plan.exists(|node| Ok(node.contains_outer_reference()))
            .unwrap_or(false)
    };
    let limited = query.subquery.exists(|node| {
        Ok(match node {
            LogicalPlan::Limit(limit) => {
                !matches!(limit.get_fetch_type(), Ok(FetchType::Literal(Some(0)))) && reads(node)
            }
            // `QUALIFY`, or the same over a derived table.
            LogicalPlan::Filter(filter) => {
                let columns = filter.predicate.column_refs().into_iter().cloned();
                exists && filters_a_window(&filter.input, columns.collect())
            }
            _ => false,
        })
    });
    if limited.unwrap_or(false) {
        return true;
    }
    let mut branches = Vec::new();
    if !union_branches(&query.subquery, exists, &mut branches) {
        return exists && is_bare_aggregate(&query.subquery);
    }
    // Each query of a `UNION` reads the outer row or at least filters its own rows.
    let filtered = |plan: &LogicalPlan| {
        plan.exists(|node| Ok(matches!(node, LogicalPlan::Filter(_))))
            .unwrap_or(false)
    };
    branches
        .iter()
        .any(|b| (exists && is_bare_aggregate(b)) || (!reads(b) && !filtered(b)))
}

/// Whether an aggregate without `GROUP BY` and `HAVING` gives the rows of `plan`, which
/// reads the outer row: it has one even for no rows.
fn is_bare_aggregate(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Projection(p) => is_bare_aggregate(&p.input),
        LogicalPlan::Sort(s) => is_bare_aggregate(&s.input),
        LogicalPlan::SubqueryAlias(a) => is_bare_aggregate(&a.input),
        LogicalPlan::Aggregate(a) => {
            a.group_expr.is_empty()
                && plan
                    .exists(|node| Ok(node.contains_outer_reference()))
                    .unwrap_or(false)
        }
        _ => false,
    }
}

/// Whether one of the `columns` of `plan` is the result of a window function over rows
/// that read the outer row. A filter on another column runs on Snowflake, and so does one
/// where only a condition above the window reads the outer row.
fn filters_a_window(plan: &LogicalPlan, columns: Vec<Column>) -> bool {
    let index = |c: &Column| plan.schema().maybe_index_of_column(c);
    match plan {
        LogicalPlan::Window(window) => {
            let input = window.input.schema();
            let (passed, computed): (Vec<_>, Vec<_>) =
                columns.into_iter().partition(|c| input.has_column(c));
            (!computed.is_empty()
                && plan
                    .exists(|node| Ok(node.contains_outer_reference()))
                    .unwrap_or(false))
                // The column can be that of a window function further in.
                || filters_a_window(&window.input, passed)
        }
        LogicalPlan::Projection(p) => {
            let exprs = columns.iter().filter_map(|c| p.expr.get(index(c)?));
            let read = exprs.flat_map(|e| e.column_refs().into_iter().cloned());
            filters_a_window(&p.input, read.collect())
        }
        LogicalPlan::SubqueryAlias(a) => {
            let inner = a.input.schema().columns();
            let read = columns.iter().filter_map(|c| inner.get(index(c)?).cloned());
            filters_a_window(&a.input, read.collect())
        }
        LogicalPlan::Sort(sort) => filters_a_window(&sort.input, columns),
        _ => false,
    }
}

/// `002001` for a `*` with a name that no table has, which the engine refuses in its own
/// words, `text`.
pub(crate) fn unknown_qualifier(text: &str) -> Option<SfError> {
    let (_, rest) = text.split_once("Invalid qualifier ")?;
    let name = rest.lines().next().unwrap_or_default();
    Some(SfError::new(
        "002001",
        "02000",
        format!("SQL compilation error:\nObject '{name}' does not exist or not authorized."),
    ))
}

/// The query of `expr`, if it is one.
fn query_of(expr: &Expr) -> Option<Subquery> {
    match expr {
        Expr::ScalarSubquery(subquery) => Some(subquery.clone()),
        Expr::Exists(e) => Some(e.subquery.clone()),
        Expr::InSubquery(e) => Some(e.subquery.clone()),
        _ => None,
    }
}

/// The subqueries in the expressions of `plan` and of the nodes below it.
fn queries(plan: &LogicalPlan) -> Vec<Subquery> {
    let mut found = Vec::new();
    let mut nodes = vec![plan];
    while let Some(node) = nodes.pop() {
        nodes.extend(node.inputs());
        let _ = node.apply_expressions(|expr| {
            expr.apply(|e| {
                found.extend(query_of(e));
                Ok(TreeNodeRecursion::Continue)
            })
        });
    }
    found
}

/// Whether a subquery in a subquery reads a column from outside both.
fn reads_two_levels_up(plan: &LogicalPlan) -> bool {
    queries(plan).into_iter().any(|outer| {
        let has = |column: &Column| {
            let mut nodes = vec![outer.subquery.as_ref()];
            while let Some(node) = nodes.pop() {
                if node.schema().has_column(column) {
                    return true;
                }
                nodes.extend(node.inputs());
            }
            false
        };
        let beyond = queries(&outer.subquery).into_iter().any(|inner| {
            inner
                .outer_ref_columns
                .iter()
                .any(|read| matches!(read, Expr::OuterReferenceColumn(_, column) if !has(column)))
        });
        beyond || reads_two_levels_up(&outer.subquery)
    })
}

/// Whether a subquery or `LATERAL` of `plan` has a join that reads the outer row in the
/// condition of an outer join, or on both sides.
fn joins_reading_the_outer_row(plan: &LogicalPlan) -> bool {
    let mut laterals = Vec::new();
    let _ = plan.apply_with_subqueries(|node| {
        if let LogicalPlan::Subquery(subquery) = node {
            laterals.push(subquery.clone());
        }
        Ok(TreeNodeRecursion::Continue)
    });
    let reads = |plan: &LogicalPlan| {
        plan.exists(|node| Ok(node.contains_outer_reference()))
            .unwrap_or(false)
    };
    queries(plan).into_iter().chain(laterals).any(|query| {
        query
            .subquery
            .exists(|node| {
                Ok(matches!(node, LogicalPlan::Join(join)
                    if (join.join_type.is_outer() && join.filter.iter()
                        .chain(join.on.iter().flat_map(|(a, b)| [a, b]))
                        .any(Expr::contains_outer))
                        || (reads(&join.left) && reads(&join.right))))
            })
            .unwrap_or(false)
    })
}

/// Whether `plan` has a subquery of a kind that Snowflake refuses with [`unsupported`],
/// for which the engine has only errors of its own.
pub(crate) fn is_refused(plan: &LogicalPlan) -> bool {
    reads_two_levels_up(plan) || joins_reading_the_outer_row(plan)
}

/// Whether a `LATERAL` of `plan` would repeat rows: the engine moves a filter on the
/// outer row out of it and groups a `DISTINCT` or a `GROUP BY` above the filter also by
/// the columns that the filter reads
/// (<https://github.com/apache/datafusion/issues/25808>). That changes nothing when the
/// filter is an `=`, which gives those columns one value for each outer row, or when
/// the rows are grouped by them already.
pub(crate) fn repeats_rows(plan: &LogicalPlan) -> bool {
    let mut found = false;
    // The closure never fails.
    let _ = plan.apply_with_subqueries(|node| {
        // Only a `LATERAL` is joined. A query in an expression is a `Subquery`
        // too, and `EXISTS` or `IN` finds the same with rows that repeat.
        let joined = match node {
            LogicalPlan::Join(join) => vec![lateral_of(&join.left), lateral_of(&join.right)],
            _ => vec![],
        };
        for lateral in joined.into_iter().flatten() {
            let _ = lateral.subquery.apply(|node| {
                let (input, kept) = match node {
                    LogicalPlan::Distinct(Distinct::All(input)) => {
                        (input, input.schema().columns().into_iter().collect())
                    }
                    LogicalPlan::Distinct(Distinct::On(on)) => (&on.input, BTreeSet::new()),
                    LogicalPlan::Aggregate(a) if a.aggr_expr.is_empty() => {
                        let kept = a.group_expr.iter().filter_map(bare_column).cloned();
                        (&a.input, kept.collect())
                    }
                    _ => return Ok(TreeNodeRecursion::Continue),
                };
                found |= splits(input, &kept)?;
                Ok(TreeNodeRecursion::Continue)
            });
        }
        Ok(TreeNodeRecursion::Continue)
    });
    found
}

/// The query of a `LATERAL` that `input` of a join is, under its names.
fn lateral_of(input: &LogicalPlan) -> Option<&Subquery> {
    match input {
        LogicalPlan::Subquery(subquery) => Some(subquery),
        LogicalPlan::SubqueryAlias(alias) => lateral_of(&alias.input),
        LogicalPlan::Projection(projection) => lateral_of(&projection.input),
        _ => None,
    }
}

fn bare_column(expr: &Expr) -> Option<&Column> {
    match expr {
        Expr::Column(column) => Some(column),
        Expr::Alias(alias) => bare_column(&alias.expr),
        _ => None,
    }
}

/// Whether a filter on the outer row at or below `plan` reads a column that isn't
/// in `kept` and can have several values for one outer row. `kept` holds columns
/// of `plan`, and each is followed down to the name it has below.
fn splits(plan: &LogicalPlan, kept: &BTreeSet<Column>) -> Result<bool> {
    let (condition, inputs) = match plan {
        // A `LATERAL` further in. Its conditions are on its own outer row.
        LogicalPlan::Subquery(_) => return Ok(false),
        LogicalPlan::Filter(filter) => (Some(&filter.predicate), vec![&*filter.input]),
        LogicalPlan::Join(join) => (join.filter.as_ref(), vec![&*join.left, &*join.right]),
        _ => (None, plan.inputs()),
    };
    if let Some(condition) = condition
        && splits_at(condition, kept, inputs[0].schema())
    {
        return Ok(true);
    }
    for input in inputs {
        let kept = match plan {
            LogicalPlan::Projection(p) => below(plan, kept, |i| bare_column(&p.expr[i]).cloned()),
            LogicalPlan::Aggregate(a) => below(plan, kept, |i| {
                a.group_expr.get(i).and_then(bare_column).cloned()
            }),
            LogicalPlan::SubqueryAlias(_) | LogicalPlan::Union(_) => {
                let columns = input.schema().columns();
                below(plan, kept, |i| columns.get(i).cloned())
            }
            _ => kept.clone(),
        };
        if splits(input, &kept)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The columns below `plan` that its columns in `kept` are.
fn below(
    plan: &LogicalPlan,
    kept: &BTreeSet<Column>,
    at: impl Fn(usize) -> Option<Column>,
) -> BTreeSet<Column> {
    kept.iter()
        .filter_map(|c| plan.schema().maybe_index_of_column(c))
        .filter_map(at)
        .collect()
}

fn splits_at(condition: &Expr, kept: &BTreeSet<Column>, schema: &DFSchema) -> bool {
    let outer: Vec<&Expr> = split_conjunction(condition)
        .into_iter()
        .filter(|c| c.contains_outer())
        .collect();
    let several = outer.len() > 1;
    outer.into_iter().any(|conjunct| {
        if conjunct.column_refs().iter().all(|c| kept.contains(*c)) {
            return false;
        }
        let mut conjunct = conjunct.clone();
        let equals = matches!(&conjunct, Expr::BinaryExpr(b) if b.op == Operator::Eq);
        match subquery_side(&mut conjunct) {
            // An `IS NOT DISTINCT FROM` beside another condition keeps a
            // computed side apart, as [`Scope::compute_filter`] leaves it.
            Ok(Some(side)) => {
                !equals && several && !matches!(side, Expr::Column(_)) && !never_fails(side, schema)
            }
            _ => true,
        }
    })
}

/// Where a subquery is written.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Exists,
    In,
    Scalar,
    Lateral,
}

fn subquery_of(expr: &Expr) -> Option<(&Subquery, Kind)> {
    match expr {
        Expr::Exists(e) => Some((&e.subquery, Kind::Exists)),
        Expr::InSubquery(e) => Some((&e.subquery, Kind::In)),
        Expr::ScalarSubquery(subquery) => Some((subquery, Kind::Scalar)),
        _ => None,
    }
}

/// The plan of `subquery` with the keys of its filters computed, if that
/// changes it.
fn computed(
    subquery: &Subquery,
    kind: Kind,
    config: &dyn OptimizerConfig,
) -> Result<Option<LogicalPlan>> {
    if subquery.outer_ref_columns.is_empty() {
        return Ok(None);
    }
    let written = subquery.subquery.as_ref();
    let repeated = repeated_names(written);
    let scope = Scope {
        kind,
        repeated: &repeated,
        taken: decorrelates(written, kind),
        above: Above::NoAggregate,
        one_group: false,
        config,
    };
    let (plan, keys) = scope.compute(written.clone())?;
    if !plan.transformed {
        return Ok(None);
    }
    without(plan.data, &keys).map(Some)
}

/// Whether the engine can move the filters of a subquery to a join.
fn decorrelates(plan: &LogicalPlan, kind: Kind) -> bool {
    let mut pull_up = PullUpCorrelatedExpr::new().with_exists_sub_query(kind == Kind::Exists);
    plan.clone().rewrite(&mut pull_up).is_ok() && pull_up.can_pull_up
}

/// The aggregates above a node of a correlated subquery.
#[derive(Clone, Copy, PartialEq)]
enum Above {
    NoAggregate,
    /// Only `DISTINCT` or `GROUP BY` without aggregate functions.
    Groups,
    /// One with aggregate functions, over which the engine moves only an `=`
    /// with a column or a cast of one.
    Functions,
}

/// Where in a correlated subquery a node is.
#[derive(Clone, Copy)]
struct Scope<'a> {
    kind: Kind,
    /// See [`repeated_names`].
    repeated: &'a BTreeSet<String>,
    /// The engine can turn the subquery into a join as it is written. If it
    /// can't, computed keys may help: a window function above the filter takes
    /// only a bare column.
    taken: bool,
    above: Above,
    /// An aggregate without `GROUP BY` is above, in an `EXISTS`.
    one_group: bool,
    config: &'a dyn OptimizerConfig,
}

impl Scope<'_> {
    /// `plan` with the keys of its filters computed below them, and the keys it
    /// outputs beside its own columns. They have to be there wherever they can:
    /// the engine moves a filter above a join without adding the filter's
    /// columns to the join's output.
    fn compute(self, plan: LogicalPlan) -> Result<(Transformed<LogicalPlan>, Vec<Added>)> {
        let mut inputs = self;
        let passes = match &plan {
            // A scope of its own.
            LogicalPlan::Subquery(_) => return Ok((Transformed::no(plan), vec![])),
            LogicalPlan::Aggregate(aggregate) => {
                if !aggregate.aggr_expr.is_empty() {
                    inputs.above = Above::Functions;
                } else if self.above == Above::NoAggregate {
                    inputs.above = Above::Groups;
                }
                inputs.one_group |= self.kind == Kind::Exists && aggregate.group_expr.is_empty();
                // The outer row fixes the keys' values, so grouping by them as
                // well changes nothing, unless there is one group or a grouping
                // set without them.
                !aggregate.group_expr.is_empty()
                    && !aggregate
                        .group_expr
                        .iter()
                        .any(|e| matches!(e, Expr::GroupingSet(_)))
            }
            LogicalPlan::Projection(_)
            | LogicalPlan::Filter(_)
            | LogicalPlan::SubqueryAlias(_)
            | LogicalPlan::Join(_)
            | LogicalPlan::AsOfJoin(_)
            | LogicalPlan::Window(_)
            | LogicalPlan::Repartition(_)
            | LogicalPlan::Limit(_) => true,
            _ => false,
        };
        let mut keys = Vec::new();
        let written = match &plan {
            LogicalPlan::Aggregate(aggregate) => aggregate.group_expr.clone(),
            _ => vec![],
        };
        let plan = plan.map_children(|input| {
            let (input, computed) = inputs.compute(input)?;
            if passes || in_each_grouping_set(&written, &computed) {
                keys.extend(computed);
                Ok(input)
            } else {
                input.map_data(|input| without(input, &computed))
            }
        })?;
        let value = self.kind == Kind::Scalar && self.above == Above::NoAggregate;
        let mut plan = if plan.transformed {
            Transformed::yes(with_keys(plan.data, &mut keys, value)?)
        } else {
            plan
        };
        if (self.needs_keys() || !self.repeated.is_empty())
            && let LogicalPlan::Filter(filter) = plan.data
        {
            let filter = self.compute_filter(filter, &mut keys)?;
            plan =
                Transformed::new_transformed(filter.data, plan.transformed || filter.transformed);
        }
        Ok((plan, keys))
    }

    /// Whether the keys of a filter here have to be computed. Grouping by the
    /// column under a cast gives more groups, which changes the value of an
    /// aggregate function and repeats the outer row of a `LATERAL`, but not
    /// whether an `EXISTS` or `IN` finds a row.
    fn needs_keys(self) -> bool {
        !self.taken
            || self.above == Above::Functions
            || (self.above == Above::Groups && self.kind == Kind::Lateral)
    }

    /// `filter` with each side of an `=` that converts the subquery's values
    /// computed below it. Only a whole side moves, never part of one: a `CASE`,
    /// `IFF`, `OR` or `COALESCE` still decides which rows a conversion inside it
    /// reads. The filter's conditions on the subquery alone run first, as the
    /// guards of an `AND`.
    fn compute_filter(
        self,
        filter: Filter,
        keys: &mut Vec<Added>,
    ) -> Result<Transformed<LogicalPlan>> {
        let unchanged = |filter| Ok(Transformed::no(LogicalPlan::Filter(filter)));
        if !filter.predicate.contains_outer() {
            return unchanged(filter);
        }
        let (mut outer, own): (Vec<_>, Vec<_>) = split_conjunction_owned(filter.predicate.clone())
            .into_iter()
            .partition(Expr::contains_outer);
        let several = outer.len() > 1;
        let mut computed = Vec::new();
        for conjunct in &mut outer {
            let equals = matches!(conjunct, Expr::BinaryExpr(b) if b.op == Operator::Eq);
            let side = subquery_side(conjunct)?;
            if self.above == Above::Functions && !(equals && side.is_some()) {
                // The engine can't move this one, and rejects the statement.
                return unchanged(filter);
            }
            if self.needs_keys()
                && let Some(side) = side
                // The engine reads an `IS NOT DISTINCT FROM` beside an `=` only
                // for the rows that meet the `=`, which may exclude a value
                // that fails.
                && (equals || !several || never_fails(side, filter.input.schema()))
                && !self.groups_as_written(side, filter.input.schema())?
            {
                let name = self.config.alias_generator().next("__snowmock_key");
                let column = Column::new_unqualified(&name);
                keys.push(Added {
                    key: column.clone(),
                    copy_of: None,
                });
                let side = std::mem::replace(side, Expr::Column(column));
                computed.push(Key::call(side, name));
            }
        }
        // The other columns keep a plain name for a plain column, so that the
        // engine moves conditions on them as before. A column copied for a filter
        // below has its name already.
        let mut named = BTreeMap::new();
        let mut renamed = false;
        for conjunct in &mut outer {
            let changed = std::mem::take(conjunct).transform(|expr| match expr {
                Expr::Column(column) if self.repeated.contains(&column.name) => {
                    if let Some(key) = key_of(&column, keys) {
                        return Ok(Transformed::yes(Expr::Column(key.clone())));
                    }
                    let name = named
                        .entry(column)
                        .or_insert_with(|| self.config.alias_generator().next("__snowmock_key"));
                    let key = Column::new_unqualified(name.as_str());
                    Ok(Transformed::yes(Expr::Column(key)))
                }
                expr => Ok(Transformed::no(expr)),
            })?;
            renamed |= changed.transformed;
            *conjunct = changed.data;
        }
        for (column, name) in named {
            keys.push(Added {
                key: Column::new_unqualified(&name),
                copy_of: Some(column.clone()),
            });
            computed.push(Expr::Column(column).alias(name));
        }
        let Some(predicate) = conjunction(outer).filter(|_| renamed || !computed.is_empty()) else {
            return unchanged(filter);
        };
        let input = match conjunction(own) {
            Some(own) => Arc::new(LogicalPlan::Filter(Filter::try_new(own, filter.input)?)),
            None => filter.input,
        };
        let columns = input.schema().columns().into_iter().map(Expr::from);
        let below = Projection::try_new(columns.chain(computed).collect(), input)?;
        Filter::try_new(predicate, Arc::new(LogicalPlan::Projection(below)))
            .map(|f| Transformed::yes(LogicalPlan::Filter(f)))
    }

    /// Whether the engine is right to group by the column that `side` reads.
    fn groups_as_written(self, side: &Expr, schema: &DFSchema) -> Result<bool> {
        Ok(match side {
            Expr::Column(_) => true,
            // Under `EXISTS` the engine takes an aggregate over no rows for no
            // row unless the filter compares a bare column. A window function
            // takes no other either.
            Expr::Cast(cast)
                if self.taken && !self.one_group && matches!(*cast.expr, Expr::Column(_)) =>
            {
                keeps_apart(&cast.expr.type_of(schema)?, cast.field.data_type())
            }
            _ => false,
        })
    }
}

/// The names of the columns read by correlated filters of `subquery` that the
/// engine would take for another column.
///
/// It moves these filters to a join with the subquery and finds their columns
/// there by name alone, without the table: `a.id` and `b.id` are one column
/// `id` to it, and so are a column and another output of that name
/// (<https://github.com/apache/datafusion/issues/26234>, an error since version
/// 57). It also takes two equal inputs of a join for one.
fn repeated_names(subquery: &LogicalPlan) -> BTreeSet<String> {
    let mut repeated = BTreeSet::new();
    let read = correlated_columns(subquery, &mut repeated);
    add_outputs_named_as(&read, subquery, &mut repeated);
    repeated
}

/// The columns that the correlated filters of `plan` read, as its output calls
/// them. Adds the names that are not unique on the way up to `repeated`.
fn correlated_columns(plan: &LogicalPlan, repeated: &mut BTreeSet<String>) -> BTreeSet<Column> {
    // A scope of its own.
    if matches!(plan, LogicalPlan::Subquery(_)) {
        return BTreeSet::new();
    }
    let inputs = plan.inputs();
    let mut read = BTreeSet::new();
    for (i, input) in inputs.iter().enumerate() {
        let columns = correlated_columns(input, repeated);
        for (_, other) in inputs.iter().enumerate().filter(|(j, _)| *j != i) {
            let names = columns.iter().map(|c| &c.name);
            repeated.extend(
                names
                    .filter(|name| other.schema().has_column_with_unqualified_name(name))
                    .cloned(),
            );
        }
        read.extend(columns);
    }
    match plan {
        LogicalPlan::Filter(filter) => {
            let conjuncts = split_conjunction(&filter.predicate).into_iter();
            for conjunct in conjuncts.filter(|c| c.contains_outer()) {
                read.extend(conjunct.column_refs().into_iter().cloned());
            }
        }
        LogicalPlan::Projection(_) | LogicalPlan::Aggregate(_) => {
            add_outputs_named_as(&read, plan, repeated);
        }
        LogicalPlan::SubqueryAlias(alias) => {
            add_outputs_named_as(&read, &alias.input, repeated);
            read = read
                .into_iter()
                .map(|c| Column::new(Some(alias.alias.clone()), c.name))
                .collect();
        }
        _ => {}
    }
    let mut names = BTreeSet::new();
    let twice = read.iter().filter(|c| !names.insert(&c.name));
    repeated.extend(twice.map(|c| c.name.clone()));
    read
}

/// Adds the names of `read` that `plan` gives to another output.
fn add_outputs_named_as(
    read: &BTreeSet<Column>,
    plan: &LogicalPlan,
    repeated: &mut BTreeSet<String>,
) {
    for column in read {
        // An expression without an alias, such as a cast, can have the full name
        // of the column it reads.
        let full = column.flat_name();
        let taken = plan
            .schema()
            .iter()
            .enumerate()
            .any(|(i, (table, output))| {
                let computed = || match plan {
                    LogicalPlan::Projection(p) => !matches!(p.expr.get(i), Some(Expr::Column(_))),
                    _ => false,
                };
                if output.name() == &column.name {
                    table != column.relation.as_ref() || computed()
                } else {
                    output.name() == &full
                }
            });
        if taken {
            repeated.insert(column.name.clone());
        }
    }
}

const KEY: &str = "snowmock_correlated_key";

/// A computed key, which the engine must compute where it is written (see the
/// module's documentation).
#[derive(Debug, PartialEq, Eq, Hash)]
struct Key {
    signature: Signature,
}

impl Key {
    /// `value` as the computed key `name`.
    fn call(value: Expr, name: String) -> Expr {
        let udf = ScalarUDF::from(Self {
            signature: Signature::any(1, Volatility::Volatile),
        });
        // The name says nothing to the engine; that there is metadata does.
        let metadata = FieldMetadata::from(BTreeMap::from([(KEY.to_string(), String::new())]));
        Expr::ScalarFunction(ScalarFunction::new_udf(Arc::new(udf), vec![value]))
            .alias_with_metadata(name, Some(metadata))
    }
}

impl ScalarUDFImpl for Key {
    fn name(&self) -> &'static str {
        KEY
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    /// Not so, but it stops the engine from moving a conversion that the keys use
    /// twice into a projection of its own, which could go below the filter.
    fn short_circuits(&self) -> bool {
        true
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(value) = args.arg_fields.first() else {
            return internal_err!("{KEY} takes one argument");
        };
        Ok(Arc::new(value.as_ref().clone().with_name(KEY)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.into_iter().next() else {
            return internal_err!("{KEY} takes one argument");
        };
        Ok(value)
    }
}

/// A key in the output of a node, beside the node's own columns.
struct Added {
    key: Column,
    /// The other column of the output with the same values, if there is one.
    copy_of: Option<Column>,
}

/// Whether `group_by` is a list of grouping sets that all have the column that
/// each of `keys` copies.
fn in_each_grouping_set(group_by: &[Expr], keys: &[Added]) -> bool {
    let [Expr::GroupingSet(GroupingSet::GroupingSets(sets))] = group_by else {
        return false;
    };
    keys.iter().all(|added| {
        added.copy_of.as_ref().is_some_and(|column| {
            let grouped = |e: &Expr| matches!(e, Expr::Column(c) if c == column);
            sets.iter().all(|set| set.iter().any(grouped))
        })
    })
}

/// Puts the key in the place of each of `exprs` that is the column it copies.
fn read_keys(exprs: &mut [Expr], keys: &[Added]) -> bool {
    let mut changed = false;
    for expr in exprs {
        let Expr::Column(column) = expr else { continue };
        if let Some(key) = key_of(column, keys) {
            *column = key.clone();
            changed = true;
        }
    }
    changed
}

/// The key that is a copy of `column`.
fn key_of<'a>(column: &Column, keys: &'a [Added]) -> Option<&'a Column> {
    let copy = keys.iter().find(|a| a.copy_of.as_ref() == Some(column));
    copy.map(|added| &added.key)
}

/// `expr` of a `GROUP BY`, reading keys instead of the columns they copy, under
/// its own name.
fn group_by_key(expr: Expr, keys: &[Added]) -> Result<Expr> {
    if let Expr::Column(column) = expr {
        return Ok(match key_of(&column, keys) {
            Some(key) => Expr::Column(key.clone()).alias_qualified(column.relation, column.name),
            None => Expr::Column(column),
        });
    }
    let name = expr.schema_name().to_string();
    let read = expr.transform(|expr| {
        Ok(match &expr {
            Expr::Column(column) => match key_of(column, keys) {
                Some(key) => Transformed::yes(Expr::Column(key.clone())),
                None => Transformed::no(expr),
            },
            _ => Transformed::no(expr),
        })
    })?;
    if read.transformed {
        read.data.alias_if_changed(name)
    } else {
        Ok(read.data)
    }
}

/// `plan`, whose inputs have changed, with `keys` in its output. They become the
/// names it gives them, less those it does not output. `value` is whether the
/// plan is in a scalar subquery with no aggregate above it.
fn with_keys(plan: LogicalPlan, keys: &mut Vec<Added>, value: bool) -> Result<LogicalPlan> {
    let columns = keys.iter().map(|added| Expr::Column(added.key.clone()));
    let plan = match plan {
        LogicalPlan::Projection(p) => {
            let columns = p.expr.iter().cloned().chain(columns).collect();
            let plan = Projection::try_new(columns, p.input)?;
            for added in keys.iter_mut() {
                let copied = added.copy_of.take().map(Expr::Column);
                let at = p
                    .expr
                    .iter()
                    .position(|e| Some(e.clone().unalias()) == copied);
                added.copy_of = at.map(|i| Column::from(plan.schema.qualified_field(i)));
            }
            LogicalPlan::Projection(plan)
        }
        LogicalPlan::Aggregate(a) if matches!(a.group_expr[..], [Expr::GroupingSet(_)]) => {
            group_by_keys(a, keys)?
        }
        LogicalPlan::Aggregate(a) => {
            let mut group_by = a.group_expr;
            if value {
                // The engine takes only a `GROUP BY` of columns that the
                // correlated filters read, by the names they have there. It
                // adds the other keys itself.
                let read_keys = |expr| group_by_key(expr, keys);
                group_by = group_by.into_iter().map(read_keys).collect::<Result<_>>()?;
            } else {
                group_by.extend(columns);
            }
            LogicalPlan::Aggregate(Aggregate::try_new(a.input, group_by, a.aggr_expr)?)
        }
        LogicalPlan::Window(w) => {
            // The engine moves a filter above a window function that has the
            // filter's columns in its `PARTITION BY`.
            let partition_by_keys = |expr: Expr| {
                let name = expr.schema_name().to_string();
                let read = expr.transform(|mut expr| {
                    let changed = match &mut expr {
                        Expr::WindowFunction(f) => read_keys(&mut f.params.partition_by, keys),
                        _ => false,
                    };
                    Ok(Transformed::new_transformed(expr, changed))
                })?;
                if read.transformed {
                    read.data.alias_if_changed(name)
                } else {
                    Ok(read.data)
                }
            };
            let exprs = w.window_expr.into_iter().map(partition_by_keys);
            LogicalPlan::Window(Window::try_new(exprs.collect::<Result<_>>()?, w.input)?)
        }
        plan => plan.recompute_schema()?,
    };
    if let LogicalPlan::SubqueryAlias(alias) = &plan {
        for added in keys.iter_mut() {
            added.key.relation = Some(alias.alias.clone());
            if let Some(column) = &mut added.copy_of {
                column.relation = Some(alias.alias.clone());
            }
        }
    }
    keys.retain(|added| plan.schema().has_column(&added.key));
    Ok(plan)
}

/// `aggregate` with the `keys` in its grouping sets, each in the place of the
/// column it copies, so that `GROUPING` still counts the same columns. The output
/// has the columns under their own names as well.
fn group_by_keys(aggregate: Aggregate, keys: &[Added]) -> Result<LogicalPlan> {
    if keys.is_empty() {
        return LogicalPlan::Aggregate(aggregate).recompute_schema();
    }
    let written = aggregate.schema.columns();
    let mut group_by = aggregate.group_expr;
    for expr in &mut group_by {
        if let Expr::GroupingSet(GroupingSet::GroupingSets(sets)) = expr {
            for set in sets {
                read_keys(set, keys);
            }
        }
    }
    let grouped = Aggregate::try_new(aggregate.input, group_by, aggregate.aggr_expr)?;
    let own = written
        .into_iter()
        .map(|column| match key_of(&column, keys) {
            Some(key) => Expr::Column(key.clone()).alias_qualified(column.relation, column.name),
            None => Expr::Column(column),
        });
    let columns = own.chain(keys.iter().map(|added| Expr::Column(added.key.clone())));
    Projection::try_new(columns.collect(), Arc::new(LogicalPlan::Aggregate(grouped)))
        .map(LogicalPlan::Projection)
}

/// `plan` without `keys` in its output.
fn without(plan: LogicalPlan, keys: &[Added]) -> Result<LogicalPlan> {
    if keys.is_empty() {
        return Ok(plan);
    }
    let columns = plan.schema().columns().into_iter();
    let columns = columns.filter(|c| !keys.iter().any(|added| added.key == *c));
    let columns = columns.map(Expr::from).collect();
    Projection::try_new(columns, Arc::new(plan)).map(LogicalPlan::Projection)
}

/// The side of the equality `conjunct` that reads the subquery's columns, if the
/// other reads only the outer row's.
fn subquery_side(conjunct: &mut Expr) -> Result<Option<&mut Expr>> {
    let Expr::BinaryExpr(BinaryExpr {
        left,
        op: Operator::Eq | Operator::IsNotDistinctFrom,
        right,
    }) = conjunct
    else {
        return Ok(None);
    };
    let (side, other) = if left.contains_outer() {
        (right, left)
    } else {
        (left, right)
    };
    // The engine plans a subquery where it is written.
    let nested = side.exists(|e| {
        Ok(matches!(
            e,
            Expr::ScalarSubquery(_)
                | Expr::InSubquery(_)
                | Expr::Exists(_)
                | Expr::SetComparison(_)
        ))
    })?;
    let apart = !side.contains_outer() && side.any_column_refs() && !other.any_column_refs();
    Ok((apart && !nested).then_some(side.as_mut()))
}

/// Whether `expr` is a conversion that has a result for each value: a
/// `TRY_CAST`, or a cast between dates, times and timestamps.
fn never_fails(expr: &Expr, schema: &DFSchema) -> bool {
    match expr {
        Expr::TryCast(cast) => {
            // The text may already be read in the session's zone (#1118).
            let value = crate::ltz::tried_text(&cast.expr).unwrap_or(&cast.expr);
            matches!(value, Expr::Column(_))
        }
        Expr::Cast(cast) => {
            is_temporal(cast.field.data_type())
                && matches!(&*cast.expr, Expr::Column(c)
                    if schema.data_type(c).is_ok_and(is_temporal))
        }
        _ => false,
    }
}

/// Whether a cast gives different values for different values, so that grouping
/// by the column is grouping by the cast.
fn keeps_apart(from: &DataType, to: &DataType) -> bool {
    match (from, to) {
        (DataType::Decimal128(p, s), DataType::Decimal128(to_p, to_s)) => {
            let digits = |p: u8, s: i8| i16::from(p) - i16::from(s);
            to_s >= s && digits(*to_p, *to_s) >= digits(*p, *s)
        }
        (from, DataType::Decimal128(to_p, to_s)) if from.is_integer() => {
            // An `i64` has 19 digits, a `u64` 20.
            *to_s >= 0 && i16::from(*to_p) - i16::from(*to_s) >= 20
        }
        _ => is_injective_cast(from, to),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::{Engine, tests::empty_context};

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    const T: &str = "with t as (select * from (values (1, 5), (2, 6), (3, null), (4, 5)) t(id, v)), \
         u as (select * from (values (1, 1), (2, 2), (3, 3), (3, null)) u(id, w))";

    const NONE: &[&str] = &[];

    /// The rows of `query`, sorted, as text.
    fn rows(query: &str) -> Vec<String> {
        let engine = Engine::new(PartitionStore::in_memory());
        let result = engine.query(&format!("{T} {query}"), vec![], T0);
        let result = result.unwrap_or_else(|e| panic!("{query}: {e:?}"));
        let text = |value: &Value| match value {
            Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
            Value::Null => "null".to_string(),
            other => format!("{other:?}"),
        };
        let row = |row: &Vec<Value>| row.iter().map(text).collect::<Vec<_>>().join(" ");
        let mut rows: Vec<String> = result.rows.iter().map(row).collect();
        rows.sort_unstable();
        rows
    }

    fn check(cases: &[(&str, &[&str])]) {
        for (query, expected) in cases {
            assert_eq!(rows(query), *expected, "{query}");
        }
    }

    /// Two tables in the subquery, whose `id` columns are never equal.
    const APART: &str = "from t a join t b on a.id = b.id + 1";

    /// The statements of #338.
    #[test]
    fn a_subquery_compares_columns_of_one_name_from_two_tables() {
        check(&[
            (
                "select id from t where exists (select 1 from t a, u b \
                 where b.id = t.id and a.id = t.id and a.v = 5)",
                &["1"],
            ),
            (
                &format!(
                    "select id from t where exists (select 1 {APART} \
                     where b.id = t.id and a.id = t.id)"
                ),
                NONE,
            ),
            (
                &format!("select id from t where id in (select a.id {APART} where b.id = t.id)"),
                NONE,
            ),
            (
                &format!(
                    "select id, (select count(*) {APART} where b.id = t.id and a.id = t.id) from t"
                ),
                &["1 0", "2 0", "3 0", "4 0"],
            ),
        ]);
    }

    /// Each kind of subquery, with an `=` and a range on the two columns. For
    /// `t.id` 1 to 3 there is one pair with `b.id = t.id` and `a.id = t.id + 1`.
    #[test]
    fn each_kind_of_subquery_keeps_the_columns_apart() {
        let on = format!("{APART} where b.id = t.id and a.id > t.id");
        let never = format!("{APART} where b.id = t.id and a.id < t.id");
        let equal = format!("{APART} where b.id = t.id and a.id = t.id + 1");
        for (condition, expected) in [
            (format!("exists (select 1 {on})"), &["1", "2", "3"][..]),
            (format!("exists (select 1 {never})"), NONE),
            (format!("exists (select a.id, b.id {on})"), &["1", "2", "3"]),
            (
                format!("exists (select a.id {APART} where b.id = t.id)"),
                &["1", "2", "3"],
            ),
            (format!("not exists (select 1 {on})"), &["4"]),
            (
                format!("not exists (select 1 {never})"),
                &["1", "2", "3", "4"],
            ),
            (format!("exists (select 1 {never}) or id = 4"), &["4"]),
            (format!("id + 1 in (select a.id {on})"), &["1", "2", "3"]),
            (format!("id in (select a.id {on})"), NONE),
            (
                format!("id not in (select a.id {on})"),
                &["1", "2", "3", "4"],
            ),
            (format!("id + 1 not in (select a.id {on})"), &["4"]),
            (format!("id in (select a.id {on}) or id = 4"), &["4"]),
            (format!("(select count(*) {equal}) = 1"), &["1", "2", "3"]),
            (
                format!("(select max(a.id) id {equal}) = id + 1"),
                &["1", "2", "3"],
            ),
            (
                format!("exists (select a.id {on} group by a.id)"),
                &["1", "2", "3"],
            ),
            (format!("exists (select distinct a.id {never})"), NONE),
            (
                format!("exists (select count(*) {equal} having count(*) = 0)"),
                &["4"],
            ),
        ] {
            let query = format!("select id from t where {condition}");
            assert_eq!(rows(&query), expected, "{query}");
        }
    }

    #[test]
    fn a_lateral_keeps_the_columns_apart() {
        check(&[
            (
                &format!(
                    "select t.id, n.id from t, lateral (select a.id {APART} where b.id = t.id) n"
                ),
                &["1 2", "2 3", "3 4"],
            ),
            (
                &format!(
                    "select t.id, n.c from t, lateral \
                     (select count(*) c {APART} where b.id = t.id and a.id = t.id + 1) n"
                ),
                &["1 1", "2 1", "3 1", "4 0"],
            ),
            (
                &format!(
                    "select t.id, n.id from t left join lateral \
                     (select a.id {APART} where b.id = t.id and a.id > t.id) n on true"
                ),
                &["1 2", "2 3", "3 4", "4 null"],
            ),
        ]);
    }

    #[test]
    fn any_relation_can_repeat_a_name() {
        check(&[
            // Three tables, and NULLs.
            (
                "select id from t where exists (select 1 from t a, t b, u c \
                 where a.id = t.id and b.id = t.id + 1 and c.id = t.id + 1)",
                &["1", "2"],
            ),
            (
                "select id from t where exists (select 1 from t a, t b \
                 where a.v = t.v and b.v > t.v)",
                &["1", "4"],
            ),
            // USING and NATURAL.
            (
                "select id from t where exists (select 1 from t a join u b using (id) \
                 where b.id = t.id and a.id = t.id and a.v = 5)",
                &["1"],
            ),
            (
                "select id from t where exists (select 1 from t a natural join u b \
                 where b.id = t.id and a.id < t.id)",
                NONE,
            ),
            // Derived tables, with a filter in each or above both.
            (
                "select id from t where exists (select 1 from \
                 (select a.id x from t a where a.id = t.id) p join \
                 (select a.id y from t a where a.id = t.id + 1) q on p.x < q.y)",
                &["1", "2", "3"],
            ),
            (
                "select id from t where exists (select 1 from \
                 (select a.id x, a.v from t a where a.id = t.id) p join \
                 (select a.id y, a.v from t a where a.id = t.id) q on p.v <> q.v)",
                NONE,
            ),
            (
                "select id from t where exists (select 1 from (select * from u a where a.id = t.id) p \
                 join u a on a.id = 1 and p.id = 3)",
                &["3"],
            ),
            (
                "select id from t where exists (select 1 from \
                 (select w id from u b where b.id = t.id) p where p.id is null)",
                &["3"],
            ),
            (
                "select id from t where exists (with p as (select * from t) \
                 select 1 from p a join p b on a.id = b.id + 1 where b.id = t.id and a.id = t.id)",
                NONE,
            ),
            (
                "select id from t where exists (select 1 from (select id from t union all \
                 select id from u) a, u b where a.id = t.id and b.id = t.id - 1)",
                &["2", "3", "4"],
            ),
            // The outer table has the name of one inside.
            (
                "select a.id from t a where exists (select 1 from u a, u b \
                 where b.id = 2 and a.id = b.id + 1) and exists \
                 (select 1 from t x, t y where x.id = a.id and y.id = a.id + 3)",
                &["1"],
            ),
        ]);
    }

    /// A window function and grouping sets over the two columns.
    #[test]
    fn a_partition_or_grouping_set_keeps_the_columns_apart() {
        let sets = "group by grouping sets ((a.id, b.id), (a.id, b.id, a.v))";
        check(&[
            (
                "select id from t where id in (select row_number() over \
                 (partition by a.id, b.id order by a.v) from t a, t b \
                 where a.id < t.id and b.id > t.id)",
                NONE,
            ),
            (
                "select id from t where id - 1 in (select row_number() over \
                 (partition by a.id, b.id order by a.v) from t a, t b \
                 where a.id < t.id and b.id > t.id)",
                &["2"],
            ),
            (
                &format!(
                    "select id from t where exists (select a.id, b.id, count(*) from t a, t b \
                     where a.id = t.id and b.id = t.id + 1 {sets} having b.id > 2)"
                ),
                &["2", "3"],
            ),
            (
                &format!(
                    "select id from t where exists (select grouping(a.v) from t a, t b \
                     where a.id = t.id and b.id = t.id + 1 {sets} having grouping(a.v) = 1)"
                ),
                &["1", "2", "3"],
            ),
            // The engine adds a compared column to `PARTITION BY`, but not a cast.
            (
                ", x as (select id::decimal(10, 0) id from t) select id from x where 1 in \
                 (select row_number() over (order by u.w) from u where u.id = x.id)",
                &["1", "2", "3"],
            ),
            // One column compared at two levels has one other name.
            (
                "select id from t where exists (select p.id, count(*) from \
                 (select a.id from t a where a.id = t.id) p, u q where p.id = t.id \
                 group by grouping sets ((p.id), (p.id, q.w)))",
                &["1", "2", "3", "4"],
            ),
            (
                "select id from t where id - 2 in (select row_number() over \
                 (partition by p.id, q.id order by q.v) from \
                 (select a.id from t a where a.id < t.id) p, t q \
                 where p.id < t.id and q.id > t.id)",
                &["3"],
            ),
        ]);
    }

    /// Snowflake refuses any `GROUP BY` here (recorded 2026-12-25), and the engine could
    /// repeat outer rows (#346).
    #[test]
    fn a_scalar_subquery_cant_group() {
        let engine = Engine::new(PartitionStore::in_memory());
        for group_by in [
            "a.id, b.id",
            "b.id",
            "a.id + 1",
            "a.id, b.id having b.id > 2",
        ] {
            let query = format!(
                "{T} select id, (select count(*) from t a, t b \
                 where a.id = t.id and b.id = t.id + 1 group by {group_by}) from t"
            );
            let error = engine.query(&query, vec![], T0).unwrap_err();
            assert_eq!(error.code, "002031", "{query}");
        }
    }

    #[test]
    fn a_nested_subquery_keeps_the_columns_apart() {
        check(&[
            (
                "select id from t where exists (select 1 from t a, t b \
                 where a.id = t.id and b.id = t.id + 1 and exists \
                 (select 1 from u c, u d where c.id = a.id and d.id = b.id))",
                &["1", "2"],
            ),
            (
                "select id from t where exists (select 1 from t a, t b \
                 where a.id = t.id and b.id = t.id + 1 and \
                 (select count(*) from u c, u d where c.id = a.id and d.id = b.id) = 2)",
                &["2"],
            ),
        ]);
    }

    /// The statement of #339.
    #[test]
    fn a_count_of_no_rows_is_0_under_a_constant_having() {
        let count = |having: &str| {
            format!("select id, (select count(*) from u where u.id = t.id having {having}) from t")
        };
        check(&[
            (&count("1 = 1"), &["1 1", "2 1", "3 2", "4 0"]),
            (&count("count(*) >= 0"), &["1 1", "2 1", "3 2", "4 0"]),
            (&count("1 = 0"), &["1 0", "2 0", "3 0", "4 0"]),
            (
                "select id from t where (select count(*) from u where u.id = t.id having 1 = 1) = 0",
                &["4"],
            ),
        ]);
    }

    /// The engine can't plan a `LATERAL` that lost its outer column.
    #[test]
    fn an_always_false_filter_over_a_correlated_one_gives_no_row() {
        check(&[(
            "select t.id, n.w from t, lateral \
             (select p.w from (select * from u where u.id = t.id) p where 1 = 0) n",
            NONE,
        )]);
    }

    /// Without a repeated name, or where the engine finds the right column
    /// anyway, no column gets another name.
    #[tokio::test]
    async fn columns_with_a_name_of_their_own_keep_it() {
        let ctx = empty_context();
        let tables = "with t as (select * from (values (1, 2)) t(id, v)), \
                      u as (select * from (values (1, 2)) u(id, w))";
        for (condition, renamed) in [
            ("exists (select 1 from u where u.id = t.id)", false),
            (
                "exists (select 1 from u a join u b on a.id = b.id where b.id = t.id)",
                false,
            ),
            (
                "t.id in (select a.id from u a, u b where a.id = b.w and a.w = t.v)",
                false,
            ),
            (
                "(select count(*) from u a, u b where a.id = t.id and b.w = t.v) > 0",
                false,
            ),
            (
                "exists (select 1 from u a, u b where a.id = t.id and b.id = t.id)",
                true,
            ),
        ] {
            let sql = format!("{tables} select t.id from t where {condition}");
            let plan = ctx.sql(&sql).await.unwrap().into_optimized_plan().unwrap();
            let plan = plan.display_indent().to_string();
            assert_eq!(
                plan.contains("__snowmock_key"),
                renamed,
                "{condition}\n{plan}"
            );
        }
    }

    /// The engine groups by the columns of a filter that it moves out, so rows
    /// that `DISTINCT` should merge would stay apart (#899).
    #[test]
    fn a_lateral_that_would_repeat_rows_is_refused() {
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (values (0), (5)) po(k), lateral";
        let pb = "(values (1, 1), (1, 2), (2, 3)) pb(x, y)";
        for lateral in [
            format!("(select distinct x from {pb} where y > po.k)"),
            format!("(select x from {pb} where y <> po.k group by x)"),
            format!("(select distinct x from {pb} where y = po.k or x > po.k)"),
            // A column of the inner table under its own name again.
            "(select distinct pb.y x from (select x as y from (values (1, 1), (1, 2)) pb(x, y) \
             where pb.y > po.k) as pb)"
                .to_string(),
        ] {
            let sql = format!("select po.k, s.x {from} {lateral} s");
            let error = engine.query(&sql, vec![], T0).unwrap_err();
            assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {error}");
        }
        // The same in a query inside another (#827).
        let lateral = format!("(select distinct x from {pb} where y > po.k) s");
        for sql in [
            format!("select * from (select po.k, s.x {from} {lateral}) q"),
            format!("select (select count(*) {from} {lateral})"),
            format!("select 1 where exists (select 1 {from} {lateral} having count(*) = 3)"),
            format!(
                "select po.k, s.x {from} \
                 (select * from (select distinct x from {pb} where y > po.k) d) s"
            ),
            format!(
                "select po.k, s.x {from} \
                 (select distinct x from (select x from {pb} where y > po.k) d) s"
            ),
            format!(
                "select po.k, s.x {from} (select v.x from (values (1)) z(z), lateral \
                 (select distinct x from {pb} where y > po.k) v) s"
            ),
        ] {
            let error = engine.query(&sql, vec![], T0).unwrap_err();
            assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {error}");
            // Not a failure of the engine, which has the same code.
            assert!(
                error.message.contains("a LATERAL with DISTINCT"),
                "{sql}: {error}"
            );
        }
        // Rows that repeat change nothing for `EXISTS` and `IN`.
        let sql = format!(
            "select po.k from (values (0), (5)) po(k) where exists \
             (select distinct x from {pb} where y > po.k)"
        );
        assert_eq!(engine.query(&sql, vec![], T0).unwrap().rows.len(), 1);
        // An `=` gives the columns of the filter one value, and `DISTINCT` may
        // group by them already.
        for (lateral, rows) in [
            (
                format!("(select distinct x from {pb} where y = po.k + 1)"),
                1,
            ),
            (
                format!("(select distinct x, y from {pb} where y > po.k)"),
                3,
            ),
            (format!("(select x from {pb} where y > po.k)"), 3),
            // A `LATERAL` further in compares its own outer row.
            (
                "(select distinct t.x from (values (1, 1), (1, 2), (2, 3)) t(x, y), lateral \
                 (select u.y from (values (3)) u(y) where u.y > t.y) v where t.x = po.k)"
                    .to_string(),
                0,
            ),
        ] {
            let sql = format!("select po.k, s.x {from} {lateral} s");
            let got = engine.query(&sql, vec![], T0).unwrap().rows;
            assert_eq!(got.len(), rows, "{sql}");
        }
    }
}
