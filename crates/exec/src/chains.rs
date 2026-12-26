//! The `AND`s and `OR`s inside other expressions, kept as written while a plan is optimized.
//!
//! In `IFF((k = 'a' AND LN(x) > 0) OR (k = 'b' AND LN(x) > 0), 1, 0)` Snowflake reads the
//! logarithm only where `k` is `'a'` or `'b'` (recorded, #384). The engine's simplifier
//! takes a condition that stands on both sides of an `OR` out of it, in front of what
//! guards it, and leaves out the first of two equal ones. So before it runs, [`KeepChains`]
//! makes a call of each `AND` and `OR` with a side that can fail after another side. The
//! engine doesn't look into a call. Once the plan is optimized [`as_written`] gives the
//! operators back, and [`crate::inside`] evaluates their sides in order.
//!
//! The `AND`s and `OR`s that the condition of a filter or a join starts with stay as they
//! are: they belong to [`crate::guard`], and tables are pruned with them. Only what stands
//! twice in one of them is left out here, the later one, before the engine leaves out the first.

use std::collections::HashSet;
use std::sync::Arc;

use arrow::array::{Array, AsArray, BooleanArray};
use arrow::compute::{and_kleene, or_kleene, prep_null_mask_filter};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion, TreeNodeRewriter};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::Case;
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, binary_expr,
};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

use crate::guard::{EARLY, can_fail};
use crate::iff;
use crate::lazy::{has_conditions, hidden, shown};
use crate::long::{LONG, balanced};
use crate::ltz::{input_schema, map_named};

/// The calls that stand for an `AND` and an `OR`, with its sides as arguments.
pub(crate) const AND: &str = "snowmock_and";
pub(crate) const OR: &str = "snowmock_or";

/// A chain in the condition of a `CASE` or `IFF`, where it only counts whether it is true. The
/// calls are never NULL, so where the engine moves one to a column of its own because it
/// stands twice in the condition, a NULL still ends an `AND`.
pub(crate) const AND_IS_TRUE: &str = "snowmock_and_is_true";
pub(crate) const OR_IS_TRUE: &str = "snowmock_or_is_true";

/// The operator that `expr` stands for, if it is a call of [`Chain`].
pub(crate) fn operator(expr: &Expr) -> Option<Operator> {
    match expr {
        Expr::ScalarFunction(f) => match f.func.name() {
            AND | AND_IS_TRUE => Some(Operator::And),
            OR | OR_IS_TRUE => Some(Operator::Or),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `name` is one of a [`Chain`].
pub(crate) fn is_name(name: &str) -> bool {
    [AND, OR, AND_IS_TRUE, OR_IS_TRUE].contains(&name)
}

fn is_chain(expr: &Expr) -> bool {
    operator(expr).is_some()
}

fn and_or(expr: &Expr) -> Option<Operator> {
    match expr {
        Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or) => Some(b.op),
        _ => None,
    }
}

/// See the module's description.
#[derive(Debug)]
pub(crate) struct KeepChains;

impl OptimizerRule for KeepChains {
    fn name(&self) -> &'static str {
        "snowmock_keep_chains"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::BottomUp)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        // A scan has a copy of its filter's conditions, and must have the same form of them.
        let is_condition = matches!(
            plan,
            LogicalPlan::Filter(_) | LogicalPlan::Join(_) | LogicalPlan::TableScan(_)
        );
        let mut any = false;
        plan.apply_expressions(|e| {
            any |= (is_condition && and_or(e).is_some()) || has_conditions(e, is_condition)?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        if !any {
            return Ok(Transformed::no(plan));
        }
        let schema = input_schema(&plan)?;
        map_named(plan, |e| {
            e.rewrite(&mut Keep {
                schema: &schema,
                is_condition,
                open: Vec::new(),
            })
        })
    }
}

/// What an expression that [`Keep`] is in is to it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// An `AND` or `OR` that a filter's condition starts with, or a `NOT` before one.
    Start(Option<Operator>),
    /// Any other `AND` or `OR`.
    Chain(Operator),
    Other,
}

/// Makes the calls in one expression, from the inside out, and reads each side once.
struct Keep<'a> {
    schema: &'a DFSchema,
    is_condition: bool,
    /// The expressions around the current one, each with whether the sides of its chain
    /// that have been read can fail.
    open: Vec<(Kind, Vec<bool>)>,
}

