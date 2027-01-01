//! Casts between `TIMESTAMP_LTZ` and types without a zone, which go through the
//! session's `TIMEZONE`. Recorded on Snowflake (#294):
//!
//! - From `TIMESTAMP_LTZ`, a `DATE`, `TIME` (`TO_DATE` and `TO_TIME` too) or `TIMESTAMP_NTZ` is the wall
//!   clock in the session zone, and a `VARCHAR` is that wall clock with three
//!   fraction digits and the offset (`2024-05-18 08:30:00.123 +0900`; `Z` for a
//!   zero offset).
//! - To `TIMESTAMP_LTZ`, a `DATE`, a `TIMESTAMP_NTZ` and a string without an
//!   offset are a wall clock in the session zone. A string with an offset is
//!   the instant it names.
//! - A wall clock the zone repeats is the earlier instant. One it skips takes
//!   the offset before the change, except that a string west of UTC takes the
//!   one after it (not at the very start of the skipped time).
//!
//! The engine's timestamps are UTC instants, and its casts read a zoneless
//! value as UTC. [`rewrite`] replaces each cast between the two kinds, written
//! or implied by a comparison or a `UNION`, with an engine function that knows
//! the zone. `INSERT` converts to the column's type with [`convert`]; a
//! `VALUES` list passes its cells as text, so a `TIMESTAMP_LTZ` cell is written
//! there as the column reads it.
//!
//! The casts between timestamps and other types that no zone changes are taken from the
//! engine too ([`stamp_cast`]): of a constant or, beside a cast that a zone changes, of
//! text at once, and all others when it has optimized the plan.

mod far_year;

use crate::typing::TypeOf as _;
use std::sync::Arc;

use async_trait::async_trait;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray, Date32Array, StringArray, Time64NanosecondArray};
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit};
use datafusion::catalog::Session;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::context::QueryPlanner;
use datafusion::logical_expr::expr::{Case, Cast, ScalarFunction, TryCast};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{
    ColumnarValue, Expr, GroupingSet, LogicalPlan, Operator, Projection, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Subquery, Union, Values, Volatility,
    binary_expr, lit,
};
use datafusion::optimizer::analyzer::type_coercion::TypeCoercion;
use datafusion::optimizer::{AnalyzerRule, ApplyOrder, OptimizerConfig, OptimizerRule};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_planner::{DefaultPhysicalPlanner, PhysicalPlanner};
use snowmock_core::{SfError, SfResult};

use crate::as_text;
use crate::cast::not_recognized;
use crate::date_trunc::{civil_from_days, instant, local};
use crate::detect;
use crate::instants::{self, Stamp, at_offset, is_ltz, is_ntz, is_ntz_or_ltz, ltz_type, ntz_type};
use crate::lazy;
use crate::mixed_bytes;
use crate::number_text;
use crate::plan_widths;
use crate::session_formats::OWN_TEXT;
use crate::stamp_cast;
use crate::timestamp_scale;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::widths::{self, Width};
use crate::{outer_refs, random};

const DAY: i128 = 86_400_000_000_000;
const SECOND: i128 = 1_000_000_000;

/// The functions to register in every engine session.
pub(crate) fn functions(time_zone: &str) -> Vec<ScalarUDF> {
    let branches = [ntz_type(), ltz_type()].map(Op::Branch);
    [Op::ToLtz, Op::TryToLtz]
        .into_iter()
        .chain(branches)
        .map(|op| udf(op, time_zone))
        .collect()
}

/// The planner's `snowmock_to_ltz`, or `snowmock_try_to_ltz`, which
/// [`rewrite`] knows by name.
pub(crate) fn to_ltz(try_: bool, time_zone: &str) -> ScalarUDF {
    udf(if try_ { Op::TryToLtz } else { Op::ToLtz }, time_zone)
}

/// The tz database name as the engine reads it.
pub(crate) fn zone(name: &str) -> Result<Tz> {
    name.parse()
        .or_else(|e| internal_err!("time zone {name}: {e}"))
}

fn zoned(ty: &DataType) -> bool {
    is_ltz(ty)
}

pub(crate) fn is_text(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    )
}

/// Whether a cast from `from` to `to` depends on the session zone.
fn needs_zone(from: &DataType, to: &DataType) -> bool {
    if is_timestamp_tz(from) {
        // The engine has no casts from one, though its zone isn't the session's.
        is_text(to) || matches!(to, DataType::Date32 | DataType::Time64(_)) || is_ntz_or_ltz(to)
    } else if zoned(from) {
        is_text(to) || matches!(to, DataType::Date32 | DataType::Time64(_)) || is_ntz(to)
    } else {
        zoned(to) && (is_text(from) || *from == DataType::Date32 || is_ntz(from))
    }
}

pub(crate) fn overflow() -> DataFusionError {
    DataFusionError::External(Box::new(detect::far_timestamp(None)))
}

/// A timestamp that needs more than 64 bits `place`, where there are no more.
pub(crate) fn wide(place: &str) -> DataFusionError {
    DataFusionError::External(Box::new(detect::wide_timestamp(place)))
}

/// `array` as `to`, reading and writing wall clocks in `tz`. `safe` makes a
/// value that doesn't convert NULL, as `TRY_CAST` does. Casts that don't
/// depend on the zone are the engine's.
pub(crate) fn convert(array: &ArrayRef, to: &DataType, tz: Tz, safe: bool) -> Result<ArrayRef> {
    if is_timestamp_tz(to) {
        timestamp_tz::from_array(array, tz, safe)
    } else {
        convert_plain(array, to, tz, safe)
    }
}

/// [`convert`] to a type that the engine has.
fn convert_plain(array: &ArrayRef, to: &DataType, tz: Tz, safe: bool) -> Result<ArrayRef> {
    let options = CastOptions {
        safe,
        ..CastOptions::default()
    };
    if is_text(array.data_type()) && is_ntz_or_ltz(to) {
        return if zoned(to) {
            instants_of(array, tz, safe)
        } else {
            stamp_cast::cast(array, to, safe)
        };
    }
    let readable;
    let array = if is_text(array.data_type()) && detect::reads(to) {
        readable = detect::readable(array, to, safe)?;
        &readable
    } else {
        array
    };
    let numbers = number_text::stored(array, to, safe)?;
    if let Some(numbers) = numbers.as_ref().filter(|n| n.data_type() == to) {
        return Ok(Arc::clone(numbers));
    }
    let array = numbers.as_ref().unwrap_or(array);
    let from = array.data_type();
    if !needs_zone(from, to) {
        if stamp_cast::is_one(from, to) {
            return stamp_cast::cast(array, to, safe);
        }
        // The engine casts a `FLOAT` to `BOOLEAN`, but not a `NUMBER`.
        if *to == DataType::Boolean && matches!(from, DataType::Decimal128(..)) {
            let float = cast_with_options(array, &DataType::Float64, &options)?;
            return Ok(cast_with_options(&float, to, &options)?);
        }
        if is_text(to) {
            return Ok(cast_with_options(&as_text::to_text(array)?, to, &options)?);
        }
        return Ok(cast_with_options(array, to, &options)?);
    }
    if is_timestamp_tz(from) {
        return from_tz(array, to, &options);
    }
    let times = stamp_cast::nanos(array, safe)?;
    if zoned(to) {
        let out = times.into_iter().map(|wall| {
            let at = wall.and_then(|wall| from_wall(wall, tz, false));
            match at.filter(|at| instants::fits(*at)) {
                None if wall.is_some() && !safe => Err(overflow()),
                at => Ok(at),
            }
        });
        return instants::column(true, out, overflow);
    }
    // The wall clock of each instant, and how far it is ahead of UTC.
    let walls = times.into_iter().map(|at| {
        at.map(|at| {
            local(at, Some(&tz))
                .map(|wall| (wall, wall - at))
                .ok_or_else(overflow)
        })
        .transpose()
    });
    from_clocks(walls, to, &options)
}

/// Wall clocks, each with how far it is ahead of UTC, as `to`: a date, a time, a
/// timestamp without a zone or text.
fn from_clocks(
    clocks: impl Iterator<Item = Result<Option<(i128, i128)>>>,
    to: &DataType,
    options: &CastOptions,
) -> Result<ArrayRef> {
    Ok(match to {
        DataType::Date32 => Arc::new(
            clocks
                .map(|w| {
                    w?.map(|(wall, _)| i32::try_from(wall.div_euclid(DAY)).map_err(|_| overflow()))
                        .transpose()
                })
                .collect::<Result<Date32Array>>()?,
        ),
        DataType::Time64(unit) => {
            let time = clocks
                .map(|w| {
                    w?.map(|(wall, _)| i64::try_from(wall.rem_euclid(DAY)).map_err(|_| overflow()))
                        .transpose()
                })
                .collect::<Result<Time64NanosecondArray>>()?;
            cast_with_options(&time, &DataType::Time64(*unit), options)?
        }
        to if is_ntz_or_ltz(to) => {
            let walls = clocks.map(|w| match w?.map(|(wall, _)| wall) {
                Some(wall) if options.safe && !instants::fits(wall) => Ok(None),
                wall => Ok(wall),
            });
            cast_with_options(&instants::column(false, walls, overflow)?, to, options)?
        }
        _ => {
            let text = clocks
                .map(|w| Ok(w?.map(|(wall, offset)| format_ltz(wall, offset))))
                .collect::<Result<StringArray>>()?;
            cast_with_options(&text, to, options)?
        }
    })
}

