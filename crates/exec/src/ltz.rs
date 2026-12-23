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

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;

use arrow::array::timezone::Tz;
use arrow::array::{
    Array, ArrayRef, AsArray, Date32Array, StringArray, Time64NanosecondArray,
    TimestampNanosecondArray,
};
use arrow::compute::kernels::cast_utils::string_to_datetime;
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit, TimestampNanosecondType};
use datafusion::catalog::Session;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::context::QueryPlanner;
use datafusion::logical_expr::expr::{Case, Cast, ScalarFunction};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::simplify::SimplifyContext;
use datafusion::logical_expr::utils::{conjunction, split_conjunction_owned};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, Filter, GroupingSet, LogicalPlan, Operator, Projection,
    ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Subquery, Union,
    Values, Volatility, binary_expr, lit,
};
use datafusion::optimizer::AnalyzerRule;
use datafusion::optimizer::analyzer::type_coercion::TypeCoercion;
use datafusion::optimizer::simplify_expressions::ExprSimplifier;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_planner::{DefaultPhysicalPlanner, PhysicalPlanner};
use snowmock_core::SfError;

use crate::date_trunc::{civil_from_days, instant, local};
use crate::widths::{self, Width};

const DAY: i128 = 86_400_000_000_000;
const SECOND: i128 = 1_000_000_000;

