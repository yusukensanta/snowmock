//! `SUM` over fixed-point numbers, which fails where Snowflake's does.
//!
//! The engine adds in 128 bits and wraps, so a sum past them came back as another
//! number (#317). Snowflake adds in 128 bits too, but fails (recorded 2026-12-25):
//!
//! - `100058` when an addition passes 128 bits, as an aggregate or over a whole
//!   partition, even if later rows bring the sum back;
//! - `100045` when the sum of a frame does, for a window that moves or grows;
//! - `100071` when the sum fits 128 bits but not 38 digits.
//!
//! The sum that an `AVG` is computed from ([`crate::aggregates`]) may pass 38 digits:
//! its average is checked, or the sum with `100046` where the average has the scale of
//! its argument.
//!
//! A `DISTINCT` sum has no order of its values, so only its total is checked. That isn't so
//! where the engine makes a plain sum over a `GROUP BY` of it, for a single argument.
//!
//! A sum of the engine's integers (literals, counts) stays one of 64 bits, but fails past
//! them rather than wrap. Other argument types go to the engine's `sum`.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BooleanArray, PrimitiveArray, new_empty_array};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Decimal128Type, DecimalType, FieldRef, i256};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions_aggregate::sum::sum_udaf;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::utils::AggregateOrderSensitivity;
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, EmitTo, GroupsAccumulator, ReversedUDAF,
    SetMonotonicity, Signature, StatisticsArgs, Volatility,
};
use snowmock_core::SfError;

use crate::aggregates::coerced;
use crate::arith::MAX_PRECISION;

/// The type that integers are added in.
const WHOLE: DataType = DataType::Decimal128(MAX_PRECISION, 0);

/// What a sum is for, which decides how it fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Use {
    /// The result of an aggregate, or of a window over a whole partition.
    Total,
    /// The sum of an average whose result has more places than its argument.
    Average,
    /// The sum of an average with the places of its argument.
    AverageAsWide,
    /// A window whose frame moves or grows.
    Frame,
}

/// The engine's `sum`, checked for fixed-point numbers.
pub(crate) fn function(purpose: Use) -> AggregateUDF {
    AggregateUDF::from(Sum {
        engine: sum_udaf(),
        purpose,
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Sum {
    engine: Arc<AggregateUDF>,
    purpose: Use,
    signature: Signature,
}

fn error(code: &str, sqlstate: &str, message: impl Into<String>) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, sqlstate, message)))
}

/// `value` at `scale`, as a sum of 38 digits.
fn checked(value: i128, scale: i8, purpose: Use) -> Result<i128> {
    if purpose == Use::Average || value.unsigned_abs() < 10_u128.pow(u32::from(MAX_PRECISION)) {
        return Ok(value);
    }
    let text = Decimal128Type::format_decimal(value, MAX_PRECISION, scale);
    Err(if purpose == Use::AverageAsWide {
        error(
            "100046",
            "22003",
            format!(
                "Number out of representable range: \
                 type FIXED[SB16]({MAX_PRECISION},{scale}){{nullable}}, value {text}"
            ),
        )
    } else {
        error(
            "100071",
            "22000",
            format!("Failed to cast variant value \"{text}\" to FIXED"),
        )
    })
}

fn overflow() -> DataFusionError {
    error("100058", "22000", "Value overflow in a SUM aggregate")
}

/// The scale of a fixed-point result.
fn scale_of(result: &DataType) -> Option<i8> {
    match result {
        DataType::Decimal128(_, scale) => Some(*scale),
        DataType::Int64 | DataType::UInt64 => Some(0),
        _ => None,
    }
}

/// `sum` as a value of the type `result`, one of those with a scale.
fn scalar(sum: Option<i128>, result: &DataType) -> Result<ScalarValue> {
    let past = |_| {
        DataFusionError::External(Box::new(SfError::not_supported(
            "a SUM of integers past 64 bits",
        )))
    };
    Ok(match result {
        DataType::Decimal128(p, s) => ScalarValue::Decimal128(sum, *p, *s),
        DataType::Int64 => ScalarValue::Int64(sum.map(i64::try_from).transpose().map_err(past)?),
        DataType::UInt64 => ScalarValue::UInt64(sum.map(u64::try_from).transpose().map_err(past)?),
        other => return internal_err!("SUM of fixed-point numbers as {other}"),
    })
}