/// A `TIMESTAMP_TZ` column as `to`: its wall clock, but the instant for a
/// `TIMESTAMP_LTZ` (recorded, #221).
fn from_tz(array: &ArrayRef, to: &DataType, options: &CastOptions) -> Result<ArrayRef> {
    let rows = instants::zoned(array)?;
    if zoned(to) {
        let out = rows.map(|row| Ok(row.map(|(at, _)| at)));
        let out = instants::column(true, out, overflow)?;
        return Ok(cast_with_options(&out, to, options)?);
    }
    let walls = rows.map(|row| {
        Ok(row.map(|(at, minutes)| {
            let wall = at_offset(at, minutes);
            (wall, wall - at)
        }))
    });
    // A wall clock that a `TIMESTAMP_NTZ` can't hold is an error under `TRY_CAST`
    // too: the value is a timestamp on Snowflake.
    let options = CastOptions {
        safe: false,
        ..options.clone()
    };
    from_clocks(walls, to, &options)
}

/// The instants that the strings in `array` stand for; one that names no offset is a
/// wall clock in `tz`.
fn instants_of(array: &ArrayRef, tz: Tz, safe: bool) -> Result<ArrayRef> {
    let texts = cast_with_options(array, &DataType::Utf8, &CastOptions::default())?;
    let read = |text: &str| {
        let Some((wall, offset)) = detect::timestamp(text) else {
            return Err(not_recognized("100035", "Timestamp", text));
        };
        let at = match offset {
            Some(minutes) => Some(wall - i128::from(minutes) * 60 * SECOND),
            None => from_wall(wall, tz, true),
        };
        at.filter(|at| instants::fits(*at))
            .ok_or_else(|| detect::far_timestamp(Some(text)))
    };
    let out = texts.as_string::<i32>().iter().map(|text| {
        match text.map(read) {
            Some(Err(_)) if safe => Ok(None),
            at => at.transpose(),
        }
        .map_err(|e| DataFusionError::External(Box::new(e)))
    });
    instants::column(true, out, overflow)
}

/// The instant of a wall clock in `tz`; `None` where the zone has none.
pub(crate) fn from_wall(wall: i128, tz: Tz, string: bool) -> Option<i128> {
    let at = |ns: i128| local(ns, Some(&tz)).map(|w| w - ns);
    let mut out = instant(wall, Some(&tz))?;
    // A string in a skipped time, west of UTC and past its first second.
    if string && at(out)? + out != wall {
        let before = at(wall - DAY)?;
        let second = wall - wall.rem_euclid(SECOND);
        if before < 0 && at(second - before - SECOND)? != before {
            out = wall - at(wall + DAY)?;
        }
    }
    Some(out)
}

/// The offset from UTC of the time zone `name` at an instant, in nanoseconds.
pub(crate) fn offset_at(nanos: i128, name: &str) -> SfResult<i128> {
    let tz = zone(name).map_err(|e| SfError::internal(e.to_string()))?;
    local(nanos, Some(&tz))
        .map(|wall| wall - nanos)
        .ok_or_else(|| SfError::internal(format!("no wall clock in {name} for {nanos}")))
}

/// A `TIMESTAMP_LTZ` as text, in the default output format.
pub(crate) fn format_ltz(wall: i128, offset: i128) -> String {
    let minutes = offset.abs() / (60 * SECOND);
    let offset = match offset.signum() {
        0 => "Z".to_string(),
        sign => format!(
            "{}{:02}{:02}",
            if sign < 0 { '-' } else { '+' },
            minutes / 60,
            minutes % 60
        ),
    };
    format!("{} {offset}", as_text::timestamp(wall))
}

/// The date, and the time with nine fraction digits, of a wall clock.
fn date_and_time(wall: i128) -> Result<(String, String)> {
    let days = i64::try_from(wall.div_euclid(DAY)).map_err(|_| overflow())?;
    let (year, month, day) = civil_from_days(days);
    let date = format!("{year:04}-{month:02}-{day:02}");
    let nanos = wall.rem_euclid(DAY);
    let time = format!(
        "{:02}:{:02}:{:02}.{:09}",
        nanos / (3_600 * SECOND),
        nanos / (60 * SECOND) % 60,
        nanos / SECOND % 60,
        nanos % SECOND
    );
    Ok((date, time))
}

