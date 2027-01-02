//! `LAST_DAY`, `ADD_MONTHS`, `MONTHS_BETWEEN`, `NEXT_DAY`, `PREVIOUS_DAY`,
//! `DAYNAME`, `MONTHNAME`, `TIME_SLICE` and the `…_FROM_PARTS` functions.
//! Recorded on Snowflake 2026-12-26 (`recorded_dates/calendar.txt`):
//!
//! - A value counts by its wall clock: a `TIMESTAMP_LTZ`'s in the session's
//!   zone, a `TIMESTAMP_TZ`'s by its own offset.
//! - `ADD_MONTHS` keeps the end of a month at the end of a month, where
//!   `DATEADD` keeps the day.
//! - `MONTHS_BETWEEN` is whole for the same day of two months, or two last days.
//!   Else the days and the time of day add 31sts of a month.
//! - `NEXT_DAY` and `PREVIOUS_DAY` read the first two letters of the day.
//! - The parts of `…_FROM_PARTS` are rounded and may be past their range: month
//!   13 is the next January.
//! - The slices of `TIME_SLICE` are counted from 1970-01-01, those of weeks
//!   from the first day of its week.

use crate::argument_types::unread;
use crate::typing::TypeOf as _;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{
    Array, ArrayRef, AsArray, Date32Array, Decimal128Array, StringArray, Time64NanosecondArray,
};
use arrow::datatypes::{
    DataType, Date32Type, Field, FieldRef, Int64Type, Time64NanosecondType, TimeUnit,
};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, TypeSignature, Volatility, lit,
};
use snowmock_core::SfError;

use crate::StatementTime;
use crate::date_trunc::{Part, civil_from_days, cut_day, days_from_civil, local};
use crate::instants::{self, Stamp, at_offset, is_ltz, is_ntz, ltz_type, ntz_type};
use crate::int_args;
use crate::ltz::{from_wall, zone};
use crate::mixed_bytes::{invalid_arguments, type_name, type_names, written};
use crate::now::{NTZ_SCALE, SCALE};
use crate::sized;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::variant;
use crate::week::{arity_error, sf};

const DAY: i128 = 86_400_000_000_000;
const SECOND: i128 = 1_000_000_000;
/// 1970-01-01 was a Thursday, the fourth day of a week from Monday.
const EPOCH_WEEKDAY: i64 = 3;
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Zone {
    Ntz,
    Ltz,
    Tz,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    LastDay,
    AddMonths,
    MonthsBetween,
    NextDay,
    PreviousDay,
    DayName,
    MonthName,
    DateFromParts,
    TimeFromParts,
    TimestampFromParts(Zone),
    TimeSlice,
}

/// Each function's names; the first is the one that errors show.
const FUNCTIONS: &[(&str, Which)] = &[
    ("last_day", Which::LastDay),
    ("add_months", Which::AddMonths),
    ("months_between", Which::MonthsBetween),
    ("next_day", Which::NextDay),
    ("previous_day", Which::PreviousDay),
    ("dayname", Which::DayName),
    ("monthname", Which::MonthName),
    ("time_slice", Which::TimeSlice),
    ("date_from_parts", Which::DateFromParts),
    ("datefromparts", Which::DateFromParts),
    ("time_from_parts", Which::TimeFromParts),
    ("timefromparts", Which::TimeFromParts),
    ("timestamp_from_parts", Which::TimestampFromParts(Zone::Ntz)),
    ("timestampfromparts", Which::TimestampFromParts(Zone::Ntz)),
    (
        "timestamp_ntz_from_parts",
        Which::TimestampFromParts(Zone::Ntz),
    ),
    (
        "timestampntzfromparts",
        Which::TimestampFromParts(Zone::Ntz),
    ),
    (
        "timestamp_ltz_from_parts",
        Which::TimestampFromParts(Zone::Ltz),
    ),
    (
        "timestampltzfromparts",
        Which::TimestampFromParts(Zone::Ltz),
    ),
    (
        "timestamp_tz_from_parts",
        Which::TimestampFromParts(Zone::Tz),
    ),
    ("timestamptzfromparts", Which::TimestampFromParts(Zone::Tz)),
];

/// The functions to register in every engine session, so that the planner finds
/// them: it replaces every call.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    FUNCTIONS.iter().map(|&(name, _)| {
        ScalarUDF::from(Named {
            name,
            signature: Signature::one_of(
                vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
                Volatility::Immutable,
            ),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Named {
    name: &'static str,
    signature: Signature,
}

impl ScalarUDFImpl for Named {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("{} is planned as another function", self.name)
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is planned as another function", self.name)
    }
}

/// What an argument is, as far as these functions tell them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Date,
    Time,
    Timestamp(Zone),
    Text,
    Variant,
    Null,
    Other,
}

fn kind(expr: &Expr, schema: &DFSchema) -> Result<Kind> {
    Ok(match expr.type_of(schema)? {
        DataType::Date32 => Kind::Date,
        DataType::Time64(_) => Kind::Time,
        ty if is_ntz(&ty) => Kind::Timestamp(Zone::Ntz),
        ty if is_ltz(&ty) => Kind::Timestamp(Zone::Ltz),
        DataType::Null => Kind::Null,
        ty if is_timestamp_tz(&ty) => Kind::Timestamp(Zone::Tz),
        ty if ty.is_string() => Kind::Text,
        ty if variant::Kind::of(&ty) == Some(variant::Kind::Variant) => Kind::Variant,
        _ => Kind::Other,
    })
}

fn cast(value: &Expr, to: DataType) -> Expr {
    Expr::Cast(Cast::new(Box::new(value.clone()), to))
}

fn compile_error(code: &str, state: &str, message: &str) -> DataFusionError {
    sf(SfError::new(
        code,
        state,
        format!("SQL compilation error:{message}"),
    ))
}