impl AggregateUDFImpl for Sum {
    fn name(&self) -> &'static str {
        "sum"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        // A string is read as a `FLOAT` (recorded 2026-12-26, #569).
        if let [ty] = types
            && ty.is_string()
        {
            return Ok(vec![DataType::Float64]);
        }
        // A bare NULL adds up as a `NUMBER(18,0)` does (recorded 2026-12-26).
        if types == [DataType::Null] {
            return Ok(vec![DataType::Decimal128(18, 0)]);
        }
        coerced(&self.engine, types)
    }

    /// `NUMBER(min(38, p+12), s)` for a `NUMBER(p,s)` (recorded in #160, and for
    /// windows on 2026-12-26, #725), from planning on, so that what is computed
    /// from a sum has it too. The engine's integers sum to 64 bits.
    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        Ok(match arg_types {
            [DataType::Decimal128(p, s)] => {
                DataType::Decimal128(MAX_PRECISION.min(p.saturating_add(12)), *s)
            }
            _ => self.engine.return_type(arg_types)?,
        })
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let Some(scale) = scale_of(args.return_field.data_type()) else {
            return self.engine.accumulator(args);
        };
        let result = args.return_field.data_type().clone();
        if self.purpose == Use::Frame {
            return self.create_sliding_accumulator(args);
        }
        Ok(Box::new(Total {
            result,
            scale,
            purpose: self.purpose,
            sum: None,
            seen: args.is_distinct.then(HashMap::new),
        }))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        self.engine.state_fields(args)
    }

    fn groups_accumulator_supported(&self, args: AccumulatorArgs) -> bool {
        self.engine.groups_accumulator_supported(args)
    }

    fn create_groups_accumulator(
        &self,
        args: AccumulatorArgs,
    ) -> Result<Box<dyn GroupsAccumulator>> {
        let result = args.return_field.data_type().clone();
        let Some(scale) = scale_of(&result) else {
            return self.engine.create_groups_accumulator(args);
        };
        Ok(Box::new(Groups {
            result,
            scale,
            purpose: self.purpose,
            sums: Vec::new(),
        }))
    }

    fn create_sliding_accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let result = args.return_field.data_type().clone();
        let Some(scale) = scale_of(&result) else {
            return self.engine.create_sliding_accumulator(args);
        };
        Ok(Box::new(Frame {
            result,
            scale,
            sum: i256::ZERO,
            count: 0,
            seen: args.is_distinct.then(HashMap::new),
        }))
    }

    fn reverse_expr(&self) -> ReversedUDAF {
        ReversedUDAF::Identical
    }

    fn order_sensitivity(&self) -> AggregateOrderSensitivity {
        AggregateOrderSensitivity::Insensitive
    }

    fn set_monotonicity(&self, data_type: &DataType) -> SetMonotonicity {
        self.engine.inner().set_monotonicity(data_type)
    }

    fn value_from_stats(&self, args: &StatisticsArgs) -> Option<ScalarValue> {
        match args.return_type {
            DataType::Decimal128(..) => None,
            _ => self.engine.inner().value_from_stats(args),
        }
    }
}

/// The first array as fixed-point numbers.
fn fixed(arrays: &[ArrayRef]) -> Result<ArrayRef> {
    match arrays.first() {
        Some(array) if matches!(array.data_type(), DataType::Decimal128(..)) => {
            Ok(Arc::clone(array))
        }
        Some(array) if array.data_type().is_integer() => Ok(cast(array, &WHOLE)?),
        _ => internal_err!("SUM of fixed-point numbers given another type"),
    }
}

/// The values of a fixed-point array that aren't NULL.
fn values(array: &ArrayRef) -> impl Iterator<Item = i128> + '_ {
    array.as_primitive::<Decimal128Type>().iter().flatten()
}

/// One sum, in 128 bits.
#[derive(Debug)]
struct Total {
    result: DataType,
    scale: i8,
    purpose: Use,
    sum: Option<i128>,
    /// The values so far, for `DISTINCT`. They have no order, so they are added at the
    /// end, in 256 bits: only the total can pass 128.
    seen: Option<HashMap<i128, u64>>,
}

impl Total {
    fn add(&mut self, value: i128) -> Result<()> {
        if let Some(seen) = &mut self.seen {
            seen.insert(value, 1);
            return Ok(());
        }
        let sum = self.sum.unwrap_or(0).checked_add(value);
        self.sum = Some(sum.ok_or_else(overflow)?);
        Ok(())
    }
}

