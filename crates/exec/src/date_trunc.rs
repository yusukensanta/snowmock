//! `TRUNC(<date or timestamp or time>, <part>)`, its alias `TRUNCATE` and
//! `DATE_TRUNC(<part>, <date or timestamp or time>)`.
//!
//! The engine's `trunc` takes only numbers. [`Planner`] turns a call whose
//! first argument is a `DATE`, `TIMESTAMP_*` or `TIME` into the engine
//! function `snowmock_trunc_part(value, part)`, with `part` rewritten to one
//! canonical name. Recorded on Snowflake 2026-12-19 (#198):
//!
//! - The part is a string literal, in any case and with no spaces around it.
//!   Anything else that isn't a string literal fails with `002150`, an
//!   unknown name with `002151`, and a part a `TIME` has no use for (`MONTH`)
//!   with `002152`; all three are compile errors, so `WHERE FALSE` doesn't
//!   avoid them. A `NULL` part gives a `NULL` `VARCHAR`.
//! - Each part has aliases (`MM`, `MON`, `MONTHS` for `MONTH`); the table is
//!   [`Part::parse`].
//! - A `DATE` stays a `DATE`: `HOUR` and smaller parts return it unchanged. A
//!   timestamp or `TIME` keeps its kind, and its scale is 9 whatever the
//!   input's.
//! - `WEEK` starts on the day the session's `WEEK_START` names (0 and 1
//!   Monday, 2 Tuesday ... 7 Sunday; recorded 2026-12-19 for 0 to 7, #223).
//!   `MILLISECOND` and `MICROSECOND` cut to 3 and 6
//!   digits; `NANOSECOND` keeps them all.
//! - A `TIMESTAMP_LTZ` is cut by its wall-clock time in the session zone, and
//!   the result is the earlier instant of an hour that happens twice: the
//!   second `01:30` of a clock-change night truncated to the hour is `01:00`
//!   of the first pass.
//!
//! `DATE_TRUNC` gives the same values (recorded 2026-12-23, #255) with its
//! arguments the other way round. It also takes the part as a bare or quoted
//! word (`DATE_TRUNC(week, d)`), which wins over a column of that name; a
//! qualified column gives its last name. A
//! value that isn't a date, time or timestamp fails with `002016`, and an
//! untyped `NULL` value gives a `NULL` `VARCHAR`.

use crate::argument_types::unread;
use crate::typing::TypeOf as _;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{
    DataType, Date32Type, Field, FieldRef, Time64NanosecondType, TimeUnit, TimestampSecondType,
};
use arrow::temporal_conversions::as_datetime_with_timezone;
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility, lit,
};
use snowmock_core::SfError;

use crate::instants::{self, Stamp, at_offset};
use crate::ltz;
use crate::now::{NTZ_SCALE, SCALE};
use crate::week::{arity_error, type_error};

const NAME: &str = "snowmock_trunc_part";
const DATE_TRUNC: &str = "date_trunc";

/// `DATE_TRUNC` as the planner finds it, in place of the engine's own;
/// [`Planner`] replaces every call.
pub(crate) fn date_trunc_function() -> ScalarUDF {
    ScalarUDF::from(DateTrunc {
        signature: Signature::one_of(
            vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
            Volatility::Immutable,
        ),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct DateTrunc {
    signature: Signature,
}

impl ScalarUDFImpl for DateTrunc {
    fn name(&self) -> &'static str {
        DATE_TRUNC
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("date_trunc is planned as {NAME}")
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("date_trunc is planned as {NAME}")
    }
}

/// A date or time part to cut to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Year,
    Quarter,
    Month,
    Week,
    Day,
    Hour,
    Minute,
    Second,
    Millisecond,
    Microsecond,
    Nanosecond,
}

impl Part {
    /// The part a name stands for, in any case.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "year" | "years" | "y" | "yy" | "yyy" | "yyyy" | "yr" | "yrs" => Self::Year,
            "quarter" | "quarters" | "q" | "qtr" | "qtrs" => Self::Quarter,
            "month" | "months" | "mm" | "mon" | "mons" => Self::Month,
            "week" | "weeks" | "w" | "wk" => Self::Week,
            "day" | "days" | "d" | "dd" | "dayofmonth" => Self::Day,
            "hour" | "hours" | "h" | "hh" | "hr" | "hrs" => Self::Hour,
            "minute" | "minutes" | "m" | "mi" | "min" | "mins" => Self::Minute,
            "second" | "seconds" | "s" | "sec" | "secs" => Self::Second,
            "millisecond" | "milliseconds" | "ms" | "msec" | "msecs" | "mseconds"
            | "millisecon" => Self::Millisecond,
            "microsecond" | "microseconds" | "us" | "usec" | "usecs" | "useconds" => {
                Self::Microsecond
            }
            "nanosecond" | "nanoseconds" | "ns" | "nsec" | "nsecs" | "nsecond" | "nseconds"
            | "nanosec" | "nanosecs" => Self::Nanosecond,
            _ => return None,
        })
    }

    /// The name [`Self::parse`] takes back, which the engine function gets.
    pub(crate) fn canonical(self) -> &'static str {
        match self {
            Self::Year => "year",
            Self::Quarter => "quarter",
            Self::Month => "month",
            Self::Week => "week",
            Self::Day => "day",
            Self::Hour => "hour",
            Self::Minute => "minute",
            Self::Second => "second",
            Self::Millisecond => "millisecond",
            Self::Microsecond => "microsecond",
            Self::Nanosecond => "nanosecond",
        }
    }

    /// Nanoseconds in a part shorter than a day.
    pub(crate) fn step(self) -> Option<i64> {
        Some(match self {
            Self::Hour => 3_600_000_000_000,
            Self::Minute => 60_000_000_000,
            Self::Second => 1_000_000_000,
            Self::Millisecond => 1_000_000,
            Self::Microsecond => 1_000,
            Self::Nanosecond => 1,
            _ => return None,
        })
    }
}

