//! `DATEADD` and `DATEDIFF` with their other names, `TIMEADD`, `TIMESTAMPADD`,
//! `TIMEDIFF` and `TIMESTAMPDIFF`. Recorded on Snowflake 2026-12-26:
//!
//! - The part is a string or a word, with the names of `DATE_TRUNC` ([`Part`]).
//! - The amount is rounded half away from zero. It has 32 bits for an hour and
//!   more, 64 below.
//! - `DATEADD` gives the type of its value, with scale 9: a `DATE` for a `DATE`
//!   unless the part is below a day, then a `TIMESTAMP_NTZ`, as for a string. A
//!   month is added to the date, whose day is cut to the month's last. A `TIME`
//!   starts again at midnight.
//! - Days and weeks added to a `TIMESTAMP_LTZ` keep the wall clock: the instant
//!   moves by 24 hours each, and then by what the zone's offset has changed.
//!   Months and longer parts are added to the wall clock itself, so the two differ
//!   in a time that the clock skips. A `TIMESTAMP_TZ` keeps its offset.
//! - `DATEDIFF` counts the starts of the part between two values. A week starts as
//!   `WEEK_START` says, whatever the policy. For a day and longer parts each value
//!   counts by its own wall clock, below that both by the first one's offset.
//! - Beside a `TIMESTAMP_LTZ` or `TIMESTAMP_TZ`, a `DATE` or `TIMESTAMP_NTZ` is in
//!   the session's zone. A string is read as the other value's type, and two as
//!   `TIMESTAMP_NTZ`. A `TIME` goes only with a `TIME`.

use crate::typing::TypeOf as _;
use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray, Decimal128Builder, PrimitiveArray};
use arrow::datatypes::{
    ArrowPrimitiveType, DataType, Date32Type, Field, FieldRef, Int16Type, Int64Type,
    Time64NanosecondType, TimeUnit, TimestampNanosecondType,
};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, TypeSignature, Volatility, lit,
};
use snowmock_core::SfError;

use crate::StatementTime;
use crate::date_trunc::{Part, civil_from_days, cut_day, days_from_civil, instant, local};
use crate::detect;
use crate::int_args;
use crate::ltz::{ltz_type, zone};
use crate::mixed_bytes::{invalid_arguments, type_name, type_names};
use crate::now::{NTZ_SCALE, SCALE};
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::variant;
use crate::week::{arity_error, sf};

const DAY: i128 = 86_400_000_000_000;

/// Each function's name, and whether it is a `DATEDIFF`.
const FUNCTIONS: [(&str, bool); 6] = [
    ("dateadd", false),
    ("timeadd", false),
    ("timestampadd", false),
    ("datediff", true),
    ("timediff", true),
    ("timestampdiff", true),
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

/// The kinds of value that have a date or time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Date,
    Time,
    Ntz,
    Ltz,
    Tz,
    /// A string, or a `VARIANT`, which is read like one.
    Text,
}

impl Kind {
    pub(crate) fn of(ty: &DataType) -> Option<Self> {
        Some(match ty {
            DataType::Date32 => Self::Date,
            DataType::Time64(TimeUnit::Nanosecond) => Self::Time,
            DataType::Timestamp(TimeUnit::Nanosecond, None) => Self::Ntz,
            DataType::Timestamp(TimeUnit::Nanosecond, Some(_)) => Self::Ltz,
            ty if is_timestamp_tz(ty) => Self::Tz,
            ty if ty.is_string() || variant::Kind::of(ty) == Some(variant::Kind::Variant) => {
                Self::Text
            }
            _ => return None,
        })
    }

    fn is_zoned(self) -> bool {
        matches!(self, Self::Ltz | Self::Tz)
    }

    /// `value` as this kind.
    fn read(self, value: Expr) -> Result<Expr> {
        let ty = match self {
            Self::Date => DataType::Date32,
            Self::Ntz => DataType::Timestamp(TimeUnit::Nanosecond, None),
            Self::Ltz => ltz_type(),
            Self::Time | Self::Tz | Self::Text => {
                return internal_err!("nothing is read as {self:?}");
            }
        };
        Ok(Expr::Cast(Cast::new(Box::new(value), ty)))
    }
}

/// Whether `part` is one of a time.
fn is_of_time(part: Part) -> bool {
    part.step().is_some()
}