impl TreeNodeRewriter for Keep<'_> {
    type Node = Expr;

    fn f_down(&mut self, expr: Expr) -> Result<Transformed<Expr>> {
        let starts = match self.open.last() {
            Some((around, _)) => matches!(around, Kind::Start(_)),
            None => self.is_condition,
        };
        let kind = match and_or(&expr) {
            Some(op) if starts => Kind::Start(Some(op)),
            Some(op) => Kind::Chain(op),
            None if starts && matches!(expr, Expr::Not(_)) => Kind::Start(None),
            None => Kind::Other,
        };
        self.open.push((kind, Vec::new()));
        // A copy of a condition below a join doesn't fail.
        let tnr = match &expr {
            Expr::ScalarFunction(f) if f.func.name() == EARLY => TreeNodeRecursion::Jump,
            _ => TreeNodeRecursion::Continue,
        };
        Ok(Transformed::new(expr, false, tnr))
    }

    fn f_up(&mut self, expr: Expr) -> Result<Transformed<Expr>> {
        let Some((kind, mut fail)) = self.open.pop() else {
            return internal_err!("an expression has no start");
        };
        let around = self.open.last_mut();
        let op = match kind {
            Kind::Start(Some(op)) if around.as_ref().is_none_or(|(around, _)| *around != kind) => {
                return Ok(without_repeated(expr, op));
            }
            Kind::Start(_) => return Ok(Transformed::no(expr)),
            Kind::Other => {
                if let Some((Kind::Chain(_), sides)) = around {
                    sides.push(expr.exists(|e| Ok(is_chain(e)))? || can_fail(&expr, self.schema));
                }
                return Ok(if let Expr::Case(case) = expr {
                    with_conditions(case)
                } else {
                    Transformed::no(expr)
                });
            }
            Kind::Chain(op) => op,
        };
        match around {
            // A part of the same chain.
            Some((Kind::Chain(o), sides)) if *o == op => {
                if sides.is_empty() {
                    *sides = fail;
                } else {
                    sides.append(&mut fail);
                }
                return Ok(Transformed::no(expr));
            }
            Some((Kind::Chain(_), sides)) => sides.push(fail.contains(&true)),
            _ => {}
        }
        if !fail.iter().skip(1).any(|fails| *fails) {
            return Ok(Transformed::no(expr));
        }
        // One that can fail with those behind it that can't, which the engine simplifies.
        let mut steps: Vec<Vec<Expr>> = Vec::new();
        for (side, fails) in without_decided(sides_of(expr, op).into_iter().zip(fail), op) {
            match steps.last_mut() {
                Some(step) if !fails => step.push(side),
                _ => steps.push(vec![side]),
            }
        }
        let mut args: Vec<_> = steps.into_iter().filter_map(|s| joined(s, op)).collect();
        if args.len() == 1 {
            return Ok(Transformed::yes(args.remove(0)));
        }
        let call = ScalarUDF::from(Chain::new(op, false)).call(args);
        Ok(Transformed::yes(call))
    }
}

/// `case` with the calls that its conditions start with as those that are never NULL.
fn with_conditions(mut case: Case) -> Transformed<Expr> {
    let mut any = false;
    if case.expr.is_none() {
        for (when, _) in &mut case.when_then_expr {
            any |= only_true(when);
        }
    }
    Transformed::new_transformed(Expr::Case(case), any)
}

/// Makes the calls in `condition` of which it only counts whether they are true ones that
/// are never NULL. Whether there was one.
fn only_true(condition: &mut Expr) -> bool {
    match condition {
        Expr::ScalarFunction(f) => {
            let (is_call, chain) = match f.func.name() {
                AND => (true, Some(Operator::And)),
                OR => (true, Some(Operator::Or)),
                iff::CONDITION => (true, None),
                _ => (false, None),
            };
            if !is_call {
                return false;
            }
            let mut any = chain.is_some();
            for arg in &mut f.args {
                any |= only_true(arg);
            }
            if let Some(op) = chain {
                f.func = Arc::new(ScalarUDF::from(Chain::new(op, true)));
            }
            any
        }
        Expr::BinaryExpr(b) => match b.op {
            Operator::And | Operator::Or => only_true(&mut b.left) | only_true(&mut b.right),
            Operator::IsNotDistinctFrom
                if b.right.as_literal() == Some(&ScalarValue::from(true)) =>
            {
                only_true(&mut b.left)
            }
            _ => false,
        },
        _ => false,
    }
}