/// `001044` for `function` over `args`.
fn refused(function: &str, args: &[Expr], schema: &DFSchema) -> Result<DataFusionError> {
    Ok(invalid_arguments(function, &type_names(args, schema)?))
}

/// A string or a `VARIANT` as a date; a date or timestamp as it is.
fn dated(function: &str, args: &[Expr], schema: &DFSchema) -> Result<Expr> {
    let Some(value) = args.first() else {
        return internal_err!("{function} without a value");
    };
    Ok(match kind(value, schema)? {
        Kind::Date | Kind::Timestamp(_) => value.clone(),
        Kind::Text | Kind::Variant => cast(value, DataType::Date32),
        _ => return Err(refused(function, args, schema)?),
    })
}

/// Plans the calls of this module's functions.
#[derive(Debug)]
pub(crate) struct Planner {
    time_zone: String,
    week_start: u8,
    int_args: int_args::Planner,
}

impl Planner {
    pub(crate) fn new(time: &StatementTime) -> Self {
        Self {
            time_zone: time.time_zone.clone(),
            week_start: time.week_start,
            int_args: int_args::Planner::new(),
        }
    }

    fn call(&self, which: Which, args: Vec<Expr>) -> Expr {
        ScalarUDF::from(Calendar {
            which,
            time_zone: self.time_zone.clone(),
            week_start: self.week_start,
            signature: Signature::variadic_any(Volatility::Immutable),
        })
        .call(args)
    }

    /// `value` rounded to a whole number of 32 bits.
    fn whole(&self, value: &Expr, function: &str, schema: &DFSchema) -> Result<Expr> {
        if value.type_of(schema)? == DataType::Boolean {
            return Err(refused(function, std::slice::from_ref(value), schema)?);
        }
        // A `VARIANT` is read as a number first.
        let value = match kind(value, schema)? {
            Kind::Variant => cast(value, DataType::Decimal128(38, 9)),
            _ => value.clone(),
        };
        let whole = self.int_args.whole(value, false)?;
        Ok(cast(&whole, DataType::Int64))
    }

    /// The call of `name`, a name of `which`, or `None` for NULL.
    fn plan(
        &self,
        which: Which,
        name: &str,
        args: &[Expr],
        schema: &DFSchema,
    ) -> Result<Option<Expr>> {
        let arity = |least: usize, most: usize| {
            let count = args.len();
            if (least..=most).contains(&count) {
                return Ok(());
            }
            let expected = if count < least { least } else { most };
            Err(arity_error(&name.to_ascii_uppercase(), expected, count))
        };
        Ok(Some(match which {
            Which::LastDay => {
                arity(1, 2)?;
                return self.last_day(args, schema);
            }
            Which::AddMonths => {
                arity(2, 2)?;
                return self.add_months(args, schema);
            }
            Which::MonthsBetween => {
                arity(2, 2)?;
                self.months_between(args, schema)?
            }
            Which::TimeSlice => {
                arity(3, 4)?;
                return self.time_slice(args, schema);
            }
            Which::NextDay | Which::PreviousDay => {
                arity(2, 2)?;
                if kind(&args[0], schema)? == Kind::Null || kind(&args[1], schema)? == Kind::Null {
                    return Ok(None);
                }
                let value = dated(&name.to_ascii_uppercase(), args, schema)?;
                let day = cast(&args[1], DataType::Utf8);
                self.call(which, vec![value, day])
            }
            Which::DayName | Which::MonthName => {
                arity(1, 1)?;
                if kind(&args[0], schema)? == Kind::Null {
                    let value = cast(&args[0], DataType::Date32);
                    self.call(which, vec![value])
                } else {
                    let value = dated(&name.to_ascii_uppercase(), args, schema)?;
                    self.call(which, vec![value])
                }
            }
            Which::DateFromParts | Which::TimeFromParts => {
                let (least, most) = match which {
                    Which::DateFromParts => (3, 3),
                    _ => (3, 4),
                };
                arity(least, most)?;
                let function = name.to_ascii_uppercase();
                let parts = self.parts(args, &function, schema)?;
                self.call(which, parts)
            }
            Which::TimestampFromParts(zone) => return self.timestamp(zone, name, args, schema),
        }))
    }

    fn last_day(&self, args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
        let which = Which::LastDay;
        let value = &args[0];
        match kind(value, schema)? {
            Kind::Null => return Ok(None),
            Kind::Date | Kind::Timestamp(_) => {}
            _ => {
                let ty = type_name(value, schema)?;
                let message = format!("\nFunction LAST_DAY does not support {ty} argument type");
                return Err(compile_error("002016", "22000", &message));
            }
        }
        let part = match args.get(1) {
            None => Part::Month,
            Some(Expr::Literal(v, _)) if v.is_null() => return Ok(None),
            Some(part) => last_day_part(part, schema)?,
        };
        let part = lit(part.canonical());
        Ok(Some(self.call(which, vec![value.clone(), part])))
    }

    fn add_months(&self, args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
        let which = Which::AddMonths;
        let (value, amount) = (&args[0], &args[1]);
        let of = kind(value, schema)?;
        if of == Kind::Null {
            return Ok(None);
        }
        let internal = match of {
            Kind::Date => "DATE_ADDMONTHSEOMTODATE",
            _ => "DATE_ADDMONTHSEOMTOTIMESTAMP",
        };
        if amount.type_of(schema)? == DataType::Boolean {
            let both = [amount.clone(), value.clone()];
            return Err(refused(internal, &both, schema)?);
        }
        let value = match of {
            Kind::Date | Kind::Timestamp(_) => value.clone(),
            Kind::Text | Kind::Variant => cast(value, ntz_type()),
            Kind::Time => {
                let message = "\nincompatible types: [TIME(9)] and [TIMESTAMP_NTZ(9)]";
                return Err(compile_error("001010", "42846", message));
            }
            _ => return Err(refused(internal, args, schema)?),
        };
        let amount = self.whole(amount, internal, schema)?;
        Ok(Some(self.call(which, vec![value, amount])))
    }