/// Where a part's name in the name of an internal function of Snowflake's is its
/// plural.
fn plural(part: Part) -> String {
    format!("{}S", part.canonical().to_ascii_uppercase())
}

fn compile_error(code: &str, state: &str, message: &str) -> DataFusionError {
    sf(SfError::new(
        code,
        state,
        format!("SQL compilation error: {message}"),
    ))
}

/// Plans the calls of this module's functions.
#[derive(Debug)]
pub(crate) struct Planner {
    add: Arc<ScalarUDF>,
    diff: Arc<ScalarUDF>,
    int_args: int_args::Planner,
}

impl Planner {
    pub(crate) fn new(time: &StatementTime) -> Self {
        let function = |diff| {
            Arc::new(ScalarUDF::from(DateMath {
                diff,
                signature: Signature::any(3, Volatility::Immutable),
                time_zone: time.time_zone.clone(),
                week_start: time.week_start,
            }))
        };
        Self {
            add: function(false),
            diff: function(true),
            int_args: int_args::Planner::new(),
        }
    }

    /// `DATEADD(part, amount, value)`. The function and the part have the names that
    /// errors show.
    pub(crate) fn add(
        &self,
        (function, name, part): (&str, &str, Part),
        amount: &Expr,
        value: &Expr,
        schema: &DFSchema,
    ) -> Result<Expr> {
        let kind = kind_of(value, schema)?;
        if kind == Some(Kind::Time) && !is_of_time(part) {
            return Err(compile_error(
                "002152",
                "22023",
                &format!(
                    "['{name}'] is not a valid date/time component for function {function} and \
                     type TIME(9)."
                ),
            ));
        }
        let value = match kind {
            Some(Kind::Text) => Kind::Ntz.read(value.clone())?,
            Some(Kind::Date) if is_of_time(part) => Kind::Ntz.read(value.clone())?,
            _ => value.clone(),
        };
        let ty = amount.type_of(schema)?;
        let is_variant = variant::Kind::of(&ty) == Some(variant::Kind::Variant);
        let is_number = ty.is_numeric() || ty.is_string() || is_variant;
        if kind.is_none() || !is_number {
            let to = match Kind::of(&value.type_of(schema)?) {
                Some(Kind::Date) => "DATE",
                Some(Kind::Time) => "TIME",
                _ => "TIMESTAMP",
            };
            let function = format!("DATE_ADD{}STO{to}", part.canonical().to_ascii_uppercase());
            let types = [type_name(amount, schema)?, shown_type(&value, schema)?].join(", ");
            return Err(invalid_arguments(&function, &types));
        }
        let wide = part.step().is_some_and(|step| step < 3_600_000_000_000);
        let amount = if is_variant {
            // As a whole number of as many digits as the part's amount has.
            let digits = if wide { 18 } else { 9 };
            let ty = DataType::Decimal128(digits, 0);
            Expr::Cast(Cast::new(Box::new(amount.clone()), ty))
        } else {
            amount.clone()
        };
        let amount = self.int_args.whole(amount, wide)?;
        Ok(self.add.call(vec![value, amount, lit(part.canonical())]))
    }

    fn diff(
        &self,
        (function, name, part): (&str, &str, Part),
        [from, to]: [&Expr; 2],
        schema: &DFSchema,
    ) -> Result<Expr> {
        let types = [from.type_of(schema)?, to.type_of(schema)?];
        let kinds = [Kind::of(&types[0]), Kind::of(&types[1])];
        let [Some(a), Some(b)] = kinds else {
            let of = if kinds.contains(&Some(Kind::Date)) {
                "DATE"
            } else {
                "TIMESTAMP"
            };
            let function = format!("DATE_DIFF{of}IN{}", plural(part));
            return Err(invalid_arguments(
                &function,
                &type_names([from, to], schema)?,
            ));
        };
        let is_time = |kind| kind == Kind::Time;
        if is_time(a) != is_time(b) {
            let types = type_names([from, to], schema)?;
            let types = format!("VARCHAR({}), {types}", name.chars().count());
            return Err(invalid_arguments("DATEDIFF", &types));
        }
        if is_time(a) && !is_of_time(part) {
            return Err(compile_error(
                "002152",
                "22023",
                &format!(
                    "[{name}] is not a valid date/time component for function {function} and type \
                     TIME."
                ),
            ));
        }
        let read = |value: &Expr, kind: Kind, other: Kind| -> Result<Expr> {
            Ok(match (kind, other) {
                (Kind::Text, Kind::Text) => Kind::Ntz.read(value.clone())?,
                // Read by the function, as text with or without an offset.
                (Kind::Text, Kind::Tz) => {
                    Expr::Cast(Cast::new(Box::new(value.clone()), DataType::Utf8))
                }
                (Kind::Text, other) => other.read(value.clone())?,
                (Kind::Ntz, other) if other.is_zoned() => Kind::Ltz.read(value.clone())?,
                // A `DATE` stays one: a day such as 9999-12-31 is no timestamp of
                // nanoseconds.
                _ => value.clone(),
            })
        };
        let (from, to) = (read(from, a, b)?, read(to, b, a)?);
        Ok(self.diff.call(vec![from, to, lit(part.canonical())]))
    }
}