const DAY: i64 = 86_400_000_000_000;

/// Days since the epoch of a proleptic Gregorian date.
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The `(year, month, day)` of a day since the epoch.
pub(crate) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// A day since the epoch cut to the start of its year, quarter, month or
/// week; a part under a month leaves a day (a week is cut by weekday, and
/// 1970-01-01 was a Thursday). `week_start` is the session's `WEEK_START`:
/// 0 and 1 mean Monday, 2 to 7 the following days up to Sunday.
pub(crate) fn cut_day(days: i64, part: Part, week_start: u8) -> i64 {
    let (y, m, _) = civil_from_days(days);
    match part {
        Part::Year => days_from_civil(y, 1, 1),
        Part::Quarter => days_from_civil(y, (m - 1) / 3 * 3 + 1, 1),
        Part::Month => days_from_civil(y, m, 1),
        Part::Week => days - (days + 3 - i64::from(week_start.max(1) - 1)).rem_euclid(7),
        _ => days,
    }
}

// Wall clocks are `i128` nanoseconds: at the ends of the `i64` range a zone's
// wall clock, or a step on the way to the result, lies outside it.

/// A wall-clock time (nanoseconds since the epoch, as if in UTC) cut to `part`.
fn cut_wall(wall: i128, part: Part, week_start: u8) -> Option<i128> {
    match part.step() {
        None => {
            let days = i64::try_from(wall.div_euclid(i128::from(DAY))).ok()?;
            Some(i128::from(cut_day(days, part, week_start)) * i128::from(DAY))
        }
        Some(step) => Some(wall.div_euclid(i128::from(step)) * i128::from(step)),
    }
}

/// A `DATE` (days since the epoch) cut to `part`; a part under a day leaves it.
fn cut_days(days: i32, part: Part, week_start: u8) -> Option<i32> {
    i32::try_from(cut_day(i64::from(days), part, week_start)).ok()
}

/// The instants that have a wall clock in every zone, in seconds from 1970: a day
/// less at each end than the calendar has, which knows the zones and panics for a
/// wall clock past its own ends (the years -262143 and 262142).
const HAS_WALL_CLOCK: RangeInclusive<i64> = -8_334_601_142_400..=8_210_266_790_399;

/// How far the wall clock in `tz` is ahead of UTC at `instant`, in nanoseconds;
/// `None` for an instant outside [`HAS_WALL_CLOCK`].
fn offset(instant: i128, tz: Tz) -> Option<i128> {
    // Offsets are whole seconds and change on one.
    let secs = i64::try_from(instant.div_euclid(1_000_000_000)).ok()?;
    if !HAS_WALL_CLOCK.contains(&secs) {
        return None;
    }
    let ahead = |secs: i64| {
        let wall = as_datetime_with_timezone::<TimestampSecondType>(secs, tz)?.naive_local();
        Some(wall.and_utc().timestamp() - secs)
    };
    let found = match secs {
        AFTER_ZONES.. if ahead(IN_JANUARY)? == ahead(IN_JULY)? => ahead(IN_JULY)?,
        AFTER_ZONES.. => ahead(same_time_of_year(secs))?,
        _ => ahead(secs)?,
    };
    Some(i128::from(found) * 1_000_000_000)
}

/// 2100 begins, in seconds from 1970. The changes to summer time and back are only known
/// until then.
const AFTER_ZONES: i64 = 4_102_444_800;

/// Days in January and in July 2099: a zone has the same offset on both unless it has
/// summer time in the end. `Africa/Casablanca` has none after 2087.
const IN_JANUARY: i64 = AFTER_ZONES - 350 * 86_400;
const IN_JULY: i64 = AFTER_ZONES - 170 * 86_400;

/// `secs`, a time after 2099, in a year before 2100 that has the same days on the same
/// weekdays. Summer time goes by these, and Snowflake has it in every year (recorded
/// 2026-12-28).
///
/// From March on a leap year has the days of another one, so 12 years are enough for
/// both parts of a year. Before them `Asia/Gaza` has breaks for Ramadan.
fn same_time_of_year(secs: i64) -> i64 {
    let day = secs.div_euclid(86_400);
    let (year, month, _) = civil_from_days(day);
    let start = |year| days_from_civil(year, if month < 3 { 1 } else { 3 }, 1);
    let weekday = |year| start(year).rem_euclid(7);
    let like = (2088..2100)
        .rev()
        .find(|&like| weekday(like) == weekday(year));
    secs - (start(year) - start(like.unwrap_or(2099))) * 86_400
}

