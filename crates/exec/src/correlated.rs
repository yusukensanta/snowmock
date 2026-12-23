//! Correlated subqueries that group by a converted value.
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

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::datatypes::{DataType, FieldRef};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::nested_struct::is_injective_cast;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, ExprSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::utils::{conjunction, split_conjunction_owned};
use datafusion::logical_expr::{
    Aggregate, BinaryExpr, ColumnarValue, Expr, ExprSchemable, Filter, LogicalPlan, Operator,
    Projection, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Subquery,
    Volatility, check_subquery_expr,
};
use datafusion::optimizer::decorrelate::PullUpCorrelatedExpr;
use datafusion::optimizer::optimizer::{ApplyOrder, Optimizer};
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

use crate::in_names::NameInOutputs;

/// The engine's rules, with [`NameInOutputs`] and [`ComputeCorrelatedKeys`] before
/// the first one that decorrelates.
pub(crate) fn optimizer_rules() -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    let mut rules = Optimizer::new().rules;
    let at = rules
        .iter()
        .position(|rule| rule.name() == "decorrelate_predicate_subquery")
        .unwrap_or(rules.len());
    rules.insert(at, Arc::new(ComputeCorrelatedKeys));
    rules.insert(at, Arc::new(NameInOutputs));
    rules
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
    let scope = Scope {
        kind,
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
    fn compute(self, plan: LogicalPlan) -> Result<(Transformed<LogicalPlan>, Vec<Column>)> {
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
        let plan = plan.map_children(|input| {
            let (input, computed) = inputs.compute(input)?;
            if passes {
                keys.extend(computed);
                Ok(input)
            } else {
                input.map_data(|input| without(input, &computed))
            }
        })?;
        let mut plan = if plan.transformed {
            Transformed::yes(with_keys(plan.data, &mut keys)?)
        } else {
            plan
        };
        if self.needs_keys()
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
        keys: &mut Vec<Column>,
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
            if let Some(side) = side
                // The engine reads an `IS NOT DISTINCT FROM` beside an `=` only
                // for the rows that meet the `=`, which may exclude a value
                // that fails.
                && (equals || !several || never_fails(side, filter.input.schema()))
                && !self.groups_as_written(side, filter.input.schema())?
            {
                let name = self.config.alias_generator().next("__snowmock_key");
                let column = Column::new_unqualified(&name);
                keys.push(column.clone());
                let side = std::mem::replace(side, Expr::Column(column));
                computed.push(Key::call(side, name));
            }
        }
        let Some(predicate) = conjunction(outer).filter(|_| !computed.is_empty()) else {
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
            // row unless the filter compares a bare column.
            Expr::Cast(cast) if !self.one_group && matches!(*cast.expr, Expr::Column(_)) => {
                keeps_apart(&cast.expr.get_type(schema)?, cast.field.data_type())
            }
            _ => false,
        })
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

/// `plan`, whose inputs have changed, with `keys` in its output. They become the
/// names it gives them, less those it does not output.
fn with_keys(plan: LogicalPlan, keys: &mut Vec<Column>) -> Result<LogicalPlan> {
    let columns = keys.iter().cloned().map(Expr::Column);
    let plan = match plan {
        LogicalPlan::Projection(p) => LogicalPlan::Projection(Projection::try_new(
            p.expr.into_iter().chain(columns).collect(),
            p.input,
        )?),
        LogicalPlan::Aggregate(a) => LogicalPlan::Aggregate(Aggregate::try_new(
            a.input,
            a.group_expr.into_iter().chain(columns).collect(),
            a.aggr_expr,
        )?),
        plan => plan.recompute_schema()?,
    };
    if let LogicalPlan::SubqueryAlias(alias) = &plan {
        for key in keys.iter_mut() {
            key.relation = Some(alias.alias.clone());
        }
    }
    keys.retain(|key| plan.schema().has_column(key));
    Ok(plan)
}

/// `plan` without `keys` in its output.
fn without(plan: LogicalPlan, keys: &[Column]) -> Result<LogicalPlan> {
    if keys.is_empty() {
        return Ok(plan);
    }
    let columns = plan.schema().columns().into_iter();
    let columns = columns.filter(|c| !keys.contains(c)).map(Expr::from);
    Projection::try_new(columns.collect(), Arc::new(plan)).map(LogicalPlan::Projection)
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
        Expr::TryCast(cast) => matches!(*cast.expr, Expr::Column(_)),
        Expr::Cast(cast) => {
            cast.field.data_type().is_temporal()
                && matches!(&*cast.expr, Expr::Column(c)
                    if schema.data_type(c).is_ok_and(DataType::is_temporal))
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
        _ => is_injective_cast(from, to),
    }
}