/// The kind of `expr`. Its type would be worked out again for each call inside
/// it, but a sum has the type of the innermost value.
pub(crate) fn kind_of(expr: &Expr, schema: &DFSchema) -> Result<Option<Kind>> {
    let mut value = expr;
    while is_sum(value)
        && let Expr::ScalarFunction(call) = value
        && let Some(inner) = call.args.first()
    {
        value = inner;
    }
    Ok(Kind::of(&value.type_of(schema)?))
}

/// Whether `expr` is a planned `DATEADD`.
fn is_sum(expr: &Expr) -> bool {
    matches!(expr, Expr::ScalarFunction(call)
        if call.func.inner().downcast_ref::<DateMath>().is_some_and(|f| !f.diff))
}

/// How many planned `DATEADD`s there are in `expr`, at any depth.
pub(crate) fn sums(expr: &Expr) -> Result<usize> {
    let mut sums = 0;
    expr.apply(|e| {
        sums += usize::from(is_sum(e));
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(sums)
}

/// The type of a value in the message for one that can't be added to.
fn shown_type(value: &Expr, schema: &DFSchema) -> Result<String> {
    match value {
        Expr::Cast(c)
            if c.field.data_type() == &DataType::Timestamp(TimeUnit::Nanosecond, None) =>
        {
            Ok("TIMESTAMP_NTZ(9)".to_string())
        }
        value => type_name(value, schema),
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let found = FUNCTIONS.iter().find(|f| f.0 == expr.func.name());
        let Some(&(function, is_diff)) = found else {
            return Ok(PlannerResult::Original(expr));
        };
        let function = function.to_ascii_uppercase();
        let [part, first, second] = expr.args.as_slice() else {
            return Err(arity_error(&function, 3, expr.args.len()));
        };
        let null = || Ok(PlannerResult::Planned(lit(ScalarValue::Utf8(None))));
        let name = match part {
            Expr::Literal(value, _) if value.is_null() => return null(),
            Expr::Literal(value, _) if value.try_as_str().flatten().is_some() => {
                value.try_as_str().flatten().unwrap_or_default()
            }
            // A word reaches the engine as a column of that name.
            Expr::Column(column) | Expr::OuterReferenceColumn(_, column) => &column.name,
            other => {
                return Err(compile_error(
                    "002150",
                    "42601",
                    &format!(
                        "Date/time component [{} ]for function {function} needs to be an \
                         identifier or a string literal.",
                        crate::mixed_bytes::written(other)
                    ),
                ));
            }
        };
        let Some(part) = Part::parse(name) else {
            return Err(compile_error(
                "002151",
                "22023",
                &format!("['{name}'] is not a valid date/time component for function {function}."),
            ));
        };
        for value in [first, second] {
            if value.type_of(schema)? == DataType::Null {
                return null();
            }
        }
        let call = (function.as_str(), name, part);
        let planned = if is_diff {
            self.diff(call, [first, second], schema)?
        } else {
            self.add(call, first, second, schema)?
        };
        Ok(PlannerResult::Planned(planned))
    }
}

/// `snowmock_date_add(value, amount, part)`, or `snowmock_date_diff(from, to,
/// part)`, whose arguments the planner has given the types they need.
#[derive(Debug, PartialEq, Eq, Hash)]
struct DateMath {
    diff: bool,
    signature: Signature,
    time_zone: String,
    week_start: u8,
}

/// The digits of the `NUMBER(p,0)` that `DATEDIFF` gives for two values of the
/// types `a` and `b`.
fn precision(a: &DataType, b: &DataType, part: Part) -> u8 {
    use Part::{Hour, Microsecond, Millisecond, Minute, Nanosecond, Second};
    // A `DATE` counts as one only beside another.
    let kind = Kind::of(a).filter(|kind| Kind::of(b) == Some(*kind));
    match (kind, part) {
        (Some(Kind::Time), Hour | Minute | Second | Millisecond) => 9,
        (Some(Kind::Time), _)
        | (Some(Kind::Date), Hour | Minute | Second | Millisecond)
        | (_, Minute | Second) => 18,
        (_, Millisecond | Microsecond | Nanosecond) => 38,
        _ => 9,
    }
}

fn part_of(value: Option<&ScalarValue>) -> Result<Part> {
    let part = value.and_then(|v| v.try_as_str().flatten());
    part.and_then(Part::parse)
        .map_or_else(|| internal_err!("no constant part of a date"), Ok)
}

impl ScalarUDFImpl for DateMath {
    fn name(&self) -> &'static str {
        if self.diff {
            "snowmock_date_diff"
        } else {
            "snowmock_date_add"
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let ([a, b, _], [_, _, part]) = (args.arg_fields, args.scalar_arguments) else {
            return internal_err!("{} takes three arguments", self.name());
        };
        let nullable = a.is_nullable() || b.is_nullable();
        if self.diff {
            let precision = precision(a.data_type(), b.data_type(), part_of(*part)?);
            let ty = DataType::Decimal128(precision, 0);
            return Ok(Arc::new(Field::new(self.name(), ty, nullable)));
        }
        let field = Field::new(self.name(), a.data_type().clone(), nullable);
        let mut entries = BTreeMap::from([(SCALE.to_string(), "9".to_string())]);
        if Kind::of(a.data_type()) == Some(Kind::Ntz) {
            entries.insert(NTZ_SCALE.to_string(), "9".to_string());
        }
        let metadata: FieldMetadata = entries.into();
        Ok(Arc::new(metadata.add_to_field(field)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [a, b, ColumnarValue::Scalar(part)] = args.args.as_slice() else {
            return internal_err!("{} takes a constant part", self.name());
        };
        let part = part_of(Some(part))?;
        let is_scalar = [a, b].iter().all(|v| matches!(v, ColumnarValue::Scalar(_)));
        let rows = if is_scalar { 1 } else { args.number_rows };
        let (a, b) = (a.to_array(rows)?, b.to_array(rows)?);
        let out = if self.diff {
            let ty = args.return_field.data_type();
            self.diff(&a, &b, part, ty)?
        } else {
            self.add(&a, &b, part)?
        };
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

fn out_of_range() -> DataFusionError {
    sf(SfError::not_supported(
        "a date or timestamp out of range after adding to it",
    ))
}

/// Each value of `values` with the amount beside it, by `add`, which gives
/// `None` for a result that can't be held.
fn each<T: ArrowPrimitiveType>(
    values: &ArrayRef,
    amounts: &ArrayRef,
    add: impl Fn(T::Native, i64) -> Option<T::Native>,
) -> Result<PrimitiveArray<T>> {
    let (values, amounts) = (
        values.as_primitive::<T>(),
        amounts.as_primitive::<Int64Type>(),
    );
    values
        .iter()
        .zip(amounts)
        .map(|(value, amount)| {
            let (Some(value), Some(amount)) = (value, amount) else {
                return Ok(None);
            };
            add(value, amount).map(Some).ok_or_else(out_of_range)
        })
        .collect()
}

/// How many months, or else days, `amount` of `part` are. `None` for a part
/// below a day.
fn calendar(part: Part, amount: i64) -> Option<(i64, i64)> {
    Some(match part {
        Part::Year => (amount.checked_mul(12)?, 0),
        Part::Quarter => (amount.checked_mul(3)?, 0),
        Part::Month => (amount, 0),
        Part::Week => (0, amount.checked_mul(7)?),
        Part::Day => (0, amount),
        _ => return None,
    })
}

/// A day since the epoch with months and days added.
fn add_days(day: i64, (months, days): (i64, i64)) -> Option<i64> {
    let mut day = day;
    if months != 0 {
        let (year, month, of_month) = civil_from_days(day);
        let month = year
            .checked_mul(12)?
            .checked_add(month - 1)?
            .checked_add(months)?;
        let (year, month) = (month.div_euclid(12), month.rem_euclid(12) + 1);
        let first = days_from_civil(year, month, 1);
        let next = days_from_civil(year + month / 12, month % 12 + 1, 1);
        day = first + of_month.min(next - first) - 1;
    }
    day.checked_add(days)
}

/// A wall clock, in nanoseconds since the epoch, with `amount` of `part` added.
fn add_wall(wall: i128, part: Part, amount: i64) -> Option<i128> {
    if let Some(step) = part.step() {
        return Some(wall + i128::from(step) * i128::from(amount));
    }
    let day = i64::try_from(wall.div_euclid(DAY)).ok()?;
    let day = add_days(day, calendar(part, amount)?)?;
    Some(i128::from(day) * DAY + wall.rem_euclid(DAY))
}

/// An instant with `amount` of `part` added in `tz`.
fn add_zoned(ns: i64, part: Part, amount: i64, tz: Tz) -> Option<i64> {
    let offset = |at: i64| Some(local(at, Some(&tz))? - i128::from(at));
    let out = match part {
        Part::Year | Part::Quarter | Part::Month => {
            instant(add_wall(local(ns, Some(&tz))?, part, amount)?, Some(&tz))?
        }
        Part::Week | Part::Day => {
            let moved = add_wall(i128::from(ns), part, amount)?;
            moved + offset(ns)? - offset(i64::try_from(moved).ok()?)?
        }
        _ => add_wall(i128::from(ns), part, amount)?,
    };
    i64::try_from(out).ok()
}

/// The place in time of a value: its wall clock and its instant, in nanoseconds
/// since the epoch. They are the same for a value without a zone.
type Moment = (i128, i128);

impl DateMath {
    fn add(&self, values: &ArrayRef, amounts: &ArrayRef, part: Part) -> Result<ArrayRef> {
        Ok(match values.data_type() {
            DataType::Date32 => Arc::new(each::<Date32Type>(values, amounts, |day, n| {
                let day = add_days(i64::from(day), calendar(part, n)?)?;
                i32::try_from(day).ok()
            })?),
            DataType::Time64(TimeUnit::Nanosecond) => {
                Arc::new(each::<Time64NanosecondType>(values, amounts, |time, n| {
                    let time = add_wall(i128::from(time), part, n)?;
                    i64::try_from(time.rem_euclid(DAY)).ok()
                })?)
            }
            DataType::Timestamp(TimeUnit::Nanosecond, None) => {
                Arc::new(each::<TimestampNanosecondType>(
                    values,
                    amounts,
                    |ns, n| i64::try_from(add_wall(i128::from(ns), part, n)?).ok(),
                )?)
            }
            DataType::Timestamp(TimeUnit::Nanosecond, name) => {
                let tz = zone(&self.time_zone)?;
                let out = each::<TimestampNanosecondType>(values, amounts, |ns, n| {
                    add_zoned(ns, part, n, tz)
                })?;
                Arc::new(out.with_timezone_opt(name.clone()))
            }
            ty if is_timestamp_tz(ty) => {
                let moments = self.moments(values, false)?;
                let amounts = amounts.as_primitive::<Int64Type>();
                let mut instants = Vec::with_capacity(moments.len());
                let mut offsets = Vec::with_capacity(moments.len());
                for (moment, amount) in moments.into_iter().zip(amounts) {
                    let (Some((wall, at)), Some(amount)) = (moment, amount) else {
                        instants.push(None);
                        offsets.push(None);
                        continue;
                    };
                    let out = add_wall(wall, part, amount).map(|w| w - (wall - at));
                    let out = out.and_then(|ns| i64::try_from(ns).ok());
                    instants.push(Some(out.ok_or_else(out_of_range)?));
                    offsets.push(i16::try_from((wall - at) / 60_000_000_000).ok());
                }
                timestamp_tz::column(instants, offsets)?
            }
            other => return internal_err!("nothing is added to {other}"),
        })
    }

    /// Where the values are in time; `None` for a NULL. With `zoned`, a `DATE` is
    /// midnight in the session's zone. A string is one beside a `TIMESTAMP_TZ`: a
    /// wall clock in the session's zone unless it has an offset.
    fn moments(&self, values: &ArrayRef, zoned: bool) -> Result<Vec<Option<Moment>>> {
        let plain = |wall: i128| (wall, wall);
        Ok(match values.data_type() {
            DataType::Date32 => {
                let tz = zoned.then(|| zone(&self.time_zone)).transpose()?;
                let moment = |day: i32| {
                    let wall = i128::from(day) * DAY;
                    let at = instant(wall, tz.as_ref()).ok_or_else(out_of_range)?;
                    Ok((wall, at))
                };
                let days = values.as_primitive::<Date32Type>().iter();
                days.map(|v| v.map(moment).transpose())
                    .collect::<Result<_>>()?
            }
            DataType::Time64(TimeUnit::Nanosecond) => values
                .as_primitive::<Time64NanosecondType>()
                .iter()
                .map(|v| v.map(|time| plain(time.into())))
                .collect(),
            DataType::Timestamp(TimeUnit::Nanosecond, None) => values
                .as_primitive::<TimestampNanosecondType>()
                .iter()
                .map(|v| v.map(|ns| plain(ns.into())))
                .collect(),
            DataType::Timestamp(TimeUnit::Nanosecond, Some(_)) => {
                let tz = zone(&self.time_zone)?;
                values
                    .as_primitive::<TimestampNanosecondType>()
                    .iter()
                    .map(|v| {
                        v.map(|ns| match local(ns, Some(&tz)) {
                            Some(wall) => Ok((wall, ns.into())),
                            None => Err(out_of_range()),
                        })
                        .transpose()
                    })
                    .collect::<Result<_>>()?
            }
            ty if is_timestamp_tz(ty) => {
                let values = values.as_struct();
                let instants = values.column(0).as_primitive::<TimestampNanosecondType>();
                let offsets = values.column(1).as_primitive::<Int16Type>();
                (0..values.len())
                    .map(|i| {
                        (values.is_valid(i) && instants.is_valid(i)).then(|| {
                            let at = i128::from(instants.value(i));
                            (at + i128::from(offsets.value(i)) * 60_000_000_000, at)
                        })
                    })
                    .collect()
            }
            DataType::Utf8 => {
                let tz = zone(&self.time_zone)?;
                let moment = |text: &str| {
                    let read = detect::timestamp(text).and_then(|(wall, offset)| {
                        let at = match offset {
                            Some(minutes) => wall - i128::from(minutes) * 60_000_000_000,
                            None => instant(wall, Some(&tz))?,
                        };
                        Some((wall, at))
                    });
                    read.ok_or_else(|| {
                        sf(SfError::new(
                            "100035",
                            "22007",
                            format!("Timestamp '{text}' is not recognized"),
                        ))
                    })
                };
                let texts = values.as_string::<i32>().iter();
                texts
                    .map(|v| v.map(moment).transpose())
                    .collect::<Result<_>>()?
            }
            other => return internal_err!("{other} is no date or time"),
        })
    }

    fn diff(&self, from: &ArrayRef, to: &ArrayRef, part: Part, ty: &DataType) -> Result<ArrayRef> {
        let DataType::Decimal128(precision, scale) = ty else {
            return internal_err!("DATEDIFF gives a number, not {ty}");
        };
        let mut out = Decimal128Builder::new().with_precision_and_scale(*precision, *scale)?;
        let is_zoned = |v: &ArrayRef| Kind::of(v.data_type()).is_some_and(Kind::is_zoned);
        let zoned = is_zoned(from) || is_zoned(to);
        let (from, to) = (self.moments(from, zoned)?, self.moments(to, zoned)?);
        for (from, to) in from.into_iter().zip(to) {
            out.append_option(from.zip(to).map(|(from, to)| self.between(from, to, part)));
        }
        Ok(Arc::new(out.finish()))
    }

    /// How many times `part` starts between two moments.
    fn between(&self, (from, from_at): Moment, (to, to_at): Moment, part: Part) -> i128 {
        if let Some(step) = part.step() {
            let step = i128::from(step);
            // Both at the first one's offset.
            let to = to_at + (from - from_at);
            return to.div_euclid(step) - from.div_euclid(step);
        }
        let place = |wall: i128| {
            // A day of a timestamp or a `DATE` fits.
            let day = i64::try_from(wall.div_euclid(DAY)).unwrap_or(i64::MAX);
            let (year, month, _) = civil_from_days(day);
            match part {
                Part::Year => year,
                Part::Quarter => year * 4 + (month - 1) / 3,
                Part::Month => year * 12 + month,
                // Two starts of a week are whole weeks apart.
                Part::Week => cut_day(day, Part::Week, self.week_start).div_euclid(7),
                _ => day,
            }
        };
        i128::from(place(to) - place(from))
    }
}
