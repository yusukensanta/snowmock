//! Functions of numbers that fail where they have no value.
//!
//! `LN(0)`, `LOG(1, 5)`, `ACOS(2)` or `POWER(-8, 0.5)` is an error on Snowflake
//! (recorded, #384), where the engine gives an infinity or a NaN. A `NaN`
//! argument gives `NaN`, and a result that is infinite at the edge of the domain
//! or too large (`ATANH(1)`, `POWER(0, -1)`) is no error.
//!
//! A call fails only for the rows that it is evaluated on, so `IFF`, `CASE` and
//! the conditions of a `WHERE` guard it as they guard a conversion
//! ([`crate::guard`]). For the copy of a condition that runs early, [`tried`]
//! gives the form of a function that is NULL where the function fails.

use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, Decimal128Array, PrimitiveArray};
use arrow::compute::{try_binary, try_unary};
use arrow::datatypes::{ArrowPrimitiveType, DataType, Field, FieldRef, Float64Type, Int64Type};
use datafusion::common::{DFSchema, plan_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, Volatility,
};
use snowmock_core::SfError;

use crate::int_args::{format_g, sf};
use crate::{args, arith};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    Ln,
    Log,
    Acos,
    Asin,
    Acosh,
    Atanh,
    Sqrt,
    Power,
    Factorial,
    /// `/` and `%` of a `FLOAT`, which [`crate::arith`] plans.
    Divide,
    /// `DIV0` of a `FLOAT`: 0 for a divisor of 0.
    Div0,
    Modulo,
}

/// Each function, its engine name and that of its [`tried`] form.
const NAMES: [(Op, &str, &str); 12] = [
    (Op::Ln, "ln", "snowmock_try_ln"),
    (Op::Log, "log", "snowmock_try_log"),
    (Op::Acos, "acos", "snowmock_try_acos"),
    (Op::Asin, "asin", "snowmock_try_asin"),
    (Op::Acosh, "acosh", "snowmock_try_acosh"),
    (Op::Atanh, "atanh", "snowmock_try_atanh"),
    (Op::Sqrt, "sqrt", "snowmock_try_sqrt"),
    (Op::Power, "power", "snowmock_try_power"),
    (Op::Factorial, "factorial", "snowmock_try_factorial"),
    (
        Op::Divide,
        "snowmock_float_divide",
        "snowmock_try_float_divide",
    ),
    (Op::Div0, "snowmock_float_div0", "snowmock_try_float_div0"),
    (
        Op::Modulo,
        "snowmock_float_modulo",
        "snowmock_try_float_modulo",
    ),
];

/// The division `left op right` of numbers as a `FLOAT`. That of `/` and `%` fails for a zero
/// divisor.
pub(crate) fn float_division(op: arith::Op, left: Expr, right: Expr) -> Expr {
    let op = match op {
        arith::Op::Modulo => Op::Modulo,
        arith::Op::Div0 => Op::Div0,
        _ => Op::Divide,
    };
    let read = |e: Expr| Expr::Cast(Cast::new(Box::new(e), DataType::Float64));
    ScalarUDF::from(Checked::new(op, false)).call(vec![read(left), read(right)])
}

/// Whether `name` is the function of a `FLOAT`'s `%`.
pub(crate) fn is_modulo(name: &str) -> bool {
    NAMES
        .iter()
        .any(|(op, n, _)| *op == Op::Modulo && *n == name)
}

/// The functions, to register in place of the engine's.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    NAMES
        .into_iter()
        .map(|(op, ..)| ScalarUDF::from(Checked::new(op, false)))
}

/// Whether `name` is one of these functions.
pub(crate) fn is_one(name: &str) -> bool {
    NAMES.iter().any(|(_, n, _)| *n == name)
}

/// Whether `name` is the [`tried`] form of one.
pub(crate) fn is_tried(name: &str) -> bool {
    NAMES.iter().any(|(_, _, n)| *n == name)
}

