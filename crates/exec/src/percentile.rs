//! `PERCENTILE_CONT` over numbers and strings, and `MEDIAN` of strings (recorded
//! on Snowflake 2026-12-26, #569).
//!
//! - Of a `NUMBER(p,s)` it has the type of its `MEDIAN`, and is exact, rounded
//!   half away from zero. The engine keeps the argument's type, so it cut the
//!   part between two values off.
//! - Strings are sorted as strings and then read as `NUMBER(9,0)`, so `'2.5'` is
//!   3. The result is a `NUMBER(12,3)`.
//! - A percentile outside 0 to 1 fails with `100050`, also without rows.
//!
//! - A `VARIANT` is ordered as one, numbers before strings and a JSON `null` last,
//!   and each value is then read as a `NUMBER(9,0)`; the result is a
//!   `NUMBER(12,3)`, NULL where it needs a `null`.
//!
//! Of a `FLOAT` it is computed in doubles ([`Floats`], recorded 2026-12-29). The
//! engine keeps six digits of the part between two values.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Float64Array, ListArray};
use arrow::buffer::OffsetBuffer;
use arrow::compute::cast;
use arrow::compute::kernels::cast_utils::parse_decimal;
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef, Float64Type, i256};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::functions_aggregate::percentile_cont::percentile_cont_udaf;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, Signature, Volatility,
};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{CastExpr, Column};
use snowmock_core::SfError;

use crate::median;
use crate::summaries::literal;
use crate::variant::VARIANT_TEXT;
use crate::variant::json::{self, Json, Number};

pub(crate) fn function() -> AggregateUDF {
    AggregateUDF::from(PercentileCont {
        engine: percentile_cont_udaf(),
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct PercentileCont {
    engine: Arc<AggregateUDF>,
    signature: Signature,
}

/// The digits of the number that a string is read as, and the result's type.
const TEXT_DIGITS: u8 = 9;
pub(crate) const TEXT_TYPE: DataType = DataType::Decimal128(12, 3);

fn failed(code: &str, state: &str, message: String) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, state, message)))
}

/// How an error shows `expr`: a column by its name, also one that is cast.
fn shown(expr: &Arc<dyn PhysicalExpr>) -> String {
    if let Some(column) = expr.downcast_ref::<Column>() {
        return column.name().to_string();
    }
    match expr.downcast_ref::<CastExpr>() {
        Some(cast) => shown(cast.expr()),
        None => expr.to_string(),
    }
}

/// Whether [`Ordered`] takes values of type `ty`.
fn exact(ty: &DataType) -> bool {
    matches!(ty, DataType::Decimal128(..) | DataType::Utf8)
}

impl AggregateUDFImpl for PercentileCont {
    fn name(&self) -> &'static str {
        "percentile_cont"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let [value, _] = types else {
            return datafusion::common::plan_err!("PERCENTILE_CONT takes a value and a percentile");
        };
        let value = match value {
            DataType::Decimal128(..) => value.clone(),
            ty if ty.is_integer() => DataType::Decimal128(38, 0),
            ty if ty.is_string() => DataType::Utf8,
            DataType::Null => DataType::Decimal128(9, 0),
            ty if ty.is_floating() => DataType::Float64,
            // Refused below, where the column's scale is known.
            ty if median::unordered(ty) => ty.clone(),
            ty => return datafusion::common::plan_err!("PERCENTILE_CONT of {ty}"),
        };
        Ok(vec![value, DataType::Float64])
    }

    fn return_field(&self, arg_fields: &[FieldRef]) -> Result<FieldRef> {
        if let Some(field) = arg_fields.first()
            && median::unordered(field.data_type())
        {
            return Err(median::incompatible(field)?);
        }
        let types: Vec<_> = arg_fields.iter().map(|f| f.data_type().clone()).collect();
        let ty = self.return_type(&types)?;
        Ok(Arc::new(Field::new(self.name(), ty, true)))
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        Ok(match types.first() {
            Some(DataType::Decimal128(p, s)) => {
                let (precision, scale) = median::result_type(*p, *s)?;
                DataType::Decimal128(precision, scale)
            }
            Some(DataType::Utf8) => TEXT_TYPE,
            _ => DataType::Float64,
        })
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let share = args.exprs.get(1);
        let Some(ScalarValue::Float64(Some(percentile))) = share.and_then(literal) else {
            // `snowmock-sql` refuses what is written as anything but a constant. This is
            // a column (recorded on Snowflake 2026-12-29).
            let shown = share.map_or_else(String::new, shown);
            let message = format!(
                "SQL compilation error:\nargument 1 to function PERCENTILE_CONT needs to be \
                 constant, found '{shown}'"
            );
            return Err(failed("001015", "22023", message));
        };
        if !(0.0..=1.0).contains(&percentile) {
            let message = format!(
                "Invalid parameter value: {percentile}. Reason: percentile must be between 0 \
                 and 1"
            );
            return Err(failed("100050", "22023", message));
        }
        let ty = args.expr_fields[0].data_type();
        let descending = args.order_bys.first().is_some_and(|o| o.options.descending);
        if *ty == DataType::Float64 {
            return Ok(Box::new(Floats {
                values: Vec::new(),
                percentile,
                descending,
                distinct: args.is_distinct,
            }));
        }
        if !exact(ty) {
            return self.engine.accumulator(args);
        }
        let result = self.return_type(std::slice::from_ref(ty))?;
        let values = Ordered::new(ty, &result, percentile, descending, args.is_distinct)?;
        Ok(Box::new(
            values.of_variants(is_variant(&args.expr_fields[0])),
        ))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let ty = args.input_fields[0].data_type();
        if !exact(ty) && *ty != DataType::Float64 {
            return self.engine.state_fields(args);
        }
        Ok(vec![state_field(args.name, ty)])
    }

    fn supports_within_group_clause(&self) -> bool {
        true
    }
}

