//! Casts between `TIMESTAMP_LTZ` and types without a zone, which go through the
//! session's `TIMEZONE`. Recorded on Snowflake (#294):
//!
//! - From `TIMESTAMP_LTZ`, a `DATE` (`TO_DATE` too), `TIME` or `TIMESTAMP_NTZ` is the wall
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
//! the zone. `INSERT` converts to the column's type with [`convert`].

use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{
    Array, ArrayRef, AsArray, Date32Array, StringArray, Time64NanosecondArray,
    TimestampNanosecondArray,
};
use arrow::compute::kernels::cast_utils::string_to_datetime;
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit, TimestampNanosecondType};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Cast, ScalarFunction};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, Projection, ReturnFieldArgs,
    ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Union, Volatility,
};
use datafusion::optimizer::AnalyzerRule;
use datafusion::optimizer::analyzer::type_coercion::TypeCoercion;
use snowmock_core::SfError;

use crate::date_trunc::{civil_from_days, instant, local};

const DAY: i128 = 86_400_000_000_000;
const SECOND: i128 = 1_000_000_000;

/// Starts a value [`values_text`] wrote for a `TIMESTAMP_LTZ`, followed by its
/// nanoseconds.
const MARK: &str = "\u{1}ltz:";

/// The functions to register in every engine session.
pub(crate) fn functions(time_zone: &str) -> Vec<ScalarUDF> {
    [Op::ToLtz, Op::TryToLtz, Op::ValuesText]
        .into_iter()
        .map(|op| udf(op, time_zone))
        .collect()
}

/// The tz database name as the engine reads it.
pub(crate) fn zone(name: &str) -> Result<Tz> {
    name.parse()
        .or_else(|e| internal_err!("time zone {name}: {e}"))
}

