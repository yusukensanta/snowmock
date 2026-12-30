//! `AVG` over fixed-point numbers, typed while the statement is planned.
//!
//! The expressions around an average take their own types from its type, so
//! it has to be Snowflake's from the start. [`Average`] stands in for the
//! engine's `avg` and gives:
//!
//! - as an aggregate, and as a window function over a cumulative frame,
//!   [`aggregates::avg_type`], rounded half away from zero (recorded in #160
//!   and on Snowflake 2026-12-23);
//! - as a window function over a whole partition or a `ROWS` frame,
//!   `NUMBER(min(38, p+15), s+3)`, cut (recorded on Snowflake 2026-12-23).
//!   [`Planner`] picks this one.
//!
//! A window whose sum or average doesn't fit fails as on Snowflake (recorded 2026-12-25).
//! [`Planner`] also gives a window `SUM` its kind ([`crate::sum`]).
//!
//! An aggregate is then rewritten into a sum and a count ([`aggregates`]); a
//! window runs [`Exact`]. Other argument types go to the engine's `avg`.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Decimal128Type, DecimalType, FieldRef, i256};
use datafusion::common::{ScalarValue, internal_err, not_impl_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions_aggregate::average::avg_udaf;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawWindowExpr,
};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, GroupsAccumulator, Signature, Volatility,
    WindowFrameBound, WindowFrameUnits, WindowFunctionDefinition,
};
use snowmock_core::SfError;

use crate::aggregates::{avg_type, coerced, operand};
use crate::arith::MAX_PRECISION;
use crate::sum::{self, Use, frame_overflow};
use crate::summaries;

/// The engine's `avg` with Snowflake's types for fixed-point numbers.
pub(crate) fn function() -> AggregateUDF {
    AggregateUDF::from(Average::new(false))
}

/// The type over a whole partition or a `ROWS` frame, and of `AVG(DISTINCT x)`.
///
/// # Errors
/// `001814` when the scale passes 38. The 41 digits in it are recorded for 37 and 38.
pub(crate) fn window_type(p: u8, s: i8) -> Result<(u8, i8)> {
    let scale = s.saturating_add(3);
    if u8::try_from(scale).is_ok_and(|scale| scale > MAX_PRECISION) {
        return Err(DataFusionError::External(Box::new(SfError::new(
            "001814",
            "22000",
            format!("SQL compilation error: \nInvalid intermediate datatype: NUMBER(41,{scale})."),
        ))));
    }
    let digits = p.saturating_add(15).min(MAX_PRECISION);
    Ok((digits.max(u8::try_from(scale).unwrap_or(0)), scale))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Average {
    engine: Arc<AggregateUDF>,
    /// Over a whole partition or a `ROWS` frame.
    window: bool,
    signature: Signature,
}

impl Average {
    fn new(window: bool) -> Self {
        Self {
            engine: avg_udaf(),
            window,
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }

    /// The argument's scale and the result type, for a fixed-point argument.
    fn fixed(&self, arg: &DataType) -> Result<Option<(i8, (u8, i8))>> {
        let Some((p, s, _)) = operand(arg) else {
            return Ok(None);
        };
        let result = if self.window {
            window_type(p, s)?
        } else {
            avg_type(p, s)
        };
        Ok(Some((s, result)))
    }

    fn exact(&self, args: &AccumulatorArgs) -> Option<Exact> {
        let arg = args.expr_fields.first()?.data_type();
        let (scale, result) = self.fixed(arg).ok()??;
        Some(Exact {
            scale,
            result,
            cut: self.window,
            sum: i256::ZERO,
            count: 0,
            seen: args.is_distinct.then(HashMap::new),
        })
    }
}

impl AggregateUDFImpl for Average {
    fn name(&self) -> &'static str {
        "avg"
    }

    fn aliases(&self) -> &[String] {
        self.engine.aliases()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        // A bare NULL averages as a `NUMBER(18,0)` does (recorded 2026-12-26).
        if arg_types == [DataType::Null] {
            return Ok(vec![DataType::Decimal128(18, 0)]);
        }
        if let [arg] = arg_types
            && operand(arg).is_some()
        {
            return Ok(arg_types.to_vec());
        }
        // A string is read as a `FLOAT` (recorded 2026-12-26, #569).
        if let [arg] = arg_types
            && arg.is_string()
        {
            return Ok(vec![DataType::Float64]);
        }
        coerced(&self.engine, arg_types)
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        match arg_types {
            [arg] => match self.fixed(arg)? {
                Some((_, (p, s))) => Ok(DataType::Decimal128(p, s)),
                None => self.engine.return_type(arg_types),
            },
            _ => self.engine.return_type(arg_types),
        }
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        match self.exact(&args) {
            Some(exact) => Ok(Box::new(exact)),
            None => self.engine.accumulator(args),
        }
    }

    fn create_sliding_accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        match self.exact(&args) {
            Some(exact) => Ok(Box::new(exact)),
            None => self.engine.create_sliding_accumulator(args),
        }
    }

    // Aggregates over fixed-point numbers are rewritten before they run, so
    // only the engine's types are aggregated in parts or by groups.
    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        self.engine.state_fields(args)
    }

    fn groups_accumulator_supported(&self, args: AccumulatorArgs) -> bool {
        self.exact(&args).is_none() && self.engine.groups_accumulator_supported(args)
    }

    fn create_groups_accumulator(
        &self,
        args: AccumulatorArgs,
    ) -> Result<Box<dyn GroupsAccumulator>> {
        self.engine.create_groups_accumulator(args)
    }
}

