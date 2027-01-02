//! Conditions that can fail read only the rows the conditions before them keep.
//!
//! In `WITH c AS (SELECT s::DATE dd FROM y WHERE k = 'd') … WHERE dd >= …` the
//! engine moves the outer condition into the inner filter, which is what
//! Snowflake does too. Snowflake then reads `s::DATE` only where `k = 'd'`. The
//! engine may read it on every row, and so fail on text the CTE excludes:
//!
//! - its `AND` skips the rows an earlier condition excludes only when at most a
//!   fifth of a batch is left, and its `OR` only when at most a fifth is undecided;
//! - its filter pushdown reorders the conditions of a filter when one of them
//!   calls a function or when one makes another redundant;
//! - its filter pushdown moves a condition below a join whose own condition
//!   would have excluded the row;
//! - its projection pushdown moves a conversion in a select list below the
//!   filter when that makes the rows narrower;
//! - its common subexpression elimination computes a conversion used twice
//!   below the filter.
//!
//! This module corrects each where it happens. The filter pushdown and the
//! elimination are wrapped ([`PushDownFilters`], [`EliminateCommon`]), a
//! projection that can fail is pinned above its input ([`PinProjections`]), and
//! as the last step a filter evaluates each condition that can fail on the rows
//! that those before it keep ([`GuardFilters`]).
//!
//! A condition that can fail stays above a join, and a copy that can't goes
//! below it ([`early`]), so table scans still prune with it. Not every condition
//! has a copy. A row that only such a condition excludes now reaches the join,
//! and a conversion there that didn't read it before can fail on it. Sums,
//! products, rounding and parts of dates go below a join as they are
//! ([`Class::Edge`]).

use crate::instants::{Stamp, is_temporal};
use crate::typing::{IsBytes as _, TypeOf as _};
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use arrow::datatypes::{DataType, Schema};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, JoinSide, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions::core::nullif;
use datafusion::logical_expr;
use datafusion::logical_expr::execution_props::ExecutionProps;
use datafusion::logical_expr::expr::{Case, ScalarFunction};
use datafusion::logical_expr::physical_planning_context::PhysicalPlanningContext;
use datafusion::logical_expr::utils::{
    conjunction, disjunction, split_binary_owned, split_conjunction_owned,
};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, Filter, Join, JoinType, LogicalPlan, Operator, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, TryCast, Volatility, when,
};
use datafusion::optimizer::OptimizerConfig;
use datafusion::optimizer::optimizer::{ApplyOrder, OptimizerRule};
use datafusion::optimizer::push_down_filter::PushDownFilter;
use datafusion::optimizer::simplify_expressions::simplify_predicates;
use datafusion::physical_expr::expressions::{
    BinaryExpr, CaseExpr, CastExpr, Column, InListExpr, IsNotNullExpr, IsNullExpr, LikeExpr,
    Literal, NegativeExpr, NotExpr, TryCastExpr, lit,
};
use datafusion::physical_expr::scalar_subquery::ScalarSubqueryExpr;
use datafusion::physical_expr::utils::{collect_columns, split_conjunction};
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr, create_physical_expr};
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_optimizer::optimizer::PhysicalOptimizer;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::coop::CooperativeExec;
use datafusion::physical_plan::execution_plan::replace_children_if_necessary;
use datafusion::physical_plan::filter::{FilterExec, FilterExecBuilder};
use datafusion::physical_plan::joins::utils::JoinFilter;
use datafusion::physical_plan::joins::{HashJoinExec, NestedLoopJoinExec};
use datafusion::physical_plan::projection::{ProjectionExec, ProjectionExpr};
use datafusion::physical_plan::recursive_query::RecursiveQueryExec;
use snowmock_sql::{CAST_BINARY_LENGTH, CAST_VARCHAR_LENGTH};

use crate::arith_chains;
use crate::chains;
use crate::decode;
use crate::domains;
use crate::float_step;
use crate::format_funcs;
use crate::guarded_filter::GuardedFilter;
use crate::in_order::InOrder;
use crate::lazy::{self, BETWEEN, Lazy};
use crate::limits::{KeepLimits, TopGroups};
use crate::long::{KeepOrder, LISTED, LONG, balance, balanced};
use crate::ltz::{STAMP_CAST, TRY_STAMP_CAST};
use crate::missing_sorts::AddMissingSorts;
use crate::regexp;
use crate::sign;
use crate::timestamp_tz;
use crate::week::FUNCTIONS;

/// `rules` with this module's in place of the engine's.
pub(crate) fn optimizer_rules(
    mut rules: Vec<Arc<dyn OptimizerRule + Send + Sync>>,
) -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    for rule in &mut rules {
        match rule.name() {
            "push_down_filter" => *rule = Arc::new(PushDownFilters(PushDownFilter::new())),
            "common_sub_expression_eliminate" => {
                *rule = Arc::new(EliminateCommon(Arc::clone(rule)));
            }
            _ => {}
        }
    }
    let at = rules
        .iter()
        .position(|r| r.name() == "simplify_expressions");
    rules.insert(at.unwrap_or(0), Arc::new(KeepOrder));
    rules
}

/// The engine's physical rules, with this module's.
pub(crate) fn physical_optimizer_rules() -> Vec<Arc<dyn PhysicalOptimizerRule + Send + Sync>> {
    let mut rules = PhysicalOptimizer::new().rules;
    // Table scans take no filters here, so all this rule does is to join a filter
    // with one below it, the outer condition first. (The rule of the same name at
    // the end of the list passes on what joins and sorts learn as they run.)
    if let Some(at) = rules.iter().position(|r| r.name() == "FilterPushdown") {
        rules.remove(at);
    }
    for rule in &mut rules {
        if rule.name() == "LimitAggregation" {
            *rule = Arc::new(TopGroups);
        } else if rule.name() == "EnsureRequirements" {
            *rule = Arc::new(KeepLimits(Arc::clone(rule)));
        }
    }
    let at = rules.iter().position(|r| r.name() == "ProjectionPushdown");
    rules.insert(at.unwrap_or(rules.len()), Arc::new(PinProjections));
    rules.push(Arc::new(GuardFilters));
    rules.push(Arc::new(AddMissingSorts));
    rules
}

/// The plan that is about to run, with its joins, unnestings and sources made fit to run.
///
/// A join can make batch after batch from rows that it holds, without asking a source
/// that would give the engine's thread up, so a cancelled statement would keep the thread
/// to its end. A step above it, and above an unnesting, gives the thread up, above
/// [`MOST_STEPS`] of them at most: each takes a part of what a task may do before it does
/// so, and a plan with more than 128 of them inside each other would never get to its
/// rows.
///
/// A join or a source can also give a batch of no rows. The engine's `CASE` answers one
/// with a constant branch as a constant, of which a function then has no value to take
/// (#1498), so a filter that keeps every row goes above each. It passes no such batch on.
/// Its batch size of 1 keeps every other batch as it comes: a larger one would hold rows
/// back until it is full, and a `LIMIT` above would wait for them.
pub(crate) fn runnable(plan: Arc<dyn ExecutionPlan>) -> Result<Arc<dyn ExecutionPlan>> {
    let mut left = MOST_STEPS;
    plan.transform_up(|mut node| {
        let makes_rows = node.name().ends_with("JoinExec") || node.name() == "UnnestExec";
        if !(makes_rows || node.children().is_empty()) {
            return Ok(Transformed::no(node));
        }
        if makes_rows && left > 0 {
            left -= 1;
            node = Arc::new(CooperativeExec::new(node));
        }
        let with_rows = FilterExecBuilder::new(lit(true), node)
            .with_batch_size(1)
            .build()?;
        Ok(Transformed::yes(Arc::new(with_rows)))
    })
    .map(|rewritten| rewritten.data)
}

/// The steps that give the thread up that [`runnable`] adds at most.
const MOST_STEPS: usize = 32;

/// The engine's filter pushdown, which keeps the order of conditions and leaves
/// one that can fail above a join.
#[derive(Debug)]
struct PushDownFilters(PushDownFilter);

impl OptimizerRule for PushDownFilters {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        self.0.apply_order()
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        let LogicalPlan::Filter(mut filter) = plan else {
            return self.0.rewrite(plan, config)?.transform_data(balance);
        };
        let opened = chains::start_as_written(std::mem::take(&mut filter.predicate))?;
        filter.predicate = opened.data;
        // The filters below come first, as the engine has it.
        let mut conditions = split_conjunction_owned(filter.predicate.clone());
        let mut input = Arc::clone(&filter.input);
        while let LogicalPlan::Filter(below) = input.as_ref() {
            conditions.splice(0..0, split_conjunction_owned(below.predicate.clone()));
            input = Arc::clone(&below.input);
        }
        let mut known = HashSet::new();
        conditions.retain(|c| c.is_volatile() || known.insert(Early::key(c)));
        // The engine leaves the order alone when there is nothing to simplify.
        let mut pushed = simplify(conditions, &[])?;
        // With filters below joined to it, this one must not be passed on as it was,
        // or the engine joins them in its own order.
        let merged = !Arc::ptr_eq(&input, &filter.input);
        let mut held = Vec::new();
        if let LogicalPlan::Join(join) = input.as_ref() {
            // Without the others the engine sees that no row is kept, and reads none.
            if pushed.iter().any(never_true) {
                pushed = vec![constant(false)];
            }
            let mut copied = Vec::new();
            for condition in std::mem::take(&mut pushed) {
                let side = side_of(&condition, join);
                let class = side.and_then(|_| class_of(&condition, input.schema()));
                if class.is_none_or(|(class, _)| class < Class::Angle) {
                    pushed.push(condition);
                    continue;
                }
                // A join can return each row many times, so drop below it what
                // the condition is sure to drop above it.
                if side.is_some_and(|side| keeps_rows(join.join_type, side)) {
                    copied.push(condition.clone());
                }
                held.push(condition);
            }
            for condition in equal_to_any(copied, true, input.schema())? {
                pushed.extend(early(&condition, input.schema())?);
            }
        }
        let reordered = loses_order(&pushed, input.schema());
        let mut plan = match conjunction(pushed) {
            Some(pushed)
                if !merged
                    && !reordered
                    && held.is_empty()
                    && pushed == filter.predicate
                    && lazy::ranges(&pushed)?.is_none() =>
            {
                self.0.rewrite(LogicalPlan::Filter(filter), config)?
            }
            Some(pushed) => {
                let ranges = lazy::ranges(&pushed)?;
                let has_ranges = ranges.is_some();
                let mut pushed = ranges.unwrap_or(pushed);
                if reordered {
                    pushed = Placed::calls(pushed);
                }
                let filter = Filter::try_new(pushed, input)?;
                let mut plan = self.0.rewrite(LogicalPlan::Filter(filter), config)?;
                if reordered {
                    plan.data = Placed::removed(plan.data)?;
                }
                if has_ranges {
                    plan.data = lazy::calls(plan.data)?;
                }
                plan.transformed = true;
                plan
            }
            None if !merged && held.len() == 1 && held.first() == Some(&filter.predicate) => {
                return Ok(Transformed::no(LogicalPlan::Filter(filter)));
            }
            None => Transformed::yes(Arc::unwrap_or_clone(input)),
        };
        if let Some(held) = conjunction(held) {
            plan.data = LogicalPlan::Filter(Filter::try_new(held, Arc::new(plan.data))?);
        }
        plan.transformed |= opened.transformed;
        plan.transform_data(balance)
    }
}

/// Whether the engine's filter pushdown would move one of `conditions` that can fail before
/// another one: it puts those with a call or a pattern last.
fn loses_order(conditions: &[Expr], schema: &DFSchema) -> bool {
    let mut any_last = false;
    conditions.iter().any(|condition| {
        let last = condition.exists(|e| {
            Ok(match e {
                Expr::ScalarFunction(f) => f.func.name() != BETWEEN,
                Expr::BinaryExpr(b) => {
                    !(b.op.is_logic_operator()
                        || b.op.supports_propagation()
                        || b.op.is_numerical_operators())
                }
                Expr::Like(_)
                | Expr::SimilarTo(_)
                | Expr::Exists(_)
                | Expr::InSubquery(_)
                | Expr::ScalarSubquery(_) => true,
                _ => false,
            })
        });
        // The closure never fails.
        if last.unwrap_or(true) {
            // Snowflake evaluates `Text` late too.
            any_last |= class_of(condition, schema).is_none_or(|(class, _)| class != Class::Text);
            return false;
        }
        any_last
            && compared_column(condition).is_none()
            && class_of(condition, schema).is_none_or(|(class, _)| class >= Class::Angle)
    })
}

/// The call that each condition of a filter is in while the engine's filter pushdown runs,
/// which then keeps their order: it puts those with a call last, and all have one.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Placed {
    signature: Signature,
}

const PLACED: &str = "snowmock_placed";

impl Placed {
    fn calls(predicate: Expr) -> Expr {
        let udf = Arc::new(ScalarUDF::from(Self {
            signature: Signature::any(1, Volatility::Immutable),
        }));
        let call = |e| Expr::ScalarFunction(ScalarFunction::new_udf(Arc::clone(&udf), vec![e]));
        let conditions = split_conjunction_owned(predicate).into_iter().map(call);
        // A filter has at least one.
        conjunction(conditions).unwrap_or_else(|| constant(true))
    }

    /// `plan` with the conditions in place of their calls.
    fn removed(plan: LogicalPlan) -> Result<LogicalPlan> {
        let removed = plan.transform_down(|node| {
            let mut node = node.map_expressions(|e| {
                e.transform_down(|e| match e {
                    Expr::ScalarFunction(mut f) if f.func.name() == PLACED => {
                        Ok(Transformed::yes(f.args.pop().unwrap_or_default()))
                    }
                    e => Ok(Transformed::no(e)),
                })
            })?;
            // As in [`lazy::calls`].
            if let LogicalPlan::TableScan(scan) = &mut node.data {
                let mut seen = HashSet::new();
                scan.filters.retain(|filter| seen.insert(filter.clone()));
            }
            Ok(node)
        })?;
        Ok(removed.data)
    }
}

impl ScalarUDFImpl for Placed {
    fn name(&self) -> &'static str {
        PLACED
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    /// The engine asks whether a condition is true for a row of NULLs.
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(condition) = args.args.into_iter().next() else {
            return internal_err!("{PLACED} takes one condition");
        };
        Ok(condition)
    }
}

/// Whether `condition` is a constant that keeps no row.
fn never_true(condition: &Expr) -> bool {
    matches!(condition.as_literal(), Some(value)
        if value.is_null() || *value == ScalarValue::from(false))
}

/// The side of `join` that has all columns of `condition`.
fn side_of(condition: &Expr, join: &Join) -> Option<JoinSide> {
    let columns = condition.column_refs();
    let has = |side: &LogicalPlan| {
        columns
            .iter()
            .all(|c| side.schema().is_column_from_schema(c))
    };
    if has(&join.left) {
        Some(JoinSide::Left)
    } else {
        has(&join.right).then_some(JoinSide::Right)
    }
}

/// Whether each row of `side` that a join returns is a row of its input, not
/// NULLs in place of one.
fn keeps_rows(join: JoinType, side: JoinSide) -> bool {
    use JoinType::{
        Inner, Left, LeftAnti, LeftMark, LeftSemi, Right, RightAnti, RightMark, RightSemi,
    };
    match join {
        Inner => true,
        Left | LeftSemi | LeftAnti | LeftMark => side == JoinSide::Left,
        Right | RightSemi | RightAnti | RightMark => side == JoinSide::Right,
        JoinType::Full => false,
    }
}

/// `condition`, which can fail, in a form that can't, to evaluate early: a
/// comparison whose conversion fails is taken as true. `None` if nothing useful is
/// left, or if the copy would be too large ([`LARGEST`]).
fn early(condition: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    let side = |side: &Expr| {
        let has_sides =
            matches!(side, Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or));
        if !has_sides && never_fails(side, schema) {
            return Ok(Some(side.clone()));
        }
        early(side, schema)
    };
    if let Expr::BinaryExpr(b) = condition {
        if b.op == Operator::And {
            return Ok(match (side(&b.left)?, side(&b.right)?) {
                (Some(left), Some(right)) => Some(left.and(right)),
                (left, right) => left.or(right),
            });
        }
        if b.op == Operator::Or {
            let sides = split_binary_owned(condition.clone(), Operator::Or);
            let sides = equal_to_any(sides, false, schema)?;
            let sides = sides.iter().map(side).collect::<Result<Option<Vec<_>>>>()?;
            return Ok(sides.and_then(disjunction));
        }
    }
    let copy = EarlyCopy::new(schema);
    // The copy can't fail, so the order of its sides doesn't matter.
    let once = chains::as_written(condition.clone())?
        // Each step of a long chain fails by itself, whatever the operands after it are.
        .transform_data(arith_chains::as_nested)?
        .transform_data(|e| arith_chains::without_casts(e, schema))?
        .data
        // A `DECODE` that evaluates its first argument once is copied as one
        // that repeats it, from the inside out, so that the comparisons with
        // constants are in one `CASE` again before the next one is written out.
        .transform_up(|e| {
            // Where `operand_once` can't take the copies out again, it won't fit.
            match decode::written_out(e, 8 * LARGEST) {
                (e, None) => operand_once(e?, schema),
                (e, Some(true)) => {
                    let case = e?.transform_up(|e| operand_once(e, schema))?;
                    copy.fits(&case.data);
                    Ok(Transformed::yes(case.data))
                }
                (e, Some(false)) => {
                    copy.too_large.set(true);
                    Ok(Transformed::no(e?))
                }
            }
        })?;
    let once = once.data;
    if copy.too_large.get() {
        return Ok(None);
    }
    if !copy.fits(&once) {
        return Ok(None);
    }
    let tried = copy.tried(&once)?.data;
    if copy.too_large.get() || !never_fails(&tried, schema) {
        return Ok(None);
    }
    let failed = copy.failed(&once)?.unwrap_or_else(|| constant(false));
    if copy.too_large.get() {
        return Ok(None);
    }
    let strict = copy.null_if_any_fails(&once)?;
    let early = Early::call(condition, tried, failed, strict)?;
    Ok(copy.fits(&early).then_some(early))
}

/// Whether `expr` has a result for every row, but for those at the end of a type's range.
pub(crate) fn never_fails(expr: &Expr, schema: &DFSchema) -> bool {
    class_of(expr, schema).is_some_and(|(class, _)| class < Class::Angle)
}