    fn months_between(&self, args: &[Expr], schema: &DFSchema) -> Result<Expr> {
        let which = Which::MonthsBetween;
        let kinds = [kind(&args[0], schema)?, kind(&args[1], schema)?];
        let known = |of: &Kind| matches!(of, Kind::Date | Kind::Timestamp(_));
        if kinds.iter().all(known) {
            return Ok(self.call(which, args.to_vec()));
        }
        // A type that is none of these is refused first, but beside a NULL.
        let other = |of: &Kind| matches!(of, Kind::Time | Kind::Other);
        if kinds.iter().any(other) && !kinds.contains(&Kind::Null) {
            // Snowflake's own function takes them the other way.
            let turned = [args[1].clone(), args[0].clone()];
            let function = if kinds.contains(&Kind::Date) {
                "DATE_DIFFDATEINMONTHS"
            } else {
                "DATE_DIFFTIMESTAMPINMONTHS"
            };
            return Err(refused(function, &turned, schema)?);
        }
        // The message names the type of the second one before that of the first, and
        // `NULL` only where nothing else is left.
        let unread = [1, 0].into_iter().filter(|at| !known(&kinds[*at]));
        let (nulls, typed): (Vec<_>, Vec<_>) = unread.partition(|at| kinds[*at] == Kind::Null);
        let at = typed.first().or(nulls.first()).copied().unwrap_or(0);
        let ty = match kinds[at] {
            Kind::Null => "NULL".to_string(),
            _ => type_name(&args[at], schema)?,
        };
        let message = format!("\nFunction EXTRACT does not support {ty} argument type");
        Err(compile_error("002016", "22000", &message))
    }

    /// `TIME_SLICE(value, length, part [, 'START' | 'END'])`.
    fn time_slice(&self, args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
        let value = &args[0];
        let of = kind(value, schema)?;
        match of {
            Kind::Date | Kind::Timestamp(Zone::Ntz) => {}
            Kind::Null => return Ok(None),
            _ => {
                let ty = type_name(value, schema)?;
                let message = format!("\nFunction TIME_SLICE does not support {ty} argument type");
                return Err(compile_error("002016", "22000", &message));
            }
        }
        let Some(length) = slice_length(&args[1], schema)? else {
            return Ok(None);
        };
        let part = match &args[2] {
            Expr::Literal(v, _) if v.is_null() => return Ok(None),
            part => slice_part(part, schema)?,
        };
        if of == Kind::Date && part.step().is_some() {
            return Err(compile_error(
                "002152",
                "22023",
                &format!(
                    " ['{}'] is not a valid date/time component for function TIME_SLICE and type \
                     DATE.",
                    part.canonical().to_ascii_uppercase()
                ),
            ));
        }
        let end = match args.get(3) {
            None => false,
            Some(Expr::Literal(v, _)) if v.is_null() => return Ok(None),
            Some(bound) => slice_end(bound)?,
        };
        let part = lit(part.canonical());
        let args = vec![value.clone(), length, part, lit(end)];
        Ok(Some(self.call(Which::TimeSlice, args)))
    }

    /// Each of `args` as a whole number; `001044` for a `BOOLEAN`.
    fn parts(&self, args: &[Expr], function: &str, schema: &DFSchema) -> Result<Vec<Expr>> {
        for value in args {
            if value.type_of(schema)? == DataType::Boolean {
                return Err(refused(function, args, schema)?);
            }
        }
        args.iter()
            .map(|value| self.whole(value, function, schema))
            .collect()
    }

    fn timestamp(
        &self,
        zone: Zone,
        name: &str,
        args: &[Expr],
        schema: &DFSchema,
    ) -> Result<Option<Expr>> {
        let which = Which::TimestampFromParts(zone);
        let count = args.len();
        if count == 2 && zone == Zone::Ntz {
            let (date, time) = (kind(&args[0], schema)?, kind(&args[1], schema)?);
            // A `VARIANT` is read as either, and of a timestamp its date or its time.
            let either = |of| {
                matches!(
                    of,
                    Kind::Timestamp(_) | Kind::Text | Kind::Variant | Kind::Null
                )
            };
            let dated = date == Kind::Date || either(date);
            if !dated || !(time == Kind::Time || either(time)) {
                return Err(refused("TIMESTAMP_NTZ_FROM_DATE_TIME", args, schema)?);
            }
            let date = cast(&args[0], DataType::Date32);
            let time = cast(&args[1], DataType::Time64(TimeUnit::Nanosecond));
            return Ok(Some(self.call(which, vec![date, time])));
        }
        let most = if zone == Zone::Tz { 8 } else { 7 };
        // `TIMESTAMP_FROM_PARTS` with a zone is refused for its types.
        if count == 8 && zone == Zone::Ntz && !name.contains("ntz") {
            return Err(refused("TIMESTAMP_NTZ_FROM_PARTS", args, schema)?);
        }
        let function = name.to_ascii_uppercase();
        if !(6..=most).contains(&count) {
            let expected = if count < 6 { 6 } else { most };
            return Err(arity_error(&function, expected, count));
        }
        let mut parts = self.parts(&args[..count.min(7)], &function, schema)?;
        if let Some(name) = args.get(7) {
            if !crate::argument_types::is_text(&name.type_of(schema)?) {
                return Err(refused(&function, args, schema)?);
            }
            if parts.len() < 7 {
                parts.push(lit(0_i64));
            }
            parts.push(cast(name, DataType::Utf8));
        }
        Ok(Some(self.call(which, parts)))
    }
}