/// The instant `at` as text a column of type `to` reads.
fn cell_text(at: i128, to: &DataType, tz: Tz) -> Result<String> {
    let wall = local(at, Some(&tz)).ok_or_else(overflow)?;
    let (date, time) = date_and_time(wall)?;
    Ok(match to {
        DataType::Date32 => format!("{OWN_TEXT}{date}"),
        DataType::Time64(_) => format!("{OWN_TEXT}{time}"),
        to if is_ntz(to) => format!("{OWN_TEXT}{date} {time}"),
        // The instant itself, so a repeated hour keeps its pass.
        to if zoned(to) => {
            let (date, time) = date_and_time(at)?;
            format!("{OWN_TEXT}{date}T{time}Z")
        }
        _ => format_ltz(wall, wall - at),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Op {
    /// Text made readable to the engine as this type, NULL where it isn't one
    /// if the flag is set, see [`detect::readable`].
    Readable(DataType, bool),
    /// `snowmock_to_ltz(x)`, a written cast to `TIMESTAMP_LTZ`.
    ToLtz,
    /// The same for `TRY_CAST`.
    TryToLtz,
    /// A `TIMESTAMP_LTZ` cell of an `INSERT ... VALUES`, as text for a column
    /// of this type.
    Cell(DataType),
    /// A cast [`rewrite`] replaced: the target, and whether it was a
    /// `TRY_CAST`.
    Cast(DataType, bool),
    /// The same for one in which no zone has a part ([`stamp_cast`]), which
    /// [`read_texts`] replaced.
    Plain(DataType, bool),
    /// What is text while the SQL is read, beside a timestamp of this type ([`hold_texts`]).
    Beside(DataType),
    /// The first branch of a `UNION` of this type, which is another one, see
    /// [`crate::set_types`].
    Branch(DataType),
}

/// The names of [`Op::Plain`].
pub(crate) const STAMP_CAST: &str = "snowmock_stamp_cast";
pub(crate) const TRY_STAMP_CAST: &str = "snowmock_try_stamp_cast";
/// Those of [`Op::Branch`].
const NTZ_BRANCH: &str = "snowmock_ntz_branch";
pub(crate) const LTZ_BRANCH: &str = "snowmock_ltz_branch";

#[derive(Debug, PartialEq, Eq, Hash)]
struct Ltz {
    op: Op,
    time_zone: String,
    signature: Signature,
}

fn udf(op: Op, time_zone: &str) -> ScalarUDF {
    ScalarUDF::from(Ltz {
        op,
        time_zone: time_zone.to_string(),
        signature: Signature::any(1, Volatility::Immutable),
    })
}

/// `func` over a value of type `from`, with NULL where it would fail, if it is
/// one of the casts here that has such a form. `TRY_CAST` reads a number
/// differently.
pub(crate) fn tried(func: &ScalarUDF, from: &DataType) -> Option<ScalarUDF> {
    let ltz = func.inner().downcast_ref::<Ltz>()?;
    let op = match &ltz.op {
        Op::ToLtz if from.is_string() => Op::TryToLtz,
        Op::Readable(to, false) => Op::Readable(to.clone(), true),
        Op::Cast(to, false) => Op::Cast(to.clone(), true),
        Op::Plain(to, false) => Op::Plain(to.clone(), true),
        _ => return None,
    };
    Some(udf(op, &ltz.time_zone))
}

/// The text of `expr` where it is a zoned text read for a `TRY_CAST`, which
/// never fails.
pub(crate) fn tried_text(expr: &Expr) -> Option<&Expr> {
    let Expr::ScalarFunction(call) = expr else {
        return None;
    };
    let ltz = call.func.inner().downcast_ref::<Ltz>()?;
    match (&ltz.op, call.args.as_slice()) {
        (Op::Readable(_, true), [text]) => Some(text),
        _ => None,
    }
}

/// The type and `TRY_CAST` flag of the cast that `func` is, if it is one of the
/// casts here.
pub(crate) fn cast_of(func: &ScalarUDF) -> Option<(DataType, bool)> {
    let ltz = func.inner().downcast_ref::<Ltz>()?;
    match &ltz.op {
        Op::ToLtz => Some((ltz_type(), false)),
        Op::TryToLtz => Some((ltz_type(), true)),
        Op::Cast(to, try_) | Op::Plain(to, try_) => Some((to.clone(), *try_)),
        Op::Cell(to) if is_text(to) => Some((to.clone(), false)),
        Op::Cell(_) | Op::Readable(..) | Op::Beside(_) | Op::Branch(_) => None,
    }
}

impl ScalarUDFImpl for Ltz {
    fn name(&self) -> &str {
        match self.op {
            Op::ToLtz => "snowmock_to_ltz",
            Op::TryToLtz => "snowmock_try_to_ltz",
            Op::Readable(..) => "snowmock_zulu",
            Op::Cell(_) => "snowmock_ltz_cell",
            Op::Cast(_, false) => "snowmock_ltz_cast",
            Op::Cast(_, true) => "snowmock_try_ltz_cast",
            Op::Plain(_, false) => STAMP_CAST,
            Op::Plain(_, true) => TRY_STAMP_CAST,
            Op::Beside(_) => "snowmock_beside",
            Op::Branch(ref to) if zoned(to) => LTZ_BRANCH,
            Op::Branch(_) => NTZ_BRANCH,
        }
    }

    /// A held text has the name of the value itself, as a cast does: the columns above it
    /// and `GROUPING` find it by that once [`settle_texts`] has taken the mark away.
    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        if let (Op::Beside(_), [value]) = (&self.op, args) {
            return Ok(value.schema_name().to_string());
        }
        let args: Vec<_> = args.iter().map(|a| a.schema_name().to_string()).collect();
        Ok(format!("{}({})", self.name(), args.join(",")))
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{} takes one argument", self.name());
        };
        if let Op::Readable(_, try_) = self.op {
            let field = input.as_ref().clone().with_name(self.name());
            return Ok(Arc::new(field.with_nullable(try_ || input.is_nullable())));
        }
        let (ty, try_) = match &self.op {
            Op::Readable(..) => return internal_err!("handled above"),
            Op::ToLtz => (ltz_type(), false),
            Op::TryToLtz => (ltz_type(), true),
            Op::Cell(_) => (DataType::Utf8, false),
            Op::Cast(to, try_) | Op::Plain(to, try_) => (to.clone(), *try_),
            Op::Beside(to) | Op::Branch(to) => (to.clone(), false),
        };
        let field = Field::new(self.name(), ty, try_ || input.is_nullable());
        if let Op::Branch(to) = &self.op
            && Stamp::of(input.data_type()).is_none()
        {
            let width = Some(without_digits(to));
            return Ok(Arc::new(widths::field_with(&field, width)));
        }
        // As through the engine's cast, the field's metadata stays.
        Ok(Arc::new(field.with_metadata(input.metadata().clone())))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name());
        };
        let is_scalar = matches!(value, ColumnarValue::Scalar(_));
        let array = value.to_array(if is_scalar { 1 } else { args.number_rows })?;
        let tz = zone(&self.time_zone)?;
        let out = match &self.op {
            Op::Readable(to, try_) => detect::readable(&array, to, *try_)?,
            Op::Cell(to) => cells(&array, to, tz)?,
            Op::Cast(to, try_) => convert(&array, to, tz, *try_)?,
            Op::Beside(to) | Op::Branch(to) => convert(&array, to, tz, false)?,
            Op::Plain(to, try_) => stamp_cast::cast(&array, to, *try_)?,
            op => {
                let try_ = *op == Op::TryToLtz;
                // A source the zone has no say in (a number, say) is cast as
                // the engine casts it to a timestamp.
                if needs_zone(array.data_type(), &ltz_type()) {
                    convert(&array, &ltz_type(), tz, try_)?
                } else {
                    let options = CastOptions {
                        safe: try_,
                        ..CastOptions::default()
                    };
                    // As the engine's planner reads it: a `CAST` of a
                    // 64-bit integer counts seconds, not nanoseconds. So does
                    // a whole `DECIMAL`, which the engine reads as the epoch.
                    let counts_seconds = matches!(
                        array.data_type(),
                        DataType::Int64 | DataType::Decimal128(_, 0)
                    );
                    let source = if !try_ && counts_seconds {
                        let integers = cast_with_options(&array, &DataType::Int64, &options)?;
                        let seconds = DataType::Timestamp(TimeUnit::Second, None);
                        cast_with_options(&integers, &seconds, &options)?
                    } else {
                        Arc::clone(&array)
                    };
                    stamp_cast::cast(&source, &ltz_type(), try_)?
                }
            }
        };
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

/// Each instant of `array` as text a column of type `to` reads.
fn cells(array: &ArrayRef, to: &DataType, tz: Tz) -> Result<ArrayRef> {
    if is_timestamp_tz(to) {
        return tz_texts(array, tz);
    }
    let text = |at: Option<i128>, tz| at.map(|at| cell_text(at, to, tz)).transpose();
    if is_timestamp_tz(array.data_type()) {
        // Its wall clock, which is that of the same instant in UTC.
        let utc = zone("UTC")?;
        let texts = instants::zoned(array)?
            .map(|v| text(v.map(|(at, minutes)| at_offset(at, minutes)), utc))
            .collect::<Result<StringArray>>()?;
        return Ok(Arc::new(texts));
    }
    let texts = stamp_cast::nanos(array, false)?
        .into_iter()
        .map(|at| text(at, tz))
        .collect::<Result<StringArray>>()?;
    Ok(Arc::new(texts))
}

/// Each date or timestamp of `array` as the text of the `TIMESTAMP_TZ` that a cast
/// makes of it in the zone `tz`.
pub(crate) fn tz_texts(array: &ArrayRef, tz: Tz) -> Result<ArrayRef> {
    tz_cells(&timestamp_tz::from_array(array, tz, false)?)
}

/// Each timestamp of `array` as the text of the instant that a cast to `TIMESTAMP_LTZ`
/// in the zone `tz` makes of it, which such a column reads as that instant.
pub(crate) fn ltz_texts(array: &ArrayRef, tz: Tz) -> Result<ArrayRef> {
    let held = convert(array, &ltz_type(), tz, false)?;
    Ok(Arc::new(
        instants::values(&held)?
            .map(|at| {
                let Some(at) = at else {
                    return Ok(None);
                };
                let (date, time) = date_and_time(at)?;
                Ok(Some(format!("{OWN_TEXT}{date} {time} +00:00")))
            })
            .collect::<Result<StringArray>>()?,
    ))
}

/// Each value of a `TIMESTAMP_TZ` column as text that such a column reads.
fn tz_cells(array: &ArrayRef) -> Result<ArrayRef> {
    Ok(Arc::new(
        instants::zoned(array)?
            .map(|value| {
                let Some((at, offset)) = value else {
                    return Ok(None);
                };
                let (date, time) = date_and_time(at_offset(at, offset))?;
                let sign = if offset < 0 { '-' } else { '+' };
                let (hours, minutes) = (offset.abs() / 60, offset.abs() % 60);
                Ok(Some(format!(
                    "{OWN_TEXT}{date} {time} {sign}{hours:02}:{minutes:02}"
                )))
            })
            .collect::<Result<StringArray>>()?,
    ))
}

/// Whether any column or expression of `plan` is a timestamp, and whether one has a
/// zone.
fn mentions(plan: &LogicalPlan) -> Result<(bool, bool)> {
    let mut found = (false, false);
    let mut look = |ty: &DataType| {
        found.1 |= zoned(ty) || is_timestamp_tz(ty);
        found.0 |= Stamp::of(ty).is_some();
        found.1
    };
    plan.apply_with_subqueries(|node| {
        let mut stop = node.schema().fields().iter().any(|f| look(f.data_type()));
        let schema = input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                stop |= e.type_of(&schema).is_ok_and(|t| look(&t));
                Ok(TreeNodeRecursion::Continue)
            })
        })?;
        Ok(if stop {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// The value, the type and the zone of `expr`, if it is a conversion here that
/// reads the session zone, also one cut to a number of fraction digits.
pub(crate) fn zone_cast(expr: &Expr) -> Option<(&Expr, DataType, &str)> {
    let Expr::ScalarFunction(call) = expr else {
        return None;
    };
    if let (true, [value, ..]) = (timestamp_scale::is(&call.func), call.args.as_slice()) {
        return zone_cast(value);
    }
    let ltz = call.func.inner().downcast_ref::<Ltz>()?;
    let to = match &ltz.op {
        Op::Cast(to, _) => to.clone(),
        Op::ToLtz | Op::TryToLtz => ltz_type(),
        _ => return None,
    };
    match call.args.as_slice() {
        [value] => Some((value, to, ltz.time_zone.as_str())),
        _ => None,
    }
}

/// The column whose instant `expr` is: a conversion of nothing but a column to a
/// `TIMESTAMP_LTZ`, as a comparison of a `TIMESTAMP_TZ` has it
/// ([`crate::tz_compare`]).
pub(crate) fn instant_of(expr: &Expr) -> Option<&Column> {
    let value = match expr {
        Expr::Cast(cast) if *cast.field.data_type() == ltz_type() => cast.expr.as_ref(),
        Expr::ScalarFunction(f) => match (&f.func.inner().downcast_ref::<Ltz>()?.op, &f.args[..]) {
            (Op::Cast(to, _), [value]) if *to == ltz_type() => value,
            _ => return None,
        },
        _ => return None,
    };
    match value {
        Expr::Column(column) => Some(column),
        _ => None,
    }
}

/// `value` cast between a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` and a type for which no zone
/// has a part, such as the engine's own timestamps.
pub(crate) fn plain(value: Expr, to: DataType) -> Expr {
    udf(Op::Plain(to, false), "UTC").call(vec![value])
}

/// `expr` with [`Op::Plain`] in place of the engine's casts from and to timestamps, which
/// it has none of.
pub(crate) fn with_own_casts(expr: Expr, schema: &DFSchema) -> Result<Expr> {
    let own = |value: &mut Expr, to: &DataType, try_: bool| -> Result<Option<Expr>> {
        Ok(stamp_cast::is_one(&value.type_of(schema)?, to)
            .then(|| udf(Op::Plain(to.clone(), try_), "UTC").call(vec![std::mem::take(value)])))
    };
    expr.transform_up(|mut e| {
        let call = match &mut e {
            Expr::Cast(c) => own(&mut c.expr, c.field.data_type(), false)?,
            Expr::TryCast(c) => own(&mut c.expr, c.field.data_type(), true)?,
            _ => None,
        };
        Ok(call.map_or_else(|| Transformed::no(e), Transformed::yes))
    })
    .map(|t| t.data)
}

/// `filter` with the engine's casts again in place of [`Op::Plain`]: the engine's
/// pruner reads no function.
pub(crate) fn with_engine_casts(filter: Expr) -> Result<Expr> {
    filter
        .transform_up(|e| {
            let Expr::ScalarFunction(f) = &e else {
                return Ok(Transformed::no(e));
            };
            let ltz = f.func.inner().downcast_ref::<Ltz>();
            let (Some(Op::Plain(to, try_)), [value]) = (ltz.map(|l| &l.op), &f.args[..]) else {
                return Ok(Transformed::no(e));
            };
            let (value, to) = (Box::new(value.clone()), to.clone());
            Ok(Transformed::yes(if *try_ {
                Expr::TryCast(TryCast::new(value, to))
            } else {
                Expr::Cast(Cast::new(value, to))
            }))
        })
        .map(|t| t.data)
}

/// The columns `node`'s expressions read.
pub(crate) fn input_schema(node: &LogicalPlan) -> Result<DFSchema> {
    let mut schema = DFSchema::empty();
    if let LogicalPlan::TableScan(scan) = node {
        schema =
            DFSchema::try_from_qualified_schema(scan.table_name.clone(), &scan.source.schema())?;
    }
    for input in node.inputs() {
        schema.merge(input.schema());
    }
    Ok(schema)
}

/// `plan` with its casts between `TIMESTAMP_LTZ` and zoneless types made in
/// the time zone of `session`, the implied ones included. `columns` are the
/// types an `INSERT` writes a `VALUES` list's cells to; a query has none.
pub(crate) fn rewrite(
    plan: LogicalPlan,
    session: &as_text::Rule,
    columns: &[DataType],
) -> Result<LogicalPlan> {
    let time_zone = session.time_zone();
    let plan = far_year::mark(plan, session)?;
    let (any, zoned) = mentions(&plan)?;
    let zoned = zoned || columns.iter().any(is_timestamp_tz);
    if !any && !zoned {
        return Ok(plan);
    }
    let Some(marked) = keys_as_positions(plan.clone())? else {
        return Ok(plan);
    };
    // One walk from the leaves up, so that each node sees the types the ones
    // below it have taken.
    let promoted = outer_refs::transform_up(marked, promote)?;
    // Without a zone all other casts are left to the engine.
    if !zoned {
        if !promoted.transformed {
            return Ok(plan);
        }
        let promoted = promoted
            .data
            .transform_up_with_subqueries(positions_as_keys)?;
        return plan_widths::widest(promoted.data);
    }
    // The engine adds its implied casts while it optimizes; add them now.
    let cast = plan_widths::branches_cast(promoted.data)?;
    let coerced = TypeCoercion::new().analyze(cast, &ConfigOptions::default())?;
    let rewritten = coerced.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let node = match node {
            LogicalPlan::Values(values) => cells_to_text(values, &schema, time_zone, columns)?,
            node => Transformed::no(node),
        };
        node.transform_data(|node| {
            map_named(node, |e| {
                e.transform_up(|e| rewrite_expr(e, &schema, time_zone))
            })
        })?
        .map_data(LogicalPlan::recompute_schema)
    })?;
    // A plan with no cast to replace stays as the engine would coerce it later.
    if !rewritten.transformed && !promoted.transformed {
        return Ok(plan);
    }
    // Here the text read from a `TIMESTAMP_LTZ` must be readable before the
    // engine folds it into a literal. What the session has a format for is
    // read in that.
    let read = session
        .read_texts(rewritten.data)?
        .transform_up_with_subqueries(|node| read_texts(node, time_zone, Which::Texts))?;
    let read = read.data.transform_up_with_subqueries(positions_as_keys)?;
    // Coercion rebuilds a `UNION`'s columns, so give them their widths again.
    plan_widths::widest(read.data)
}

