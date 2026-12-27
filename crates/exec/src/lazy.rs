//! Nested conditionals, planned in proportion to their length (#367).
//!
//! The engine writes some arguments twice. `COALESCE(a, b)` becomes `CASE WHEN a IS
//! NOT NULL THEN a ELSE b END`, and `a BETWEEN b AND c` becomes `a >= b AND a <= c`,
//! so an `a` with such a call in it doubles at each level. To tell whether a `CASE`
//! can be NULL, the engine also reads each condition two or three times, and the
//! `CASE`s in it as often again. Nested `COALESCE`s took four times as long for each
//! level.
//!
//! Those forms are what the engine prunes partitions and moves filters with, so an
//! argument keeps them until conditionals are nested [`LEVELS`] deep in it. From then on:
//!
//! - `COALESCE` and `NVL` stay calls ([`functions`]), and `BETWEEN` becomes one
//!   ([`KeepBetween`]), with each argument once;
//! - the condition `c` of a `CASE` or `NVL2` becomes `c IS NOT DISTINCT FROM true`, which
//!   the engine doesn't look into ([`hide_conditions`]).
//!
//! The engine evaluates all arguments of a call for every row, but `1 / b` in
//! `COALESCE(a, 1 / b)` must not fail where `a` has a value. So once the plan is
//! optimized, [`bind`] replaces such a call with one of the columns that it reads. That
//! holds the planned arguments and evaluates each only for the rows that need it
//! ([`Lazy`]).

use crate::wide::Bytes as _;
use crate::typing::TypeOf as _;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, RecordBatch, RecordBatchOptions, UInt32Array,
    new_null_array,
};
use arrow::compute::{interleave, take};
use arrow::datatypes::{DataType, Field, FieldRef, Schema, SchemaRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion, TreeNodeVisitor};
use datafusion::common::{Column, DFSchema, ScalarValue, exec_datafusion_err, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::context::ExecutionProps;
use datafusion::logical_expr::expr::{Case, ScalarFunction};
use datafusion::logical_expr::physical_planning_context::PhysicalPlanningContext;
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility, binary_expr,
};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};
use datafusion::physical_expr::expressions::Column as PhysicalColumn;
use datafusion::physical_expr::utils::collect_columns;
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr, create_physical_expr};
use datafusion::physical_expr_common::datum::apply_cmp;
use snowmock_core::SfError;

use crate::guard::EARLY;
use crate::in_order::only;
use crate::{chains, decode, inside, ltz};

/// How deep conditionals must be nested in an argument for it not to be repeated. With
/// two, a call over one conditional, such as `COALESCE(COALESCE(a, b), c)`, is planned
/// as the engine does it, and no part of a statement is repeated more than a few times.
const LEVELS: usize = 2;

/// `x BETWEEN low AND high`, with `x` written once.
pub(crate) const BETWEEN: &str = "snowmock_between";

/// How the names of the columns start that the engine's `CommonSubexprEliminate` adds.
const FACTORED: &str = "__common_expr";

/// How the names of the columns start that take the place of a [`decode::Subject`].
const SUBJECT: &str = "__snowmock_subject_";

/// Whether conditionals are nested [`LEVELS`] deep in `expr`.
fn is_nested(expr: &Expr) -> bool {
    let mut depth = Depth {
        open: 0,
        found: false,
    };
    // The visitor never fails.
    let _ = expr.visit(&mut depth);
    depth.found
}

/// Whether the engine's two copies of the operand `expr` cost too much, or can have two
/// values, as those of a `RANDOM()`. On Snowflake a range in the select list has one, and
/// one that is a condition of a `WHERE` has two (recorded 2026-12-26).
fn is_repeated_badly(expr: &Expr) -> bool {
    is_nested(expr) || expr.is_volatile()
}

/// Whether `operand`, of a call that was kept, must still not be repeated. If the engine
/// has moved the nested part of it to a column of its own, it is short, but with the
/// engine's form of the call a filter would no longer be the same as the copy of it that
/// was pushed into a scan, which would get a second one.
fn stays_once(operand: &Expr) -> bool {
    let factored = |e: &Expr| matches!(e, Expr::Column(c) if c.name.starts_with(FACTORED));
    // The closure never fails.
    is_repeated_badly(operand) || operand.exists(|e| Ok(factored(e))).unwrap_or(true)
}

/// Counts the conditionals around the node that it visits.
struct Depth {
    open: usize,
    found: bool,
}

impl TreeNodeVisitor<'_> for Depth {
    type Node = Expr;

    fn f_down(&mut self, expr: &Expr) -> Result<TreeNodeRecursion> {
        self.open += usize::from(is_conditional(expr));
        self.found |= self.open == LEVELS;
        Ok(if self.found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    }

    fn f_up(&mut self, expr: &Expr) -> Result<TreeNodeRecursion> {
        self.open -= usize::from(is_conditional(expr));
        Ok(TreeNodeRecursion::Continue)
    }
}

fn is_conditional(expr: &Expr) -> bool {
    match expr {
        Expr::Case(_) | Expr::Between(_) => true,
        Expr::ScalarFunction(f) => {
            matches!(f.func.name(), "coalesce" | "nvl" | "nvl2" | BETWEEN)
        }
        _ => false,
    }
}

/// `COALESCE`, `NVL` and `NVL2`, to register in place of the engine's.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    use datafusion::functions::core::{coalesce, nvl, nvl2};
    [coalesce(), nvl(), nvl2()]
        .into_iter()
        .map(|engine| ScalarUDF::from(Conditional { engine }))
        .collect()
}

/// The engine's `COALESCE`, `NVL` or `NVL2`, which repeats no nested argument.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Conditional {
    engine: Arc<ScalarUDF>,
}

impl ScalarUDFImpl for Conditional {
    fn name(&self) -> &str {
        self.engine.name()
    }

    fn aliases(&self) -> &[String] {
        self.engine.aliases()
    }

    fn signature(&self) -> &Signature {
        self.engine.signature()
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        self.engine.return_type(arg_types)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        self.engine.return_field_from_args(args)
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        // The engine takes bytes beside a NULL for text.
        if self.name() != "nvl2"
            && let Some(bytes) = arg_types.iter().find(|t| t.is_bytes())
            && arg_types.iter().all(|t| t == bytes || t.is_null())
        {
            return Ok(vec![bytes.clone(); arg_types.len()]);
        }
        self.engine.coerce_types(arg_types)
    }

    fn short_circuits(&self) -> bool {
        self.engine.short_circuits()
    }