/// `sides` of an `OR`, with those that compare one conversion with constants of
/// its type as one `IN` list in the place of the first, which converts once. The
/// engine makes the same list of the condition itself, but later. If `negated`,
/// sides of an `AND`, and a `NOT IN` list of those with `<>`.
fn equal_to_any(sides: Vec<Expr>, negated: bool, schema: &DFSchema) -> Result<Vec<Expr>> {
    let op = if negated {
        Operator::NotEq
    } else {
        Operator::Eq
    };
    let mut lists: HashMap<Expr, usize> = HashMap::new();
    let mut result: Vec<Expr> = Vec::with_capacity(sides.len());
    for side in sides {
        if let Expr::BinaryExpr(b) = &side
            && b.op == op
            && !matches!(b.left.as_ref(), Expr::Column(_))
            && is_exact(b, schema)?
        {
            let at = *lists.entry(b.left.as_ref().clone()).or_insert(result.len());
            let value = b.right.as_ref().clone();
            match result.get_mut(at) {
                None => result.push(side),
                Some(Expr::InList(i)) => i.list.push(value),
                Some(first) => {
                    if let Expr::BinaryExpr(f) = std::mem::take(first) {
                        *first = f.left.in_list(vec![*f.right, value], negated);
                    }
                }
            }
        } else {
            result.push(side);
        }
    }
    Ok(result)
}

/// Whether `comparison` is one with a constant of the same type that is equal to a
/// value only if it is the same: zero is equal to -0, and NaN may be to NaN.
fn is_exact(comparison: &logical_expr::BinaryExpr, schema: &DFSchema) -> Result<bool> {
    let Some(value) = comparison.right.as_literal() else {
        return Ok(false);
    };
    let special = match value {
        ScalarValue::Float64(Some(value)) => *value == 0.0 || value.is_nan(),
        value => value.data_type().is_floating(),
    };
    let left = &comparison.left;
    Ok(!special && !left.is_volatile() && left.type_of(schema)? == value.data_type())
}

/// A `CASE` that compares one expression with a constant in every branch, as
/// `DECODE` does, in the form `CASE expr WHEN …`, which evaluates it once.
fn operand_once(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let Expr::Case(case) = &expr else {
        return Ok(Transformed::no(expr));
    };
    let mut operand: Option<&Box<Expr>> = None;
    let mut codes = Vec::new();
    // What a NULL gives, which no other branch is for.
    let mut null = None;
    for (when, then) in &case.when_then_expr {
        let Expr::BinaryExpr(b) = lazy::shown(when) else {
            return Ok(Transformed::no(expr));
        };
        if case.expr.is_some()
            || !matches!(b.op, Operator::Eq | Operator::IsNotDistinctFrom)
            || operand.is_some_and(|operand| *operand != b.left)
            || !is_exact(b, schema)?
        {
            return Ok(Transformed::no(expr));
        }
        operand = Some(&b.left);
        if !b.right.as_literal().is_some_and(ScalarValue::is_null) {
            codes.push((b.right.clone(), then.clone()));
        } else if b.op == Operator::IsNotDistinctFrom && null.is_none() {
            null = Some(then.clone());
        }
    }
    let Some(operand) = operand.filter(|_| codes.len() > 1) else {
        return Ok(Transformed::no(expr));
    };
    let mut once = Expr::Case(Case::new(
        Some(operand.clone()),
        codes,
        case.else_expr.clone(),
    ));
    if let Some(then) = null {
        let is_null = Box::new(operand.as_ref().clone().is_null());
        once = Expr::Case(Case::new(None, vec![(is_null, then)], Some(Box::new(once))));
    }
    Ok(Transformed::yes(once))
}

/// The most nodes (columns, operators and calls, not constants, so that lists can
/// have any length) that a comparison and its early copy can have. The copy repeats
/// parts of the comparison for each level above them, so without a limit planning
/// nested ones takes seconds.
const LARGEST: usize = 150;

/// Builds an early copy, and stops when a part of it is too large.
struct EarlyCopy<'a> {
    schema: &'a DFSchema,
    /// Whether to give up. What is built from then on is of no use.
    too_large: Cell<bool>,
}

impl<'a> EarlyCopy<'a> {
    fn new(schema: &'a DFSchema) -> Self {
        let too_large = Cell::new(false);
        Self { schema, too_large }
    }

    /// Whether `expr` has at most [`LARGEST`] nodes. Doesn't look at more of them.
    fn fits(&self, expr: &Expr) -> bool {
        let mut nodes = 0;
        // The closure never fails.
        let _ = expr.apply(|e| {
            nodes += usize::from(e.as_literal().is_none());
            Ok(if nodes > LARGEST {
                TreeNodeRecursion::Stop
            } else {
                TreeNodeRecursion::Continue
            })
        });
        let fits = nodes <= LARGEST;
        if !fits {
            self.too_large.set(true);
        }
        fits
    }

    /// `expr` with NULL where a conversion or division in it would fail.
    fn tried(&self, expr: &Expr) -> Result<Transformed<Expr>> {
        expr.clone().transform_up(|e| tried_here(e, self.schema))
    }

    /// Whether `expr` would fail on a row, as an expression that can't. `None` if it
    /// never does.
    fn failed(&self, expr: &Expr) -> Result<Option<Expr>> {
        if self.too_large.get() {
            return Ok(None);
        }
        if let Expr::Case(case) = expr {
            let mut failures = Vec::new();
            let mut decides = |e: &Expr| {
                failures.extend(self.failed(e)?);
                Ok::<_, DataFusionError>(Box::new(self.tried(e)?.data))
            };
            let base = case.expr.as_deref().map(&mut decides).transpose()?;
            let whens = case.when_then_expr.iter();
            let whens = whens.map(|(when, _)| decides(when));
            let whens = whens.collect::<Result<Vec<_>>>()?;
            // If none of those fails, only the branch that is chosen counts.
            let branch = |then: &Expr| {
                let failed = self.failed(then)?.unwrap_or_else(|| constant(false));
                Ok::<_, DataFusionError>(Box::new(failed))
            };
            let thens = case.when_then_expr.iter().map(|(_, then)| branch(then));
            let thens = thens.collect::<Result<Vec<_>>>()?;
            let otherwise = case.else_expr.as_ref().map_or_else(
                || Ok(Box::new(constant(false))),
                |otherwise| branch(otherwise),
            )?;
            let never = |failed: &Expr| *failed == constant(false);
            let thens_fail = !thens.iter().chain([&otherwise]).all(|e| never(e));
            if thens_fail {
                let whens = whens.into_iter().zip(thens).collect();
                failures.push(Expr::Case(Case::new(base, whens, Some(otherwise))));
            }
            return Ok(self.any(failures));
        }
        // As in a `CASE`, an argument counts only for the rows that need it.
        if let Expr::ScalarFunction(f) = expr {
            match (f.func.name(), f.args.as_slice()) {
                ("coalesce" | "nvl", args) => return self.first_value_failed(args),
                (BETWEEN, [value, low, high]) => {
                    let mut failures = Vec::new();
                    failures.extend(self.failed(value)?);
                    failures.extend(self.failed(low)?);
                    if let Some(failed) = self.failed(high)? {
                        let below = self.tried(value)?.data.lt(self.tried(low)?.data);
                        failures.push(when(below, constant(false)).otherwise(failed)?);
                    }
                    return Ok(self.any(failures));
                }
                _ => {}
            }
        }
        let mut failures = Vec::new();
        let mut inputs = Vec::new();
        let mut at = 0;
        expr.apply_children(|input| {
            failures.extend(self.failed(input)?);
            let input = self.tried(input)?.data;
            let needed = !matches!(expr, Expr::ScalarFunction(f)
                if regexp::null_still_fails(f.func.name(), at));
            at += 1;
            if needed && input.as_literal().is_none() {
                inputs.push(input.is_not_null());
            }
            Ok(TreeNodeRecursion::Continue)
        })?;
        let with_tried = expr.clone().map_children(|input| self.tried(&input))?;
        let here = tried_here(with_tried.data, self.schema)?;
        if here.transformed {
            inputs.push(here.data.is_null());
            failures.extend(conjunction(inputs));
        }
        Ok(self.any(failures))
    }

    /// [`EarlyCopy::failed`] for the first of `args` that isn't NULL.
    fn first_value_failed(&self, args: &[Expr]) -> Result<Option<Expr>> {
        let mut after = None;
        for arg in args.iter().rev() {
            let mut failures = Vec::new();
            failures.extend(self.failed(arg)?);
            if let Some(after) = after {
                let is_null = self.tried(arg)?.data.is_null();
                failures.push(when(is_null, after).otherwise(constant(false))?);
            }
            after = self.any(failures);
        }
        Ok(after)
    }

    /// The `OR` of `failures`, each once: `DECODE` has its first argument in every
    /// branch.
    fn any(&self, failures: Vec<Expr>) -> Option<Expr> {
        let mut once = Vec::new();
        for failure in failures {
            for failure in split_binary_owned(failure, Operator::Or) {
                if !once.contains(&failure) {
                    once.push(failure);
                }
            }
        }
        disjunction(once).filter(|any| self.fits(any))
    }

    /// Whether `expr` is NULL if a conversion in it fails and is NULL instead
    /// ([`EarlyCopy::tried`]), so that this can't make it false.
    fn null_if_any_fails(&self, expr: &Expr) -> Result<bool> {
        let same = |e: &Expr| Ok::<_, DataFusionError>(!self.tried(e)?.transformed);
        if same(expr)? {
            return Ok(true);
        }
        let all = |exprs: &mut dyn Iterator<Item = &Expr>| {
            for e in exprs {
                if !self.null_if_any_fails(e)? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        match expr {
            Expr::Cast(Cast { expr, .. })
            | Expr::TryCast(TryCast { expr, .. })
            | Expr::Not(expr)
            | Expr::Negative(expr) => self.null_if_any_fails(expr),
            Expr::BinaryExpr(b) => {
                use Operator::{
                    Divide, Eq, Gt, GtEq, Lt, LtEq, Minus, Modulo, Multiply, NotEq, Plus,
                };
                if !matches!(
                    b.op,
                    Eq | NotEq | Lt | LtEq | Gt | GtEq | Plus | Minus | Multiply | Divide | Modulo
                ) {
                    return Ok(false);
                }
                all(&mut [b.left.as_ref(), b.right.as_ref()].into_iter())
            }
            Expr::ScalarFunction(f) => {
                let name = f.func.name();
                // The same argument must be chosen, and be NULL.
                if let ("coalesce" | "nvl", [tested @ .., last]) = (name, f.args.as_slice()) {
                    for arg in tested {
                        if !same(arg)? {
                            return Ok(false);
                        }
                    }
                    return self.null_if_any_fails(last);
                }
                if !is_strict(name) {
                    return Ok(false);
                }
                all(&mut f.args.iter())
            }
            Expr::InList(i) => Ok(i.list.iter().all(|e| matches!(e, Expr::Literal(..)))
                && self.null_if_any_fails(&i.expr)?),
            // The same branch must be chosen, and give NULL.
            Expr::Case(c) => {
                let whens = c.when_then_expr.iter().map(|(when, _)| when);
                for when in c.expr.iter().chain(whens) {
                    if !same(when)? {
                        return Ok(false);
                    }
                }
                let thens = c.when_then_expr.iter().map(|(_, then)| then);
                all(&mut thens.chain(&c.else_expr).map(AsRef::as_ref))
            }
            _ => Ok(false),
        }
    }
}

/// [`EarlyCopy::tried`] for `expr` itself, not for its arguments.
fn tried_here(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    Ok(match expr {
        Expr::Cast(Cast { expr, field })
            if !cast_never_fails(&expr.type_of(schema)?, field.data_type()) =>
        {
            Transformed::yes(Expr::TryCast(TryCast::new_from_field(expr, field)))
        }
        Expr::ScalarFunction(f) => tried_call(f, schema)?,
        e => Transformed::no(e),
    })
}

/// `call` with NULL where it would fail: a cast that is a function, `TO_DATE`
/// of a text, which reads it as a cast does, a division by zero, and a function
/// outside its domain or with a pattern that isn't valid.
fn tried_call(mut call: ScalarFunction, schema: &DFSchema) -> Result<Transformed<Expr>> {
    if call.func.name() == "snowmock_to_boolean"
        && let [_] = call.args.as_slice()
    {
        let text = call.args.remove(0);
        return Ok(Transformed::yes(crate::to_boolean::words(text, true)));
    }
    // Their last argument says whether they are tried already, as `TRY_CAST` is.
    if [
        crate::number_text::FLOAT,
        crate::number_format::NAME,
        timestamp_tz::NAME,
    ]
    .contains(&call.func.name())
        && let Some(try_) = call.args.last_mut()
        && *try_ == datafusion::logical_expr::lit(false)
    {
        *try_ = datafusion::logical_expr::lit(true);
        return Ok(Transformed::yes(Expr::ScalarFunction(call)));
    }
    // The engine takes long to find the types in nested calls.
    if !matches!(
        call.func.name(),
        "to_date"
            | "snowmock_divide"
            | "snowmock_divide_cut"
            | "snowmock_modulo"
            | "snowmock_cast_varchar"
            | "snowmock_cast_binary"
            | "snowmock_to_ltz"
            | "snowmock_ltz_cast"
            | "snowmock_zulu"
            | STAMP_CAST
            | "split_part"
    ) {
        return Ok(tried_function(call));
    }
    let types = call.args.iter().map(|a| a.type_of(schema));
    let types = types.collect::<Result<Vec<_>>>()?;
    Ok(match (call.func.name(), types.as_slice()) {
        ("to_date", [text]) if text.is_string() => {
            let text = Box::new(call.args.remove(0));
            Transformed::yes(Expr::TryCast(TryCast::new(text, DataType::Date32)))
        }
        // `NULLIF` doesn't take the `FLOAT` -0 for 0.
        ("snowmock_divide" | "snowmock_divide_cut" | "snowmock_modulo", [_, by, ..])
            if by.is_numeric() && !by.is_floating() && call.args[1].as_literal().is_none() =>
        {
            let by = call.args.remove(1);
            let zero = Expr::Literal(ScalarValue::new_zero(&types[1])?, None);
            call.args.insert(1, nullif().call(vec![by, zero]));
            Transformed::yes(Expr::ScalarFunction(call))
        }
        ("snowmock_cast_varchar" | "snowmock_cast_binary", [from, ..])
            if !sized_cast_never_fails(call.func.name(), from, |i| {
                call.args.get(i).and_then(Expr::as_literal)
            }) =>
        {
            call.args.truncate(2);
            call.args.push(constant(true));
            Transformed::yes(Expr::ScalarFunction(call))
        }
        ("snowmock_to_ltz" | "snowmock_ltz_cast" | "snowmock_zulu" | STAMP_CAST, [from]) => {
            match crate::ltz::tried(&call.func, from) {
                Some(func) => {
                    call.func = Arc::new(func);
                    Transformed::yes(Expr::ScalarFunction(call))
                }
                None => Transformed::no(Expr::ScalarFunction(call)),
            }
        }
        // Its last argument is an integer.
        ("split_part", [_, _, part]) if call.args[2].as_literal().is_none() => {
            let at = call.args.remove(2);
            let zero = Expr::Literal(ScalarValue::new_zero(part)?, None);
            call.args.push(nullif().call(vec![at, zero]));
            Transformed::yes(Expr::ScalarFunction(call))
        }
        _ => Transformed::no(Expr::ScalarFunction(call)),
    })
}

/// [`tried_call`] for a function that has a form of its own for this.
fn tried_function(mut call: ScalarFunction) -> Transformed<Expr> {
    let name = call.func.name();
    // As far as [`call_class`] knows, a constant pattern is valid.
    let constant = regexp::is_one(name) && call.args[1..].iter().all(|a| a.as_literal().is_some());
    let tried = domains::tried(name)
        .or_else(|| regexp::tried(name))
        .or_else(|| format_funcs::tried(&call.func));
    match tried.filter(|_| !constant) {
        Some(tried) => {
            call.func = Arc::new(tried);
            Transformed::yes(Expr::ScalarFunction(call))
        }
        None => Transformed::no(Expr::ScalarFunction(call)),
    }
}

/// Whether `name` is a function that is NULL if an argument is, beside the parts
/// of dates.
fn is_strict(name: &str) -> bool {
    STRICT.contains(&name)
        || domains::is_one(name)
        || regexp::is_one(name)
        || FUNCTIONS.iter().any(|f| f.0 == name)
}

const STRICT: [&str; 43] = [
    STAMP_CAST,
    format_funcs::READ,
    format_funcs::TRY_READ,
    timestamp_tz::NAME,
    sign::NAME,
    crate::opposite::NAME,
    crate::number_format::NAME,
    crate::number_text::FLOAT,
    float_step::CEIL,
    float_step::FLOOR,
    float_step::CEIL_AT,
    float_step::FLOOR_AT,
    "snowmock_compared_day",
    "snowmock_midnight",
    "snowmock_div0",
    "snowmock_zulu",
    "snowmock_text",
    "split_part",
    "snowmock_cast_varchar",
    "snowmock_cast_binary",
    "snowmock_to_ltz",
    "snowmock_ltz_cast",
    "snowmock_width",
    "snowmock_nullable",
    "snowmock_kept",
    "snowmock_neg",
    "snowmock_plus",
    crate::nan::NAME,
    "snowmock_add",
    "snowmock_subtract",
    "snowmock_multiply",
    "snowmock_divide",
    "snowmock_divide_cut",
    "snowmock_modulo",
    "round",
    "trunc",
    "abs",
    "signum",
    "ceil",
    "floor",
    "to_date",
    "snowmock_time_scale",
    "snowmock_timestamp_scale",
];

pub(crate) const EARLY: &str = "snowmock_early";

/// Its argument: an early condition ([`early`]).
#[derive(Debug, PartialEq, Eq, Hash)]
struct Early {
    signature: Signature,
    /// The condition it was made from.
    of: Expr,
}

impl Early {
    /// `tried`, or `failed` where that is not true. With `strict`, `tried` is
    /// NULL where a conversion fails, so `failed` is needed only there.
    fn call(of: &Expr, tried: Expr, failed: Expr, strict: bool) -> Result<Expr> {
        let mut condition = logical_expr::case(tried).when(constant(true), constant(true));
        if strict {
            condition = condition.when(constant(false), constant(false));
        }
        let condition = condition.otherwise(failed)?;
        let udf = ScalarUDF::from(Self {
            signature: Signature::exact(vec![DataType::Boolean], Volatility::Immutable),
            of: of.clone(),
        });
        let call = ScalarFunction::new_udf(Arc::new(udf), vec![condition]);
        Ok(Expr::ScalarFunction(call))
    }

    /// What two conditions have in common if they are one, or are early copies of one
    /// on the same columns, also as sides of an `OR` or `AND`: the engine's rules run
    /// several times and simplify the first copy between.
    fn key(condition: &Expr) -> Expr {
        match condition {
            Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or) => {
                logical_expr::binary_expr(Self::key(&b.left), b.op, Self::key(&b.right))
            }
            Expr::ScalarFunction(f) if f.func.name() == EARLY => {
                let columns: BTreeSet<_> = condition.column_refs().into_iter().cloned().collect();
                let columns = columns.into_iter().map(Expr::Column).collect();
                Expr::ScalarFunction(ScalarFunction::new_udf(Arc::clone(&f.func), columns))
            }
            _ => condition.clone(),
        }
    }
}

impl ScalarUDFImpl for Early {
    fn name(&self) -> &'static str {
        EARLY
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    /// So that the engine doesn't compute the parts of its argument that are
    /// written twice before it, for all rows.
    fn short_circuits(&self) -> bool {
        true
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(condition) = args.args.into_iter().next() else {
            return internal_err!("{EARLY} takes one condition");
        };
        Ok(condition)
    }
}

/// `filter` as a table scan can prune with it. The condition itself is still
/// evaluated above the join, and drops the rows on which a conversion fails.
pub(crate) fn prunable(filter: &Expr) -> Result<Expr> {
    let filter = crate::ltz::with_engine_casts(filter.clone())?.transform_down(|e| {
        if let Expr::ScalarFunction(f) = &e
            && f.func.name() == EARLY
            && let [Expr::Case(case)] = f.args.as_slice()
            && let Some(tried) = &case.expr
        {
            return Ok(Transformed::yes(in_short_lists(tried.as_ref().clone())));
        }
        Ok(Transformed::no(e))
    })?;
    Ok(with_prefixes(filter.data))
}

/// `condition` with a comparison in place of each regular expression that has one
/// ([`regexp::prefix_of`]). The comparison can keep more rows, so this is only for
/// sides of the condition's `AND`s and `OR`s.
fn with_prefixes(condition: Expr) -> Expr {
    match condition {
        Expr::BinaryExpr(mut b) if matches!(b.op, Operator::And | Operator::Or) => {
            *b.left = with_prefixes(std::mem::take(&mut *b.left));
            *b.right = with_prefixes(std::mem::take(&mut *b.right));
            Expr::BinaryExpr(b)
        }
        condition => regexp::prefix_of(&condition).unwrap_or(condition),
    }
}

/// The longest list that the engine's pruner reads.
const PRUNED: usize = 20;

/// The longest list that is split: checking 10,000 values against the partitions
/// takes longer than it is likely to save.
const LONGEST_SPLIT: usize = 1000;

/// `condition` with each long `IN` list as an `OR` of lists short enough to prune
/// with: [`equal_to_any`] makes a long one of conditions that prune one by one.
/// Only lists that are sides of the condition's `AND`s and `OR`s, and only those of
/// a column, its casts and their negations: the pruner has no use for others, and a
/// list inside the operand of another would be copied once for each part of that one.
fn in_short_lists(condition: Expr) -> Expr {
    match condition {
        Expr::BinaryExpr(mut b) if matches!(b.op, Operator::And | Operator::Or) => {
            *b.left = in_short_lists(std::mem::take(&mut *b.left));
            *b.right = in_short_lists(std::mem::take(&mut *b.right));
            Expr::BinaryExpr(b)
        }
        Expr::InList(i)
            if !i.negated
                && (PRUNED + 1..=LONGEST_SPLIT).contains(&i.list.len())
                && is_cast_column(&i.expr) =>
        {
            let lists = i.list.chunks(PRUNED);
            let lists = lists.map(|list| i.expr.as_ref().clone().in_list(list.to_vec(), false));
            disjunction(lists).unwrap_or_default()
        }
        condition => condition,
    }
}

/// Whether `expr` is a column inside any casts and negations.
fn is_cast_column(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_) => true,
        Expr::Cast(Cast { expr, .. })
        | Expr::TryCast(TryCast { expr, .. })
        | Expr::Negative(expr) => is_cast_column(expr),
        _ => false,
    }
}