impl Accumulator for Total {
    fn update_batch(&mut self, arrays: &[ArrayRef]) -> Result<()> {
        let array = fixed(arrays)?;
        if self.seen.is_some() || array.null_count() > 0 {
            for value in values(&array) {
                self.add(value)?;
            }
        } else if !array.is_empty() {
            let mut sum = self.sum.unwrap_or(0);
            let mut passed = false;
            for value in array.as_primitive::<Decimal128Type>().values() {
                let (added, wrapped) = sum.overflowing_add(*value);
                sum = added;
                passed |= wrapped;
            }
            if passed {
                return Err(overflow());
            }
            self.sum = Some(sum);
        }
        Ok(())
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        if self.seen.is_none() {
            return self.update_batch(states);
        }
        // A list of values for each part.
        let parts = states.first().map(AsArray::as_list::<i32>);
        for part in parts.iter().flat_map(|parts| parts.iter()).flatten() {
            self.update_batch(&[part])?;
        }
        Ok(())
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let Some(seen) = &self.seen else {
            return Ok(vec![scalar(self.sum, &self.result)?]);
        };
        let values = seen
            .keys()
            .map(|value| scalar(Some(*value), &self.result))
            .collect::<Result<Vec<_>>>()?;
        Ok(vec![ScalarValue::List(ScalarValue::new_list(
            &values,
            &self.result,
            true,
        ))])
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let sum = match &self.seen {
            Some(seen) if !seen.is_empty() => {
                let sum = seen.keys().fold(i256::ZERO, |sum, value| {
                    sum.wrapping_add(i256::from_i128(*value))
                });
                Some(sum.to_i128().ok_or_else(overflow)?)
            }
            _ => self.sum,
        };
        let sum = sum.map(|sum| checked(sum, self.scale, self.purpose));
        scalar(sum.transpose()?, &self.result)
    }

    fn size(&self) -> usize {
        size_of_val(self) + seen_size(self.seen.as_ref())
    }
}

fn seen_size(seen: Option<&HashMap<i128, u64>>) -> usize {
    seen.map_or(0, |seen| seen.capacity() * size_of::<(i128, u64)>())
}

/// The sum of a frame that rows also leave.
#[derive(Debug)]
struct Frame {
    result: DataType,
    scale: i8,
    /// Wide enough for a frame that has a new row before the old one leaves it.
    sum: i256,
    count: u64,
    /// How often each value is in the frame, for `DISTINCT`.
    seen: Option<HashMap<i128, u64>>,
}

impl Accumulator for Frame {
    fn update_batch(&mut self, arrays: &[ArrayRef]) -> Result<()> {
        for value in values(&fixed(arrays)?) {
            self.count += 1;
            if let Some(seen) = &mut self.seen {
                let times = seen.entry(value).or_insert(0);
                *times += 1;
                if *times > 1 {
                    continue;
                }
            }
            self.sum = self.sum.wrapping_add(i256::from_i128(value));
        }
        Ok(())
    }

    fn retract_batch(&mut self, arrays: &[ArrayRef]) -> Result<()> {
        for value in values(&fixed(arrays)?) {
            self.count = self.count.saturating_sub(1);
            if let Some(seen) = &mut self.seen {
                let Some(times) = seen.get_mut(&value) else {
                    continue;
                };
                *times -= 1;
                if *times > 0 {
                    continue;
                }
                seen.remove(&value);
            }
            self.sum = self.sum.wrapping_sub(i256::from_i128(value));
        }
        Ok(())
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        if self.count == 0 {
            return scalar(None, &self.result);
        }
        let sum = self.sum.to_i128().ok_or_else(frame_overflow)?;
        let sum = checked(sum, self.scale, Use::Frame)?;
        scalar(Some(sum), &self.result)
    }

    fn size(&self) -> usize {
        size_of_val(self) + seen_size(self.seen.as_ref())
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        internal_err!("a partial SUM of a window frame")
    }

    fn merge_batch(&mut self, _states: &[ArrayRef]) -> Result<()> {
        internal_err!("a partial SUM of a window frame")
    }
}

/// The sum of a window's frame passed 128 bits.
pub(crate) fn frame_overflow() -> DataFusionError {
    error(
        "100045",
        "22003",
        "Numeric value is out of range, error: Window function intermediate result too large",
    )
}

/// The sums of many groups, `None` for one without a value yet.
#[derive(Debug)]
struct Groups {
    result: DataType,
    scale: i8,
    purpose: Use,
    sums: Vec<Option<i128>>,
}