/// An exact average of one window frame.
#[derive(Debug)]
struct Exact {
    /// The argument's scale.
    scale: i8,
    result: (u8, i8),
    /// Cut the places past the result's, rather than round.
    cut: bool,
    sum: i256,
    count: u64,
    /// How often each value is in the frame, for `DISTINCT`.
    seen: Option<HashMap<i128, u64>>,
}

impl Exact {
    /// The values of the first array that are not NULL, at the argument's
    /// scale.
    fn values(&self, values: &[ArrayRef]) -> Result<Vec<i128>> {
        let Some(array) = values.first() else {
            return Ok(Vec::new());
        };
        // Any other type would be rounded to the argument's scale.
        if !matches!(array.data_type(), DataType::Decimal128(..)) && !array.data_type().is_integer()
        {
            return internal_err!("AVG of fixed-point numbers given {}", array.data_type());
        }
        let array = cast(array, &DataType::Decimal128(MAX_PRECISION, self.scale))?;
        Ok(array
            .as_primitive::<Decimal128Type>()
            .iter()
            .flatten()
            .collect())
    }

    fn average(&self) -> Result<Option<i128>> {
        if self.count == 0 {
            return Ok(None);
        }
        let (precision, scale) = self.result;
        let places = u32::from(u8::try_from(scale - self.scale).unwrap_or(0));
        let count = i256::from_i128(i128::from(self.count));
        // A sum in 128 bits, but for a whole partition.
        if !self.cut && self.sum.to_i128().is_none() {
            return Err(frame_overflow());
        }
        let out_of_range = || {
            // Recorded for a whole partition: the average at the argument's scale.
            let detail = match (self.sum / count).to_i128() {
                Some(value) if self.cut => format!(
                    ": type FIXED[SB16]({precision},{scale}){{nullable}}, value {}",
                    Decimal128Type::format_decimal(value, MAX_PRECISION, self.scale)
                ),
                _ => String::new(),
            };
            DataFusionError::External(Box::new(SfError::new(
                "100046",
                "22003",
                format!("Number out of representable range{detail}"),
            )))
        };
        let scaled = i256::from_i128(10)
            .checked_pow(places)
            .and_then(|f| self.sum.checked_mul(f))
            .ok_or_else(out_of_range)?;
        let (mut quotient, rest) = (scaled / count, scaled % count);
        if !self.cut && rest.wrapping_abs().wrapping_mul(i256::from_i128(2)) >= count {
            let away = if scaled.is_negative() { -1 } else { 1 };
            quotient = quotient.wrapping_add(i256::from_i128(away));
        }
        let limit = 10_i128.pow(u32::from(precision));
        quotient
            .to_i128()
            .filter(|v| v.unsigned_abs() < limit.unsigned_abs())
            .map(Some)
            .ok_or_else(out_of_range)
    }
}