/// `conditions` without the comparisons of a column that others make redundant,
/// and without the sides of an `OR` that they, or the `known` ones around it,
/// contradict. The engine's rule does the same but puts comparisons last. Here
/// each condition keeps its place, except that the comparisons left take the
/// place of the first condition they were used on: they rely on none, and later
/// ones may rely on them.
fn simplify(mut conditions: Vec<Expr>, known: &[Expr]) -> Result<Vec<Expr>> {
    // What is left of an `OR` can be a comparison that makes others redundant.
    for _ in 0..PASSES {
        let simplified = simplify_once(conditions.clone(), known, true)?;
        if simplified == conditions {
            return Ok(simplified);
        }
        conditions = simplified;
    }
    simplify_once(conditions, known, false)
}

/// How many times an `OR` is simplified. Each could decide the next one in a list of
/// any length.
const PASSES: usize = 8;

/// [`simplify`] once, with the sides of each `OR` only if `sides`.
fn simplify_once(conditions: Vec<Expr>, known: &[Expr], sides: bool) -> Result<Vec<Expr>> {
    let compared = conditions.iter().filter(|c| compared_column(c).is_some());
    let mut left = simplify_predicates(compared.cloned().collect())?;
    let known = simplify_predicates(known.iter().chain(&left).cloned().collect())?;
    let never = vec![constant(false)];
    if known == never || contradict(&conditions)? {
        return Ok(never);
    }
    // Sets, as a statement can have thousands of conditions: those of `left` that
    // are not in the result yet, and those of the result.
    let mut waiting: HashSet<Expr> = left.iter().cloned().collect();
    let mut placed = HashSet::new();
    let mut result = Vec::with_capacity(conditions.len());
    for condition in conditions {
        let is_compared = compared_column(&condition).is_some();
        let simplified = if is_compared {
            waiting.contains(&condition).then(|| condition.clone())
        } else if sides {
            Some(simplify_sides(&condition, &known)?)
        } else {
            Some(condition.clone())
        };
        if simplified.as_ref() == Some(&never[0]) {
            return Ok(never);
        }
        if simplified.as_ref() != Some(&condition) {
            let columns = condition.column_refs();
            let used = |c: &mut Expr| compared_column(c).is_some_and(|c| columns.contains(c));
            for comparison in left.extract_if(.., used) {
                if waiting.remove(&comparison) {
                    placed.insert(comparison.clone());
                    result.push(comparison);
                }
            }
        }
        waiting.remove(&condition);
        // A comparison that isn't left has been put here or before. One side left
        // of an `OR` is conditions of their own.
        for condition in simplified.into_iter().flat_map(split_conjunction_owned) {
            if placed.insert(condition.clone()) || condition.is_volatile() {
                result.push(condition);
            }
        }
    }
    result.extend(left.into_iter().filter(|c| waiting.remove(c)));
    Ok(result)
}

/// The `OR` `condition` with each side simplified, or `condition` itself. The
/// sides are joined as the engine joins them, or it takes them for changed, unless
/// there are many.
fn simplify_sides(condition: &Expr, known: &[Expr]) -> Result<Expr> {
    if !matches!(condition, Expr::BinaryExpr(b) if b.op == Operator::Or) {
        return Ok(condition.clone());
    }
    let mut sides = Vec::new();
    let mut changed = false;
    let split = split_binary_owned(condition.clone(), Operator::Or);
    let count = split.len();
    for side in split {
        let simplified = conjunction(simplify(split_conjunction_owned(side.clone()), known)?);
        let simplified = simplified.unwrap_or_else(|| constant(true));
        changed |= simplified != side;
        if simplified != constant(false) {
            sides.push(simplified);
        }
    }
    let joined = if count < LONG {
        disjunction(sides)
    } else if changed {
        balanced(sides, Operator::Or)
    } else {
        // Grouped in halves as it was.
        return Ok(condition.clone());
    };
    Ok(joined.unwrap_or_else(|| constant(false)))
}

/// Whether `conditions` compare an expression, such as a conversion, with
/// constants in a way that no value passes.
fn contradict(conditions: &[Expr]) -> Result<bool> {
    let mut compared: HashMap<&Expr, Vec<Expr>> = HashMap::new();
    for condition in conditions {
        if let Expr::BinaryExpr(b) = condition
            && b.op.supports_propagation()
            && !matches!(b.left.as_ref(), Expr::Column(_))
            && b.right.as_literal().is_some_and(|value| !value.is_null())
            && !condition.is_volatile()
        {
            // The engine's rule knows only columns.
            let value = Box::new(Expr::Column("value".into()));
            let comparison = logical_expr::BinaryExpr::new(value, b.op, b.right.clone());
            let comparisons = compared.entry(b.left.as_ref()).or_default();
            comparisons.push(Expr::BinaryExpr(comparison));
        }
    }
    for comparisons in compared.into_values() {
        if simplify_predicates(comparisons)? == [constant(false)] {
            return Ok(true);
        }
    }
    Ok(false)
}

fn constant(value: bool) -> Expr {
    Expr::Literal(value.into(), None)
}

/// The column that `condition` compares with a constant, if it does only that.
fn compared_column(condition: &Expr) -> Option<&datafusion::common::Column> {
    let Expr::BinaryExpr(b) = condition else {
        return None;
    };
    let ((Expr::Column(column), Expr::Literal(value, _))
    | (Expr::Literal(value, _), Expr::Column(column))) = (b.left.as_ref(), b.right.as_ref())
    else {
        return None;
    };
    (b.op.supports_propagation() && !value.is_null() && !value.data_type().is_nested())
        .then_some(column)
}

/// Whether `condition` can fail on a row, as far as that is known before it is planned.
pub(crate) fn can_fail(condition: &Expr, schema: &DFSchema) -> bool {
    class_of(condition, schema).is_none_or(|(class, _)| class.can_fail())
}

/// The class of a condition before it is planned. Conditions the engine has no
/// physical form for yet, such as those with a subquery, have none.
fn class_of(condition: &Expr, schema: &DFSchema) -> Option<(Class, bool)> {
    match condition {
        Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or) => {
            let (left, right) = (class_of(&b.left, schema)?, class_of(&b.right, schema)?);
            return Some((left.0.max(right.0), left.1 | right.1));
        }
        Expr::ScalarFunction(f) if chains::operator(condition).is_some() => {
            let mut class = (Class::Plain, false);
            for side in &f.args {
                let side = class_of(side, schema)?;
                class = (class.0.max(side.0), class.1 | side.1);
            }
            return Some(class);
        }
        // Planning a list takes long, as it makes a set of the values.
        Expr::InList(i) if i.list.iter().all(|value| value.as_literal().is_some()) => {
            return class_of(&i.expr, schema);
        }
        _ => {}
    }
    // The physical form is that of the calls in each other.
    let nested = if arith_chains::has_chain(condition).ok()? {
        Some(arith_chains::as_nested(condition.clone()).ok()?.data)
    } else {
        None
    };
    let condition = nested.unwrap_or_else(|| condition.clone());
    let planned = create_physical_expr(
        &crate::ltz::with_own_casts(condition, schema).ok()?,
        schema,
        &ExecutionProps::new(),
        &PhysicalPlanningContext::default(),
    )
    .ok()?;
    Some(classify(&planned, schema.as_arrow()))
}

/// The engine's common subexpression elimination. It computes a conversion that
/// a filter uses twice below the filter, unless a condition comes first that
/// doesn't use it. So one does, where [`ordered`] will put it first anyway.
#[derive(Debug)]
struct EliminateCommon(Arc<dyn OptimizerRule + Send + Sync>);

impl OptimizerRule for EliminateCommon {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        self.0.apply_order()
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        plan.transform_down_with_subqueries(|plan| match plan {
            LogicalPlan::Filter(filter) => guard_first(filter),
            plan => Ok(Transformed::no(plan)),
        })?
        .transform_data(|plan| self.0.rewrite(plan, config))
    }
}

/// `filter` with its conditions in the order that [`ordered`] will give them, if
/// one of them can fail on a row that others exclude.
fn guard_first(filter: Filter) -> Result<Transformed<LogicalPlan>> {
    let schema = filter.input.schema();
    let written = split_conjunction_owned(filter.predicate.clone());
    let classes = written
        .iter()
        .map(|c| class_of(c, schema).unwrap_or((Class::Date, false)));
    let conditions: Vec<_> = written.iter().cloned().zip(classes).collect();
    if conditions
        .iter()
        .all(|(_, (class, _))| *class < Class::Angle)
    {
        return Ok(Transformed::no(LogicalPlan::Filter(filter)));
    }
    let conditions: Vec<_> = guards_first(conditions)
        .into_iter()
        .map(|(condition, _)| condition)
        .collect();
    if conditions == written {
        return Ok(Transformed::no(LogicalPlan::Filter(filter)));
    }
    let predicate = conjunction(conditions).unwrap_or(filter.predicate);
    let filter = Filter::try_new(predicate, filter.input)?;
    Ok(Transformed::yes(LogicalPlan::Filter(filter)))
}

/// Functions that have a result for all arguments and that Snowflake evaluates
/// where they are written.
const PLAIN: [&str; 54] = [
    crate::recursive_types::AS_READ,
    LISTED,
    sign::NAME,
    crate::opposite::NAME,
    BETWEEN,
    decode::LET,
    decode::SUBJECT,
    float_step::CEIL,
    float_step::FLOOR,
    float_step::CEIL_AT,
    float_step::FLOOR_AT,
    chains::AND,
    chains::OR,
    chains::AND_IS_TRUE,
    chains::OR_IS_TRUE,
    "snowmock_text",
    "snowmock_compared_day",
    "snowmock_midnight",
    "snowmock_try_ltz_cast",
    EARLY,
    "coalesce",
    "nullif",
    "nvl",
    "nvl2",
    "greatest",
    "least",
    "abs",
    "signum",
    "floor",
    "ceil",
    "snowmock_iff_condition",
    "snowmock_nullable",
    "snowmock_case",
    "snowmock_widen",
    "snowmock_width",
    "snowmock_try_to_ltz",
    "snowmock_time_scale",
    "asinh",
    "atan",
    "atan2",
    "cbrt",
    "cos",
    "cosh",
    "cot",
    "degrees",
    "exp",
    // The engine gives NaN or an infinity where these have no value.
    "log2",
    "log10",
    "pi",
    "radians",
    "sin",
    "sinh",
    "tan",
    "tanh",
];

/// Text functions that have a result for all arguments. Snowflake evaluates
/// them, and `LIKE`, after a conversion to a date in the same filter.
const TEXT: [&str; 31] = [
    "snowmock_zulu",
    "ascii",
    "bit_length",
    "character_length",
    "octet_length",
    "upper",
    "lower",
    "initcap",
    "btrim",
    "ltrim",
    "rtrim",
    "reverse",
    "concat",
    "concat_ws",
    "snowmock_concat",
    "starts_with",
    "ends_with",
    "contains",
    "startswith",
    "endswith",
    "editdistance",
    "strpos",
    "position",
    "find_in_set",
    "levenshtein",
    "substr",
    "substr_index",
    "left",
    "right",
    "replace",
    "to_hex",
];

/// Functions of numbers that fail only at the end of a type's range.
const EDGE: [&str; 16] = [
    "snowmock_add",
    "snowmock_subtract",
    "snowmock_multiply",
    "snowmock_ceil_step",
    "snowmock_floor_step",
    "snowmock_places",
    "snowmock_int_arg",
    "snowmock_int32_arg",
    "snowmock_int64_arg",
    "snowmock_length_arg",
    "snowmock_scale_arg",
    "snowmock_part_arg",
    "round",
    "trunc",
    "gcd",
    "lcm",
];

/// What evaluating an expression on a row can do, from the least to the most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Class {
    /// It has a result for every row.
    Plain,
    /// So does this, but Snowflake evaluates it late.
    Text,
    /// It fails only at the end of a type's range: sums, products, rounding,
    /// division by a constant and parts of dates.
    Edge,
    /// `ACOS` and `ASIN`: as `Domain`, but after an `AND` Snowflake evaluates them
    /// before the conversions to numbers that they follow ([`angles_first`]).
    Angle,
    /// It can fail, on a row that all conditions of the filter that can't fail keep:
    /// conversions to numbers and booleans.
    Number,
    /// So can this: divisions, and functions such as `LN`.
    Domain,
    /// It can fail, on a row that the conditions written before it keep:
    /// conversions to dates and times, and what isn't known here.
    Date,
}

impl Class {
    pub(crate) fn can_fail(self) -> bool {
        self >= Class::Edge
    }
}

/// The class of `expr`, and whether it calls a function or matches a pattern,
/// before which the engine moves other conditions.
pub(crate) fn classify(expr: &Arc<dyn PhysicalExpr>, schema: &Schema) -> (Class, bool) {
    // Its arguments are only the columns that it reads.
    if let Some(call) = expr.downcast_ref::<ScalarFunctionExpr>()
        && let Some((call, schema)) = Lazy::of(call)
    {
        return classify(call, schema);
    }
    let inputs = expr.children().into_iter().map(|e| classify(e, schema));
    let own = own_class(expr, schema);
    inputs.fold(own, |a, b| (a.0.max(b.0), a.1 | b.1))
}

/// [`classify`] for `expr` alone, whatever is inside it.
pub(crate) fn own_class(expr: &Arc<dyn PhysicalExpr>, schema: &Schema) -> (Class, bool) {
    let mut moved = false;
    let own = if let Some(cast) = expr.downcast_ref::<CastExpr>() {
        match cast.expr().data_type(schema) {
            Ok(from) => cast_class(&from, cast.cast_type()),
            Err(_) => Class::Date,
        }
    } else if let Some(call) = expr.downcast_ref::<ScalarFunctionExpr>() {
        // `ReadZulu` adds the one after the conditions are in place, and the engine sees
        // the second as a range ([`lazy::ranges`]). The others are operators again by then.
        // A `%` by a constant was an operator, and stays where it was written.
        let stays = ["snowmock_zulu", STAMP_CAST, TRY_STAMP_CAST, BETWEEN, LISTED]
            .contains(&call.name())
            || chains::is_name(call.name())
            || domains::is_modulo(call.name()) && call.args().get(1).is_some_and(nonzero);
        moved |= !stays;
        call_class(call, schema)
    } else if let Some(binary) = expr.downcast_ref::<BinaryExpr>() {
        use Operator::{
            BitwiseAnd, BitwiseOr, BitwiseXor, Divide, IsDistinctFrom, IsNotDistinctFrom,
            LikeMatch, Minus, Modulo, Multiply, Plus, RegexIMatch, RegexMatch, RegexNotIMatch,
            RegexNotMatch, StringConcat,
        };
        match binary.op() {
            Divide | Modulo | Plus | Minus | Multiply => match binary.data_type(schema) {
                // A division by anything but a constant is one of `domains`.
                Ok(ty) if ty.is_floating() => Class::Plain,
                _ if matches!(binary.op(), Divide | Modulo) && !nonzero(binary.right()) => {
                    Class::Domain
                }
                _ => Class::Edge,
            },
            LikeMatch | StringConcat => {
                moved = true;
                Class::Text
            }
            // The pattern may not be valid.
            RegexMatch | RegexIMatch | RegexNotMatch | RegexNotIMatch => {
                moved = true;
                if binary.right().is::<Literal>() {
                    Class::Text
                } else {
                    Class::Date
                }
            }
            BitwiseAnd | BitwiseOr | BitwiseXor | IsDistinctFrom | IsNotDistinctFrom => {
                Class::Plain
            }
            op if op.is_logic_operator() || op.supports_propagation() => Class::Plain,
            _ => {
                moved = true;
                Class::Date
            }
        }
    } else if expr.is::<LikeExpr>() {
        moved = true;
        Class::Text
    } else if expr.is::<ScalarSubqueryExpr>() {
        // The subquery has run before the rows are read.
        moved = true;
        Class::Plain
    } else if expr.is::<Column>()
        || expr.is::<Literal>()
        || expr.is::<TryCastExpr>()
        || expr.is::<NotExpr>()
        || expr.is::<NegativeExpr>()
        || expr.is::<IsNullExpr>()
        || expr.is::<IsNotNullExpr>()
        || expr.is::<InListExpr>()
        || expr.is::<CaseExpr>()
        || expr.is::<InOrder>()
    {
        Class::Plain
    } else {
        moved = true;
        Class::Date
    };
    (own, moved)
}

