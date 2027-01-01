//! A long chain of arithmetic is one call while it is optimized.
//!
//! `a + b + c` is planned as a call in a call ([`crate::arith`]). The engine's
//! rules ask for the type of each call, and to answer the engine writes the
//! names of all calls inside, so their time grew with the cube of the chain's
//! length: 200 terms took seconds, 1,000 would have taken minutes (#893).
//!
//! So [`joined`] makes one call of a chain, with all its operands, once the
//! statement is planned and before the engine's rules see it. [`node_as_nested`]
//! gives the calls back when the rules are done. The plan that runs is the one
//! that a short chain has: each step has its own type and its own error, and an
//! operand is only read after the steps before it. Snowflake works in that order
//! too: in `a * a * s::INT` the product that is too large fails, not the text
//! (recorded 2026-12-27).
//!
//! A step on `FLOAT`s is one of the engine's own operators. Its operands become
//! `FLOAT`s here, as the engine's types would make them, and it gets the one `NaN`
//! of [`crate::nan`] when it is given back, as that has run by then (#342).
//!
//! The steps can be of all operators that [`crate::arith`] plans. An operand in
//! brackets is one operand, with a chain of its own if it is long.

use std::fmt::Write as _;
use std::sync::Arc;

use arrow::array::ArrayRef;
use arrow::compute::{cast, kernels::numeric};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::binary::BinaryTypeCoercer;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility, binary_expr, lit,
};

use crate::arith::{self, Fixed};
use crate::domains;
use crate::ltz::{input_schema, map_named};
use crate::nan;
use crate::typing::TypeOf as _;

/// The call that stands for a chain, with its operands as arguments.
const NAME: &str = "snowmock_arithmetic";

/// The fewest operators of a chain that becomes one call. Shorter ones take
/// some milliseconds, and the engine computes the constants they begin with.
const LONG: usize = 16;

/// One operation of a chain: on the result of the one before and an operand.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    /// A function of [`crate::arith`], with the type of its result.
    Fixed(Arc<ScalarUDF>, Fixed),
    /// An operator of the engine on two `FLOAT`s.
    Float {
        op: Operator,
        /// Whether its left side is a number of another type, the result of the step before.
        reads_fixed: bool,
    },
    /// The function of a `FLOAT`'s `%` ([`domains`]).
    Remainder(Arc<ScalarUDF>),
}

/// `value` without the cast that [`double`] puts around it.
fn read(value: &Expr) -> &Expr {
    match value {
        Expr::Cast(cast) if *cast.field.data_type() == DataType::Float64 => &cast.expr,
        value => value,
    }
}

/// `value` as a `FLOAT`, which has the same name.
fn double(value: Expr) -> Expr {
    Expr::Cast(Cast::new(Box::new(value), DataType::Float64))
}

impl Step {
    fn ty(&self) -> Result<DataType> {
        match self {
            Step::Fixed(_, fixed) => arith::decimal(*fixed),
            Step::Float { .. } | Step::Remainder(_) => Ok(DataType::Float64),
        }
    }

    /// `left` and `right` in the call or operation that this step stands for.
    fn nested(self, left: Expr, right: Expr) -> Expr {
        match self {
            Step::Fixed(func, fixed) => {
                let [precision, scale] = type_args(fixed).map(lit);
                let args = vec![left, right, precision, scale];
                Expr::ScalarFunction(ScalarFunction::new_udf(func, args))
            }
            Step::Float { op, reads_fixed } => {
                let left = if reads_fixed { double(left) } else { left };
                nan::one_of(binary_expr(left, op, right))
            }
            Step::Remainder(func) => {
                let args = vec![double(left), double(right)];
                Expr::ScalarFunction(ScalarFunction::new_udf(func, args))
            }
        }
    }
}

/// The last two arguments of a call with a result of this type.
fn type_args((precision, scale): Fixed) -> [ScalarValue; 2] {
    [precision, scale].map(|digits| ScalarValue::from(i64::from(digits)))
}

/// `snowmock_arithmetic(a, b, c, …)`, with a step for each operand but the first.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Chain {
    steps: Vec<Step>,
    signature: Signature,
}

