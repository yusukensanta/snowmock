//! What a statement may do with a timestamp, now that the engine holds one as bytes of a
//! fixed size ([`crate::instants`], ADR 0016).
//!
//! The engine doesn't know them as timestamps. So this says for it:
//!
//! - which functions read a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` as text ([`Planner`]): those
//!   that the engine would cast one of its own timestamps to text for, as `MD5` and
//!   `REGEXP_COUNT`. Snowflake reads them so too (recorded 2026-12-27). A `TIMESTAMP_TZ`
//!   has a list of its own ([`crate::tz_compare`]);
//! - that there is no cast to a `NUMBER`, a `FLOAT`, a `BOOLEAN` or a `BINARY`
//!   ([`check_casts`]), which is `001007` (recorded 2026-12-27);
//! - that nothing takes one for a `BINARY`, or a `BINARY` for one ([`Rule`]). The engine casts bytes of a fixed
//!   size to one by itself, and a function for bytes would answer for them.

use std::sync::Arc;

use arrow::array::{AsArray as _, Decimal128Array};
use arrow::datatypes::{DataType, Date32Type, Field, FieldRef, IntervalUnit, TimeUnit};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{
    AggregateFunction, Cast, ScalarFunction, TryCast, WindowFunction,
};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::type_coercion::functions::fields_with_udf;
use datafusion::logical_expr::{
    ColumnarValue, Expr, LogicalPlan, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowFunctionDefinition,
};
use datafusion::optimizer::AnalyzerRule;
use snowmock_core::{SfError, SfType};
use snowmock_sql::CAST_BINARY_LENGTH;

use crate::instants::{self, Stamp, engines_type};
use crate::ltz::{self, STAMP_CAST, input_schema, map_named};
use crate::typing::{IsBytes as _, TypeOf as _};
use crate::{mixed_bytes, sf_type_of, sized, timestamp_scale, timestamp_tz};

/// Casts the timestamps that a function reads as text.
#[derive(Debug)]
pub(crate) struct Planner;

/// Whether argument `at` of `function` is text, for those that the engine only knows once the
/// numbers beside it are whole ([`crate::int_args`]). What any other one doesn't take, it
/// says when it gets it.
fn reads_text(function: &str, at: usize) -> bool {
    match function {
        "left" | "right" | "repeat" => at == 0,
        "lpad" | "rpad" => at == 0 || at == 2,
        "position" => at < 2,
        "replace" => true,
        _ => false,
    }
}

/// Casts each timestamp among `args` to text where the engine would for `func`.
fn as_texts(func: &ScalarUDF, args: &mut [Expr], schema: &DFSchema) {
    let mut any = false;
    let mut fields: Vec<FieldRef> = Vec::with_capacity(args.len());
    for arg in args.iter() {
        // The part of a date is written as a column that there isn't.
        let Ok(ty) = arg.type_of(schema) else {
            return;
        };
        let own = engines_type(&ty);
        any |= own.is_some();
        fields.push(Arc::new(Field::new("", own.unwrap_or(ty), true)));
    }
    if !any {
        return;
    }
    let read = fields_with_udf(&fields, func).ok();
    for (at, (arg, given)) in args.iter_mut().zip(&fields).enumerate() {
        let timestamp = matches!(given.data_type(), DataType::Timestamp(..));
        let as_text = match &read {
            Some(read) => read.get(at).is_some_and(|f| f.data_type().is_string()),
            None => reads_text(func.name(), at),
        };
        if timestamp && as_text {
            let value = Box::new(std::mem::take(arg));
            *arg = Expr::Cast(Cast::new(value, DataType::Utf8));
        }
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        // One that gives its arguments back has their type.
        if !TAKES.contains(&expr.func.name()) {
            as_texts(expr.func.as_ref(), &mut expr.args, schema);
        }
        Ok(PlannerResult::Original(expr))
    }
}