fn is_date(ty: &DataType) -> bool {
    matches!(ty, DataType::Date32 | DataType::Date64)
}

#[allow(clippy::too_many_lines)] // one table
fn call_class(call: &ScalarFunctionExpr, schema: &Schema) -> Class {
    let name = call.name();
    let are = |of: fn(&DataType) -> bool| {
        let mut types = call.args().iter().map(|a| a.data_type(schema));
        types.all(|ty| ty.is_ok_and(|ty| of(&ty)))
    };
    let numbers = are(DataType::is_numeric);
    let literal = |at: usize| {
        let arg = call.args().get(at)?;
        Some(arg.downcast_ref::<Literal>()?.value())
    };
    match name {
        "snowmock_divide" | "snowmock_divide_cut" | "snowmock_modulo"
            if numbers && call.args().get(1).is_some_and(nonzero) =>
        {
            Class::Edge
        }
        // As the engine's casts that they stand for.
        TRY_STAMP_CAST if are(DataType::is_string) => Class::Text,
        TRY_STAMP_CAST => Class::Plain,
        STAMP_CAST => match call.args().first().map(|a| a.data_type(schema)) {
            Some(Ok(from)) => cast_class(&from, call.return_type()),
            _ => Class::Date,
        },
        "snowmock_cast_varchar" | "snowmock_cast_binary" => {
            let from = call.args().first().map(|a| a.data_type(schema));
            match from {
                Some(Ok(from)) if sized_cast_never_fails(name, &from, literal) => Class::Plain,
                Some(Ok(from)) if from.is_nested() => Class::Date,
                _ => Class::Number,
            }
        }
        // A path that isn't valid fails whatever the row, and text can be made of any value.
        "snowmock_variant_key"
        | "snowmock_variant_count_key"
        | "snowmock_variant_greatest"
        | "snowmock_variant_least"
        | "get"
        // It has a result for every divisor.
        | "snowmock_float_div0" => Class::Plain,
        "get_path" if literal(1).is_some() => Class::Plain,
        // The cast of a `VARIANT` to the type that the second argument names.
        "snowmock_variant_scalar" => match literal(1).and_then(|to| to.try_as_str().flatten()) {
            Some("VARCHAR") => Class::Plain,
            Some("REAL" | "FIXED" | "BOOLEAN") => Class::Number,
            _ => Class::Date,
        },
        // A cut digit can bring a value before the first that the engine has.
        "snowmock_timestamp_scale" => match literal(1) {
            Some(ScalarValue::Int64(Some(9))) => Class::Plain,
            _ => Class::Edge,
        },
        "snowmock_timestamp_tz" => match call.args().first().map(|a| a.data_type(schema)) {
            _ if literal(2) == Some(&ScalarValue::from(true)) => Class::Plain,
            // A date can be further away than the instants there are.
            Some(Ok(from)) if is_temporal(&from) && !is_date(&from) => Class::Edge,
            _ => Class::Date,
        },
        "snowmock_to_ltz" | "snowmock_ltz_cast" if are(is_date) => Class::Date,
        // They fail for a zero divisor, a negative number, and part 0.
        "sqrt" | "power" if call.args().first().is_some_and(not_negative) => Class::Plain,
        "power" if literal(1).is_some_and(is_whole) => Class::Plain,
        "split_part" if call.args().get(2).is_some_and(nonzero) => Class::Text,
        // With a divisor that isn't zero it has a remainder for every number.
        name if domains::is_modulo(name) && call.args().get(1).is_some_and(nonzero) => Class::Plain,
        "snowmock_divide" | "snowmock_divide_cut" | "snowmock_modulo" | "split_part" => {
            Class::Domain
        },
        "acos" | "asin" => Class::Angle,
        _ if domains::is_one(name) => Class::Domain,
        _ if domains::is_tried(name) => Class::Plain,
        format_funcs::TRY_READ => Class::Plain,
        // With digits to spare the result fits.
        "snowmock_add" | "snowmock_subtract" | "snowmock_multiply"
            if matches!(call.return_type(), DataType::Decimal128(p, _) if *p < 38)
                && !are(DataType::is_string) =>
        {
            Class::Plain
        }
        // The last three fail only on a result of over 128 MB.
        "snowmock_trunc_part" | "date_part" | "repeat" | "lpad" | "rpad" => Class::Edge,
        // The pattern, the parameters, the replacement or the position may not be
        // valid. A constant one that isn't fails on every row that has its values.
        _ if regexp::is_one(name) => {
            if (1..call.args().len()).all(|at| literal(at).is_some()) {
                Class::Text
            } else {
                Class::Date
            }
        }
        _ if regexp::is_tried(name) => Class::Text,
        // The third argument may have more characters than the second.
        "translate" if literal(1).is_some() && literal(2).is_some() => Class::Text,
        "translate" => Class::Date,
        _ if FUNCTIONS.iter().any(|f| f.0 == name) => Class::Edge,
        "snowmock_div0" => Class::Edge,
        // Of a string, which may be no number.
        "snowmock_null_if_zero" if are(DataType::is_string) => Class::Number,
        // As the casts of a text or a `FLOAT` that they stand for.
        "snowmock_to_boolean" => Class::Number,
        "snowmock_float_to_number" => match literal(1) {
            Some(ScalarValue::Boolean(Some(true))) => Class::Plain,
            _ => Class::Number,
        },
        "snowmock_parse_number" => match literal(2) {
            Some(ScalarValue::Boolean(Some(true))) => Class::Plain,
            _ => Class::Number,
        },
        "snowmock_null_if_zero"
        | "booland"
        | "boolor"
        | "boolxor"
        | "snowmock_zero_if_null"
        | "snowmock_square"
        | "snowmock_try_to_boolean"
        // Rewrites a text, and fails on none.
        | "snowmock_number_text"
        | crate::nan::NAME => Class::Plain,
        "snowmock_neg" | "snowmock_plus" if numbers => Class::Plain,
        _ if numbers && EDGE.contains(&name) => Class::Edge,
        "to_char"
            if call
                .args()
                .first()
                .is_some_and(|a| a.data_type(schema).is_ok_and(|t| is_temporal(&t)))
                && call.args().get(1).is_none_or(|a| a.is::<Literal>()) =>
        {
            Class::Edge
        }
        // Between dates and times; from text these are conversions.
        "to_date" | "to_time" | "snowmock_to_ltz" | "snowmock_ltz_cast"
            if are(is_temporal) =>
        {
            Class::Edge
        }
        _ if PLAIN.contains(&name) => Class::Plain,
        _ if TEXT.contains(&name) => Class::Text,
        _ => Class::Date,
    }
}

/// Whether `expr` is a constant other than zero, or NULL for zero.
fn nonzero(expr: &Arc<dyn PhysicalExpr>) -> bool {
    if let Some(call) = expr.downcast_ref::<ScalarFunctionExpr>() {
        return call.name() == "nullif" && call.args().get(1).and_then(is_zero) == Some(true);
    }
    is_zero(expr) == Some(false)
}

/// Whether the constant `expr` is zero.
fn is_zero(expr: &Arc<dyn PhysicalExpr>) -> Option<bool> {
    let value = expr.downcast_ref::<Literal>()?.value();
    let zero = ScalarValue::new_zero(&value.data_type()).ok()?;
    // A `FLOAT` has two zeros, which differ here.
    let negated = value.arithmetic_negate().ok();
    (!value.is_null()).then(|| *value == zero || negated == Some(zero))
}

/// Whether `value` is a number without a fraction.
#[allow(clippy::float_cmp)] // A whole number is its own rounding.
fn is_whole(value: &ScalarValue) -> bool {
    matches!(value, ScalarValue::Float64(Some(x)) if x.is_finite() && x.trunc() == *x)
}

/// Whether `expr` is a constant that isn't negative or an `ABS`.
fn not_negative(expr: &Arc<dyn PhysicalExpr>) -> bool {
    if let Some(literal) = expr.downcast_ref::<Literal>() {
        return at_least_zero(literal.value());
    }
    if let Some(cast) = expr.downcast_ref::<CastExpr>() {
        return not_negative(cast.expr());
    }
    let call = expr.downcast_ref::<ScalarFunctionExpr>();
    call.is_some_and(|call| call.name() == "abs")
}

fn at_least_zero(value: &ScalarValue) -> bool {
    let zero = ScalarValue::new_zero(&value.data_type());
    !value.is_null() && zero.is_ok_and(|zero| *value >= zero)
}

fn cast_class(from: &DataType, to: &DataType) -> Class {
    if cast_never_fails(from, to) {
        Class::Plain
    } else if from.is_integer() || from.is_decimal() {
        // With room for a `BIGINT`, as in a comparison of an `INT` with 0.5.
        let digits = match to {
            DataType::Int64 => 19,
            DataType::Decimal128(p, s) => i16::from(*p) - i16::from(*s),
            _ => 0,
        };
        if digits >= 19 {
            Class::Edge
        } else if is_temporal(to) {
            Class::Date
        } else {
            Class::Number
        }
    } else if is_temporal(to) && !is_temporal(from) {
        Class::Date
    } else {
        Class::Number
    }
}

/// Whether a cast makes timestamps of dates or numbers, which can be more than 246,000
/// years away.
fn narrows_dates(from: &DataType, to: &DataType) -> bool {
    let stamp = |ty| matches!(Stamp::of(ty), Some(Stamp::Ntz | Stamp::Ltz));
    stamp(to) && !stamp(from) && !matches!(from, DataType::Time64(_))
}

/// Whether a cast has a result for each value.
fn cast_never_fails(from: &DataType, to: &DataType) -> bool {
    let digits = |ty: &DataType| {
        Some(match ty {
            DataType::Int8 | DataType::UInt8 => (3, 0),
            DataType::Int16 | DataType::UInt16 => (5, 0),
            DataType::Int32 | DataType::UInt32 => (10, 0),
            DataType::Int64 => (19, 0),
            DataType::UInt64 => (20, 0),
            DataType::Decimal128(p, s) => (i16::from(*p) - i16::from(*s), i16::from(*s)),
            _ => return None,
        })
    };
    from == to
        || from.is_null()
        || (is_temporal(from) && is_temporal(to) && !narrows_dates(from, to))
        || (from.is_numeric() && (to.is_floating() || *to == DataType::Boolean))
        || (to.is_string() && !from.is_nested() && !from.is_bytes())
        || CastExpr::check_bigger_cast(to, from)
        || matches!((digits(from), to), (Some((lead, scale)), DataType::Decimal128(p, s))
            if i16::from(*p) - i16::from(*s) >= lead + i16::from(scale > i16::from(*s)))
}

/// Whether `snowmock_cast_varchar` or `snowmock_cast_binary` (`name`) has a
/// result for each value of type `from`, given its literal arguments: the length,
/// then whether it is a `TRY_CAST`. No value is longer than the default length.
fn sized_cast_never_fails<'a>(
    name: &str,
    from: &DataType,
    literal: impl Fn(usize) -> Option<&'a ScalarValue>,
) -> bool {
    let (longest, any) = if name == "snowmock_cast_varchar" {
        (CAST_VARCHAR_LENGTH, true)
    } else {
        (CAST_BINARY_LENGTH, from.is_bytes())
    };
    !from.is_nested()
        && (literal(2) == Some(&ScalarValue::from(true))
            || (any && literal(1) == Some(&ScalarValue::from(i64::from(longest)))))
}

/// Pins a projection that can fail above its input, and guards the condition of
/// a join. Both come before the engine moves projections: it also moves what a
/// join's condition reads from one side.
#[derive(Debug)]
struct PinProjections;

/// The engine moves no projection whose schema has metadata of its own.
const PIN: &str = "snowmock_pinned";

impl PhysicalOptimizerRule for PinProjections {
    fn name(&self) -> &'static str {
        "snowmock_pin_projections"
    }

    /// The pin is metadata of the schema.
    fn schema_check(&self) -> bool {
        false
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let plan = plan.transform_down(under_recursion).data()?;
        plan.transform_up(|plan| {
            if let Some(join) = guarded_join(&plan)? {
                return Ok(Transformed::yes(join));
            }
            let Some(projection) = plan.downcast_ref::<ProjectionExec>() else {
                return Ok(Transformed::no(plan));
            };
            let input = projection.input();
            if !pins(projection) {
                return Ok(Transformed::no(plan));
            }
            let pin = HashMap::from([(PIN.to_string(), String::new())]);
            let pinned = projection.schema().as_ref().clone().with_metadata(pin);
            let pinned = ProjectionExec::try_new_with_schema_metadata(
                projection.expr().to_vec(),
                Arc::clone(input),
                &pinned,
            )?;
            Ok(Transformed::yes(Arc::new(pinned)))
        })
        .data()
    }
}

/// Whether `projection` is one to pin.
fn pins(projection: &ProjectionExec) -> bool {
    let input = projection.input();
    let schema = input.schema();
    !input.children().is_empty()
        && projection
            .expr()
            .iter()
            .any(|e| classify(&e.expr, &schema).0.can_fail())
}

/// The engine's recursive operator takes no input whose schema has metadata of
/// its own, such as a pin's. So a projection to pin that would be such an input
/// gets names of its own, with a projection above that gives the names back
/// (#483).
fn under_recursion(plan: Arc<dyn ExecutionPlan>) -> Result<Transformed<Arc<dyn ExecutionPlan>>> {
    let Some(recursion) = plan.downcast_ref::<RecursiveQueryExec>() else {
        return Ok(Transformed::no(plan));
    };
    let terms = [recursion.static_term(), recursion.recursive_term()];
    let apart = [set_apart(terms[0])?, set_apart(terms[1])?];
    if apart.iter().all(Option::is_none) {
        return Ok(Transformed::no(plan));
    }
    let children = terms
        .into_iter()
        .zip(apart)
        .map(|(term, apart)| apart.unwrap_or_else(|| Arc::clone(term)))
        .collect();
    replace_children_if_necessary(plan, children).map(Transformed::yes)
}

/// `plan` with the projection to pin that gives it its schema set apart, if
/// there is one.
fn set_apart(plan: &Arc<dyn ExecutionPlan>) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    let Some(projection) = plan.downcast_ref::<ProjectionExec>() else {
        // An operator that passes its input's schema on passes the pin on too.
        return match plan.children().as_slice() {
            [child] if child.schema() == plan.schema() => match set_apart(child)? {
                Some(child) => {
                    replace_children_if_necessary(Arc::clone(plan), vec![child]).map(Some)
                }
                None => Ok(None),
            },
            _ => Ok(None),
        };
    };
    if !pins(projection) {
        return Ok(None);
    }
    let inner: Vec<ProjectionExpr> = projection
        .expr()
        .iter()
        .enumerate()
        .map(|(i, e)| ProjectionExpr::new(Arc::clone(&e.expr), format!("\u{1f}p{i}")))
        .collect();
    let inner: Arc<dyn ExecutionPlan> = Arc::new(ProjectionExec::try_new(
        inner,
        Arc::clone(projection.input()),
    )?);
    let schema = inner.schema();
    let back: Vec<ProjectionExpr> = plan
        .schema()
        .fields()
        .iter()
        .enumerate()
        .map(|(i, field)| {
            let column = Column::new(schema.field(i).name(), i);
            ProjectionExpr::new(Arc::new(column), field.name().clone())
        })
        .collect();
    Ok(Some(Arc::new(ProjectionExec::try_new(back, inner)?)))
}

/// Evaluates each condition of a filter that can fail only on the rows that those
/// before it keep. No rule after it looks at conditions, and the plan keeps all its
/// properties, so nothing the engine relied on when it planned sorts and
/// repartitioning is lost ([`GuardedFilter`]).
#[derive(Debug)]
struct GuardFilters;

impl PhysicalOptimizerRule for GuardFilters {
    fn name(&self) -> &'static str {
        "snowmock_guard_filters"
    }

    fn schema_check(&self) -> bool {
        true
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        plan.transform_up(|plan| {
            let Some(filter) = plan.downcast_ref::<FilterExec>() else {
                return Ok(Transformed::no(plan));
            };
            let schema = filter.input().schema();
            let conditions = split_conjunction(filter.predicate()).into_iter();
            let conditions = conditions
                .map(|c| guard_branches(Arc::clone(c), &schema, &|_| None))
                .collect();
            let guarded = in_order(ordered(conditions, &schema), Operator::And);
            let guarded = guarded.map(without_early).transpose()?;
            let Some(guarded) = guarded.filter(|guarded| !guarded.eq(filter.predicate())) else {
                return Ok(Transformed::no(plan));
            };
            let filter = GuardedFilter::new(filter, guarded)?;
            Ok(Transformed::yes(Arc::new(filter)))
        })
        .data()
    }
}

/// `condition` with the arguments of [`Early`] in place of its calls, which only
/// the logical rules need. The engine writes out the argument of a call for each
/// batch, which takes long for a list of many values.
fn without_early(condition: Arc<dyn PhysicalExpr>) -> Result<Arc<dyn PhysicalExpr>> {
    condition
        .transform_down(|e| {
            if let Some(call) = e.downcast_ref::<ScalarFunctionExpr>()
                && call.name() == EARLY
                && let [condition] = call.args()
            {
                return Ok(Transformed::yes(Arc::clone(condition)));
            }
            Ok(Transformed::no(e))
        })
        .data()
}

/// The join `plan` with its condition on pairs of rows guarded. `None` if it is
/// another node, or if its condition can't fail.
fn guarded_join(plan: &Arc<dyn ExecutionPlan>) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    if let Some(join) = plan.downcast_ref::<HashJoinExec>()
        && let Some(filter) = join.filter()
        && let Some(filter) = guarded_pairs(filter, false)
    {
        let join = join.builder().with_filter(Some(filter)).build()?;
        return Ok(Some(Arc::new(join)));
    }
    if let Some(join) = plan.downcast_ref::<NestedLoopJoinExec>()
        && let Some(filter) = join.filter()
        && let Some(filter) = guarded_pairs(
            filter,
            // The engine doesn't move these conditions.
            !matches!(join.join_type(), JoinType::LeftMark | JoinType::RightMark),
        )
    {
        let join = NestedLoopJoinExec::try_new(
            Arc::clone(join.left()),
            Arc::clone(join.right()),
            Some(filter),
            join.join_type(),
            join.projection().as_ref().map(|p| p.to_vec()),
        )?;
        return Ok(Some(Arc::new(join)));
    }
    Ok(None)
}

