//! `APPROX_COUNT_DISTINCT` (also `HLL`), `APPROX_PERCENTILE`, `APPROX_TOP_K`,
//! `BITAND_AGG`, `BITOR_AGG`, `BITXOR_AGG` (also with `BIT_…` names), `SKEW` and
//! `KURTOSIS`, as recorded on Snowflake 2026-12-26 (#652). Also
//! `APPROX_PERCENTILE_ACCUMULATE` and `_COMBINE` (`percentile_state`).
//!
//! Each keeps the values of its group and reads them at the end. The approximate
//! ones give the exact answer, which Snowflake gives too for few values: its
//! own for many is an estimate that can differ.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray};
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DataType, Decimal128Type, FieldRef, Float64Type, i256};
use datafusion::common::{ScalarValue, internal_err, plan_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, Signature, Volatility,
};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{CastExpr, Literal};
use snowmock_core::SfError;

use crate::bitwise;
use crate::percentile::state_field;
use crate::percentile_state;
use crate::variant::Kind as Semi;
use crate::variant::json::{self, Json, Number};

/// The most values that `APPROX_TOP_K` gives.
const MOST_TOP: i128 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Summary {
    Distinct,
    Percentile,
    /// `APPROX_PERCENTILE_ACCUMULATE`.
    Accumulate,
    /// `APPROX_PERCENTILE_COMBINE`.
    Combine,
    Top,
    And,
    Or,
    Xor,
    Skew,
    Kurtosis,
}

const NAMES: [(Summary, &str, &[&str]); 10] = [
    (Summary::Distinct, "approx_count_distinct", &["hll"]),
    (Summary::Percentile, "approx_percentile", &[]),
    (Summary::Accumulate, "approx_percentile_accumulate", &[]),
    (Summary::Combine, "approx_percentile_combine", &[]),
    (Summary::Top, "approx_top_k", &[]),
    (Summary::And, "bitand_agg", &["bit_and_agg"]),
    (Summary::Or, "bitor_agg", &["bit_or_agg"]),
    (Summary::Xor, "bitxor_agg", &["bit_xor_agg"]),
    (Summary::Skew, "skew", &[]),
    (Summary::Kurtosis, "kurtosis", &[]),
];

/// The functions, to register.
pub(crate) fn functions() -> impl Iterator<Item = AggregateUDF> {
    NAMES.into_iter().map(|(summary, _, aliases)| {
        AggregateUDF::from(Function {
            summary,
            window: false,
            aliases: aliases.iter().map(ToString::to_string).collect(),
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

/// `SKEW` or `KURTOSIS` as a window calls it, by its name: their mean is that of
/// a window `AVG`.
pub(crate) fn windowed(name: &str) -> Option<AggregateUDF> {
    let summary = match name {
        "skew" => Summary::Skew,
        "kurtosis" => Summary::Kurtosis,
        _ => return None,
    };
    Some(AggregateUDF::from(Function {
        summary,
        window: true,
        aliases: Vec::new(),
        signature: Signature::user_defined(Volatility::Immutable),
    }))
}

/// Whether the aggregate `name` takes a `VARIANT` as it is.
pub(crate) fn takes_values(name: &str) -> bool {
    [
        "approx_count_distinct",
        "approx_top_k",
        "approx_percentile_combine",
        // It hashes what it is given.
        "hash_agg",
        crate::hash::DISTINCT,
    ]
    .contains(&name)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    summary: Summary,
    /// Called over a window.
    window: bool,
    aliases: Vec<String>,
    signature: Signature,
}

fn failed(code: &str, state: &str, message: String) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, state, message)))
}

/// `001046`: a value of an argument that the function doesn't take.
fn invalid(value: &str, function: &str, place: u8, reason: &str) -> DataFusionError {
    let message = format!(
        "SQL compilation error:\nInvalid value [{value}] for function '{function}', parameter \
         {place}: {reason}"
    );
    failed("001046", "22023", message)
}

impl Function {
    /// The fewest and the most arguments.
    fn arguments(&self) -> (usize, usize) {
        match self.summary {
            Summary::Distinct => (1, usize::MAX),
            Summary::Percentile => (2, 2),
            Summary::Top => (1, 3),
            _ => (1, 1),
        }
    }

    /// Fails for arguments that the function doesn't take.
    fn check(&self, types: &[DataType]) -> Result<()> {
        let name = self.name().to_ascii_uppercase();
        let (least, most) = self.arguments();
        let got = types.len();
        if !(least..=most).contains(&got) {
            let expected = if got < least { least } else { most };
            return Err(crate::int_args::sf(crate::args::arity(
                &name, expected, got,
            )));
        }
        let fits = match self.summary {
            Summary::Distinct | Summary::Top => true,
            Summary::Combine => {
                if types[0] == DataType::Null
                    || matches!(Semi::of(&types[0]), Some(Semi::Object | Semi::Variant))
                {
                    return Ok(());
                }
                false
            }
            _ => bitwise::is_number(&types[0]),
        };
        if fits {
            return Ok(());
        }
        // This error has the statement planned again, with the `VARIANT` read
        // as what the function takes (`variant::plan_again`).
        if self.summary != Summary::Combine && Semi::of(&types[0]) == Some(Semi::Variant) {
            return plan_err!("{name} reads {:?}", types[0]);
        }
        let types: Vec<_> = types
            .iter()
            .map(|t| crate::sf_type_of(t).map_or_else(|_| t.to_string(), |t| t.to_string()))
            .collect();
        let message = format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
             function '{name}': ({})",
            types.join(", ")
        );
        Err(failed("001044", "42P13", message))
    }
}

