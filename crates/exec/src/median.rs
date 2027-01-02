//! `MEDIAN` of a fixed-point number: `NUMBER(p,s)` gives
//! `NUMBER(min(38, p+3), s+3)`, as an aggregate and as a window function
//! (recorded on Snowflake 2026-12-23). The engine's `median` keeps the
//! argument's type, so the middle of two whole numbers was cut to one; here it
//! computes in 256 bits, at the result's scale, so that no value is lost. A
//! median that does not fit the result fails `100046`, and a result scale past
//! 38 fails `001814`, as on Snowflake (recorded 2026-12-23). A string's median
//! is that of [`crate::percentile`], and that of a date, time, timestamp, binary value, object or array is `001010`
//! (recorded 2026-12-27 and 2027-01-02). Other types go to the engine unchanged.

use std::cmp::min;
use std::sync::Arc;

use arrow::array::ArrayRef;
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DECIMAL256_MAX_PRECISION, DataType, Field, FieldRef};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions_aggregate::median::median_udaf;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, Signature, Volatility,
};
use snowmock_core::{SfError, SfType};

use crate::aggregates::coerced;
use crate::arith::MAX_PRECISION;
use crate::format_funcs::scale_of;
use crate::instants::is_ntz_or_ltz;
use crate::now;
use crate::percentile::{self, Ordered};
use crate::timestamp_tz::is_timestamp_tz;
use crate::variant::Kind;