/// An aggregate's keys, those of a `ROLLUP`, `CUBE` or `GROUPING SETS` as they
/// are written, so that rewriting casts leaves each one in its place.
fn group_keys(group_expr: &[Expr]) -> Vec<&Expr> {
    group_expr
        .iter()
        .flat_map(|e| match e {
            Expr::GroupingSet(GroupingSet::Rollup(keys) | GroupingSet::Cube(keys)) => {
                keys.iter().collect()
            }
            Expr::GroupingSet(GroupingSet::GroupingSets(sets)) => sets.iter().flatten().collect(),
            key => vec![key],
        })
        .collect()
}

/// `f` over each argument of `GROUPING` in an aggregate, beside its keys.
fn map_grouping_arguments(
    node: LogicalPlan,
    mut f: impl FnMut(&mut Expr, &[&Expr]) -> Result<()>,
) -> Result<Transformed<LogicalPlan>> {
    let LogicalPlan::Aggregate(aggregate) = &node else {
        return Ok(Transformed::no(node));
    };
    let group_expr = aggregate.group_expr.clone();
    let keys = group_keys(&group_expr);
    map_named(node, |e| {
        e.transform_down(|mut e| {
            let mut changed = false;
            if let Expr::AggregateFunction(a) = &mut e
                && a.func.name() == "grouping"
            {
                for arg in &mut a.params.args {
                    f(arg, &keys)?;
                    changed = true;
                }
            }
            Ok(Transformed::new_transformed(e, changed))
        })
    })
}

/// `GROUPING` finds its argument among the group's keys by equality, which
/// rewriting casts breaks, and coercion can make two keys look alike (`1` and
/// `'1'`). So while the plan is as written, each argument becomes the position
/// of the key it equals. `None` if one equals no key: the engine rejects that.
pub(crate) fn keys_as_positions(plan: LogicalPlan) -> Result<Option<LogicalPlan>> {
    let mut unmatched = false;
    let marked = plan.transform_up_with_subqueries(|node| {
        map_grouping_arguments(node, |arg, keys| {
            match keys.iter().position(|key| *key == arg) {
                Some(position) => *arg = lit(position as u64),
                None => unmatched = true,
            }
            Ok(())
        })
    })?;
    Ok((!unmatched).then_some(marked.data))
}