impl AggregateUDFImpl for Function {
    fn name(&self) -> &'static str {
        let found = NAMES.iter().find(|(summary, ..)| *summary == self.summary);
        found.map_or("", |(_, name, _)| name)
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let mut types = types.to_vec();
        let Some(first) = types.first_mut() else {
            return Ok(types);
        };
        match self.summary {
            Summary::Percentile | Summary::Accumulate => {
                if bitwise::is_number(first) {
                    *first = DataType::Float64;
                }
            }
            Summary::Skew | Summary::Kurtosis => {
                if first.is_integer() {
                    *first = DataType::Decimal128(38, 0);
                } else if first.is_string() {
                    *first = DataType::Float64;
                } else if *first == DataType::Null {
                    // `KURTOSIS` of a `NULL` has the type of one of whole numbers.
                    *first = if self.summary == Summary::Kurtosis {
                        DataType::Decimal128(9, 0)
                    } else {
                        DataType::Float64
                    };
                }
            }
            _ => {}
        }
        Ok(types)
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        self.check(types)?;
        Ok(match self.summary {
            Summary::Distinct => DataType::Decimal128(18, 0),
            Summary::Percentile | Summary::Skew => DataType::Float64,
            Summary::Top => Semi::Array.data_type(),
            Summary::Accumulate | Summary::Combine => Semi::Object.data_type(),
            Summary::And | Summary::Or | Summary::Xor => {
                DataType::Decimal128(bitwise::counted(&types[0], None, false).clamp(2, 38), 0)
            }
            Summary::Kurtosis => match types[0] {
                DataType::Decimal128(..) => DataType::Decimal128(38, 12),
                _ => DataType::Float64,
            },
        })
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let types: Vec<_> = args
            .expr_fields
            .iter()
            .map(|f| f.data_type().clone())
            .collect();
        let mut number = 0.0;
        match self.summary {
            Summary::Percentile => number = percentile_of(args.exprs.get(1))?,
            Summary::Top => {
                let most = match args.exprs.get(1) {
                    None => 1,
                    Some(expr) => top_of(expr)?,
                };
                if let Some(expr) = args.exprs.get(2) {
                    counters(expr)?;
                }
                #[allow(clippy::cast_precision_loss)]
                {
                    number = most as f64;
                }
            }
            // Two states that are alike would count once.
            Summary::Combine if args.is_distinct => {
                let what = "APPROX_PERCENTILE_COMBINE(DISTINCT …)";
                return Err(crate::int_args::sf(SfError::not_supported(what)));
            }
            _ => {}
        }
        // One argument is read, or all of them as one text.
        let ty = match self.summary {
            Summary::Distinct => DataType::Utf8,
            Summary::Combine => DataType::Float64,
            _ => types[0].clone(),
        };
        Ok(Box::new(Group {
            summary: self.summary,
            window: self.window,
            values: Vec::new(),
            ty,
            number,
            result: args.return_field.data_type().clone(),
            distinct: args.is_distinct,
        }))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let ty = match self.summary {
            Summary::Distinct => DataType::Utf8,
            Summary::Combine => DataType::Float64,
            _ => args.input_fields[0].data_type().clone(),
        };
        Ok(vec![state_field(args.name, &ty)])
    }

    fn is_nullable(&self) -> bool {
        !matches!(
            self.summary,
            Summary::Distinct | Summary::Accumulate | Summary::Combine | Summary::Top
        )
    }

    fn default_value(&self, ty: &DataType) -> Result<ScalarValue> {
        Ok(match self.summary {
            Summary::Distinct => ScalarValue::Decimal128(Some(0), 18, 0),
            Summary::Accumulate | Summary::Combine => percentile_state::state(&[])?,
            _ => ScalarValue::try_from(ty)?,
        })
    }
}

