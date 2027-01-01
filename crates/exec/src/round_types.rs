//! The result types of `ROUND`, `TRUNC` and `TRUNCATE` over a number.
//!
//! The engine gives them the input's type (`TRUNC(1.567, 1)` is `1.500`), and
//! an integer input a `FLOAT`. Snowflake types the result by the input's
//! `NUMBER(p, s)` and the scale `k` asked for (recorded 2026-12-16 and
//! 2026-12-19, #197):
//!
//! - A constant scale (a plain literal, `-2` and `1.0` included) of `s` or
//!   more changes nothing: the result is `NUMBER(p, s)`.
//! - A smaller one gives scale `max(k, 0)` and precision
//!   `min(38, max(p + 1, s + 1 - k))`: one more digit than the input for a
//!   carry, and room for the zeros of a negative scale (`TRUNC(123.4, -5)`
//!   is `NUMBER(7,0)`).
//! - Any other scale (a column, an expression, a cast, a fraction such as
//!   `2.5`) keeps the input's scale and gives precision 18 for an input of 11
//!   digits or fewer, else 38.
//! - Without a scale it is 0.
//!
//! An integer input is `NUMBER(d,0)`, `d` being a literal's digits. A string
//! literal is converted as arithmetic does (`NUMBER(18,s)` at least); with no
//! scale it is a `FLOAT`. A `NULL` input or scale gives a `VARCHAR` `NULL`.
//! A string that isn't a literal is read as `NUMBER(18,5)`, or as a `FLOAT`
//! without a scale. A `FLOAT` input is left to the engine. A `FLOAT` scale
//! (`1.5::FLOAT`), and a fraction over a `FLOAT` input, are real exponents,
//! planned by `int_args.rs`; a literal such as `1.6e0` is a number and takes
//! the path of a non-constant scale.

use crate::argument_types::unread;
use crate::typing::TypeOf as _;
use datafusion::arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{Cast, Expr, ScalarUDF};
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::lit;

use crate::arith::{Fixed, MAX_PRECISION, Operand, Parsed, operand, parse_number, string_literal};
use crate::cast::numeric_not_recognized;

/// The scale argument of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scale {
    /// A constant integer.
    Constant(i64),
    /// Anything else.
    Variable,
}

/// The result type of rounding or truncating a `NUMBER(p, s)`.
pub(crate) fn result_type((p, s): Fixed, scale: Scale) -> Fixed {
    match scale {
        Scale::Constant(k) if k >= i64::from(s) => (p, s),
        Scale::Constant(k) => {
            let precision = i64::from(p + 1).max((i64::from(s) + 1).saturating_sub(k));
            (
                u8::try_from(precision.min(i64::from(MAX_PRECISION))).unwrap_or(MAX_PRECISION),
                u8::try_from(k.max(0)).unwrap_or(0),
            )
        }
        Scale::Variable => (if p <= 11 { 18 } else { MAX_PRECISION }, s),
    }
}

/// How `scale`, as the query wrote it, counts. `None` for a `NULL` or a
/// `FLOAT` scale, which are left to the engine.
pub(crate) fn scale_of(scale: &Expr) -> Option<Scale> {
    match scale {
        Expr::Literal(value, _) => match value {
            ScalarValue::Int8(Some(v)) => Some(Scale::Constant((*v).into())),
            ScalarValue::Int16(Some(v)) => Some(Scale::Constant((*v).into())),
            ScalarValue::Int32(Some(v)) => Some(Scale::Constant((*v).into())),
            ScalarValue::Int64(Some(v)) => Some(Scale::Constant(*v)),
            ScalarValue::UInt8(Some(v)) => Some(Scale::Constant((*v).into())),
            ScalarValue::UInt16(Some(v)) => Some(Scale::Constant((*v).into())),
            ScalarValue::UInt32(Some(v)) => Some(Scale::Constant((*v).into())),
            ScalarValue::UInt64(Some(v)) => i64::try_from(*v).ok().map(Scale::Constant),
            ScalarValue::Decimal128(Some(v), _, s) => {
                let unit = 10_i128.checked_pow(u32::try_from(*s).ok()?)?;
                Some(if v % unit == 0 {
                    Scale::Constant(i64::try_from(v / unit).ok()?)
                } else {
                    Scale::Variable
                })
            }
            _ => None,
        },
        Expr::Negative(inner) => match scale_of(inner)? {
            Scale::Constant(k) => Some(Scale::Constant(k.checked_neg()?)),
            Scale::Variable => Some(Scale::Variable),
        },
        _ => Some(Scale::Variable),
    }
}