/// The wall-clock time of an instant, as nanoseconds since the epoch in `tz`
/// (UTC for a `TIMESTAMP_NTZ`, whose value is its wall clock).
pub(crate) fn local(ns: i128, tz: Option<&Tz>) -> Option<i128> {
    match tz {
        Some(tz) => Some(ns + offset(ns, *tz)?),
        None => Some(ns),
    }
}

/// The instant of a wall-clock time in `tz`, the earlier of two when the
/// clock repeats it. A time the clock skips takes the offset before the gap.
pub(crate) fn instant(wall: i128, tz: Option<&Tz>) -> Option<i128> {
    let Some(&tz) = tz else { return Some(wall) };
    let before = offset(wall - i128::from(DAY), tz)?;
    let after = offset(wall + i128::from(DAY), tz)?;
    [before, after]
        .into_iter()
        .filter_map(|o| (offset(wall - o, tz)? == o).then_some(wall - o))
        .min()
        .or(Some(wall - before))
}

/// A timestamp (nanoseconds since the epoch) cut to `part` in `tz`.
fn cut_timestamp(ns: i128, part: Part, tz: Option<&Tz>, week_start: u8) -> Option<i128> {
    instant(cut_wall(local(ns, tz)?, part, week_start)?, tz)
}

/// A `TIMESTAMP_TZ` cut by the wall clock of its offset, which stays.
fn cut_tz((at, minutes): (i128, i16), part: Part, week_start: u8) -> Option<(i128, i16)> {
    let wall = at_offset(at, minutes);
    let cut = cut_wall(wall, part, week_start)?;
    Some((at + cut - wall, minutes))
}

/// A `TIME` (nanoseconds since midnight) cut to `part`, which is under a day.
fn cut_time(ns: i64, part: Part) -> Option<i64> {
    let step = part.step()?;
    Some(ns.div_euclid(step) * step)
}

/// The kinds of value [`Planner`] takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Date,
    Time,
    Ntz,
    Ltz,
    Tz,
}

impl Kind {
    fn of(ty: &DataType) -> Option<Self> {
        match ty {
            DataType::Date32 => Some(Self::Date),
            DataType::Time64(TimeUnit::Nanosecond) => Some(Self::Time),
            ty => Stamp::of(ty).map(|stamp| match stamp {
                Stamp::Ntz => Self::Ntz,
                Stamp::Ltz => Self::Ltz,
                Stamp::Tz => Self::Tz,
            }),
        }
    }
}

/// Whether `TRUNC` cuts a value of the type `ty` to a part of a date.
pub(crate) fn takes(ty: &DataType) -> bool {
    Kind::of(ty).is_some()
}

/// The error of `TRUNC(value, part)` where the value has neither places nor a date: the
/// part is looked at first.
pub(crate) fn no_date(value: &Expr, part: &Expr, schema: &DFSchema) -> Result<DataFusionError> {
    let Some(name) = crate::arith::string_literal(part) else {
        // What is no text is named as the call that makes one of it.
        let (ty, part) = (part.type_of(schema)?, crate::mixed_bytes::written(part));
        let part = match ty {
            DataType::Boolean => format!("BOOLEAN_TO_TEXT({part})"),
            ty if ty.is_string() => part,
            _ => format!("TO_CHAR({part})"),
        };
        let message = format!(
            "Date/time component [{part} ]for function TRUNC needs to be an identifier or a \
             string literal."
        );
        return Ok(compile_error("002150", &message));
    };
    if Part::parse(name).is_none() {
        let message = format!("['{name}'] is not a valid date/time component for function TRUNC.");
        return Ok(compile_error("002151", &message));
    }
    let ty = crate::mixed_bytes::type_name(value, schema)?;
    let message = format!("\nFunction TRUNC does not support {ty} argument type");
    Ok(compile_error("002016", &message))
}

fn compile_error(code: &str, message: &str) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(
        code,
        match code {
            "002150" => "42601",
            "002016" => "22000",
            _ => "22023",
        },
        if message.starts_with('\n') {
            format!("SQL compilation error:{message}")
        } else {
            format!("SQL compilation error: {message}")
        },
    )))
}

fn out_of_range() -> DataFusionError {
    DataFusionError::External(Box::new(SfError::not_supported(
        "a timestamp out of range after truncating",
    )))
}

/// Plans `TRUNC` and `TRUNCATE` over dates, times and timestamps.
#[derive(Debug)]
pub(crate) struct Planner {
    udf: Arc<ScalarUDF>,
}

impl Planner {
    /// A planner whose `TIMESTAMP_LTZ` values are cut in `time_zone` and
    /// whose weeks start as `week_start` (the session's `WEEK_START`) says.
    pub(crate) fn new(time_zone: &str, week_start: u8) -> Self {
        Self {
            udf: Arc::new(function(time_zone, week_start)),
        }
    }
}

