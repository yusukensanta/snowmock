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
//! as the last step a filter is split so that each condition that can fail has
//! a filter of its own ([`SplitFilters`]). A
//! conversion is only ever evaluated on fewer rows than before, so none that ran
//! can fail, and table scans still prune with the same conditions. Only sums
//! and parts of dates may move ahead of one ([`Class::Edge`]).

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{AsArray, BooleanArray};
use arrow::datatypes::{DataType, Schema, TimeUnit};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode};
use datafusion::common::{DFSchema, JoinSide, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::execution_props::ExecutionProps;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::physical_planning_context::PhysicalPlanningContext;
use datafusion::logical_expr::utils::{conjunction, split_conjunction_owned};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, Filter, Join, JoinType, LogicalPlan, Operator, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, TryCast, Volatility,
};
use datafusion::optimizer::OptimizerConfig;
use datafusion::optimizer::optimizer::{ApplyOrder, OptimizerRule};
use datafusion::optimizer::push_down_filter::PushDownFilter;
use datafusion::optimizer::simplify_expressions::simplify_predicates;
use datafusion::physical_expr::expressions::{
    BinaryExpr, CaseExpr, CastExpr, Column, InListExpr, IsNotNullExpr, IsNullExpr, LikeExpr,
    Literal, NegativeExpr, NotExpr, TryCastExpr, case, lit,
};
use datafusion::physical_expr::utils::split_conjunction;
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr, create_physical_expr};
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_optimizer::optimizer::PhysicalOptimizer;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::filter::{FilterExec, FilterExecBuilder};
use datafusion::physical_plan::projection::ProjectionExec;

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
    let at = rules.iter().position(|r| r.name() == "ProjectionPushdown");
    rules.insert(at.unwrap_or(rules.len()), Arc::new(PinProjections));
    rules.push(Arc::new(SplitFilters));
    rules
}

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
        let LogicalPlan::Filter(filter) = plan else {
            return self.0.rewrite(plan, config);
        };
        // The filters below come first, as the engine has it.
        let mut conditions = split_conjunction_owned(filter.predicate.clone());
        let mut input = Arc::clone(&filter.input);
        while let LogicalPlan::Filter(below) = input.as_ref() {
            conditions.splice(0..0, split_conjunction_owned(below.predicate.clone()));
            input = Arc::clone(&below.input);
        }
        let mut once = Vec::new();
        for condition in conditions {
            if condition.is_volatile() || !once.contains(&condition) {
                once.push(condition);
            }
        }
        // The engine leaves the order alone when there is nothing to simplify.
        let mut pushed = in_order(&simplify_predicates(once.clone())?, &once);
        // With filters below joined to it, this one must not be passed on as it was,
        // or the engine joins them in its own order.
        let merged = !Arc::ptr_eq(&input, &filter.input);
        let mut held = Vec::new();
        if let LogicalPlan::Join(join) = input.as_ref() {
            for condition in std::mem::take(&mut pushed) {
                let side = side_of(&condition, join);
                let class = side.and_then(|_| class_of(&condition, input.schema()));
                if class.is_none_or(|(class, _)| class < Class::Number) {
                    pushed.push(condition);
                    continue;
                }
                // A join can return each row many times, so drop below it what
                // the condition is sure to drop above it.
                if side.is_some_and(|side| keeps_rows(join.join_type, side)) {
                    pushed.extend(early(&condition, input.schema())?);
                }
                held.push(condition);
            }
        }
        let mut plan = match conjunction(pushed) {
            Some(pushed) if !merged && held.is_empty() && pushed == filter.predicate => {
                self.0.rewrite(LogicalPlan::Filter(filter), config)?
            }
            Some(pushed) => {
                let filter = LogicalPlan::Filter(Filter::try_new(pushed, input)?);
                let mut plan = self.0.rewrite(filter, config)?;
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
        Ok(plan)
    }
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

/// `condition` in a form that can't fail, to evaluate early: a comparison whose
/// conversion fails is taken as true. `None` if nothing useful is left.
fn early(condition: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    if let Expr::BinaryExpr(b) = condition
        && matches!(b.op, Operator::And | Operator::Or)
    {
        let (left, right) = (early(&b.left, schema)?, early(&b.right, schema)?);
        return Ok(match (left, right) {
            (Some(left), Some(right)) if b.op == Operator::And => Some(left.and(right)),
            (Some(left), Some(right)) => Some(left.or(right)),
            (left, right) if b.op == Operator::And => left.or(right),
            _ => None,
        });
    }
    let never_fails = |e: &Expr, limit| class_of(e, schema).is_some_and(|(class, _)| class < limit);
    if never_fails(condition, Class::Number) {
        return Ok(Some(condition.clone()));
    }
    if !null_if_any_is(condition) {
        return Ok(None);
    }
    let tried = condition.clone().transform_up(|e| {
        Ok(match e {
            Expr::Cast(Cast { expr, field }) => {
                Transformed::yes(Expr::TryCast(TryCast::new_from_field(expr, field)))
            }
            e => Transformed::no(e),
        })
    })?;
    Ok(never_fails(&tried.data, Class::Edge).then(|| Early::call(tried.data)))
}

/// Whether `expr` is NULL if a conversion in it is, so that a `TRY_CAST` that
/// fails can't make it false.
fn null_if_any_is(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_) | Expr::Literal(..) => true,
        Expr::Cast(Cast { expr, .. })
        | Expr::TryCast(TryCast { expr, .. })
        | Expr::Not(expr)
        | Expr::Negative(expr) => null_if_any_is(expr),
        Expr::BinaryExpr(b) => {
            use Operator::{Eq, Gt, GtEq, Lt, LtEq, Minus, Multiply, NotEq, Plus};
            matches!(
                b.op,
                Eq | NotEq | Lt | LtEq | Gt | GtEq | Plus | Minus | Multiply
            ) && null_if_any_is(&b.left)
                && null_if_any_is(&b.right)
        }
        Expr::ScalarFunction(f) if matches!(f.func.name(), "snowmock_neg" | "snowmock_plus") => {
            f.args.iter().all(null_if_any_is)
        }
        Expr::InList(i) => {
            null_if_any_is(&i.expr) && i.list.iter().all(|e| matches!(e, Expr::Literal(..)))
        }
        _ => false,
    }
}