/// The length of `TIME_SLICE`'s slices: a whole number, which each row can
/// have its own; `None` for a written NULL.
fn slice_length(length: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    let constant = match length {
        Expr::Literal(value, _) if value.is_null() => return Ok(None),
        Expr::Literal(value, _) => Some((value.clone(), false)),
        Expr::Negative(inner) => match inner.as_ref() {
            Expr::Literal(value, _) => Some((value.clone(), true)),
            _ => None,
        },
        _ => None,
    };
    let refused = || -> Result<DataFusionError> {
        let ty = type_name(length, schema)?;
        Ok(not_a_length(&ty))
    };
    let Some((value, negative)) = constant else {
        // Its value is checked in each row.
        let ty = length.type_of(schema)?;
        if !is_length(&ty) {
            return Err(refused()?);
        }
        return Ok(Some(length.clone()));
    };
    if !is_length(&value.data_type()) {
        return Err(refused()?);
    }
    let number = value.cast_to(&DataType::Decimal128(38, 0))?;
    let ScalarValue::Decimal128(Some(number), ..) = number else {
        return Ok(None);
    };
    let number = if negative { -number } else { number };
    checked_length(number).map(|n| Some(lit(n)))
}

/// Whether a value of `ty` can be the length of a slice.
fn is_length(ty: &DataType) -> bool {
    ty.is_integer() || matches!(ty, DataType::Decimal128(_, 0) | DataType::Null)
}

fn not_a_length(ty: &str) -> DataFusionError {
    let message = format!("\ninvalid type [{ty}] for parameter 'slice-length'");
    compile_error("001007", "22023", &message)
}

/// `length`, if it is above 0.
fn checked_length(length: i128) -> Result<i64> {
    // Longer slices than any that the calendar has are refused too.
    if let Ok(length @ 1..=2_147_483_647) = i64::try_from(length) {
        return Ok(length);
    }
    let message = format!("\ninvalid value [{length}] for parameter 'slice-length'");
    Err(compile_error("001008", "22023", &message))
}

/// `002150`: a part that is an expression.
fn not_a_name(part: &Expr, function: &str) -> DataFusionError {
    let message = format!(
        "\nDate/time component [{} ]for function {function} needs to be an identifier or a \
         string literal.",
        written(part)
    );
    compile_error("002150", "42601", &message)
}
/// The part of `TIME_SLICE`, a string or a word.
fn slice_part(part: &Expr, schema: &DFSchema) -> Result<Part> {
    let Some(name) = part_name(part, schema) else {
        return Err(not_a_name(part, "TIME_SLICE"));
    };
    match Part::parse(name) {
        Some(part)
            if !matches!(
                part,
                Part::Millisecond | Part::Microsecond | Part::Nanosecond
            ) =>
        {
            Ok(part)
        }
        _ => Err(compile_error(
            "002151",
            "22023",
            &format!(" ['{name}'] is not a valid date/time component for function TIME_SLICE."),
        )),
    }
}

/// Whether the fourth argument of `TIME_SLICE` asks for the end of the slice.
fn slice_end(bound: &Expr) -> Result<bool> {
    let name = match bound {
        Expr::Literal(value, _) => value.try_as_str().flatten(),
        _ => return Err(not_a_name(bound, "TIME_SLICE")),
    };
    match name.map(str::to_ascii_uppercase).as_deref() {
        Some("START") => Ok(false),
        Some("END") => Ok(true),
        _ => Err(compile_error(
            "002153",
            "22023",
            &format!(
                " [{}] is not a valid start/end specification for function TIME_SLICE; expected \
                 START or END.",
                written(bound)
            ),
        )),
    }
}

/// A part that is written as a string or a word. A column that names a table,
/// or is one and no part, is a value.
fn part_name<'a>(part: &'a Expr, schema: &DFSchema) -> Option<&'a str> {
    match part {
        Expr::Literal(value, _) => value.try_as_str().flatten(),
        // A word reaches the engine as a column of that name.
        Expr::Column(column) | Expr::OuterReferenceColumn(_, column)
            if column.relation.is_none()
                && (Part::parse(&column.name).is_some()
                    || !schema.has_column_with_unqualified_name(&column.name)) =>
        {
            Some(column.name.as_str())
        }
        _ => None,
    }
}

/// The part of `LAST_DAY`, a string or a word.
fn last_day_part(part: &Expr, schema: &DFSchema) -> Result<Part> {
    // A column is read as the name of a part.
    let name = match part_name(part, schema) {
        Some(name) => name,
        None => match part {
            Expr::Column(column) | Expr::OuterReferenceColumn(_, column) => column.name.as_str(),
            _ => return Err(not_a_name(part, "LAST_DAY")),
        },
    };
    match Part::parse(name) {
        Some(part @ (Part::Year | Part::Quarter | Part::Month | Part::Week)) => Ok(part),
        _ => Err(compile_error(
            "002151",
            "22023",
            &format!(" ['{name}'] is not a valid date/time component for function LAST_DAY."),
        )),
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let found = FUNCTIONS.iter().find(|f| f.0 == expr.func.name());
        let Some(&(name, which)) = found else {
            return Ok(PlannerResult::Original(expr));
        };
        let planned = self.plan(which, name, &expr.args, schema)?;
        Ok(PlannerResult::Planned(
            // An untyped NULL, which takes the type of what it stands beside.
            planned.unwrap_or_else(|| unread(&expr.args, ScalarValue::Null)),
        ))
    }
}

/// A planned call.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Calendar {
    which: Which,
    time_zone: String,
    week_start: u8,
    signature: Signature,
}

fn out_of_range() -> DataFusionError {
    sf(SfError::not_supported("a date or timestamp out of range"))
}