/// `expr`, sides joined by `op`, without those that are the same as one before. A long one
/// is [`crate::long`]'s.
fn without_repeated(expr: Expr, op: Operator) -> Transformed<Expr> {
    let mut sides = Vec::new();
    let mut open = vec![&expr];
    while let Some(expr) = open.pop() {
        match expr {
            Expr::BinaryExpr(b) if b.op == op => open.extend([&*b.right, &*b.left]),
            side => sides.push(side),
        }
    }
    let count = sides.len();
    if count >= LONG {
        return Transformed::no(expr);
    }
    let mut seen = HashSet::new();
    sides.retain(|side| side.is_volatile() || seen.insert(plain_form(side)));
    if sides.len() == count {
        return Transformed::no(expr);
    }
    let sides = sides.into_iter().cloned().collect();
    joined(sides, op).map_or_else(|| Transformed::no(expr), Transformed::yes)
}

/// `sides`, joined by `op`, without those that change nothing after one before them: the
/// same again, and in `c AND (c OR x)` the `OR`. The engine doesn't find these in a call, and
/// subqueries on each other that use a flag twice would double the plan each time.
fn without_decided(
    sides: impl Iterator<Item = (Expr, bool)>,
    op: Operator,
) -> impl Iterator<Item = (Expr, bool)> {
    let other = if op == Operator::And {
        Operator::Or
    } else {
        Operator::And
    };
    let mut seen = HashSet::new();
    sides.filter(move |(side, _)| {
        let whole = plain_form(side);
        if seen.contains(&whole)
            || parts_of(side, other).any(|part| seen.contains(&plain_form(part)))
        {
            return false;
        }
        if !side.is_volatile() {
            seen.insert(whole);
        }
        true
    })
}

/// The sides of nested `op`s and of the calls that stand for them.
fn parts_of(expr: &Expr, op: Operator) -> impl Iterator<Item = &Expr> {
    let mut open = vec![expr];
    std::iter::from_fn(move || {
        loop {
            match open.pop()? {
                Expr::BinaryExpr(b) if b.op == op => open.extend([&*b.right, &*b.left]),
                call @ Expr::ScalarFunction(f) if operator(call) == Some(op) => {
                    open.extend(f.args.iter().rev());
                }
                part => return Some(part),
            }
        }
    })
}

/// What is the same for two comparisons that the engine makes the same: `1 < x` and
/// `NOT x <= 1` are `x > 1`.
fn plain_form(condition: &Expr) -> Expr {
    match condition {
        Expr::Not(e) => match plain_form(e) {
            Expr::BinaryExpr(b) if let Some(op) = b.op.negate() => {
                binary_expr(*b.left, op, *b.right)
            }
            e => Expr::Not(Box::new(e)),
        },
        Expr::BinaryExpr(b)
            if b.left.as_literal().is_some()
                && let Some(op) = b.op.swap() =>
        {
            binary_expr(b.right.as_ref().clone(), op, b.left.as_ref().clone())
        }
        e => e.clone(),
    }
}

/// The sides of nested `op`s, in order.
fn sides_of(expr: Expr, op: Operator) -> Vec<Expr> {
    let mut sides = Vec::new();
    let mut open = vec![expr];
    while let Some(expr) = open.pop() {
        match expr {
            Expr::BinaryExpr(b) if b.op == op => open.extend([*b.right, *b.left]),
            side => sides.push(side),
        }
    }
    sides
}

/// `sides` joined by `op`, many of them in halves.
fn joined(sides: Vec<Expr>, op: Operator) -> Option<Expr> {
    if sides.len() < LONG {
        return sides
            .into_iter()
            .reduce(|left, right| binary_expr(left, op, right));
    }
    balanced(sides, op)
}

/// The `AND` or `OR` that `expr` stands for, or `expr` itself.
fn written(expr: Expr) -> Result<Transformed<Expr>> {
    let Some(op) = operator(&expr) else {
        return Ok(Transformed::no(expr));
    };
    match expr {
        Expr::ScalarFunction(f) => match (joined(f.args, op), f.func.name()) {
            (Some(joined), AND_IS_TRUE | OR_IS_TRUE) => Ok(Transformed::yes(hidden(joined))),
            (Some(joined), _) => Ok(Transformed::yes(joined)),
            (None, _) => internal_err!("{} has no arguments", f.func.name()),
        },
        expr => Ok(Transformed::no(expr)),
    }
}

/// `expr` with the operators in place of the calls.
pub(crate) fn as_written(expr: Expr) -> Result<Transformed<Expr>> {
    expr.transform_up(written)
}

