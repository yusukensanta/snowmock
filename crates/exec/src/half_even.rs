//! The rounding mode of `ROUND(x, k, mode)`, recorded 2027-01-02 (#1716):
//!
//! - `HALF_TO_EVEN` takes the even neighbour of a value halfway between two, and
//!   `HALF_AWAY_FROM_ZERO` is `ROUND(x, k)`. Any case is taken, and another text fails
//!   with `000937`. The type is that of `ROUND(x, k)`.
//! - The mode has to be a constant text (`001015`).
//! - A NULL as any of the three is NULL, before the mode is looked at.
//! - A `FLOAT` or a `VARIANT` as the value or the places takes no mode (`000939`), and
//!   so does a text as the places that isn't written there, or beside a text.

use std::sync::Arc;

use arrow::array::{Array, AsArray, Decimal128Array};
use arrow::datatypes::{DataType, Decimal128Type, Int64Type};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility, lit,
};
use snowmock_core::{SfError, Value};

use crate::arith::{Parsed, parse_number, string_literal};
use crate::cast::numeric_not_recognized;
use crate::int_args::{constant_value, is_text};
use crate::mixed_bytes::written;
use crate::typing::TypeOf as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    AwayFromZero,
    ToEven,
    /// An argument is NULL, and so is the result.
    Null,
}

fn sf(code: &str, message: &str) -> DataFusionError {
    let message = format!("SQL compilation error:{message}");
    DataFusionError::External(Box::new(SfError::new(code, "22023", message)))
}

/// The mode of `ROUND` over `args`.
pub(crate) fn mode([x, places, mode]: &[Expr; 3], schema: &DFSchema) -> Result<Mode> {
    let null = |e: &Expr| matches!(e, Expr::Literal(v, _) if v.is_null());
    if null(x) || null(places) || null(mode) {
        return Ok(Mode::Null);
    }
    let (value, of_places) = (x.type_of(schema)?, places.type_of(schema)?);
    let text_places =
        is_text(&of_places) && (is_text(&value) || !matches!(places, Expr::Literal(..)));
    if value.is_floating() || of_places.is_floating() || text_places {
        return Err(sf(
            "000939",
            " error line 0 at position 0\ntoo many arguments for function [ROUND] expected 2, got 3",
        ));
    }
    // A name that there isn't is that error.
    mode.type_of(schema)?;
    let constant = constant_value(mode);
    let Some(text) = constant.as_ref().and_then(ScalarValue::try_as_str) else {
        let found = written(mode);
        return Err(sf(
            "001015",
            &format!("\nargument 3 to function ROUND needs to be constant, found '{found}'"),
        ));
    };
    Ok(match text {
        None => Mode::Null,
        Some(text) if text.eq_ignore_ascii_case("HALF_TO_EVEN") => Mode::ToEven,
        Some(text) if text.eq_ignore_ascii_case("HALF_AWAY_FROM_ZERO") => Mode::AwayFromZero,
        Some(text) => {
            return Err(sf(
                "000937",
                &format!(
                    " error line 0 at position 0\ninvalid argument for function [ROUND] \
                     unexpected argument [{text}] at position 2,"
                ),
            ));
        }
    })
}

/// A text that is written as a number with an exponent, as that number: without a mode
/// `ROUND` makes a `FLOAT` of it. One that has no room in a `NUMBER` is `100038`.
pub(crate) fn exact(x: &mut Expr) -> Result<()> {
    let Some(text) = string_literal(x) else {
        return Ok(());
    };
    if !matches!(parse_number(text), Some(Parsed::Float(_))) {
        return Ok(());
    }
    let Some(Value::Number { unscaled, scale }) = Value::numeric_literal(text.trim()) else {
        return Err(DataFusionError::External(Box::new(numeric_not_recognized(
            text,
        ))));
    };
    let digits = unscaled
        .unsigned_abs()
        .checked_ilog10()
        .map_or(1, |n| n + 1);
    // `1.5e-20` has two digits and 21 places.
    let digits = digits.max(u32::from(scale));
    let (Ok(precision @ ..=38), Ok(scale)) = (u8::try_from(digits), i8::try_from(scale)) else {
        return Err(DataFusionError::External(Box::new(numeric_not_recognized(
            text,
        ))));
    };
    let precision = precision.max(18);
    *x = lit(ScalarValue::Decimal128(Some(unscaled), precision, scale));
    Ok(())
}