const EARLY: &str = "snowmock_early";

/// Its argument, or true for NULL: an early condition ([`early`]).
#[derive(Debug, PartialEq, Eq, Hash)]
struct Early {
    signature: Signature,
}

impl Early {
    fn call(condition: Expr) -> Expr {
        let udf = ScalarUDF::from(Self {
            signature: Signature::exact(vec![DataType::Boolean], Volatility::Immutable),
        });
        Expr::ScalarFunction(ScalarFunction::new_udf(Arc::new(udf), vec![condition]))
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

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        match args.args.first() {
            Some(ColumnarValue::Array(values)) => {
                let values = values.as_boolean().iter().map(|v| Some(v.unwrap_or(true)));
                Ok(ColumnarValue::Array(Arc::new(
                    values.collect::<BooleanArray>(),
                )))
            }
            Some(ColumnarValue::Scalar(ScalarValue::Boolean(value))) => Ok(ColumnarValue::Scalar(
                ScalarValue::from(value.unwrap_or(true)),
            )),
            _ => internal_err!("{EARLY} takes one condition"),
        }
    }
}

/// `filter` as a table scan can prune with it. The condition itself is still
/// evaluated above the join, and drops the rows for which an early one is NULL.
pub(crate) fn prunable(filter: &Expr) -> Result<Expr> {
    let filter = filter.clone().transform_down(|e| {
        Ok(match e {
            Expr::ScalarFunction(mut f) if f.func.name() == EARLY && f.args.len() == 1 => {
                Transformed::yes(f.args.remove(0))
            }
            e => Transformed::no(e),
        })
    })?;
    Ok(filter.data)
}

/// `simplified` in the order the conditions had in `written`. One the simplifier
/// rewrote takes the place of the last it can come from: one that is gone and
/// reads the same columns, or more.
fn in_order(simplified: &[Expr], written: &[Expr]) -> Vec<Expr> {
    let place = |condition: &Expr| {
        let columns = condition.column_refs();
        let source = |w: &Expr| !simplified.contains(w) && columns.is_subset(&w.column_refs());
        let same = written.iter().position(|w| w == condition);
        same.or_else(|| written.iter().rposition(source))
            .unwrap_or(written.len())
    };
    let mut places: Vec<_> = simplified.iter().map(|c| (place(c), c.clone())).collect();
    places.sort_by_key(|(place, _)| *place);
    places.into_iter().map(|(_, condition)| condition).collect()
}