/// The wall clocks of dates and timestamps, in nanoseconds since 1970.
fn walls(values: &ArrayRef, tz: Tz) -> Result<Vec<Option<i128>>> {
    Ok(match values.data_type() {
        DataType::Date32 => values
            .as_primitive::<Date32Type>()
            .iter()
            .map(|v| v.map(|day| i128::from(day) * DAY))
            .collect(),
        ty => match Stamp::of(ty) {
            Some(Stamp::Tz) => instants::zoned(values)?
                .map(|v| v.map(|(at, minutes)| at_offset(at, minutes)))
                .collect(),
            Some(stamp) => {
                let tz = (stamp == Stamp::Ltz).then_some(tz);
                let wall = |at| local(at, tz.as_ref()).ok_or_else(out_of_range);
                instants::values(values)?
                    .map(|v| v.map(wall).transpose())
                    .collect::<Result<_>>()?
            }
            None => return internal_err!("{ty} is no date or timestamp"),
        },
    })
}

/// The day of a wall clock, and its time of day.
fn split(wall: i128) -> Result<(i64, i64)> {
    let day = i64::try_from(wall.div_euclid(DAY)).map_err(|_| out_of_range())?;
    let time = i64::try_from(wall.rem_euclid(DAY)).map_err(|_| out_of_range())?;
    Ok((day, time))
}

/// The first day of the month that is `months` after January of `year`.
fn first_of(year: i64, months: i64) -> Option<i64> {
    let year = year.checked_add(months.div_euclid(12))?;
    // Far enough for any `DATE`, and no overflow in the calendar.
    (year.abs() < 10_000_000).then(|| days_from_civil(year, months.rem_euclid(12) + 1, 1))
}

/// `day` with `months` added. The last day of a month stays one.
fn add_months(day: i64, months: i64) -> Option<i64> {
    let (year, month, of_month) = civil_from_days(day);
    let month = month - 1;
    let was_last = day + 1 == first_of(year, month + 1)?;
    let to = month.checked_add(months)?;
    let (first, next) = (first_of(year, to)?, first_of(year, to.checked_add(1)?)?);
    Some(if was_last {
        next - 1
    } else {
        first + (of_month - 1).min(next - first - 1)
    })
}

/// `MONTHS_BETWEEN` of two wall clocks, in millionths.
fn months_between(a: i128, b: i128) -> Result<i128> {
    let ((day_a, time_a), (day_b, time_b)) = (split(a)?, split(b)?);
    let ((ya, ma, da), (yb, mb, db)) = (civil_from_days(day_a), civil_from_days(day_b));
    let months = i128::from((ya - yb) * 12 + ma - mb) * 1_000_000;
    let last = |day: i64, y: i64, m: i64| first_of(y, m).is_some_and(|next| day + 1 == next);
    if da == db || (last(day_a, ya, ma) && last(day_b, yb, mb)) {
        return Ok(months);
    }
    let rest = i128::from(da - db) * DAY + i128::from(time_a - time_b);
    let month = 31 * DAY;
    // Half away from zero.
    let millionths = (rest.abs() * 2_000_000 + month) / (2 * month);
    Ok(months + millionths * rest.signum())
}

/// The place in a week from Monday of the day that `name` starts with.
fn weekday(name: &str) -> Result<i64> {
    let start: String = name.trim_start().chars().take(2).collect();
    let found = WEEKDAYS.iter().position(|day| {
        day.get(..2)
            .is_some_and(|two| two.eq_ignore_ascii_case(&start))
    });
    found.and_then(|at| i64::try_from(at).ok()).ok_or_else(|| {
        sf(SfError::new(
            "100059",
            "22007",
            format!("Weekday '{name}' is not recognized"),
        ))
    })
}

fn date32(day: Option<i64>) -> Result<Option<i32>> {
    day.map(|day| i32::try_from(day).map_err(|_| out_of_range()))
        .transpose()
}

fn nanos(value: Option<i128>) -> Result<Option<i64>> {
    value
        .map(|v| i64::try_from(v).map_err(|_| out_of_range()))
        .transpose()
}

impl Calendar {
    fn run(&self, args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
        let tz = zone(&self.time_zone)?;
        let Some(first) = args.first() else {
            return internal_err!("{} without arguments", self.name());
        };
        Ok(match self.which {
            Which::LastDay => {
                let Some(part) = args.get(1) else {
                    return internal_err!("LAST_DAY without a part");
                };
                self.last_days(&walls(first, tz)?, part)?
            }
            Which::AddMonths => added(first, &args[1], tz)?,
            Which::MonthsBetween => {
                let (a, b) = (walls(first, tz)?, walls(&args[1], tz)?);
                let out = a
                    .into_iter()
                    .zip(b)
                    .map(|(a, b)| match (a, b) {
                        (Some(a), Some(b)) => months_between(a, b).map(Some),
                        _ => Ok(None),
                    })
                    .collect::<Result<Decimal128Array>>()?;
                Arc::new(out.with_precision_and_scale(27, 6)?)
            }
            Which::NextDay | Which::PreviousDay => {
                let next = self.which == Which::NextDay;
                next_days(&walls(first, tz)?, &args[1], next)?
            }
            Which::DayName => names(&walls(first, tz)?, false)?,
            Which::MonthName => names(&walls(first, tz)?, true)?,
            Which::DateFromParts => {
                let out = (0..rows)
                    .map(|i| {
                        let Some(p) = row::<3>(args, i) else {
                            return Ok(None);
                        };
                        date32(Some(day_of(p[0], p[1], p[2])?))
                    })
                    .collect::<Result<Date32Array>>()?;
                Arc::new(out)
            }
            Which::TimeFromParts => {
                let out = (0..rows)
                    .map(|i| {
                        let Some(p) = row::<3>(args, i) else {
                            return Ok(None);
                        };
                        let nanos_part = match args.get(3) {
                            Some(a) if a.is_null(i) => return Ok(None),
                            Some(a) => a.as_primitive::<Int64Type>().value(i),
                            None => 0,
                        };
                        let time = time_of(p, nanos_part).rem_euclid(DAY);
                        nanos(Some(time))
                    })
                    .collect::<Result<Time64NanosecondArray>>()?;
                Arc::new(out)
            }
            Which::TimestampFromParts(zone) => timestamps(args, rows, zone, tz)?,
            Which::TimeSlice => {
                let [value, length, part, end] = args else {
                    return internal_err!("TIME_SLICE takes four arguments");
                };
                let Some(part) = Part::parse(part.as_string::<i32>().value(0)) else {
                    return internal_err!("TIME_SLICE without a part");
                };
                let slice = Slice {
                    part,
                    end: end.as_boolean().value(0),
                    week_start: self.week_start,
                };
                slice.of(value, length)?
            }
        })
    }