fn steps_of(call: &ScalarFunction) -> Option<&[Step]> {
    let chain = call.func.inner().downcast_ref::<Chain>()?;
    Some(&chain.steps)
}

/// The type of `call`, if it is a chain.
pub(crate) fn type_of(call: &ScalarFunction) -> Option<DataType> {
    steps_of(call)?.last()?.ty().ok()
}

/// `plan` with each long chain as one call. The names stay, by which the nodes
/// above know the expressions.
pub(crate) fn joined(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let mut any = false;
        node.apply_expressions(|e| {
            any = any || e.exists(|e| Ok(is_long(e)))?;
            Ok(TreeNodeRecursion::Continue)
        })?;
        if !any {
            return Ok(Transformed::no(node));
        }
        let schema = input_schema(&node)?;
        map_named(node, |e| {
            e.transform_down(|e| {
                Ok(match steps_in(&e, &schema) {
                    Some(steps) => Transformed::yes(one_call(e, steps)),
                    None => Transformed::no(e),
                })
            })
        })
    })
    .map(|t| t.data)
}

/// The left operand of `expr`, if it can be a step of a chain.
fn before(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::ScalarFunction(call) if arith::call_type(call).is_some() => call.args.first(),
        Expr::ScalarFunction(call) if domains::is_modulo(call.name()) => {
            call.args.first().map(read)
        }
        Expr::BinaryExpr(b) if is_arithmetic(b.op) => Some(&b.left),
        _ => None,
    }
}

fn is_arithmetic(op: Operator) -> bool {
    use Operator::{Divide, Minus, Modulo, Multiply, Plus};
    matches!(op, Plus | Minus | Multiply | Divide | Modulo)
}

/// Whether `expr` has the form of a chain of [`LONG`] operators or more.
fn is_long(expr: &Expr) -> bool {
    std::iter::successors(Some(expr), |e| before(e))
        .nth(LONG)
        .is_some()
}

/// The steps of the long chain that `expr` ends, the last one first. `None` if there is
/// none, or too few of its last operations are on numbers: days are added to a date
/// with the engine's operator too.
fn steps_in(expr: &Expr, schema: &DFSchema) -> Option<Vec<Step>> {
    if !is_long(expr) {
        return None;
    }
    let mut parts: Vec<&Expr> = std::iter::successors(Some(expr), |e| before(e)).collect();
    let is_number = |ty: &DataType| ty.is_numeric() || ty.is_null();
    let mut left = parts.pop()?.type_of(schema).ok()?;
    if !is_number(&left) {
        return None;
    }
    let mut steps = Vec::new();
    for part in parts.into_iter().rev() {
        let step = match part {
            Expr::ScalarFunction(call) if domains::is_modulo(call.name()) => {
                let right = call.args.get(1)?.type_of(schema).ok()?;
                if !is_number(&left) || !is_number(&right) {
                    return None;
                }
                Step::Remainder(Arc::clone(&call.func))
            }
            Expr::ScalarFunction(call) => {
                Step::Fixed(Arc::clone(&call.func), arith::call_type(call)?)
            }
            Expr::BinaryExpr(b) => {
                let right = b.right.type_of(schema).ok()?;
                let double = [&left, &right].contains(&&DataType::Float64);
                if !double || !is_number(&left) || !is_number(&right) {
                    // What is above starts a chain of its own.
                    left = BinaryTypeCoercer::new(&left, &b.op, &right)
                        .get_result_type()
                        .ok()?;
                    steps.clear();
                    continue;
                }
                Step::Float {
                    op: b.op,
                    reads_fixed: matches!(steps.last(), Some(Step::Fixed(..))),
                }
            }
            _ => return None,
        };
        left = step.ty().ok()?;
        steps.push(step);
    }
    steps.reverse();
    (steps.len() >= LONG).then_some(steps)
}