    fn conditional_arguments<'a>(
        &self,
        args: &'a [Expr],
    ) -> Option<(Vec<&'a Expr>, Vec<&'a Expr>)> {
        self.engine.conditional_arguments(args)
    }

    fn simplify(&self, mut args: Vec<Expr>, info: &SimplifyContext) -> Result<ExprSimplifyResult> {
        if self.name() == "nvl2" {
            if let [test, _, _] = args.as_slice()
                && never_null(test, info)?
            {
                return Ok(ExprSimplifyResult::Simplified(args.remove(1)));
            }
            if let [test, _, _] = args.as_slice()
                && is_nested(test)
            {
                let (value, otherwise) = (args.remove(1), args.remove(1));
                let when = hidden(args.remove(0).is_not_null());
                let case = Case::new(
                    None,
                    vec![(Box::new(when), Box::new(value))],
                    Some(Box::new(otherwise)),
                );
                return Ok(ExprSimplifyResult::Simplified(Expr::Case(case)));
            }
            return self.engine.simplify(args, info);
        }
        // What the engine finds out from its `CASE`, but one level at a time, and it stops
        // after a few: a NULL is no result, and nothing counts after an argument that
        // is never NULL.
        let given = args.len();
        let last = args.pop();
        args.retain(|arg| !arg.as_literal().is_some_and(ScalarValue::is_null));
        args.extend(last);
        for at in 0..args.len().saturating_sub(1) {
            if never_null(&args[at], info)? {
                args.truncate(at + 1);
                break;
            }
        }
        if args.len() == 1 {
            return Ok(ExprSimplifyResult::Simplified(args.remove(0)));
        }
        let repeated = args.len().saturating_sub(1);
        if !args[..repeated].iter().any(stays_once) {
            return self.engine.simplify(args, info);
        }
        if args.len() < given {
            let engine = datafusion::functions::core::coalesce();
            let call = ScalarUDF::from(Self { engine }).call(args);
            return Ok(ExprSimplifyResult::Simplified(call));
        }
        Ok(ExprSimplifyResult::Original(args))
    }

    /// Only for constants, and where [`bind`] doesn't run.
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        self.engine.invoke_with_args(args)
    }
}

/// `condition` in a form that is never NULL, so the engine doesn't look into it to tell
/// whether a `CASE` can be NULL. Not a function: the engine's filter pushdown moves other
/// conditions before one that calls a function, which they may rely on.
pub(crate) fn hidden(condition: Expr) -> Expr {
    let is_true = Expr::Literal(ScalarValue::from(true), None);
    binary_expr(condition, Operator::IsNotDistinctFrom, is_true)
}

/// The condition of a `CASE` as it was before it was [`hidden`].
pub(crate) fn shown(condition: &Expr) -> &Expr {
    match condition {
        Expr::BinaryExpr(b)
            if b.op == Operator::IsNotDistinctFrom
                && b.right.as_literal() == Some(&ScalarValue::from(true)) =>
        {
            &b.left
        }
        condition => condition,
    }
}

/// Whether `arg` is never NULL, also where only a [`hidden`] condition tells and constants
/// have left less than [`LEVELS`] of it.
fn never_null(arg: &Expr, info: &SimplifyContext) -> Result<bool> {
    if !info.nullable(arg)? {
        return Ok(true);
    }
    // Only to ask: a filter must stay the same as the copy of it in a scan.
    let short = arg.clone().transform_up(|e| {
        let Expr::Case(mut case) = e else {
            return Ok(Transformed::no(e));
        };
        let mut any = false;
        for (when, _) in &mut case.when_then_expr {
            let condition = shown(when);
            if !std::ptr::eq(condition, when.as_ref()) && !is_nested(condition) {
                **when = condition.clone();
                any = true;
            }
        }
        Ok(Transformed::new_transformed(Expr::Case(case), any))
    })?;
    Ok(short.transformed && !info.nullable(&short.data)?)
}

/// `case` with its nested conditions hidden, unless that would change whether it can be
/// NULL, as where a condition excludes that.
pub(crate) fn hide_conditions(case: Case, schema: &DFSchema) -> Result<Case> {
    let hides = |when: &Expr| -> Result<bool> {
        // This, `DECODE`'s condition, is never NULL, which the engine sees at once.
        let distinct = matches!(when, Expr::BinaryExpr(b)
            if matches!(b.op, Operator::IsNotDistinctFrom | Operator::IsDistinctFrom));
        Ok(!distinct && is_nested(when) && when.type_of(schema)? == DataType::Boolean)
    };
    if case.expr.is_some() {
        return Ok(case);
    }
    let mut with = case.clone();
    let mut any = false;
    for (when, _) in &mut with.when_then_expr {
        if hides(when)? {
            **when = hidden(std::mem::take(when.as_mut()));
            any = true;
        }
    }
    if !any {
        return Ok(case);
    }
    // The conditions count only if the `ELSE` is never NULL and a `THEN` can be. To ask
    // the engine always would look into them once more for each level.
    let otherwise = case.else_expr.as_ref();
    if otherwise.map_or(Ok(true), |e| e.nullable(schema))? {
        return Ok(with);
    }
    let (with, case) = (Expr::Case(with), Expr::Case(case));
    let same = with.nullable(schema)? == case.nullable(schema)?;
    let Expr::Case(case) = (if same { with } else { case }) else {
        return internal_err!("not a CASE");
    };
    Ok(case)
}

/// Makes a `BETWEEN` over a nested or a random operand a call, before the engine writes the operand
/// twice.
#[derive(Debug)]
pub(crate) struct KeepBetween;

impl OptimizerRule for KeepBetween {
    fn name(&self) -> &'static str {
        "snowmock_keep_between"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::BottomUp)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        // Most plans have none, and looking takes less of the stack than rewriting does.
        let mut any = false;
        plan.apply_expressions(|e| {
            any |= e.exists(|e| Ok(matches!(e, Expr::Between(b) if is_repeated_badly(&b.expr))))?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        if !any {
            return Ok(Transformed::no(plan));
        }
        let condition = matches!(plan, LogicalPlan::Filter(_) | LogicalPlan::Join(_));
        ltz::map_named(plan, |e| if condition { inside(e) } else { kept(e) })
    }
}

/// `condition` of a `WHERE` or `ON` with only the ranges inside its sides as calls. The
/// two halves of a range that is a side are conditions of their own, of which
/// [`crate::guard`] puts one that can fail last. They repeat the operand only once.
fn inside(condition: Expr) -> Result<Transformed<Expr>> {
    // Not a recursion of its own: a condition can have hundreds of sides, one inside the
    // other, and each would take more of the stack than in the engine's.
    condition.transform_down(|e| {
        let mut side = match e {
            Expr::BinaryExpr(ref b) if matches!(b.op, Operator::And | Operator::Or) => {
                return Ok(Transformed::no(e));
            }
            Expr::Not(_) => return Ok(Transformed::no(e)),
            Expr::Between(_) => e.map_children(kept)?,
            _ => kept(e)?,
        };
        side.tnr = TreeNodeRecursion::Jump;
        Ok(side)
    })
}

/// `expr` with each range over a nested operand as a call.
fn kept(expr: Expr) -> Result<Transformed<Expr>> {
    expr.transform_up(|e| match e {
        Expr::Between(b) if stays_once(&b.expr) => {
            let call = ScalarUDF::from(Between {
                signature: Signature::any(3, Volatility::Immutable),
            })
            .call(vec![*b.expr, *b.low, *b.high]);
            Ok(Transformed::yes(if b.negated {
                Expr::Not(Box::new(call))
            } else {
                call
            }))
        }
        e => Ok(Transformed::no(e)),
    })
}