    /// `LAST_DAY` of each wall clock.
    fn last_days(&self, walls: &[Option<i128>], part: &ArrayRef) -> Result<ArrayRef> {
        let part = Part::parse(part.as_string::<i32>().value(0));
        let days = walls
            .iter()
            .map(|wall| {
                let Some(wall) = *wall else { return Ok(None) };
                let (day, _) = split(wall)?;
                let (year, month, _) = civil_from_days(day);
                let next = match part {
                    Some(Part::Year) => first_of(year, 12),
                    Some(Part::Quarter) => first_of(year, ((month - 1) / 3 + 1) * 3),
                    Some(Part::Week) => Some(cut_day(day, Part::Week, self.week_start) + 7),
                    _ => first_of(year, month),
                };
                date32(next.map(|next| next - 1))
            })
            .collect::<Result<Date32Array>>()?;
        Ok(Arc::new(days))
    }
}

/// `NEXT_DAY` of each wall clock, or `PREVIOUS_DAY`.
fn next_days(walls: &[Option<i128>], names: &ArrayRef, next: bool) -> Result<ArrayRef> {
    let out = walls
        .iter()
        .zip(names.as_string::<i32>())
        .map(|(wall, name)| {
            let (Some(wall), Some(name)) = (*wall, name) else {
                return Ok(None);
            };
            let (day, _) = split(wall)?;
            let wanted = weekday(name)?;
            let today = (day + EPOCH_WEEKDAY).rem_euclid(7);
            // Strictly after, or before.
            let found = if next {
                day + (wanted - today + 6).rem_euclid(7) + 1
            } else {
                day - (today - wanted + 6).rem_euclid(7) - 1
            };
            date32(Some(found))
        })
        .collect::<Result<Date32Array>>()?;
    Ok(Arc::new(out))
}

/// `DAYNAME` of each wall clock, or `MONTHNAME`.
fn names(walls: &[Option<i128>], month: bool) -> Result<ArrayRef> {
    let out = walls
        .iter()
        .map(|wall| {
            let Some(wall) = *wall else { return Ok(None) };
            let (day, _) = split(wall)?;
            let name = if month {
                let at = usize::try_from(civil_from_days(day).1 - 1).unwrap_or(0);
                MONTHS.get(at)
            } else {
                let at = (day + EPOCH_WEEKDAY).rem_euclid(7);
                WEEKDAYS.get(usize::try_from(at).unwrap_or(0))
            };
            Ok(name.copied())
        })
        .collect::<Result<StringArray>>()?;
    Ok(Arc::new(out))
}

/// `ADD_MONTHS` of each value.
fn added(values: &ArrayRef, months: &ArrayRef, tz: Tz) -> Result<ArrayRef> {
    let months = months.as_primitive::<Int64Type>();
    let walls_in = walls(values, tz)?;
    let added = walls_in
        .iter()
        .zip(months)
        .map(|(wall, months)| {
            let (Some(wall), Some(months)) = (wall, months) else {
                return Ok(None);
            };
            let (day, time) = split(*wall)?;
            let day = add_months(day, months).ok_or_else(out_of_range)?;
            Ok(Some(i128::from(day) * DAY + i128::from(time)))
        })
        .collect::<Result<Vec<Option<i128>>>>()?;
    Ok(match values.data_type() {
        DataType::Date32 => Arc::new(
            added
                .into_iter()
                .map(|wall| date32(wall.map(split).transpose()?.map(|(day, _)| day)))
                .collect::<Result<Date32Array>>()?,
        ),
        ty => match Stamp::of(ty) {
            Some(Stamp::Ntz) => instants::column(false, added.into_iter().map(Ok), out_of_range)?,
            Some(Stamp::Ltz) => {
                let at = |wall| from_wall(wall, tz, false).ok_or_else(out_of_range);
                let out = added.into_iter().map(|wall| wall.map(at).transpose());
                instants::column(true, out, out_of_range)?
            }
            Some(Stamp::Tz) => {
                // The offset stays, so the instant moves as the wall clock.
                let out = instants::zoned(values)?.zip(added).map(|(value, wall)| {
                    Ok(value
                        .zip(wall)
                        .map(|((at, minutes), wall)| (at + wall - at_offset(at, minutes), minutes)))
                });
                instants::zoned_column(out, out_of_range)?
            }
            None => return internal_err!("ADD_MONTHS of {ty}"),
        },
    })
}

/// The zone that row `i` of `names` names, each looked up once.
fn named_zone(
    names: &StringArray,
    i: usize,
    zones: &mut HashMap<String, Tz>,
) -> Result<Option<Tz>> {
    if names.is_null(i) {
        return Ok(None);
    }
    let name = names.value(i);
    if let Some(tz) = zones.get(name) {
        return Ok(Some(*tz));
    }
    let tz: Tz = name.parse().map_err(|_| {
        sf(SfError::new(
            "100094",
            "22000",
            format!("Unknown timezone: '{name}'"),
        ))
    })?;
    zones.insert(name.to_string(), tz);
    Ok(Some(tz))
}