/// The literal in `expr`, also one that was cast to the parameter's type.
pub(crate) fn literal(expr: &Arc<dyn PhysicalExpr>) -> Option<ScalarValue> {
    if let Some(literal) = expr.downcast_ref::<Literal>() {
        return Some(literal.value().clone());
    }
    let cast = expr.downcast_ref::<CastExpr>()?;
    literal(cast.expr())?.cast_to(cast.cast_type()).ok()
}

/// The percentile that `APPROX_PERCENTILE` is asked for.
fn percentile_of(expr: Option<&Arc<dyn PhysicalExpr>>) -> Result<f64> {
    let name = "APPROX_PERCENTILE";
    let Some(value) = expr.and_then(literal) else {
        let written = expr.map(ToString::to_string).unwrap_or_default();
        let reason = "Percentile must be a constant numberic value between 0 and 1 inclusive.";
        return Err(invalid(&written, name, 2, reason));
    };
    fraction(&value, name)
}

/// `value` as the percentile that `function` is asked for: from 0 to 1.
pub(crate) fn fraction(value: &ScalarValue, function: &str) -> Result<f64> {
    let number = !matches!(value, ScalarValue::Boolean(_));
    let cast = value.cast_to(&DataType::Float64).ok().filter(|_| number);
    let Some(ScalarValue::Float64(Some(value))) = cast else {
        return Err(invalid(
            "null",
            function,
            2,
            "Percentile must be a numeric value.",
        ));
    };
    if (0.0..=1.0).contains(&value) {
        Ok(value)
    } else {
        let reason = "Percentile must be between 0 and 1 inclusive.";
        Err(invalid(&value.to_string(), function, 2, reason))
    }
}

/// The value at the percentile `at` of `values`, between two of them as
/// `PERCENTILE_CONT`.
pub(crate) fn between(values: &[f64], at: f64) -> Option<f64> {
    let mut values = values.to_vec();
    values.sort_by(f64::total_cmp);
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    #[allow(clippy::cast_sign_loss)]
    values.len().checked_sub(1).map(|last| {
        let position = at * last as f64;
        let below = (position.floor() as usize).min(last);
        let (low, high) = (values[below], values[(below + 1).min(last)]);
        let part = position - position.floor();
        // Two infinities have no difference.
        #[allow(clippy::float_cmp)]
        if part == 0.0 || low == high {
            low
        } else {
            low + (high - low) * part
        }
    })
}

/// How many values `APPROX_TOP_K` is asked for.
fn top_of(expr: &Arc<dyn PhysicalExpr>) -> Result<i128> {
    let value = literal(expr).and_then(|v| v.cast_to(&DataType::Decimal128(38, 0)).ok());
    let Some(ScalarValue::Decimal128(Some(most), ..)) = value else {
        let what = "APPROX_TOP_K with a number of items that isn't a constant";
        return Err(crate::int_args::sf(SfError::not_supported(what)));
    };
    let reason = if most < 1 {
        "Number of items must be a positive integer"
    } else if most > MOST_TOP {
        "Number of items cannot be larger than 100000"
    } else {
        return Ok(most);
    };
    Err(invalid(&most.to_string(), "APPROX_TOP_K", 1, reason))
}