/// The class of a condition before it is planned. Conditions the engine has no
/// physical form for yet, such as those with a subquery, have none.
fn class_of(condition: &Expr, schema: &DFSchema) -> Option<(Class, bool)> {
    let planned = create_physical_expr(
        condition,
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

/// `filter` with a condition that can't fail first, if [`ordered`] will put one
/// ahead of the first condition.
fn guard_first(filter: Filter) -> Result<Transformed<LogicalPlan>> {
    let schema = filter.input.schema();
    let mut conditions = split_conjunction_owned(filter.predicate.clone());
    let classes: Vec<_> = conditions
        .iter()
        .map(|c| class_of(c, schema).unwrap_or((Class::Date, false)))
        .collect();
    let first = classes.first().map_or(Class::Plain, |(class, _)| *class);
    if first < Class::Number {
        return Ok(Transformed::no(LogicalPlan::Filter(filter)));
    }
    let date = classes.iter().position(|(class, _)| *class == Class::Date);
    let moved = classes.iter().any(|(_, moved)| *moved);
    let guards = classes
        .iter()
        .enumerate()
        .filter(|(at, (class, _))| match class {
            Class::Plain | Class::Edge if moved => true,
            Class::Plain | Class::Text | Class::Edge => date.is_none_or(|date| *at < date),
            Class::Number | Class::Date => false,
        });
    let Some((at, _)) = guards.min_by_key(|(_, (class, _))| *class) else {
        return Ok(Transformed::no(LogicalPlan::Filter(filter)));
    };
    let guard = conditions.remove(at);
    conditions.insert(0, guard);
    let predicate = conjunction(conditions).unwrap_or(filter.predicate);
    let filter = Filter::try_new(predicate, filter.input)?;
    Ok(Transformed::yes(LogicalPlan::Filter(filter)))
}

/// Functions that have a result for all arguments and that Snowflake evaluates
/// where they are written.
const PLAIN: [&str; 19] = [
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
    "snowmock_timestamp_scale",
];

/// Text functions that have a result for all arguments. Snowflake evaluates
/// them, and `LIKE`, after a conversion to a date in the same filter.
const TEXT: [&str; 18] = [
    "snowmock_zulu",
    "character_length",
    "upper",
    "lower",
    "btrim",
    "ltrim",
    "rtrim",
    "reverse",
    "concat",
    "snowmock_concat",
    "starts_with",
    "ends_with",
    "contains",
    "strpos",
    "substr",
    "left",
    "right",
    "replace",
];

/// What evaluating an expression on a row can do, from the least to the most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    /// It has a result for every row.
    Plain,
    /// So does this, but Snowflake evaluates it late.
    Text,
    /// It fails only at the end of a type's range: sums, division by a constant
    /// and parts of dates.
    Edge,
    /// It can fail, on a row that all other conditions of the filter keep:
    /// conversions to numbers and booleans, and division.
    Number,
    /// It can fail, on a row that the conditions written before it keep:
    /// conversions to dates and times, and what isn't known here.
    Date,
}

impl Class {
    fn can_fail(self) -> bool {
        self >= Class::Edge
    }
}

/// The class of `expr`, and whether it calls a function or matches a pattern,
/// before which the engine moves other conditions.
fn classify(expr: &Arc<dyn PhysicalExpr>, schema: &Schema) -> (Class, bool) {
    let inputs = expr.children().into_iter().map(|e| classify(e, schema));
    let (inputs, mut moved) = inputs.fold((Class::Plain, false), |a, b| (a.0.max(b.0), a.1 | b.1));
    let own = if let Some(cast) = expr.downcast_ref::<CastExpr>() {
        match cast.expr().data_type(schema) {
            Ok(from) => cast_class(&from, cast.cast_type()),
            Err(_) => Class::Date,
        }
    } else if let Some(call) = expr.downcast_ref::<ScalarFunctionExpr>() {
        // `ReadZulu` adds this one after the conditions are in place.
        moved |= !matches!(call.name(), "snowmock_zulu" | EARLY);
        call_class(call, schema)
    } else if let Some(binary) = expr.downcast_ref::<BinaryExpr>() {
        use Operator::{Divide, LikeMatch, Minus, Modulo, Multiply, Plus};
        match binary.op() {
            Divide | Modulo => Class::Number,
            Plus | Minus | Multiply => match binary.data_type(schema) {
                Ok(ty) if ty.is_floating() => Class::Plain,
                _ => Class::Date,
            },
            LikeMatch => {
                moved = true;
                Class::Text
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
    } else if expr.is::<Column>()
        || expr.is::<Literal>()
        || expr.is::<TryCastExpr>()
        || expr.is::<NotExpr>()
        || expr.is::<NegativeExpr>()
        || expr.is::<IsNullExpr>()
        || expr.is::<IsNotNullExpr>()
        || expr.is::<InListExpr>()
        || expr.is::<CaseExpr>()
    {
        Class::Plain
    } else {
        moved = true;
        Class::Date
    };
    (own.max(inputs), moved)
}

fn call_class(call: &ScalarFunctionExpr, schema: &Schema) -> Class {
    let name = call.name();
    let numeric = |e: &Arc<dyn PhysicalExpr>| e.data_type(schema).is_ok_and(|t| t.is_numeric());
    match name {
        "snowmock_divide" | "snowmock_modulo"
            if call.args().iter().all(numeric) && call.args().get(1).is_some_and(nonzero) =>
        {
            Class::Edge
        }
        "snowmock_divide"
        | "snowmock_modulo"
        | "snowmock_cast_varchar"
        | "snowmock_cast_binary" => Class::Number,
        // With digits to spare the result fits.
        "snowmock_add" | "snowmock_subtract" | "snowmock_multiply"
            if matches!(call.return_type(), DataType::Decimal128(p, _) if *p < 38)
                && !call
                    .args()
                    .iter()
                    .any(|a| a.data_type(schema).map_or(true, |t| t.is_string())) =>
        {
            Class::Plain
        }
        "snowmock_trunc_part" | "date_part" => Class::Edge,
        _ if FUNCTIONS.iter().any(|f| f.0 == name) => Class::Edge,
        "snowmock_neg" | "snowmock_plus" if call.args().iter().all(numeric) => Class::Plain,
        "snowmock_add" | "snowmock_subtract" if call.args().iter().all(numeric) => Class::Edge,
        _ if PLAIN.contains(&name) => Class::Plain,
        _ if TEXT.contains(&name) => Class::Text,
        _ => Class::Date,
    }
}

/// Whether `expr` is a constant other than zero.
fn nonzero(expr: &Arc<dyn PhysicalExpr>) -> bool {
    expr.downcast_ref::<Literal>().is_some_and(|l| {
        let value = l.value();
        !value.is_null()
            && ScalarValue::new_zero(&value.data_type()).is_ok_and(|zero| *value != zero)
    })
}

fn cast_class(from: &DataType, to: &DataType) -> Class {
    if cast_never_fails(from, to) {
        Class::Plain
    } else if to.is_temporal() && !from.is_temporal() {
        Class::Date
    } else {
        Class::Number
    }
}

/// Whether a cast takes dates to nanoseconds, which end in 2262.
fn narrows_dates(from: &DataType, to: &DataType) -> bool {
    matches!(to, DataType::Timestamp(TimeUnit::Nanosecond, _))
        && !matches!(
            from,
            DataType::Timestamp(TimeUnit::Nanosecond, _) | DataType::Time64(_)
        )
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
        || (from.is_temporal() && to.is_temporal() && !narrows_dates(from, to))
        || (from.is_numeric() && to.is_floating())
        || (to.is_string() && !from.is_nested() && !from.is_binary())
        || CastExpr::check_bigger_cast(to, from)
        || matches!((digits(from), to), (Some((lead, scale)), DataType::Decimal128(p, s))
            if i16::from(*p) - i16::from(*s) >= lead + i16::from(scale > i16::from(*s)))
}

/// Pins a projection that can fail above its input.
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
        plan.transform_up(|plan| {
            let Some(projection) = plan.downcast_ref::<ProjectionExec>() else {
                return Ok(Transformed::no(plan));
            };
            let input = projection.input();
            let schema = input.schema();
            if input.children().is_empty()
                || !projection
                    .expr()
                    .iter()
                    .any(|e| classify(&e.expr, &schema).0.can_fail())
            {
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

/// Gives each condition that can fail a filter of its own, above one with the
/// conditions before it.
#[derive(Debug)]
struct SplitFilters;

impl PhysicalOptimizerRule for SplitFilters {
    fn name(&self) -> &'static str {
        "snowmock_split_filters"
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
                .map(|c| guard_branches(Arc::clone(c), &schema))
                .collect::<Result<Vec<_>>>()?;
            let conditions = ordered(conditions, &schema);
            let mut steps: Vec<Arc<dyn PhysicalExpr>> = Vec::new();
            for (condition, class) in conditions {
                match steps.last_mut() {
                    Some(step) if !class.can_fail() => *step = and(Arc::clone(step), condition),
                    _ => steps.push(condition),
                }
            }
            let Some(last) = steps.pop() else {
                return Ok(Transformed::no(plan));
            };
            if steps.is_empty() && last.eq(filter.predicate()) {
                return Ok(Transformed::no(plan));
            }
            let mut input = Arc::clone(filter.input());
            for step in steps {
                input = Arc::new(FilterExecBuilder::new(step, input).build()?);
            }
            let split = FilterExecBuilder::from(filter)
                .with_input(input)
                .with_predicate(last)
                .build()?;
            Ok(Transformed::yes(Arc::new(split)))
        })
        .data()
    }
}

/// The conditions of a filter, in the order Snowflake evaluates them.
fn ordered(
    conditions: Vec<Arc<dyn PhysicalExpr>>,
    schema: &Schema,
) -> Vec<(Arc<dyn PhysicalExpr>, Class)> {
    let mut moved = false;
    let mut conditions: Vec<_> = conditions
        .into_iter()
        .map(|condition| {
            let (class, by_engine) = classify(&condition, schema);
            moved |= by_engine;
            (condition, class)
        })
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
    conditions
}

/// Moves each condition of class `Number` after those behind it of a lower class.
fn numbers_last(conditions: &mut [(Arc<dyn PhysicalExpr>, Class)]) {
    for part in conditions.split_mut(|(_, class)| *class == Class::Date) {
        part.sort_by_key(|(_, class)| *class);
    }
}

/// `condition` with each side of an `OR`, and of an `AND` inside one, evaluated only
/// on the rows that the sides before it leave undecided. The engine's `CASE` does
/// that. A filter treats NULL as false, and so does this.
fn guard_branches(
    condition: Arc<dyn PhysicalExpr>,
    schema: &Schema,
) -> Result<Arc<dyn PhysicalExpr>> {
    let Some(binary) = condition.downcast_ref::<BinaryExpr>() else {
        return Ok(condition);
    };
    let op = *binary.op();
    if !matches!(op, Operator::Or | Operator::And) || !classify(&condition, schema).0.can_fail() {
        return Ok(condition);
    }
    let mut sides = Vec::new();
    for side in sides_of(&condition, op) {
        let side = guard_branches(side, schema)?;
        let class = classify(&side, schema).0;
        sides.push((side, class));
    }
    numbers_last(&mut sides);
    let mut sides = sides.into_iter().rev();
    let Some((mut guarded, _)) = sides.next() else {
        return Ok(condition);
    };
    for (side, _) in sides {
        let decided = lit(ScalarValue::from(op == Operator::Or));
        let (then, otherwise) = if op == Operator::Or {
            (decided, guarded)
        } else {
            (guarded, decided)
        };
        guarded = case(None, vec![(side, then)], Some(otherwise))?;
    }
    Ok(guarded)
}

/// The sides of nested `op`s, in order.
fn sides_of(expr: &Arc<dyn PhysicalExpr>, op: Operator) -> Vec<Arc<dyn PhysicalExpr>> {
    match expr.downcast_ref::<BinaryExpr>() {
        Some(binary) if *binary.op() == op => {
            let mut sides = sides_of(binary.left(), op);
            sides.extend(sides_of(binary.right(), op));
            sides
        }
        _ => vec![Arc::clone(expr)],
    }
}

fn and(left: Arc<dyn PhysicalExpr>, right: Arc<dyn PhysicalExpr>) -> Arc<dyn PhysicalExpr> {
    Arc::new(BinaryExpr::new(left, Operator::And, right))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use datafusion::execution::session_state::SessionStateBuilder;
    use datafusion::physical_optimizer::optimizer::PhysicalOptimizer;
    use datafusion::physical_plan::displayable;
    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::Engine;

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    /// Most rows are good, so that the engine's own short circuit doesn't apply.
    const Y: &str = "y as (select * from (values \
        (1, 'd', '2024-05-17', '5', 2, 1), (2, 'd', '2024-04-01', '7', 5, 2), \
        (3, 'x', 'abc', 'zz', 0, 1), (4, 'd', '2024-06-01', '5', 2, 3), \
        (5, 'd', '2024-05-17', '1', 1, 1), (6, null, 'abc', 'zz', 0, 2)) y(id, k, s, n, q, r)), \
        x as (select * from (values (1, 'd', '2024-05-17'), (3, 'd', '2024-06-01'), \
        (2, 'e', '2024-04-01')) x(id, k, d))";

    /// The first column of the rows of `query`, sorted, or the error's code.
    fn ids(query: &str) -> Result<Vec<i128>, String> {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = match query.strip_prefix("with ") {
            Some(rest) => format!("with {Y}, {rest}"),
            None => format!("with {Y} {query}"),
        };
        let rows = engine.query(&sql, vec![], T0);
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

    /// Recorded on Snowflake 2026-12-23 (#318): all of these run.
    #[test]
    #[allow(clippy::too_many_lines)] // a list of statements
    fn a_condition_that_can_fail_reads_only_the_rows_kept_before_it() {
        let cases: [(&str, &[i128]); 47] = [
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
        for (sql, want) in cases {
            assert_eq!(ids(sql).as_deref(), Ok(want), "{sql}");
        }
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

    /// The physical plan of `sql`, by this module's rules or by the engine's.
    async fn physical(sql: &str, ours: bool) -> String {
        let ctx = crate::tests::empty_context();
        let (state, plan) = crate::plan(&ctx, sql, "UTC", &[])
            .await
            .unwrap()
            .into_parts();
        let mut state = SessionStateBuilder::new_from_existing(state);
        if !ours {
            state = state
                .with_optimizer_rules(crate::correlated::optimizer_rules())
                .with_physical_optimizer_rules(PhysicalOptimizer::new().rules);
        }
        let plan = state.build().create_physical_plan(&plan).await.unwrap();
        displayable(plan.as_ref()).indent(false).to_string()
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

    /// The engine's timestamps end in 2262, and rounding can add a digit.
    #[test]
    fn casts_that_can_fail_are_guarded() {
        let t = "t as (select column1 id, column2 k, column3 d, column4 n from (values \
            (1, 'd', date '2024-05-17', 1.25::decimal(4,2)), \
            (2, 'x', date '9999-12-31', 99.99::decimal(4,2)), \
            (3, 'd', date '2024-04-01', 2.50::decimal(4,2))))";
        for (guarded, want) in [
            ("d::timestamp >= '2024-05-01'", 1),
            ("n::decimal(2,0) >= 3", 3),
        ] {
            let sql = format!("with {t} select id from t where k = 'd' and {guarded}");
            assert_eq!(ids(&sql), Ok(vec![want]), "{sql}");
        }
    }

    /// One that can fail has its own filter, above the one it relies on.
    #[tokio::test]
    async fn a_condition_that_can_fail_has_its_own_filter() {
        let y = "(values (1, 'd', '2024-05-17'), (2, 'x', 'abc')) y(id, k, s)";
        let sql = format!(
            "select id from (select id, s::date dd from {y} where k = 'd') c where dd >= '2024-05-01'"
        );
        let plan = physical(&sql, true).await;
        let filters: Vec<&str> = plan.lines().filter(|l| l.contains("FilterExec")).collect();
        assert_eq!(filters.len(), 2, "{plan}");
        assert!(
            filters[0].contains("CAST") && !filters[0].contains("= d"),
            "{plan}"
        );
        assert!(
            filters[1].contains("= d") && !filters[1].contains("CAST"),
            "{plan}"
        );
    }
}
