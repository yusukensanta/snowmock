//! A long chain of fixed-point arithmetic is one call while it is optimized.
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
//! The steps can be of all operators that [`crate::arith`] plans. An operand in
//! brackets is one operand, with a chain of its own if it is long.

use std::fmt::Write as _;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, lit,
};

use crate::arith::{self, Fixed};
use crate::ltz::map_named;

/// The call that stands for a chain, with its operands as arguments.
pub(crate) const NAME: &str = "snowmock_arithmetic";

/// The fewest operators of a chain that becomes one call. Shorter ones take
/// some milliseconds, and the engine computes the constants they begin with.
const LONG: usize = 16;

/// One operation of a chain: on the result of the one before and an operand.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Step {
    func: Arc<ScalarUDF>,
    /// The type of its result.
    fixed: Fixed,
}

impl Step {
    /// The last two arguments of its call.
    fn type_args(&self) -> [ScalarValue; 2] {
        [self.fixed.0, self.fixed.1].map(|digits| ScalarValue::from(i64::from(digits)))
    }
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
pub(crate) fn fixed_type(call: &ScalarFunction) -> Option<Fixed> {
    Some(steps_of(call)?.last()?.fixed)
}

/// The operands of `call` by which a step divides, if it is a chain.
pub(crate) fn divisors(call: &ScalarFunction) -> Vec<usize> {
    let steps = steps_of(call).unwrap_or_default().iter().enumerate();
    steps
        .filter(|(_, step)| arith::fails_for_zero(step.func.name()))
        .map(|(at, _)| at + 1)
        .collect()
}

/// `plan` with each long chain as one call. The names stay, by which the nodes
/// above know the expressions.
pub(crate) fn joined(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        map_named(node, |e| {
            e.transform_down(|e| {
                Ok(if is_long(&e) {
                    Transformed::yes(one_call(e))
                } else {
                    Transformed::no(e)
                })
            })
        })
    })
    .map(|t| t.data)
}

/// Whether `expr` is a chain of [`LONG`] operators or more.
fn is_long(expr: &Expr) -> bool {
    let mut at = expr;
    for _ in 0..LONG {
        match at {
            Expr::ScalarFunction(call) if arith::call_type(call).is_some() => at = &call.args[0],
            _ => return false,
        }
    }
    true
}

/// The chain that `expr` ends, as one call.
fn one_call(mut expr: Expr) -> Expr {
    let mut steps = Vec::new();
    // The operands, the last one first.
    let mut args = Vec::new();
    loop {
        match expr {
            Expr::ScalarFunction(mut call) if let Some(fixed) = arith::call_type(&call) => {
                call.args.truncate(2);
                args.extend(call.args.pop());
                steps.push(Step {
                    func: call.func,
                    fixed,
                });
                expr = call.args.remove(0);
            }
            first => {
                args.push(first);
                break;
            }
        }
    }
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
                .fold(first, |left, (step, right)| {
                    let [precision, scale] = step.type_args().map(lit);
                    let args = vec![left, right, precision, scale];
                    Expr::ScalarFunction(ScalarFunction::new_udf(step.func, args))
                });
            Ok(Transformed::yes(nested))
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

    /// The name of the calls in each other.
    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let mut name = String::new();
        for step in self.steps.iter().rev() {
            write!(name, "{}(", step.func.name())?;
        }
        let mut args = args.iter();
        if let Some(first) = args.next() {
            arith::write_arg(&mut name, first)?;
        }
        for (step, arg) in self.steps.iter().zip(args) {
            name.push(',');
            arith::write_arg(&mut name, arg)?;
            for digits in step.type_args() {
                write!(name, ",{}", lit(digits).schema_name())?;
            }
            name.push(')');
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
        let ty = arith::decimal(last.fixed)?;
        Ok(Arc::new(Field::new(last.func.name(), ty, nullable)))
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
            let ty = arith::decimal(step.fixed)?;
            let result = Arc::new(Field::new(step.func.name(), ty, nullable));
            let digits = Arc::new(Field::new("", DataType::Int64, false));
            let [precision, scale] = step.type_args().map(ColumnarValue::Scalar);
            value = step.func.invoke_with_args(ScalarFunctionArgs {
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