/// Fails for a third argument of `APPROX_TOP_K` that isn't a number of counters.
/// snowmock counts every value, so the number has no other effect.
fn counters(expr: &Arc<dyn PhysicalExpr>) -> Result<()> {
    let value = literal(expr).and_then(|v| v.cast_to(&DataType::Decimal128(38, 0)).ok());
    if let Some(ScalarValue::Decimal128(Some(1..), ..)) = value {
        return Ok(());
    }
    let written = literal(expr).map_or_else(|| expr.to_string(), |v| v.to_string());
    let reason = "Number of counters must be a positive integer";
    Err(invalid(&written, "APPROX_TOP_K", 2, reason))
}

/// `-0.0` as `0.0`: they are one value.
fn one_zero(value: ScalarValue) -> ScalarValue {
    // Adding a zero turns `-0.0` into `0.0` and leaves every other value.
    match value {
        ScalarValue::Float64(v) => ScalarValue::Float64(v.map(|v| v + 0.0)),
        ScalarValue::Float32(v) => ScalarValue::Float32(v.map(|v| v + 0.0)),
        other => other,
    }
}

/// The values of one group or frame.
#[derive(Debug)]
struct Group {
    summary: Summary,
    window: bool,
    values: Vec<ScalarValue>,
    /// The type of the values.
    ty: DataType,
    /// The percentile, or how many of the values that occur most.
    number: f64,
    result: DataType,
    distinct: bool,
}

/// The values of `values` as one array.
fn array(values: &[ScalarValue], ty: &DataType) -> Result<ArrayRef> {
    if values.is_empty() {
        return Ok(arrow::array::new_empty_array(ty));
    }
    ScalarValue::iter_to_array(values.iter().cloned())
}