/// [`as_written`] for all expressions of `node`, not of those below it.
pub(crate) fn node_as_written(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    let mut any = false;
    node.apply_expressions(|e| {
        any |= e.exists(|e| Ok(is_chain(e)))?;
        Ok(TreeNodeRecursion::Continue)
    })?;
    if any {
        map_named(node, as_written)
    } else {
        Ok(Transformed::no(node))
    }
}

/// `condition`, of a filter, with the operators in place of the calls that it starts with, also
/// below a `NOT`. The engine has them there when the filter reads a condition from a select list.
pub(crate) fn start_as_written(condition: Expr) -> Result<Transformed<Expr>> {
    opened(condition, true)
}

/// [`start_as_written`]. `null_is_false` is whether NULL is as good as false, as it is where
/// no `NOT` is around.
fn opened(condition: Expr, null_is_false: bool) -> Result<Transformed<Expr>> {
    condition.transform_down(|e| {
        if and_or(&e).is_some() {
            return Ok(Transformed::no(e));
        }
        if let Expr::Not(e) = e {
            let e = opened(*e, false)?.update_data(|e| Expr::Not(Box::new(e)));
            return Ok(Transformed::new(
                e.data,
                e.transformed,
                TreeNodeRecursion::Jump,
            ));
        }
        let mut e = written(e)?;
        if e.transformed {
            let is_chain = and_or(shown(&e.data)).is_some();
            if let Expr::BinaryExpr(b) = &mut e.data
                && b.op == Operator::IsNotDistinctFrom
                && is_chain
                && null_is_false
            {
                e.data = std::mem::take(b.left.as_mut());
            }
        } else {
            e.tnr = TreeNodeRecursion::Jump;
        }
        Ok(e)
    })
}

/// See [`AND`] and [`OR`].
#[derive(Debug, PartialEq, Eq, Hash)]
struct Chain {
    op: Operator,
    /// Whether it is false where the operator is NULL.
    is_true: bool,
    signature: Signature,
}

impl Chain {
    fn new(op: Operator, is_true: bool) -> Self {
        Self {
            op,
            is_true,
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for Chain {
    fn name(&self) -> &'static str {
        match (self.op, self.is_true) {
            (Operator::Or, false) => OR,
            (Operator::Or, true) => OR_IS_TRUE,
            (_, false) => AND,
            (_, true) => AND_IS_TRUE,
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = !self.is_true && args.arg_fields.iter().any(|f| f.is_nullable());
        let field = Field::new(self.name(), DataType::Boolean, nullable);
        Ok(Arc::new(field))
    }

    fn short_circuits(&self) -> bool {
        true
    }

    fn conditional_arguments<'a>(
        &self,
        args: &'a [Expr],
    ) -> Option<(Vec<&'a Expr>, Vec<&'a Expr>)> {
        Some((args.iter().take(1).collect(), args.iter().skip(1).collect()))
    }

    /// Without the constants, as the engine does it for the operators.
    fn simplify(&self, mut args: Vec<Expr>, _: &SimplifyContext) -> Result<ExprSimplifyResult> {
        let constant = |value: bool| Expr::Literal(ScalarValue::from(value), None);
        let (decides, other) = (
            constant(self.op == Operator::Or),
            constant(self.op != Operator::Or),
        );
        if args.contains(&decides) {
            return Ok(ExprSimplifyResult::Simplified(decides));
        }
        let given = args.len();
        args.retain(|arg| *arg != other);
        Ok(match args.len() {
            0 => ExprSimplifyResult::Simplified(other),
            1 if self.is_true => ExprSimplifyResult::Simplified(hidden(args.remove(0))),
            1 => ExprSimplifyResult::Simplified(args.remove(0)),
            left if left == given => ExprSimplifyResult::Original(args),
            _ => ExprSimplifyResult::Simplified(
                ScalarUDF::from(Self::new(self.op, self.is_true)).call(args),
            ),
        })
    }

    /// Only for constants.
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let is_or = self.op == Operator::Or;
        let mut result = BooleanArray::from(vec![!is_or; args.number_rows]);
        for arg in args.args {
            let arg = arg.cast_to(&DataType::Boolean, None)?;
            let side = arg.into_array(args.number_rows)?;
            let combine = if is_or { or_kleene } else { and_kleene };
            result = combine(&result, side.as_boolean())?;
        }
        if self.is_true && result.null_count() > 0 {
            result = prep_null_mask_filter(&result);
        }
        if result.len() == 1 {
            let value = ScalarValue::try_from_array(&result, 0)?;
            return Ok(ColumnarValue::Scalar(value));
        }
        Ok(ColumnarValue::Array(Arc::new(result)))
    }
}
