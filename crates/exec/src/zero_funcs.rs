//! `DIV0`, `DIV0NULL`, `ZEROIFNULL`, `NULLIFZERO`, `SQUARE` and `MOD`.
//!
//! As recorded on Snowflake (2026-12-26, `recorded_calls/zero.txt` of the service's tests):
//!
//! - `DIV0(a, b)` is `a / b`, with its types, and 0 where `b` is. `DIV0NULL(a, b)` is
//!   `DIV0(a, ZEROIFNULL(b))`, also in its errors.
//! - `MOD(a, b)` is `a % b`.
//! - `ZEROIFNULL` of a number has at least two digits before the point. A string is read as a
//!   `FLOAT`.
//! - `NULLIFZERO` keeps the type of its argument. A string has to be a number.
//! - `SQUARE` is a `FLOAT`.

use crate::argument_types::unread;
use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Float64Array, Scalar};
use arrow::compute::kernels::cmp::eq;
use arrow::compute::kernels::zip::zip;
use arrow::compute::{CastOptions, cast_with_options, is_not_null, nullif};
use arrow::datatypes::{DataType, Field, FieldRef, Float64Type};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, TypeSignature, Volatility, lit,
};
use snowmock_core::SfError;

use crate::arith::{self, MAX_PRECISION, Op};
use crate::bitwise;
use crate::int_args::{MAX_STRING, is_text, sf};
use crate::mixed_bytes;
use crate::value_windows::written;
use crate::widths::{self, Width};

/// Each function and how many arguments it takes.
const FUNCTIONS: [(&str, usize); 6] = [
    ("div0", 2),
    ("div0null", 2),
    ("mod", 2),
    ("nullifzero", 1),
    ("square", 1),
    ("zeroifnull", 1),
];