/// The functions to register in every engine session.
pub(crate) fn functions(time_zone: &str) -> Vec<ScalarUDF> {
    [Op::ToLtz, Op::TryToLtz]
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
    let readable;
    let array =
        if is_text(array.data_type()) && matches!(to, DataType::Date32 | DataType::Timestamp(..)) {
            readable = zulu(array)?;
            &readable
        } else {
            array
        };
    let from = array.data_type();
    if !needs_zone(from, to) {
        // The engine casts a `FLOAT` to `BOOLEAN`, but not a `NUMBER`.
        if *to == DataType::Boolean && matches!(from, DataType::Decimal128(..)) {
            let float = cast_with_options(array, &DataType::Float64, &options)?;
            return Ok(cast_with_options(&float, to, &options)?);
        }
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

/// `array`'s strings with no space before a `Z`. A `TIMESTAMP_LTZ` writes
/// one there, which Snowflake reads back and the engine's parser doesn't.
fn zulu(array: &ArrayRef) -> Result<ArrayRef> {
    let options = CastOptions::default();
    let text = cast_with_options(array, &DataType::Utf8, &options)?;
    let utc = zone("UTC")?;
    let out: StringArray = text
        .as_string::<i32>()
        .iter()
        .map(|v| {
            v.map(|v| match v.strip_suffix(" Z") {
                // Only where that makes it readable, so an error shows the
                // text as it is.
                Some(time) => {
                    let joined = format!("{time}Z");
                    match string_to_datetime(&utc, &joined) {
                        Ok(_) => Cow::Owned(joined),
                        Err(_) => Cow::Borrowed(v),
                    }
                }
                None => Cow::Borrowed(v),
            })
        })
        .collect();
    Ok(cast_with_options(&out, array.data_type(), &options)?)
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
fn from_wall(wall: i128, tz: Tz, string: bool) -> Option<i64> {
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

/// The instant `ns` as text a column of type `to` reads.
fn cell_text(ns: i64, to: &DataType, tz: Tz) -> Result<String> {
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
    /// Text made readable as a date or time, see [`zulu`].
    Zulu,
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

impl ScalarUDFImpl for Ltz {
    fn name(&self) -> &str {
        match self.op {
            Op::ToLtz => "snowmock_to_ltz",
            Op::TryToLtz => "snowmock_try_to_ltz",
            Op::Zulu => "snowmock_zulu",
            Op::Cell(_) => "snowmock_ltz_cell",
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
        if self.op == Op::Zulu {
            return Ok(Arc::new(input.as_ref().clone().with_name(self.name())));
        }
        let (ty, try_) = match &self.op {
            Op::Zulu => return internal_err!("handled above"),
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
            Op::Zulu => zulu(&array)?,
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
                    let whole = matches!(array.data_type(), DataType::Decimal128(_, 0));
                    let source = if whole || !try_ && *array.data_type() == DataType::Int64 {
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
    let ns = cast_with_options(
        array,
        &ltz_type(),
        &CastOptions {
            safe: false,
            ..CastOptions::default()
        },
    )?;
    Ok(Arc::new(
        ns.as_primitive::<TimestampNanosecondType>()
            .iter()
            .map(|v| v.map(|v| cell_text(v, to, tz)).transpose())
            .collect::<Result<StringArray>>()?,
    ))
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
/// `time_zone`, the implied ones included. `columns` are the types an
/// `INSERT` writes a `VALUES` list's cells to; a query has none.
pub(crate) fn rewrite(
    plan: LogicalPlan,
    time_zone: &str,
    columns: &[DataType],
) -> Result<LogicalPlan> {
    // A statement without a `TIMESTAMP_LTZ` is left as it is.
    if !mentions_zoned(&plan)? {
        return Ok(plan);
    }
    let Some(marked) = keys_as_positions(plan.clone())? else {
        return Ok(plan);
    };
    // One walk from the leaves up, so that each node sees the types the ones
    // below it have taken.
    let promoted = marked.transform_up_with_subqueries(promote)?;
    // The engine adds its implied casts while it optimizes; add them now.
    let coerced = TypeCoercion::new().analyze(promoted.data, &ConfigOptions::default())?;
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
    // engine folds it into a literal.
    let read = rewritten
        .data
        .transform_up_with_subqueries(|node| read_zulu(node, time_zone))?;
    let read = read.data.transform_up_with_subqueries(positions_as_keys)?;
    let mut computed = 0;
    let rewritten = read
        .data
        .transform_up_with_subqueries(|node| converted_below(node, &mut computed))?;
    // Coercion rebuilds a `UNION`'s columns, so give them their widths again.
    crate::plan_widths::widest(rewritten.data)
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
fn keys_as_positions(plan: LogicalPlan) -> Result<Option<LogicalPlan>> {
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
fn positions_as_keys(node: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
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
/// readable to the engine ([`zulu`]). The engine has optimized the plan by now,
/// implied casts and all, so it simplifies and decorrelates a statement as it
/// would without this: an earlier function call would hide the columns from it.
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
        let read = plan
            .clone()
            .transform_up_with_subqueries(|node| read_zulu(node, &self.time_zone))?;
        DefaultPhysicalPlanner::default()
            .create_physical_plan(&read.data, session)
            .await
    }
}

/// [`ReadZulu`] on one node. A literal stays as it is.
fn read_zulu(node: LogicalPlan, time_zone: &str) -> Result<Transformed<LogicalPlan>> {
    let schema = input_schema(&node)?;
    let wrap = |arg: &mut Expr| -> Result<bool> {
        let read = matches!(arg, Expr::ScalarFunction(f) if f.func.name() == "snowmock_zulu");
        if read || matches!(arg, Expr::Literal(..)) || !is_text(&arg.get_type(&schema)?) {
            return Ok(false);
        }
        let value = std::mem::take(arg);
        *arg = Expr::ScalarFunction(ScalarFunction::new_udf(
            Arc::new(udf(Op::Zulu, time_zone)),
            vec![value],
        ));
        Ok(true)
    };
    let temporal = |ty: &DataType| matches!(ty, DataType::Date32 | DataType::Timestamp(..));
    map_named(node, |e| {
        e.transform_up(|mut e| {
            let changed = match &mut e {
                Expr::Cast(c) if temporal(c.field.data_type()) => wrap(&mut c.expr)?,
                Expr::TryCast(c) if temporal(c.field.data_type()) => wrap(&mut c.expr)?,
                Expr::ScalarFunction(f) if f.func.name() == "to_date" && f.args.len() == 1 => {
                    wrap(&mut f.args[0])?
                }
                _ => false,
            };
            Ok(Transformed::new_transformed(e, changed))
        })
    })
}

/// The engine turns a correlated subquery over an aggregate into a join only
/// when its filter compares columns or casts of them, so a side of an `=` that
/// converts the subquery's values is computed below the filter and compared as a
/// column. The engine's simplifier runs first, so that what it can reduce to
/// such an `=` is one. Only a whole side moves, never part of one: a `CASE`,
/// `IFF`, `OR` or `COALESCE` still decides which rows a conversion inside it
/// reads. The filter's conditions on the subquery alone run first, as the guards
/// of an `AND`. `next` numbers the columns.
fn converted_below(node: LogicalPlan, next: &mut usize) -> Result<Transformed<LogicalPlan>> {
    let LogicalPlan::Filter(filter) = &node else {
        return Ok(Transformed::no(node));
    };
    if !filter.predicate.contains_outer() || !converts(&filter.predicate)? {
        return Ok(Transformed::no(node));
    }
    let context = SimplifyContext::builder()
        .with_schema(Arc::clone(filter.input.schema()))
        .build();
    let predicate = ExprSimplifier::new(context).simplify(filter.predicate.clone())?;
    let (mut outer, own): (Vec<_>, Vec<_>) = split_conjunction_owned(predicate)
        .into_iter()
        .partition(Expr::contains_outer);
    let mut converted = Vec::new();
    for conjunct in &mut outer {
        let Expr::BinaryExpr(equals) = conjunct else {
            continue;
        };
        if equals.op != Operator::Eq {
            continue;
        }
        for side in [&mut equals.left, &mut equals.right] {
            if side.contains_outer() || side.column_refs().is_empty() || !converts(side)? {
                continue;
            }
            let name = format!("__snowmock_ltz_{next}");
            *next += 1;
            let column = Expr::Column(Column::new_unqualified(&name));
            converted.push(std::mem::replace(side.as_mut(), column).alias(name));
        }
    }
    let Some(predicate) = conjunction(outer).filter(|_| !converted.is_empty()) else {
        return Ok(Transformed::no(node));
    };
    let input = match conjunction(own) {
        Some(own) => Arc::new(LogicalPlan::Filter(Filter::try_new(
            own,
            Arc::clone(&filter.input),
        )?)),
        None => Arc::clone(&filter.input),
    };
    let columns: Vec<Expr> = input
        .schema()
        .iter()
        .map(|(qualifier, f)| Expr::Column(Column::new(qualifier.cloned(), f.name())))
        .collect();
    let below = Projection::try_new(columns.iter().cloned().chain(converted).collect(), input)?;
    let filtered = Filter::try_new(predicate, Arc::new(LogicalPlan::Projection(below)))?;
    // The nodes above see the columns they did before.
    Projection::try_new(columns, Arc::new(LogicalPlan::Filter(filtered)))
        .map(|p| Transformed::yes(LogicalPlan::Projection(p)))
}

/// Whether `expr` converts to or from `TIMESTAMP_LTZ`.
fn converts(expr: &Expr) -> Result<bool> {
    expr.exists(|e| {
        Ok(matches!(
            e,
            Expr::ScalarFunction(f)
                if matches!(
                    f.func.name(),
                    "snowmock_ltz_cast" | "snowmock_to_ltz" | "snowmock_try_to_ltz" | "snowmock_zulu"
                )
        ))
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
        .map(|v| v.get_type(schema))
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
    let ty = value.get_type(schema)?;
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
    let (a, b) = (first.get_type(schema)?, second.get_type(schema)?);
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
    // A `DATE` has no fraction digits, so the other branches' scale stands.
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
                        if *f.data_type() == DataType::Date32 {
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

/// An `INSERT ... VALUES` casts each cell to text; a `TIMESTAMP_LTZ` one is
/// written as its column reads it instead.
fn cells_to_text(
    mut values: Values,
    schema: &DFSchema,
    time_zone: &str,
    columns: &[DataType],
) -> Result<Transformed<LogicalPlan>> {
    let mut changed = false;
    for row in &mut values.values {
        for (cell, to) in row.iter_mut().zip(columns) {
            let Expr::Cast(cast) = cell else { continue };
            if is_text(cast.field.data_type()) && zoned(&cast.expr.get_type(schema)?) {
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
        // The engine's `TO_DATE` and `TO_TIME` take the instant's UTC date and
        // time; give them the wall clock.
        Expr::ScalarFunction(mut f)
            if matches!(f.func.name(), "to_date" | "to_time")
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
            assert_eq!(cell_text(1, &to, tz).unwrap(), want);
        }
    }
}