/// `rounded`, a call of the engine's `round` over a number in the cast to the planned
/// type, with the value rounded to even instead.
pub(crate) fn to_even(rounded: Expr) -> Result<Expr> {
    let Expr::Cast(mut cast) = rounded else {
        return internal_err!("ROUND was planned as {rounded}");
    };
    let (DataType::Decimal128(_, scale), Expr::ScalarFunction(call)) =
        (cast.field.data_type(), &mut *cast.expr)
    else {
        return internal_err!("ROUND was planned as {cast:?}");
    };
    let function = ScalarUDF::from(HalfEven {
        scale: *scale,
        signature: Signature::any(2, Volatility::Immutable),
    });
    call.func = Arc::new(crate::null_args::wrap(Arc::new(function)));
    Ok(Expr::Cast(cast))
}

/// `snowmock_half_even(x, k)`: the number `x` rounded to `k` places, halves to the even
/// neighbour, as a number of 38 digits with `scale`.
#[derive(Debug, PartialEq, Eq, Hash)]
struct HalfEven {
    scale: i8,
    signature: Signature,
}

impl ScalarUDFImpl for HalfEven {
    fn name(&self) -> &'static str {
        "snowmock_half_even"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Decimal128(38, self.scale))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let [x, places] = arrays.as_slice() else {
            return internal_err!("{} takes two arguments", self.name());
        };
        let DataType::Decimal128(_, from) = *x.data_type() else {
            return internal_err!("{} takes a number", self.name());
        };
        let places = arrow::compute::cast(places, &DataType::Int64)?;
        let places = places.as_primitive::<Int64Type>();
        let x = x.as_primitive::<Decimal128Type>();
        let round = |row: usize| {
            if x.is_null(row) || places.is_null(row) {
                return Ok(None);
            }
            let rounded = half_even(x.value(row), from, places.value(row), self.scale);
            let fits = |n: &i128| n.unsigned_abs() < 10_u128.pow(38);
            let Some(rounded) = rounded.filter(fits) else {
                let message = format!(
                    "Number out of representable range: type FIXED[SB16](38,{}){{not null}}",
                    self.scale
                );
                let error = SfError::new("100046", "22003", message);
                return Err(DataFusionError::External(Box::new(error)));
            };
            Ok(Some(rounded))
        };
        let out: Decimal128Array = (0..x.len()).map(round).collect::<Result<_>>()?;
        let out = out.with_precision_and_scale(38, self.scale)?;
        Ok(ColumnarValue::Array(Arc::new(out)))
    }
}

/// `value` of the scale `from` rounded to `places`, in the scale `to`. `None` where it
/// has no room.
fn half_even(value: i128, from: i8, places: i64, to: i8) -> Option<i128> {
    let (from, to) = (i64::from(from), i64::from(to));
    let cut = from.saturating_sub(places);
    if cut <= 0 {
        return value.checked_mul(10_i128.checked_pow(u32::try_from(to - from).ok()?)?);
    }
    // Half of 10^39 is more than any value.
    let Some(unit) = 10_i128.checked_pow(u32::try_from(cut).ok()?) else {
        return Some(0);
    };
    let (whole, rest) = (value / unit, (value % unit).abs());
    let up = rest > unit / 2 || rest == unit / 2 && whole % 2 != 0;
    let whole = whole + if up { value.signum() } else { 0 };
    whole.checked_mul(10_i128.checked_pow(u32::try_from(to - places).ok()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_go_to_the_even_neighbour() {
        for (value, from, places, to, expected) in [
            (25, 1, 0, 0, 2),
            (35, 1, 0, 0, 4),
            (-25, 1, 0, 0, -2),
            (5, 1, 0, 0, 0),
            (-15, 1, 0, 0, -2),
            (245, 2, 1, 1, 24),
            (2451, 3, 1, 1, 25),
            (2449, 3, 1, 1, 24),
            (250, 0, -2, 0, 200),
            (350, 0, -2, 0, 400),
            (25, 1, 0, 1, 20),
            (25, 1, 3, 1, 25),
            (i128::MAX, 0, -39, 0, 0),
        ] {
            let got = half_even(value, from, places, to);
            assert_eq!(got, Some(expected), "{value} {from} {places}");
        }
    }
}