/// The functions that conversions to a timestamp are in a plan.
const CONVERSIONS: [&str; 6] = [
    timestamp_scale::NAME,
    timestamp_tz::NAME,
    "snowmock_to_ltz",
    "snowmock_ltz_cast",
    "snowmock_width",
    STAMP_CAST,
];

/// `value`, a timestamp, as an error writes it: a conversion is a call of `TO_TIMESTAMP_…`.
fn written(value: &Expr, schema: &DFSchema) -> Result<String> {
    let mut read = value;
    loop {
        read = match read {
            Expr::ScalarFunction(f) if CONVERSIONS.contains(&f.func.name()) => {
                match f.args.first() {
                    Some(first) => first,
                    None => break,
                }
            }
            Expr::Cast(c) => &c.expr,
            _ => break,
        };
    }
    let mut inner = mixed_bytes::written(read);
    if !matches!(read, Expr::Column(_) | Expr::Literal(..)) {
        inner = inner.to_ascii_uppercase();
    }
    if std::ptr::eq(read, value) {
        return Ok(inner);
    }
    let function = match Stamp::of(&value.type_of(schema)?) {
        Some(Stamp::Ntz) => "TO_TIMESTAMP_NTZ",
        Some(Stamp::Ltz) => "TO_TIMESTAMP_LTZ",
        _ => "TO_TIMESTAMP_TZ",
    };
    Ok(format!("{function}({inner})"))
}

/// Refuses a cast of a `BOOLEAN`, `TIME` or `FLOAT` to `TIMESTAMP_TZ`, the
/// call `cast` here, as Snowflake does (recorded 2026-12-30, #225).
fn refuse_zoned(cast: &ScalarFunction, schema: &DFSchema) -> Result<()> {
    let [value, scale, try_] = cast.args.as_slice() else {
        return Ok(());
    };
    let ty = value.type_of(schema)?;
    if !(ty == DataType::Boolean || ty.is_floating() || matches!(ty, DataType::Time64(_))) {
        return Ok(());
    }
    let value = source(value, schema)?;
    let written = if *try_ == datafusion::logical_expr::lit(true) {
        format!("TRY_CAST({value})")
    } else {
        let Expr::Literal(scale, _) = scale else {
            return internal_err!("{} takes a constant scale", timestamp_tz::NAME);
        };
        format!("CAST({value} AS TIMESTAMP_TZ({scale}))")
    };
    let message =
        format!("SQL compilation error:\ninvalid type [{written}] for parameter 'TO_TIMESTAMP_TZ'");
    let error = SfError::new("001007", "22023", message);
    Err(DataFusionError::External(Box::new(error)))
}

/// `value` as that error writes it: Snowflake names a cast to `TIME` or `FLOAT`
/// after its function.
fn source(value: &Expr, schema: &DFSchema) -> Result<String> {
    let function = match value {
        // The scale that a cast to `TIME` adds is no part of what is written.
        Expr::ScalarFunction(f) if f.func.name() == "snowmock_time_scale" => {
            return f.args.first().map_or_else(
                || internal_err!("snowmock_time_scale takes two arguments"),
                |inner| source(inner, schema),
            );
        }
        Expr::Cast(c) => match c.field.data_type() {
            DataType::Time64(_) => Some(("TO_TIME", c.expr.as_ref())),
            DataType::Date32 if c.expr.type_of(schema)? != DataType::Date32 => {
                Some(("TO_DATE", c.expr.as_ref()))
            }
            ty if ty.is_floating() => Some(("TO_DOUBLE", c.expr.as_ref())),
            // `TRUE::BOOLEAN` is `TRUE`.
            ty if *ty == c.expr.type_of(schema)? => return source(&c.expr, schema),
            _ => None,
        },
        _ => None,
    };
    Ok(match function {
        Some((name, inner)) => format!("{name}({})", source(inner, schema)?),
        None if matches!(value, Expr::Column(_) | Expr::Literal(..)) => mixed_bytes::written(value),
        // As a function's name is written.
        None => mixed_bytes::written(value).to_ascii_uppercase(),
    })
}