impl Group {
    /// The values that `arrays` add: those that aren't NULL, and for a count the
    /// rows in which none is.
    fn read(&self, arrays: &[ArrayRef]) -> Result<Vec<ScalarValue>> {
        let Some(first) = arrays.first() else {
            return Ok(Vec::new());
        };
        let mut values = Vec::new();
        if self.summary == Summary::Distinct {
            'rows: for row in 0..first.len() {
                let mut key = String::new();
                for array in arrays {
                    // A `NULL` without a type has no bits that say so.
                    if array.data_type() == &DataType::Null || array.is_null(row) {
                        continue 'rows;
                    }
                    let mut value = one_zero(ScalarValue::try_from_array(array, row)?);
                    if let ScalarValue::Struct(values) = &value
                        && Semi::of(values.data_type()).is_some()
                    {
                        let text = values.column(0).as_string::<i32>().value(0);
                        let mut json = json::read(text).map_err(crate::int_args::sf)?;
                        json.drop_scales();
                        value = ScalarValue::from(json.stored());
                    }
                    // A value and one that is longer can't share a key.
                    let value = format!("{value:?}");
                    let _ = write!(key, "{}:{value}", value.len());
                }
                values.push(ScalarValue::from(key));
            }
            return Ok(values);
        }
        if self.summary == Summary::Combine {
            let Some(states) = first.as_struct_opt() else {
                return Ok(values);
            };
            let texts = states.column(0).as_string::<i32>();
            for row in (0..first.len()).filter(|row| first.is_valid(*row)) {
                let found = percentile_state::values(texts.value(row))?;
                values.extend(found.into_iter().map(|v| ScalarValue::Float64(Some(v))));
            }
            return Ok(values);
        }
        // A `NULL` without a type has no bits that say so.
        if first.data_type() == &DataType::Null {
            return Ok(values);
        }
        for row in 0..first.len() {
            if first.is_valid(row) {
                values.push(one_zero(ScalarValue::try_from_array(first, row)?));
            }
        }
        Ok(values)
    }

    /// The values in an order in which equal ones are side by side, each once if
    /// only distinct ones count.
    fn counted(&self) -> Vec<&ScalarValue> {
        let mut values: Vec<_> = self.values.iter().collect();
        if self.distinct {
            values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            values.dedup();
        }
        values
    }

    fn owned(&self) -> Result<ArrayRef> {
        let values: Vec<_> = self.counted().into_iter().cloned().collect();
        array(&values, &self.ty)
    }

    fn floats(&self) -> Result<Vec<f64>> {
        let options = CastOptions {
            safe: false,
            ..CastOptions::default()
        };
        let array = cast_with_options(&self.owned()?, &DataType::Float64, &options)?;
        let mut floats: Vec<_> = array
            .as_primitive::<Float64Type>()
            .iter()
            .flatten()
            .collect();
        floats.sort_by(f64::total_cmp);
        Ok(floats)
    }

    fn bits(&self) -> Result<ScalarValue> {
        let &DataType::Decimal128(precision, _) = &self.result else {
            return internal_err!("the bits as {}", self.result);
        };
        let wholes = bitwise::wholes(&self.owned()?)?.into_iter().flatten();
        let joined = wholes.reduce(|a, b| match self.summary {
            Summary::And => a & b,
            Summary::Or => a | b,
            _ => a ^ b,
        });
        Ok(ScalarValue::Decimal128(joined, precision, 0))
    }

    /// The values as floats in order, for a percentile of them.
    fn ranked(&self) -> Result<Vec<f64>> {
        let values = self.floats()?;
        // Snowflake fails on a NaN written as text and answers oddly for one that
        // is a number: refuse it rather than guess.
        if values.iter().any(|v| v.is_nan()) {
            let what = "APPROX_PERCENTILE of NaN";
            return Err(crate::int_args::sf(SfError::not_supported(what)));
        }
        Ok(values)
    }

    /// Each value's distance from the mean, all in one unit, and for numbers of
    /// scale `s` the variance in that unit as Snowflake rounds it. Whole numbers
    /// have the mean as `AVG` gives it too ([`rounded_mean`]), which shows in a
    /// shape of a few values.
    fn distances(&self) -> Result<(Vec<f64>, Option<f64>)> {
        let values = self.owned()?;
        let DataType::Decimal128(_, scale) = self.ty else {
            let floats = self.floats()?;
            #[allow(clippy::cast_precision_loss)]
            let mean = floats.iter().sum::<f64>() / floats.len() as f64;
            return Ok((floats.into_iter().map(|v| v - mean).collect(), None));
        };
        let values: Vec<_> = values
            .as_primitive::<Decimal128Type>()
            .iter()
            .flatten()
            .map(i256::from_i128)
            .collect();
        // Exact: `n * x - sum`, in the values' own unit times `n`.
        let n = i256::from_i128(values.len() as i128);
        let sum = values
            .iter()
            .fold(i256::ZERO, |sum, v| sum.wrapping_add(*v));
        let exact: Vec<_> = values
            .iter()
            .map(|v| v.wrapping_mul(n).wrapping_sub(sum))
            .collect();
        let float = |v: i256| v.to_string().parse::<f64>().unwrap_or(f64::NAN);
        let variance = rounded_variance(&exact, scale);
        // Not recorded: Snowflake fails inside for `DISTINCT`.
        let mean = if self.distinct {
            None
        } else {
            rounded_mean(sum, n, scale, self.window)
        };
        let (far, unit) = if let Some((mean, places)) = mean {
            let finer = i256::from_i128(10).wrapping_pow(u32::try_from(places).unwrap_or(0));
            let far = values
                .iter()
                .map(|v| float(v.wrapping_mul(finer).wrapping_sub(mean)));
            (far.collect(), 10_f64.powi(places))
        } else {
            // Read against the exact mean.
            #[allow(clippy::cast_precision_loss)]
            let unit = exact.len() as f64 * 10_f64.powi(i32::from(scale));
            (exact.into_iter().map(float).collect(), unit)
        };
        let variance =
            variance.map(|(rounded, places)| float(rounded) / 10_f64.powi(places) * unit * unit);
        Ok((far, variance))
    }

    /// The skew or the excess kurtosis of a sample.
    fn shape(&self) -> Result<ScalarValue> {
        let (distances, rounded) = self.distances()?;
        let skew = self.summary == Summary::Skew;
        #[allow(clippy::cast_precision_loss)]
        let n = distances.len() as f64;
        let shape = if distances.len() < if skew { 3 } else { 4 } {
            None
        } else if self.all_equal()? {
            // The mean of equal floats can miss them by a last place.
            return Err(failed("100051", "22012", "Division by zero".into()));
        } else {
            let square: f64 = distances.iter().map(|d| d * d).sum();
            if square == 0.0 {
                return Err(failed("100051", "22012", "Division by zero".into()));
            }
            // Squares too large for a float leave no answer.
            if !square.is_finite() {
                return Ok(self.shaped(Some(f64::NAN)));
            }
            // One that rounds to nothing is taken as it is.
            let exact = square / (n - 1.0);
            let deviation = rounded.filter(|v| *v > 0.0).unwrap_or(exact).sqrt();
            let power = if skew { 3 } else { 4 };
            let sum: f64 = distances.iter().map(|d| (d / deviation).powi(power)).sum();
            Some(if skew {
                n / ((n - 1.0) * (n - 2.0)) * sum
            } else {
                n * (n + 1.0) / ((n - 1.0) * (n - 2.0) * (n - 3.0)) * sum
                    - 3.0 * (n - 1.0) * (n - 1.0) / ((n - 2.0) * (n - 3.0))
            })
        };
        Ok(self.shaped(shape))
    }

    fn all_equal(&self) -> Result<bool> {
        let values = self.floats()?;
        #[allow(clippy::float_cmp)]
        let equal = matches!((values.first(), values.last()), (Some(a), Some(b)) if a == b);
        // Numbers that differ only past a float's places are told apart.
        Ok(equal && !matches!(self.ty, DataType::Decimal128(..)))
    }

    fn shaped(&self, shape: Option<f64>) -> ScalarValue {
        match self.result {
            #[allow(clippy::cast_possible_truncation)]
            DataType::Decimal128(precision, scale) => {
                let unit = 10_f64.powi(i32::from(scale));
                let unscaled = shape.map(|v| (v * unit).round() as i128);
                ScalarValue::Decimal128(unscaled, precision, scale)
            }
            _ => ScalarValue::Float64(shape),
        }
    }

    /// The values that occur most, each with how often.
    fn top(&self) -> Result<ScalarValue> {
        // By value: numbers by size, then by their text.
        let mut counts: BTreeMap<(u8, i256, String), (Json, i64)> = BTreeMap::new();
        for value in self.counted() {
            let (key, json) = as_json(value)?;
            counts.entry(key).or_insert((json, 0)).1 += 1;
        }
        let mut counts: Vec<_> = counts.into_values().collect();
        // Snowflake's order of values that occur as often isn't known.
        counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        counts.truncate(self.number as usize);
        let pairs = counts.into_iter().map(|(value, count)| {
            let count = Number::Fixed {
                unscaled: count.into(),
                scale: 0,
            };
            Json::Array(vec![value, Json::Number(count)])
        });
        let text = Json::Array(pairs.collect()).stored();
        let column = Semi::Array.column(StringArray::from(vec![text]));
        ScalarValue::try_from_array(&column, 0)
    }
}

