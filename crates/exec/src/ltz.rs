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

use crate::typing::TypeOf as _;
use std::sync::Arc;

use async_trait::async_trait;

use arrow::array::timezone::Tz;
use arrow::array::{
    Array, ArrayRef, AsArray, Date32Array, StringArray, Time64NanosecondArray,
    TimestampNanosecondArray,
};
use arrow::compute::kernels::cast_utils::string_to_datetime;
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DataType, Field, FieldRef, Int16Type, TimeUnit, TimestampNanosecondType};
use datafusion::catalog::Session;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::context::QueryPlanner;
use datafusion::logical_expr::expr::{Case, Cast, ScalarFunction};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, GroupingSet, LogicalPlan, Operator, Projection,
    ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Subquery, Union,
    Values, Volatility, binary_expr, lit,
};
use datafusion::optimizer::analyzer::type_coercion::TypeCoercion;
use datafusion::optimizer::{AnalyzerRule, ApplyOrder, OptimizerConfig, OptimizerRule};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_planner::{DefaultPhysicalPlanner, PhysicalPlanner};
use snowmock_core::{SfError, SfResult};

use crate::as_text;
use crate::date_trunc::{civil_from_days, instant, local};
use crate::detect;
use crate::lazy;
use crate::number_text;
use crate::plan_widths;
use crate::session_formats::OWN_TEXT;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::widths::{self, Width};
use crate::{format_funcs, now};
use crate::{outer_refs, random};

const DAY: i128 = 86_400_000_000_000;
const SECOND: i128 = 1_000_000_000;

/// The functions to register in every engine session.
pub(crate) fn functions(time_zone: &str) -> Vec<ScalarUDF> {
    [Op::ToLtz, Op::TryToLtz]
        .into_iter()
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

pub(crate) fn ltz_type() -> DataType {
    DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()))
}

fn zoned(ty: &DataType) -> bool {
    matches!(ty, DataType::Timestamp(_, Some(_)))
}

fn is_text(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    )
}

/// Whether a cast from `from` to `to` depends on the session zone.
fn needs_zone(from: &DataType, to: &DataType) -> bool {
    if is_timestamp_tz(from) {
        // The engine has no casts from one, though its zone isn't the session's.
        is_text(to)
            || matches!(
                to,
                DataType::Date32 | DataType::Time64(_) | DataType::Timestamp(..)
            )
    } else if zoned(from) {
        is_text(to)
            || matches!(
                to,
                DataType::Date32 | DataType::Time64(_) | DataType::Timestamp(_, None)
            )
    } else {
        zoned(to)
            && (is_text(from) || matches!(from, DataType::Date32 | DataType::Timestamp(_, None)))
    }
}

fn overflow() -> DataFusionError {
    DataFusionError::External(Box::new(SfError::not_supported(
        "a timestamp this far from 1970",
    )))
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
    let ns_type = DataType::Timestamp(TimeUnit::Nanosecond, None);
    let ns = cast_with_options(array, &ns_type, &options)?;
    let ns = ns.as_primitive::<TimestampNanosecondType>();
    if zoned(to) {
        let text = if is_text(from) {
            Some(cast_with_options(array, &DataType::Utf8, &options)?)
        } else {
            None
        };
        let text = text.as_ref().map(AsArray::as_string::<i32>);
        let out = ns
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let Some(v) = v else { return Ok(None) };
                let out = match text {
                    Some(text) if has_offset(text.value(i), v) => Some(v),
                    text => from_wall(i128::from(v), tz, text.is_some()),
                };
                match out {
                    None if !safe => Err(overflow()),
                    out => Ok(out),
                }
            })
            .collect::<Result<TimestampNanosecondArray>>()?;
        return Ok(cast_with_options(&out.with_timezone("UTC"), to, &options)?);
    }
    // The wall clock of each instant, and how far it is ahead of UTC.
    let walls = ns.iter().map(|v| {
        v.map(|v| {
            local(v, Some(&tz))
                .map(|wall| (wall, wall - i128::from(v)))
                .ok_or_else(overflow)
        })
        .transpose()
    });
    Ok(match to {
        DataType::Date32 => Arc::new(
            walls
                .map(|w| {
                    w?.map(|(wall, _)| i32::try_from(wall.div_euclid(DAY)).map_err(|_| overflow()))
                        .transpose()
                })
                .collect::<Result<Date32Array>>()?,
        ),
        DataType::Time64(unit) => {
            let time = walls
                .map(|w| {
                    w?.map(|(wall, _)| i64::try_from(wall.rem_euclid(DAY)).map_err(|_| overflow()))
                        .transpose()
                })
                .collect::<Result<Time64NanosecondArray>>()?;
            cast_with_options(&time, &DataType::Time64(*unit), &options)?
        }
        DataType::Timestamp(..) => {
            let wall = walls
                .map(|w| match w?.map(|(wall, _)| i64::try_from(wall)) {
                    Some(Err(_)) if !safe => Err(overflow()),
                    wall => Ok(wall.and_then(std::result::Result::ok)),
                })
                .collect::<Result<TimestampNanosecondArray>>()?;
            cast_with_options(&wall, to, &options)?
        }
        _ => {
            let text = walls
                .map(|w| Ok(w?.map(|(wall, offset)| format_ltz(wall, offset))))
                .collect::<Result<StringArray>>()?;
            cast_with_options(&text, to, &options)?
        }
    })
}

