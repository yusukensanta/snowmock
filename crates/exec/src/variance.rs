//! `VAR_POP` and `VAR_SAMP` (also `VARIANCE_POP`, `VARIANCE` and
//! `VARIANCE_SAMP`) over fixed-point numbers.
//!
//! Of a `NUMBER(p,s)` they are exact, as a `NUMBER(38, r)` with `r` the larger
//! of `s` and `min(2s + 6, 12)`, rounded half away from zero (recorded on
//! Snowflake 2026-12-26, #569), where the engine gives a `FLOAT`. Other types
//! go to the engine as `FLOAT`s.
//!
//! `STDDEV` of fixed-point numbers is the square root of that rounded variance,
//! as a `FLOAT`, and fails where the variance does (2026-12-27, #1066).

use std::cmp::{max, min};
use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{
    DataType, Decimal128Type, Decimal256Type, Field, FieldRef, Float64Type, Int64Type, i256,
};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions_aggregate::stddev::{stddev_pop_udaf, stddev_udaf};
use datafusion::functions_aggregate::variance::{var_pop_udaf, var_samp_udaf};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, GroupsAccumulator, Signature, Volatility,
};
use snowmock_core::SfError;

use crate::aggregates::coerced;
use crate::percentile;

const PRECISION: u8 = 38;