/// The value and the target of the `TRY_CAST` that `e` is, however the rewrite
/// and the planner made it.
fn tried(e: &Expr) -> Result<Option<(&Expr, SfType)>> {
    let target = |ty: &DataType| sf_type_of(ty).map_err(|e| DataFusionError::External(Box::new(e)));
    let number = |arg: Option<&Expr>| match arg {
        Some(Expr::Literal(n, _)) => n.to_string().parse::<u32>().ok(),
        _ => None,
    };
    let is = |arg: Option<&Expr>| arg == Some(&datafusion::logical_expr::lit(true));
    let f = match e {
        Expr::TryCast(c) => return Ok(Some((&c.expr, target(c.field.data_type())?))),
        Expr::ScalarFunction(f) => f,
        _ => return Ok(None),
    };
    let (name, Some(value), n) = (f.func.name(), f.args.first(), number(f.args.get(1))) else {
        return Ok(None);
    };
    let scale = n.and_then(|n| u8::try_from(n).ok()).unwrap_or(9);
    // The value under the cast inside a function that gives it its scale.
    let under = || match value {
        Expr::TryCast(c) => Some(c.expr.as_ref()),
        Expr::ScalarFunction(f) if f.func.name() == "snowmock_try_to_ltz" => f.args.first(),
        _ => None,
    };
    Ok(match name {
        "snowmock_time_scale" => under().map(|v| (v, SfType::Time { scale })),
        timestamp_scale::NAME if is(f.args.get(2)) => {
            under().map(|v| (v, SfType::TimestampLtz { scale }))
        }
        timestamp_scale::NAME => under().map(|v| (v, SfType::TimestampNtz { scale })),
        timestamp_tz::NAME if is(f.args.get(2)) => Some((value, SfType::TimestampTz { scale })),
        "snowmock_cast_varchar" if is(f.args.get(2)) => {
            n.map(|length| (value, SfType::Varchar { length }))
        }
        "snowmock_cast_binary" if is(f.args.get(2)) => {
            n.map(|length| (value, SfType::Binary { length }))
        }
        _ => None,
    })
}

/// Fails for a `TRY_CAST` of the date, time or timestamp `value` to `to`. Only
/// a `DATE` to `DATE` runs on Snowflake (recorded 2026-12-30, #303): a target
/// that `CAST` would take is `001065`, any other `001007`.
fn refuse_try_cast(value: &Expr, to: SfType, schema: &DFSchema) -> Result<()> {
    let ty = value.type_of(schema)?;
    let stamp = Stamp::of(&ty).is_some();
    let (date, time) = (ty == DataType::Date32, matches!(ty, DataType::Time64(_)));
    if !(stamp || date || time) || (date && to == SfType::Date) {
        return Ok(());
    }
    let (function, castable) = match to {
        SfType::Varchar { .. } => ("TO_VARCHAR", true),
        SfType::Date => ("TO_DATE", stamp),
        SfType::Time { .. } => ("TO_TIME", stamp || time),
        SfType::TimestampNtz { .. } => ("TO_TIMESTAMP_NTZ", stamp || date),
        SfType::TimestampLtz { .. } => ("TO_TIMESTAMP_LTZ", stamp || date),
        SfType::TimestampTz { .. } => ("TO_TIMESTAMP_TZ", stamp || date),
        SfType::Number { .. } => ("TO_NUMBER", false),
        SfType::Float => ("TO_DOUBLE", false),
        SfType::Boolean => ("TO_BOOLEAN", false),
        SfType::Binary { .. } => ("TO_BINARY", false),
        _ => return Ok(()),
    };
    let (code, message) = if castable {
        let from = crate::iff::type_name(value, schema)?;
        let message =
            format!("Function TRY_CAST cannot be used with arguments of types {from} and {to}");
        ("001065", message)
    } else {
        let value = if stamp {
            written(value, schema)?
        } else {
            source(value, schema)?
        };
        let message = format!("invalid type [TRY_CAST({value})] for parameter '{function}'");
        ("001007", message)
    };
    let error = SfError::new(code, "22023", format!("SQL compilation error:\n{message}"));
    Err(DataFusionError::External(Box::new(error)))
}

