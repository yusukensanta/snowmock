//! `CEIL(x, k)` and `FLOOR(x, k)` over a `NUMBER`, in whole integers.
//!
//! The engine's `trunc` goes through a double for a decimal of more than 15
//! digits, and a unit of the place such as 10^-30 is not a double, so the
//! planner (`number_funcs.rs`) hands the cut to this function instead. It
//! takes `x` as a `DECIMAL(p, s)` and the scale as any `DECIMAL`, and gives
//! back a `DECIMAL(p, s)`: `x` ceiled or floored to `k` places, `k` being
//! rounded half away from zero when it is not whole (`1.5` is 2, `-0.5` is
//! -1, recorded on Snowflake 2026-12-21, #278). A result that needs more than
//! `p` digits fails with `100046`, as Snowflake does (`CEIL(55, -38)` over
//! `NUMBER(38,0)`). A place whose unit has more zeros than `p` digits (`p` is
//! the widened precision the planner passes: 18 or 38 for a place that isn't a
//! constant) fails with `100050`, "Scale too large", whatever `x` is, `0`
//! included (recorded 2026-12-21, #280). A `NULL` argument gives `NULL`.

use std::sync::Arc;

use datafusion::arrow::array::{Array, Decimal128Array};
use datafusion::arrow::compute;
use datafusion::arrow::datatypes::DataType;
use datafusion::common::cast::{as_decimal128_array, as_int64_array};
use datafusion::common::internal_err;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

/// The engine name of the ceiling function; the floor is `snowmock_floor_step`.
const CEIL: &str = "snowmock_ceil_step";
const FLOOR: &str = "snowmock_floor_step";

/// The ceiling and the floor, in that order.
pub(crate) fn functions() -> (Arc<ScalarUDF>, Arc<ScalarUDF>) {
    // Not null when the arguments are not (#152).
    let make = |ceil| {
        Arc::new(crate::null_args::wrap(Arc::new(ScalarUDF::from(
            DecimalStep::new(ceil),
        ))))
    };
    (make(true), make(false))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct DecimalStep {
    ceil: bool,
    signature: Signature,
}

impl DecimalStep {
    fn new(ceil: bool) -> Self {
        Self {
            ceil,
            signature: Signature::any(2, Volatility::Immutable),
        }
    }
}

/// Why a cut failed.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// The result has more digits than the type holds.
    Overflow,
    /// The unit of the place has more zeros than the type has digits; the
    /// whole place, as Snowflake reports it.
    ScaleTooLarge(i128),
    /// An argument is not a decimal the function can read.
    Unsupported,
}

impl ScalarUDFImpl for DecimalStep {
    fn name(&self) -> &str {
        if self.ceil { CEIL } else { FLOOR }
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, args: &[DataType]) -> Result<DataType> {
        match args.first() {
            Some(ty @ DataType::Decimal128(..)) => Ok(ty.clone()),
            _ => Err(DataFusionError::Internal(format!(
                "{} takes a decimal",
                self.name()
            ))),
        }
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let [x, k] = arrays.as_slice() else {
            return Err(DataFusionError::Internal(format!(
                "{} takes two arguments",
                self.name()
            )));
        };
        let (x, k) = (as_decimal128_array(x)?, as_decimal128_array(k)?);
        let (DataType::Decimal128(precision, scale), DataType::Decimal128(_, k_scale)) =
            (x.data_type(), k.data_type())
        else {
            return Err(DataFusionError::Internal("not decimals".into()));
        };
        let (precision, scale, k_scale) = (*precision, *scale, *k_scale);
        let mut out = Vec::with_capacity(x.len());
        for row in 0..x.len() {
            out.push(if x.is_null(row) || k.is_null(row) {
                None
            } else {
                Some(
                    step(
                        self.ceil,
                        (x.value(row), scale, precision),
                        (k.value(row), k_scale),
                    )
                    .map_err(|failure| error(&failure, precision, scale))?,
                )
            });
        }
        let array = Decimal128Array::from(out).with_precision_and_scale(precision, scale)?;
        Ok(ColumnarValue::Array(Arc::new(array)))
    }
}

/// `snowmock_places(x, k, p)`: the decimal `x`, or `100050` where `ROUND` or
/// `TRUNC` can't cut it at `k` places. As with `CEIL`, a place that isn't a
/// literal can't have a unit of more than `p` digits, `p` being those of the
/// result (recorded 2026-12-27, #251).
#[derive(Debug, PartialEq, Eq, Hash)]
struct Places {
    signature: Signature,
}

/// [`Places`], for the planner.
pub(crate) fn places() -> ScalarUDF {
    ScalarUDF::from(Places {
        signature: Signature::any(3, Volatility::Immutable),
    })
}