/// A `TIMESTAMP_TZ` column as `to`: its wall clock, but the instant for a
/// `TIMESTAMP_LTZ` (recorded, #221).
fn from_tz(array: &ArrayRef, to: &DataType, options: &CastOptions) -> Result<ArrayRef> {
    let parts = array.as_struct();
    let instants = parts.column(0).as_primitive::<TimestampNanosecondType>();
    let offsets = parts.column(1).as_primitive::<Int16Type>();
    // A NULL struct's children are arbitrary.
    let rows = (0..array.len()).map(|i| {
        let valid = array.is_valid(i) && instants.is_valid(i) && offsets.is_valid(i);
        valid.then(|| {
            (
                instants.value(i),
                i128::from(offsets.value(i)) * 60 * SECOND,
            )
        })
    });
    if zoned(to) {
        let out: TimestampNanosecondArray = rows.map(|row| row.map(|(at, _)| at)).collect();
        return Ok(cast_with_options(&out.with_timezone("UTC"), to, options)?);
    }
    if is_text(to) {
        let out: StringArray = rows
            .map(|row| row.map(|(at, offset)| format_ltz(i128::from(at) + offset, offset)))
            .collect();
        return Ok(cast_with_options(&out, to, options)?);
    }
    let out = rows
        .map(|row| {
            row.map(|(at, offset)| i64::try_from(i128::from(at) + offset).map_err(|_| overflow()))
                .transpose()
        })
        .collect::<Result<TimestampNanosecondArray>>()?;
    Ok(cast_with_options(&out, to, options)?)
}

/// Whether the timestamp string names its offset, given its nanoseconds as
/// read in UTC: one that doesn't is read differently an hour to the east.
fn has_offset(text: &str, in_utc: i64) -> bool {
    let east: Option<Tz> = "+01:00".parse().ok();
    east.and_then(|tz| string_to_datetime(&tz, text).ok())
        .and_then(|t| t.timestamp_nanos_opt())
        == Some(in_utc)
}

/// The instant of a wall clock in `tz`; `None` outside the range of
/// nanoseconds.
pub(crate) fn from_wall(wall: i128, tz: Tz, string: bool) -> Option<i64> {
    let at = |ns: i128| local(i64::try_from(ns).ok()?, Some(&tz)).map(|w| w - ns);
    let mut out = instant(wall, Some(&tz))?;
    // A string in a skipped time, west of UTC and past its first second.
    if string && at(out)? + out != wall {
        let before = at(wall - DAY)?;
        let second = wall - wall.rem_euclid(SECOND);
        if before < 0 && at(second - before - SECOND)? != before {
            out = wall - at(wall + DAY)?;
        }
    }
    i64::try_from(out).ok()
}