/// `filter` with each condition that can fail evaluated only on the pairs that
/// those before it keep. `None` if there is only one, or if none can fail but at
/// the end of a type's range: [`InOrder`] is slow on this many rows.
///
/// If `moves`, the engine will move each part that reads one input of the join
/// below it, where nothing guards that part but what moves with it.
fn guarded_pairs(filter: &JoinFilter, moves: bool) -> Option<JoinFilter> {
    let schema = filter.schema();
    let joined = filter
        .expression()
        .downcast_ref::<BinaryExpr>()
        .is_some_and(|b| matches!(b.op(), Operator::And | Operator::Or));
    if !joined || classify(filter.expression(), schema).0 < Class::Angle {
        return None;
    }
    let input = |e: &Arc<dyn PhysicalExpr>| {
        let columns = collect_columns(e);
        let mut inputs = columns
            .iter()
            .map(|c| filter.column_indices()[c.index()].side);
        let first = inputs.next().filter(|_| moves)?;
        inputs.all(|input| input == first).then_some(first)
    };
    let conditions = split_conjunction(filter.expression()).into_iter();
    let conditions = conditions
        .map(|c| guard_branches(Arc::clone(c), schema, &input))
        .collect();
    let conditions = by_input(ordered(conditions, schema), Operator::And, &input);
    let guarded = in_order(conditions, Operator::And)?;
    Some(JoinFilter::new(
        guarded,
        filter.column_indices().to_vec(),
        Arc::clone(schema),
    ))
}

/// `sides` of an `op` with those that read the same `input` of a join as one side, in
/// the place of the first.
fn by_input(
    sides: Vec<(Arc<dyn PhysicalExpr>, Class)>,
    op: Operator,
    input: Input,
) -> Vec<(Arc<dyn PhysicalExpr>, Class)> {
    let mut groups: Vec<(Option<JoinSide>, Vec<_>)> = Vec::new();
    for side in sides {
        let of = input(&side.0);
        match groups
            .iter_mut()
            .find(|group| of.is_some() && group.0 == of)
        {
            Some(group) => group.1.push(side),
            None => groups.push((of, vec![side])),
        }
    }
    let join = |group: Vec<(_, Class)>| {
        let class = group.iter().map(|(_, class)| *class).max()?;
        Some((in_order(group, op)?, class))
    };
    groups
        .into_iter()
        .filter_map(|group| join(group.1))
        .collect()
}

/// The input of a join that a condition reads, if it reads only one and the engine
/// may move it there.
type Input<'a> = &'a dyn Fn(&Arc<dyn PhysicalExpr>) -> Option<JoinSide>;

/// The conditions of a filter, in the order Snowflake evaluates them.
fn ordered(
    conditions: Vec<Arc<dyn PhysicalExpr>>,
    schema: &Schema,
) -> Vec<(Arc<dyn PhysicalExpr>, Class)> {
    guards_first(
        conditions
            .into_iter()
            .map(|condition| {
                let class = classify(&condition, schema);
                (condition, class)
            })
            .collect(),
    )
}

/// `conditions` in the order Snowflake evaluates them, given their classes and
/// whether the engine moves others before them ([`classify`]).
fn guards_first<T>(conditions: Vec<(T, (Class, bool))>) -> Vec<(T, Class)> {
    let moved = conditions.iter().any(|(_, (_, moved))| *moved);
    let mut conditions: Vec<_> = conditions
        .into_iter()
        .map(|(condition, (class, _))| (condition, class))
        .collect();
    // The order as written is lost: a guard may have come first.
    if moved {
        conditions.sort_by_key(|(_, class)| match class {
            Class::Plain => 0,
            Class::Edge => 1,
            _ => 2,
        });
    }
    numbers_last(&mut conditions);
    angles_first(&mut conditions);
    conditions
}

/// Moves each condition that can fail, other than `Date`, after those behind it that can't.
fn numbers_last<T>(conditions: &mut [(T, Class)]) {
    for part in conditions.split_mut(|(_, class)| *class == Class::Date) {
        part.sort_by_key(|(_, class)| (*class).min(Class::Angle));
    }
}

/// Moves each `Angle` before the conversions to numbers right before it. Of the conditions of
/// a filter Snowflake evaluates `ACOS(x) > 0` before `s::INT > 1` in either order, but after
/// an `LN(x) > 0` or a division that is written first, and the sides of an `OR` as written
/// (recorded 2026-12-25, #384). One with an `LN` between it and the conversion stays: that
/// isn't recorded, and the `LN` may guard it and be guarded by the conversion.
fn angles_first<T>(conditions: &mut [(T, Class)]) {
    for at in 1..conditions.len() {
        if conditions[at].1 != Class::Angle {
            continue;
        }
        let before = conditions[..at].iter().rev();
        let passed = before.take_while(|(_, class)| *class == Class::Number);
        let to = at - passed.count();
        conditions[to..=at].rotate_right(1);
    }
}

/// `condition` with each side of an `OR`, and of an `AND` inside one, evaluated only
/// on the rows that the sides before it leave undecided. For a condition of a filter
/// or a join, or a side of one's `AND`s and `OR`s: there NULL is as good as false.
fn guard_branches(
    condition: Arc<dyn PhysicalExpr>,
    schema: &Schema,
    input: Input,
) -> Arc<dyn PhysicalExpr> {
    let Some(binary) = condition.downcast_ref::<BinaryExpr>() else {
        return condition;
    };
    let op = *binary.op();
    if !matches!(op, Operator::Or | Operator::And) || !classify(&condition, schema).0.can_fail() {
        return condition;
    }
    let mut sides = Vec::new();
    for side in sides_of(&condition, op) {
        let side = guard_branches(side, schema, input);
        let class = classify(&side, schema).0;
        sides.push((side, class));
    }
    numbers_last(&mut sides);
    in_order(by_input(sides, op, input), op).unwrap_or(condition)
}

/// `sides` joined by `op` (`AND` or `OR`), each that can fail evaluated only on the
/// rows that those before it leave undecided.
fn in_order(
    sides: Vec<(Arc<dyn PhysicalExpr>, Class)>,
    op: Operator,
) -> Option<Arc<dyn PhysicalExpr>> {
    let mut steps: Vec<Vec<Arc<dyn PhysicalExpr>>> = Vec::new();
    for (side, class) in sides {
        match steps.last_mut() {
            Some(step) if !class.can_fail() => step.push(side),
            _ => steps.push(vec![side]),
        }
    }
    let mut steps: Vec<_> = steps.into_iter().filter_map(|s| joined(s, op)).collect();
    if steps.len() > 1 {
        return Some(Arc::new(InOrder::new(op, steps)));
    }
    steps.pop()
}

/// `sides` joined by `op`: many of them in halves, as in [`crate::long`].
pub(crate) fn joined(
    mut sides: Vec<Arc<dyn PhysicalExpr>>,
    op: Operator,
) -> Option<Arc<dyn PhysicalExpr>> {
    let join = |left, right| Arc::new(BinaryExpr::new(left, op, right)) as _;
    if sides.len() < LONG {
        return sides.into_iter().reduce(join);
    }
    let right = sides.split_off(sides.len().div_ceil(2));
    Some(join(joined(sides, op)?, joined(right, op)?))
}