/// `TIMESTAMP_…_FROM_PARTS` of each row.
fn timestamps(args: &[ArrayRef], rows: usize, kind: Zone, session: Tz) -> Result<ArrayRef> {
    let mut zones: HashMap<String, Tz> = HashMap::new();
    // The wall clock of a row, and the zone that it is in.
    let mut wall_of = |i: usize| -> Result<Option<(i128, Tz)>> {
        let wall = if args.len() == 2 {
            let (date, time) = (
                args[0].as_primitive::<Date32Type>(),
                args[1].as_primitive::<Time64NanosecondType>(),
            );
            (date.is_valid(i) && time.is_valid(i))
                .then(|| i128::from(date.value(i)) * DAY + i128::from(time.value(i)))
        } else {
            match (row::<6>(args, i), args.get(6)) {
                (None, _) => None,
                (Some(_), Some(n)) if n.is_null(i) => None,
                (Some(p), n) => {
                    let extra = n.map_or(0, |n| n.as_primitive::<Int64Type>().value(i));
                    let day = day_of(p[0], p[1], p[2])?;
                    Some(i128::from(day) * DAY + time_of([p[3], p[4], p[5]], extra))
                }
            }
        };
        let tz = match args.get(7) {
            None => Some(session),
            Some(names) => named_zone(names.as_string::<i32>(), i, &mut zones)?,
        };
        Ok(wall.zip(tz))
    };
    if kind == Zone::Tz {
        let out = (0..rows).map(|i| {
            wall_of(i)?
                .map(|(wall, tz)| {
                    timestamp_tz::zoned_wall(wall, tz, false).ok_or_else(out_of_range)
                })
                .transpose()
        });
        return instants::zoned_column(out, out_of_range);
    }
    let ltz = kind == Zone::Ltz;
    let out = (0..rows).map(|i| {
        wall_of(i)?
            .map(|(wall, tz)| {
                if ltz {
                    from_wall(wall, tz, false).ok_or_else(out_of_range)
                } else {
                    Ok(wall)
                }
            })
            .transpose()
    });
    instants::column(ltz, out, out_of_range)
}

/// What `TIME_SLICE` cuts values into.
#[derive(Debug, Clone, Copy)]
struct Slice {
    part: Part,
    end: bool,
    week_start: u8,
}

impl Slice {
    /// Where the slice of a wall clock starts, or ends.
    fn cut(self, wall: i128, length: i64) -> Result<i128> {
        // `end` moves on by one slice.
        let next = i64::from(self.end);
        if let Some(step) = self.part.step() {
            let step = i128::from(step) * i128::from(length);
            return Ok((wall.div_euclid(step) + i128::from(next)) * step);
        }
        let (day, _) = split(wall)?;
        let day = match self.part {
            Part::Day | Part::Week => {
                let (anchor, days) = match self.part {
                    Part::Week => (cut_day(0, Part::Week, self.week_start), 7),
                    _ => (0, 1),
                };
                let size = length.checked_mul(days).ok_or_else(out_of_range)?;
                let count = (day - anchor).div_euclid(size) + next;
                count.checked_mul(size).and_then(|d| d.checked_add(anchor))
            }
            _ => {
                let months = match self.part {
                    Part::Year => 12,
                    Part::Quarter => 3,
                    _ => 1,
                };
                let size = length.checked_mul(months).ok_or_else(out_of_range)?;
                let (year, month, _) = civil_from_days(day);
                let since = (year - 1970) * 12 + month - 1;
                let count = since.div_euclid(size) + next;
                count.checked_mul(size).and_then(|m| first_of(1970, m))
            }
        };
        Ok(i128::from(day.ok_or_else(out_of_range)?) * DAY)
    }