impl Accumulator for Exact {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        for value in self.values(values)? {
            if let Some(seen) = &mut self.seen {
                let times = seen.entry(value).or_insert(0);
                *times += 1;
                if *times > 1 {
                    continue;
                }
            }
            self.sum = self.sum.wrapping_add(i256::from_i128(value));
            self.count += 1;
        }
        Ok(())
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        for value in self.values(values)? {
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
            self.count -= 1;
        }
        Ok(())
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let (precision, scale) = self.result;
        Ok(ScalarValue::Decimal128(self.average()?, precision, scale))
    }

    fn size(&self) -> usize {
        size_of_val(self)
            + self
                .seen
                .as_ref()
                .map_or(0, |s| s.capacity() * size_of::<(i128, u64)>())
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        not_impl_err!("a partial AVG of fixed-point numbers")
    }

    fn merge_batch(&mut self, _states: &[ArrayRef]) -> Result<()> {
        not_impl_err!("a partial AVG of fixed-point numbers")
    }
}

/// Gives a window `AVG` over a whole partition or a `ROWS` frame its type. A
/// cumulative one (`RANGE` up to the current row, what `ORDER BY` alone
/// means) keeps the aggregate's.
#[derive(Debug)]
pub(crate) struct Planner {
    window: Arc<AggregateUDF>,
    /// `SUM` over a whole partition, and over a frame that moves or grows.
    total: Arc<AggregateUDF>,
    frame: Arc<AggregateUDF>,
}

impl Planner {
    pub(crate) fn new() -> Self {
        Self {
            window: Arc::new(AggregateUDF::from(Average::new(true))),
            total: Arc::new(sum::function(Use::Total)),
            frame: Arc::new(sum::function(Use::Frame)),
        }
    }
}

impl ExprPlanner for Planner {
    fn plan_aggregate(
        &self,
        mut expr: RawAggregateExpr,
    ) -> Result<PlannerResult<RawAggregateExpr>> {
        if expr.distinct && expr.func.name() == "avg" {
            expr.func = Arc::clone(&self.window);
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_window(&self, mut expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        let is = |name: &str| {
            matches!(
                &expr.func_def,
                WindowFunctionDefinition::AggregateUDF(f) if f.name() == name
            )
        };
        let (avg, sum) = (is("avg"), is("sum"));
        let frame = &expr.window_frame;
        let cumulative = !expr.order_by.is_empty()
            && frame.units == WindowFrameUnits::Range
            && !matches!(&frame.end_bound, WindowFrameBound::Following(v) if v.is_null());
        let unbounded = |bound: &WindowFrameBound| match bound {
            WindowFrameBound::Preceding(v) | WindowFrameBound::Following(v) => v.is_null(),
            WindowFrameBound::CurrentRow => false,
        };
        let whole = (expr.order_by.is_empty() && frame.units == WindowFrameUnits::Range)
            || (unbounded(&frame.start_bound) && unbounded(&frame.end_bound));
        if let WindowFunctionDefinition::AggregateUDF(f) = &expr.func_def
            && let Some(shape) = summaries::windowed(f.name())
        {
            expr.func_def = WindowFunctionDefinition::AggregateUDF(Arc::new(shape));
        }
        let function = match (avg, sum) {
            (true, _) if !cumulative => Some(&self.window),
            (_, true) if whole => Some(&self.total),
            (_, true) => Some(&self.frame),
            _ => None,
        };
        if let Some(function) = function {
            expr.func_def = WindowFunctionDefinition::AggregateUDF(Arc::clone(function));
        }
        Ok(PlannerResult::Original(expr))
    }
}