/// The two functions, in place of the engine's.
pub(crate) fn functions() -> [AggregateUDF; 2] {
    [false, true].map(|sample| {
        let (engine, aliases) = if sample {
            (var_samp_udaf(), ["variance", "variance_samp"].as_slice())
        } else {
            (var_pop_udaf(), ["variance_pop"].as_slice())
        };
        let mut all = engine.aliases().to_vec();
        all.extend(aliases.iter().map(ToString::to_string));
        AggregateUDF::from(Variance {
            sample,
            engine,
            aliases: all,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

/// `STDDEV` and `STDDEV_POP`: the roots of the variances of fixed-point numbers,
/// and the engine's over anything else, which also reads a string as a `FLOAT`.
pub(crate) fn deviations() -> [AggregateUDF; 2] {
    [true, false].map(|sample| {
        let engine = if sample {
            stddev_udaf()
        } else {
            stddev_pop_udaf()
        };
        AggregateUDF::from(Deviation {
            sample,
            engine,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Deviation {
    sample: bool,
    engine: Arc<AggregateUDF>,
    signature: Signature,
}

impl AggregateUDFImpl for Deviation {
    fn name(&self) -> &str {
        self.engine.name()
    }

    fn aliases(&self) -> &[String] {
        self.engine.aliases()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        if let [ty] = types {
            if ty.is_string() {
                return Ok(vec![DataType::Float64]);
            }
            if matches!(ty, DataType::Decimal128(..)) {
                return Ok(vec![ty.clone()]);
            }
            if ty.is_integer() {
                return Ok(vec![DataType::Decimal128(PRECISION, 0)]);
            }
        }
        coerced(&self.engine, types)
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        if matches!(types.first(), Some(DataType::Decimal128(..))) {
            return Ok(DataType::Float64);
        }
        self.engine.return_type(types)
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let ty = args.expr_fields.first().map(|f| f.data_type());
        let Some(&DataType::Decimal128(precision, scale)) = ty else {
            if args.is_distinct {
                return Ok(Box::new(DistinctFloats {
                    sample: self.sample,
                    seen: HashMap::new(),
                }));
            }
            return self.engine.accumulator(args);
        };
        Ok(Box::new(Root(Exact::new(
            self.sample,
            precision,
            scale,
            args.is_distinct,
        ))))
    }

    fn create_sliding_accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let ty = args.expr_fields.first().map(|f| f.data_type());
        if args.is_distinct || matches!(ty, Some(DataType::Decimal128(..))) {
            self.accumulator(args)
        } else {
            self.engine.create_sliding_accumulator(args)
        }
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        match args.input_fields.first().map(|f| f.data_type()) {
            Some(ty @ DataType::Decimal128(..)) => Ok(exact_state(&args, ty)),
            Some(ty) if args.is_distinct => Ok(vec![percentile::state_field(args.name, ty)]),
            _ => self.engine.state_fields(args),
        }
    }

    fn groups_accumulator_supported(&self, args: AccumulatorArgs) -> bool {
        let ty = args.expr_fields.first().map(|f| f.data_type());
        !args.is_distinct
            && !matches!(ty, Some(DataType::Decimal128(..)))
            && self.engine.groups_accumulator_supported(args)
    }

    fn create_groups_accumulator(
        &self,
        args: AccumulatorArgs,
    ) -> Result<Box<dyn GroupsAccumulator>> {
        self.engine.create_groups_accumulator(args)
    }
}

/// The state of [`Exact`] over values of the type `ty`.
fn exact_state(args: &StateFieldsArgs, ty: &DataType) -> Vec<FieldRef> {
    // The values themselves: the sums of two parts can share some.
    if args.is_distinct {
        return vec![percentile::state_field(args.name, ty)];
    }
    let whole = DataType::Decimal256(76, 0);
    [
        ("count", DataType::Int64),
        ("sum", whole.clone()),
        ("squares", whole),
    ]
    .into_iter()
    .map(|(part, ty)| Arc::new(Field::new(format!("{}[{part}]", args.name), ty, true)))
    .collect()
}

/// The square root of the variance that [`Exact`] gives.
#[derive(Debug)]
struct Root(Exact);

impl Accumulator for Root {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        self.0.update_batch(values)
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        self.0.retract_batch(values)
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let scale = i32::from(result_scale(self.0.scale));
        // Read from its text, as the closest `FLOAT` to the `NUMBER`.
        let number = |v: i128| format!("{v}e{}", -scale).parse::<f64>();
        let root = self.0.variance()?.map(|v| number(v).map(f64::sqrt));
        let root = root.transpose().map_err(|e| {
            DataFusionError::Internal(format!("a variance that isn't a number: {e}"))
        })?;
        Ok(ScalarValue::Float64(root))
    }

    fn size(&self) -> usize {
        self.0.size()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        self.0.state()
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        self.0.merge_batch(states)
    }
}

/// `STDDEV(DISTINCT x)` of `FLOAT`s, which the engine doesn't have.
#[derive(Debug)]
struct DistinctFloats {
    sample: bool,
    /// How often each value is in the frame, by its bits.
    seen: HashMap<u64, u64>,
}

impl DistinctFloats {
    fn values(values: &[ArrayRef]) -> Result<Vec<u64>> {
        let Some(array) = values.first() else {
            return Ok(Vec::new());
        };
        let Some(array) = array.as_primitive_opt::<Float64Type>() else {
            return internal_err!("a deviation of floats given {}", array.data_type());
        };
        // One zero, and one NaN.
        let one = |v: f64| if v.is_nan() { f64::NAN } else { v + 0.0 };
        Ok(array.iter().flatten().map(|v| one(v).to_bits()).collect())
    }
}

impl Accumulator for DistinctFloats {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        for value in Self::values(values)? {
            *self.seen.entry(value).or_insert(0) += 1;
        }
        Ok(())
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        for value in Self::values(values)? {
            if let Some(times) = self.seen.get_mut(&value) {
                *times -= 1;
                if *times == 0 {
                    self.seen.remove(&value);
                }
            }
        }
        Ok(())
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        // In one order, so that equal sets give equal digits.
        let mut values: Vec<f64> = self.seen.keys().map(|b| f64::from_bits(*b)).collect();
        values.sort_by(f64::total_cmp);
        let (mut count, mut mean, mut squares) = (0.0, 0.0, 0.0);
        for value in values {
            count += 1.0;
            let off = value - mean;
            mean += off / count;
            squares += off * (value - mean);
        }
        let others = if self.sample { count - 1.0 } else { count };
        let some = self.seen.len() > usize::from(self.sample);
        Ok(ScalarValue::Float64(
            some.then(|| (squares / others).sqrt()),
        ))
    }

    fn size(&self) -> usize {
        size_of_val(self) + self.seen.capacity() * size_of::<(u64, u64)>()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let values: Vec<_> = self
            .seen
            .keys()
            .map(|b| ScalarValue::Float64(Some(f64::from_bits(*b))))
            .collect();
        let list = ScalarValue::new_list_nullable(&values, &DataType::Float64);
        Ok(vec![ScalarValue::List(list)])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let Some(lists) = states.first() else {
            return internal_err!("a deviation of distinct numbers has one state");
        };
        for list in lists.as_list::<i32>().iter().flatten() {
            self.update_batch(&[list])?;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Variance {
    sample: bool,
    engine: Arc<AggregateUDF>,
    aliases: Vec<String>,
    signature: Signature,
}

/// The scale of the variance of numbers of scale `s`.
fn result_scale(s: i8) -> i8 {
    max(s, min(s.saturating_mul(2).saturating_add(6), 12))
}

/// `100046`.
fn out_of_range() -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(
        "100046",
        "22003",
        "Number out of representable range",
    )))
}

impl AggregateUDFImpl for Variance {
    fn name(&self) -> &str {
        self.engine.name()
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let [ty] = types else {
            return datafusion::common::plan_err!("a variance takes one argument");
        };
        Ok(vec![match ty {
            DataType::Decimal128(..) => ty.clone(),
            ty if ty.is_integer() => DataType::Decimal128(PRECISION, 0),
            // A `NULL` is a whole number, and its variance has that type.
            DataType::Null => DataType::Decimal128(9, 0),
            ty if ty.is_floating() || ty.is_string() => DataType::Float64,
            // Snowflake refuses a boolean.
            ty => return datafusion::common::plan_err!("a variance of {ty}"),
        }])
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        match types.first() {
            Some(DataType::Decimal128(_, s)) => {
                Ok(DataType::Decimal128(PRECISION, result_scale(*s)))
            }
            _ => self.engine.return_type(types),
        }
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let Some(&DataType::Decimal128(precision, scale)) =
            args.expr_fields.first().map(|f| f.data_type())
        else {
            return self.engine.accumulator(args);
        };
        let exact = Exact::new(self.sample, precision, scale, args.is_distinct);
        Ok(Box::new(exact))
    }

    fn create_sliding_accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let ty = args.expr_fields.first().map(|f| f.data_type());
        if matches!(ty, Some(DataType::Decimal128(..))) {
            self.accumulator(args)
        } else {
            self.engine.create_sliding_accumulator(args)
        }
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let ty = args.input_fields.first().map(|f| f.data_type());
        let Some(ty @ DataType::Decimal128(..)) = ty else {
            return self.engine.state_fields(args);
        };
        Ok(exact_state(&args, ty))
    }

    fn groups_accumulator_supported(&self, args: AccumulatorArgs) -> bool {
        let ty = args.expr_fields.first().map(|f| f.data_type());
        !matches!(ty, Some(DataType::Decimal128(..)))
            && self.engine.groups_accumulator_supported(args)
    }

    fn create_groups_accumulator(
        &self,
        args: AccumulatorArgs,
    ) -> Result<Box<dyn GroupsAccumulator>> {
        self.engine.create_groups_accumulator(args)
    }
}

/// The sums that a variance is made of, exact, over unscaled values.
#[derive(Debug)]
struct Exact {
    sample: bool,
    precision: u8,
    scale: i8,
    count: i64,
    sum: i256,
    squares: i256,
    /// How often each value is in the frame, for `DISTINCT`.
    seen: Option<HashMap<i128, u64>>,
}

impl Exact {
    fn new(sample: bool, precision: u8, scale: i8, distinct: bool) -> Self {
        Self {
            sample,
            precision,
            scale,
            count: 0,
            sum: i256::ZERO,
            squares: i256::ZERO,
            seen: distinct.then(HashMap::new),
        }
    }

    fn values(values: &[ArrayRef]) -> Result<Vec<i128>> {
        let Some(array) = values.first() else {
            return Ok(Vec::new());
        };
        let Some(array) = array.as_primitive_opt::<Decimal128Type>() else {
            return internal_err!(
                "a variance of fixed-point numbers given {}",
                array.data_type()
            );
        };
        Ok(array.iter().flatten().collect())
    }

    fn add(&mut self, value: i128, sign: i64) -> Result<()> {
        let value = i256::from_i128(value);
        let times = i256::from_i128(i128::from(sign));
        let square = value.checked_mul(value).and_then(|v| v.checked_mul(times));
        self.squares = square
            .and_then(|v| self.squares.checked_add(v))
            .ok_or_else(out_of_range)?;
        self.sum = self.sum.wrapping_add(value.wrapping_mul(times));
        self.count += sign;
        Ok(())
    }

    fn variance(&self) -> Result<Option<i128>> {
        let n = i256::from_i128(i128::from(self.count));
        if self.count == 0 || (self.sample && self.count == 1) {
            return Ok(None);
        }
        let others = if self.sample { n - i256::ONE } else { n };
        let over = self.squares.checked_mul(n);
        let square = self.sum.checked_mul(self.sum);
        let numerator = over.zip(square).and_then(|(a, b)| a.checked_sub(b));
        let ten = |to: i8| i256::from_i128(10).checked_pow(u32::try_from(to).unwrap_or(0));
        // The numbers are squared, so their places are twice as many.
        let places = result_scale(self.scale) - 2 * self.scale;
        let numerator = numerator
            .zip(ten(places))
            .and_then(|(a, b)| a.checked_mul(b));
        let denominator = n.checked_mul(others).zip(ten(-places));
        let denominator = denominator.and_then(|(a, b)| a.checked_mul(b));
        let (Some(numerator), Some(denominator)) = (numerator, denominator) else {
            return Err(out_of_range());
        };
        let (mut quotient, rest) = (numerator / denominator, numerator % denominator);
        // Never negative.
        if rest.wrapping_mul(i256::from_i128(2)) >= denominator {
            quotient = quotient.wrapping_add(i256::ONE);
        }
        let limit = 10_i128.pow(u32::from(PRECISION));
        quotient
            .to_i128()
            .filter(|v| *v < limit)
            .map(Some)
            .ok_or_else(out_of_range)
    }
}

impl Accumulator for Exact {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        for value in Self::values(values)? {
            if let Some(seen) = &mut self.seen {
                let times = seen.entry(value).or_insert(0);
                *times += 1;
                if *times > 1 {
                    continue;
                }
            }
            self.add(value, 1)?;
        }
        Ok(())
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        for value in Self::values(values)? {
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
            self.add(value, -1)?;
        }
        Ok(())
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        Ok(ScalarValue::Decimal128(
            self.variance()?,
            PRECISION,
            result_scale(self.scale),
        ))
    }

    fn size(&self) -> usize {
        size_of_val(self)
            + self
                .seen
                .as_ref()
                .map_or(0, |s| s.capacity() * size_of::<(i128, u64)>())
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        if let Some(seen) = &self.seen {
            let (precision, scale) = (self.precision, self.scale);
            let values: Vec<_> = seen
                .keys()
                .map(|v| ScalarValue::Decimal128(Some(*v), precision, scale))
                .collect();
            let ty = DataType::Decimal128(precision, scale);
            let list = ScalarValue::new_list_nullable(&values, &ty);
            return Ok(vec![ScalarValue::List(list)]);
        }
        Ok(vec![
            ScalarValue::from(self.count),
            ScalarValue::Decimal256(Some(self.sum), 76, 0),
            ScalarValue::Decimal256(Some(self.squares), 76, 0),
        ])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        if self.seen.is_some() {
            let Some(lists) = states.first() else {
                return internal_err!("a variance of distinct numbers has one state");
            };
            for list in lists.as_list::<i32>().iter().flatten() {
                self.update_batch(&[list])?;
            }
            return Ok(());
        }
        let [counts, sums, squares] = states else {
            return internal_err!("a variance has three states");
        };
        let counts = counts.as_primitive::<Int64Type>();
        let sums = sums.as_primitive::<Decimal256Type>();
        let squares = squares.as_primitive::<Decimal256Type>();
        for row in 0..counts.len() {
            if counts.is_null(row) {
                continue;
            }
            self.count += counts.value(row);
            self.sum = self.sum.wrapping_add(sums.value(row));
            self.squares = self
                .squares
                .checked_add(squares.value(row))
                .ok_or_else(out_of_range)?;
        }
        Ok(())
    }
}