/// Puts each `GROUPING` argument's key, as rewritten, back in place of its
/// position ([`keys_as_positions`]).
pub(crate) fn positions_as_keys(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    map_grouping_arguments(node, |arg, keys| {
        let Expr::Literal(ScalarValue::UInt64(Some(position)), _) = arg else {
            return internal_err!("GROUPING argument {arg} is not a key's position");
        };
        let Some(key) = usize::try_from(*position).ok().and_then(|p| keys.get(p)) else {
            return internal_err!("no key at {position}");
        };
        *arg = (*key).clone();
        Ok(())
    })
}

/// Plans a statement with the text it reads as a date or timestamp made
/// readable to the engine ([`detect::readable`]). The engine has optimized the plan by now,
/// implied casts and all, so it simplifies and decorrelates a statement as it
/// would without this: an earlier function call would hide the columns from it.
/// Constants have none, and [`ReadConstants`] has read them before.
#[derive(Debug)]
pub(crate) struct ReadZulu {
    time_zone: String,
}

impl ReadZulu {
    pub(crate) fn new(time_zone: &str) -> Self {
        Self {
            time_zone: time_zone.to_string(),
        }
    }
}

#[async_trait]
impl QueryPlanner for ReadZulu {
    async fn create_physical_plan(
        &self,
        plan: &LogicalPlan,
        session: &dyn Session,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let read = plan.clone().transform_up_with_subqueries(|node| {
            crate::arith_chains::node_as_nested(node)?
                .transform_data(crate::long::balance)?
                .transform_data(|node| read_texts(node, &self.time_zone, Which::All))
        })?;
        let counted = random::count_apart(read.data)?;
        let bound = lazy::bind(counted, session.execution_props())?;
        let bound = bound
            .transform_up_with_subqueries(crate::long::hold_lists)?
            .data;
        DefaultPhysicalPlanner::default()
            .create_physical_plan(&bound, session)
            .await
    }
}

/// Makes the text that constants are read from as a date, time or timestamp
/// readable to the engine, before each time it computes them: it can put a
/// constant in place of a column of a CTE. It would read some texts
/// otherwise than Snowflake, and a `TRY_CAST` of those it can't read is NULL.
#[derive(Debug)]
pub(crate) struct ReadConstants {
    time_zone: String,
}

impl ReadConstants {
    pub(crate) fn new(time_zone: &str) -> Self {
        Self {
            time_zone: time_zone.to_string(),
        }
    }
}

impl OptimizerRule for ReadConstants {
    fn name(&self) -> &'static str {
        "snowmock_read_constants"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::BottomUp)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        read_texts(plan, &self.time_zone, Which::Constants)
    }
}

/// The casts that [`read_texts`] replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    /// [`rewrite`]: those of text. The engine has yet to optimize the plan, and the
    /// rules that move a subquery's conditions know the other casts.
    Texts,
    /// [`ReadConstants`]: those of a constant.
    Constants,
    /// [`ReadZulu`].
    All,
}

/// `which` of the casts in one node, as [`Op::Readable`] or [`Op::Plain`].
fn read_texts(
    node: LogicalPlan,
    time_zone: &str,
    which: Which,
) -> Result<Transformed<LogicalPlan>> {
    let constants = which == Which::Constants;
    let schema = input_schema(&node)?;
    let wrap = |arg: &mut Expr, to: &DataType, try_: bool| -> Result<bool> {
        let read = matches!(arg, Expr::ScalarFunction(f) if f.func.name() == "snowmock_zulu");
        if read
            || !detect::reads(to)
            || (constants && (arg.any_column_refs() || arg.contains_outer()))
            || !is_text(&arg.type_of(&schema)?)
        {
            return Ok(false);
        }
        let value = std::mem::take(arg);
        *arg = Expr::ScalarFunction(ScalarFunction::new_udf(
            Arc::new(udf(Op::Readable(to.clone(), try_), time_zone)),
            vec![value],
        ));
        Ok(true)
    };
    // The engine's casts from and to timestamps, whole.
    let plain = |arg: &mut Expr, to: &DataType, try_: bool| -> Result<Option<Expr>> {
        if !detect::reads(to) || (constants && (arg.any_column_refs() || arg.contains_outer())) {
            return Ok(None);
        }
        let from = arg.type_of(&schema)?;
        if !stamp_cast::is_one(&from, to) || (which == Which::Texts && !is_text(&from)) {
            return Ok(None);
        }
        Ok(Some(Expr::ScalarFunction(ScalarFunction::new_udf(
            Arc::new(udf(Op::Plain(to.clone(), try_), time_zone)),
            vec![std::mem::take(arg)],
        ))))
    };
    map_named(node, |e| {
        e.transform_up(|mut e| {
            let own = match &mut e {
                Expr::Cast(c) => plain(&mut c.expr, c.field.data_type(), false)?,
                Expr::TryCast(c) => plain(&mut c.expr, c.field.data_type(), true)?,
                Expr::ScalarFunction(f) if f.args.len() == 1 => match f.func.name() {
                    "to_date" => plain(&mut f.args[0], &DataType::Date32, false)?,
                    "to_time" => {
                        let time = DataType::Time64(TimeUnit::Nanosecond);
                        plain(&mut f.args[0], &time, false)?
                    }
                    // Of a number it counts seconds, unlike a cast.
                    "to_timestamp" if is_text(&f.args[0].type_of(&schema)?) => {
                        plain(&mut f.args[0], &ntz_type(), false)?
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(own) = own {
                return Ok(Transformed::yes(own));
            }
            let changed = match &mut e {
                Expr::Cast(c) => wrap(&mut c.expr, c.field.data_type(), false)?,
                Expr::TryCast(c) => wrap(&mut c.expr, c.field.data_type(), true)?,
                Expr::ScalarFunction(f) if f.args.len() == 1 => {
                    let to = match f.func.name() {
                        "to_date" => DataType::Date32,
                        "to_time" => DataType::Time64(TimeUnit::Nanosecond),
                        _ => return Ok(Transformed::no(e)),
                    };
                    wrap(&mut f.args[0], &to, false)?
                }
                _ => false,
            };
            Ok(Transformed::new_transformed(e, changed))
        })
    })
}

/// `f` over each of `node`'s expressions, which keep their names, those inside
/// a `ROLLUP`, `CUBE` or `GROUPING SETS` too: the nodes above refer to them.
pub(crate) fn map_named(
    node: LogicalPlan,
    mut f: impl FnMut(Expr) -> Result<Transformed<Expr>>,
) -> Result<Transformed<LogicalPlan>> {
    let names = NamePreserver::new(&node);
    let mut rewrite_named = |expr: Expr| {
        let name = names.save(&expr);
        Ok(f(expr)?.update_data(|e| name.restore(e)))
    };
    node.map_expressions(|expr| match expr {
        Expr::GroupingSet(_) => expr.map_children(&mut rewrite_named),
        expr => rewrite_named(expr),
    })
}

/// `node`, over inputs already promoted, with each value that meets a timestamp cast to
/// the timestamp's type, if that is the higher one ([`is_below`]). Beside a
/// `TIMESTAMP_LTZ` the engine would settle on the zoneless type, and it doesn't know how
/// a `TIMESTAMP_NTZ` is held (ADR 0016).
fn promote(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    if let LogicalPlan::Union(union) = node {
        return promote_union(union);
    }
    let schema = input_schema(&node)?;
    let mut node = map_named(node, |e| e.transform_up(|e| promote_expr(e, &schema)))?;
    // A join's keys are pairs of expressions, compared with each other.
    if let LogicalPlan::Join(join) = &mut node.data {
        for (left, right) in &mut join.on {
            node.transformed |= to_highest(&mut [left, right], &schema)?;
        }
    }
    node.map_data(LogicalPlan::recompute_schema)
}

/// Whether a value of type `ty` beside a timestamp of type `to` is read as one: a string
/// or a `DATE`, and beside a `TIMESTAMP_LTZ` a `TIMESTAMP_NTZ` too. A string is cast
/// before the engine can fold it as UTC.
fn is_below(ty: &DataType, to: &DataType) -> bool {
    is_text(ty) || *ty == DataType::Date32 || (zoned(to) && Stamp::of(ty) == Some(Stamp::Ntz))
}

/// Whether a value of type `ty` becomes `beside`, a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ`, beside a value
/// of that type.
pub(crate) fn becomes(ty: &DataType, beside: &DataType) -> bool {
    matches!(Stamp::of(beside), Some(Stamp::Ntz | Stamp::Ltz)) && is_below(ty, beside)
}

/// The function that makes the first branch of a `UNION` the timestamp that a branch of
/// `types` is, if it has another type now: `None` for `own`, that of the first.
pub(crate) fn branch_function<'a>(
    own: &DataType,
    types: impl IntoIterator<Item = &'a DataType>,
) -> Option<&'static str> {
    let to = highest(types)?;
    is_below(own, &to).then_some(if zoned(&to) { LTZ_BRANCH } else { NTZ_BRANCH })
}

/// The type that values of `types` are compared as if one of them is a `TIMESTAMP_LTZ`
/// or a `TIMESTAMP_NTZ`.
fn highest<'a>(types: impl IntoIterator<Item = &'a DataType>) -> Option<DataType> {
    let mut found = None;
    for ty in types {
        match Stamp::of(ty) {
            Some(Stamp::Ltz) => return Some(ltz_type()),
            Some(Stamp::Ntz) => found = Some(ntz_type()),
            _ => {}
        }
    }
    found
}