/// Refuses each written `TRY_CAST` of a date, time or timestamp. It comes
/// before the engine adds casts of its own.
pub(crate) fn check_try_casts(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.apply_with_subqueries(|node| {
        let schema = input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                if let Some((value, to)) = tried(e)? {
                    refuse_try_cast(value, to, &schema)?;
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })
    })?;
    Ok(plan)
}

/// Refuses each written cast of a timestamp to a type that Snowflake has no cast to.
/// It comes before the engine adds casts of its own.
pub(crate) fn check_casts(plan: LogicalPlan) -> Result<LogicalPlan> {
    let binary = sized::binary_cast();
    plan.apply_with_subqueries(|node| {
        let schema = input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                if let Expr::ScalarFunction(f) = e
                    && f.func.name() == timestamp_tz::NAME
                {
                    refuse_zoned(f, &schema)?;
                    return Ok(TreeNodeRecursion::Continue);
                }
                let (value, to, try_) = match e {
                    Expr::Cast(c) => (c.expr.as_ref(), c.field.data_type().clone(), false),
                    Expr::TryCast(c) => (c.expr.as_ref(), c.field.data_type().clone(), true),
                    Expr::ScalarFunction(f) if f.func.name() == binary.name() => {
                        let [value, _, try_] = f.args.as_slice() else {
                            return Ok(TreeNodeRecursion::Continue);
                        };
                        let try_ = *try_ == datafusion::logical_expr::lit(true);
                        (value, DataType::Binary, try_)
                    }
                    _ => return Ok(TreeNodeRecursion::Continue),
                };
                let function = match &to {
                    DataType::Boolean => "TO_BOOLEAN",
                    ty if ty.is_floating() => "TO_DOUBLE",
                    ty if ty.is_numeric() => "TO_NUMBER",
                    ty if ty.is_bytes() => "TO_BINARY",
                    _ => return Ok(TreeNodeRecursion::Continue),
                };
                if Stamp::of(&value.type_of(&schema)?).is_none() {
                    return Ok(TreeNodeRecursion::Continue);
                }
                let written = written(value, &schema)?;
                let cast = if try_ {
                    format!("TRY_CAST({written})")
                } else {
                    let to = match sf_type_of(&to) {
                        Ok(SfType::Binary { .. }) => format!("BINARY({CAST_BINARY_LENGTH})"),
                        Ok(to) => to.to_string(),
                        Err(e) => return Err(DataFusionError::External(Box::new(e))),
                    };
                    format!("CAST({written} AS {to})")
                };
                let message = format!(
                    "SQL compilation error:\ninvalid type [{cast}] for parameter '{function}'"
                );
                let error = SfError::new("001007", "22023", message);
                Err(DataFusionError::External(Box::new(error)))
            })
        })
    })?;
    Ok(plan)
}