fn ltz_type() -> DataType {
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
    if zoned(from) {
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
    let options = CastOptions {
        safe,
        ..CastOptions::default()
    };
    let from = array.data_type();
    if !needs_zone(from, to) {
        return Ok(cast_with_options(array, to, &options)?);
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
                    Some(text) if has_offset(text.value(i)) => Some(v),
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

/// Whether the timestamp string names its offset: one that doesn't is read
/// differently in two zones.
fn has_offset(text: &str) -> bool {
    let read = |tz: &str| {
        let tz: Tz = tz.parse().ok()?;
        Some(string_to_datetime(&tz, text).ok()?.timestamp())
    };
    read("+00:00") == read("+01:00")
}

/// The instant of a wall clock in `tz`; `None` outside the range of
/// nanoseconds.
fn from_wall(wall: i128, tz: Tz, string: bool) -> Option<i64> {
    let at = |ns: i128| local(i64::try_from(ns).ok()?, Some(&tz)).map(|w| w - ns);
    let mut out = instant(wall, Some(&tz))?;
    // A string in a skipped time, west of UTC and past its start.
    if string && at(out)? + out != wall {
        let before = at(wall - DAY)?;
        if before < 0 && at(wall - before - SECOND)? != before {
            out = wall - at(wall + DAY)?;
        }
    }
    i64::try_from(out).ok()
}

/// A `TIMESTAMP_LTZ` as text, in the default output format.
fn format_ltz(wall: i128, offset: i128) -> String {
    let (year, month, day) = civil_from_days(i64::try_from(wall.div_euclid(DAY)).unwrap_or(0));
    let millis = wall.rem_euclid(DAY) / 1_000_000;
    let (hour, minute, second, milli) = (
        millis / 3_600_000,
        millis / 60_000 % 60,
        millis / 1_000 % 60,
        millis % 1_000,
    );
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
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{milli:03} {offset}")
}

/// `array` as the text an `INSERT ... VALUES` passes its cells as, which
/// [`unmark`] reads once the column's type is known.
fn values_text(array: &ArrayRef) -> Result<ArrayRef> {
    if !zoned(array.data_type()) {
        return Ok(arrow::compute::cast(array, &DataType::Utf8)?);
    }
    let ns = arrow::compute::cast(array, &ltz_type())?;
    Ok(Arc::new(
        ns.as_primitive::<TimestampNanosecondType>()
            .iter()
            .map(|v| v.map(|v| format!("{MARK}{v}")))
            .collect::<StringArray>(),
    ))
}

/// `array` with each marked `TIMESTAMP_LTZ` written as a column of type `to`
/// reads it.
pub(crate) fn unmark(array: &ArrayRef, to: &DataType, tz: Tz) -> Result<ArrayRef> {
    let Some(text) = array.as_string_opt::<i32>() else {
        return Ok(Arc::clone(array));
    };
    if !text.iter().flatten().any(|s| s.starts_with(MARK)) {
        return Ok(Arc::clone(array));
    }
    let out = text
        .iter()
        .map(|s| {
            let Some(ns) = s
                .and_then(|s| s.strip_prefix(MARK))
                .and_then(|s| s.parse::<i64>().ok())
            else {
                return Ok(s.map(str::to_string));
            };
            marked_text(ns, to, tz).map(Some)
        })
        .collect::<Result<StringArray>>()?;
    Ok(Arc::new(out))
}

/// The instant `ns` as text a column of type `to` reads.
fn marked_text(ns: i64, to: &DataType, tz: Tz) -> Result<String> {
    let wall = local(ns, Some(&tz)).ok_or_else(overflow)?;
    let days = i64::try_from(wall.div_euclid(DAY)).map_err(|_| overflow())?;
    let (year, month, day) = civil_from_days(days);
    let date = format!("{year:04}-{month:02}-{day:02}");
    let nanos = wall.rem_euclid(DAY);
    // `HH:MM:SS` and nine fraction digits of the wall clock.
    let time = format!(
        "{:02}:{:02}:{:02}.{:09}",
        nanos / (3_600 * SECOND),
        nanos / (60 * SECOND) % 60,
        nanos / SECOND % 60,
        nanos % SECOND
    );
    Ok(match to {
        DataType::Date32 => date,
        DataType::Time64(_) => time,
        DataType::Timestamp(_, None) => format!("{date} {time}"),
        // The instant itself, so a repeated hour keeps its pass.
        DataType::Timestamp(_, Some(_)) => {
            let utc =
                arrow::temporal_conversions::timestamp_ns_to_datetime(ns).ok_or_else(overflow)?;
            format!("{}Z", utc.format("%Y-%m-%dT%H:%M:%S%.9f"))
        }
        _ => format_ltz(wall, wall - i128::from(ns)),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Op {
    /// `snowmock_to_ltz(x)`, a written cast to `TIMESTAMP_LTZ`.
    ToLtz,
    /// The same for `TRY_CAST`.
    TryToLtz,
    /// `snowmock_values_text(x)`.
    ValuesText,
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

impl ScalarUDFImpl for Ltz {
    fn name(&self) -> &str {
        match self.op {
            Op::ToLtz => "snowmock_to_ltz",
            Op::TryToLtz => "snowmock_try_to_ltz",
            Op::ValuesText => "snowmock_values_text",
            Op::Cast(..) => "snowmock_ltz_cast",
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
        let (ty, try_) = match &self.op {
            Op::ToLtz => (ltz_type(), false),
            Op::TryToLtz => (ltz_type(), true),
            Op::ValuesText => (DataType::Utf8, false),
            Op::Cast(to, try_) => (to.clone(), *try_),
        };
        let field = Field::new(self.name(), ty, try_ || input.is_nullable());
        // As through the engine's cast, the field's metadata stays. The text of
        // a `VALUES` cell has none, so that the rows of a column agree.
        Ok(Arc::new(if self.op == Op::ValuesText {
            field
        } else {
            field.with_metadata(input.metadata().clone())
        }))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name());
        };
        let is_scalar = matches!(value, ColumnarValue::Scalar(_));
        let array = value.to_array(if is_scalar { 1 } else { args.number_rows })?;
        let tz = zone(&self.time_zone)?;
        let out = match &self.op {
            Op::ValuesText => values_text(&array)?,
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
                    let ns_type = DataType::Timestamp(TimeUnit::Nanosecond, None);
                    let ns = cast_with_options(&array, &ns_type, &options)?;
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

/// Whether any column or expression of `plan` is a zoned timestamp.
fn mentions_zoned(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found |= node.schema().fields().iter().any(|f| zoned(f.data_type()));
        let schema = input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                found |= e.get_type(&schema).is_ok_and(|t| zoned(&t));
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

/// The columns `node`'s expressions read.
fn input_schema(node: &LogicalPlan) -> Result<DFSchema> {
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
/// `time_zone`, the implied ones included.
pub(crate) fn rewrite(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    if !mentions_zoned(&plan)? {
        return Ok(plan);
    }
    let united = plan
        .clone()
        .transform_up_with_subqueries(zoned_union)?
        .transform_data(|plan| plan.transform_up_with_subqueries(zoned_branches))?;
    // The engine adds its implied casts while it optimizes; add them now.
    let coerced = TypeCoercion::new().analyze(united.data, &ConfigOptions::default())?;
    let rewritten = coerced.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let names = NamePreserver::new(&node);
        let node = node.map_expressions(|expr| {
            let name = names.save(&expr);
            let expr = expr.transform_up(|e| rewrite_expr(e, &schema, time_zone))?;
            Ok(expr.update_data(|e| name.restore(e)))
        })?;
        node.map_data(LogicalPlan::recompute_schema)
    })?;
    // A plan with no cast to replace stays as the engine would coerce it later.
    if !rewritten.transformed && !united.transformed {
        return Ok(plan);
    }
    // Coercion rebuilds a `UNION`'s columns, so give them their widths again.
    crate::plan_widths::widest(rewritten.data)
}

/// `node` with each `DATE` that shares a conditional's or `COALESCE`'s result with
/// a `TIMESTAMP_LTZ` cast to it, as for a `UNION` ([`zoned_union`]).
fn zoned_branches(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    let schema = input_schema(&node)?;
    let names = NamePreserver::new(&node);
    let node = node.map_expressions(|expr| {
        let name = names.save(&expr);
        let expr = expr.transform_up(|e| dates_to_ltz(e, &schema))?;
        Ok(expr.update_data(|e| name.restore(e)))
    })?;
    if !node.transformed {
        return Ok(node);
    }
    node.data.recompute_schema().map(Transformed::yes)
}

fn dates_to_ltz(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    // The values the result is one of.
    let mut values: Vec<&mut Expr> = match &mut expr {
        Expr::Case(case) => case
            .when_then_expr
            .iter_mut()
            .map(|(_, then)| then.as_mut())
            .chain(case.else_expr.as_deref_mut())
            .collect(),
        Expr::ScalarFunction(f) => match f.func.name() {
            "coalesce" | "nvl" | "ifnull" | "greatest" | "least" => f.args.iter_mut().collect(),
            "nvl2" => f.args.iter_mut().skip(1).collect(),
            _ => return Ok(Transformed::no(expr)),
        },
        _ => return Ok(Transformed::no(expr)),
    };
    let types = values
        .iter()
        .map(|v| v.get_type(schema))
        .collect::<Result<Vec<_>>>()?;
    let mut changed = false;
    if types.iter().any(zoned) {
        for (value, ty) in values.iter_mut().zip(&types) {
            if *ty == DataType::Date32 {
                let date = std::mem::take(*value);
                **value = Expr::Cast(Cast::new(Box::new(date), ltz_type()));
                changed = true;
            }
        }
    }
    Ok(if changed {
        Transformed::yes(expr)
    } else {
        Transformed::no(expr)
    })
}

/// A `UNION` with a `TIMESTAMP_LTZ` column in any branch is `TIMESTAMP_LTZ`
/// (the engine would settle on the zoneless type).
fn zoned_union(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    let LogicalPlan::Union(union) = &node else {
        return Ok(Transformed::no(node));
    };
    let columns = union.schema.fields().len();
    let is_zoned: Vec<bool> = (0..columns)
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
    if !union.inputs.iter().any(|input| lacks(input)) {
        return Ok(Transformed::no(node));
    }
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
                        Expr::Cast(Cast::new(Box::new(column), ltz_type()))
                            .alias_qualified(qualifier.cloned(), f.name())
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

fn rewrite_expr(expr: Expr, schema: &DFSchema, time_zone: &str) -> Result<Transformed<Expr>> {
    let call = |to: DataType, try_: bool, arg: Expr| {
        Expr::ScalarFunction(ScalarFunction::new_udf(
            Arc::new(udf(Op::Cast(to, try_), time_zone)),
            vec![arg],
        ))
    };
    let applies = |from: &Expr, to: &DataType| -> Result<bool> {
        Ok(needs_zone(&from.get_type(schema)?, to))
    };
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
                    .map(|a| a.get_type(schema))
                    .transpose()?
                    .is_some_and(|t| zoned(&t)) =>
        {
            let value = f.args.remove(0);
            f.args.insert(0, call(DataType::Utf8, false, value));
            Transformed::yes(Expr::ScalarFunction(f))
        }
        // The engine's `TO_DATE` takes the instant's UTC date; give it the wall
        // clock.
        Expr::ScalarFunction(mut f)
            if f.func.name() == "to_date"
                && f.args.len() == 1
                && zoned(&f.args[0].get_type(schema)?) =>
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
        for s in [
            "2024-05-17 00:30:00Z",
            "2024-05-17T00:30:00+01:00",
            "2024-05-17 00:30:00 +0000",
        ] {
            assert!(has_offset(s), "{s}");
        }
        for s in ["2024-05-17", "2024-05-17 00:30:00", "2024-05-17T00:30:00.5"] {
            assert!(!has_offset(s), "{s}");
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
    fn marked_values_are_read_by_the_target() {
        let tz = zone("Asia/Tokyo").unwrap();
        let text: ArrayRef = Arc::new(StringArray::from(vec![
            Some(format!("{MARK}1")),
            Some("kept".to_string()),
            None,
        ]));
        for (to, want) in [
            (DataType::Date32, "1970-01-01"),
            (DataType::Utf8, "1970-01-01 09:00:00.000 +0900"),
            (
                DataType::Timestamp(TimeUnit::Nanosecond, None),
                "1970-01-01 09:00:00.000000001",
            ),
            (ltz_type(), "1970-01-01T00:00:00.000000001Z"),
        ] {
            let out = unmark(&text, &to, tz).unwrap();
            let out = out.as_string::<i32>();
            assert_eq!(out.value(0), want);
            assert_eq!(out.value(1), "kept");
            assert!(out.is_null(2));
        }
    }
}