/// The sides of nested `op`s, in order.
pub(crate) fn sides_of(expr: &Arc<dyn PhysicalExpr>, op: Operator) -> Vec<Arc<dyn PhysicalExpr>> {
    let mut sides = Vec::new();
    let mut open = vec![expr];
    while let Some(expr) = open.pop() {
        match expr.downcast_ref::<BinaryExpr>() {
            Some(binary) if *binary.op() == op => open.extend([binary.right(), binary.left()]),
            _ => sides.push(Arc::clone(expr)),
        }
    }
    sides
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use arrow::array::AsArray;
    use arrow::datatypes::Int64Type;
    use datafusion::execution::session_state::SessionStateBuilder;
    use datafusion::physical_optimizer::optimizer::PhysicalOptimizer;
    use datafusion::physical_plan::displayable;
    use snowmock_core::stack::on_deep_stack;
    use snowmock_core::{Timestamp, Value};
    use snowmock_sql::{Compiled, ObjName};
    use snowmock_storage::PartitionStore;

    use super::*;
    use crate::Engine;

    /// How each early copy ends in a physical plan.
    const COPY: &str = "WHEN true THEN true";

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    /// Most rows are good, so that the engine's own short circuit doesn't apply.
    const Y: &str = "y as (select * from (values \
        (1, 'd', '2024-05-17', '5', 2, 1), (2, 'd', '2024-04-01', '7', 5, 2), \
        (3, 'x', 'abc', 'zz', 0, 1), (4, 'd', '2024-06-01', '5', 2, 3), \
        (5, 'd', '2024-05-17', '1', 1, 1), (6, null, 'abc', 'zz', 0, 2)) y(id, k, s, n, q, r)), \
        x as (select * from (values (1, 'd', '2024-05-17'), (3, 'd', '2024-06-01'), \
        (2, 'e', '2024-04-01')) x(id, k, d))";

    /// `sql` as the server hands it to the engine, with its casts and operators
    /// turned into engine functions.
    fn rewritten(sql: &str) -> String {
        let Compiled::Query(query) = snowmock_sql::compile(sql).unwrap() else {
            panic!("not a query: {sql}")
        };
        query.render(&ObjName::clone)
    }

    /// The first column of the rows of `query`, sorted, or the error's code.
    fn ids(query: &str) -> Result<Vec<i128>, String> {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = match query.strip_prefix("with ") {
            Some(rest) => format!("with {Y}, {rest}"),
            None => format!("with {Y} {query}"),
        };
        let rows = engine.query(&rewritten(&sql), vec![], T0);
        let rows = rows.map_err(|e| e.code.clone())?.rows;
        let mut ids: Vec<i128> = rows
            .iter()
            .map(|row| match row[0] {
                Value::Number { unscaled, .. } => unscaled,
                ref other => panic!("{other:?}"),
            })
            .collect();
        ids.sort_unstable();
        Ok(ids)
    }

    /// The rows of `sql` in their order, over a table whose text `n` and `s` can be
    /// read only where `k = 'd'`.
    fn in_their_order(sql: &str) -> Result<Vec<String>, String> {
        let g = "g as (select * from (values (1, 'd', '2024-05-02', '7', 1, 1), \
            (2, 'd', '2024-04-01', '3', 2, 2), (3, 'x', 'abc', 'zz', 4, 4), \
            (4, 'd', '2024-06-01', '9', 3, 4), (5, 'd', '2024-05-03', '4', 3, 3)) \
            g(id, k, s, n, q, r))";
        let sql = match sql.strip_prefix("with ") {
            Some(rest) => format!("with {g}, {rest}"),
            None => format!("with {g} {sql}"),
        };
        let engine = Engine::new(PartitionStore::in_memory());
        let rows = engine.query(&rewritten(&sql), vec![], T0);
        let rows = rows.map_err(|e| format!("{} {}", e.code, e.message))?.rows;
        let show = |value: &Value| match value {
            Value::Number { unscaled, .. } => unscaled.to_string(),
            Value::Text(text) => text.clone(),
            other => format!("{other:?}"),
        };
        Ok(rows
            .iter()
            .map(|row| row.iter().map(show).collect::<Vec<_>>().join(" "))
            .collect())
    }

    /// What the engine learns from a filter, such as that a column has one value, stays
    /// known: it leaves out sorts and repartitioning that this makes needless, and then
    /// checks that each operator still has the order it needs.
    #[test]
    #[allow(clippy::too_many_lines)] // a list of statements
    fn a_guarded_filter_keeps_what_the_engine_knows_of_its_rows() {
        for (sql, want) in [
            (
                "select id, count(*) over (partition by k) from g where k = 'd' and q + 1 > 2 order by id",
                vec!["2 3", "4 3", "5 3"],
            ),
            (
                "select id, count(*) over (partition by k) from g where k in ('d') and n::int > 3 order by id",
                vec!["1 3", "4 3", "5 3"],
            ),
            (
                "select id from g where k = 'd' and n::int > 3 qualify row_number() over (partition by k order by id) = 1",
                vec!["1"],
            ),
            (
                "select distinct k, q from g where k = 'd' and n::int > 3 order by k, q",
                vec!["d 1", "d 3"],
            ),
            (
                "select k, q, count(*) from g where k = 'd' and n::int > 3 group by k, q order by k, q",
                vec!["d 1 1", "d 3 2"],
            ),
            (
                "select k, id from g where k = 'd' and n::int > 3 order by k, id desc limit 2",
                vec!["d 5", "d 4"],
            ),
            // Two columns that are equal.
            (
                "select id, row_number() over (partition by q order by r, id) from g where q = r and k = 'd' and n::int > 3 order by id",
                vec!["1 1", "5 1"],
            ),
            (
                "select q, r, id from g where k = 'd' and n::int > 2 and q = r order by q, r, id",
                vec!["1 1 1", "2 2 2", "3 3 5"],
            ),
            // The conversion is what has one value, or is equal to a column.
            (
                "select id, row_number() over (partition by n::int order by id) from g where k = 'd' and n::int = 7",
                vec!["1 1"],
            ),
            (
                "select id, n::int from g where k = 'd' and n::int = q + 1 order by n::int, q, id",
                vec!["2 3", "5 4"],
            ),
            // One value written after the conversion, and as a range.
            (
                "select id, count(*) over (partition by q) from g where k = 'd' and n::int > 3 and q = 3 order by q, id",
                vec!["4 2", "5 2"],
            ),
            (
                "select id, count(*) over (partition by q order by id) from g where k = 'd' and n::int > 3 and q >= 3 and q <= 3",
                vec!["4 1", "5 2"],
            ),
            // Below a union, the value of each branch counts.
            (
                "select k, id from (select k, id from g where k = 'd' and n::int > 3 union all select k, id from g where k = 'd' and n::int < 5) order by k, id",
                vec!["d 1", "d 2", "d 4", "d 5", "d 5"],
            ),
            (
                "select k, id from (select k, id from g where k = 'd' and n::int > 3 union all select k, id from g where k = 'x' and q + 1 > 2) order by k, id",
                vec!["d 1", "d 4", "d 5", "x 3"],
            ),
            (
                "select id, count(*) over (partition by k) from (select k, id from g where k = 'd' and n::int > 7 union all select k, id from g where k = 'x' and 10 / q > 2) order by id",
                vec!["3 1", "4 1"],
            ),
            // Branches of which the engine sorts each by other columns
            // ([`crate::missing_sorts`]).
            (
                "with h as (select * from (values (1, 'd', '7', 1), (2, 'd', '3', 3), (3, 'x', 'zz', 4), (4, 'd', '4', 4)) h(id, k, n, q)) select id from (select id, k, q, n::int ci from h where k = 'd' and id = q union all select id, k, q, n::int ci from h where k = 'd' and n::int > 2 and q > 0 and n::int = q) order by ci, q, id",
                vec!["2", "4", "4", "1"],
            ),
            (
                "with h as (select * from (values (1, 'd', '7', 1), (2, 'd', '3', 3), (3, 'x', 'zz', 4), (4, 'd', '4', 4)) h(id, k, n, q)) select id from (select id, k, q, n::int ci from h where k = 'd' and n::int > 2 and q > 0 and n::int = q union all select id, k, q, n::int ci from h where k = 'd' and id = q) order by q, ci, id",
                vec!["1", "2", "4", "4"],
            ),
            (
                "with h as (select * from (values (1, 'd', '7', 1), (2, 'd', '3', 3), (3, 'x', 'zz', 4), (4, 'd', '4', 4)) h(id, k, n, q)) select id from (select id, k, q, n::int ci from h where k = 'd' and n::int > 2 and q > 0 and n::int = q union all select id, k, q, n::int ci from h where k = 'd' and n::int > 2 and q > 0 and n::int = q) order by ci, q, id",
                vec!["2", "2", "4", "4"],
            ),
            // The kind of statement of #318.
            (
                "with c as (select id, k, s::date dd from g where k = 'd') select id from (select id, row_number() over (partition by k order by dd desc) rn from c where dd >= '2024-05-01') where rn = 1",
                vec!["4"],
            ),
            // A filter above a join, and one on each side of it.
            (
                "select g.id, row_number() over (partition by g.k, g.q order by u.id) from g join (select id, q from g) u on g.id = u.id where g.k = 'd' and g.q = 3 and g.n::int + u.q > 3 order by g.id",
                vec!["4 1", "5 2"],
            ),
            (
                "select g.k, u.q, g.id from (select * from g where k = 'd' and n::int > 3) g join (select * from g where q = 3 and k = 'd' and n::int > 3) u on g.q = u.q and g.id = u.id order by g.k, u.q, g.id",
                vec!["d 3 4", "d 3 5"],
            ),
            (
                "select g.k, g.id, u.id from g left join g u on g.id > u.id and u.q > 0 and 10 / u.q > g.q + 3 where g.k = 'd' and g.n::int = 9 order by g.k, g.id, u.id",
                vec!["d 4 1"],
            ),
        ] {
            let want = want.into_iter().map(String::from).collect();
            assert_eq!(in_their_order(sql), Ok(want), "{sql}");
        }
    }

    /// Recorded on Snowflake 2026-12-23 (#318): all of these run.
    #[test]
    #[allow(clippy::too_many_lines)] // a list of statements
    fn a_condition_that_can_fail_reads_only_the_rows_kept_before_it() {
        let cases: [(&str, &[i128]); 65] = [
            // A CTE, a derived table, two of them.
            (
                "with c as (select id, s::date dd from y where k = 'd') select id from c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from (select id, s::date dd from y where k = 'd') c where dd between '2024-05-01' and '2024-05-31'",
                &[1, 5],
            ),
            (
                "select id from (select id, dd from (select id, r, s::date dd from y where k = 'd') a where r > 1) b where dd >= '2024-05-01'",
                &[4],
            ),
            (
                "with c as (select id, n::int nn from y where k = 'd') select id from c where nn >= 5",
                &[1, 2, 4],
            ),
            (
                "with c as (select id, 10 / q v from y where k = 'd') select id from c where v >= 5",
                &[1, 4, 5],
            ),
            // One filter.
            (
                "select id from y where k = 'd' and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from y where q > 0 and 10 / q >= 5 and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            // A number's conversion and a division may come first.
            ("select id from y where n::int >= 5 and k = 'd'", &[1, 2, 4]),
            ("select id from y where 10 / q >= 5 and k = 'd'", &[1, 4, 5]),
            (
                "select id from y where n::int >= 5 and s like '2024%'",
                &[1, 2, 4],
            ),
            // Guards behind which the engine moves the conversion.
            (
                "with c as (select id, s::date dd from y where nullif(k, 'x') is not null) select id from c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "with c as (select id, s::date dd from y where coalesce(k, 'x') = 'd') select id from c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "with c as (select id, s::date dd from y where iff(k = 'd', 1, 0) = 1) select id from c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "with c as (select id, s::date dd from y where k = 'd' and id > 0) select id from c where id > 1 and dd >= '2024-05-01'",
                &[4, 5],
            ),
            (
                "with c as (select id, k, s::date dd from y) select id from c where k = 'd' and dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "with c as (select id, s::date dd from y where q::decimal(38,0) + 1 > 1) select id from c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "with c as (select id, s::date dd from y where date_trunc('month', iff(k = 'd', '2024-05-17'::date, null)) = '2024-05-01') select id from c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "with c as (select id, s::date dd from y where iff(k = 'd', 1, 0) % 2 = 1) select id from c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            // Parts of dates count as guards wherever they are written.
            (
                "with c as (select id, s::date dd from y where year(iff(k = 'd', '2024-05-17'::date, null)) = 2024) select id from c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from y where s::date >= '2024-05-01' and month(iff(k = 'd', '2024-05-17'::date, null)) = 5",
                &[1, 4, 5],
            ),
            (
                "select id from y where s::date >= '2024-05-01' and date_part('hour', iff(k = 'd', '2024-05-17 01:00:00'::timestamp, null)) = 1",
                &[1, 4, 5],
            ),
            // The outer condition makes the inner one redundant.
            (
                "with c as (select id, q, s::date dd from y where q > 0) select id from c where q > 1 and dd >= '2024-05-01'",
                &[1, 4],
            ),
            (
                "select id from (select id, q, dd from (select id, q, s::date dd from y where q > 0) a where q >= 1) b where q = 2 and dd >= '2024-05-01'",
                &[1, 4],
            ),
            // The condition left takes the place of the ones it makes redundant.
            (
                "with c as (select id, q, s::date dd from y where q > 0) select id from c where dd >= '2024-05-01' and q > 1",
                &[1, 4],
            ),
            (
                "with c as (select id, k, s::date dd from y where k <> 'x') select id from c where dd >= '2024-05-01' and k = 'd'",
                &[1, 4, 5],
            ),
            (
                "with c as (select id, k, s::date dd from y where k in ('d', 'e')) select id from c where dd >= '2024-05-01' and k = 'd'",
                &[1, 4, 5],
            ),
            (
                "select id from y where q > 0 and s::date >= '2024-05-01' and q > 1",
                &[1, 4],
            ),
            (
                "select id from y where (id < 2 or s::date >= '2024-05-01') and id <> 6 and k = 'd' and id >= 2 and id <> 3",
                &[4, 5],
            ),
            // So it does in a side of an OR.
            (
                "select id from y where (k = 'd' and s::date >= '2024-05-01' and k <> 'x') or id = 3",
                &[1, 3, 4, 5],
            ),
            (
                "select id from y where (q > 0 and q > 1 and s::date >= '2024-05-01') or id = 3",
                &[1, 3, 4],
            ),
            (
                "select id from y where (q > 0 and s::date >= '2024-05-01' and q > 1) or id = 3",
                &[1, 3, 4],
            ),
            // Arithmetic as a guard.
            (
                "select id from y where q * r > 0 and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from y where q * 1.5 > 0 and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from y where round(q) > 0 and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from y where trunc(q / 2, 1) > 0 and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from y where k <= 'd' and k in ('d', 'e', 'x') and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select y.id from (select * from y where q > 0 and s::date >= '2024-05-01') y \
                 left join (values (1)) u(r) on y.id = u.r where y.n::int < 7",
                &[1, 4, 5],
            ),
            // The engine takes an `OR` or a comparison written differently for a
            // change, and only one side of the `OR` is left.
            (
                "select id from y where (k = 'z' or k in ('d', 'x')) and 0 < q and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from y where (q > 0 and q > 1 and s::date >= '2024-05-01') or (q > 4 and q < 3 and id = 3)",
                &[1, 4],
            ),
            (
                "select id from y where 5 - q between 0 and 4 and s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            // No value is in the range.
            (
                "select id from (select * from y where n::int between 5 and 3) c where q >= 0",
                &[],
            ),
            // A conversion used twice, which the engine computes once.
            (
                "with c as (select id, s::date dd from y where coalesce(k, 'x') = 'd') select id from c where dd between '2024-05-01' and '2024-05-31'",
                &[1, 5],
            ),
            (
                "with c as (select id, n::int nn from y where upper(k) = 'D') select id from c where nn = 5 or nn = 7",
                &[1, 2, 4],
            ),
            (
                "select id from y where n::int between 5 and 7 and k = 'd'",
                &[1, 2, 4],
            ),
            // The engine simplifies the OR to its second side.
            (
                "select id from y where k = 'd' and id >= 2 and (id < 1 or s::date >= '2024-05-01')",
                &[4, 5],
            ),
            (
                "select id from y where s <> '' and k = 'd' and id >= 2 and (id < 1 or s::date >= '2024-05-01')",
                &[4, 5],
            ),
            // OR, and AND inside it.
            (
                "select id from y where k = 'x' or k is null or s::date >= '2024-05-01'",
                &[1, 3, 4, 5, 6],
            ),
            (
                "select id from y where (k = 'd' and s::date >= '2024-06-01') or r = 2",
                &[2, 4, 6],
            ),
            (
                "select id from y where n::int >= 5 or coalesce(k, 'x') = 'x'",
                &[1, 2, 3, 4, 6],
            ),
            // Conversions in a select list that is narrower than the table.
            (
                "select dd - dd + 1 from (select k, (s || n || 'x')::date dd from y where 1 = 0) c",
                &[],
            ),
            (
                "select 1 from (select k, left(s || n, 10)::date dd from y where k = 'd') c where dd is not null",
                &[1, 1, 1, 1],
            ),
            (
                "select nn from (select k, (n || '')::int nn from y where k = 'd') c",
                &[1, 5, 5, 7],
            ),
            // Joins on the converted column, and joins that exclude the row.
            (
                "select c.id from (select id, s::date dd from y where k = 'd') c join x on c.dd = x.d::date where x.d >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select y.id from y join x on y.k = 'd' and y.s::date = x.d::date",
                &[1, 2, 4, 5],
            ),
            (
                "select y.id from y join x on y.k = 'd' and y.r = x.id where y.s::date >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from (select y.id, y.s::date dd from y join x on y.k = x.k and y.r = x.id) c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from (select y.id, y.s::date dd from y left join x on y.k = x.k and y.r = x.id where x.id is not null) c where dd >= '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select x.id from x where exists (select 1 from y where y.k = 'd' and y.s::date = x.d::date) and x.d >= '2024-05-01'",
                &[1, 3],
            ),
            // Groups, windows, DISTINCT and UNION over numbers.
            (
                "select m from (select k, s, min(id) m from y group by k, s) g where g.k = 'd' and g.s::date > '2024-05-01'",
                &[1, 4],
            ),
            (
                "select id from (select id, s, k, row_number() over (partition by k order by id) rn from y) w where w.k = 'd' and w.s::date > '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select id from (select id, s::date dd, row_number() over (order by id) rn from y where k = 'd') w where dd > '2024-05-01'",
                &[1, 4, 5],
            ),
            (
                "select nn from (select distinct n::int nn from y where k = 'd') c where nn >= 5",
                &[5, 7],
            ),
            (
                "select id from (select id, n::int nn from y where k = 'd' union all select id, 9 from x) c where nn >= 5",
                &[1, 1, 2, 2, 3, 4],
            ),
            // Aggregates and a limit above.
            (
                "with c as (select id, s::date dd from y where k = 'd') select count(*) from c where dd >= '2024-05-01'",
                &[3],
            ),
            (
                "with c as (select id, s::date dd from y where k = 'd') select id from c where dd >= '2024-05-01' order by dd, id limit 2",
                &[1, 5],
            ),
        ];
        let wrong: Vec<_> = cases
            .iter()
            .map(|(sql, want)| (sql, ids(sql), want))
            .filter(|(_, got, want)| got.as_deref() != Ok(**want))
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Guards and conversions in the form that the query rewrite and the planners
    /// give them.
    #[test]
    fn rewritten_conditions_guard_and_are_guarded() {
        let dated = "s::date >= '2024-05-01'";
        let number_join = "select y.id from y join x on y.n::int = x.id + 4 where";
        let cases: Vec<(String, &[i128])> = vec![
            (
                "with c as (select id, s::date dd from y where k::string = 'd') select id from c where dd >= '2024-05-01'".to_string(),
                &[1, 4, 5],
            ),
            (format!("select id from y where k::text = 'd' and {dated}"), &[1, 4, 5]),
            (format!("select id from y where try_cast(q::varchar as number) = 2 and {dated}"), &[1, 4]),
            (format!("select id from y where q::int > 0 and {dated}"), &[1, 4, 5]),
            (format!("select id from y where sqrt(abs(q)) > 0 and {dated}"), &[1, 4, 5]),
            (format!("select id from y where q::float / 2 > 0.1 and {dated}"), &[1, 4, 5]),
            (format!("select id from y where q * r > 0.5 and {dated}"), &[1, 4, 5]),
            (format!("select id from y where q + q > 0.5::number(10,2) and {dated}"), &[1, 4, 5]),
            (format!("{number_join} y.k::string = 'd'"), &[1, 2, 4]),
            (format!("{number_join} y.k::string in ('d', 'e')"), &[1, 2, 4]),
            (format!("{number_join} y.k::string like 'd%'"), &[1, 2, 4]),
            (format!("{number_join} y.k::string <> 'x'"), &[1, 2, 4]),
            (format!("{number_join} y.k::varchar(1) = 'd'"), &[1, 2, 4]),
            (format!("{number_join} sqrt(y.q) > 1"), &[1, 2, 4]),
            (format!("{number_join} y.q::float / y.r > 0.4"), &[1, 2, 4]),
            (format!("{number_join} 1 / (y.q::float - 1) > 0.1 and y.q > 0"), &[1, 2, 4]),
            (format!("{number_join} power(y.q + 1, -1) < 0.6"), &[1, 2, 4]),
            (format!("{number_join} coalesce(y.q::varchar(9), '0') <> '0'"), &[1, 2, 4]),
            (format!("{number_join} iff(y.q = 0, 0, 10 / y.q) > 1"), &[1, 2, 4]),
            (format!("{number_join} case when y.q > 0 then 10 / y.q end > 1"), &[1, 2, 4]),
            (
                "select y.id from y left join x on y.r = x.id and y.n::int > 1 where y.k::string = 'd'".into(),
                &[1, 2, 4, 5],
            ),
            // Functions with no value for some numbers.
            ("select id from y where q > 0 and sqrt(q - 1) >= 1".into(), &[1, 2, 4]),
            ("select id from y where q > 0 and power(q, -1) > 0.4".into(), &[1, 4, 5]),
            ("select id from y where q > 0 and 1 / q::float > 0.4".into(), &[1, 4, 5]),
            ("select id from y where r > 1 and split_part(s, '-', r - 1) = '2024'".into(), &[2]),
            // The condition of an outer join that only the join can evaluate.
            (
                "select y.id from y left join x on y.r = x.id and y.q > 0 and 10 / y.q > 1".into(),
                &[1, 2, 3, 4, 5, 6],
            ),
            (
                "select y.id from x right join y on x.id > y.r and y.q > 0 and 10 / y.q > 9".into(),
                &[1, 2, 3, 4, 5, 5, 6],
            ),
        ];
        let wrong: Vec<_> = cases
            .iter()
            .map(|(sql, want)| (sql, ids(sql), want))
            .filter(|(_, got, want)| got.as_deref() != Ok(**want))
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The class of each conversion and function in the form that the engine
    /// evaluates.
    #[allow(clippy::too_many_lines)] // a list of expressions
    #[tokio::test]
    async fn rewritten_expressions_have_the_class_they_were_written_with() {
        use Class::{Angle, Date, Domain, Edge, Number, Plain, Text};
        let t = "(select column1 k, column2 s, column3 q, column4 r, column5 p, column6 f, \
            column7 d, column8 z, column9 b, column10 l from (values \
            ('d', '2024-05-17', 2::number(38,0), 1::number(38,0), 1.5::number(10,2), 2.5::float, \
            '2024-05-17'::date, '2024-05-17 01:00:00'::timestamp_ntz, x'41', \
            '2024-05-17 01:00:00'::timestamp_ltz), \
            ('x', 'abc', 0, 1, 0.5, 0.5::float, '2024-06-17'::date, '2024-05-18 01:00:00'::timestamp_ntz, \
            x'42', '2024-05-18 01:00:00'::timestamp_ltz), \
            (null, null, null, null, null, null, null::date, null::timestamp_ntz, null, \
            null::timestamp_ltz)))";
        let mut wrong = Vec::new();
        for (condition, want) in [
            // Text and bytes.
            ("q::varchar = '2'", Plain),
            ("p::string = '2'", Plain),
            ("f::text = '2'", Plain),
            ("d::varchar >= '2025'", Plain),
            ("z::varchar >= '2025'", Plain),
            ("l::varchar >= '2025'", Edge),
            ("b::varchar = '41'", Plain),
            ("k::varchar(3) = 'd'", Number),
            ("k::char = 'd'", Number),
            ("try_cast(k as varchar(3)) = 'd'", Plain),
            ("k::binary = x'41'", Number),
            ("b::binary = x'41'", Plain),
            ("b::binary(1) = x'41'", Number),
            ("try_cast(k as binary) = x'41'", Plain),
            // Numbers.
            ("s::int > 1", Number),
            ("s::number(10,2) > 1", Number),
            ("s::float > 1", Number),
            ("s::boolean", Number),
            ("try_cast(s as int) > 1", Plain),
            ("q::int > 1", Edge),
            ("p::int > 1", Edge),
            ("q::float > 1", Plain),
            ("q::number(10,2) > r", Number),
            ("f::int > 1", Number),
            ("q::boolean", Plain),
            // Dates and times.
            ("s::date > '2024-05-01'", Date),
            ("s::time > '01:00'", Date),
            ("s::timestamp_ntz > '2024-05-01'", Date),
            ("s::timestamp_ltz > '2024-05-01'", Date),
            ("s::timestamp_tz is not null", Date),
            ("to_date(s) > '2024-05-01'", Date),
            ("try_cast(s as date) > '2024-05-01'", Text),
            ("try_cast(s as time) > '01:00'", Text),
            ("try_cast(s as timestamp_ntz) > '2024-05-01'", Text),
            ("try_cast(s as timestamp_ltz) > '2024-05-01'", Plain),
            ("try_cast(s as timestamp_tz) is not null", Plain),
            ("z::date > '2024-05-01'", Plain),
            ("z::time > '01:00'", Plain),
            ("z::timestamp_ltz > '2024-05-01'", Edge),
            ("z::timestamp_tz is not null", Edge),
            ("l::date > '2024-05-01'", Edge),
            ("d::timestamp_ntz > '2024-05-01'", Number),
            // Arithmetic.
            ("q + r > 1", Edge),
            ("q * r > 0.5", Edge),
            ("q + r > p", Edge),
            ("p + 1 > 2", Plain),
            ("-q > 1", Plain),
            ("+q > 1", Plain),
            ("f * 2 > 1", Plain),
            ("f / 2 > 1", Plain),
            ("f / 0 > 1", Domain),
            ("q / 2 > 1", Edge),
            ("q / r > 1", Domain),
            ("q % 2 = 1", Edge),
            ("q % r = 1", Domain),
            ("q / f > 1", Domain),
            ("f / q > 1", Domain),
            ("p % f > 1", Domain),
            ("f % q > 1", Domain),
            ("s / f > 1", Domain),
            ("ceil(p) > 1", Plain),
            ("floor(p, 1) > 1", Edge),
            ("round(p) > 1", Edge),
            ("round(p, 1) > 1", Edge),
            ("abs(q) > 1", Plain),
            ("sign(q) > 0", Plain),
            ("sqrt(q) > 1", Domain),
            ("sqrt(abs(q)) > 1", Plain),
            ("ln(q) > 1", Domain),
            ("log(2, q) > 1", Domain),
            ("acos(q) > 1", Angle),
            ("asin(q) > 1", Angle),
            ("acos(s) > 1", Number),
            ("atanh(q) > 1", Domain),
            ("factorial(q) > 1", Domain),
            ("exp(q) > 1", Plain),
            ("power(q, 2) > 1", Plain),
            ("power(q, -1) > 1", Plain),
            ("power(q, 0.5) > 1", Domain),
            ("power(q, r) > 1", Domain),
            ("power(2, r) > 1", Plain),
            ("power(-2, r) > 1", Domain),
            // Conditionals.
            ("iff(q = 0, 0, 10 / q) > 1", Domain),
            ("iff(q = 0, 0, 1) = 1", Plain),
            ("case when q > 0 then 10 / q end > 1", Domain),
            ("decode(k, 'd', 1, 0) = 1", Plain),
            ("coalesce(k, 'x') = 'd'", Plain),
            ("nvl(q, 0) = 1", Plain),
            ("nullif(k, 'x') = 'd'", Plain),
            ("greatest(q, r) = 1", Plain),
            // Text functions.
            ("upper(k) = 'D'", Text),
            ("k || 'x' = 'dx'", Text),
            ("k like 'd%'", Text),
            ("substr(s, 1, 4) = '2024'", Text),
            ("left(s, 4) = '2024'", Text),
            ("split_part(s, '-', 1) = '2024'", Text),
            ("split_part(s, '-', r) = '2024'", Domain),
            ("regexp_count(k, 'd') > 0", Text),
            ("regexp_count(k, 'd', 1) > 0", Text),
            ("regexp_count(k, 'd', r) > 0", Date),
            ("regexp_count(k, 'd', 1, k) > 0", Date),
            ("regexp_count(s, k) > 0", Date),
            ("regexp_like(k, 'd')", Text),
            ("regexp_like(k, 'd', k)", Date),
            ("regexp_like(s, k)", Date),
            ("regexp_like(k, 'd', 'i')", Text),
            ("not regexp_like(k, 'd')", Text),
            ("not regexp_like(s, k)", Date),
            ("regexp_replace(k, 'd', s) = 'abc'", Date),
            ("regexp_replace(k, 'd', 'x', 1, 0, k) = 'x'", Date),
            ("regexp_replace(k, 'd', 'x') = 'x'", Text),
            ("k rlike 'd'", Text),
            ("position('d', k) = 1", Text),
            ("position('d', k, r) = 1", Edge),
            ("ascii(k) = 1", Text),
            ("regexp_replace(s, k, 'x') = 'x'", Date),
            ("regexp_instr(k, 'd', r) > 0", Date),
            ("lpad(k, 3, 'x') = 'xxd'", Edge),
            ("repeat(k, 2) = 'dd'", Edge),
            // Parts of dates.
            ("year(d) = 2024", Edge),
            ("date_trunc('month', d) = '2024-05-01'", Edge),
            ("dayofweek(z) = 1", Edge),
            ("to_char(d, 'YYYY') = '2024'", Edge),
            // Unknown here.
            ("chr(q) = 'a'", Date),
        ] {
            let sql = format!("select 1 from {t} where {condition}");
            let plan = physical_plan(&sql, true).await;
            let mut class = None;
            plan.apply(|node| {
                if let Some(filter) = filter_of(node) {
                    let schema = filter.input().schema();
                    class = class.max(Some(classify(filter.predicate(), &schema).0));
                }
                Ok(TreeNodeRecursion::Continue)
            })
            .unwrap();
            if class != Some(want) {
                let plan = displayable(plan.as_ref()).indent(false).to_string();
                wrong.push(format!("{condition}: {class:?}, not {want:?}\n{plan}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Recorded on Snowflake 2026-12-23 (#318): a conversion to a date reads the
    /// rows that only a later condition, a `LIKE` or a join excludes.
    #[test]
    fn a_date_conversion_with_no_guard_before_it_fails() {
        for sql in [
            "select id from y where s::date >= '2024-05-01'",
            "select id from y where s::date >= '2024-05-01' and k = 'd'",
            "select id from y where s like '2024%' and s::date >= '2024-05-01'",
            "select id from y where s::date >= '2024-05-01' or k = 'x'",
            "select y.id from y join x on y.k = x.k and y.s::date = x.d::date",
            "select y.id from y join x on y.r = x.id where nullif(y.s, '')::date is not null",
            "select y.id from y join x on y.r = x.id where coalesce(y.s::date, '2024-01-01'::date) > '2024-02-01'",
            "select x.id from x where exists (select 1 from y where y.k = x.k and y.s::date = x.d::date having count(*) > 1)",
        ] {
            assert_eq!(ids(sql), Err("100040".to_string()), "{sql}");
        }
    }

    /// The filter that `node` runs, if it is one.
    fn filter_of(node: &Arc<dyn ExecutionPlan>) -> Option<&FilterExec> {
        match node.downcast_ref::<GuardedFilter>() {
            Some(guarded) => guarded.run(),
            None => node.downcast_ref(),
        }
    }

    /// Guarding a filter changes no property of a plan, whatever the engine takes from
    /// the condition: each operator above has the very object it was planned with.
    #[tokio::test]
    async fn a_guarded_filter_has_the_properties_it_was_planned_with() {
        let y = "(values (1, 'd', '7', 2, 2), (2, 'x', 'zz', 3, 3)) y(id, k, n, q, r)";
        for condition in [
            "k = 'd' and n::int > 3",
            "n::int > 3 and k in ('d')",
            "k = 'd' and n::int = 7",
            "k = 'd' and q = r and n::int = q + 5",
            "k = 'd' and n::int > 3 and q >= 2 and q <= 2",
            "k = 'd' and (n::int > 3 or 10 / q > 1) and r + 1 = 3",
        ] {
            let sql = format!(
                "select id, count(*) over (partition by k, q) from \
                 (select * from {y} where {condition} union all select * from {y} where {condition})"
            );
            let ctx = crate::tests::empty_context();
            let (state, plan) = crate::plan(&ctx, &rewritten(&sql), &crate::tests::utc(), &[])
                .await
                .unwrap()
                .into_parts();
            let mut rules = physical_optimizer_rules();
            rules.retain(|rule| rule.name() != GuardFilters.name());
            let state = SessionStateBuilder::new_from_existing(state)
                .with_physical_optimizer_rules(rules)
                .build();
            let before = state.create_physical_plan(&plan).await.unwrap();
            let after = GuardFilters
                .optimize(Arc::clone(&before), &ConfigOptions::new())
                .unwrap();
            let nodes = |plan: &Arc<dyn ExecutionPlan>| {
                let (mut properties, mut guarded) = (Vec::new(), 0);
                plan.apply(|node| {
                    properties.push(Arc::clone(node.properties()));
                    guarded += usize::from(node.is::<GuardedFilter>());
                    Ok(TreeNodeRecursion::Continue)
                })
                .unwrap();
                (properties, guarded)
            };
            let ((before, none), (after, guarded)) = (nodes(&before), nodes(&after));
            assert_eq!((none, guarded), (0, 2), "{sql}");
            assert_eq!(before.len(), after.len(), "{sql}");
            assert!(
                before.iter().zip(&after).all(|(b, a)| Arc::ptr_eq(b, a)),
                "{sql}"
            );
        }
    }

    /// The physical plan of `sql`, by this module's rules or by the engine's.
    async fn physical(sql: &str, ours: bool) -> String {
        let plan = physical_plan(sql, ours).await;
        displayable(plan.as_ref()).indent(false).to_string()
    }

    async fn physical_plan(sql: &str, ours: bool) -> Arc<dyn ExecutionPlan> {
        let ctx = crate::tests::empty_context();
        let (state, plan) = crate::plan(&ctx, &rewritten(sql), &crate::tests::utc(), &[])
            .await
            .unwrap()
            .into_parts();
        let mut state = SessionStateBuilder::new_from_existing(state);
        if !ours {
            state = state
                .with_optimizer_rules(crate::correlated::optimizer_rules())
                .with_physical_optimizer_rules(PhysicalOptimizer::new().rules);
        }
        state.build().create_physical_plan(&plan).await.unwrap()
    }

    /// A condition that can't fail is where the engine puts it, in one filter.
    #[tokio::test]
    async fn conditions_that_cannot_fail_keep_the_engine_s_plan() {
        let y = "(values (1, 'd', date '2024-05-17'), (2, 'x', date '2024-05-18')) y(id, k, d)";
        let x = "(values (1, 'd'), (3, 'e')) x(id, k)";
        for sql in [
            format!("select id from {y} where k = 'd' and d >= '2024-05-01'"),
            format!(
                "select id from (select id, d::varchar t from {y} where k = 'd') c where t >= '2024-05-01'"
            ),
            format!(
                "select id from {y} where id::decimal(38,0) > 1 and (k = 'd' or d > '2024-05-01')"
            ),
            format!(
                "select y.id from {y} join {x} on y.id = x.id where y.d::varchar > '2024-05-01' and x.k = 'd'"
            ),
            format!("select id from {y} where id > 1 and try_cast(k as varchar(1)) = 'd'"),
            format!("select id from {y} where id > 1 and id::float / 2 > 0.5"),
        ] {
            assert_eq!(
                physical(&sql, true).await,
                physical(&sql, false).await,
                "{sql}"
            );
        }
    }

    /// Above a join, with one below it that drops what it can without failing.
    #[tokio::test]
    async fn a_condition_that_can_fail_stays_above_a_join() {
        let y = "(select column1 id, column2 k, column3 s from (values (1, 'd', '2024-05-17'), (2, 'x', 'abc')))";
        let x = "(values (1, 'd'), (3, 'e')) x(id, k)";
        let sql =
            format!("select y.id from {y} y join {x} on y.k = x.k where y.s::date >= '2024-05-01'");
        let plan = physical(&sql, true).await;
        let lines: Vec<&str> = plan.lines().collect();
        let at = |part: &str| {
            lines
                .iter()
                .position(|l| l.contains("Filter") && l.contains(part))
        };
        let join = lines.iter().position(|l| l.contains("Join"));
        assert!(at(" CAST").is_some() && at(" CAST") < join, "{plan}");
        assert!(at("TRY_CAST") > join, "{plan}");
    }

    /// The one below also reads `TO_DATE` and a division, with NULL where they
    /// fail. One that fails only at the end of a type's range goes below whole.
    #[tokio::test]
    async fn conditions_below_a_join_drop_rows_without_failing() {
        let y = "(select column1 id, column2 q, column3 s from (values (1, 2, '2024-05-17'), (2, 0, 'abc'), (3, null, null)))";
        for (condition, below, held) in [
            ("10 / y.q > 3", "nullif", true),
            ("10 % y.q > 3", "nullif", true),
            ("to_date(y.s) >= '2024-05-01'", "TRY_CAST", true),
            (
                "y.s::timestamp_ntz(3) >= '2024-05-01'",
                "snowmock_try_stamp_cast(",
                true,
            ),
            (
                "y.s::timestamp_ltz >= '2024-05-01'",
                "snowmock_try_to_ltz",
                true,
            ),
            (
                "to_timestamp(y.s) >= '2024-05-01'",
                "snowmock_try_stamp_cast(",
                true,
            ),
            (
                "to_timestamp(y.s, 'YYYY-MM-DD') >= '2024-05-01'",
                "snowmock_try_read_format(",
                true,
            ),
            (
                "to_date(y.s, 'YYYY-MM-DD') is null",
                "snowmock_try_read_format(",
                true,
            ),
            ("y.s::timestamp_tz is not null", ", 9, true)", true),
            ("y.s::varchar(3) = 'abc'", ", 3, true)", true),
            ("iff(y.q = 0, 0, 10 / y.q) > 1", "nullif", true),
            ("case when y.q > 0 then 10 / y.q end > 1", "nullif", true),
            ("sqrt(y.q) > 1", "snowmock_try_sqrt(", true),
            ("ln(y.q) > 0", "snowmock_try_ln(", true),
            ("factorial(y.q) > 1", "snowmock_try_factorial(", true),
            ("regexp_like(y.s, y.s)", "snowmock_try_regexp_like(", true),
            ("regexp_like(y.s, 'a.*')", "regexp_like(", false),
            ("split_part(y.s, '-', y.q) = '05'", "nullif", true),
            ("power(y.q, -1) > 0.1", " power(", false),
            ("power(y.q, y.id) > 0.1", "snowmock_try_power(", true),
            (
                "coalesce(y.s::date, y.s::date) > '2024-05-01'",
                "TRY_CAST",
                true,
            ),
            ("y.s::date is not null", "TRY_CAST", true),
            ("y.s::date::varchar like '2024%'", "TRY_CAST", true),
            ("y.q::float / y.q > 0.5", "snowmock_try_float_divide(", true),
            ("y.q::varchar = '2'", "snowmock_cast_varchar", false),
            ("y.q * y.id > 0.5", "snowmock_multiply", false),
            ("y.q::float / 2 > 0.5", " / 2", false),
            ("y.q * y.id > 3", "snowmock_multiply", false),
            ("round(y.q / 3) > 0", "round", false),
        ] {
            let sql = format!(
                "select y.id from {y} y join (values (1), (2)) x(id) on y.id = x.id where {condition}"
            );
            let plan = physical(&sql, true).await;
            let (above, under) = plan.split_once("Join").unwrap();
            assert!(under.contains(below), "{plan}");
            // One copy, however often the engine's rules run.
            assert_eq!(under.matches(COPY).count(), usize::from(held), "{plan}");
            assert_eq!(above.contains("FilterExec"), held, "{plan}");
        }
    }

    /// `10 / y.q` in `depth` nested `COALESCE`s.
    fn nested_coalesce(depth: usize) -> String {
        (1..=depth).fold("10 / y.q".into(), |inner, n| {
            format!("coalesce(iff(y.q > {n}, {inner}, 10 / y.q), {n})")
        })
    }

    /// A copy repeats the first argument of a `COALESCE`.
    #[test]
    fn a_large_condition_has_no_copy_below_a_join() {
        // With the least stack that a statement is planned on, which the deepest of
        // these needs more of than a test's thread has (#1661).
        use snowmock_core::stack::{ORDINARY, on_stack};
        on_stack(ORDINARY, || {
            let runtime = tokio::runtime::Builder::new_current_thread().build();
            runtime.unwrap().block_on(large_conditions());
        })
        .unwrap();
    }

    async fn large_conditions() {
        let y = "(select column1 id, column2 q, column3 n from (values (1, 2, '5'), (2, 0, 'x'), (3, null, null)))";
        let sum = |terms| vec!["coalesce(y.n::int, 1)"; terms].join(" + ");
        for (condition, copies) in [
            (nested_coalesce(1), 1),
            (nested_coalesce(3), 1),
            (nested_coalesce(4), 0),
            (nested_coalesce(8), 0),
            (
                "coalesce(y.n::int, y.id::varchar::int, y.q::varchar::int, 0)".into(),
                1,
            ),
            (sum(2), 1),
            (sum(20), 0),
            (format!("{}y.q{}", "sqrt(".repeat(2), ")".repeat(2)), 1),
            (format!("{}y.q{}", "sqrt(".repeat(8), ")".repeat(8)), 1),
            (format!("{}y.q{}", "sqrt(".repeat(12), ")".repeat(12)), 0),
        ] {
            let sql = format!(
                "select y.id from {y} y join (values (1), (2)) x(id) on y.id = x.id \
                 join (values (1), (2)) z(id) on y.id = z.id where {condition} > 1"
            );
            let plan = physical(&sql, true).await;
            assert_eq!(plan.matches(COPY).count(), copies, "{plan}");
            assert!(
                plan.split_once("Join").unwrap().0.contains("FilterExec"),
                "{plan}"
            );
        }
    }

    /// A list is split only for the pruner, and not one inside another's operand.
    #[test]
    fn nested_long_lists_are_not_copied_to_prune_with() {
        let schema = Schema::new(vec![arrow::datatypes::Field::new(
            "s",
            DataType::Utf8,
            true,
        )]);
        let schema = DFSchema::try_from(schema).unwrap();
        let nodes = |e: &Expr| {
            let mut nodes = 0;
            e.apply(|_| {
                nodes += 1;
                Ok(TreeNodeRecursion::Continue)
            })
            .unwrap();
            nodes
        };
        let list = |of: Expr, count: i64| of.in_list((0..count).map(lit_i64).collect(), false);
        let number = Expr::Cast(Cast::new(Box::new(logical_expr::col("s")), DataType::Int64));
        let split = |condition: &Expr| {
            let copy = early(condition, &schema).unwrap().unwrap();
            (nodes(&copy), prunable(&copy).unwrap())
        };
        let mut nested = number.clone();
        for level in 1..=3 {
            nested = logical_expr::when(list(nested, 100), lit_i64(1))
                .otherwise(lit_i64(0))
                .unwrap();
            let (copy, pruned) = split(&list(nested.clone(), 100));
            assert!(
                nodes(&pruned) <= copy,
                "{level}: {} > {copy}",
                nodes(&pruned)
            );
        }
        // One of a cast is, into lists of 20.
        for (count, lists) in [(20, 1), (100, 5), (1000, 50), (1001, 1)] {
            let (_, pruned) = split(&list(number.clone(), count));
            assert_eq!(split_binary_owned(pruned, Operator::Or).len(), lists);
        }
    }

    fn lit_i64(value: i64) -> Expr {
        Expr::Literal(ScalarValue::Int64(Some(value)), None)
    }

    /// The statement for `condition` on `y` above a join that can fail in its `ON`.
    fn joined(condition: &str) -> String {
        format!(
            "select y.id from y join (values (1), (3)) u(r) on y.n::int = u.r + 4 where {condition}"
        )
    }

    /// `count` numbers: 1, 2, 4, 5 and others that no row has.
    fn long_list(count: usize) -> String {
        let others = (100..).take(count - 4).map(|n| n.to_string());
        let list = ["1", "2", "4", "5"].map(String::from).into_iter();
        list.chain(others).collect::<Vec<_>>().join(", ")
    }

    /// Long lists, a `DECODE` of many codes and an `OR` of many values are ordinary.
    #[tokio::test]
    async fn conditions_with_many_constants_have_a_copy_below_a_join() {
        let id = "y.id::varchar::int";
        let codes = |sep: &str, count: usize| {
            let codes = (1..=count).map(|n| {
                format!(
                    "{sep}{n}{}{}",
                    if sep == ", " { ", " } else { " then " },
                    n % 3
                )
            });
            codes.collect::<String>()
        };
        let sides = |of: &str, count: usize| {
            let sides = (1..=count).map(|n| format!("{of} = {n}"));
            format!("({})", sides.collect::<Vec<_>>().join(" or "))
        };
        let dates = (1..=1000).map(|n| format!("'{}-01-01'", 1000 + n));
        let dates = dates.collect::<Vec<_>>().join(", ");
        for (condition, copies) in [
            (format!("{id} in ({})", long_list(111)), 1),
            (format!("{id} in ({})", long_list(1000)), 1),
            (format!("{id} not in ({})", long_list(1000)), 1),
            (format!("y.s::date in ({dates})"), 1),
            (format!("({id} in ({}) or y.q = 7)", long_list(1000)), 1),
            (
                format!(
                    "case when {id} in ({}) then 1 else 0 end = 1",
                    long_list(1000)
                ),
                1,
            ),
            (format!("coalesce({id}, 0) in ({})", long_list(1000)), 1),
            (format!("decode({id}{}, 9) = 2", codes(", ", 20)), 1),
            (
                format!("case {id}{} else 9 end = 2", codes(" when ", 30)),
                1,
            ),
            (
                format!("decode({id}{}, null, 8, 9) = 2", codes(", ", 40)),
                1,
            ),
            (sides(id, 2), 1),
            (sides(id, 20), 1),
            (sides(id, 60), 1),
            (sides("y.n::float", 60), 1),
        ] {
            let sql = format!("with {Y} select y.id from y join x on y.r = x.id where {condition}");
            let plan = physical(&sql, true).await;
            assert_eq!(plan.matches(COPY).count(), copies, "{condition}: {plan}");
        }
    }

    /// Rows are looked up in one set of all values, below the join and above it.
    #[tokio::test]
    async fn a_long_list_is_one_set_to_look_up() {
        let sides = (1..=60).map(|n| format!("y.n::int = {n}"));
        for condition in [
            format!("y.n::int in ({})", long_list(10_000)),
            sides.collect::<Vec<_>>().join(" or "),
        ] {
            let sql =
                format!("with {Y} select y.id from y join x on y.r = x.id where ({condition})");
            let plan = physical(&sql, true).await;
            let filters = plan.lines().filter(|l| l.contains("FilterExec"));
            let filters = filters.map(|l| (l.matches(" IN ").count(), l.matches("(SET)").count()));
            assert_eq!(filters.collect::<Vec<_>>(), [(1, 1), (1, 1)]);
        }
    }

    /// Without the copy the `ON` reads the text of rows 3 and 6.
    #[test]
    fn conditions_with_many_constants_drop_rows_before_a_join() {
        let id = "y.id::varchar::int";
        let any = |values: &[&str]| {
            let sides = values.iter().map(|v| format!("{id} = {v}"));
            format!("({})", sides.collect::<Vec<_>>().join(" or "))
        };
        let many: Vec<String> = (100..160).map(|n| n.to_string()).collect();
        let mut many: Vec<&str> = many.iter().map(String::as_str).collect();
        many.extend(["1", "2", "4"]);
        for (condition, want) in [
            (format!("{id} in ({})", long_list(111)), vec![1, 2, 4]),
            (format!("{id} in ({})", long_list(1000)), vec![1, 2, 4]),
            (
                format!(
                    "{id} not in (3, 6, {})",
                    (100..1100)
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                vec![1, 2, 4],
            ),
            (
                format!(
                    "decode({id}, 1, 1, 2, 2, 3, 0, 4, 1, 5, 1, 6, 0, 7, 0, 8, 0, 9, 0, 10, 0, 0) > 0"
                ),
                vec![1, 2, 4],
            ),
            (
                format!("case {id} when 1 then 'a' when 2 then 'b' when 4 then 'a' end = 'a'"),
                vec![1, 4],
            ),
            // Rows 3 and 6 have no number, and `nullif` makes row 4 NULL.
            (
                format!(
                    "decode(nullif({id}, 4), 1, 'a', null, 'b', 2, 'c', 3, 'd', null, 'e', 6, 'd', 'f') = 'b'"
                ),
                vec![4],
            ),
            (
                format!("decode(nullif({id}, 4), 1, 'a', 2, 'c', 3, 'd', 6, 'd', 'f') = 'f'"),
                vec![4],
            ),
            (
                format!(
                    "case when {id} = 1 then 'a' when {id} = null then 'b' when {id} = 2 then 'a' else 'c' end = 'a'"
                ),
                vec![1, 2],
            ),
            (
                format!("decode({id}::float - 1, 0, 'a', 1, 'b', 3, 'a', 'c') = 'a'"),
                vec![1, 4],
            ),
            (any(&many), vec![1, 2, 4]),
            (any(&["1", "null", "2"]), vec![1, 2]),
            (any(&["1", "2.0", "4.5"]), vec![1, 2]),
            (any(&["1", "'2'", "4"]), vec![1, 2, 4]),
        ] {
            assert_eq!(ids(&joined(&condition)), Ok(want), "{condition}");
        }
        // Of a copy that is NULL and not false, and of one that failed.
        assert_eq!(
            ids(&joined(&format!("not {}", any(&["1", "null"])))),
            Ok(vec![])
        );
        assert_eq!(
            ids(&joined("(y.n::int = 5 or y.n::int = 7)")),
            Err("100038".to_string())
        );
    }

    /// A copy of a value has as many nodes, but the test for whether it fails has
    /// more for each level.
    #[test]
    fn a_large_copy_is_not_built_to_the_end() {
        let field = arrow::datatypes::Field::new("f", DataType::Float64, true);
        let schema = DFSchema::try_from(Schema::new(vec![field])).unwrap();
        let sqrt = domains::functions().find(|f| f.name() == "sqrt").unwrap();
        let column = Expr::Column("f".into());
        let condition = (0..12).fold(column, |inner, _| sqrt.call(vec![inner]));
        let copy = EarlyCopy::new(&schema);
        assert!(copy.fits(&condition));
        assert!(copy.fits(&copy.tried(&condition).unwrap().data));
        let failed = copy.failed(&condition).unwrap().unwrap();
        assert!(copy.too_large.get());
        // It stops with the call whose test is too large.
        let mut nodes = 0;
        failed
            .apply(|_| {
                nodes += 1;
                Ok(TreeNodeRecursion::Continue)
            })
            .unwrap();
        assert!(nodes < 2 * LARGEST, "{nodes}");
    }

    /// With a copy below the join and without one.
    #[test]
    fn conditions_of_any_size_keep_the_same_rows() {
        let join = "join (values (1), (1), (2), (3)) u(r) on y.r = u.r";
        for depth in 0..=3 {
            let value = nested_coalesce(depth);
            // Rows 3 and 6 divide by zero, so a guard has to come first.
            let sql = format!("select y.id from y {join} where y.k = 'd' and {value} > 3");
            assert_eq!(ids(&sql), Ok(vec![1, 1, 4, 5, 5]), "{depth}");
            let sql = format!("select y.id from y {join} where {value} > 3");
            assert_eq!(ids(&sql), Err("100051".to_string()), "{depth}");
        }
        for terms in [1, 2, 3, 20] {
            let sum = vec!["nvl(y.n::int, 0)"; terms].join(" + ");
            let sql = format!("select y.id from y {join} where y.k = 'd' and {sum} > {terms} * 4");
            assert_eq!(ids(&sql), Ok(vec![1, 1, 2, 4]), "{terms}");
            let sql = format!("select y.id from y {join} where {sum} > {terms} * 4");
            assert_eq!(ids(&sql), Err("100038".to_string()), "{terms}");
        }
    }

    /// A `DATE` can be further away than a timestamp, and rounding can add a digit.
    #[test]
    fn casts_that_can_fail_are_guarded() {
        let t = "t as (select column1 id, column2 k, column3 d, column4 n from (values \
            (1, 'd', date '2024-05-17', 1.25::decimal(4,2)), \
            (2, 'x', dateadd(day, 2000000000, date '1970-01-01'), 99.99::decimal(4,2)), \
            (3, 'd', date '2024-04-01', 2.50::decimal(4,2))))";
        for (guarded, want) in [
            ("d::timestamp >= '2024-05-01'", 1),
            ("n::decimal(2,0) >= 3", 3),
        ] {
            let sql = format!("with {t} select id from t where k = 'd' and {guarded}");
            assert_eq!(ids(&sql), Ok(vec![want]), "{sql}");
        }
    }

    /// One that can fail comes after the one it relies on, in the same filter.
    #[tokio::test]
    async fn a_condition_that_can_fail_is_evaluated_in_order() {
        let y = "(values (1, 'd', '2024-05-17'), (2, 'x', 'abc')) y(id, k, s)";
        let sql = format!(
            "select id from (select id, s::date dd from {y} where k = 'd') c where dd >= '2024-05-01'"
        );
        let plan = physical(&sql, true).await;
        assert_eq!(plan.matches("FilterExec").count(), 1, "{plan}");
        let (guard, guarded) = plan.split_once(" = d AND ").unwrap();
        assert!(guard.contains("FilterExec: IN ORDER ("), "{plan}");
        assert!(
            !guard.contains("CAST") && guarded.starts_with("CAST"),
            "{plan}"
        );
    }

    /// A table with `count` columns of text, and the `OR` of `side` for each of them.
    fn wide(count: usize, side: impl Fn(usize) -> String) -> (String, String) {
        let row = |id: usize, q: usize, first: &str, others: &str, last: &str| {
            let mut texts = vec![others; count];
            texts[0] = first;
            texts[count - 1] = last;
            format!("({id}, {q}, {})", texts.join(", "))
        };
        let rows = [
            row(1, 1, "'7'", "'7'", "'100'"),
            row(2, 1, "'7'", "'7'", "'7'"),
            row(3, 0, "'100'", "'zz'", "'zz'"),
            row(4, 1, "null", "null", "null"),
            row(5, 0, "'zz'", "'zz'", "'zz'"),
        ];
        let names: Vec<String> = (0..count).map(|n| format!("c{n}")).collect();
        let table = format!(
            "with w as (select * from (values {}) w(id, q, {}))",
            rows.join(", "),
            names.join(", ")
        );
        let sides: Vec<String> = (0..count).map(side).collect();
        (table, format!("({})", sides.join(" or ")))
    }

    /// The ids that the statement `sql` returns, sorted. In a debug build the engine's
    /// own planning of 100 sides takes more stack than a thread has by default.
    fn wide_ids(sql: &str) -> Vec<i64> {
        let sql = sql.to_string();
        let run = move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                let plan = physical_plan(&sql, true).await;
                let batches = datafusion::physical_plan::collect(plan, Arc::default());
                let mut ids = Vec::new();
                for batch in batches.await.unwrap() {
                    let column = arrow::compute::cast(batch.column(0), &DataType::Int64).unwrap();
                    ids.extend(column.as_primitive::<Int64Type>().values());
                }
                ids.sort_unstable();
                ids
            })
        };
        let thread = std::thread::Builder::new().stack_size(64 << 20);
        thread.spawn(run).unwrap().join().unwrap()
    }

    /// Each side reads only the rows that no side before it decides, of any number of
    /// columns. NULL is not false under a `NOT` and an `IS NULL`.
    #[test]
    fn conditions_on_many_columns_keep_the_same_rows() {
        for count in [2, 30, 200] {
            let (w, any) = wide(count, |n| format!("c{n}::int = 100"));
            let (_, guarded) = wide(count, |n| format!("(q > 0 and c{n}::int = 100)"));
            let (_, pair) = wide(count, |n| format!("w.c{n}::int + u.q = 101"));
            let (_, guarded_pair) = wide(count, |n| {
                format!("(w.q >= u.q and w.c{n}::int + u.q = 101)")
            });
            let all = any.replace(" or ", " and ").replace("= 100", "< 100");
            let all_pairs = pair.replace(" or ", " and ").replace("= 101", "< 101");
            // On keys, and on pairs of any rows.
            let on = |on: &str| {
                format!(
                    "select iff(u.r is null, 0, w.id) from w \
                     left join (values (1, 1), (2, 1), (3, 1), (4, 1)) u(r, q) on w.id = u.r and {on}"
                )
            };
            let on_any = |on: &str| {
                format!(
                    "select iff(u.r is null, 0, w.id) from w \
                     left join (values (0)) u(r) on w.id > u.r and {on}"
                )
            };
            for (sql, want) in [
                (
                    format!("select id from w where id < 5 and {any}"),
                    vec![1, 3],
                ),
                (
                    format!("select id from w where id < 5 and not {any}"),
                    vec![2],
                ),
                (format!("select id from w where id < 5 and {all}"), vec![2]),
                (
                    format!("select id from w where id < 5 and (id = 1 or {all})"),
                    vec![1, 2],
                ),
                (
                    format!("select id from w where id in (1, 2, 4) and {any} is null"),
                    vec![4],
                ),
                (
                    format!("select id from w where id in (1, 2, 4) and not ({any} is null)"),
                    vec![1, 2],
                ),
                (format!("select id from w where {guarded}"), vec![1]),
                (
                    format!(
                        "select w.id from w join (values (1), (3)) u(r) on w.id = u.r where {any}"
                    ),
                    vec![1, 3],
                ),
                (on(&pair), vec![0, 0, 0, 1, 3]),
                (on(&guarded_pair), vec![0, 0, 0, 0, 1]),
                (on(&all_pairs), vec![0, 0, 0, 0, 2]),
                (on_any(&guarded), vec![0, 0, 0, 0, 1]),
            ] {
                let sql = format!("{w} {sql}");
                assert_eq!(
                    wide_ids(&sql),
                    want,
                    "{count}: {}",
                    sql[w.len()..].chars().take(200).collect::<String>()
                );
            }
        }
    }

    /// An expression that repeated its sides, or an operator for each of them, would
    /// make planning grow faster than the condition.
    #[test]
    fn a_plan_grows_with_the_number_of_columns() {
        // On the stack that a statement has.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        on_deep_stack(|| runtime.block_on(plans_grow_with_the_number_of_columns())).unwrap();
    }

    async fn plans_grow_with_the_number_of_columns() {
        let sides: [fn(usize) -> String; 3] = [
            |n| format!("w.c{n}::int = 100"),
            |n| format!("(w.q > 0 and w.c{n}::int = 100)"),
            |n| format!("(w.id = 1 or w.c{n}::int < 100 and w.q > w.c{n}::int)"),
        ];
        for side in sides {
            for op in [" or ", " and "] {
                for from in ["w where", "w left join (values (1)) u(r) on w.id > u.r and"] {
                    let mut nodes_of = Vec::new();
                    for count in [15, 30, 60] {
                        let (w, any) = wide(count, side);
                        let condition = any
                            .replace(") or (", &format!("){op}("))
                            .replace("100 or w", &format!("100{op}w"));
                        let plan = physical_plan(
                            &format!("{w} select w.id from {from} {condition}"),
                            true,
                        )
                        .await;
                        let (mut nodes, mut filters) = (0, 0);
                        plan.apply(|node| {
                            filters += usize::from(filter_of(node).is_some());
                            let mut count = |e: &Arc<dyn PhysicalExpr>| {
                                e.apply(|_| {
                                    nodes += 1;
                                    Ok(TreeNodeRecursion::Continue)
                                })
                            };
                            if let Some(filter) = filter_of(node) {
                                count(filter.predicate())?;
                            }
                            if let Some(projection) = node.downcast_ref::<ProjectionExec>() {
                                for e in projection.expr() {
                                    count(&e.expr)?;
                                }
                            }
                            if let Some(join) = node.downcast_ref::<NestedLoopJoinExec>()
                                && let Some(filter) = join.filter()
                            {
                                count(filter.expression())?;
                            }
                            Ok(TreeNodeRecursion::Continue)
                        })
                        .unwrap();
                        assert!(filters <= 1, "{filters} filters");
                        assert!(nodes > count, "{nodes}: {from} {condition}");
                        nodes_of.push(nodes);
                    }
                    assert!(nodes_of[2] <= nodes_of[0] * 5, "{nodes_of:?}: {from} {op}");
                }
            }
        }
    }

    /// A comparison with NaN stays what it is, beside a list of the other values.
    #[test]
    fn nan_is_not_in_a_list_of_equal_values() {
        let field = arrow::datatypes::Field::new("n", DataType::Utf8, true);
        let schema = DFSchema::try_from(Schema::new(vec![field])).unwrap();
        let number = Expr::Cast(Cast::new(
            Box::new(Expr::Column("n".into())),
            DataType::Float64,
        ));
        let float = |value: f64| Expr::Literal(ScalarValue::Float64(Some(value)), None);
        let sides = [f64::NAN, 1.0, 0.0, 2.0].map(|v| number.clone().eq(float(v)));
        assert_eq!(
            equal_to_any(sides.to_vec(), false, &schema).unwrap(),
            [
                sides[0].clone(),
                number.clone().in_list(vec![float(1.0), float(2.0)], false),
                sides[2].clone(),
            ]
        );
        let value = "iff(y.id = 4, 'nan', y.id::varchar)::float";
        let any = |values: &[&str]| {
            let sides = values.iter().map(|v| format!("{value} = {v}"));
            format!("({})", sides.collect::<Vec<_>>().join(" or "))
        };
        for (condition, want) in [
            (any(&["'nan'::float", "1", "0", "2"]), vec![1, 2, 4]),
            (any(&["1", "2", "'nan'::float"]), vec![1, 2, 4]),
            (any(&["1", "0", "2"]), vec![1, 2]),
        ] {
            assert_eq!(ids(&joined(&condition)), Ok(want), "{condition}");
        }
    }

    /// A list of one conversion's `<>` has one copy, as one of its `=` has.
    #[tokio::test]
    async fn conditions_that_exclude_many_values_have_one_copy_below_a_join() {
        let excluded = |values: &[i32]| {
            let sides = values.iter().map(|n| format!("y.id::varchar::int <> {n}"));
            sides.collect::<Vec<_>>().join(" and ")
        };
        let others: Vec<i32> = (100..140).collect();
        let all = excluded(&[&[3, 6, 4], others.as_slice()].concat());
        let sql = format!("with {Y} {}", joined(&all));
        let plan = physical(&sql, true).await;
        assert_eq!(plan.matches(COPY).count(), 1, "{plan}");
        // Without the copy the `ON` reads the text of rows 3 and 6.
        assert_eq!(ids(&joined(&all)), Ok(vec![1, 2]));
        let null = format!("{all} and y.id::varchar::int <> null");
        assert_eq!(ids(&joined(&null)), Ok(vec![]));
    }

    /// Each `OR` is decided by the one before it, more of them than are simplified.
    #[test]
    fn a_chain_of_conditions_keeps_the_same_rows() {
        let count = 3 * PASSES;
        let (w, _) = wide(count, |_| String::new());
        let chain = |last: &str| {
            let sides = (1..count - 1).map(|n| format!("(c{} = '1' or c{n} = '7')", n - 1));
            let sides = sides.collect::<Vec<_>>().join(" and ");
            format!("{w} select id from w where c0 = '7' and {sides} and {last}")
        };
        let last = count - 1;
        assert_eq!(wide_ids(&chain(&format!("c{last}::int >= 7"))), [1, 2]);
        assert_eq!(
            wide_ids(&chain(&format!(
                "(c{} = '1' or c{last}::int > 7)",
                last - 1
            ))),
            [1]
        );
    }

    /// A condition above a total keeps its guards, those without a column too, and
    /// leaves the row that the total returns over no input alone (#330).
    #[test]
    fn conditions_above_a_total_keep_their_guards() {
        // One group: the text of row 3 is no number. No group: rows of one more are.
        let total = "(select max(k) k, max(n) n, count(*) c from y where n = 'zz')";
        let none = "(select max(k) k, max(n) n, count(*) c from y where k = 'none')";
        for (sql, want) in [
            (
                format!("select c from {total} where k = 'd' and n::int > 5"),
                vec![],
            ),
            (
                format!("select c from {total} where n::int > 5 and k = 'd'"),
                vec![],
            ),
            (
                format!("select c from {total} where (select max(q) from y) > 100 and n::int > 5"),
                vec![],
            ),
            (
                format!(
                    "select c from {total} where (select max(q) from y) = 5 and (k = 'x' or n::int > 5)"
                ),
                vec![2],
            ),
            (
                format!(
                    "select c from (select c, n::int m from {total} where k = 'd') where m > 5"
                ),
                vec![],
            ),
            (
                format!(
                    "select c from {none} where (select max(q) from y) = 5 and nvl(n::int, 1) = 1"
                ),
                vec![0],
            ),
            (
                format!(
                    "select c from {none} where (select max(q) from y) > 100 and nvl(n::int, 1) = 1"
                ),
                vec![],
            ),
            (
                format!(
                    "select t.c from {none} t join x on x.id = t.c + 1 where (select max(q) from y) > 100 and nvl(t.n::int, 1) = 1"
                ),
                vec![],
            ),
        ] {
            assert_eq!(ids(&sql), Ok(want), "{sql}");
        }
        for by in ["rollup(n)", "cube(n)", "grouping sets ((n), ())"] {
            let sets = format!("(select n, count(*) c from y group by {by})");
            for (condition, want) in [
                ("(select max(q) from y) > 100 and n::int > 5", vec![]),
                (
                    "(select max(q) from y) = 5 and c < 2 and n::int > 5",
                    vec![1],
                ),
                (
                    "(select max(q) from y) = 5 and (n is null or c = 1 and n::int = 1)",
                    vec![1, 6],
                ),
            ] {
                let sql = format!("select c from {sets} where {condition}");
                assert_eq!(ids(&sql), Ok(want), "{sql}");
            }
        }
    }
}