/// `plan` with the key of each `RANGE` window whose frame is an interval as something the
/// engine can subtract one from. For a frame of days and times that is the nanoseconds of
/// each timestamp, which hold every year (#1193). A frame with months or years needs the
/// engine's own timestamp, which ends in 2262. It comes after a `TIMESTAMP_TZ` key is made
/// its instant.
///
/// A `DATE` key is counted too where an interval has a time, as its midnight:
/// the engine would drop all but the days of the interval (#1418, recorded
/// 2026-12-30).
pub(crate) fn range_keys(plan: LogicalPlan) -> Result<LogicalPlan> {
    let offset = |bound: &WindowFrameBound| match bound {
        WindowFrameBound::Preceding(v) | WindowFrameBound::Following(v) => !v.is_null(),
        WindowFrameBound::CurrentRow => false,
    };
    plan.transform_up_with_subqueries(|node| {
        let LogicalPlan::Window(_) = &node else {
            return Ok(Transformed::no(node));
        };
        let schema = input_schema(&node)?;
        // The windows of a node share their sort key, so they count alike.
        let mut all_counted = true;
        let mut timed = false;
        node.apply_expressions(|e| {
            e.apply(|e| {
                if let Expr::WindowFunction(call) = e
                    && let frame = &call.params.window_frame
                    && frame.units == WindowFrameUnits::Range
                {
                    all_counted &= counted(&frame.start_bound).is_some()
                        && counted(&frame.end_bound).is_some();
                    timed |= has_time(&frame.start_bound) || has_time(&frame.end_bound);
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })?;
        map_named(node, |e| {
            e.transform_up(|mut e| {
                let mut changed = false;
                if let Expr::WindowFunction(call) = &mut e
                    && let frame = &call.params.window_frame
                    && frame.units == WindowFrameUnits::Range
                    && (offset(&frame.start_bound) || offset(&frame.end_bound))
                {
                    let counted = counted(&frame.start_bound)
                        .zip(counted(&frame.end_bound))
                        .filter(|_| all_counted);
                    for key in &mut call.params.order_by {
                        let ty = key.expr.type_of(&schema)?;
                        let own = engines_type(&ty);
                        let date = ty == DataType::Date32 && timed;
                        if own.is_none() && !date {
                            continue;
                        }
                        let value = std::mem::take(&mut key.expr);
                        key.expr = if let Some((start, end)) = &counted {
                            let frame = &call.params.window_frame;
                            call.params.window_frame =
                                WindowFrame::new_bounds(frame.units, start.clone(), end.clone());
                            ScalarUDF::new_from_impl(Nanoseconds::new()).call(vec![value])
                        } else if let Some(own) = own {
                            ltz::plain(value, own)
                        } else if counted.is_some() {
                            value
                        } else {
                            // Beside a frame of months: timestamps of whole
                            // seconds take the time, and hold every date.
                            let seconds = DataType::Timestamp(TimeUnit::Second, None);
                            Expr::Cast(Cast::new(Box::new(value), seconds))
                        };
                        changed = true;
                    }
                }
                Ok(Transformed::new_transformed(e, changed))
            })
        })
    })
    .map(|t| t.data)
}

/// The nanoseconds of a day.
const DAY: i128 = 86_400_000_000_000;

/// The type of a count of nanoseconds: whole, and wide enough for every timestamp.
const NANOSECONDS: DataType = DataType::Decimal128(38, 0);

/// Whether the interval of `bound` has a part below a day.
fn has_time(bound: &WindowFrameBound) -> bool {
    let (WindowFrameBound::Preceding(v) | WindowFrameBound::Following(v)) = bound else {
        return false;
    };
    let interval = DataType::Interval(IntervalUnit::MonthDayNano);
    matches!(
        v.cast_to(&interval),
        Ok(ScalarValue::IntervalMonthDayNano(Some(i))) if i.nanoseconds != 0
    )
}

/// `bound` in nanoseconds, if its interval has no months: those aren't of one length.
fn counted(bound: &WindowFrameBound) -> Option<WindowFrameBound> {
    let count = |value: &ScalarValue| {
        if value.is_null() {
            return Some(ScalarValue::Decimal128(None, 38, 0));
        }
        let interval = value
            .cast_to(&DataType::Interval(IntervalUnit::MonthDayNano))
            .ok()?;
        let ScalarValue::IntervalMonthDayNano(Some(interval)) = interval else {
            return None;
        };
        let nanos = i128::from(interval.days) * DAY + i128::from(interval.nanoseconds);
        (interval.months == 0).then_some(ScalarValue::Decimal128(Some(nanos), 38, 0))
    };
    Some(match bound {
        WindowFrameBound::Preceding(v) => WindowFrameBound::Preceding(count(v)?),
        WindowFrameBound::Following(v) => WindowFrameBound::Following(count(v)?),
        WindowFrameBound::CurrentRow => WindowFrameBound::CurrentRow,
    })
}

/// The nanoseconds since 1970 of a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ`, or of
/// the midnight of a `DATE`.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Nanoseconds {
    signature: Signature,
}

impl Nanoseconds {
    fn new() -> Self {
        Self {
            signature: Signature::any(1, Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for Nanoseconds {
    fn name(&self) -> &'static str {
        "snowmock_nanoseconds"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _args: &[DataType]) -> Result<DataType> {
        Ok(NANOSECONDS)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one value", self.name());
        };
        let array = value.to_array(args.number_rows)?;
        let out: Decimal128Array = match array.as_primitive_opt::<Date32Type>() {
            Some(days) => days
                .iter()
                .map(|day| day.map(|day| i128::from(day) * DAY))
                .collect(),
            None => instants::values(&array)?.collect(),
        };
        Ok(ColumnarValue::Array(Arc::new(
            out.with_data_type(NANOSECONDS),
        )))
    }
}

/// Refuses what would take a timestamp for a `BINARY`.
#[derive(Debug)]
pub(crate) struct Rule;

impl AnalyzerRule for Rule {
    /// After the engine has added its casts, and before it computes constants.
    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.apply_with_subqueries(|node| {
            let schema = input_schema(node)?;
            node.apply_expressions(|expr| {
                expr.apply(|e| {
                    check(e, &schema)?;
                    Ok(TreeNodeRecursion::Continue)
                })
            })
        })?;
        Ok(plan)
    }

    fn name(&self) -> &'static str {
        "snowmock_stamp_guard"
    }
}

/// The functions that give an argument back as it is, or only compare, order or count
/// it: `named_struct` and `struct` hold the rows that are compared, and
/// `snowmock_nullable` and `snowmock_width` pass a value on.
const GIVES_BACK: [&str; 24] = [
    "any_value",
    "approx_count_distinct",
    "coalesce",
    "conditional_change_event",
    "count",
    "first_value",
    "greatest",
    "nvl",
    "lag",
    "last_value",
    "lead",
    "least",
    "max",
    "max_by",
    "min",
    "min_by",
    "mode",
    "named_struct",
    "nth_value",
    "nullif",
    "nvl2",
    "snowmock_nullable",
    "snowmock_width",
    "struct",
];

/// Whether `ty` is that of a difference of two timestamps. The engine counts in seconds
/// for a date and a number, which is read as what it is.
pub(crate) fn is_difference(ty: &DataType) -> bool {
    matches!(ty, DataType::Duration(TimeUnit::Nanosecond))
}

/// snowmock has no interval type, so the difference of two timestamps is the
/// engine's own, which no result can have and which reads as something else
/// than on Snowflake (#1281).
fn refused_difference(ty: &DataType) -> Result<()> {
    Err(DataFusionError::External(Box::new(SfError::not_supported(
        format!("result type {ty}"),
    ))))
}

fn check(expr: &Expr, schema: &DFSchema) -> Result<()> {
    let refused = |what: String| {
        Err(DataFusionError::External(Box::new(SfError::not_supported(
            &what,
        ))))
    };
    let (name, args) = match expr {
        Expr::Cast(Cast { expr, field }) | Expr::TryCast(TryCast { expr, field }) => {
            let to = field.data_type();
            let bytes = to.is_bytes() || matches!(to, DataType::FixedSizeBinary(_));
            let from = expr.type_of(schema)?;
            if is_difference(&from) && from != *to {
                return refused_difference(&from);
            }
            if bytes && from != *to && Stamp::of(&from).is_some() && Stamp::of(to).is_none() {
                return refused("a timestamp in place of a BINARY".into());
            }
            // Arrow has this cast too.
            let stamped = matches!(Stamp::of(to), Some(Stamp::Ntz | Stamp::Ltz));
            let from_bytes = from.is_bytes()
                || matches!(from, DataType::FixedSizeBinary(_)) && Stamp::of(&from).is_none();
            if stamped && from_bytes && from != *to {
                return refused("a BINARY in place of a timestamp".into());
            }
            return Ok(());
        }
        Expr::ScalarFunction(ScalarFunction { func, args }) => (func.name(), args),
        Expr::AggregateFunction(AggregateFunction { func, params }) => (func.name(), &params.args),
        Expr::WindowFunction(call) => {
            let WindowFunction { fun, params } = call.as_ref();
            match fun {
                WindowFunctionDefinition::AggregateUDF(f) => (f.name(), &params.args),
                WindowFunctionDefinition::WindowUDF(f) => (f.name(), &params.args),
            }
        }
        _ => return Ok(()),
    };
    // A function gives back a difference of timestamps at most; one that reads
    // it would read the engine's text or its nanoseconds.
    if !GIVES_BACK.contains(&name) {
        // A `LISTAGG` writes its first two arguments and only orders by those
        // behind its third.
        let read = if name == "snowmock_listagg" {
            args.get(..2).unwrap_or(args)
        } else {
            args
        };
        for arg in read {
            let ty = arg.type_of(schema)?;
            if is_difference(&ty) {
                return refused_difference(&ty);
            }
        }
    }
    if name.starts_with("snowmock_") || TAKES.contains(&name) {
        return Ok(());
    }
    for arg in args {
        if matches!(
            Stamp::of(&arg.type_of(schema)?),
            Some(Stamp::Ntz | Stamp::Ltz)
        ) {
            return refused(format!("{} of a timestamp", name.to_uppercase()));
        }
    }
    Ok(())
}

/// The functions that take a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` as it is, beside those with
/// a name of snowmock's own. The engine compares, groups and gives back the bytes, and the
/// others are snowmock's functions of Snowflake's names, which know the type. A new one
/// belongs here after a test that it does.
const TAKES: [&str; 43] = [
    "any_value",
    "approx_count_distinct",
    "coalesce",
    "conditional_change_event",
    "convert_timezone",
    "count",
    "hash",
    "hash_agg",
    "date_part",
    "day",
    "dayofweek",
    "dayofweekiso",
    "dayofyear",
    "first_value",
    "greatest",
    "hour",
    "lag",
    "last_value",
    "lead",
    "least",
    "max",
    "max_by",
    "min",
    "min_by",
    "minute",
    "mode",
    "month",
    "named_struct",
    "nth_value",
    "nullif",
    "nvl",
    "nvl2",
    "quarter",
    "second",
    "struct",
    "to_binary",
    "to_char",
    "try_to_binary",
    "week",
    "weekiso",
    "year",
    "yearofweek",
    "yearofweekiso",
];

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;

    use datafusion::common::ScalarValue;
    use datafusion::logical_expr::lit;
    use snowmock_core::Timestamp;
    use snowmock_storage::PartitionStore;

    use super::*;
    use crate::instants::{self, ltz_type, ntz_type};
    use crate::{StatementTime, context};

    /// Arrow has a cast in each direction.
    #[test]
    fn no_cast_makes_a_timestamp_of_bytes_or_bytes_of_one() {
        let schema = DFSchema::empty();
        let cast = |value: ScalarValue, to: DataType| {
            let cast = Cast::new(Box::new(lit(value)), to);
            check(&Expr::Cast(cast), &schema)
        };
        for (size, stamp) in [(16, ntz_type()), (17, ltz_type())] {
            let ltz = size == 17;
            let one = instants::scalar(ltz, Some(1)).unwrap();
            let bytes = ScalarValue::Binary(Some(vec![0x80; size]));
            assert!(cast(bytes, stamp.clone()).is_err(), "{stamp}");
            assert!(cast(one.clone(), DataType::Binary).is_err(), "{stamp}");
            let other = if ltz { ntz_type() } else { ltz_type() };
            assert!(cast(one.clone(), stamp).is_ok() && cast(one, other).is_ok());
            assert!(cast(ScalarValue::Null, ntz_type()).is_ok());
        }
    }

    /// snowmock's own functions are not in [`TAKES`], so none of them may give the bytes:
    /// each is called with a timestamp at each place, alone and beside usual arguments.
    /// About half refuse one or only stand for something while a statement is planned; the
    /// tests of whole statements see these.
    #[tokio::test]
    async fn no_function_of_snowmock_gives_the_bytes_of_a_timestamp() {
        let store = PartitionStore::in_memory();
        let time = StatementTime::from(Timestamp::from_micros(0));
        let ctx = context(&store, &[], &Arc::default(), &time).unwrap();
        let functions: HashMap<_, _> = ctx.state().scalar_functions().clone();
        let own = functions
            .iter()
            .filter(|(name, _)| name.starts_with("snowmock_"))
            // These make the key that a value is compared or counted by, which isn't shown.
            .filter(|(name, _)| {
                !["snowmock_variant_key", "snowmock_variant_count_key"].contains(&name.as_str())
            });
        let mut own: Vec<_> = own.collect();
        own.sort_by_key(|(name, _)| *name);
        let stamps = [false, true].map(|ltz| {
            let value = instants::scalar(ltz, Some(1_704_164_645_987_654_321)).unwrap();
            let bytes = match &value {
                ScalarValue::FixedSizeBinary(_, Some(bytes)) => bytes[..16].to_vec(),
                other => panic!("{other}"),
            };
            (value, bytes)
        });
        let text = |s: &str| ScalarValue::from(s);
        let others = [
            text("day"),
            text("UTC"),
            text("YYYY"),
            ScalarValue::Int64(Some(3)),
            ScalarValue::Boolean(Some(false)),
        ];
        let (mut answers, mut takers) = (0, 0);
        for (name, function) in own {
            let mut answered = false;
            for (stamp, bytes) in &stamps {
                let mut calls = vec![vec![stamp.clone()]];
                for a in others.iter().chain([stamp]) {
                    calls.push(vec![stamp.clone(), a.clone()]);
                    calls.push(vec![a.clone(), stamp.clone()]);
                    for b in others.iter().chain([stamp]) {
                        calls.push(vec![stamp.clone(), a.clone(), b.clone()]);
                        calls.push(vec![a.clone(), stamp.clone(), b.clone()]);
                        calls.push(vec![a.clone(), b.clone(), stamp.clone()]);
                    }
                }
                for call in calls {
                    let args = call.iter().cloned().map(lit).collect();
                    let result = ctx.read_empty().unwrap();
                    let Ok(result) = result.select([function.call(args).alias("x")]) else {
                        continue;
                    };
                    // Without its planner one can get a type that it panics for.
                    let Ok(Ok(batches)) = tokio::spawn(result.collect()).await else {
                        continue;
                    };
                    answers += 1;
                    answered = true;
                    let column = batches[0].column(0);
                    // One that gives a timestamp gives its type with it.
                    if matches!(Stamp::of(column.data_type()), Some(Stamp::Ntz | Stamp::Ltz)) {
                        continue;
                    }
                    let shown = format!("{:?}", ScalarValue::try_from_array(column, 0).unwrap());
                    let hex = snowmock_core::civil::hex_text(bytes).to_lowercase();
                    let list: Vec<_> = bytes.iter().map(ToString::to_string).collect();
                    // As text, and as Rust writes a list of bytes.
                    for raw in [hex, list.join(","), list.join(", ")] {
                        let shown = shown.to_lowercase();
                        assert!(!shown.contains(&raw), "{name}{call:?}: {shown}");
                    }
                }
            }
            takers += usize::from(answered);
        }
        // It did call them.
        assert!(takers > 10 && answers > 200, "{takers} {answers}");
    }
}