    fn of(self, values: &ArrayRef, lengths: &ArrayRef) -> Result<ArrayRef> {
        let lengths = arrow::compute::cast(lengths, &DataType::Decimal128(38, 0))?;
        let lengths = lengths.as_primitive::<arrow::datatypes::Decimal128Type>();
        let cut = walls(values, zone("UTC")?)?
            .into_iter()
            .zip(lengths)
            .map(|(wall, length)| {
                // A NULL length gives NULL, whatever the value is.
                let Some(length) = length else {
                    return Ok(None);
                };
                let length = checked_length(length)?;
                wall.map(|wall| self.cut(wall, length)).transpose()
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(match values.data_type() {
            DataType::Date32 => Arc::new(
                cut.into_iter()
                    .map(|wall| date32(wall.map(split).transpose()?.map(|(day, _)| day)))
                    .collect::<Result<Date32Array>>()?,
            ),
            _ => instants::column(false, cut.into_iter().map(Ok), out_of_range)?,
        })
    }
}

/// The first `N` whole numbers of row `i`; `None` if one is NULL.
fn row<const N: usize>(args: &[ArrayRef], i: usize) -> Option<[i64; N]> {
    let mut out = [0; N];
    for (value, arg) in out.iter_mut().zip(args) {
        if arg.is_null(i) {
            return None;
        }
        *value = arg.as_primitive::<Int64Type>().value(i);
    }
    Some(out)
}

/// The day of a year, a month and a day of it, each of which may be past its
/// range. The parts have 32 bits.
fn day_of(year: i64, month: i64, day: i64) -> Result<i64> {
    let first = first_of(year, month - 1).ok_or_else(out_of_range)?;
    Ok(first + day - 1)
}

/// Hours, minutes, seconds and nanoseconds as nanoseconds.
fn time_of([hours, minutes, seconds]: [i64; 3], nanos: i64) -> i128 {
    (i128::from(hours) * 3600 + i128::from(minutes) * 60 + i128::from(seconds)) * SECOND
        + i128::from(nanos)
}

impl ScalarUDFImpl for Calendar {
    fn name(&self) -> &'static str {
        match self.which {
            Which::LastDay => "snowmock_last_day",
            Which::AddMonths => "snowmock_add_months",
            Which::MonthsBetween => "snowmock_months_between",
            Which::NextDay => "snowmock_next_day",
            Which::PreviousDay => "snowmock_previous_day",
            Which::DayName => "snowmock_dayname",
            Which::MonthName => "snowmock_monthname",
            Which::DateFromParts => "snowmock_date_from_parts",
            Which::TimeFromParts => "snowmock_time_from_parts",
            Which::TimestampFromParts(_) => "snowmock_timestamp_from_parts",
            Which::TimeSlice => "snowmock_time_slice",
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        let Some(first) = args.arg_fields.first() else {
            return internal_err!("{} without arguments", self.name());
        };
        let mut entries: BTreeMap<String, String> = BTreeMap::new();
        let mut scaled = || {
            entries.insert(SCALE.to_string(), "9".to_string());
        };
        // The planner saw the type of a `CASE` before its branches had one.
        if self.which == Which::TimeSlice
            && let Some(length) = args.arg_fields.get(1)
            && !is_length(length.data_type())
        {
            let ty = length.data_type();
            let ty = crate::sf_type_of(ty).map_or_else(|_| ty.to_string(), |t| t.to_string());
            return Err(not_a_length(&ty));
        }
        let ty = match self.which {
            Which::LastDay | Which::NextDay | Which::PreviousDay | Which::DateFromParts => {
                DataType::Date32
            }
            Which::MonthsBetween => DataType::Decimal128(27, 6),
            Which::DayName | Which::MonthName => {
                entries.insert(sized::LENGTH.to_string(), "3".to_string());
                DataType::Utf8
            }
            Which::TimeFromParts => {
                scaled();
                DataType::Time64(TimeUnit::Nanosecond)
            }
            Which::AddMonths | Which::TimeSlice => {
                let ty = first.data_type().clone();
                if ty != DataType::Date32 {
                    scaled();
                    if ty == ntz_type() {
                        entries.insert(NTZ_SCALE.to_string(), "9".to_string());
                    }
                }
                ty
            }
            Which::TimestampFromParts(zone) => {
                scaled();
                match zone {
                    Zone::Ntz => {
                        entries.insert(NTZ_SCALE.to_string(), "9".to_string());
                        ntz_type()
                    }
                    Zone::Ltz => ltz_type(),
                    Zone::Tz => timestamp_tz::struct_type(),
                }
            }
        };
        let metadata: FieldMetadata = entries.into();
        let field = Field::new(self.name(), ty, nullable);
        Ok(Arc::new(metadata.add_to_field(field)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let is_scalar = args
            .args
            .iter()
            .all(|v| matches!(v, ColumnarValue::Scalar(_)));
        let rows = if is_scalar { 1 } else { args.number_rows };
        let arrays = args
            .args
            .iter()
            .map(|v| v.to_array(rows))
            .collect::<Result<Vec<_>>>()?;
        let out = self.run(&arrays, rows)?;
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_last_day_of_a_month_stays_one() {
        let day = |y, m, d| days_from_civil(y, m, d);
        assert_eq!(add_months(day(2024, 2, 29), 1), Some(day(2024, 3, 31)));
        assert_eq!(add_months(day(2024, 1, 30), 1), Some(day(2024, 2, 29)));
        assert_eq!(add_months(day(2024, 1, 15), -13), Some(day(2022, 12, 15)));
        assert_eq!(add_months(day(2024, 1, 15), i64::from(i32::MAX)), None);
    }

    #[test]
    fn a_day_is_read_by_its_first_two_letters() {
        assert_eq!(weekday(" saturdayxyz").unwrap(), 5);
        assert_eq!(weekday("MO").unwrap(), 0);
        assert!(weekday("f").is_err());
    }

    fn query(sql: &str) -> std::result::Result<Vec<Vec<snowmock_core::Value>>, String> {
        let engine = crate::Engine::new(snowmock_storage::PartitionStore::in_memory());
        let at = snowmock_core::Timestamp::from_micros(0);
        let result = engine.query(sql, vec![], at);
        result.map(|r| r.rows).map_err(|e| e.to_string())
    }

    /// Recorded on Snowflake 2026-12-28 (#735).
    #[test]
    fn a_slice_length_can_differ_by_row() {
        // 2026-05-17 is day 20590.
        let sql = "select time_slice(date '2026-05-17', n, 'month') \
                   from (values (1), (2), (null)) t(n)";
        let date = |days| vec![snowmock_core::Value::Date(days)];
        let mut expected = vec![date(20_574), date(20_574)];
        expected.push(vec![snowmock_core::Value::Null]);
        assert_eq!(query(sql), Ok(expected));
    }

    /// Recorded on Snowflake 2026-12-28 (#735).
    #[test]
    fn what_is_no_length_or_part_is_refused() {
        let from = "from (values (0, 'month', 1.5)) t(z, p, k)";
        for (call, code) in [
            ("time_slice(date '2026-05-17', z, 'month')", "001008"),
            ("time_slice(date '2026-05-17', k, 'month')", "001007"),
            (
                "time_slice(date '2026-05-17', case when z = 0 then 1 else 1.5 end, 'month')",
                "001007",
            ),
            (
                "time_slice(date '2026-05-17', -99999999999999999999, 'month')",
                "001008",
            ),
            (
                "time_slice(date '2026-05-17', z - 99999999999999999999, 'month')",
                "001008",
            ),
            ("time_slice(date '2026-05-17', 2, p)", "002150"),
            ("time_slice(date '2026-05-17', 2, 'month', p)", "002150"),
            ("last_day(date '2026-05-17', p)", "002151"),
            ("last_day(date '2026-05-17', upper(p))", "002150"),
        ] {
            let error = query(&format!("select {call} {from}")).unwrap_err();
            assert!(error.contains(code), "{call}: {error}");
        }
    }
}