/// Casts each one of `values` that is below the [`highest`] of them to that.
pub(crate) fn to_highest(values: &mut [&mut Expr], schema: &DFSchema) -> Result<bool> {
    let types = values
        .iter()
        .map(|v| v.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    let Some(to) = highest(&types) else {
        return Ok(false);
    };
    let mut changed = false;
    for (value, ty) in values.iter_mut().zip(&types) {
        if is_below(ty, &to) {
            cast_to(value, to.clone());
            changed = true;
        }
    }
    Ok(changed)
}

/// [`to_highest`] for the arguments of a function that gives one of them back. The
/// engine doesn't find the type of a timestamp and an untyped `NULL` there.
pub(crate) fn to_one_type(
    values: &mut [&mut Expr],
    schema: &DFSchema,
    time_zone: &str,
) -> Result<bool> {
    let mut changed = meet(values, schema, time_zone)?;
    let types = values
        .iter()
        .map(|v| v.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    if let Some(to) = highest(&types) {
        for (value, ty) in values.iter_mut().zip(&types) {
            if ty.is_null() {
                cast_to(value, to.clone());
                changed = true;
            }
        }
    }
    Ok(changed)
}

/// `text`, which is to be a value of the type `to` if it is still text once the types are
/// settled, see [`hold_texts`].
pub(crate) fn hold(text: Expr, to: DataType, time_zone: &str) -> Expr {
    udf(Op::Beside(to), time_zone).call(vec![text])
}

/// [`to_highest`] before the types are settled: with [`hold_texts`].
pub(crate) fn meet(values: &mut [&mut Expr], schema: &DFSchema, time_zone: &str) -> Result<bool> {
    let held = hold_texts(values, schema, time_zone)?;
    Ok(to_highest(values, schema)? || held)
}

/// Gives each text among `values`, compared while the SQL is read, the type of the
/// [`highest`] of them, but for a literal without a cast: a column of a `UNION` that is
/// text by now can still become a number ([`crate::set_numbers`]), which doesn't compare
/// with a timestamp. [`settle_texts`] casts what stayed text.
pub(crate) fn hold_texts(
    values: &mut [&mut Expr],
    schema: &DFSchema,
    time_zone: &str,
) -> Result<bool> {
    let types = values
        .iter()
        .map(|v| v.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    let Some(to) = highest(&types) else {
        return Ok(false);
    };
    let mut changed = false;
    for (value, ty) in values.iter_mut().zip(&types) {
        if is_text(ty) && !matches!(value, Expr::Literal(..)) {
            **value = hold(std::mem::take(*value), to.clone(), time_zone);
            changed = true;
        }
    }
    Ok(changed)
}

/// The type of the timestamp that a text or the branch of a `UNION` is held for, see
/// [`settle_texts`].
pub(crate) fn held(f: &ScalarFunction) -> Option<&DataType> {
    match &f.func.inner().downcast_ref::<Ltz>()?.op {
        Op::Beside(to) | Op::Branch(to) => Some(to),
        _ => None,
    }
}

fn is_branch(f: &ScalarFunction) -> bool {
    [NTZ_BRANCH, LTZ_BRANCH].contains(&f.func.name())
}

/// The width of a `DATE` or a string as the timestamp type `to` in a `UNION`. Neither has a
/// scale, so the other branches' stands.
fn without_digits(to: &DataType) -> Width {
    if zoned(to) {
        Width::Ltz(0)
    } else {
        Width::Ntz(0)
    }
}

/// `plan`, in which each column has its type now, with a cast of each text that
/// [`hold_texts`] held, and of the first branch of a `UNION` ([`crate::set_types`]). A
/// column that is a number by now is refused beside a timestamp (recorded 2026-12-27).
pub(crate) fn settle_texts(plan: LogicalPlan) -> Result<LogicalPlan> {
    let tag = Arc::new(widths::tag_function());
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        map_named(node, |e| {
            e.transform_up(|e| {
                let Expr::ScalarFunction(f) = &e else {
                    return Ok(Transformed::no(e));
                };
                let (Some(to), [value]) = (held(f), &f.args[..]) else {
                    return Ok(Transformed::no(e));
                };
                let mut value = value.clone();
                let ty = value.type_of(&schema)?;
                if is_below(&ty, to) || is_branch(f) && ty.is_null() {
                    cast_to(&mut value, to.clone());
                    if is_branch(f) && Stamp::of(&ty).is_none() {
                        value = widths::tag(&tag, value, Some(without_digits(to)));
                    }
                } else if !is_branch(f) {
                    let to = lit(ScalarValue::try_from(to)?);
                    return Err(mixed_bytes::unlike(&to, &value, &schema)?);
                }
                Ok(Transformed::yes(value))
            })
        })
    })
    .map(|t| t.data)
}

/// `plan` with the type of each `UNION`'s columns the [`highest`] one where a branch has
/// a timestamp, for the rewrites before [`rewrite`] that ask for it. The engine takes that
/// of the first branch if it finds none for all.
///
/// The branches stay as they are: what is text here can still become a number
/// ([`crate::set_numbers`]), which has no common type with a timestamp.
pub(crate) fn typed_unions(plan: LogicalPlan) -> Result<LogicalPlan> {
    let mut any = false;
    plan.apply_with_subqueries(|node| {
        any |= matches!(node, LogicalPlan::Union(union) if union_types(union).is_some());
        Ok(if any {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    if !any {
        return Ok(plan);
    }
    let typed = outer_refs::transform_up(plan, |node| match node {
        LogicalPlan::Union(union) => Ok(match union_types(&union) {
            Some(schema) => Transformed::yes(LogicalPlan::Union(Union {
                inputs: union.inputs,
                schema: Arc::new(schema),
            })),
            None => Transformed::no(LogicalPlan::Union(union)),
        }),
        node => Transformed::no(node).map_data(LogicalPlan::recompute_schema),
    })?;
    Ok(typed.data)
}

/// The schema of `union` as [`typed_unions`] has it, if it has another one.
fn union_types(union: &Union) -> Option<DFSchema> {
    let mut changed = false;
    let fields = union.schema.iter().enumerate().map(|(i, (qualifier, f))| {
        let types = union.inputs.iter().map(|p| p.schema().field(i).data_type());
        let mut field = Arc::clone(f);
        if let Some(to) = highest(types).filter(|to| is_below(f.data_type(), to)) {
            field = Arc::new(f.as_ref().clone().with_data_type(to));
            changed = true;
        }
        (qualifier.cloned(), field)
    });
    let fields = fields.collect();
    let schema = DFSchema::new_with_metadata(fields, union.schema.metadata().clone()).ok()?;
    changed.then_some(schema)
}

fn cast_to(expr: &mut Expr, to: DataType) {
    *expr = Expr::Cast(Cast::new(Box::new(std::mem::take(expr)), to));
}

/// [`to_highest`] for the value of an `IN`, `ANY` or `ALL` and the column its subquery
/// gives, or for each value of a row and its column.
fn subquery_to_highest(
    value: &mut Expr,
    subquery: &mut Subquery,
    schema: &DFSchema,
) -> Result<bool> {
    let plan = Arc::clone(&subquery.subquery);
    let of = plan.schema().as_ref();
    let mut values = match value {
        Expr::ScalarFunction(row) if row.func.name() == "struct" => row.args.iter_mut().collect(),
        value => vec![value],
    };
    if values.len() != of.fields().len() {
        return Ok(false);
    }
    let (mut in_values, mut in_columns) = (false, false);
    let mut columns = Vec::with_capacity(values.len());
    for (value, (qualifier, field)) in values.iter_mut().zip(of.iter()) {
        let mut column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
        let ty = value.type_of(schema)?;
        if let Some(to) = highest([&ty, field.data_type()]) {
            if is_below(field.data_type(), &to) {
                cast_to(&mut column, to);
                column = column.alias_qualified(qualifier.cloned(), field.name());
                in_columns = true;
            } else if is_below(&ty, &to) {
                cast_to(value, to);
                in_values = true;
            }
        }
        columns.push(column);
    }
    if in_columns {
        let projection = Projection::try_new(columns, Arc::clone(&plan))?;
        subquery.subquery = Arc::new(LogicalPlan::Projection(projection));
    }
    Ok(in_values || in_columns)
}

/// Casts what `expr` compares, or picks its result from.
fn promote_expr(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let changed = match &mut expr {
        Expr::BinaryExpr(b) if b.op.supports_propagation() => {
            to_highest(&mut [b.left.as_mut(), b.right.as_mut()], schema)?
        }
        Expr::Between(b) => to_highest(
            &mut [b.expr.as_mut(), b.low.as_mut(), b.high.as_mut()],
            schema,
        )?,
        Expr::InList(list) => {
            let mut values: Vec<&mut Expr> = std::iter::once(list.expr.as_mut())
                .chain(&mut list.list)
                .collect();
            to_highest(&mut values, schema)?
        }
        Expr::InSubquery(s) => subquery_to_highest(&mut s.expr, &mut s.subquery, schema)?,
        Expr::SetComparison(s) => subquery_to_highest(&mut s.expr, &mut s.subquery, schema)?,
        Expr::Case(case) => {
            let mut compared: Vec<&mut Expr> = Vec::new();
            let mut results: Vec<&mut Expr> = Vec::new();
            if let Some(operand) = &mut case.expr {
                compared.push(operand);
            }
            let operand = !compared.is_empty();
            for (when, then) in &mut case.when_then_expr {
                if operand {
                    compared.push(when);
                }
                results.push(then);
            }
            results.extend(case.else_expr.as_deref_mut());
            let compared = to_highest(&mut compared, schema)?;
            to_highest(&mut results, schema)? || compared
        }
        Expr::ScalarFunction(f) if f.func.name() == "nullif" => return nullif(expr, schema),
        Expr::ScalarFunction(f) => match f.func.name() {
            "coalesce" | "nvl" | "ifnull" | "greatest" | "least" => {
                to_highest(&mut f.args.iter_mut().collect::<Vec<_>>(), schema)?
            }
            "nvl2" => to_highest(&mut f.args.iter_mut().skip(1).collect::<Vec<_>>(), schema)?,
            _ => false,
        },
        _ => false,
    };
    Ok(if changed {
        Transformed::yes(expr)
    } else {
        Transformed::no(expr)
    })
}

/// `NULLIF` compares the two as instants and has its first argument's type.
pub(crate) fn nullif(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let Expr::ScalarFunction(f) = &mut expr else {
        return Ok(Transformed::no(expr));
    };
    let [first, second] = f.args.as_mut_slice() else {
        return Ok(Transformed::no(expr));
    };
    let (a, b) = (first.type_of(schema)?, second.type_of(schema)?);
    let Some(to) = highest([&a, &b]) else {
        return Ok(Transformed::no(expr));
    };
    if is_below(&b, &to) {
        cast_to(second, to);
        Ok(Transformed::yes(expr))
    } else if is_below(&a, &to) {
        // The first as written when the two differ.
        let value = std::mem::take(first);
        let mut compared = value.clone();
        cast_to(&mut compared, to);
        let same = binary_expr(compared, Operator::Eq, std::mem::take(second));
        Ok(Transformed::yes(Expr::Case(Case::new(
            None,
            vec![(Box::new(same), Box::new(lit(ScalarValue::try_from(&a)?)))],
            Some(Box::new(value)),
        ))))
    } else {
        Ok(Transformed::no(expr))
    }
}

/// A `UNION` with a timestamp column in any branch has the [`highest`] of them (the
/// engine would settle on a zoneless type).
fn promote_union(union: Union) -> Result<Transformed<LogicalPlan>> {
    let targets: Vec<Option<DataType>> = (0..union.schema.fields().len())
        .map(|i| {
            highest(
                union
                    .inputs
                    .iter()
                    .map(|input| input.schema().field(i).data_type()),
            )
        })
        .collect();
    let lacks = |input: &LogicalPlan| {
        let fields = input.schema().fields().iter().zip(&targets);
        let mut below = fields.filter_map(|(f, to)| Some(is_below(f.data_type(), to.as_ref()?)));
        below.any(|below| below)
    };
    // A branch may have become a timestamp since the `UNION` was typed.
    let fields = union.schema.fields().iter().zip(&targets);
    let stale = fields
        .filter_map(|(f, to)| Some((f, to.as_ref()?)))
        .any(|(f, to)| is_below(f.data_type(), to));
    if !stale && !union.inputs.iter().any(|input| lacks(input)) {
        return Ok(Transformed::no(LogicalPlan::Union(union)));
    }
    let tag = Arc::new(widths::tag_function());
    let inputs = union
        .inputs
        .iter()
        .map(|input| {
            if !lacks(input) {
                return Ok(Arc::clone(input));
            }
            let exprs = input
                .schema()
                .iter()
                .zip(&targets)
                .map(|((qualifier, f), to)| {
                    let column = Expr::Column(Column::new(qualifier.cloned(), f.name()));
                    let Some(to) = to.as_ref().filter(|to| is_below(f.data_type(), to)) else {
                        return column;
                    };
                    let mut cast = Expr::Cast(Cast::new(Box::new(column), to.clone()));
                    if *f.data_type() == DataType::Date32 || is_text(f.data_type()) {
                        cast = widths::tag(&tag, cast, Some(without_digits(to)));
                    }
                    cast.alias_qualified(qualifier.cloned(), f.name())
                })
                .collect();
            Projection::try_new(exprs, Arc::clone(input))
                .map(|p| Arc::new(LogicalPlan::Projection(p)))
        })
        .collect::<Result<Vec<_>>>()?;
    Union::try_new_with_loose_types(inputs).map(|u| Transformed::yes(LogicalPlan::Union(u)))
}

/// An `INSERT ... VALUES` casts each cell to text; a `TIMESTAMP_LTZ` one is
/// written as its column reads it instead, and so is a `TIMESTAMP_TZ` one for a
/// `DATE` or `TIME` column. The other timestamps don't take a `TIMESTAMP_TZ`: this
/// fails, and the list with its own types then says so with `002023`. For a
/// `TIMESTAMP_TZ` column each date and timestamp is made one first, as its cast
/// does: as text it would lose digits, and an hour that the clock skips is
/// another instant when it is read from text.
fn cells_to_text(
    mut values: Values,
    schema: &DFSchema,
    time_zone: &str,
    columns: &[DataType],
) -> Result<Transformed<LogicalPlan>> {
    let mut changed = false;
    for row in &mut values.values {
        for (mut cell, to) in row.iter_mut().zip(columns) {
            // A cell that a rewrite before this one changed keeps its name.
            while let Expr::Alias(alias) = cell {
                cell = alias.expr.as_mut();
            }
            let Expr::Cast(cast) = cell else { continue };
            if !is_text(cast.field.data_type()) {
                continue;
            }
            let from = cast.expr.type_of(schema)?;
            let is_tz = is_timestamp_tz(&from);
            if is_tz && is_ntz_or_ltz(to) {
                return Err(DataFusionError::External(Box::new(SfError::not_supported(
                    "a TIMESTAMP_TZ in a column of another timestamp type",
                ))));
            }
            let dated = is_tz || zoned(&from) || from == DataType::Date32;
            let dated = dated || is_ntz_or_ltz(&from);
            if zoned(&from)
                || (is_tz && matches!(to, DataType::Date32 | DataType::Time64(_)))
                || (dated && is_timestamp_tz(to))
            {
                let value = std::mem::take(cast.expr.as_mut())
                    .transform_up(|e| rewrite_expr(e, schema, time_zone))?
                    .data;
                // Inside the engine's cast, which gives the list's text type.
                *cast.expr = Expr::ScalarFunction(ScalarFunction::new_udf(
                    Arc::new(udf(Op::Cell(to.clone()), time_zone)),
                    vec![value],
                ));
                changed = true;
            }
        }
    }
    let values = LogicalPlan::Values(values);
    Ok(if changed {
        Transformed::yes(values)
    } else {
        Transformed::no(values)
    })
}

fn rewrite_expr(expr: Expr, schema: &DFSchema, time_zone: &str) -> Result<Transformed<Expr>> {
    let call = |to: DataType, try_: bool, arg: Expr| {
        Expr::ScalarFunction(ScalarFunction::new_udf(
            Arc::new(udf(Op::Cast(to, try_), time_zone)),
            vec![arg],
        ))
    };
    let applies =
        |from: &Expr, to: &DataType| -> Result<bool> { Ok(needs_zone(&from.type_of(schema)?, to)) };
    Ok(match expr {
        Expr::Cast(cast) if applies(&cast.expr, cast.field.data_type())? => {
            Transformed::yes(call(cast.field.data_type().clone(), false, *cast.expr))
        }
        Expr::TryCast(cast) if applies(&cast.expr, cast.field.data_type())? => {
            Transformed::yes(call(cast.field.data_type().clone(), true, *cast.expr))
        }
        // `::VARCHAR` is a function of its own (`crate::sized`), which would
        // write the instant as the engine does.
        Expr::ScalarFunction(mut f)
            if f.func.name() == "snowmock_cast_varchar"
                && f.args
                    .first()
                    .map(|a| a.type_of(schema))
                    .transpose()?
                    .is_some_and(|t| zoned(&t) || is_timestamp_tz(&t)) =>
        {
            let value = f.args.remove(0);
            f.args.insert(0, call(DataType::Utf8, false, value));
            Transformed::yes(Expr::ScalarFunction(f))
        }
        // The engine's `TO_DATE` and `TO_TIME` take the instant's UTC date and
        // time; give them the wall clock.
        Expr::ScalarFunction(mut f)
            if matches!(f.func.name(), "to_date" | "to_time")
                && f.args.len() == 1
                && f.args[0]
                    .type_of(schema)
                    .map(|t| zoned(&t) || is_timestamp_tz(&t))? =>
        {
            let value = f.args.remove(0);
            let wall = ntz_type();
            f.args.push(call(wall, false, value));
            Transformed::yes(Expr::ScalarFunction(f))
        }
        other => Transformed::no(other),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_wall_clock_of_a_timestamp_tz_may_be_past_the_last_instant() {
        let utc: Tz = zone("+00:00").unwrap();
        // Midnight in UTC, and 14:00 there.
        let last = i128::from(instants::LAST_DAY) * DAY;
        let one = std::iter::once(Ok(Some((last, 840))));
        let array = instants::zoned_column(one, overflow).unwrap();
        let wall = last + 14 * 3_600 * SECOND;
        let cast = |to: &DataType| convert(&array, to, utc, false);
        assert_eq!(
            cast(&DataType::Date32).unwrap().as_ref(),
            &Date32Array::from(vec![i32::try_from(wall / DAY).unwrap()])
        );
        assert_eq!(
            cast(&DataType::Time64(TimeUnit::Nanosecond))
                .unwrap()
                .as_ref(),
            &Time64NanosecondArray::from(vec![i64::try_from(wall % DAY).unwrap()])
        );
        for safe in [false, true] {
            let error = convert(&array, &ntz_type(), utc, safe).unwrap_err();
            assert!(error.to_string().contains("246,000 years"), "{error}");
        }
    }

    /// The engine implies no cast to a timestamp: it wouldn't know how one is held (ADR
    /// 0016). An untyped NULL is one of any type to it.
    #[tokio::test]
    async fn the_engine_adds_no_cast_to_a_timestamp() {
        let casts = |plan: &LogicalPlan| {
            let mut found = Vec::new();
            plan.apply_with_subqueries(|node| {
                let schema = input_schema(node)?;
                node.apply_expressions(|e| {
                    e.apply(|e| {
                        if let Expr::Cast(c) = e
                            && Stamp::of(c.field.data_type()).is_some()
                            && !c.expr.type_of(&schema)?.is_null()
                        {
                            found.push(e.to_string());
                        }
                        Ok(TreeNodeRecursion::Continue)
                    })
                })
            })
            .unwrap();
            found.sort();
            found
        };
        let t = "(select '2024-01-01'::timestamp n, '2024-01-01'::date d, '2024-01-01' s, 1 i) t";
        for sql in [
            "select n = s, s < n, d <= n, n <=> s, n between s and d from {t}",
            "select n in (s, d), s in (n, d), nullif(n, s), nullif(d, n) from {t}",
            "select coalesce(n, d), nvl(d, n), nvl2(i, n, d), greatest(n, d, s) from {t}",
            "select case when i = 1 then d else n end, case n when d then 1 end from {t}",
            "select 1 from {t} where n in (select s from {t}) or d = any (select n from {t})",
            "select n from {t} union all select d from {t} union select s from {t}",
            "select 1 from {t} join (select '2024-01-01' x) u on t.n = u.x where t.n > '2023-01-01'",
        ] {
            let sql = sql.replace("{t}", t);
            let ctx = crate::tests::empty_context();
            let frame = crate::plan(&ctx, &sql, &crate::tests::utc(), &[]).await;
            let plan = frame.unwrap().logical_plan().clone();
            let coerced = TypeCoercion::new().analyze(plan.clone(), &ConfigOptions::default());
            assert_eq!(casts(&coerced.unwrap()), casts(&plan), "{sql}");
        }
    }

    /// The engine looks for the common type of two compared values as soon as it has read
    /// the comparison, before any rewrite of the plan. So they have it by then.
    #[tokio::test]
    async fn compared_values_have_one_type_as_soon_as_they_are_read() {
        let from = "(select '2024-01-01'::timestamp n, '2024-01-01'::date d, '2024-01-01' s, \
                    snowmock_to_ltz('2024-01-01') l, 1 i)";
        let ctx = crate::tests::empty_context();
        for compared in [
            "n = d",
            "d < n",
            "n = s",
            "s >= l",
            "l = n",
            "d <> l",
            "n <=> d",
            "l <=> s",
            "nullif(n, l) is null",
            "nullif(l, d) is null",
        ] {
            let sql = format!("select {compared} from {from}");
            let plan = ctx.state().create_logical_plan(&sql).await.unwrap();
            plan.apply_with_subqueries(|node| {
                let schema = input_schema(node)?;
                node.apply_expressions(|e| {
                    e.apply(|e| {
                        let types = match e {
                            Expr::BinaryExpr(b) => [&b.left, &b.right].map(|e| e.type_of(&schema)),
                            Expr::ScalarFunction(f) if f.func.name() == "nullif" => {
                                [0, 1].map(|i| f.args[i].type_of(&schema))
                            }
                            _ => return Ok(TreeNodeRecursion::Continue),
                        };
                        let [a, b] = types.map(Result::unwrap);
                        assert_eq!(a, b, "{compared}: {e}");
                        Ok(TreeNodeRecursion::Continue)
                    })
                })
            })
            .unwrap();
        }
        for (one, ty) in [
            ("coalesce(n, l, d)", ltz_type()),
            ("coalesce(d, n, null)", ntz_type()),
            ("greatest(d, l)", ltz_type()),
            ("nvl2(i, d, n)", ntz_type()),
        ] {
            let sql = format!("select {one} x from {from}");
            let plan = ctx.state().create_logical_plan(&sql).await.unwrap();
            assert_eq!(plan.schema().field(0).data_type(), &ty, "{one}");
        }
    }

    #[test]
    fn a_string_names_its_offset_or_is_a_wall_clock() {
        let kolkata: Tz = zone("Asia/Kolkata").unwrap();
        let hour = 3_600 * SECOND;
        for (text, at) in [
            ("1970-01-01 10:00:00Z", 10 * hour),
            ("1970-01-01T10:00:00+01:00", 9 * hour),
            ("1970-01-01 10:00:00 +0000", 10 * hour),
            ("1970-01-01 05:30:00", 0),
            ("1970-01-01", -11 * hour / 2),
            // Its wall clock is past the last instant, but its instant isn't.
            ("2262-04-12", 106_752 * DAY - 11 * hour / 2),
        ] {
            let array: ArrayRef = Arc::new(StringArray::from(vec![text]));
            let out = convert(&array, &ltz_type(), kolkata, false).unwrap();
            assert_eq!(instants::value(&out, 0).unwrap(), Some(at), "{text}");
        }
    }

    #[test]
    fn text_has_milliseconds_and_the_offset() {
        let hour = 3_600 * SECOND;
        assert_eq!(format_ltz(-1, 0), "1969-12-31 23:59:59.999 Z");
        assert_eq!(
            format_ltz(0, -7 * hour / 2),
            "1970-01-01 00:00:00.000 -0330"
        );
        assert_eq!(
            format_ltz(0, 11 * hour / 2),
            "1970-01-01 00:00:00.000 +0530"
        );
    }

    #[test]
    fn a_values_cell_is_written_as_its_column_reads_it() {
        let tz = zone("Asia/Tokyo").unwrap();
        for (to, want) in [
            (DataType::Date32, "1970-01-01"),
            (DataType::Utf8, "1970-01-01 09:00:00.000 +0900"),
            (ntz_type(), "1970-01-01 09:00:00.000000001"),
            (ltz_type(), "1970-01-01T00:00:00.000000001Z"),
        ] {
            let text = cell_text(1, &to, tz).unwrap();
            // Text that a column reads again is marked as snowmock's own.
            assert_eq!(text.starts_with(OWN_TEXT), !to.is_string());
            assert_eq!(text.trim_start_matches(OWN_TEXT), want);
        }
    }
}