impl ScalarUDFImpl for Places {
    fn name(&self) -> &'static str {
        "snowmock_places"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        let Some(x) = types.first() else {
            return internal_err!("snowmock_places takes three arguments");
        };
        Ok(x.clone())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [x, k, precision] = args.args.as_slice() else {
            return internal_err!("snowmock_places takes three arguments");
        };
        let x = x.to_array(args.number_rows)?;
        let DataType::Decimal128(_, scale) = *x.data_type() else {
            return internal_err!("snowmock_places takes a decimal");
        };
        let k = compute::cast(&k.to_array(args.number_rows)?, &DataType::Int64)?;
        let k = as_int64_array(&k)?;
        let precision = precision.to_array(1)?;
        let precision = i128::from(as_int64_array(&precision)?.value(0));
        for row in 0..x.len() {
            if x.is_null(row) || k.is_null(row) {
                continue;
            }
            let places = i128::from(k.value(row));
            if i128::from(scale) - places > precision {
                let failure = Failure::ScaleTooLarge(places);
                return Err(error(&failure, 0, scale));
            }
        }
        Ok(ColumnarValue::Array(x))
    }
}

/// `k`, an unscaled value of scale `scale`, rounded half away from zero.
fn whole_places(k: i128, scale: i8) -> Result<i128, Failure> {
    let digits = u32::try_from(scale).map_err(|_| Failure::Unsupported)?;
    if digits == 0 {
        return Ok(k);
    }
    let unit = 10_i128.checked_pow(digits).ok_or(Failure::Unsupported)?;
    let (whole, rest) = (k / unit, (k % unit).abs());
    // `rest` is below `unit`, so `unit - rest` cannot overflow.
    Ok(if rest >= unit - rest {
        whole + k.signum()
    } else {
        whole
    })
}

/// The unscaled `x` (`scale` places, `precision` digits) ceiled or floored to
/// `k` places (unscaled, with its own scale).
fn step(
    ceil: bool,
    (x, scale, precision): (i128, i8, u8),
    (k, k_scale): (i128, i8),
) -> Result<i128, Failure> {
    let places = whole_places(k, k_scale)?;
    let exponent = i128::from(scale).saturating_sub(places);
    // Checked before the value is read: `CEIL(0, -39::int)` fails too.
    if exponent > i128::from(precision) {
        return Err(Failure::ScaleTooLarge(places));
    }
    if exponent <= 0 || x == 0 {
        return Ok(x);
    }
    let bound = 10_i128
        .checked_pow(u32::from(precision))
        .ok_or(Failure::Unsupported)?;
    // `exponent` is at most `precision`, so the unit is an `i128`.
    let unit = u32::try_from(exponent)
        .ok()
        .and_then(|e| 10_i128.checked_pow(e))
        .ok_or(Failure::Unsupported)?;
    let (floor, rest) = (x.div_euclid(unit), x.rem_euclid(unit));
    let cut = if ceil && rest != 0 { floor + 1 } else { floor };
    match cut.checked_mul(unit) {
        Some(value) if value.abs() < bound => Ok(value),
        _ => Err(Failure::Overflow),
    }
}