/// The call, the engine's `round` or `trunc` over `args` (the scale already
/// converted for the engine), cast to Snowflake's result type. `raw_scale` is
/// the scale as the query wrote it. `None` when the call is left to the
/// engine.
pub(crate) fn plan(
    func: &Arc<ScalarUDF>,
    args: &[Expr],
    raw_scale: Option<&Expr>,
    schema: &DFSchema,
) -> Result<Option<Expr>> {
    let null = |e: &Expr| matches!(e, Expr::Literal(v, _) if v.is_null());
    if args.first().is_some_and(null) || raw_scale.is_some_and(null) {
        let first = args.first().into_iter().chain(raw_scale).cloned();
        let args: Vec<Expr> = first.collect();
        return Ok(Some(unread(
            &args,
            ScalarValue::Utf8(None),
            func.name() == "round",
        )));
    }
    let mut args = args.to_vec();
    let Some(first) = args.first() else {
        return Ok(None);
    };
    if let Some(text) = string_literal(first) {
        let parsed = parse_number(text)
            .ok_or_else(|| DataFusionError::External(Box::new(numeric_not_recognized(text))))?;
        match parsed {
            // Exact, at least `NUMBER(18,s)`.
            Parsed::Decimal(v, digits, scale, _) if raw_scale.is_some() => {
                args[0] = lit(ScalarValue::Decimal128(
                    Some(v),
                    digits.max(18),
                    i8::try_from(scale).unwrap_or(0),
                ));
            }
            // Without a scale, or if inexact, a `FLOAT`.
            Parsed::Decimal(.., f) | Parsed::Float(f) => {
                args[0] = lit(f);
                return Ok(Some(Expr::ScalarFunction(ScalarFunction::new_udf(
                    func.clone(),
                    args,
                ))));
            }
        }
    }
    // A string column or expression: Snowflake reads it as about
    // `NUMBER(18,5)` (a `FLOAT` without a scale), recorded in #218.
    if !matches!(args[0], Expr::Literal(..))
        && matches!(
            args[0].type_of(schema)?,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    {
        if raw_scale.is_none() {
            args[0] = Expr::Cast(Cast::new(Box::new(args[0].clone()), DataType::Float64));
            return Ok(Some(Expr::ScalarFunction(ScalarFunction::new_udf(
                func.clone(),
                args,
            ))));
        }
        args[0] = Expr::Cast(Cast::new(
            Box::new(args[0].clone()),
            DataType::Decimal128(18, 5),
        ));
    }
    let Some(Operand::Number(input)) = operand(&args[0], schema) else {
        return Ok(None);
    };
    let scale = match raw_scale {
        None => Scale::Constant(0),
        Some(raw) => match scale_of(raw) {
            Some(scale) => scale,
            None => return Ok(None),
        },
    };
    let (p, s) = result_type(input, scale);
    if !matches!(args[0].type_of(schema)?, DataType::Decimal128(..)) {
        // An integer is a `NUMBER`; the engine rounds it to a `FLOAT`.
        args[0] = Expr::Cast(Cast::new(
            Box::new(args[0].clone()),
            DataType::Decimal128(input.0, i8::try_from(input.1).unwrap_or(0)),
        ));
    }
    // The check computes the place too, so one that changes each time, such as
    // of a sequence, goes unchecked.
    if scale == Scale::Variable
        && let Some(k) = args.get(1).filter(|k| !k.is_volatile()).cloned()
    {
        let checked = vec![args[0].clone(), k, lit(i64::from(p))];
        let places = crate::null_args::wrap(Arc::new(crate::decimal_step::places()));
        args[0] = places.call(checked);
    }
    let call = Expr::ScalarFunction(ScalarFunction::new_udf(func.clone(), args));
    let ty = DataType::Decimal128(p, i8::try_from(s).unwrap_or(0));
    crate::bitwise::call_cast(call, ty, schema).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_types_follow_snowflake() {
        // Recorded on Snowflake (#197); `(input, scale, result)`.
        use Scale::{Constant as C, Variable as V};
        for (input, scale, want) in [
            ((4, 3), C(1), (5, 1)),
            ((10, 3), C(1), (11, 1)),
            ((10, 3), C(0), (11, 0)),
            ((4, 0), C(-2), (5, 0)),
            ((2, 1), C(40), (2, 1)),
            ((4, 1), C(-5), (7, 0)),
            ((10, 3), C(3), (10, 3)),
            ((10, 3), C(-20), (24, 0)),
            ((5, 2), C(-5), (8, 0)),
            ((3, 3), C(-2), (6, 0)),
            ((2, 0), C(-5), (6, 0)),
            ((2, 0), C(-1), (3, 0)),
            ((38, 10), C(1), (38, 1)),
            ((38, 0), C(-20), (38, 0)),
            ((38, 37), C(40), (38, 37)),
            ((10, 0), C(1), (10, 0)),
            ((4, 3), V, (18, 3)),
            ((11, 0), V, (18, 0)),
            ((12, 0), V, (38, 0)),
            ((20, 5), V, (38, 5)),
        ] {
            assert_eq!(result_type(input, scale), want, "{input:?} {scale:?}");
        }
    }
}