/// The offset from UTC of the time zone `name` at an instant, in nanoseconds.
pub(crate) fn offset_at(nanos: i128, name: &str) -> SfResult<i128> {
    let tz = zone(name).map_err(|e| SfError::internal(e.to_string()))?;
    let wall = i64::try_from(nanos)
        .ok()
        .and_then(|ns| local(ns, Some(&tz)));
    wall.map(|wall| wall - nanos)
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

/// The instant `ns` as text a column of type `to` reads.
fn cell_text(ns: i64, to: &DataType, tz: Tz) -> Result<String> {
    let wall = local(ns, Some(&tz)).ok_or_else(overflow)?;
    let (date, time) = date_and_time(wall)?;
    Ok(match to {
        DataType::Date32 => format!("{OWN_TEXT}{date}"),
        DataType::Time64(_) => format!("{OWN_TEXT}{time}"),
        DataType::Timestamp(_, None) => format!("{OWN_TEXT}{date} {time}"),
        // The instant itself, so a repeated hour keeps its pass.
        DataType::Timestamp(_, Some(_)) => {
            let utc =
                arrow::temporal_conversions::timestamp_ns_to_datetime(ns).ok_or_else(overflow)?;
            format!("{OWN_TEXT}{}Z", utc.format("%Y-%m-%dT%H:%M:%S%.9f"))
        }
        _ => format_ltz(wall, wall - i128::from(ns)),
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
}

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
        _ => return None,
    };
    Some(udf(op, &ltz.time_zone))
}

/// The type and `TRY_CAST` flag of the cast that `func` is, if it is one of the
/// casts here.
pub(crate) fn cast_of(func: &ScalarUDF) -> Option<(DataType, bool)> {
    let ltz = func.inner().downcast_ref::<Ltz>()?;
    match &ltz.op {
        Op::ToLtz => Some((ltz_type(), false)),
        Op::TryToLtz => Some((ltz_type(), true)),
        Op::Cast(to, try_) => Some((to.clone(), *try_)),
        Op::Cell(to) if is_text(to) => Some((to.clone(), false)),
        Op::Cell(_) | Op::Readable(..) => None,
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
        }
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
            Op::Cast(to, try_) => (to.clone(), *try_),
        };
        let field = Field::new(self.name(), ty, try_ || input.is_nullable());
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
                    let ns_type = DataType::Timestamp(TimeUnit::Nanosecond, None);
                    let ns = cast_with_options(&source, &ns_type, &options)?;
                    convert_instant(&ns)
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

/// Nanoseconds since the epoch, tagged as instants.
fn convert_instant(ns: &ArrayRef) -> ArrayRef {
    Arc::new(
        ns.as_primitive::<TimestampNanosecondType>()
            .clone()
            .with_timezone("UTC"),
    )
}

/// Each instant of `array` as text a column of type `to` reads.
fn cells(array: &ArrayRef, to: &DataType, tz: Tz) -> Result<ArrayRef> {
    let options = CastOptions {
        safe: false,
        ..CastOptions::default()
    };
    if is_timestamp_tz(to) {
        return tz_texts(array, tz);
    }
    let (ns, tz) = if is_timestamp_tz(array.data_type()) {
        // Its wall clock, which is that of the same instant in UTC.
        let wall = DataType::Timestamp(TimeUnit::Nanosecond, None);
        (from_tz(array, &wall, &options)?, zone("UTC")?)
    } else {
        (cast_with_options(array, &ltz_type(), &options)?, tz)
    };
    Ok(Arc::new(
        ns.as_primitive::<TimestampNanosecondType>()
            .iter()
            .map(|v| v.map(|v| cell_text(v, to, tz)).transpose())
            .collect::<Result<StringArray>>()?,
    ))
}

/// Each date or timestamp of `array` as the text of the `TIMESTAMP_TZ` that a cast
/// makes of it in the zone `tz`.
pub(crate) fn tz_texts(array: &ArrayRef, tz: Tz) -> Result<ArrayRef> {
    tz_cells(&timestamp_tz::from_array(array, tz, false)?)
}

/// Each value of a `TIMESTAMP_TZ` column as text that such a column reads.
fn tz_cells(array: &ArrayRef) -> Result<ArrayRef> {
    let (instants, offsets) = timestamp_tz::parts(array.as_struct());
    Ok(Arc::new(
        instants
            .iter()
            .zip(&offsets)
            .map(|value| {
                let (Some(at), Some(offset)) = value else {
                    return Ok(None);
                };
                let wall = i128::from(at) + i128::from(offset) * 60 * SECOND;
                let (date, time) = date_and_time(wall)?;
                let sign = if offset < 0 { '-' } else { '+' };
                let (hours, minutes) = (offset.abs() / 60, offset.abs() % 60);
                Ok(Some(format!(
                    "{OWN_TEXT}{date} {time} {sign}{hours:02}:{minutes:02}"
                )))
            })
            .collect::<Result<StringArray>>()?,
    ))
}

/// Whether any column or expression of `plan` is a timestamp with a zone.
fn mentions_zoned(plan: &LogicalPlan) -> Result<bool> {
    let zoned = |ty: &DataType| zoned(ty) || is_timestamp_tz(ty);
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found |= node.schema().fields().iter().any(|f| zoned(f.data_type()));
        let schema = input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                found |= e.type_of(&schema).is_ok_and(|t| zoned(&t));
                Ok(TreeNodeRecursion::Continue)
            })
        })?;
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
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
    // A statement without a timestamp with a zone is left as it is.
    if !columns.iter().any(is_timestamp_tz) && !mentions_zoned(&plan)? {
        return Ok(plan);
    }
    let Some(marked) = keys_as_positions(plan.clone())? else {
        return Ok(plan);
    };
    // One walk from the leaves up, so that each node sees the types the ones
    // below it have taken.
    let promoted = outer_refs::transform_up(marked, promote)?;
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
        .transform_up_with_subqueries(|node| read_texts(node, time_zone, false))?;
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
            crate::long::balance(node)?
                .transform_data(|node| read_texts(node, &self.time_zone, false))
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
        read_texts(plan, &self.time_zone, true)
    }
}