impl Groups {
    fn array(&self, sums: Vec<Option<i128>>) -> Result<ArrayRef> {
        if !matches!(self.result, DataType::Decimal128(..)) {
            let sums = sums.into_iter().map(|sum| scalar(sum, &self.result));
            let sums = sums.collect::<Result<Vec<_>>>()?;
            if sums.is_empty() {
                return Ok(new_empty_array(&self.result));
            }
            return ScalarValue::iter_to_array(sums);
        }
        let sums: PrimitiveArray<Decimal128Type> = sums.into();
        Ok(Arc::new(sums.with_data_type(self.result.clone())))
    }
}

impl GroupsAccumulator for Groups {
    fn update_batch(
        &mut self,
        values: &[ArrayRef],
        group_indices: &[usize],
        opt_filter: Option<&BooleanArray>,
        total_num_groups: usize,
    ) -> Result<()> {
        self.sums.resize(total_num_groups, None);
        let values = fixed(values)?;
        let values = values.as_primitive::<Decimal128Type>();
        for (row, (group, value)) in group_indices.iter().zip(values).enumerate() {
            let Some(value) = value else {
                continue;
            };
            if opt_filter.is_some_and(|f| f.is_null(row) || !f.value(row)) {
                continue;
            }
            let sum = &mut self.sums[*group];
            let added = sum.unwrap_or(0).checked_add(value);
            *sum = Some(added.ok_or_else(overflow)?);
        }
        Ok(())
    }

    fn merge_batch(
        &mut self,
        values: &[ArrayRef],
        group_indices: &[usize],
        total_num_groups: usize,
    ) -> Result<()> {
        self.update_batch(values, group_indices, None, total_num_groups)
    }

    fn evaluate(&mut self, emit_to: EmitTo) -> Result<ArrayRef> {
        let sums = emit_to.take_needed(&mut self.sums);
        for sum in sums.iter().flatten() {
            checked(*sum, self.scale, self.purpose)?;
        }
        self.array(sums)
    }

    fn state(&mut self, emit_to: EmitTo) -> Result<Vec<ArrayRef>> {
        let sums = emit_to.take_needed(&mut self.sums);
        Ok(vec![self.array(sums)?])
    }

    fn convert_to_state(
        &self,
        values: &[ArrayRef],
        opt_filter: Option<&BooleanArray>,
    ) -> Result<Vec<ArrayRef>> {
        let values = fixed(values)?;
        let kept = values
            .as_primitive::<Decimal128Type>()
            .iter()
            .enumerate()
            .map(|(row, value)| {
                value.filter(|_| opt_filter.is_none_or(|f| f.is_valid(row) && f.value(row)))
            })
            .collect();
        Ok(vec![self.array(kept)?])
    }

    fn size(&self) -> usize {
        size_of_val(self) + self.sums.capacity() * size_of::<Option<i128>>()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use arrow::array::Decimal128Array;

    use super::*;

    fn distinct() -> Total {
        Total {
            result: WHOLE,
            scale: 0,
            purpose: Use::Total,
            sum: None,
            seen: Some(HashMap::new()),
        }
    }

    fn array(values: &[i128]) -> ArrayRef {
        let array = Decimal128Array::from(values.to_vec());
        Arc::new(array.with_precision_and_scale(MAX_PRECISION, 0).unwrap())
    }

    /// The values pass 128 bits in some orders, but their sum doesn't.
    #[test]
    fn a_distinct_sum_depends_on_no_order() {
        let (a, b) = (9 * 10_i128.pow(37), 89 * 10_i128.pow(36));
        let mut values = [a, b, 1, -a, -b, -b];
        for _ in 0..values.len() {
            values.rotate_left(1);
            let mut whole = distinct();
            for part in values.chunks(4) {
                let mut partial = distinct();
                partial.update_batch(&[array(part)]).unwrap();
                let state = partial.state().unwrap();
                let state: Vec<_> = state.iter().map(|s| s.to_array().unwrap()).collect();
                whole.merge_batch(&state).unwrap();
            }
            assert_eq!(whole.evaluate().unwrap(), scalar(Some(1), &WHOLE).unwrap());
        }
    }

    #[test]
    fn a_distinct_sum_past_128_bits_fails() {
        let mut total = distinct();
        assert_eq!(total.evaluate().unwrap(), scalar(None, &WHOLE).unwrap());
        let a = 9 * 10_i128.pow(37);
        total.update_batch(&[array(&[a, a - 1])]).unwrap();
        let error = total.evaluate().unwrap_err().to_string();
        assert!(error.contains("Value overflow"), "{error}");
    }
}