/// The sample variance of values that are `far` from their mean, each in units of
/// `10^-scale` divided by their number, rounded to the places that Snowflake's
/// `VAR_SAMP` has, and how many those are. `None` for numbers too large for it.
fn rounded_variance(far: &[i256], scale: i8) -> Option<(i256, i32)> {
    let places = scale.max(scale.saturating_mul(2).saturating_add(6).min(12));
    let count = i256::from_i128(far.len() as i128);
    let squares = far
        .iter()
        .try_fold(i256::ZERO, |sum, d| sum.checked_add(d.checked_mul(*d)?))?;
    let ten = |to: i8| i256::from_i128(10).checked_pow(u32::try_from(to).unwrap_or(0));
    let numerator = squares.checked_mul(ten(places)?)?;
    let denominator = count
        .checked_mul(count)?
        .checked_mul(count.checked_sub(i256::ONE)?)?
        .checked_mul(ten(scale.checked_mul(2)?)?)?;
    let half = denominator.checked_div(i256::from_i128(2))?;
    let rounded = numerator.checked_add(half)?.checked_div(denominator)?;
    Some((rounded, i32::from(places)))
}

/// The mean of `count` whole numbers that add up to `sum`, at the places that
/// Snowflake's `AVG` has, and how many those are: rounded half away from zero,
/// but cut in a `window` (recorded 2026-12-30). `None` for numbers with places:
/// the rounded mean alone doesn't give Snowflake's answer for those that are
/// close together.
fn rounded_mean(sum: i256, count: i256, scale: i8, window: bool) -> Option<(i256, i32)> {
    if scale != 0 {
        return None;
    }
    let places: u8 = if window { 3 } else { 6 };
    let mut numerator = sum.checked_mul(i256::from_i128(10).checked_pow(places.into())?)?;
    if !window {
        // Half a unit goes away from zero.
        let half = count.checked_div(i256::from_i128(2))?;
        numerator = if numerator < i256::ZERO {
            numerator.checked_sub(half)?
        } else {
            numerator.checked_add(half)?
        };
    }
    Some((numerator.checked_div(count)?, places.into()))
}