/// Whether `field` holds the texts of `VARIANT` values.
pub(crate) fn is_variant(field: &FieldRef) -> bool {
    field.metadata().contains_key(VARIANT_TEXT)
}

/// Where a `VARIANT` value stands among others, and the whole number that it is:
/// none for a JSON `null`.
fn variant_key(text: &str) -> Result<(u8, Option<i128>, String)> {
    let value = json::read(text).map_err(crate::int_args::sf)?;
    let out_of_range = |value: &str| {
        let message = format!("Number out of representable range: type FIXED, value {value}");
        failed("100046", "22003", message)
    };
    let cast = |value: &str| {
        let message = format!("Failed to cast variant value {value} to FIXED");
        failed("100071", "22000", message)
    };
    let number = |number: i128| {
        if number.unsigned_abs() < 10_u128.pow(u32::from(TEXT_DIGITS)) {
            Ok(Some(number))
        } else {
            Err(out_of_range(text))
        }
    };
    Ok(match value {
        Json::Number(Number::Fixed { .. } | Number::Double(_)) => {
            let whole = parse_decimal::<Decimal128Type>(text, 38, 0);
            (
                0,
                number(whole.map_err(|_| out_of_range(text))?)?,
                String::new(),
            )
        }
        Json::String(string) => {
            let whole = parse_decimal::<Decimal128Type>(string.trim(), 38, 0);
            (1, number(whole.map_err(|_| cast(text))?)?, string)
        }
        Json::Null => (2, None, String::new()),
        Json::Bool(value) => (0, Some(i128::from(value)), String::new()),
        Json::Typed(_) => {
            let what = "MEDIAN or PERCENTILE_CONT of a VARIANT that holds a date or binary";
            return Err(crate::int_args::sf(SfError::not_supported(what)));
        }
        Json::Undefined | Json::Array(_) | Json::Object(_) => return Err(cast(text)),
    })
}

/// The partial state of [`Ordered`]: its values of type `ty`.
pub(crate) fn state_field(name: &str, ty: &DataType) -> FieldRef {
    let values = Arc::new(Field::new_list_field(ty.clone(), true));
    Arc::new(Field::new(
        format!("{name}[values]"),
        DataType::List(values),
        true,
    ))
}

/// The `FLOAT`s of a group, to take one percentile of.
#[derive(Debug)]
struct Floats {
    values: Vec<f64>,
    percentile: f64,
    descending: bool,
    distinct: bool,
}

impl Floats {
    /// Snowflake's one NaN is above every number, whatever its sign.
    fn order(descending: bool) -> impl Fn(&f64, &f64) -> Ordering {
        move |a, b| {
            let order = a
                .partial_cmp(b)
                .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()));
            if descending { order.reverse() } else { order }
        }
    }

    /// Between the values below and above the place, by how near it is to each.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    #[allow(clippy::cast_sign_loss, clippy::float_cmp)]
    fn percentile(&self) -> Option<f64> {
        let order = Self::order(self.descending);
        let mut values = self.values.clone();
        if self.distinct {
            values.sort_unstable_by(&order);
            values.dedup_by(|a, b| order(a, b).is_eq());
        }
        let last = values.len().checked_sub(1)?;
        let place = self.percentile * last as f64;
        let below = (place.floor() as usize).min(last);
        let rest = place.floor() + 1.0 - place;
        let (_, low, above) = values.select_nth_unstable_by(below, &order);
        let low = *low;
        let high = above.iter().copied().min_by(&order).unwrap_or(low);
        // An infinity has no part of its own.
        Some(if rest == 1.0 || low == high {
            low
        } else {
            low * rest + high * (1.0 - rest)
        })
    }
}

