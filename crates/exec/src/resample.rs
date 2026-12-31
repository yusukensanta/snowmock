//! The functions of `FROM … RESAMPLE` (#1463), which `snowmock_sql` writes. All
//! rules were recorded on Snowflake (2026-12-30 and 2026-12-31).
//!
//! `snowmock_resample(value, previous, next, lowest, highest, anchor,
//! increment)` gets
//! each row's value of the `USING` column, those of the rows before and behind
//! it in its partition, in order, and the ends of the partition, which the
//! steps of a `FLOAT` are counted between. It gives a list: NULL, which stands for the row itself,
//! and then each step of the increment that is to be added behind this row.
//! `snowmock_resample_value` and `snowmock_resample_keep` make the columns of a
//! row from one item of that list, and `snowmock_resample_bucket(value, item,
//! increment)` the `BUCKET_START` of the row.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, Date32Array, Decimal128Array, Float64Array, ListArray, new_null_array,
};
use arrow::buffer::OffsetBuffer;
use arrow::compute::kernels::zip::zip;
use arrow::datatypes::{DataType, Date32Type, Decimal128Type, Field, FieldRef, Float64Type};
use datafusion::common::{DataFusionError, Result, ScalarValue, internal_err};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::date_trunc::{Part, civil_from_days, days_from_civil};
use crate::instants::{self, Stamp};
use crate::interval;
use crate::week::sf;

/// The most rows that are added for one batch of rows.
const MOST_ADDED: usize = 1_000_000;

const DAY: i128 = 86_400_000_000_000;

/// The functions that hand a column on.
pub(crate) const VALUE: &str = "snowmock_resample_value";
pub(crate) const KEEP: &str = "snowmock_resample_keep";

/// 1969-12-29, a Monday, which weeks are counted from.
const MONDAY: i128 = -3;

pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    [
        Kind::Steps,
        Kind::Value,
        Kind::Keep,
        Kind::Bucket,
        Kind::Anchor,
    ]
    .into_iter()
    .map(|kind| {
        let arguments = match kind {
            Kind::Steps => 7,
            Kind::Bucket => 3,
            Kind::Value | Kind::Keep => 2,
            Kind::Anchor => 1,
        };
        ScalarUDF::from(Resample {
            kind,
            signature: Signature::any(arguments, Volatility::Immutable),
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    /// The list of values to add.
    Steps,
    /// The `USING` column: the added value, else the row's.
    Value,
    /// Any other column: NULL in an added row.
    Keep,
    /// The step that the row belongs to.
    Bucket,
    /// A `FLOAT`, of which the smallest is where the partitions step from, and
    /// NULL for any other value, whose steps need none.
    Anchor,
}

/// The points that an increment makes, at the places `k`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Grid {
    /// The multiples of the increment of a number, whose steps are cut toward zero.
    Number(i128),
    /// Every `step` from `origin`, which steps are cut toward the past.
    Time { step: i128, origin: i128 },
    /// Every `n` months from January 1970; a day has `day` of the value.
    Months { n: i128, day: i128 },
}

impl Grid {
    /// The place of the last point that is not behind `v`.
    fn floor(self, v: i128) -> i128 {
        match self {
            Self::Number(step) => v.div_euclid(step),
            Self::Time { step, origin } => v.saturating_sub(origin).div_euclid(step),
            Self::Months { n, day } => {
                let days = i64::try_from(v.div_euclid(day)).unwrap_or(0);
                let (y, m, _) = civil_from_days(days);
                i128::from((y - 1970) * 12 + m - 1).div_euclid(n)
            }
        }
    }

    fn at(self, k: i128) -> i128 {
        match self {
            Self::Number(step) => k.saturating_mul(step),
            Self::Time { step, origin } => k.saturating_mul(step).saturating_add(origin),
            Self::Months { n, day } => {
                // Past any date that a column holds, for more months than there are.
                let months = k.saturating_mul(n).clamp(-1 << 40, 1 << 40);
                let months = i64::try_from(months).unwrap_or(0);
                let days =
                    days_from_civil(1970 + months.div_euclid(12), months.rem_euclid(12) + 1, 1);
                i128::from(days) * day
            }
        }
    }

    /// The point that the value `v` belongs to.
    fn step_of(self, v: i128) -> i128 {
        match self {
            Self::Number(step) => (v / step).saturating_mul(step),
            _ => self.at(self.floor(v)),
        }
    }
}

fn too_many() -> DataFusionError {
    sf(SfError::new(
        "SNOWMOCK-0002",
        "54000",
        format!("a RESAMPLE that adds more than {MOST_ADDED} rows at once"),
    ))
}

/// Adds `point` to the list in `out`, which holds no more than `most` items:
/// [`MOST_ADDED`] and one for each row so far.
fn push<T>(out: &mut Vec<Option<T>>, most: usize, point: T) -> Result<()> {
    if out.len() >= most {
        return Err(too_many());
    }
    out.push(Some(point));
    Ok(())
}

/// The points to add behind a row with the value `v`: those between it and the
/// value behind it, or up to its own step if it is the last one; for the first
/// row also its own step if that is below it.
fn added(
    grid: Grid,
    v: i128,
    first: bool,
    next: Option<i128>,
    most: usize,
    out: &mut Vec<Option<i128>>,
) -> Result<()> {
    if first && grid.step_of(v) < v {
        push(out, most, grid.step_of(v))?;
    }
    let mut k = grid.floor(v).saturating_add(1);
    loop {
        let point = grid.at(k);
        let within = match next {
            Some(next) => point < next,
            None => point <= grid.step_of(v),
        };
        if !within || point <= v {
            return Ok(());
        }
        push(out, most, point)?;
        k += 1;
    }
}

/// The steps of a `FLOAT`: `start + i * step`, for `i` up to `last`. Snowflake
/// counts them from the step of the smallest value to that of the largest, and
/// rounds the count. With `PARTITION BY`, `start` is the step of the smallest
/// value of all, and a partition has the points from its own first step to its
/// own last one.
#[derive(Debug, Clone, Copy)]
struct Floats {
    step: f64,
    start: f64,
    last: f64,
    /// The ends of a partition of several.
    within: Option<(f64, f64)>,
}

fn unsupported() -> DataFusionError {
    sf(SfError::not_supported(
        "RESAMPLE over a FLOAT that is NaN, infinite or past 2^53 steps",
    ))
}

/// A multiple of the step, cut toward zero.
fn float_step_of(step: f64, v: f64) -> f64 {
    (v / step).trunc() * step
}

impl Floats {
    fn new(step: f64, lowest: f64, highest: f64, anchor: Option<f64>) -> Result<Self> {
        // Beyond it not every whole number is a FLOAT.
        const EXACT: f64 = 9_007_199_254_740_992.0;
        let within = |v: f64| (v / step).abs() < EXACT;
        if !within(lowest) || !within(highest) || !anchor.is_none_or(within) {
            return Err(unsupported());
        }
        let (low, high) = (float_step_of(step, lowest), float_step_of(step, highest));
        let start = anchor.map_or(low, |anchor| float_step_of(step, anchor));
        let last = ((high - start) / step).round();
        // Past it, counting up to `last` would not end.
        if last >= EXACT {
            return Err(unsupported());
        }
        Ok(Self {
            step,
            start,
            last,
            within: anchor.map(|_| (low, high)),
        })
    }

    /// As [`added`]: the steps between a value and the one behind it, or all
    /// behind the last one, and for the first row those below it.
    fn added(
        self,
        v: f64,
        first: bool,
        next: Option<f64>,
        most: usize,
        out: &mut Vec<Option<f64>>,
    ) -> Result<()> {
        // Where to look from: behind `v`, or for the first row where its
        // partition starts, one place early for what rounding does.
        if !(v / self.step).is_finite() {
            return Err(unsupported());
        }
        let from = match (first, self.within) {
            (false, Some((low, _))) => v.max(low),
            (false, None) => v,
            (true, Some((low, _))) => low,
            (true, None) => self.start,
        };
        let mut i = (((from - self.start) / self.step).floor() - 1.0).max(0.0);
        while i <= self.last {
            let point = self.start + i * self.step;
            if point > v && next.is_some_and(|next| point >= next) {
                break;
            }
            let held = self
                .within
                .is_none_or(|(low, high)| point >= low && point <= high);
            if held && (point > v || (first && point < v)) {
                push(out, most, point)?;
            }
            i += 1.0;
        }
        Ok(())
    }
}

fn wrong(code: &str, message: impl std::fmt::Display) -> DataFusionError {
    sf(SfError::new(
        code,
        "42601",
        format!("SQL compilation error:\n{message}"),
    ))
}

fn not_positive() -> DataFusionError {
    wrong("009959", "RESAMPLE INCREMENT BY has to be positive.")
}

/// A number literal in units of `10^-scale`, rounded half away from zero.
/// `None` if it is past 38 digits.
fn scaled(number: &str, scale: u32) -> Option<i128> {
    let (negative, number) = match number.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, number),
    };
    let (mantissa, exponent) = match number.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (number, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits: Vec<u8> = whole.bytes().chain(fraction.bytes()).collect();
    // The digits before this one are kept.
    let end = i64::try_from(whole.len())
        .ok()?
        .checked_add(exponent)?
        .checked_add(i64::from(scale))?;
    let digit = |at: i64| {
        let found = usize::try_from(at).ok().and_then(|at| digits.get(at));
        i128::from(found.map_or(0, |d| d.saturating_sub(b'0')))
    };
    let mut value = 0_i128;
    if digits.iter().any(|d| *d != b'0') {
        if end > 80 {
            return None;
        }
        for at in 0..end {
            value = value.checked_mul(10)?.checked_add(digit(at))?;
        }
    }
    if digit(end) >= 5 && end >= 0 {
        value = value.checked_add(1)?;
    }
    Some(if negative { -value } else { value })
}

/// The grid for the text of an `INTERVAL` over dates (`day` is 1) or
/// timestamps (`day` is a day of nanoseconds).
fn time_grid(text: &str, date: bool) -> Result<Grid> {
    // The groups of parts that don't go with each other.
    const GROUPS: [&str; 3] = [
        "Year to Month or Day to Second",
        "Week or Day to Second",
        "Week or Year to Month",
    ];
    let group = |part: Part| match part {
        Part::Week => 0,
        Part::Year | Part::Quarter | Part::Month => 1,
        _ => 2,
    };
    let mut first = None;
    let (mut months, mut length) = (0_i128, 0_i128);
    for (amount, part) in interval::parts(text)? {
        let name = part.canonical().to_ascii_uppercase();
        if matches!(
            part,
            Part::Millisecond | Part::Microsecond | Part::Nanosecond
        ) {
            return Err(wrong(
                "009956",
                format_args!("RESAMPLE INCREMENT BY interval value cannot support {name}."),
            ));
        }
        if date && matches!(part, Part::Hour | Part::Minute | Part::Second) {
            return Err(wrong(
                "009957",
                format_args!(
                    "RESAMPLE INCREMENT BY interval cannot contain {name} when USING parameter \
                     is date."
                ),
            ));
        }
        let first = *first.get_or_insert(group(part));
        if group(part) != first {
            return Err(wrong(
                "009955",
                format_args!(
                    "RESAMPLE INCREMENT BY interval value cannot have {name} mixed with {}.",
                    GROUPS[group(part)]
                ),
            ));
        }
        // Snowflake refuses one of ten digits.
        if amount.abs() >= 1e9 {
            return Err(sf(SfError::not_supported(
                "an INTERVAL part of a billion or more in RESAMPLE",
            )));
        }
        // The fraction of an amount is cut off.
        #[allow(clippy::cast_possible_truncation)]
        let amount = amount as i128;
        let day = if date { 1 } else { DAY };
        let (into, unit) = match part {
            Part::Year => (&mut months, 12),
            Part::Quarter => (&mut months, 3),
            Part::Month => (&mut months, 1),
            Part::Week => (&mut length, 7 * day),
            Part::Day => (&mut length, day),
            _ => (&mut length, part.step().map_or(1, i128::from)),
        };
        *into = into.saturating_add(amount.saturating_mul(unit));
    }
    let day = if date { 1 } else { DAY };
    let grid = match (first, months, length) {
        (Some(1), n, _) if n > 0 => Grid::Months { n, day },
        (Some(group), _, step) if group != 1 && step > 0 => Grid::Time {
            step,
            origin: if group == 0 { MONDAY * day } else { 0 },
        },
        _ => {
            return Err(wrong(
                "009958",
                "RESAMPLE INCREMENT BY input out of representable range.",
            ));
        }
    };
    Ok(grid)
}

/// What the `USING` column is.
#[derive(Debug, Clone, Copy)]
enum Column {
    Whole,
    Decimal(u8, i8),
    Float,
    Date,
    Ntz,
}

fn column_of(ty: &DataType) -> Result<Column> {
    Ok(match ty {
        ty if ty.is_integer() => Column::Whole,
        DataType::Decimal128(precision, scale) => Column::Decimal(*precision, *scale),
        DataType::Float16 | DataType::Float32 | DataType::Float64 => Column::Float,
        DataType::Date32 => Column::Date,
        ty if matches!(Stamp::of(ty), Some(Stamp::Ntz)) => Column::Ntz,
        ty if Stamp::of(ty).is_some() || matches!(ty, DataType::Timestamp(..)) => {
            return Err(sf(SfError::not_supported(
                "RESAMPLE over a TIMESTAMP_LTZ or TIMESTAMP_TZ column",
            )));
        }
        _ => {
            return Err(wrong(
                "009952",
                "RESAMPLE USING parameter only supports numeric, date, timestamp type.",
            ));
        }
    })
}

/// How the values of a column step.
#[derive(Debug, Clone, Copy)]
enum Stepping {
    /// Along a grid of whole numbers: units of a scale, days, nanoseconds.
    Whole(Grid),
    /// By this much in `FLOAT`.
    Float(f64),
}

/// The steps that `increment` (`N` and a number, or `I` and the text of an
/// `INTERVAL`) makes for a column.
fn stepping(column: Column, increment: &str) -> Result<Stepping> {
    let time = matches!(column, Column::Date | Column::Ntz);
    // Anyone can call the function, with any text.
    let (kind, text) = increment.split_at_checked(1).unwrap_or_default();
    match (kind, time) {
        ("I", true) => time_grid(text, matches!(column, Column::Date)).map(Stepping::Whole),
        ("N", true) => Err(wrong(
            "009953",
            "RESAMPLE INCREMENT BY has to be interval type when USING parameter is date or \
             timestamp.",
        )),
        ("I", false) => Err(wrong(
            "009954",
            "RESAMPLE INCREMENT BY has to be numeric type when USING parameter is numeric.",
        )),
        ("N", false) => {
            if let Column::Float = column {
                let step: f64 = text.parse().map_err(|_| not_positive())?;
                return if step <= 0.0 || step.is_nan() {
                    Err(not_positive())
                } else if step.is_infinite() {
                    Err(sf(SfError::not_supported(
                        "a RESAMPLE increment past the range of a FLOAT",
                    )))
                } else {
                    Ok(Stepping::Float(step))
                };
            }
            let scale = match column {
                Column::Decimal(_, scale) => u32::try_from(scale).unwrap_or(0),
                _ => 0,
            };
            // Past 38 digits no two values are a step apart.
            let step = scaled(text, scale)
                .unwrap_or_else(|| if text.starts_with('-') { -1 } else { i128::MAX });
            if step > 0 {
                Ok(Stepping::Whole(Grid::Number(step)))
            } else {
                Err(not_positive())
            }
        }
        _ => internal_err!("an increment {increment:?}"),
    }
}

/// The values of a column as whole numbers: units of its scale, days, or
/// nanoseconds.
fn whole(array: &ArrayRef) -> Result<Vec<Option<i128>>> {
    Ok(match column_of(array.data_type())? {
        Column::Whole => {
            let array = arrow::compute::cast(array, &DataType::Decimal128(38, 0))?;
            array.as_primitive::<Decimal128Type>().iter().collect()
        }
        Column::Decimal(..) => array.as_primitive::<Decimal128Type>().iter().collect(),
        Column::Date => array
            .as_primitive::<Date32Type>()
            .iter()
            .map(|v| v.map(i128::from))
            .collect(),
        Column::Ntz => instants::values(array)?.collect(),
        Column::Float => return internal_err!("a FLOAT has no whole values"),
    })
}

fn far() -> DataFusionError {
    sf(SfError::not_supported(
        "a RESAMPLE step outside the range of its type",
    ))
}

/// [`whole`] the other way round.
fn array_of(ty: &DataType, values: Vec<Option<i128>>) -> Result<ArrayRef> {
    Ok(match column_of(ty)? {
        Column::Whole => {
            let wide: ArrayRef =
                Arc::new(Decimal128Array::from(values).with_precision_and_scale(38, 0)?);
            arrow::compute::cast(&wide, ty)?
        }
        Column::Decimal(precision, scale) => {
            Arc::new(Decimal128Array::from(values).with_precision_and_scale(precision, scale)?)
        }
        Column::Date => {
            let days = values
                .into_iter()
                .map(|v| v.map(|v| i32::try_from(v).map_err(|_| far())).transpose())
                .collect::<Result<Vec<_>>>()?;
            Arc::new(Date32Array::from(days))
        }
        Column::Ntz => instants::column(false, values.into_iter().map(Ok), far)?,
        Column::Float => return internal_err!("a FLOAT has no whole values"),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Resample {
    kind: Kind,
    signature: Signature,
}

impl ScalarUDFImpl for Resample {
    fn name(&self) -> &'static str {
        match self.kind {
            Kind::Steps => "snowmock_resample",
            Kind::Value => VALUE,
            Kind::Keep => KEEP,
            Kind::Bucket => "snowmock_resample_bucket",
            Kind::Anchor => "snowmock_resample_anchor",
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(column) = args.arg_fields.first() else {
            return internal_err!("{} without arguments", self.name());
        };
        if self.kind == Kind::Anchor {
            return Ok(Arc::new(Field::new(self.name(), DataType::Float64, true)));
        }
        if self.kind != Kind::Steps {
            // The column as it is, which can be NULL now.
            let field = column.as_ref().clone().with_nullable(true);
            return Ok(Arc::new(field.with_name(self.name())));
        }
        let increment = args.scalar_arguments.get(6).copied().flatten();
        let Some(increment) = increment.and_then(|v| v.try_as_str().flatten()) else {
            return internal_err!("a RESAMPLE without an increment");
        };
        // The errors are of the statement, so they come without any row too.
        stepping(column_of(column.data_type())?, increment)?;
        let item = Field::new_list_field(column.data_type().clone(), true);
        Ok(Arc::new(Field::new(
            self.name(),
            DataType::List(Arc::new(item)),
            false,
        )))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = call.number_rows;
        let mut args = call.args.into_iter();
        let mut next_array = || {
            let Some(arg) = args.next() else {
                return internal_err!("a RESAMPLE function with too few arguments");
            };
            arg.into_array(rows)
        };
        let value = next_array()?;
        let out = match self.kind {
            Kind::Anchor => {
                if value.data_type().is_floating() {
                    Arc::new(floats(&value)?)
                } else {
                    new_null_array(&DataType::Float64, rows)
                }
            }
            Kind::Value | Kind::Keep => {
                let gap = next_array()?;
                let added = arrow::compute::is_not_null(&gap)?;
                let other = if self.kind == Kind::Value {
                    gap
                } else {
                    new_null_array(value.data_type(), rows)
                };
                zip(&added, &other, &value)?
            }
            Kind::Bucket => {
                let gap = next_array()?;
                bucket(&value, &gap, &text_of(args.next())?)?
            }
            Kind::Steps => {
                let previous = next_array()?;
                let next = next_array()?;
                let lowest = next_array()?;
                let highest = next_array()?;
                let anchor = next_array()?;
                let increment = text_of(args.next())?;
                let around = [&previous, &next, &lowest, &highest, &anchor];
                steps(&value, around, &increment)?
            }
        };
        Ok(ColumnarValue::Array(out))
    }
}

/// The increment, which is written into the call.
fn text_of(arg: Option<ColumnarValue>) -> Result<String> {
    if let Some(ColumnarValue::Scalar(
        ScalarValue::Utf8(Some(text))
        | ScalarValue::Utf8View(Some(text))
        | ScalarValue::LargeUtf8(Some(text)),
    )) = arg
    {
        Ok(text)
    } else {
        internal_err!("a RESAMPLE without an increment")
    }
}

fn floats(array: &ArrayRef) -> Result<Float64Array> {
    let array = arrow::compute::cast(array, &DataType::Float64)?;
    Ok(array.as_primitive::<Float64Type>().clone())
}

/// The step of each row, which of an added one is that of its value `gap`.
fn bucket(value: &ArrayRef, gap: &ArrayRef, increment: &str) -> Result<ArrayRef> {
    let ty = value.data_type();
    let added = arrow::compute::is_not_null(gap)?;
    let filled = zip(&added, gap, value)?;
    Ok(match stepping(column_of(ty)?, increment)? {
        Stepping::Whole(grid) => {
            let own = whole(&filled)?
                .into_iter()
                .map(|v| v.map(|v| grid.step_of(v)))
                .collect();
            array_of(ty, own)?
        }
        Stepping::Float(step) => {
            let own: Float64Array = floats(&filled)?
                .iter()
                .map(|v| v.map(|v| float_step_of(step, v)))
                .collect();
            arrow::compute::cast(&(Arc::new(own) as ArrayRef), ty)?
        }
    })
}

/// The list of each row, see the module.
fn steps(value: &ArrayRef, around: [&ArrayRef; 5], increment: &str) -> Result<ArrayRef> {
    let [previous, next, lowest, highest, anchor] = around;
    let ty = value.data_type().clone();
    let mut lengths = Vec::with_capacity(value.len());
    let items = match stepping(column_of(&ty)?, increment)? {
        Stepping::Whole(grid) => {
            let (value, next) = (whole(value)?, whole(next)?);
            let mut out = Vec::new();
            for (row, (v, next)) in value.into_iter().zip(next).enumerate() {
                let start = out.len();
                out.push(None);
                if let Some(v) = v {
                    let most = MOST_ADDED + row + 1;
                    added(grid, v, previous.is_null(row), next, most, &mut out)?;
                }
                lengths.push(out.len() - start);
            }
            array_of(&ty, out)?
        }
        Stepping::Float(step) => {
            let (value, next) = (floats(value)?, floats(next)?);
            let (lowest, highest) = (floats(lowest)?, floats(highest)?);
            let anchor = (anchor.data_type() != &DataType::Null)
                .then(|| floats(anchor))
                .transpose()?;
            let mut out = Vec::new();
            for (row, v) in value.iter().enumerate() {
                let start = out.len();
                out.push(None);
                if let Some(v) = v {
                    let anchor = anchor
                        .as_ref()
                        .and_then(|a| a.is_valid(row).then(|| a.value(row)));
                    let points = Floats::new(step, lowest.value(row), highest.value(row), anchor)?;
                    let next = next.is_valid(row).then(|| next.value(row));
                    let most = MOST_ADDED + row + 1;
                    points.added(v, previous.is_null(row), next, most, &mut out)?;
                }
                lengths.push(out.len() - start);
            }
            arrow::compute::cast(&(Arc::new(Float64Array::from(out)) as ArrayRef), &ty)?
        }
    };
    let field = Arc::new(Field::new_list_field(ty, true));
    Ok(Arc::new(ListArray::try_new(
        field,
        OffsetBuffer::from_lengths(lengths),
        items,
        None,
    )?))
}