/// A value as an element of an array, and where it stands among others.
fn as_json(value: &ScalarValue) -> Result<((u8, i256, String), Json)> {
    Ok(match value {
        ScalarValue::Decimal128(Some(v), _, s) => {
            let (mut unscaled, mut scale) = (*v, u8::try_from(*s).unwrap_or(0));
            // Equal numbers of different scales are one value.
            while scale > 0 && unscaled % 10 == 0 {
                unscaled /= 10;
                scale -= 1;
            }
            let ten = i256::from_i128(10).wrapping_pow(u32::from(38_u8.saturating_sub(scale)));
            let key = i256::from_i128(unscaled).wrapping_mul(ten);
            let number = Number::Fixed { unscaled, scale };
            ((0, key, String::new()), Json::Number(number))
        }
        ScalarValue::Int32(Some(v)) => as_json(&ScalarValue::Decimal128(Some((*v).into()), 38, 0))?,
        ScalarValue::Int64(Some(v)) => as_json(&ScalarValue::Decimal128(Some((*v).into()), 38, 0))?,
        ScalarValue::Float64(Some(v)) => {
            let text = format!("{v}");
            ((1, i256::ZERO, text), Json::Number(Number::Double(*v)))
        }
        ScalarValue::Utf8(Some(t)) | ScalarValue::Utf8View(Some(t)) => {
            ((2, i256::ZERO, t.clone()), Json::String(t.clone()))
        }
        ScalarValue::Boolean(Some(b)) => (
            (3, i256::from_i128(i128::from(*b)), String::new()),
            Json::Bool(*b),
        ),
        ScalarValue::Struct(values) if Semi::of(values.data_type()).is_some() => {
            let text = values.column(0).as_string::<i32>().value(0).to_string();
            let json = json::read(&text).map_err(crate::int_args::sf)?;
            // Counted without the scales, which are no part of a value.
            let mut same = json.clone();
            same.drop_scales();
            ((4, i256::ZERO, same.stored()), json)
        }
        other => {
            let what = format!("APPROX_TOP_K of {}", other.data_type());
            return Err(crate::int_args::sf(SfError::not_supported(what)));
        }
    })
}

impl Accumulator for Group {
    fn update_batch(&mut self, arrays: &[ArrayRef]) -> Result<()> {
        let arrays = match self.summary {
            Summary::Distinct => arrays,
            _ => &arrays[..arrays.len().min(1)],
        };
        let new = self.read(arrays)?;
        self.values.extend(new);
        Ok(())
    }

    fn retract_batch(&mut self, arrays: &[ArrayRef]) -> Result<()> {
        let arrays = match self.summary {
            Summary::Distinct => arrays,
            _ => &arrays[..arrays.len().min(1)],
        };
        for gone in self.read(arrays)? {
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
        match self.summary {
            Summary::Distinct => {
                let mut keys = self.values.clone();
                keys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                keys.dedup();
                let count = i128::try_from(keys.len()).unwrap_or(i128::MAX);
                Ok(ScalarValue::Decimal128(Some(count), 18, 0))
            }
            Summary::Percentile => Ok(ScalarValue::Float64(between(&self.ranked()?, self.number))),
            Summary::Accumulate | Summary::Combine => percentile_state::state(&self.ranked()?),
            Summary::Top => self.top(),
            Summary::And | Summary::Or | Summary::Xor => self.bits(),
            Summary::Skew | Summary::Kurtosis => self.shape(),
        }
    }

    fn size(&self) -> usize {
        size_of_val(self) + ScalarValue::size_of_vec(&self.values)
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let list = ScalarValue::new_list_nullable(&self.values, &self.ty);
        Ok(vec![ScalarValue::List(list)])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let Some(lists) = states.first() else {
            return plan_err!("no state");
        };
        for list in lists.as_list::<i32>().iter().flatten() {
            for row in 0..list.len() {
                self.values.push(ScalarValue::try_from_array(&list, row)?);
            }
        }
        Ok(())
    }
}