/// The engine's `median` with Snowflake's types for fixed-point numbers.
pub(crate) fn function() -> AggregateUDF {
    AggregateUDF::from(Median {
        engine: median_udaf(),
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

/// Whether `ty` is a type that has an order and no middle: a date, a time, a timestamp,
/// binary, an `OBJECT` or an `ARRAY`. Not a `BOOLEAN`, which Snowflake fails with an
/// internal error.
pub(crate) fn unordered(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Date32 | DataType::Time64(_) | DataType::Binary
    ) || is_ntz_or_ltz(ty)
        || is_timestamp_tz(ty)
        || matches!(Kind::of(ty), Some(Kind::Object | Kind::Array))
}

/// `001010` for a `MEDIAN` or `PERCENTILE_CONT` of such a type (recorded 2026-12-27,
/// #918, and 2027-01-02, #1716).
pub(crate) fn incompatible(field: &Field) -> Result<DataFusionError> {
    let ty = if is_timestamp_tz(field.data_type()) {
        SfType::TimestampTz {
            scale: scale_of(field),
        }
    } else {
        let ty = crate::sf_type_of(field.data_type()).map_err(crate::iff::sf)?;
        now::with_scale(ty, field)
    };
    Ok(DataFusionError::External(Box::new(SfError::new(
        "001010",
        "42846",
        format!("SQL compilation error:\nincompatible types: [{ty}] and [NUMBER(9,0)]"),
    ))))
}

/// The result's precision and scale for a `NUMBER(p,s)`.
pub(crate) fn result_type(p: u8, s: i8) -> Result<(u8, i8)> {
    let digits = p.saturating_add(3);
    let scale = s.saturating_add(3);
    if u8::try_from(scale).is_ok_and(|s| s > MAX_PRECISION) {
        return Err(DataFusionError::External(Box::new(SfError::new(
            "001814",
            "22000",
            format!(
                "SQL compilation error: \nInvalid intermediate datatype: NUMBER({digits},{scale})."
            ),
        ))));
    }
    Ok((min(MAX_PRECISION, digits), scale))
}

/// The type a fixed-point argument is read at: 256 bits hold every value of 38
/// digits at three more places.
fn read_as(t: &DataType) -> Option<DataType> {
    match t {
        DataType::Decimal128(_, s) => Some(DataType::Decimal256(
            DECIMAL256_MAX_PRECISION,
            s.saturating_add(3),
        )),
        _ => None,
    }
}

fn widened(fields: &[FieldRef]) -> Vec<FieldRef> {
    fields
        .iter()
        .map(|f| match read_as(f.data_type()) {
            Some(t) => Arc::new(Field::clone(f).with_data_type(t)),
            None => Arc::clone(f),
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Median {
    engine: Arc<AggregateUDF>,
    signature: Signature,
}

impl AggregateUDFImpl for Median {
    fn name(&self) -> &'static str {
        "median"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        if let [ty] = types
            && ty.is_string()
        {
            return Ok(vec![DataType::Utf8]);
        }
        // The engine's median of integers is a `FLOAT`, Snowflake's a `NUMBER` (#644).
        if let [ty] = types
            && ty.is_integer()
        {
            return Ok(vec![DataType::Decimal128(MAX_PRECISION, 0)]);
        }
        // A `NULL` is a whole number, and its median has that type.
        if types == [DataType::Null] {
            return Ok(vec![DataType::Decimal128(9, 0)]);
        }
        // Refused below, where the column's scale is known.
        if let [ty] = types
            && unordered(ty)
        {
            return Ok(types.to_vec());
        }
        coerced(&self.engine, types)
    }

    fn return_field(&self, arg_fields: &[FieldRef]) -> Result<FieldRef> {
        if let [field] = arg_fields
            && unordered(field.data_type())
        {
            return Err(incompatible(field)?);
        }
        let types: Vec<_> = arg_fields.iter().map(|f| f.data_type().clone()).collect();
        let ty = self.return_type(&types)?;
        Ok(Arc::new(Field::new(self.name(), ty, true)))
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        match arg_types.first() {
            Some(DataType::Decimal128(p, s)) => {
                let (precision, scale) = result_type(*p, *s)?;
                Ok(DataType::Decimal128(precision, scale))
            }
            Some(DataType::Utf8) => Ok(percentile::TEXT_TYPE),
            _ => self.engine.return_type(arg_types),
        }
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        if let Some(ty @ DataType::Utf8) = args.expr_fields.first().map(|f| f.data_type()) {
            let median = Ordered::new(ty, &percentile::TEXT_TYPE, 0.5, false, args.is_distinct)?;
            let variants = percentile::is_variant(&args.expr_fields[0]);
            return Ok(Box::new(median.of_variants(variants)));
        }
        let Some(DataType::Decimal128(p, s)) = args.expr_fields.first().map(|f| f.data_type())
        else {
            return self.engine.accumulator(args);
        };
        let (from, result) = ((*p, *s), result_type(*p, *s)?);
        let expr_fields = widened(args.expr_fields);
        let inner = self.engine.accumulator(AccumulatorArgs {
            expr_fields: &expr_fields,
            ..args
        })?;
        Ok(Box::new(Widened {
            inner,
            from,
            result,
        }))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        if let Some(ty @ DataType::Utf8) = args.input_fields.first().map(|f| f.data_type()) {
            return Ok(vec![percentile::state_field(args.name, ty)]);
        }
        let input_fields = widened(args.input_fields);
        self.engine.state_fields(StateFieldsArgs {
            input_fields: &input_fields,
            ..args
        })
    }
}

/// The engine's accumulator, given its values in 256 bits.
#[derive(Debug)]
struct Widened {
    inner: Box<dyn Accumulator>,
    /// The argument's precision and scale.
    from: (u8, i8),
    /// The result's.
    result: (u8, i8),
}

impl Widened {
    fn widen(&self, values: &[ArrayRef]) -> Result<Vec<ArrayRef>> {
        // A value that didn't convert would otherwise become NULL and drop out.
        let options = CastOptions {
            safe: false,
            ..CastOptions::default()
        };
        let (p, s) = self.from;
        values
            .iter()
            .map(|v| {
                if *v.data_type() != DataType::Decimal128(p, s) {
                    return internal_err!("MEDIAN of {} given {}", p, v.data_type());
                }
                let to = DataType::Decimal256(DECIMAL256_MAX_PRECISION, s.saturating_add(3));
                Ok(cast_with_options(v, &to, &options)?)
            })
            .collect()
    }

    /// The engine's median in the result's type.
    fn narrowed(&self, median: &ScalarValue) -> Result<ScalarValue> {
        let (precision, scale) = self.result;
        let &ScalarValue::Decimal256(value, _, _) = median else {
            return internal_err!("MEDIAN gave {median:?}");
        };
        let limit = 10_i128.pow(u32::from(precision)).unsigned_abs();
        let value = value
            .map(|v| {
                v.to_i128()
                    .filter(|v| v.unsigned_abs() < limit)
                    .ok_or_else(|| {
                        DataFusionError::External(Box::new(SfError::new(
                            "100046",
                            "22003",
                            "Number out of representable range",
                        )))
                    })
            })
            .transpose()?;
        Ok(ScalarValue::Decimal128(value, precision, scale))
    }
}

impl Accumulator for Widened {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let values = self.widen(values)?;
        self.inner.update_batch(&values)
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let values = self.widen(values)?;
        self.inner.retract_batch(&values)
    }

    fn supports_retract_batch(&self) -> bool {
        self.inner.supports_retract_batch()
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let median = self.inner.evaluate()?;
        self.narrowed(&median)
    }

    fn size(&self) -> usize {
        self.inner.size()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        self.inner.state()
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        self.inner.merge_batch(states)
    }
}