/// The function `name` with NULL in place of an error.
pub(crate) fn tried(name: &str) -> Option<ScalarUDF> {
    let (op, ..) = NAMES.into_iter().find(|(_, n, _)| *n == name)?;
    Some(ScalarUDF::from(Checked::new(op, true)))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Checked {
    op: Op,
    /// Whether it gives NULL in place of an error.
    tries: bool,
    aliases: Vec<String>,
    signature: Signature,
}

impl Checked {
    fn new(op: Op, tries: bool) -> Self {
        let aliases = if op == Op::Power && !tries {
            vec!["pow".into()]
        } else {
            Vec::new()
        };
        Self {
            op,
            tries,
            aliases,
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }

    fn unary<T: ArrowPrimitiveType>(
        &self,
        arg: &ArrayRef,
        of: impl Fn(T::Native) -> Result<T::Native>,
    ) -> Result<ArrayRef> {
        let arg = arg.as_primitive::<T>();
        let result: PrimitiveArray<T> = if self.tries {
            arg.unary_opt(|x| of(x).ok())
        } else {
            try_unary(arg, |x| of(x).map_err(DataFusionError::into))?
        };
        Ok(Arc::new(result))
    }

    fn factorials(&self, arg: &ArrayRef) -> Result<ArrayRef> {
        let arg = arg.as_primitive::<Int64Type>();
        let result: Decimal128Array = if self.tries {
            arg.unary_opt(|x| factorial(x).ok())
        } else {
            try_unary(arg, |x| factorial(x).map_err(DataFusionError::into))?
        };
        let result = result.with_precision_and_scale(FACTORIAL_DIGITS, 0)?;
        Ok(Arc::new(result))
    }

    fn binary(
        &self,
        left: &ArrayRef,
        right: &ArrayRef,
        of: impl Fn(f64, f64) -> Result<f64>,
    ) -> Result<ArrayRef> {
        let left = left.as_primitive::<Float64Type>();
        let right = right.as_primitive::<Float64Type>();
        let result: PrimitiveArray<Float64Type> = if self.tries {
            let pairs = left.iter().zip(right);
            pairs.map(|(l, r)| of(l?, r?).ok()).collect()
        } else {
            try_binary(left, right, |l, r| of(l, r).map_err(DataFusionError::into))?
        };
        Ok(Arc::new(result))
    }
}

/// `value`, or `code` naming the `call` if `x` isn't in the `domain`.
fn within(
    domain: bool,
    value: f64,
    (code, state): (&str, &str),
    call: impl Fn() -> String,
) -> Result<f64> {
    if domain {
        return Ok(value);
    }
    let message = format!("Invalid floating point operation: {}", call());
    Err(sf(SfError::new(code, state, message)))
}

const LOGARITHM: (&str, &str) = ("100043", "2201E");
const FUNCTION: (&str, &str) = ("100044", "22P01");
const POWER: (&str, &str) = ("100053", "2201F");

fn ln(x: f64) -> Result<f64> {
    let known = x > 0.0 || x.is_nan();
    within(known, x.ln(), LOGARITHM, || {
        format!("log(e,{})", format_g(x))
    })
}

#[allow(clippy::float_cmp)] // The base 1 itself has no logarithms.
fn log(base: f64, x: f64) -> Result<f64> {
    let known = (base > 0.0 && base != 1.0 || base.is_nan()) && (x > 0.0 || x.is_nan());
    within(known, x.log(base), LOGARITHM, || {
        format!("log({},{})", format_g(base), format_g(x))
    })
}

fn power(base: f64, exponent: f64) -> Result<f64> {
    let value = base.powf(exponent);
    let known = !value.is_nan() || base.is_nan() || exponent.is_nan();
    within(known, value, POWER, || {
        format!("pow({}, {})", format_g(base), format_g(exponent))
    })
}

/// `value` unless the `divisor` is zero, whatever is divided (recorded 2026-12-26).
fn divided(divisor: f64, value: f64) -> Result<f64> {
    if divisor == 0.0 {
        let message = "Division by zero";
        return Err(sf(SfError::new("100051", "22012", message)));
    }
    Ok(value)
}

fn modulo(left: f64, right: f64) -> Result<f64> {
    // Snowflake takes the whole quotient, as a `FLOAT` has it, from `left`. Rust's
    // `%` is exact instead: `1.0 % 0.1` is 0 there and 0.09999999999999995 here.
    // An infinite `right` gives `NaN` either way (recorded 2027-01-01).
    let value = left - (left / right).trunc() * right;
    // `inf - inf` has the sign bit set, and every `NaN` is one here (`nan.rs`).
    let value = if value.is_nan() { f64::NAN } else { value };
    divided(right, value)
}

/// Digits of `FACTORIAL`'s result: 33! has 37.
const FACTORIAL_DIGITS: u8 = 37;

fn factorial(n: i64) -> Result<i128> {
    let reason = match n {
        ..0 => format!("Input of factorial function can't be negative. {n} is invalid."),
        0..=33 => return Ok((1..=i128::from(n)).product()),
        _ => format!("{n} is too large for factorial function."),
    };
    let message = format!("Numeric value is out of range, error: {reason}");
    Err(sf(SfError::new("100045", "22003", message)))
}

impl ScalarUDFImpl for Checked {
    fn name(&self) -> &str {
        let found = NAMES.iter().find(|(op, ..)| *op == self.op);
        found.map_or("", |(_, name, tried)| if self.tries { tried } else { name })
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let arity = if matches!(
            self.op,
            Op::Log | Op::Power | Op::Divide | Op::Div0 | Op::Modulo
        ) {
            2
        } else {
            1
        };
        let known = |ty: &DataType| ty.is_numeric() || ty.is_string() || ty.is_null();
        if types.len() != arity || !types.iter().all(known) {
            return plan_err!("{} of {types:?}", self.name().to_uppercase());
        }
        let ty = if self.op == Op::Factorial {
            DataType::Int64
        } else {
            DataType::Float64
        };
        Ok(vec![ty; arity])
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(if self.op == Op::Factorial {
            DataType::Decimal128(FACTORIAL_DIGITS, 0)
        } else {
            DataType::Float64
        })
    }

    /// A remainder is `NOT NULL` when its operands are, as `%` is. The others may be `NULL`.
    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let strict = self.op == Op::Modulo && !self.tries;
        let nullable = !strict || args.arg_fields.iter().any(|f| f.is_nullable());
        let types: Vec<DataType> = args
            .arg_fields
            .iter()
            .map(|f| f.data_type().clone())
            .collect();
        let ty = self.return_type(&types)?;
        Ok(Arc::new(Field::new(self.name(), ty, nullable)))
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| {
            let first = call.args[0].to_array(rows)?;
            let function = |known: fn(f64) -> bool, of: fn(f64) -> f64, name: &'static str| {
                self.unary::<Float64Type>(&first, move |x| {
                    let known = known(x) || x.is_nan();
                    within(known, of(x), FUNCTION, || {
                        format!("{name}({})", format_g(x))
                    })
                })
            };
            match self.op {
                Op::Ln => self.unary::<Float64Type>(&first, ln),
                Op::Log => self.binary(&first, &call.args[1].to_array(rows)?, log),
                Op::Power => self.binary(&first, &call.args[1].to_array(rows)?, power),
                Op::Divide => {
                    let divide = |l, r| divided(r, l / r);
                    self.binary(&first, &call.args[1].to_array(rows)?, divide)
                }
                Op::Div0 => {
                    let divide = |l, r| Ok(if r == 0.0 { 0.0 } else { l / r });
                    self.binary(&first, &call.args[1].to_array(rows)?, divide)
                }
                Op::Modulo => self.binary(&first, &call.args[1].to_array(rows)?, modulo),
                Op::Factorial => self.factorials(&first),
                Op::Acos => function(|x| x.abs() <= 1.0, f64::acos, "acos"),
                Op::Asin => function(|x| x.abs() <= 1.0, f64::asin, "asin"),
                Op::Acosh => function(|x| x >= 1.0, f64::acosh, "acosh"),
                Op::Atanh => function(|x| x.abs() <= 1.0, f64::atanh, "atanh"),
                Op::Sqrt => function(|x| x >= 0.0, f64::sqrt, "sqrt"),
            }
        })
    }
}

/// Rejects `LOG` without a base, which is 10 to the engine.
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        _: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() == "log" && expr.args.len() < 2 {
            return Err(sf(SfError::new(
                "000938",
                "22023",
                format!(
                    "SQL compilation error: error line 0 at position 0\n\
                     not enough arguments for function [LOG], expected 2, got {}",
                    expr.args.len()
                ),
            )));
        }
        Ok(PlannerResult::Original(expr))
    }
}