/// `predicate` with the calls of [`BETWEEN`] as ranges, for the engine's filter pushdown:
/// it moves other conditions before one with a call. `None` if it has none. [`calls`]
/// must follow before the engine's next rule.
pub(crate) fn ranges(predicate: &Expr) -> Result<Option<Expr>> {
    let is_call = |e: &Expr| matches!(e, Expr::ScalarFunction(f) if f.func.name() == BETWEEN);
    if !predicate.exists(|e| Ok(is_call(e)))? {
        return Ok(None);
    }
    let ranges = predicate.clone().transform_up(|e| match e {
        Expr::ScalarFunction(f) if f.func.name() == BETWEEN => {
            let Ok([value, low, high]) = <[Expr; 3]>::try_from(f.args) else {
                return internal_err!("{BETWEEN} takes three arguments");
            };
            Ok(Transformed::yes(value.between(low, high)))
        }
        e => Ok(Transformed::no(e)),
    })?;
    Ok(Some(ranges.data))
}

/// `plan` with each range over a nested operand as a call, those of [`ranges`].
pub(crate) fn calls(plan: LogicalPlan) -> Result<LogicalPlan> {
    let plan = plan.transform_down(|node| {
        let mut node = ltz::map_named(node, kept)?;
        // The engine adds a filter that a scan doesn't have yet, which it can't tell while
        // one has a range and the other a call.
        if let LogicalPlan::TableScan(scan) = &mut node.data {
            let mut seen = HashSet::new();
            scan.filters.retain(|filter| seen.insert(filter.clone()));
        }
        Ok(node)
    })?;
    Ok(plan.data)
}

/// See [`BETWEEN`]. Its arguments have one type.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Between {
    signature: Signature,
}

impl ScalarUDFImpl for Between {
    fn name(&self) -> &'static str {
        BETWEEN
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(BETWEEN, DataType::Boolean, nullable)))
    }

    fn short_circuits(&self) -> bool {
        true
    }

    fn conditional_arguments<'a>(
        &self,
        args: &'a [Expr],
    ) -> Option<(Vec<&'a Expr>, Vec<&'a Expr>)> {
        Some((args.iter().take(2).collect(), args.iter().skip(2).collect()))
    }

    /// As a `BETWEEN` again if the engine has reduced the operand, to a column for
    /// example, so that it prunes with it.
    fn simplify(&self, args: Vec<Expr>, _info: &SimplifyContext) -> Result<ExprSimplifyResult> {
        match <[Expr; 3]>::try_from(args) {
            Ok([value, low, high]) if !stays_once(&value) => {
                Ok(ExprSimplifyResult::Simplified(value.between(low, high)))
            }
            Ok(args) => Ok(ExprSimplifyResult::Original(args.into())),
            Err(args) => Ok(ExprSimplifyResult::Original(args)),
        }
    }

    /// Only for constants.
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        between(args.number_rows, &|at, rows| match (&args.args[at], rows) {
            (ColumnarValue::Array(all), Some(rows)) => {
                Ok(ColumnarValue::Array(take(all, rows, None)?))
            }
            (value, _) => Ok(value.clone()),
        })
    }
}

/// `plan`, which is optimized, with each argument of the calls in it evaluated only for
/// the rows that need it, and so each side of the `AND`s and `OR`s inside expressions
/// ([`inside`]).
pub(crate) fn bind(plan: LogicalPlan, props: &ExecutionProps) -> Result<LogicalPlan> {
    let bound = plan.transform_up_with_subqueries(|node| {
        let Transformed {
            data: node,
            transformed: rewritten,
            ..
        } = chains::node_as_written(node)?;
        // The scan only prunes with its filters.
        let scan = matches!(node, LogicalPlan::TableScan(_));
        let (mut calls, mut conditions) = (false, false);
        // For each expression, whether the `AND`s and `OR`s that it starts with are
        // [`crate::guard`]'s.
        let mut guarded = Vec::new();
        node.apply_expressions(|e| {
            let condition = match &node {
                LogicalPlan::Filter(filter) => Some(&filter.predicate),
                LogicalPlan::Join(join) => join.filter.as_ref(),
                _ => None,
            };
            let is_guarded = condition.is_some_and(|condition| std::ptr::eq(condition, e));
            calls |= e.exists(|e| Ok(is_unbound(e)))?;
            conditions |= !scan && has_conditions(e, is_guarded)?;
            guarded.push(is_guarded);
            Ok(TreeNodeRecursion::Continue)
        })?;
        if !calls && !conditions {
            return Ok(Transformed::new_transformed(node, rewritten));
        }
        let mut schema = ltz::input_schema(&node)?;
        add_subjects(&node, &mut schema)?;
        let mut guarded = guarded.into_iter();
        ltz::map_named(node, |e| {
            let e = e.transform_up(|e| match e {
                Expr::ScalarFunction(f) if subject_of(&f).is_some() => Ok(Transformed::yes(
                    Expr::Column(Column::new_unqualified(subject_column(&f)?)),
                )),
                Expr::ScalarFunction(f) if f.func.name() == decode::LET => {
                    Ok(Transformed::yes(bound_let(f, &schema, props)?))
                }
                Expr::ScalarFunction(f) if is_lazy(&f) => {
                    Ok(Transformed::yes(bound(f, &schema, props)?))
                }
                e => Ok(Transformed::no(e)),
            })?;
            let is_guarded = guarded.next().unwrap_or(false);
            if !conditions {
                return Ok(e);
            }
            e.transform_data(|e| guard_conditions(e, is_guarded, &schema, props))
        })
    })?;
    Ok(bound.data)
}

fn is_and_or(expr: &Expr) -> bool {
    matches!(expr, Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or))
}

/// Whether `expr` has an `AND` or `OR`, other than those it starts with if it `is_guarded`.
pub(crate) fn has_conditions(expr: &Expr, is_guarded: bool) -> Result<bool> {
    let mut found = false;
    expr.apply(|e| {
        if is_and_or(e) && is_guarded {
            return Ok(TreeNodeRecursion::Continue);
        }
        found = found || e.exists(|e| Ok(is_and_or(e)))?;
        Ok(TreeNodeRecursion::Jump)
    })?;
    Ok(found)
}

/// `expr` with the outermost expressions in it that hold an `AND` or `OR` with something
/// to guard as calls of [`Lazy`]. If it `is_guarded`, those it starts with aren't looked at.
fn guard_conditions(
    expr: Expr,
    is_guarded: bool,
    schema: &DFSchema,
    props: &ExecutionProps,
) -> Result<Transformed<Expr>> {
    if is_guarded {
        return expr.transform_down(|e| {
            if is_and_or(&e) {
                return Ok(Transformed::no(e));
            }
            let mut side = guard_conditions(e, false, schema, props)?;
            side.tnr = TreeNodeRecursion::Jump;
            Ok(side)
        });
    }
    expr.transform_down(|e| {
        // A copy of a condition below a join doesn't fail.
        if matches!(&e, Expr::ScalarFunction(f) if f.func.name() == EARLY) {
            return Ok(Transformed::new(e, false, TreeNodeRecursion::Jump));
        }
        // The whole `CASE`, as its type depends on the form of its conditions.
        let holds =
            is_and_or(&e) || matches!(e, Expr::Case(_)) || !std::ptr::eq(shown(&e), &raw const e);
        if !holds {
            return Ok(Transformed::no(e));
        }
        let mut guarded = None;
        // What the engine can't plan fails later, with its message.
        if has_conditions(&e, false)?
            && let Ok((planned, read, inputs)) = planned(e.clone(), schema, props)
            && let Some(inner) = inside::guarded(&planned, &read)?
        {
            let field = planned.return_field(&read)?;
            let lazy = Lazy::new(inner, field, read, e.is_volatile());
            guarded = Some(ScalarUDF::from(lazy).call(inputs));
        }
        let transformed = guarded.is_some();
        let e = guarded.unwrap_or(e);
        Ok(Transformed::new(e, transformed, TreeNodeRecursion::Jump))
    })
}