fn error(failure: &Failure, precision: u8, scale: i8) -> DataFusionError {
    DataFusionError::External(Box::new(match failure {
        Failure::Overflow => SfError::new(
            "100046",
            "22003",
            format!(
                "Number out of representable range: type FIXED[SB16]({precision},{scale}){{not null}}"
            ),
        ),
        Failure::ScaleTooLarge(places) => SfError::new(
            "100050",
            "22023",
            format!("Invalid parameter value: {places}. Reason: Scale too large"),
        ),
        Failure::Unsupported => SfError::new(
            "SNOWMOCK-0001",
            "0A000",
            "CEIL or FLOOR with this scale is not supported by snowmock yet",
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u8 = 38;

    #[test]
    fn cuts_to_a_place() {
        // x = 1.55 (scale 2).
        let x = (155, 2, P);
        for (ceil, k, want) in [
            (true, (1, 0), Ok(160)),
            (false, (1, 0), Ok(150)),
            (true, (2, 0), Ok(155)),
            (true, (0, 0), Ok(200)),
            (false, (0, 0), Ok(100)),
            (true, (-1, 0), Ok(1000)),
            (false, (-1, 0), Ok(0)),
            // A fraction is rounded half away from zero.
            (true, (15, 1), Ok(155)),
            (true, (14, 1), Ok(160)),
            (true, (5, 1), Ok(160)),
            (true, (4, 1), Ok(200)),
            (true, (-5, 1), Ok(1000)),
            (true, (-15, 1), Ok(10_000)),
        ] {
            assert_eq!(step(ceil, x, k), want, "ceil {ceil} k {k:?}");
        }
    }

    #[test]
    fn negative_values_and_many_digits() {
        let big = 12_345_678_901_234_567_890_123_456_755_i128;
        assert_eq!(
            step(true, (big, 2, P), (1, 0)),
            Ok(12_345_678_901_234_567_890_123_456_760)
        );
        assert_eq!(
            step(false, (-big, 2, P), (1, 0)),
            Ok(-12_345_678_901_234_567_890_123_456_760)
        );
        assert_eq!(step(true, (-big, 2, P), (1, 0)), Ok(-big + 5));
        // No unit of the place is a double here.
        assert_eq!(step(true, (55, 0, P), (-37, 0)), Ok(10_i128.pow(37)));
    }

    #[test]
    fn a_result_past_the_digits_overflows() {
        assert_eq!(step(true, (55, 0, P), (-38, 0)), Err(Failure::Overflow));
        assert_eq!(step(false, (-55, 0, P), (-38, 0)), Err(Failure::Overflow));
        assert_eq!(step(false, (55, 0, P), (-38, 0)), Ok(0));
        assert_eq!(step(true, (-55, 0, P), (-38, 0)), Ok(0));
        assert_eq!(step(true, (0, 0, P), (-38, 0)), Ok(0));
        // The place is above 10^38, and so is the unit.
        assert_eq!(
            step(true, (55, 0, P), (-60, 0)),
            Err(Failure::ScaleTooLarge(-60))
        );
        assert_eq!(
            step(false, (55, 0, P), (-60, 0)),
            Err(Failure::ScaleTooLarge(-60))
        );
        // 99 + 1 is 100: three digits in a NUMBER(2,0).
        assert_eq!(step(true, (91, 0, 2), (-1, 0)), Err(Failure::Overflow));
    }

    #[test]
    fn a_scale_reads_as_a_whole_place() {
        assert_eq!(whole_places(-25, 1), Ok(-3));
        assert_eq!(whole_places(-24, 1), Ok(-2));
        assert_eq!(whole_places(7, 0), Ok(7));
        assert_eq!(whole_places(1, 39), Err(Failure::Unsupported));
    }

    #[test]
    fn a_place_below_the_scale_changes_nothing() {
        assert_eq!(step(true, (155, 2, P), (40, 0)), Ok(155));
        assert_eq!(step(false, (155, 2, P), (i128::MAX, 0)), Ok(155));
    }

    #[test]
    fn a_unit_with_more_zeros_than_digits_is_a_scale_too_large() {
        // Recorded on Snowflake 2026-12-21 (#280): the exponent is
        // `scale - place`; one more than the digits is `100050`, exactly the
        // digits is `100046`, for any value, 0 included.
        for (x, want38, want39) in [
            (
                55_i128,
                Err(Failure::Overflow),
                Err(Failure::ScaleTooLarge(-39)),
            ),
            (0, Ok(0), Err(Failure::ScaleTooLarge(-39))),
        ] {
            assert_eq!(step(true, (x, 0, P), (-38, 0)), want38);
            assert_eq!(step(true, (x, 0, P), (-39, 0)), want39);
        }
        // NUMBER(18,1): the exponent is the scale plus the place.
        assert_eq!(step(true, (55, 1, P), (-37, 0)), Err(Failure::Overflow));
        assert_eq!(
            step(true, (55, 1, P), (-38, 0)),
            Err(Failure::ScaleTooLarge(-38))
        );
        // A widened NUMBER(18,0) (a small input, a place that isn't a constant).
        assert_eq!(step(true, (55, 0, 18), (-17, 0)), Ok(10_i128.pow(17)));
        assert_eq!(step(true, (55, 0, 18), (-18, 0)), Err(Failure::Overflow));
        assert_eq!(
            step(true, (55, 0, 18), (-19, 0)),
            Err(Failure::ScaleTooLarge(-19))
        );
        // A fraction is rounded first, and reported as the whole place.
        assert_eq!(
            step(true, (55, 0, P), (-385, 1)),
            Err(Failure::ScaleTooLarge(-39))
        );
        assert_eq!(step(true, (55, 0, P), (-375, 1)), Err(Failure::Overflow));
        assert_eq!(
            step(true, (55, 0, P), (-395, 1)),
            Err(Failure::ScaleTooLarge(-40))
        );
    }

    #[test]
    fn scale_too_large_is_100050() {
        let DataFusionError::External(e) = error(&Failure::ScaleTooLarge(-39), P, 0) else {
            panic!("not an external error");
        };
        let Some(e) = e.downcast_ref::<SfError>() else {
            panic!("not an SfError");
        };
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100050", "22023"));
        assert_eq!(
            e.message,
            "Invalid parameter value: -39. Reason: Scale too large"
        );
    }
}