/// What stands for each function until [`Planner`] has planned it.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    let signature = Signature::one_of(
        vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
        Volatility::Immutable,
    );
    FUNCTIONS.into_iter().map(move |(name, _)| {
        ScalarUDF::from(Unplanned {
            name,
            signature: signature.clone(),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Unplanned {
    name: &'static str,
    signature: Signature,
}

impl ScalarUDFImpl for Unplanned {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("{} is gone once it is planned", self.name)
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is gone once it is planned", self.name)
    }
}

/// `000938` or `000939` for a call with `args`.
fn arity(name: &str, expected: usize, args: &[Expr]) -> SfError {
    let got = args.len();
    let args: Vec<_> = args.iter().map(written).collect();
    let call = format!("{}({})", name.to_ascii_uppercase(), args.join(", "));
    let (code, what) = if got < expected {
        let what = format!("not enough arguments for function [{call}], expected");
        ("000938", what)
    } else if name.starts_with("div0") {
        let what = "too many arguments for function [DIV0] expected";
        ("000939", what.to_string())
    } else {
        let what = format!("too many arguments for function [{call}] expected");
        ("000939", what)
    };
    let message =
        format!("SQL compilation error: error line 0 at position 0\n{what} {expected}, got {got}");
    SfError::new(code, "22023", message)
}

#[derive(Debug)]
pub(crate) struct Planner {
    arithmetic: arith::Planner,
}

impl Planner {
    pub(crate) fn new() -> Self {
        Self {
            arithmetic: arith::Planner::new(),
        }
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let name = expr.func.name().to_string();
        let Some((_, expected)) = FUNCTIONS.iter().find(|(n, _)| *n == name) else {
            return Ok(PlannerResult::Original(expr));
        };
        if expr.args.len() != *expected {
            return Err(sf(arity(&name, *expected, &expr.args)));
        }
        let (second, first) = (expr.args.pop(), expr.args.pop());
        let planned = match (name.as_str(), first, second) {
            ("div0", Some(left), Some(right)) => {
                self.calculate(Op::Div0, "DIV0", left, right, schema)?
            }
            ("div0null", Some(left), Some(right)) => {
                let right = zero_if_null(right, schema)?;
                self.calculate(Op::Div0, "DIV0", left, right, schema)?
            }
            ("mod", Some(left), Some(right)) => {
                self.calculate(Op::Modulo, "MOD", left, right, schema)?
            }
            ("nullifzero", None, Some(value)) => null_if_zero(value, schema)?,
            ("square", None, Some(value)) => {
                check_numbers("SQUARE", std::slice::from_ref(&value), schema)?;
                Kind::Square.call(as_float(value))
            }
            ("zeroifnull", None, Some(value)) => zero_if_null(value, schema)?,
            _ => return internal_err!("the arguments of {name} are lost"),
        };
        Ok(PlannerResult::Planned(planned))
    }
}

impl Planner {
    fn calculate(
        &self,
        op: Op,
        name: &str,
        left: Expr,
        right: Expr,
        schema: &DFSchema,
    ) -> Result<Expr> {
        let args = [left, right];
        check_numbers(name, &args, schema)?;
        let [left, right] = args;
        self.arithmetic.calculate(op, left, right, schema)
    }
}

/// Fails with `001044` if one of the arguments of `name` isn't a number or a string.
fn check_numbers(name: &str, args: &[Expr], schema: &DFSchema) -> Result<()> {
    for arg in args {
        let ty = arg.type_of(schema)?;
        if !(ty.is_numeric() || ty.is_null() || is_text(&ty)) {
            return Err(mixed_bytes::no_such_arguments(name, args, schema)?);
        }
    }
    Ok(())
}

fn as_float(value: Expr) -> Expr {
    Expr::Cast(Cast::new(Box::new(value), DataType::Float64))
}

fn zero_if_null(value: Expr, schema: &DFSchema) -> Result<Expr> {
    check_numbers("ZEROIFNULL", std::slice::from_ref(&value), schema)?;
    if value.type_of(schema)?.is_null() {
        let zero = ScalarValue::Decimal128(Some(0), 2, 0);
        return Ok(unread(std::slice::from_ref(&value), zero));
    }
    let number = arith::operand(&value, schema).and_then(arith::Operand::fixed);
    let value = match number {
        Some((precision, scale)) => {
            let precision = precision.max(scale + 2).min(MAX_PRECISION);
            let scale = i8::try_from(scale).unwrap_or(0);
            let ty = DataType::Decimal128(precision, scale);
            bitwise::common_cast(value, ty, schema)?
        }
        None => as_float(value),
    };
    Ok(Kind::ZeroIfNull.call(value))
}

fn null_if_zero(value: Expr, schema: &DFSchema) -> Result<Expr> {
    let ty = value.type_of(schema)?;
    if ty.is_null() {
        return Ok(value);
    }
    if !(ty.is_numeric() || is_text(&ty) || ty == DataType::Boolean) {
        return Err(mixed_bytes::unlike(&value, &lit(0_i64), schema)?);
    }
    if is_text(&ty) {
        let value = Kind::NullIfZero.call(value);
        let tag = Arc::new(widths::tag_function());
        return Ok(widths::tag(&tag, value, Some(Width::Text(MAX_STRING))));
    }
    // A constant such as 0 has as many digits as it needs.
    let value = match (&value, arith::operand(&value, schema)) {
        (Expr::Literal(..), Some(arith::Operand::Number((precision, 0)))) => {
            let ty = DataType::Decimal128(precision, 0);
            Expr::Cast(Cast::new(Box::new(value), ty))
        }
        _ => value,
    };
    Ok(Kind::NullIfZero.call(value))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    ZeroIfNull,
    NullIfZero,
    /// Of a `FLOAT`.
    Square,
}

impl Kind {
    fn call(self, value: Expr) -> Expr {
        ScalarUDF::from(OfOne {
            kind: self,
            signature: Signature::any(1, Volatility::Immutable),
        })
        .call(vec![value])
    }
}

/// The functions of one argument.
#[derive(Debug, PartialEq, Eq, Hash)]
struct OfOne {
    kind: Kind,
    signature: Signature,
}

impl ScalarUDFImpl for OfOne {
    fn name(&self) -> &'static str {
        match self.kind {
            Kind::ZeroIfNull => "snowmock_zero_if_null",
            Kind::NullIfZero => "snowmock_null_if_zero",
            Kind::Square => "snowmock_square",
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let [value] = args.arg_fields else {
            return internal_err!("{} takes one argument", self.name());
        };
        let nullable = match self.kind {
            Kind::ZeroIfNull => false,
            Kind::NullIfZero => true,
            Kind::Square => value.is_nullable(),
        };
        // Without the length of a string, as on Snowflake.
        let field = Field::new(self.name(), value.data_type().clone(), nullable);
        Ok(Arc::new(field))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name());
        };
        crate::args::result(&args.args, args.number_rows, |rows| {
            let value = value.to_array(rows)?;
            Ok(match self.kind {
                Kind::ZeroIfNull => {
                    let zero = ScalarValue::new_zero(value.data_type())?.to_array()?;
                    zip(&is_not_null(&value)?, &value, &Scalar::new(zero))?
                }
                Kind::NullIfZero => {
                    let zero = Scalar::new(Float64Array::from(vec![0.0]));
                    nullif(&value, &eq(&numbers(&value)?, &zero)?)?
                }
                Kind::Square => {
                    let value = value.as_primitive::<Float64Type>();
                    Arc::new(value.unary::<_, Float64Type>(|x| x * x))
                }
            })
        })
    }
}

/// `value` as `FLOAT`s, without a sign for a zero, which the comparison would tell apart.
fn numbers(value: &ArrayRef) -> Result<ArrayRef> {
    let strictly = CastOptions {
        safe: false,
        ..CastOptions::default()
    };
    let numbers = cast_with_options(value, &DataType::Float64, &strictly)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    let numbers = numbers.as_primitive::<Float64Type>();
    Ok(Arc::new(numbers.unary::<_, Float64Type>(|x| x + 0.0)))
}