/// The chain that `expr` ends, which has these `steps`, the last one first, as one call.
fn one_call(mut expr: Expr, mut steps: Vec<Step>) -> Expr {
    // The operands, the last one first.
    let mut args = Vec::new();
    // Every operand of a step on `FLOAT`s is made one, also one that is already: the type
    // of a column can still change, as that of a set operation does.
    for step in &steps {
        let (left, right) = match expr {
            Expr::ScalarFunction(mut call) => {
                call.args.truncate(2);
                let right = call.args.pop().unwrap_or_default();
                (call.args.pop().unwrap_or_default(), right)
            }
            Expr::BinaryExpr(b) => (*b.left, *b.right),
            other => (other, Expr::default()),
        };
        args.push(match step {
            Step::Fixed(..) => right,
            Step::Float { .. } => double(right),
            Step::Remainder(_) => read(&right).clone(),
        });
        expr = match step {
            Step::Remainder(_) => read(&left).clone(),
            _ => left,
        };
    }
    args.push(match steps.last() {
        Some(Step::Float { .. }) => double(expr),
        _ => expr,
    });
    steps.reverse();
    args.reverse();
    let chain = Chain {
        steps,
        signature: Signature::variadic_any(Volatility::Immutable),
    };
    ScalarUDF::from(chain).call(args)
}

/// `node` with the calls that [`joined`] took away. A scan only prunes with its
/// filters, and tells nothing from a call in one, so there they stay away.
pub(crate) fn node_as_nested(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    if matches!(node, LogicalPlan::TableScan(_)) {
        return Ok(Transformed::no(node));
    }
    let mut any = false;
    node.apply_expressions(|e| {
        any = any || has_chain(e)?;
        Ok(TreeNodeRecursion::Continue)
    })?;
    if !any {
        return Ok(Transformed::no(node));
    }
    map_named(node, as_nested)
}

/// Whether there is a call of [`joined`] in `expr`.
pub(crate) fn has_chain(expr: &Expr) -> Result<bool> {
    expr.exists(|e| Ok(matches!(e, Expr::ScalarFunction(call) if steps_of(call).is_some())))
}

/// `expr` with the calls that [`joined`] took away.
pub(crate) fn as_nested(expr: Expr) -> Result<Transformed<Expr>> {
    expr.transform_up(|e| match e {
        Expr::ScalarFunction(call) if let Some(steps) = steps_of(&call).map(<[Step]>::to_vec) => {
            let mut args = call.args.into_iter();
            let Some(first) = args.next() else {
                return internal_err!("{NAME} takes arguments");
            };
            let nested = steps
                .into_iter()
                .zip(args)
                .fold(first, |left, (step, right)| step.nested(left, right));
            Ok(Transformed::yes(nested))
        }
        e => Ok(Transformed::no(e)),
    })
}

/// `expr` without the casts of a `FLOAT` to one that [`joined`] makes, for a pass that
/// counts what is in an expression.
pub(crate) fn without_casts(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_up(|e| match e {
        Expr::Cast(cast)
            if *cast.field.data_type() == DataType::Float64
                && cast.expr.type_of(schema)? == DataType::Float64 =>
        {
            Ok(Transformed::yes(*cast.expr))
        }
        e => Ok(Transformed::no(e)),
    })
}