/// The engine function [`Planner`] calls, for a session whose zone is
/// `time_zone` and `WEEK_START` is `week_start`.
pub(crate) fn function(time_zone: &str, week_start: u8) -> ScalarUDF {
    ScalarUDF::from(TruncPart {
        signature: Signature::any(2, Volatility::Immutable),
        time_zone: time_zone.to_string(),
        week_start,
    })
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let (function, value, part) = match (expr.func.name(), expr.args.as_slice()) {
            ("trunc", [value, part]) => ("TRUNC", value, part),
            (DATE_TRUNC, [part, value]) => ("DATE_TRUNC", value, part),
            (DATE_TRUNC, args) => return Err(arity_error("DATE_TRUNC", 2, args.len())),
            _ => return Ok(PlannerResult::Original(expr)),
        };
        let date_trunc = function == "DATE_TRUNC";
        let kind = value.type_of(schema).ok().as_ref().and_then(Kind::of);
        // `TRUNC` of anything else is the numeric function.
        if kind.is_none() && !date_trunc {
            return Ok(PlannerResult::Original(expr));
        }
        let null = || {
            let value = std::slice::from_ref(value);
            let null = unread(value, ScalarValue::Utf8(None));
            Ok(PlannerResult::Planned(null))
        };
        let name = match part {
            Expr::Literal(
                ScalarValue::Utf8(Some(s))
                | ScalarValue::LargeUtf8(Some(s))
                | ScalarValue::Utf8View(Some(s)),
                _,
            ) => s,
            Expr::Literal(v, _) if v.is_null() => return null(),
            // `DATE_TRUNC` also takes the part as a bare word, which reaches
            // the engine as a column of that name.
            Expr::Column(column) | Expr::OuterReferenceColumn(_, column) if date_trunc => {
                &column.name
            }
            other => {
                // A part in the second place is a column that isn't there.
                value.type_of(schema)?;
                return Err(compile_error(
                    "002150",
                    &format!(
                        "Date/time component [{other} ]for function {function} needs to be an identifier or a string literal."
                    ),
                ));
            }
        };
        if value.type_of(schema)? == DataType::Null {
            return null();
        }
        let Some(part) = Part::parse(name) else {
            return Err(compile_error(
                "002151",
                &format!("['{name}'] is not a valid date/time component for function {function}."),
            ));
        };
        let Some(kind) = kind else {
            return Err(type_error("DATE_TRUNC", value, schema));
        };
        if kind == Kind::Time && part.step().is_none_or(|s| s > 3_600_000_000_000) {
            return Err(compile_error(
                "002152",
                &format!(
                    "[{}] is not a valid date/time component for function {function} and type TIME.",
                    name.to_ascii_uppercase()
                ),
            ));
        }
        Ok(PlannerResult::Planned(Expr::ScalarFunction(
            ScalarFunction::new_udf(self.udf.clone(), vec![value.clone(), lit(part.canonical())]),
        )))
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct TruncPart {
    signature: Signature,
    time_zone: String,
    week_start: u8,
}

impl ScalarUDFImpl for TruncPart {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    /// The input's type, with scale 9 whatever the input's.
    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{NAME} takes two arguments");
        };
        let Some(kind) = Kind::of(input.data_type()) else {
            return internal_err!("{NAME} takes a date, time or timestamp");
        };
        let mut entries = BTreeMap::from([(SCALE.to_string(), "9".to_string())]);
        if kind == Kind::Ntz {
            entries.insert(NTZ_SCALE.to_string(), "9".to_string());
        }
        let metadata: FieldMetadata = entries.into();
        Ok(Arc::new(metadata.add_to_field(Field::new(
            NAME,
            input.data_type().clone(),
            input.is_nullable(),
        ))))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value, part] = args.args.as_slice() else {
            return internal_err!("{NAME} takes two arguments");
        };
        let ColumnarValue::Scalar(ScalarValue::Utf8(Some(part))) = part else {
            return internal_err!("{NAME} takes a constant part");
        };
        let Some(part) = Part::parse(part) else {
            return internal_err!("{NAME}: no part {part}");
        };
        let array = value.to_array(args.number_rows)?;
        // A NULL is left out of these; a value whose cut can't be held fails
        // rather than turning into NULL in a NOT NULL column.
        let out: ArrayRef = match array.data_type() {
            DataType::Date32 => Arc::new(
                array
                    .as_primitive::<Date32Type>()
                    .try_unary::<_, Date32Type, _>(|v| {
                        cut_days(v, part, self.week_start).ok_or_else(out_of_range)
                    })?,
            ),
            DataType::Time64(TimeUnit::Nanosecond) => Arc::new(
                array
                    .as_primitive::<Time64NanosecondType>()
                    .try_unary::<_, Time64NanosecondType, _>(|v| {
                        cut_time(v, part).ok_or_else(out_of_range)
                    })?,
            ),
            ty => match Stamp::of(ty) {
                Some(Stamp::Tz) => {
                    let cut = |v| cut_tz(v, part, self.week_start).ok_or_else(out_of_range);
                    let out = instants::zoned(&array)?.map(|v| v.map(cut).transpose());
                    instants::zoned_column(out, out_of_range)?
                }
                Some(stamp) => {
                    let ltz = stamp == Stamp::Ltz;
                    let tz = ltz.then(|| ltz::zone(&self.time_zone)).transpose()?;
                    let cut = |v| {
                        cut_timestamp(v, part, tz.as_ref(), self.week_start)
                            .ok_or_else(out_of_range)
                    };
                    let out = instants::values(&array)?.map(|v| v.map(cut).transpose());
                    instants::column(ltz, out, out_of_range)?
                }
                None => return internal_err!("{NAME} takes a date, time or timestamp, not {ty}"),
            },
        };
        Ok(match value {
            ColumnarValue::Scalar(_) => {
                ColumnarValue::Scalar(ScalarValue::try_from_array(out.as_ref(), 0)?)
            }
            ColumnarValue::Array(_) => ColumnarValue::Array(out),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use snowmock_core::Value;

    const T0: snowmock_core::Timestamp =
        snowmock_core::Timestamp::from_micros(1_709_296_496_789_012);

    #[test]
    fn wall_clocks_end_a_day_before_the_calendar() {
        use arrow::temporal_conversions::as_datetime;

        const DAY: i64 = 86_400;
        let shown = |secs| {
            as_datetime::<TimestampSecondType>(secs)
                .unwrap()
                .to_string()
        };
        let (first, last) = HAS_WALL_CLOCK.into_inner();
        assert_eq!(shown(first - DAY), "-262143-01-01 00:00:00");
        assert_eq!(shown(last + DAY), "+262142-12-31 23:59:59");
        for zone in ["Pacific/Kiritimati", "Pacific/Apia", "Asia/Tokyo", "UTC"] {
            let tz: Tz = zone.parse().unwrap();
            for secs in [first, last] {
                let at = i128::from(secs) * 1_000_000_000;
                assert!(local(at, Some(&tz)).is_some(), "{zone} {secs}");
            }
            for secs in [first - 1, last + 1] {
                let at = i128::from(secs) * 1_000_000_000;
                assert_eq!(local(at, Some(&tz)), None, "{zone} {secs}");
            }
        }
    }

    fn engine() -> crate::Engine {
        crate::Engine::new(snowmock_storage::PartitionStore::in_memory())
    }

    fn time(zone: &str) -> crate::StatementTime {
        week_time(zone, 0)
    }

    fn week_time(zone: &str, week_start: u8) -> crate::StatementTime {
        crate::StatementTime {
            start: T0,
            time_zone: zone.into(),
            week_start,
            week_of_year_policy: 0,
            formats: crate::SessionFormats::default(),
            numbers: None,
        }
    }

    /// The single value and column type of `SELECT {expr}`, or the error.
    fn run(zone: &str, expr: &str) -> Result<(Value, snowmock_core::SfType), (String, String)> {
        let sql = format!(r#"SELECT {expr} AS "X""#);
        let engine = engine();
        let res = engine
            .query(&sql, vec![], time(zone))
            .map_err(|e| (e.code, e.message))?;
        let described = engine.describe(&sql, vec![], time(zone)).unwrap();
        assert_eq!(described, res.columns, "{expr}");
        Ok((res.rows[0][0].clone(), res.columns[0].ty))
    }

    fn days(date: &str) -> i32 {
        let p: Vec<i64> = date.split('-').map(|n| n.parse().unwrap()).collect();
        i32::try_from(days_from_civil(p[0], p[1], p[2])).unwrap()
    }

    fn nanos(wall: &str) -> i128 {
        let (date, time) = wall.split_once(' ').unwrap();
        let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
        let p: Vec<i128> = hms.split(':').map(|n| n.parse().unwrap()).collect();
        let frac: i128 = format!("{frac:0<9}").parse().unwrap();
        i128::from(days(date)) * 86_400_000_000_000
            + ((p[0] * 60 + p[1]) * 60 + p[2]) * 1_000_000_000
            + frac
    }

    const DATE: &str = "CAST('2024-05-17' AS DATE)";
    const NTZ: &str = "CAST('2024-05-17 13:14:15.123456789' AS TIMESTAMP)";
    const LTZ: &str =
        "snowmock_timestamp_scale(CAST('2024-05-17 13:14:15.123456789' AS TIMESTAMP), 9, true)";

    #[test]
    fn dates_are_cut_to_the_part() {
        // Recorded on Snowflake (#198). Parts under a day leave a date as it is.
        for (part, want) in [
            ("year", "2024-01-01"),
            ("quarter", "2024-04-01"),
            ("month", "2024-05-01"),
            ("week", "2024-05-13"),
            ("day", "2024-05-17"),
            ("hour", "2024-05-17"),
            ("minute", "2024-05-17"),
            ("second", "2024-05-17"),
            ("millisecond", "2024-05-17"),
            ("microsecond", "2024-05-17"),
            ("nanosecond", "2024-05-17"),
        ] {
            for f in ["trunc", "truncate"] {
                let got = run("UTC", &format!("{f}({DATE}, '{part}')")).unwrap();
                assert_eq!(
                    got,
                    (Value::Date(days(want)), snowmock_core::SfType::Date),
                    "{f} {part}"
                );
            }
        }
    }

    #[test]
    fn weeks_start_on_monday_and_cross_year_ends() {
        for (date, part, want) in [
            ("2024-01-07", "week", "2024-01-01"),
            ("2024-01-01", "week", "2024-01-01"),
            ("2024-12-30", "year", "2024-01-01"),
            ("2024-02-29", "quarter", "2024-01-01"),
            ("0001-01-01", "week", "0001-01-01"),
            ("1969-07-20", "week", "1969-07-14"),
            ("1969-07-20", "month", "1969-07-01"),
            ("9999-12-31", "year", "9999-01-01"),
        ] {
            let got = run("UTC", &format!("trunc(CAST('{date}' AS DATE), '{part}')")).unwrap();
            assert_eq!(got.0, Value::Date(days(want)), "{date} {part}");
        }
    }

    #[test]
    fn weeks_start_on_the_day_week_start_names() {
        // Recorded on Snowflake (#223): 2024-05-17 is a Friday, 2024-05-15 a
        // Wednesday; 0 and 1 both mean Monday.
        let engine = engine();
        let sql = "SELECT trunc(CAST('2024-05-17' AS DATE), 'week')::VARCHAR, \
            trunc(CAST('2024-05-15' AS DATE), 'wk')::VARCHAR, \
            trunc(CAST('2024-05-17 13:14:15' AS TIMESTAMP), 'week')::VARCHAR, \
            trunc(CAST('2024-05-17' AS DATE), 'month')::VARCHAR";
        for (n, friday, wednesday, ts) in [
            (0, "2024-05-13", "2024-05-13", "2024-05-13 00:00:00.000"),
            (1, "2024-05-13", "2024-05-13", "2024-05-13 00:00:00.000"),
            (2, "2024-05-14", "2024-05-14", "2024-05-14 00:00:00.000"),
            (3, "2024-05-15", "2024-05-15", "2024-05-15 00:00:00.000"),
            (4, "2024-05-16", "2024-05-09", "2024-05-16 00:00:00.000"),
            (5, "2024-05-17", "2024-05-10", "2024-05-17 00:00:00.000"),
            (6, "2024-05-11", "2024-05-11", "2024-05-11 00:00:00.000"),
            (7, "2024-05-12", "2024-05-12", "2024-05-12 00:00:00.000"),
        ] {
            let row = &engine.query(sql, vec![], week_time("UTC", n)).unwrap().rows[0];
            let text = |i: usize| match &row[i] {
                Value::Text(s) => s.clone(),
                other => panic!("{other:?}"),
            };
            assert_eq!(text(0), friday, "WEEK_START {n}");
            assert_eq!(text(1), wednesday, "WEEK_START {n}");
            assert_eq!(text(2), ts, "WEEK_START {n}");
            assert_eq!(
                text(3),
                "2024-05-01",
                "WEEK_START {n}: other parts ignore it"
            );
        }
    }

    #[test]
    fn part_names_and_aliases_ignore_case() {
        for part in ["mm", "MON", "Months", "MONTH", "mons", "Month"] {
            let got = run("UTC", &format!("trunc({DATE}, '{part}')")).unwrap();
            assert_eq!(got.0, Value::Date(days("2024-05-01")), "{part}");
        }
        for (alias, want) in [
            ("yyyy", Part::Year),
            ("qtr", Part::Quarter),
            ("wk", Part::Week),
            ("dayofmonth", Part::Day),
            ("hrs", Part::Hour),
            ("m", Part::Minute),
            ("mi", Part::Minute),
            ("secs", Part::Second),
            ("msecs", Part::Millisecond),
            ("us", Part::Microsecond),
            ("nsecond", Part::Nanosecond),
            ("millisecon", Part::Millisecond),
        ] {
            assert_eq!(Part::parse(alias), Some(want), "{alias}");
        }
        for bad in [
            "",
            " month",
            "week ",
            "woy",
            "dayofweek",
            "dow",
            "doy",
            "epoch",
            "wy",
            "dy",
            "millisecons",
        ] {
            assert_eq!(Part::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn timestamps_are_cut_and_keep_their_kind() {
        use snowmock_core::SfType::{TimestampLtz, TimestampNtz};
        let want = |s: &str| nanos(s);
        for (part, wall) in [
            ("year", "2024-01-01 00:00:00"),
            ("quarter", "2024-04-01 00:00:00"),
            ("month", "2024-05-01 00:00:00"),
            ("week", "2024-05-13 00:00:00"),
            ("day", "2024-05-17 00:00:00"),
            ("hour", "2024-05-17 13:00:00"),
            ("minute", "2024-05-17 13:14:00"),
            ("second", "2024-05-17 13:14:15"),
            ("millisecond", "2024-05-17 13:14:15.123"),
            ("microsecond", "2024-05-17 13:14:15.123456"),
            ("nanosecond", "2024-05-17 13:14:15.123456789"),
        ] {
            let (v, ty) = run("UTC", &format!("trunc({NTZ}, '{part}')")).unwrap();
            assert_eq!(v, Value::TimestampNtz(want(wall)), "ntz {part}");
            assert_eq!(ty, TimestampNtz { scale: 9 });
            let (v, ty) = run("UTC", &format!("truncate({LTZ}, '{part}')")).unwrap();
            assert_eq!(v, Value::TimestampLtz(want(wall)), "ltz {part}");
            assert_eq!(ty, TimestampLtz { scale: 9 });
        }
    }

    #[test]
    fn timestamps_before_the_epoch_cut_toward_the_past() {
        let got = run(
            "UTC",
            "trunc(CAST('1969-12-31 23:59:59.999' AS TIMESTAMP), 'second')",
        )
        .unwrap();
        assert_eq!(got.0, Value::TimestampNtz(nanos("1969-12-31 23:59:59")));
    }

    fn ltz_at(utc: &str) -> String {
        format!("snowmock_timestamp_scale(CAST('{utc}' AS TIMESTAMP), 9, true)")
    }

    /// The zones' changes are known until 2099 (recorded 2026-12-28).
    #[test]
    fn summer_time_goes_on_after_2099() {
        let hours = |zone: &str, at: &str| {
            let zone: Tz = zone.parse().unwrap();
            offset(nanos(at), zone).unwrap() / 3_600_000_000_000
        };
        for (zone, at, want) in [
            ("America/Los_Angeles", "2099-07-01 12:00:00", -7),
            ("America/Los_Angeles", "2101-07-01 12:00:00", -7),
            ("America/Los_Angeles", "2300-12-01 12:00:00", -8),
            ("America/Los_Angeles", "9999-07-01 12:00:00", -7),
            ("Europe/Berlin", "5000-07-01 12:00:00", 2),
            ("Europe/Berlin", "5000-01-01 12:00:00", 1),
            ("Australia/Sydney", "5000-01-01 12:00:00", 11),
            ("Asia/Tokyo", "5000-07-01 12:00:00", 9),
            // The second Sunday in March and the first in November, 2100 and 2104.
            ("America/Los_Angeles", "2100-03-14 09:59:59", -8),
            ("America/Los_Angeles", "2100-03-14 10:00:00", -7),
            ("America/Los_Angeles", "2100-11-07 08:59:59", -7),
            ("America/Los_Angeles", "2100-11-07 09:00:00", -8),
            ("America/Los_Angeles", "2104-03-09 10:00:00", -7),
            ("Africa/Casablanca", "2130-07-01 12:00:00", 1),
            // No break, as in 2084.
            ("Asia/Gaza", "2112-09-10 12:00:00", 3),
            ("America/Los_Angeles", "2104-02-29 23:59:59", -8),
        ] {
            assert_eq!(hours(zone, at), want, "{zone} {at}");
        }
        // The calendar repeats after 400 years.
        for zone in ["America/New_York", "Pacific/Chatham", "Asia/Kolkata"] {
            let zone: Tz = zone.parse().unwrap();
            for day in 0..800 {
                let at = nanos("2058-01-01 00:00:00") + i128::from(DAY) * day;
                let later = at + i128::from(DAY) * 146_097;
                assert_eq!(offset(at, zone), offset(later, zone), "{zone:?} {day}");
            }
        }
    }

    #[test]
    fn a_result_can_need_more_than_64_bits() {
        let ntz = "CAST('1677-10-01 00:00:00' AS TIMESTAMP)";
        for expr in [
            format!("date_trunc('year', {ntz})"),
            format!("trunc({ntz}, 'year')"),
            format!("truncate({ntz}, 'year')"),
            format!("coalesce(date_trunc('year', {ntz}), {ntz})"),
            format!("trunc({}, 'year')", ltz_at("1677-10-01 00:00:00")),
        ] {
            let first = nanos("1677-01-01 00:00:00");
            let got = run("UTC", &expr).unwrap().0;
            let want = [Value::TimestampNtz(first), Value::TimestampLtz(first)];
            assert!(want.contains(&got), "{expr}: {got:?}");
        }
        for expr in [
            "date_trunc('year', CAST(NULL AS TIMESTAMP))",
            "trunc(CAST(NULL AS TIMESTAMP), 'year')",
        ] {
            assert_eq!(run("UTC", expr).unwrap().0, Value::Null, "{expr}");
        }
    }

    #[test]
    fn ltz_at_the_ends_of_the_range_is_cut() {
        for (zone, part, utc, want) in [
            ("UTC", "hour", "2262-04-11 12:30:00", "2262-04-11 12:00:00"),
            ("UTC", "hour", "1677-09-21 12:30:00", "1677-09-21 12:00:00"),
            // The wall clock in Los Angeles is before the range, the
            // instant isn't.
            (
                "America/Los_Angeles",
                "second",
                "1677-09-21 01:00:00.5",
                "1677-09-21 01:00:00",
            ),
        ] {
            let got = run(zone, &format!("date_trunc('{part}', {})", ltz_at(utc))).unwrap();
            assert_eq!(got.0, Value::TimestampLtz(nanos(want)), "{zone} {utc}");
        }
    }

    #[test]
    fn ltz_is_cut_in_the_session_zone() {
        // `2024-05-17 13:14:15` UTC is `2024-05-17 22:14:15` in Tokyo and
        // `2024-05-17 06:14:15` in Los Angeles (recorded on Snowflake).
        let ltz = "snowmock_timestamp_scale(CAST('2024-05-17 13:14:15' AS TIMESTAMP), 9, true)";
        for (zone, part, utc) in [
            ("Asia/Tokyo", "day", "2024-05-16 15:00:00"),
            ("Asia/Tokyo", "month", "2024-04-30 15:00:00"),
            ("Asia/Kolkata", "hour", "2024-05-17 12:30:00"),
            ("Asia/Kolkata", "day", "2024-05-16 18:30:00"),
            ("America/Los_Angeles", "day", "2024-05-17 07:00:00"),
            ("America/Los_Angeles", "week", "2024-05-13 07:00:00"),
            ("America/Los_Angeles", "year", "2024-01-01 08:00:00"),
            ("UTC", "day", "2024-05-17 00:00:00"),
        ] {
            let got = run(zone, &format!("trunc({ltz}, '{part}')")).unwrap();
            assert_eq!(got.0, Value::TimestampLtz(nanos(utc)), "{zone} {part}");
        }
    }

    #[test]
    fn a_repeated_hour_takes_the_earlier_pass() {
        // On 2024-11-03 Los Angeles repeats 01:00-02:00. The second 01:30
        // (09:30 UTC) cut to the hour is the first 01:00 (08:00 UTC), as
        // recorded on Snowflake; the minute is cut on the wall clock too.
        let ltz = "snowmock_timestamp_scale(CAST('2024-11-03 09:30:00' AS TIMESTAMP), 9, true)";
        for (part, utc) in [
            ("hour", "2024-11-03 08:00:00"),
            ("minute", "2024-11-03 08:30:00"),
            ("day", "2024-11-03 07:00:00"),
        ] {
            let got = run("America/Los_Angeles", &format!("trunc({ltz}, '{part}')")).unwrap();
            assert_eq!(got.0, Value::TimestampLtz(nanos(utc)), "{part}");
        }
    }

    #[test]
    fn times_take_only_parts_under_a_day() {
        let time = "CAST('13:14:15.123456789' AS TIME)";
        let t = |h: i64, m: i64, s: i64, ns: i64| ((h * 60 + m) * 60 + s) * 1_000_000_000 + ns;
        for (part, want) in [
            ("hour", t(13, 0, 0, 0)),
            ("minute", t(13, 14, 0, 0)),
            ("second", t(13, 14, 15, 0)),
            ("ms", t(13, 14, 15, 123_000_000)),
            ("us", t(13, 14, 15, 123_456_000)),
            ("nanosecond", t(13, 14, 15, 123_456_789)),
        ] {
            let got = run("UTC", &format!("trunc({time}, '{part}')")).unwrap();
            assert_eq!(
                got,
                (Value::Time(want), snowmock_core::SfType::Time { scale: 9 }),
                "{part}"
            );
        }
        for part in ["day", "week", "month", "quarter", "year"] {
            let err = run("UTC", &format!("trunc({time}, '{part}')")).unwrap_err();
            assert_eq!(err.0, "002152", "{part}");
            assert!(err.1.contains(&part.to_uppercase()), "{err:?}");
        }
        assert_eq!(
            run("UTC", &format!("trunc({time}, 'bogus')"))
                .unwrap_err()
                .0,
            "002151"
        );
    }

    #[test]
    fn bad_parts_fail_when_the_query_is_planned() {
        for (part, code) in [
            ("'bogus'", "002151"),
            ("'woy'", "002151"),
            ("''", "002151"),
            ("' month'", "002151"),
            ("1", "002150"),
            ("upper('month')", "002150"),
            ("CAST('month' AS VARCHAR)", "002150"),
        ] {
            let err = run("UTC", &format!("trunc({DATE}, {part})")).unwrap_err();
            assert_eq!(err.0, code, "{part}: {err:?}");
            assert!(err.1.starts_with("SQL compilation error: "), "{err:?}");
        }
        let err = run("UTC", &format!("trunc({DATE}, 'bogus')")).unwrap_err();
        assert!(
            err.1
                .contains("['bogus'] is not a valid date/time component for function TRUNC.")
        );
        // Planned even where no row is read.
        let e = engine();
        let err = e
            .query(
                &format!(r#"SELECT 1 AS "X" WHERE trunc({DATE}, 'bogus') IS NULL"#),
                vec![],
                T0,
            )
            .unwrap_err();
        assert_eq!(err.code, "002151");
    }

    #[test]
    fn null_values_and_parts() {
        assert_eq!(
            run("UTC", "trunc(CAST(NULL AS DATE), 'month')").unwrap(),
            (Value::Null, snowmock_core::SfType::Date)
        );
        assert_eq!(
            run("UTC", &format!("trunc({DATE}, NULL)")).unwrap(),
            (Value::Null, snowmock_core::SfType::TEXT)
        );
    }

    #[test]
    fn numbers_still_truncate_to_a_scale() {
        let got = run("UTC", "trunc(1.567, 1)").unwrap();
        assert_eq!(
            got.0,
            Value::Number {
                unscaled: 15,
                scale: 1
            }
        );
    }

    #[test]
    fn cut_helpers() {
        assert_eq!(
            cut_time(86_399_999_999_999, Part::Hour),
            Some(82_800_000_000_000)
        );
        assert_eq!(cut_time(5, Part::Day), None);
        assert_eq!(
            cut_days(days("2024-05-17"), Part::Hour, 0),
            Some(days("2024-05-17"))
        );
    }
}