/// [`ReadZulu`], or with `constants` [`ReadConstants`], on one node.
fn read_texts(
    node: LogicalPlan,
    time_zone: &str,
    constants: bool,
) -> Result<Transformed<LogicalPlan>> {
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
    map_named(node, |e| {
        e.transform_up(|mut e| {
            let changed = match &mut e {
                Expr::Cast(c) => wrap(&mut c.expr, c.field.data_type(), false)?,
                Expr::TryCast(c) => wrap(&mut c.expr, c.field.data_type(), true)?,
                Expr::ScalarFunction(f) if f.args.len() == 1 => {
                    let to = match f.func.name() {
                        "to_date" => DataType::Date32,
                        "to_time" => DataType::Time64(TimeUnit::Nanosecond),
                        "to_timestamp" => DataType::Timestamp(TimeUnit::Nanosecond, None),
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

/// `node`, over inputs already promoted, with each zoneless value that meets a
/// `TIMESTAMP_LTZ` where the engine would settle on the zoneless type cast to it.
fn promote(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    if let LogicalPlan::Union(union) = node {
        return zoned_union(union);
    }
    let schema = input_schema(&node)?;
    let mut node = map_named(node, |e| e.transform_up(|e| promote_expr(e, &schema)))?;
    // A join's keys are pairs of expressions, compared with each other.
    if let LogicalPlan::Join(join) = &mut node.data {
        for (left, right) in &mut join.on {
            node.transformed |= zoneless_to_ltz(&mut [left, right], &schema)?;
        }
    }
    node.map_data(LogicalPlan::recompute_schema)
}

/// Whether a value of this type beside a `TIMESTAMP_LTZ` is read as one. A
/// string is cast before the engine can fold it as UTC.
fn zoneless(ty: &DataType) -> bool {
    is_text(ty) || matches!(ty, DataType::Date32 | DataType::Timestamp(_, None))
}

/// Casts each zoneless one of `values` to `TIMESTAMP_LTZ` if one of them is
/// that.
fn zoneless_to_ltz(values: &mut [&mut Expr], schema: &DFSchema) -> Result<bool> {
    let types = values
        .iter()
        .map(|v| v.type_of(schema))
        .collect::<Result<Vec<_>>>()?;
    let mut changed = false;
    if types.iter().any(zoned) {
        for (value, ty) in values.iter_mut().zip(&types) {
            if zoneless(ty) {
                cast_to(value, ltz_type());
                changed = true;
            }
        }
    }
    Ok(changed)
}

fn cast_to(expr: &mut Expr, to: DataType) {
    *expr = Expr::Cast(Cast::new(Box::new(std::mem::take(expr)), to));
}

/// The same for the value of an `IN`, `ANY` or `ALL` and the column its subquery
/// gives.
fn subquery_to_ltz(value: &mut Expr, subquery: &mut Subquery, schema: &DFSchema) -> Result<bool> {
    let plan = Arc::clone(&subquery.subquery);
    let mut columns = plan.schema().iter();
    let (Some((qualifier, field)), None) = (columns.next(), columns.next()) else {
        return Ok(false);
    };
    let ty = value.type_of(schema)?;
    if zoned(&ty) && zoneless(field.data_type()) {
        let mut column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
        cast_to(&mut column, ltz_type());
        let column = column.alias_qualified(qualifier.cloned(), field.name());
        subquery.subquery = Arc::new(LogicalPlan::Projection(Projection::try_new(
            vec![column],
            Arc::clone(&plan),
        )?));
        Ok(true)
    } else if zoned(field.data_type()) && zoneless(&ty) {
        cast_to(value, ltz_type());
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Casts what `expr` compares, or picks its result from.
fn promote_expr(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let changed = match &mut expr {
        Expr::BinaryExpr(b) if b.op.supports_propagation() => {
            zoneless_to_ltz(&mut [b.left.as_mut(), b.right.as_mut()], schema)?
        }
        Expr::Between(b) => zoneless_to_ltz(
            &mut [b.expr.as_mut(), b.low.as_mut(), b.high.as_mut()],
            schema,
        )?,
        Expr::InList(list) => {
            let mut values: Vec<&mut Expr> = std::iter::once(list.expr.as_mut())
                .chain(&mut list.list)
                .collect();
            zoneless_to_ltz(&mut values, schema)?
        }
        Expr::InSubquery(s) => subquery_to_ltz(&mut s.expr, &mut s.subquery, schema)?,
        Expr::SetComparison(s) => subquery_to_ltz(&mut s.expr, &mut s.subquery, schema)?,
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
            let compared = zoneless_to_ltz(&mut compared, schema)?;
            zoneless_to_ltz(&mut results, schema)? || compared
        }
        Expr::ScalarFunction(f) if f.func.name() == "nullif" => return nullif(expr, schema),
        Expr::ScalarFunction(f) => match f.func.name() {
            "coalesce" | "nvl" | "ifnull" | "greatest" | "least" => {
                zoneless_to_ltz(&mut f.args.iter_mut().collect::<Vec<_>>(), schema)?
            }
            "nvl2" => zoneless_to_ltz(&mut f.args.iter_mut().skip(1).collect::<Vec<_>>(), schema)?,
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
fn nullif(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let Expr::ScalarFunction(f) = &mut expr else {
        return Ok(Transformed::no(expr));
    };
    let [first, second] = f.args.as_mut_slice() else {
        return Ok(Transformed::no(expr));
    };
    let (a, b) = (first.type_of(schema)?, second.type_of(schema)?);
    if zoned(&a) && zoneless(&b) {
        cast_to(second, ltz_type());
        Ok(Transformed::yes(expr))
    } else if zoneless(&a) && zoned(&b) {
        // The first as written when the two differ.
        let value = std::mem::take(first);
        let mut instant = value.clone();
        cast_to(&mut instant, ltz_type());
        let same = binary_expr(instant, Operator::Eq, std::mem::take(second));
        Ok(Transformed::yes(Expr::Case(Case::new(
            None,
            vec![(Box::new(same), Box::new(lit(ScalarValue::try_from(&a)?)))],
            Some(Box::new(value)),
        ))))
    } else {
        Ok(Transformed::no(expr))
    }
}

/// A `UNION` with a `TIMESTAMP_LTZ` column in any branch is `TIMESTAMP_LTZ`
/// (the engine would settle on the zoneless type).
fn zoned_union(union: Union) -> Result<Transformed<LogicalPlan>> {
    let is_zoned: Vec<bool> = (0..union.schema.fields().len())
        .map(|i| {
            union
                .inputs
                .iter()
                .any(|input| zoned(input.schema().field(i).data_type()))
        })
        .collect();
    let lacks = |input: &LogicalPlan| {
        input
            .schema()
            .fields()
            .iter()
            .zip(&is_zoned)
            .any(|(f, z)| *z && needs_zone(f.data_type(), &ltz_type()))
    };
    // A branch may have become `TIMESTAMP_LTZ` since the `UNION` was typed.
    let stale = union
        .schema
        .fields()
        .iter()
        .zip(&is_zoned)
        .any(|(f, z)| *z && !zoned(f.data_type()));
    if !stale && !union.inputs.iter().any(|input| lacks(input)) {
        return Ok(Transformed::no(LogicalPlan::Union(union)));
    }
    // A `DATE` or a string has no scale, so the other branches' stands.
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
                .zip(&is_zoned)
                .map(|((qualifier, f), z)| {
                    let column = Expr::Column(Column::new(qualifier.cloned(), f.name()));
                    if *z && needs_zone(f.data_type(), &ltz_type()) {
                        let mut cast = Expr::Cast(Cast::new(Box::new(column), ltz_type()));
                        if *f.data_type() == DataType::Date32 || is_text(f.data_type()) {
                            cast = widths::tag(&tag, cast, Some(Width::Ltz(0)));
                        }
                        cast.alias_qualified(qualifier.cloned(), f.name())
                    } else {
                        column
                    }
                })
                .collect();
            Projection::try_new(exprs, Arc::clone(input))
                .map(|p| Arc::new(LogicalPlan::Projection(p)))
        })
        .collect::<Result<Vec<_>>>()?;
    Union::try_new_with_loose_types(inputs).map(|u| Transformed::yes(LogicalPlan::Union(u)))
}

/// `cell` without the name that a rewrite before this one gave it.
fn unnamed(mut cell: &mut Expr) -> &mut Expr {
    while let Expr::Alias(alias) = cell {
        cell = alias.expr.as_mut();
    }
    cell
}

/// The value in a cell of a `VALUES` list, below the cast that gives it as text.
fn cell_value(cell: &mut Expr) -> &mut Expr {
    let cell = unnamed(cell);
    if !matches!(cell, Expr::Cast(cast) if is_text(cast.field.data_type())) {
        return cell;
    }
    match cell {
        Expr::Cast(cast) => cast.expr.as_mut(),
        cell => cell,
    }
}

/// Snowflake gives a column of a `VALUES` list one type before a `TIMESTAMP_TZ`
/// column takes its values: a string beside a `DATE`, a `TIMESTAMP_NTZ` or a
/// `TIMESTAMP_LTZ` is read as that, so its offset doesn't stay (recorded
/// 2026-12-26). This casts the strings in the cells at `index` so.
///
/// # Errors
/// `002013` for a `TIMESTAMP_TZ` after a `TIMESTAMP_NTZ`, and for a `TIME` beside
/// any of the types. `SNOWMOCK-0001` for other mixes of timestamps, which Snowflake
/// doesn't take as an `INSERT` of each value would, and for a string beside values of a scale below 9.
fn read_as_the_others(rows: &mut [Vec<Expr>], index: usize, schema: &DFSchema) -> Result<bool> {
    let error = |e: SfError| DataFusionError::External(Box::new(e));
    let dated = |ty: &DataType| !matches!(ty, DataType::Time64(_));
    let mut common: Option<DataType> = None;
    let mut scale = None;
    let mut strings = false;
    // The type of the list's texts.
    let mut text = DataType::Utf8;
    for cell in rows.iter_mut().filter_map(|row| row.get_mut(index)) {
        let own = unnamed(cell).type_of(schema)?;
        if is_text(&own) {
            text = own;
        }
        let value = cell_value(cell);
        let (_, field) = value.to_field(schema)?;
        let ty = field.data_type().clone();
        strings |= is_text(&ty);
        let time = matches!(ty, DataType::Time64(_));
        if !time
            && !is_timestamp_tz(&ty)
            && !matches!(ty, DataType::Date32 | DataType::Timestamp(..))
        {
            continue;
        }
        if !time && ty != DataType::Date32 {
            scale = scale.max(Some(format_funcs::scale_of(&field)));
        }
        common = Some(match common {
            None => ty,
            Some(before) if before == ty => before,
            Some(before) if !time && ty == DataType::Date32 && dated(&before) => before,
            Some(DataType::Date32) if !time => ty,
            Some(before)
                if !time
                    && dated(&before)
                    && (zoned(&before) || zoned(&ty) || is_timestamp_tz(&before)) =>
            {
                return Err(error(SfError::not_supported(
                    "timestamps of several types in one column of a VALUES list for \
                     a TIMESTAMP_TZ column",
                )));
            }
            Some(_) => {
                let ty = crate::sf_type_of(&ty).map(|ty| now::with_scale(ty, &field));
                let ty = ty.map_err(error)?;
                return Err(error(SfError::new(
                    "002013",
                    "22000",
                    format!("SQL compilation error:\nInvalid data type [{ty}] in VALUES clause"),
                )));
            }
        });
    }
    let Some(common) = common.filter(|_| strings) else {
        return Ok(false);
    };
    if scale.is_some_and(|scale| scale < 9) {
        return Err(error(SfError::not_supported(
            "a string beside a timestamp of a scale below 9 in one column of a VALUES list for a \
             TIMESTAMP_TZ column",
        )));
    }
    // Strings are read as a `TIMESTAMP_TZ` by the column itself, which takes no `TIME`.
    if is_timestamp_tz(&common) || !dated(&common) {
        return Ok(false);
    }
    for cell in rows.iter_mut().filter_map(|row| row.get_mut(index)) {
        let value = cell_value(cell);
        if is_text(&value.type_of(schema)?) {
            let string = std::mem::take(value);
            let read = Expr::Cast(Cast::new(Box::new(string), common.clone()));
            // As text, like the list's other cells.
            *unnamed(cell) = Expr::Cast(Cast::new(Box::new(read), text.clone()));
        }
    }
    Ok(true)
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
    for (index, to) in columns.iter().enumerate() {
        if is_timestamp_tz(to) {
            changed |= read_as_the_others(&mut values.values, index, schema)?;
        }
    }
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
            if is_tz && matches!(to, DataType::Timestamp(..)) {
                return Err(DataFusionError::External(Box::new(SfError::not_supported(
                    "a TIMESTAMP_TZ in a column of another timestamp type",
                ))));
            }
            let dated = is_tz || zoned(&from) || from == DataType::Date32;
            let dated = dated || matches!(from, DataType::Timestamp(..));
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
            let wall = DataType::Timestamp(TimeUnit::Nanosecond, None);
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
    fn a_string_names_its_offset_or_not() {
        let utc: Tz = zone("+00:00").unwrap();
        let named = |s: &str| {
            let read = string_to_datetime(&utc, s).unwrap();
            has_offset(s, read.timestamp_nanos_opt().unwrap())
        };
        for s in [
            "2024-05-17 00:30:00Z",
            "2024-05-17T00:30:00+01:00",
            "2024-05-17 00:30:00 +0000",
        ] {
            assert!(named(s), "{s}");
        }
        for s in ["2024-05-17", "2024-05-17 00:30:00", "2024-05-17T00:30:00.5"] {
            assert!(!named(s), "{s}");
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
            (
                DataType::Timestamp(TimeUnit::Nanosecond, None),
                "1970-01-01 09:00:00.000000001",
            ),
            (ltz_type(), "1970-01-01T00:00:00.000000001Z"),
        ] {
            let text = cell_text(1, &to, tz).unwrap();
            // Text that a column reads again is marked as snowmock's own.
            assert_eq!(text.starts_with(OWN_TEXT), !to.is_string());
            assert_eq!(text.trim_start_matches(OWN_TEXT), want);
        }
    }
}