impl Accumulator for Floats {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        if let Some(array) = values.first() {
            let array = cast(array, &DataType::Float64)?;
            let floats = array.as_primitive::<Float64Type>();
            if floats.null_count() == 0 {
                self.values.extend_from_slice(floats.values());
            } else {
                self.values.extend(floats.iter().flatten());
            }
        }
        Ok(())
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        if let Some(array) = values.first() {
            let array = cast(array, &DataType::Float64)?;
            for gone in array.as_primitive::<Float64Type>().iter().flatten() {
                let same = |v: &f64| v.to_bits() == gone.to_bits();
                if let Some(at) = self.values.iter().position(same) {
                    self.values.swap_remove(at);
                }
            }
        }
        Ok(())
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        Ok(ScalarValue::Float64(self.percentile()))
    }

    fn size(&self) -> usize {
        size_of_val(self) + self.values.capacity() * size_of::<f64>()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let values = Float64Array::from(std::mem::take(&mut self.values));
        let field = Arc::new(Field::new_list_field(DataType::Float64, true));
        let offsets = OffsetBuffer::from_lengths([values.len()]);
        let list = ListArray::new(field, offsets, Arc::new(values), None);
        Ok(vec![ScalarValue::List(Arc::new(list))])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let Some(lists) = states.first() else {
            return Ok(());
        };
        for list in lists.as_list::<i32>().iter().flatten() {
            self.update_batch(&[list])?;
        }
        Ok(())
    }
}

/// The values of a group, to take one percentile of.
#[derive(Debug)]
pub(crate) struct Ordered {
    values: Vec<ScalarValue>,
    /// The values' type and the result's.
    from: DataType,
    result: (u8, i8),
    /// The percentile as a fraction.
    percentile: (i256, i256),
    descending: bool,
    distinct: bool,
    /// Whether the strings are the texts of `VARIANT` values.
    variants: bool,
}

/// `value`, which is from 0 to 1, as a fraction of a power of ten: the number that
/// was written, as far as a `FLOAT` keeps it.
fn fraction(value: f64) -> Option<(i256, i256)> {
    let text = value.to_string();
    let (whole, rest) = text.split_once('.').unwrap_or((&text, ""));
    // Past this it is nothing to any number of values.
    let rest = &rest[..rest.len().min(30)];
    let numerator = format!("{whole}{rest}").parse().ok()?;
    let places = u32::try_from(rest.len()).ok()?;
    Some((i256::from_i128(numerator), ten(places)))
}

/// `text` as a whole number of 9 digits.
fn whole(text: &str) -> Result<i128> {
    let number = parse_decimal::<Decimal128Type>(text.trim(), 38, 0)
        .map_err(|_| crate::int_args::sf(crate::cast::numeric_not_recognized(text)))?;
    if number.unsigned_abs() < 10_u128.pow(u32::from(TEXT_DIGITS)) {
        Ok(number)
    } else {
        let message = format!("Numeric value '{text}' is out of range");
        Err(failed("100039", "22003", message))
    }
}

fn ten(to: u32) -> i256 {
    i256::from_i128(10).wrapping_pow(to)
}

impl Ordered {
    pub(crate) fn new(
        from: &DataType,
        result: &DataType,
        percentile: f64,
        descending: bool,
        distinct: bool,
    ) -> Result<Self> {
        let (&DataType::Decimal128(precision, scale), Some(percentile)) =
            (result, fraction(percentile))
        else {
            return internal_err!("a percentile as {result}");
        };
        Ok(Self {
            values: Vec::new(),
            from: from.clone(),
            result: (precision, scale),
            percentile,
            descending,
            distinct,
            variants: false,
        })
    }

    pub(crate) fn of_variants(mut self, variants: bool) -> Self {
        self.variants = variants;
        self
    }