fn is_unbound(expr: &Expr) -> bool {
    matches!(expr, Expr::ScalarFunction(f)
        if is_lazy(f) || f.func.name() == decode::LET || subject_of(f).is_some())
}

/// The value of a `DECODE` that `call` stands for, if it does.
fn subject_of(call: &ScalarFunction) -> Option<&decode::Subject> {
    call.func.inner().downcast_ref::<decode::Subject>()
}

/// The name of the column that takes the place of `call`. One name for each type: a
/// `DECODE` reads only its own, also inside another.
fn subject_column(call: &ScalarFunction) -> Result<String> {
    let Some(subject) = subject_of(call) else {
        return internal_err!("not a subject");
    };
    let mut hasher = std::hash::DefaultHasher::new();
    subject.field.hash(&mut hasher);
    Ok(format!("{SUBJECT}{:x}", hasher.finish()))
}

/// Adds to `schema` the columns that take the place of the subjects in `node`.
fn add_subjects(node: &LogicalPlan, schema: &mut DFSchema) -> Result<()> {
    let mut fields: Vec<FieldRef> = Vec::new();
    node.apply_expressions(|e| {
        e.apply(|e| {
            if let Expr::ScalarFunction(f) = e
                && let Some(subject) = subject_of(f)
            {
                let name = subject_column(f)?;
                if fields.iter().all(|field| field.name() != &name) {
                    fields.push(Arc::new(Field::clone(&subject.field).with_name(name)));
                }
            }
            Ok(TreeNodeRecursion::Continue)
        })
    })?;
    if !fields.is_empty() {
        let fields = fields.into_iter().map(|field| (None, field)).collect();
        schema.merge(&DFSchema::new_with_metadata(
            fields,
            std::collections::HashMap::new(),
        )?);
    }
    Ok(())
}

/// `snowmock_let(subject, body)`, in whose `body` the subject is a column by now, as a call
/// of [`Lazy`].
fn bound_let(mut call: ScalarFunction, schema: &DFSchema, props: &ExecutionProps) -> Result<Expr> {
    let Some(body) = call.args.pop() else {
        return internal_err!("{} takes two arguments", decode::LET);
    };
    // The `AND`s and `OR`s in it are guarded as those anywhere else in an expression.
    let body = body
        .transform_down(|e| {
            let guarded = guard_conditions(e, false, schema, props)?;
            Ok(guarded)
        })?
        .data;
    let name = body
        .column_refs()
        .into_iter()
        .find(|column| column.name.starts_with(SUBJECT))
        .map(|column| column.name.clone());
    call.args.push(body);
    let volatile = call.args.iter().any(Expr::is_volatile);
    let (planned, read, mut inputs) = planned(Expr::ScalarFunction(call), schema, props)?;
    // The subject's column is no input: it gets its values from the first argument.
    let slot = name
        .as_ref()
        .and_then(|name| read.fields().iter().position(|field| field.name() == name));
    if let Some(slot) = slot {
        let at = inputs
            .iter()
            .position(|e| matches!(e, Expr::Column(c) if Some(&c.name) == name.as_ref()));
        if let Some(at) = at {
            inputs.remove(at);
        } else {
            return internal_err!("no column {slot} for a subject");
        }
    }
    // The `CASE` compares the value as it was typed when the statement was planned.
    if let Some(slot) = slot
        && let Some(call) = planned.downcast_ref::<ScalarFunctionExpr>()
        && let Some(subject) = call.args().first()
    {
        let (now, then) = (subject.return_field(&read)?, read.field(slot));
        // Its metadata only names the length or scale that it is printed with.
        if now.data_type() != then.data_type() {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                format!(
                    "DECODE of a first argument of {} planned as {}",
                    now.data_type(),
                    then.data_type()
                ),
            ))));
        }
    }
    let field = planned.return_field(&read)?;
    let mut lazy = Lazy::new(planned, field, read, volatile);
    lazy.slot = slot;
    Ok(ScalarUDF::from(lazy).call(inputs))
}

/// Whether `call` is one that [`bind`] replaces, and not yet replaced.
fn is_lazy(call: &ScalarFunction) -> bool {
    matches!(call.func.name(), "coalesce" | "nvl" | BETWEEN)
        && call.func.inner().downcast_ref::<Lazy>().is_none()
}

/// `call` as a call of [`Lazy`] with the columns and subqueries in it.
fn bound(call: ScalarFunction, schema: &DFSchema, props: &ExecutionProps) -> Result<Expr> {
    let volatile = call.args.iter().any(Expr::is_volatile);
    let (planned, schema, inputs) = planned(Expr::ScalarFunction(call), schema, props)?;
    let field = planned.return_field(&schema)?;
    let planned = inside::guarded(&planned, &schema)?.unwrap_or(planned);
    let lazy = Lazy::new(planned, field, schema, volatile);
    Ok(ScalarUDF::from(lazy).call(inputs))
}

/// The physical form of `expr`, which reads `schema`, over only the columns and subqueries
/// in it: those are the second and third.
fn planned(
    expr: Expr,
    schema: &DFSchema,
    props: &ExecutionProps,
) -> Result<(Arc<dyn PhysicalExpr>, SchemaRef, Vec<Expr>)> {
    let mut inputs: Vec<Expr> = Vec::new();
    let mut fields = Vec::new();
    let expr = expr.transform_down(|e| match e {
        Expr::Column(column) => {
            let (qualifier, field) = schema.qualified_field_from_column(&column)?;
            let field = (qualifier.cloned(), Arc::clone(field));
            if !fields.contains(&field) {
                fields.push(field);
                inputs.push(Expr::Column(column.clone()));
            }
            Ok(Transformed::no(Expr::Column(column)))
        }
        // The planner gives a subquery its value only where it sees it.
        Expr::ScalarSubquery(_) => {
            let name = format!("snowmock_subquery_{}", inputs.len());
            let (_, field) = e.to_field(schema)?;
            fields.push((None, Arc::new(Field::clone(&field).with_name(&name))));
            inputs.push(e);
            let column = Expr::Column(Column::new_unqualified(name));
            Ok(Transformed::new(column, true, TreeNodeRecursion::Jump))
        }
        e => Ok(Transformed::no(e)),
    })?;
    let schema = DFSchema::new_with_metadata(fields, std::collections::HashMap::new())?;
    let planned = create_physical_expr(
        &expr.data,
        &schema,
        props,
        &PhysicalPlanningContext::default(),
    )?;
    Ok((planned, Arc::clone(schema.inner()), inputs))
}

/// A call whose arguments are planned, for rows of `schema`, or an expression that
/// [`inside`] has guarded.
#[derive(Debug, Eq)]
pub(crate) struct Lazy {
    call: Arc<dyn PhysicalExpr>,
    schema: SchemaRef,
    field: FieldRef,
    /// The positions of the columns that each argument reads.
    columns: Vec<Vec<usize>>,
    /// Where `schema` has the column that the first argument of a
    /// [`decode::LET`] fills.
    slot: Option<usize>,
    signature: Signature,
}