impl ScalarUDFImpl for Chain {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    /// The name of the calls and operations in each other.
    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let mut name = String::new();
        for step in self.steps.iter().rev() {
            if let Step::Fixed(func, _) | Step::Remainder(func) = step {
                write!(name, "{}(", func.name())?;
            }
        }
        let mut args = args.iter();
        if let Some(first) = args.next() {
            arith::write_arg(&mut name, first)?;
        }
        for (step, arg) in self.steps.iter().zip(args) {
            match step {
                Step::Fixed(_, fixed) => {
                    name.push(',');
                    arith::write_arg(&mut name, arg)?;
                    for digits in type_args(*fixed) {
                        write!(name, ",{}", lit(digits).schema_name())?;
                    }
                    name.push(')');
                }
                Step::Remainder(_) => {
                    name.push(',');
                    arith::write_arg(&mut name, arg)?;
                    name.push(')');
                }
                Step::Float { op, .. } => {
                    write!(name, " {op} ")?;
                    arith::write_arg(&mut name, arg)?;
                }
            }
        }
        Ok(name)
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(last) = self.steps.last() else {
            return internal_err!("{NAME} has a step");
        };
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(NAME, last.ty()?, nullable)))
    }

    /// A `NULL` in an operation on `FLOAT`s makes the chain `NULL`, whatever the other
    /// operands are: the engine does so with its operators, and doesn't evaluate them.
    fn simplify(&self, args: Vec<Expr>, _: &SimplifyContext) -> Result<ExprSimplifyResult> {
        let is_double =
            |step: Option<&Step>| matches!(step, Some(Step::Float { .. } | Step::Remainder(_)));
        // The first operand is of the first step too.
        let is_null = args.iter().enumerate().any(|(at, arg)| {
            is_double(self.steps.get(at.saturating_sub(1)))
                && arg.as_literal().is_some_and(ScalarValue::is_null)
        });
        Ok(if is_null {
            ExprSimplifyResult::Simplified(lit(ScalarValue::Float64(None)))
        } else {
            ExprSimplifyResult::Original(args)
        })
    }

    /// The engine computes constants with it. Rows get the calls that
    /// [`node_as_nested`] gives back.
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let mut operands = args.args.into_iter().zip(args.arg_fields);
        let Some((mut value, mut field)) = operands.next() else {
            return internal_err!("{NAME} takes arguments");
        };
        for (step, (right, right_field)) in self.steps.iter().zip(operands) {
            let nullable = field.is_nullable() || right_field.is_nullable();
            let result = Arc::new(Field::new(NAME, step.ty()?, nullable));
            let (func, fixed) = match step {
                Step::Fixed(func, fixed) => (func, *fixed),
                Step::Float { op, .. } => {
                    value = computed(*op, value, right, args.number_rows)?;
                    field = result;
                    continue;
                }
                Step::Remainder(func) => {
                    let double = |value: ColumnarValue| value.cast_to(&DataType::Float64, None);
                    let arg = Arc::new(Field::new("", DataType::Float64, result.is_nullable()));
                    value = func.invoke_with_args(ScalarFunctionArgs {
                        args: vec![double(value)?, double(right)?],
                        arg_fields: vec![Arc::clone(&arg), arg],
                        number_rows: args.number_rows,
                        return_field: Arc::clone(&result),
                        config_options: Arc::clone(&args.config_options),
                    })?;
                    field = result;
                    continue;
                }
            };
            let digits = Arc::new(Field::new("", DataType::Int64, false));
            let [precision, scale] = type_args(fixed).map(ColumnarValue::Scalar);
            value = func.invoke_with_args(ScalarFunctionArgs {
                args: vec![value, right, precision, scale],
                arg_fields: vec![field, right_field, Arc::clone(&digits), digits],
                number_rows: args.number_rows,
                return_field: Arc::clone(&result),
                config_options: Arc::clone(&args.config_options),
            })?;
            field = result;
        }
        Ok(value)
    }
}

/// `left op right` on `FLOAT`s, with one `NaN`.
fn computed(
    op: Operator,
    left: ColumnarValue,
    right: ColumnarValue,
    rows: usize,
) -> Result<ColumnarValue> {
    let is_scalar = matches!(
        (&left, &right),
        (ColumnarValue::Scalar(_), ColumnarValue::Scalar(_))
    );
    let rows = if is_scalar { 1 } else { rows };
    let read = |v: ColumnarValue| -> Result<ArrayRef> {
        Ok(cast(&v.into_array(rows)?, &DataType::Float64)?)
    };
    let (left, right) = (read(left)?, read(right)?);
    let result = match op {
        Operator::Plus => numeric::add(&left, &right),
        Operator::Minus => numeric::sub(&left, &right),
        Operator::Multiply => numeric::mul(&left, &right),
        Operator::Divide => numeric::div(&left, &right),
        Operator::Modulo => numeric::rem(&left, &right),
        _ => return internal_err!("{op} in a chain of arithmetic"),
    };
    let result = nan::one(&result?);
    Ok(if is_scalar {
        ColumnarValue::Scalar(ScalarValue::try_from_array(&result, 0)?)
    } else {
        ColumnarValue::Array(result)
    })
}