    /// The values of `VARIANT`s in their order, `None` for a JSON `null`.
    fn sorted_variants(&self) -> Result<Vec<Option<i128>>> {
        let mut texts = Vec::with_capacity(self.values.len());
        for value in &self.values {
            let ScalarValue::Utf8(Some(text)) = value else {
                return internal_err!("a percentile of {value}");
            };
            texts.push(text.as_str());
        }
        // Before they are rounded: 1.2 and 1.4 are two values.
        if self.distinct {
            texts.sort_unstable();
            texts.dedup();
        }
        let booleans = texts
            .iter()
            .filter(|t| matches!(**t, "true" | "false"))
            .count();
        let nulls = texts.iter().filter(|t| **t == "null").count();
        // How a boolean stands among numbers and strings isn't recorded.
        if booleans > 0 && booleans + nulls < texts.len() {
            let what = "MEDIAN or PERCENTILE_CONT of booleans among other VARIANT values";
            return Err(crate::int_args::sf(SfError::not_supported(what)));
        }
        let keys = texts.into_iter().map(variant_key);
        let mut keys = keys.collect::<Result<Vec<_>>>()?;
        // Numbers by their value, strings as strings.
        keys.sort_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                if a.0 == 0 {
                    a.1.cmp(&b.1)
                } else {
                    a.2.cmp(&b.2)
                }
            })
        });
        if self.descending {
            keys.reverse();
        }
        Ok(keys.into_iter().map(|key| key.1).collect())
    }

    /// The values in order, as whole numbers, and how many places they have.
    fn sorted(&self) -> Result<(Vec<Option<i128>>, i8)> {
        if self.variants {
            return Ok((self.sorted_variants()?, 0));
        }
        let mut values = self.values.clone();
        values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        if self.distinct {
            values.dedup();
        }
        if self.descending {
            values.reverse();
        }
        let mut numbers = Vec::with_capacity(values.len());
        for value in &values {
            numbers.push(Some(match value {
                ScalarValue::Decimal128(Some(v), ..) => *v,
                ScalarValue::Utf8(Some(text)) => whole(text)?,
                other => return internal_err!("a percentile of {other}"),
            }));
        }
        let scale = match self.from {
            DataType::Decimal128(_, scale) => scale,
            _ => 0,
        };
        Ok((numbers, scale))
    }

    fn percentile(&self) -> Result<Option<i128>> {
        let (values, scale) = self.sorted()?;
        if values.is_empty() {
            return Ok(None);
        }
        let (part, whole) = self.percentile;
        let position = part.wrapping_mul(i256::from_i128(values.len() as i128 - 1));
        let below = (position / whole).to_i128().unwrap_or(0);
        let below = usize::try_from(below).unwrap_or(0).min(values.len() - 1);
        let above = (below + 1).min(values.len() - 1);
        let shift = ten(u32::try_from(self.result.1 - scale).unwrap_or(0));
        let between = position % whole != i256::ZERO;
        let (Some(low), Some(high)) = (values[below], values[if between { above } else { below }])
        else {
            return Ok(None);
        };
        let low = i256::from_i128(low).wrapping_mul(shift);
        let step = i256::from_i128(high).wrapping_mul(shift);
        let step = step.wrapping_sub(low).wrapping_mul(position % whole);
        let total = low.wrapping_mul(whole).wrapping_add(step);
        let (mut quotient, rest) = (total / whole, total % whole);
        if rest.wrapping_abs().wrapping_mul(i256::from_i128(2)) >= whole {
            let away = if total.is_negative() { -1 } else { 1 };
            quotient = quotient.wrapping_add(i256::from_i128(away));
        }
        let limit = 10_i128.pow(u32::from(self.result.0)).unsigned_abs();
        quotient
            .to_i128()
            .filter(|v| v.unsigned_abs() < limit)
            .map(Some)
            .ok_or_else(|| {
                failed(
                    "100046",
                    "22003",
                    "Number out of representable range".into(),
                )
            })
    }

    /// The values of `array` that are not NULL.
    fn read(&self, array: &ArrayRef) -> Result<Vec<ScalarValue>> {
        let array = cast(array, &self.from)?;
        (0..array.len())
            .filter(|row| array.is_valid(*row))
            .map(|row| ScalarValue::try_from_array(&array, row))
            .collect()
    }
}

impl Accumulator for Ordered {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let Some(array) = values.first() else {
            return Ok(());
        };
        let new = self.read(array)?;
        self.values.extend(new);
        Ok(())
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let Some(array) = values.first() else {
            return Ok(());
        };
        for gone in self.read(array)? {
            if let Some(at) = self.values.iter().position(|v| *v == gone) {
                self.values.swap_remove(at);
            }
        }
        Ok(())
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let (precision, scale) = self.result;
        Ok(ScalarValue::Decimal128(
            self.percentile()?,
            precision,
            scale,
        ))
    }

    fn size(&self) -> usize {
        size_of_val(self) + ScalarValue::size_of_vec(&self.values)
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let list = ScalarValue::new_list_nullable(&self.values, &self.from);
        Ok(vec![ScalarValue::List(list)])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let Some(lists) = states.first() else {
            return Ok(());
        };
        for list in lists.as_list::<i32>().iter().flatten() {
            self.update_batch(&[list])?;
        }
        Ok(())
    }
}