/// Not derived, as that would move `call` out of a reference
/// (<https://github.com/rust-lang/rust/issues/78808>). The other fields follow from these.
impl PartialEq for Lazy {
    fn eq(&self, other: &Self) -> bool {
        self.call.as_ref() == other.call.as_ref()
            && self.schema == other.schema
            && self.signature == other.signature
    }
}

impl Hash for Lazy {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.call.hash(state);
        self.schema.hash(state);
        self.signature.hash(state);
    }
}

impl Lazy {
    fn new(
        call: Arc<dyn PhysicalExpr>,
        field: FieldRef,
        schema: SchemaRef,
        volatile: bool,
    ) -> Self {
        let reads = |arg: &Arc<dyn PhysicalExpr>| {
            let columns = collect_columns(arg);
            let mut columns: Vec<_> = columns.iter().map(PhysicalColumn::index).collect();
            columns.sort_unstable();
            columns
        };
        let columns = call.children().into_iter().map(reads).collect();
        let volatility = if volatile {
            Volatility::Volatile
        } else {
            Volatility::Immutable
        };
        Self {
            call,
            schema,
            field,
            columns,
            slot: None,
            signature: Signature::user_defined(volatility),
        }
    }

    /// The call that `call` stands for, and the schema that it reads.
    pub(crate) fn of(call: &ScalarFunctionExpr) -> Option<(&Arc<dyn PhysicalExpr>, &SchemaRef)> {
        let lazy = call.fun().inner().downcast_ref::<Self>()?;
        Some((&lazy.call, &lazy.schema))
    }

    /// The call, unless this is a guarded expression.
    fn planned(&self) -> Option<&ScalarFunctionExpr> {
        self.call
            .downcast_ref::<ScalarFunctionExpr>()
            .filter(|call| matches!(call.name(), "coalesce" | "nvl" | BETWEEN))
    }
}

impl ScalarUDFImpl for Lazy {
    fn name(&self) -> &str {
        self.planned()
            .map_or("snowmock_lazy", ScalarFunctionExpr::name)
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(arg_types.to_vec())
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(self.field.data_type().clone())
    }

    fn return_field_from_args(&self, _args: ReturnFieldArgs) -> Result<FieldRef> {
        Ok(Arc::clone(&self.field))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let count = args.number_rows;
        let inputs = args.args.into_iter().map(|input| input.into_array(count));
        let inputs = inputs.collect::<Result<Vec<_>>>()?;
        if let Some(call) = self.call.downcast_ref::<ScalarFunctionExpr>()
            && call.name() == decode::LET
        {
            return evaluate_let(call, &self.schema, self.slot, inputs, count);
        }
        let batch = batch_of(Arc::clone(&self.schema), inputs, count)?;
        let Some(call) = self.planned() else {
            return self.call.evaluate(&batch);
        };
        let evaluate = |at: usize, rows: Option<&UInt32Array>| match rows {
            Some(rows) => call.args()[at].evaluate(&only(&batch, rows, &self.columns[at])?),
            None => call.args()[at].evaluate(&batch),
        };
        if call.name() == BETWEEN {
            between(count, &evaluate)
        } else {
            first_value(count, call.args().len(), &evaluate)
        }
    }
}

fn batch_of(schema: SchemaRef, columns: Vec<ArrayRef>, rows: usize) -> Result<RecordBatch> {
    let options = RecordBatchOptions::new().with_row_count(Some(rows));
    Ok(RecordBatch::try_new_with_options(
        schema, columns, &options,
    )?)
}

/// The body of `let_call` for `count` rows, its first argument in the column `slot`.
fn evaluate_let(
    let_call: &ScalarFunctionExpr,
    schema: &SchemaRef,
    slot: Option<usize>,
    mut columns: Vec<ArrayRef>,
    count: usize,
) -> Result<ColumnarValue> {
    let [subject, body] = let_call.args() else {
        return internal_err!("{} takes two arguments", decode::LET);
    };
    // The first argument reads the other columns, so this one can be NULL to it.
    let mut open = schema.fields().to_vec();
    if let Some(slot) = slot {
        open[slot] = Arc::new(Field::clone(&open[slot]).with_nullable(true));
        columns.insert(slot, new_null_array(open[slot].data_type(), count));
    }
    let open = Arc::new(Schema::new(open));
    let mut batch = batch_of(Arc::clone(&open), columns, count)?;
    let value = subject.evaluate(&batch)?.into_array(count)?;
    if let Some(slot) = slot {
        let mut columns = batch.columns().to_vec();
        let expected = open.field(slot).data_type();
        // Two string or binary arrays of one declared type.
        columns[slot] = if value.data_type() == expected {
            value
        } else {
            arrow::compute::cast(&value, expected)?
        };
        batch = batch_of(open, columns, count)?;
    }
    body.evaluate(&batch)
}

/// Evaluates the argument at a position, for some rows or for all.
type Evaluate<'a> = &'a dyn Fn(usize, Option<&UInt32Array>) -> Result<ColumnarValue>;

/// The first of `args` arguments that isn't NULL, for each of `count` rows.
fn first_value(count: usize, args: usize, evaluate: Evaluate) -> Result<ColumnarValue> {
    let mut values: Vec<ArrayRef> = vec![evaluate(0, None)?.into_array(count)?];
    // For each row, which of `values` it takes, and the row there.
    let mut taken: Vec<(usize, usize)> = (0..count).map(|row| (0, row)).collect();
    let mut open = nulls(&values[0], None)?;
    for at in 1..args {
        if open.is_empty() {
            break;
        }
        let value = evaluate(at, Some(&open))?.into_array(open.len())?;
        for (from, row) in open.values().iter().enumerate() {
            taken[*row as usize] = (at, from);
        }
        open = nulls(&value, Some(&open))?;
        values.push(value);
    }
    if values.len() == 1 {
        return Ok(ColumnarValue::Array(values.remove(0)));
    }
    let values: Vec<&dyn Array> = values.iter().map(AsRef::as_ref).collect();
    Ok(ColumnarValue::Array(interleave(&values, &taken)?))
}

/// Those of `rows` (all, if `None`) for which `value` is NULL.
fn nulls(value: &ArrayRef, rows: Option<&UInt32Array>) -> Result<UInt32Array> {
    let Some(valid) = value.logical_nulls() else {
        return Ok(UInt32Array::from(Vec::<u32>::new()));
    };
    let mut open = Vec::with_capacity(valid.null_count());
    for at in (0..value.len()).filter(|at| valid.is_null(*at)) {
        open.push(match rows {
            Some(rows) => rows.value(at),
            None => u32::try_from(at).map_err(|e| exec_datafusion_err!("{e}"))?,
        });
    }
    Ok(UInt32Array::from(open))
}

/// `x >= low AND x <= high` for `count` rows, with `high` only where the first part
/// isn't false.
fn between(count: usize, evaluate: Evaluate) -> Result<ColumnarValue> {
    let value = evaluate(0, None)?;
    let from = apply_cmp(Operator::GtEq, &value, &evaluate(1, None)?)?.into_array(count)?;
    let mut result: Vec<Option<bool>> = from.as_boolean().iter().collect();
    let mut open = Vec::new();
    for at in (0..count).filter(|at| result[*at] != Some(false)) {
        open.push(u32::try_from(at).map_err(|e| exec_datafusion_err!("{e}"))?);
    }
    if !open.is_empty() {
        let open = UInt32Array::from(open);
        let high = evaluate(2, Some(&open))?;
        let value = match &value {
            ColumnarValue::Array(all) => ColumnarValue::Array(take(all, &open, None)?),
            ColumnarValue::Scalar(_) => value,
        };
        let to = apply_cmp(Operator::LtEq, &value, &high)?.into_array(open.len())?;
        for (row, to) in open.values().iter().zip(to.as_boolean()) {
            let from = &mut result[*row as usize];
            *from = match to {
                Some(false) => Some(false),
                Some(true) => *from,
                None => None,
            };
        }
    }
    Ok(ColumnarValue::Array(Arc::new(BooleanArray::from(result))))
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used)]

    use std::cell::Cell;

    use arrow::datatypes::FieldRef;
    use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
    use datafusion::common::{Column, DFSchema, ExprSchema, Result};
    use datafusion::logical_expr::{Expr, ExprSchemable, LogicalPlan};
    use snowmock_core::{Timestamp, Value, stack};
    use snowmock_sql::{Compiled, ObjName};
    use snowmock_storage::PartitionStore;

    use super::*;
    use crate::Engine;

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    /// Every column but `id` has a NULL, and `s` a text that isn't a number.
    const Y: &str = "(select column1 id, column2 q, column3 r, column4 s from (values \
        (1, 2, null, '5'), (2, null, 3, 'x'), (3, null, null, '7'), (4, 0, 1, null))) y";

    /// Calls that wrote an argument twice, or made the engine read it twice, with
    /// the nested call at `@`.
    const CALLS: [&str; 14] = [
        "coalesce(@, q)",
        "coalesce(@ + 1, q)",
        "coalesce(r, @, q)",
        "coalesce(r, @)",
        "nvl(@, q)",
        "ifnull(iff(r > 1, @, q), r)",
        "nvl2(@, r, q)",
        "nvl2(r, @, q)",
        "iff(@ between 1 and 3, r, q)",
        "iff(@ not between r and 3, r, q)",
        "case when @ = 1 then r else q end",
        "case when r = 1 then 2 when @ > q then r end",
        "coalesce(case when @ between 0 and 5 then q end, r)",
        "nvl(nvl2(coalesce(@, r), q, r), q)",
    ];

    fn nested(call: &str, levels: usize) -> String {
        (0..levels).fold("q".into(), |inner: String, _| call.replace('@', &inner))
    }

    fn rewritten(sql: &str) -> String {
        let Compiled::Query(query) = snowmock_sql::compile(sql).unwrap() else {
            panic!("not a query: {sql}")
        };
        query.render(&ObjName::clone)
    }

    /// The rows of `sql`, as text, or the error's code.
    fn rows(sql: &str) -> Result<Vec<String>, String> {
        let engine = Engine::new(PartitionStore::in_memory());
        let rows = engine.query(&rewritten(sql), vec![], T0);
        let rows = rows.map_err(|e| e.code.clone())?.rows;
        let show = |value: &Value| match value {
            Value::Number { unscaled, .. } => unscaled.to_string(),
            Value::Text(text) => text.clone(),
            Value::Null => "-".into(),
            other => format!("{other:?}"),
        };
        Ok(rows
            .iter()
            .map(|row| row.iter().map(show).collect::<Vec<_>>().join(" "))
            .collect())
    }

    fn expressions(plan: &LogicalPlan, mut f: impl FnMut(&Expr, &DFSchema)) {
        plan.apply_with_subqueries(|node| {
            let schema = crate::ltz::input_schema(node)?;
            node.apply_expressions(|e| {
                f(e, &schema);
                Ok(TreeNodeRecursion::Continue)
            })
        })
        .unwrap();
    }

    /// Counts how often the engine asks for a column.
    struct Counting<'a>(&'a DFSchema, Cell<usize>);

    impl std::fmt::Debug for Counting<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Counting")
        }
    }

    impl ExprSchema for Counting<'_> {
        fn nullable(&self, column: &Column) -> Result<bool> {
            self.1.set(self.1.get() + 1);
            self.0.nullable(column)
        }

        fn field_from_column(&self, column: &Column) -> Result<&FieldRef> {
            self.1.set(self.1.get() + 1);
            self.0.field_from_column(column)
        }
    }

    /// The most nodes that the expressions of a plan for `sql` have after any rule, and
    /// the most columns that the engine reads to tell the type of them.
    pub(crate) async fn work(sql: &str) -> (usize, usize) {
        let ctx = crate::tests::empty_context();
        let (state, plan) = crate::plan(&ctx, &rewritten(sql), &crate::tests::utc(), &[])
            .await
            .unwrap()
            .into_parts();
        let (mut most_nodes, mut most_reads) = (0, 0);
        let mut measure = |plan: &LogicalPlan| {
            let (mut nodes, mut reads) = (0, 0);
            expressions(plan, |e, schema| {
                e.apply(|_| {
                    nodes += 1;
                    Ok(TreeNodeRecursion::Continue)
                })
                .unwrap();
                let counting = Counting(schema, Cell::new(0));
                e.to_field(&counting).unwrap();
                reads += counting.1.get();
            });
            most_nodes = most_nodes.max(nodes);
            most_reads = most_reads.max(reads);
        };
        measure(&plan);
        let options = state.config_options();
        let plan = state
            .analyzer()
            .execute_and_check(plan, options, |_, _| {})
            .unwrap();
        state
            .optimizer()
            .optimize(plan, &state, |plan, _| measure(plan))
            .unwrap();
        (most_nodes, most_reads)
    }

    /// Not by the time that many levels take, which would be hours if this broke. In a
    /// debug build planning these takes more stack than a thread has by default.
    #[test]
    fn plans_grow_with_the_length_of_the_statement() {
        let run = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(compare_plan_sizes());
        };
        let thread = std::thread::Builder::new().stack_size(64 << 20);
        thread.spawn(run).unwrap().join().unwrap();
    }

    async fn compare_plan_sizes() {
        for call in CALLS {
            for sql in [
                format!("select @ v from {Y}"),
                format!("select id from {Y} where @ > 1"),
                format!(
                    "select y.id from {Y} join (values (1), (2)) x(i) on y.id = x.i and @ > x.i"
                ),
            ] {
                let mut sizes = Vec::new();
                for levels in [4, 6, 8] {
                    sizes.push(work(&sql.replace('@', &nested(call, levels))).await);
                }
                let (four, six, eight) = (sizes[0], sizes[1], sizes[2]);
                // Two more levels cost as much as the two before. What a level costs may
                // rise by half, as reads grow with the square of the levels.
                assert!(
                    2 * eight.0.saturating_sub(six.0) <= 3 * six.0.saturating_sub(four.0) + 8,
                    "nodes of {call} in {sql}: {sizes:?}"
                );
                assert!(
                    eight.1 <= 2 * six.1 + 8,
                    "reads of {call} in {sql}: {sizes:?}"
                );
            }
        }
    }

    /// The engine moves the operand of the calls to a column of its own, and pushes the
    /// filter once more after that. A condition in two forms would be evaluated twice.
    #[test]
    fn a_scan_gets_each_condition_once() {
        // The engine joins the long ones one by one in between.
        let test = || {
            let runtime = tokio::runtime::Builder::new_current_thread().build();
            runtime.unwrap().block_on(scan_gets_each_condition_once());
        };
        stack::on_own_stack(stack::STATEMENT, test).unwrap();
    }

    async fn scan_gets_each_condition_once() {
        let fields = [("Q", true), ("R", true), ("N", true), ("ID", false)]
            .map(|(name, nullable)| Field::new(name, DataType::Decimal128(38, 0), nullable));
        let table = crate::table::SnowTable::new(
            Arc::new(arrow::datatypes::Schema::new(fields.to_vec())),
            vec![
                (1, "Q".into()),
                (2, "R".into()),
                (3, "N".into()),
                (4, "ID".into()),
            ],
            vec![Ok(None), Ok(None), Ok(None), Ok(None)],
            vec![],
            PartitionStore::in_memory(),
            Arc::default(),
            false,
        );
        let ctx = crate::tests::empty_context();
        ctx.register_table("\"T\"", Arc::new(table)).unwrap();
        let value = "nvl(nvl(nvl(t.q, t.r), t.n), 0)";
        let never_null = "nvl(nvl(nvl(t.q, t.r), t.id), 0)";
        let ranged = "iff(nvl(nvl(nvl(t.q, t.r), t.n), 0) between 1 and 2, 1, 2)";
        let long = |value: &str, first: usize| {
            let compared = (0..600).map(|i| format!("{value} = t.id - {}", 2 * i + first));
            compared.collect::<Vec<_>>().join(" or ")
        };
        for condition in [
            format!("{value} <> 10 and {value} <> 11"),
            format!(
                "case when {value} between 1 and 2 then t.q end = 1 and case when {value} between 1 and 2 then t.r end = 1"
            ),
            // The same operand in ranges that differ. The engine reduces it to two levels, and
            // then factors both out.
            format!(
                "case when {never_null} between 1 and 9 then 1 else 2 end <> 3 and case when {never_null} between 2 and 9 then 1 else 2 end <> 3"
            ),
            format!(
                "iff({never_null} not between 1 and 9, 1, 2) = 1 and iff({never_null} not between 2 and 9, 1, 2) = 1"
            ),
            format!(
                "nvl({never_null} between 1 and 9, true) and nvl({never_null} between 2 and 9, true)"
            ),
            format!(
                "({never_null} between 1 and 9) = (t.n > 0) and ({never_null} between 2 and 9) = (t.n > 0)"
            ),
            // Grouped in halves.
            format!("({}) and ({})", long(value, 0), long(value, 1)),
            format!("({}) and ({})", long(ranged, 0), long(ranged, 1)),
        ] {
            let sql = format!("select t.q from t join t u on u.q = t.q where {condition}");
            let plan = crate::plan(&ctx, &rewritten(&sql), &crate::tests::utc(), &[])
                .await
                .unwrap();
            let mut pushed = Vec::new();
            plan.into_optimized_plan()
                .unwrap()
                .apply(|node| {
                    if let LogicalPlan::TableScan(scan) = node {
                        pushed.push(scan.filters.len());
                    }
                    Ok(TreeNodeRecursion::Continue)
                })
                .unwrap();
            assert_eq!(pushed, [2, 0], "{condition}");
        }
    }

    /// Then the engine can prune with it.
    #[test]
    fn between_is_a_range_again_when_its_operand_is_reduced() {
        use datafusion::logical_expr::simplify::ExprSimplifyResult::{Original, Simplified};
        use datafusion::logical_expr::{col, lit, when};

        let between = Between {
            signature: Signature::any(3, Volatility::Immutable),
        };
        let info = SimplifyContext::default();
        let simplify = |value: &Expr| {
            let args = vec![value.clone(), lit(1), lit(2)];
            between.simplify(args, &info).unwrap()
        };
        let one = |of: Expr| when(col("a").is_null(), of).end().unwrap();
        for value in [col("a"), one(col("a"))] {
            let range = value.clone().between(lit(1), lit(2));
            assert!(matches!(simplify(&value), Simplified(e) if e == range));
        }
        assert!(matches!(simplify(&one(one(col("a")))), Original(_)));
    }

    /// The value of each row is 2, 3, 7 and 0. The number in `s` is needed only for the
    /// third, and it isn't one in the second.
    const FIRST: &str = "coalesce(coalesce(coalesce(q, r), nullif(q, q)), s::int)";

    #[test]
    fn nested_calls_keep_their_rows() {
        for (of, expected) in [
            (FIRST.to_string(), ["2", "3", "7", "0"]),
            (
                format!("nvl(nvl({FIRST}, (1 / 0)::int), (1 / 0)::int)"),
                ["2", "3", "7", "0"],
            ),
            (
                format!("nvl(nvl(nullif({FIRST}, 7), nullif(id, 3)), id + 5)"),
                ["2", "3", "8", "0"],
            ),
            (
                format!("nvl2({FIRST}, id, (1 / 0)::int)"),
                ["1", "2", "3", "4"],
            ),
            (
                format!("nvl2(nullif({FIRST}, 7), id, r)"),
                ["1", "2", "-", "4"],
            ),
            (
                format!("iff({FIRST} between 3 and 5, 1, 2)"),
                ["2", "1", "2", "2"],
            ),
            (
                format!(
                    "case when {FIRST} between r and 5 then 1 when not {FIRST} between r and 5 then 2 end"
                ),
                ["-", "1", "2", "2"],
            ),
            (
                format!("case when {FIRST} = 7 then 1 / (id - 2) when {FIRST} = 3 then 5 end"),
                ["-", "5000000", "1000000", "-"],
            ),
            (
                format!(
                    "coalesce(coalesce(coalesce(nullif({FIRST}, 7), (select max(r) from {Y})), 1), 9)"
                ),
                ["2", "3", "3", "0"],
            ),
        ] {
            let sql = format!("select {of} from {Y} order by id");
            assert_eq!(rows(&sql).unwrap(), expected, "{sql}");
        }
        let failing = format!("select coalesce(nullif({FIRST}, 3), s::int) from {Y}");
        assert_eq!(rows(&failing).unwrap_err(), "100038");
    }

    #[test]
    fn nested_calls_select_group_and_join_the_same_rows() {
        for (sql, expected) in [
            ("select id from Y where F > 2 order by id", vec!["2", "3"]),
            // A bound that can fail isn't read where the other one decides.
            (
                "select id from Y where F between iff(id = 3, (1 / 0)::int, 3) and 5",
                vec!["2"],
            ),
            (
                "select id from Y where F between 3 and iff(id = 1, (1 / 0)::int, 5)",
                vec!["2"],
            ),
            (
                "select F v, count(*) from Y group by F having F < 7 order by F desc",
                vec!["3 1", "2 1", "0 1"],
            ),
            (
                "select y.id, x.i from Y join (values (2), (7)) x(i) on F = x.i order by 1",
                vec!["1 2", "3 7"],
            ),
            (
                "select y.id, x.i from Y left join (values (2), (7)) x(i) on F between x.i and 3 order by 1, 2",
                vec!["1 2", "2 2", "3 -", "4 -"],
            ),
        ] {
            let sql = sql.replace('F', FIRST).replace('Y', Y);
            assert_eq!(rows(&sql).unwrap(), expected, "{sql}");
        }
    }

    /// The rows on which a conversion fails are dropped by a nested call before a join
    /// or a later condition reads it, as with calls that aren't nested.
    #[test]
    fn nested_calls_guard_a_conversion() {
        // A number in the rows 1, 3, 7 and 8.
        let y = "(select column1 id, column2 q, column3 r, column4 s from (values \
            (1, 2, null, '5'), (2, null, 3, 'x'), (3, 1, null, '7'), (4, 0, 1, null), \
            (5, 5, null, ''), (6, 3, 0, null), (7, null, 2, '-3'), (8, 1, 1, '0'))) y";
        let joins = [
            "join (values (1), (2), (3)) a(id) on a.id + 4 = y.s::int",
            "left join (values (1), (2), (3)) a(id) on a.id + 4 = y.s::int",
            "join (values (1), (3)) a(id) on a.id = y.id join (values (5), (7)) b(n) on b.n = y.s::int",
        ];
        let zero = "case when y.s in ('x', '') then 0 end";
        for value in [
            "nvl(nvl(iff(y.s = 'x', 0, null), iff(y.s = '', 0, null)), y.s::int)",
            "coalesce(coalesce(case when y.s = 'x' then 0 end, case when y.s = '' then 0 end), y.s::int)",
            "coalesce(iff(y.s in ('x', ''), coalesce(y.r, 0) * 0, null), y.s::int)",
            "coalesce(null, nvl(nvl(Z, null), null), y.s::int, 1 / y.id)",
            "nvl2(nvl(nvl(Z, null), null), 0, y.s::int)",
            "iff(nvl(nvl(Z, null), 5) between 1 and y.s::int, 5, 0)",
            "case when nvl(nvl(Z, null), 1) = 0 then 0 when nvl(nvl(Z, null), 1) = 1 then y.s::int end",
        ] {
            for join in joins {
                let sql = format!(
                    "select y.id, a.id from {y} {join} where {} > 1 order by 1",
                    value.replace('Z', zero)
                );
                assert_eq!(rows(&sql).unwrap(), ["1 1", "3 3"], "{sql}");
            }
        }
        // The engine leaves a condition without a function in its place.
        let some = format!("case when ({zero}) is null then y.s::float else 0 end");
        for condition in [
            format!("case when {some} = 0 then false else true end"),
            format!("case when {some} between -1 and 0 then 0 else 1 end = 1"),
            format!(
                "case when (case when ({zero}) = 0 then 1 end) = 1 then 0 else y.s::float end <> 0"
            ),
            format!(
                "(case when (case when ({zero}) = 0 then 1 end) = 1 then 0 else y.s::float end between 1 and 100)"
            ),
        ] {
            let sql = format!("select id from {y} where {condition} and y.s::int > 1 order by 1");
            assert_eq!(rows(&sql).unwrap(), ["1", "3"], "{sql}");
        }
    }

    /// It keeps no row, so nothing is read for the others.
    #[test]
    fn a_condition_that_is_always_null_comes_first() {
        let value =
            "nvl(nvl(nvl(iff(y.s = 'x', 0, null), iff(y.s = '', 0, null)), y.s::int), y.id)";
        for null in [
            "y.q = null",
            "null",
            "b.id > null",
            "case when 1 = 2 then true end",
            "(y.q = null and y.r > 1)",
        ] {
            for condition in [
                format!("{value} > -5 and {null}"),
                format!("{null} and {value} > -5"),
            ] {
                let sql = format!(
                    "select y.id from {Y} join (select column1 id, column2::int w from (values (1, 'text'), (2, '2'))) b \
                     on b.w = y.id where {condition}"
                );
                assert_eq!(rows(&sql), Ok(vec![]), "{sql}");
            }
        }
        // Also in a long condition, which is grouped in halves.
        for null in ["y.q = null", "1 = 2"] {
            let mut conditions: Vec<_> = (0..600).map(|i| format!("y.id > b.id - {i}")).collect();
            conditions.insert(0, format!("{value} > -5"));
            conditions.insert(300, null.into());
            let sql = format!(
                "select y.id from {Y} join (select column1 id, column2::int w from (values (1, 'text'), (2, '2'))) b \
                 on b.w = y.id where {}",
                conditions.join(" and ")
            );
            assert_eq!(rows(&sql), Ok(vec![]), "{null}");
        }
    }

    /// The conditions before the calls decide each row whose `s` isn't a number. Outside a
    /// filter the engine evaluates the calls unless those decide all rows.
    #[test]
    fn long_conditions_of_nested_calls_keep_their_order() {
        let null = "nvl(nvl(nullif(id, id), nullif(id, id)), nullif(id, id))";
        for call in [
            format!("coalesce({null}, s::int) > "),
            format!("nvl({null}, s::int) between 100 and "),
        ] {
            for count in [3, 500] {
                let mut calls: Vec<_> = (0..count).map(|i| format!("{call}{}", 100 + i)).collect();
                calls.push(calls[0].clone());
                let calls = calls.join(" or ");
                let all = "id = 1 or id = 2 or id = 3 or id = 4";
                let sql = format!("select iff({all} or {calls}, 1, 0) from {Y}");
                assert_eq!(rows(&sql).unwrap(), ["1"; 4], "{count} {call}");
                let sql =
                    format!("select id from {Y} where id = 2 or id = 4 or {calls} order by id");
                assert_eq!(rows(&sql).unwrap(), ["2", "4"], "{count} {call}");
            }
        }
    }

    /// So that a subquery after it isn't run, which could fail.
    #[test]
    fn nothing_after_a_constant_is_planned() {
        let fails = format!("(select max(s::int) from {Y})");
        for value in [
            format!(
                "coalesce(coalesce(nullif(coalesce(nvl(ifnull(ifnull(2, 3), r), r), iff(q in (1, 2), 1, 2)), 1), {fails}), 0)"
            ),
            format!("nvl(nvl(nvl(nvl(null, nvl(null, 2)), q), r), {fails})"),
            format!(
                "nvl(nullif(nvl(nullif(nvl(nullif(nvl(nullif(2, 1), q), 1), r), 1), q), 1), {fails})"
            ),
            format!("nvl2(nvl(nvl(nvl(1, q), r), q), 2, {fails})"),
            // Only one conditional is left of the condition once the constants are folded.
            format!(
                "nvl2(case when iff(2.5 between 1 and 3, r, 2.5) > 1 then r else 2 end, 2, {fails})"
            ),
        ] {
            let sql = format!("select {value} from {Y}");
            assert_eq!(rows(&sql).unwrap(), ["2"; 4], "{sql}");
        }
    }

    /// A second value for the same row could be NULL.
    #[tokio::test]
    async fn a_volatile_argument_is_evaluated_once() {
        let ctx = crate::tests::empty_context();
        ctx.register_udf(datafusion::functions::math::random().as_ref().clone());
        let coin = "case when random() < 0.5 then i end";
        let nested = format!("coalesce(nvl(nvl({coin}, {coin}), {coin}), 7)");
        let sql = format!(
            "select {nested} is null n, count(*) c from \
             (select unnest(range(0, 1000)) i) group by 1"
        );
        let found = ctx.sql(&sql).await.unwrap().collect().await.unwrap();
        let found = arrow::util::pretty::pretty_format_batches(&found).unwrap();
        assert!(found.to_string().contains("| false | 1000 |"), "{found}");
    }
}
