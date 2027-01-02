//! `TO_CHAR`, `TO_DATE`, `TO_TIME`, `TO_TIMESTAMP` and their variants.
//!
//! The engine has functions with some of these names that read `strftime`
//! patterns. [`Planner`] replaces each call once its arguments have types:
//!
//! - With one argument it is the cast to the function's type, so that both
//!   convert alike.
//! - With a format string, [`Write`] writes a date, time or timestamp and
//!   [`Read`] reads a string ([`crate::formats`]).
//! - A number is a time since 1970 ([`Epoch`]).
//!
//! What each form takes and how it fails was recorded on Snowflake 10.44 on
//! 2026-12-25 (#355).

use crate::argument_types::unread;
use crate::typing::{IsBytes as _, TypeOf as _};
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{
    Array, ArrayRef, AsArray, Date32Array, Decimal128Array, StringArray, Time64NanosecondArray,
};
use arrow::compute::cast;
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Field, FieldRef, Time64NanosecondType, TimeUnit,
};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Cast, TryCast};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, TypeSignature, Volatility, lit,
};
use snowmock_core::{SfError, SfResult, SfType};

use crate::cast::not_recognized;
use crate::date_trunc::local;
use crate::formats::{Format, Written};
use crate::instants::{self, Stamp, at_offset, is_ntz_or_ltz, is_temporal, ltz_type, ntz_type};
use crate::mixed_bytes::{invalid_arguments, type_names};
use crate::now;
use crate::session_formats::{OWN_TEXT, SessionFormats};
use crate::stamp_cast;
use crate::variant::typed::Typed;
use crate::week::{arity_error, sf};
use crate::widths::{self, Width};
use crate::{
    StatementTime, detect, ltz, outer_refs, sized, timestamp_scale, timestamp_tz, variant,
};

const DAY: i128 = 86_400_000_000_000;
const MINUTE: i128 = 60_000_000_000;

/// The names here that write text.
const WRITERS: [&str; 2] = ["to_char", "to_varchar"];

/// What a function converts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    Date,
    Time,
    Ntz,
    Ltz,
    Tz,
}

/// The functions that read a value, and whether they give NULL for a text that
/// is none.
const READERS: [(&str, Target, bool); 14] = [
    ("to_date", Target::Date, false),
    ("date", Target::Date, false),
    ("to_time", Target::Time, false),
    ("time", Target::Time, false),
    ("to_timestamp", Target::Ntz, false),
    ("to_timestamp_ntz", Target::Ntz, false),
    ("to_timestamp_ltz", Target::Ltz, false),
    ("to_timestamp_tz", Target::Tz, false),
    ("try_to_date", Target::Date, true),
    ("try_to_time", Target::Time, true),
    ("try_to_timestamp", Target::Ntz, true),
    ("try_to_timestamp_ntz", Target::Ntz, true),
    ("try_to_timestamp_ltz", Target::Ltz, true),
    ("try_to_timestamp_tz", Target::Tz, true),
];

impl Target {
    /// The function that Snowflake's messages name, whichever was called.
    const fn function(self) -> &'static str {
        match self {
            Self::Date => "TO_DATE",
            Self::Time => "TO_TIME",
            Self::Ntz => "TO_TIMESTAMP_NTZ",
            Self::Ltz => "TO_TIMESTAMP_LTZ",
            Self::Tz => "TO_TIMESTAMP_TZ",
        }
    }

    fn data_type(self) -> DataType {
        match self {
            Self::Date => DataType::Date32,
            Self::Time => DataType::Time64(TimeUnit::Nanosecond),
            Self::Ntz => ntz_type(),
            Self::Ltz => ltz_type(),
            Self::Tz => timestamp_tz::struct_type(),
        }
    }

    /// `value`, of this type, to get this scale from [`with_scales`].
    fn scaled(self, value: Expr, scale: u8) -> Expr {
        let width = match self {
            // Neither has a scale to give.
            Self::Date | Self::Tz => return value,
            Self::Time => Width::Time(scale),
            Self::Ntz => Width::Ntz(scale),
            Self::Ltz => Width::Ltz(scale),
        };
        unscaled(value, width)
    }

    /// The type as Snowflake writes it.
    fn type_name(self, scale: u8) -> String {
        match self {
            Self::Date => "DATE".into(),
            Self::Time => format!("TIME({scale})"),
            Self::Ntz => format!("TIMESTAMP_NTZ({scale})"),
            Self::Ltz => format!("TIMESTAMP_LTZ({scale})"),
            Self::Tz => format!("TIMESTAMP_TZ({scale})"),
        }
    }

    /// The error for a text that doesn't have the format.
    fn unreadable(self, text: &str, format: &str) -> SfError {
        let (code, what) = match self {
            Self::Date => ("100097", "date"),
            Self::Time => ("100136", "time"),
            _ => ("100096", "timestamp"),
        };
        SfError::new(
            code,
            "22007",
            format!("Can't parse '{text}' as {what} with format '{format}'"),
        )
    }
}

/// The functions to register in every engine session. The planner replaces
/// every call.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    let readers = READERS.iter().map(|(name, ..)| *name);
    WRITERS.into_iter().chain(readers).map(|name| {
        ScalarUDF::from(Planned {
            name,
            signature: Signature::one_of(
                vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
                Volatility::Immutable,
            ),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Planned {
    name: &'static str,
    signature: Signature,
}

impl ScalarUDFImpl for Planned {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("{} is planned as another function", self.name)
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is planned as another function", self.name)
    }
}

/// The width that a result gets, as a part of a function's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Scale(Width);

impl std::hash::Hash for Scale {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        format!("{:?}", self.0).hash(state);
    }
}

/// A value whose scale isn't in its field yet. While the engine plans a
/// `VALUES` list, all rows of a column must have the same field metadata, so
/// that a scale there would refuse a `NULL` or a string in another row (#300).
#[derive(Debug, PartialEq, Eq, Hash)]
struct Unscaled {
    width: Scale,
    signature: Signature,
}

const UNSCALED: &str = "snowmock_unscaled";
const EPOCH: &str = "snowmock_epoch";

/// `value`, to get this width from [`with_scales`].
fn unscaled(value: Expr, width: Width) -> Expr {
    let function = ScalarUDF::from(Unscaled {
        width: Scale(width),
        signature: Signature::any(1, Volatility::Immutable),
    });
    function.call(vec![value])
}

/// [`widths::tag`] for a conditional, called while the engine still plans the
/// statement: a `TIMESTAMP_NTZ`, also one beside a `TIMESTAMP_LTZ`, gets its
/// scale from [`with_scales`], for the reason given at [`Unscaled`].
pub(crate) fn tag(udf: &Arc<ScalarUDF>, expr: Expr, width: Option<Width>) -> Expr {
    match width {
        Some(width @ (Width::Ntz(_) | Width::Mixed(_))) => unscaled(expr, width),
        width => widths::tag(udf, expr, width),
    }
}

impl ScalarUDFImpl for Unscaled {
    fn name(&self) -> &'static str {
        UNSCALED
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{UNSCALED} takes one argument");
        };
        let field = Field::new(UNSCALED, input.data_type().clone(), input.is_nullable());
        Ok(Arc::new(field))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.into_iter().next() else {
            return internal_err!("{UNSCALED} takes one argument");
        };
        Ok(value)
    }
}

/// The scale of `expr`, if it waits for one.
pub(crate) fn waiting(expr: &Expr) -> Option<Width> {
    let Expr::ScalarFunction(call) = expr else {
        return None;
    };
    let unscaled = call.func.inner().downcast_ref::<Unscaled>()?;
    Some(unscaled.width.0)
}

/// `plan` with the scales of these functions' results in their fields, but in
/// `VALUES` lists.
pub(crate) fn with_scales(plan: LogicalPlan) -> Result<LogicalPlan> {
    let tag = Arc::new(widths::tag_function());
    rewrite(
        plan,
        true,
        false,
        |e| waiting(e).is_some(),
        |e, _| match (waiting(&e), e) {
            (Some(width), Expr::ScalarFunction(mut call)) => {
                let value = call.args.remove(0);
                Ok(Transformed::yes(widths::tag(&tag, value, Some(width))))
            }
            (_, e) => Ok(Transformed::no(e)),
        },
    )
}

/// `plan` with the number of digits that `FF` writes in each `TO_CHAR`. While
/// a query runs, the result of a `UNION` has the scale of one branch, so this
/// comes after [`crate::plan_widths::widest`], and after [`ltz::rewrite`],
/// which makes a `UNION` with a `TIMESTAMP_LTZ` one.
pub(crate) fn with_fractions(plan: LogicalPlan) -> Result<LogicalPlan> {
    let open = |e: &Expr| {
        let Expr::ScalarFunction(call) = e else {
            return None;
        };
        let write = call.func.inner().downcast_ref::<Write>()?;
        write.scale.is_none().then(|| write.time_zone.clone())
    };
    rewrite(
        plan,
        // Otherwise the scales of set operations would be worked out again.
        false,
        false,
        |e| open(e).is_some(),
        |e, schema| match (open(&e), e) {
            (Some(time_zone), Expr::ScalarFunction(mut call)) => {
                let (_, field) = call.args[0].to_field(schema)?;
                call.func = Arc::new(Write::function(time_zone, Some(scale_of(&field)), false));
                Ok(Transformed::yes(Expr::ScalarFunction(call)))
            }
            (_, e) => Ok(Transformed::no(e)),
        },
    )
}

/// Whether `expr` is a number that was made a timestamp.
fn is_epoch(expr: &Expr) -> bool {
    let of = |expr: &Expr, name: &str| match expr {
        Expr::ScalarFunction(f) if f.func.name() == name => f.args.first().cloned(),
        _ => None,
    };
    of(expr, UNSCALED).is_some_and(|value| of(&value, EPOCH).is_some())
}

/// The cast of a number to a timestamp that `expr` is: the number, the kind of
/// timestamp, and whether it is a `TRY_CAST`.
fn number_cast(expr: &Expr) -> Option<(&Expr, Target, bool)> {
    let of = |ty: &DataType| match Stamp::of(ty)? {
        Stamp::Ntz => Some(Target::Ntz),
        Stamp::Ltz => Some(Target::Ltz),
        Stamp::Tz => None,
    };
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == timestamp_tz::NAME => {
            let [value, _, try_] = f.args.as_slice() else {
                return None;
            };
            Some((value, Target::Tz, *try_ == lit(true)))
        }
        Expr::Cast(c) => {
            let target = of(c.field.data_type())?;
            // The engine plans a 64-bit integer as seconds.
            let value = match c.expr.as_ref() {
                Expr::Cast(inner)
                    if matches!(
                        inner.field.data_type(),
                        DataType::Timestamp(TimeUnit::Second, _)
                    ) =>
                {
                    inner.expr.as_ref()
                }
                value => value,
            };
            Some((value, target, false))
        }
        Expr::TryCast(c) => Some((&c.expr, of(c.field.data_type())?, true)),
        Expr::ScalarFunction(f) => {
            let try_ = match f.func.name() {
                "snowmock_to_ltz" => false,
                "snowmock_try_to_ltz" => true,
                _ => return None,
            };
            Some((f.args.first()?, Target::Ltz, try_))
        }
        _ => None,
    }
}

/// The width that `expr` will have if it is a cast of a number to a timestamp,
/// which [`from_numbers`] replaces only once the statement is planned.
pub(crate) fn number_width(expr: &Expr, schema: &DFSchema) -> Result<Option<Width>> {
    let cast = match expr {
        Expr::ScalarFunction(f) if f.func.name() == timestamp_scale::NAME => f.args.first(),
        expr => Some(expr),
    };
    let Some((value, target, _)) = cast.and_then(number_cast) else {
        return Ok(None);
    };
    // A `TIMESTAMP_TZ` has its scale in its field already.
    if target == Target::Tz {
        return Ok(None);
    }
    let ty = value.type_of(schema)?;
    Ok(is_whole_number(&ty).then(|| {
        let scale = places(&ty).min(9);
        match target {
            Target::Ltz => Width::Ltz(scale),
            _ => Width::Ntz(scale),
        }
    }))
}

/// Whether `ty` is a `NUMBER`, which a cast reads as seconds since 1970.
fn is_whole_number(ty: &DataType) -> bool {
    ty.is_integer() || matches!(ty, DataType::Decimal128(..))
}

/// How many decimal places a number of type `ty` has.
pub(crate) fn places(ty: &DataType) -> u8 {
    match ty {
        DataType::Decimal128(_, scale) => u8::try_from(*scale).unwrap_or(0),
        _ => 0,
    }
}

/// `plan` with each written cast of a number to a timestamp made as
/// `TO_TIMESTAMP` makes it: in seconds, with the number's scale. A `FLOAT` has
/// no such cast, and no number has a `TRY_CAST` (recorded on Snowflake 10.44 on
/// 2026-12-25, #301; for `TIMESTAMP_TZ` on 2026-12-30, #225, where
/// [`crate::stamp_guard::check_casts`] refuses a `FLOAT`). It comes first, as
/// other rewrites add casts that count nanoseconds.
pub(crate) fn from_numbers(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    rewrite(
        plan,
        false,
        true,
        |e| number_cast(e).is_some(),
        |mut e, schema| {
            // A declared scale changes nothing: `5.55::TIMESTAMP_NTZ(1)` has
            // scale 2.
            if let Expr::ScalarFunction(f) = &mut e
                && f.func.name() == timestamp_scale::NAME
                && f.args.first().is_some_and(is_epoch)
            {
                return Ok(Transformed::yes(f.args.swap_remove(0)));
            }
            let Some((value, target, try_)) = number_cast(&e) else {
                return Ok(Transformed::no(e));
            };
            let ty = value.type_of(schema)?;
            if !ty.is_numeric() || (target == Target::Tz && !is_whole_number(&ty)) {
                return Ok(Transformed::no(e));
            }
            if ty.is_floating() && !try_ {
                let message = format!(
                    "SQL compilation error:\ninvalid type [CAST({value} AS {})] for parameter '{}'",
                    target.type_name(9),
                    target.function()
                );
                return Err(sf(SfError::new("001007", "22023", message)));
            }
            let value = value.clone();
            epoch(target, try_, value, None, time_zone, schema).map(Transformed::yes)
        },
    )
}

/// `plan` with `change` made to its expressions, those of `VALUES` lists only
/// `in_lists`, if `concerns` is true for one of them. With `types_change` the
/// nodes above get the new types.
fn rewrite(
    plan: LogicalPlan,
    types_change: bool,
    in_lists: bool,
    concerns: impl Fn(&Expr) -> bool,
    change: impl Fn(Expr, &DFSchema) -> Result<Transformed<Expr>>,
) -> Result<LogicalPlan> {
    let mut any = false;
    plan.apply_with_subqueries(|node| {
        node.apply_expressions(|e| {
            any |= e.exists(|e| Ok(concerns(e)))?;
            Ok(TreeNodeRecursion::Continue)
        })
    })?;
    if !any {
        return Ok(plan);
    }
    // `GROUPING` finds its keys by their expressions.
    let Some(marked) = ltz::keys_as_positions(plan.clone())? else {
        return Ok(plan);
    };
    let changed = outer_refs::transform_up(marked, |node| {
        if !in_lists && matches!(node, LogicalPlan::Values(_)) {
            return Ok(Transformed::no(node));
        }
        let schema = ltz::input_schema(&node)?;
        let node = ltz::map_named(node, |e| e.transform_up(|e| change(e, &schema)))?;
        if types_change {
            node.map_data(LogicalPlan::recompute_schema)
        } else {
            Ok(node)
        }
    })?;
    changed
        .data
        .transform_up_with_subqueries(ltz::positions_as_keys)
        .map(|t| t.data)
}

/// Replaces the calls of these functions.
#[derive(Debug)]
pub(crate) struct Planner {
    time_zone: String,
    formats: SessionFormats,
}

impl Planner {
    pub(crate) fn new(time: &StatementTime) -> Self {
        Self {
            time_zone: time.time_zone.clone(),
            formats: time.formats.clone(),
        }
    }

    /// `TO_CHAR` and `TO_VARCHAR`.
    fn write(&self, name: &str, args: Vec<Expr>, schema: &DFSchema) -> Result<Expr> {
        let name = name.to_ascii_uppercase();
        let got = args.len();
        let mut args = args.into_iter();
        let Some(value) = args.next() else {
            return Err(arity_error(&name, 1, 0));
        };
        let Some(format) = args.next() else {
            let length = i64::from(snowmock_sql::CAST_VARCHAR_LENGTH);
            return Ok(sized::varchar_cast().call(vec![value, lit(length), lit(false)]));
        };
        let ty = value.type_of(schema)?;
        let takes_format = is_temporal(&ty)
            || ty.is_numeric()
            || ty.is_null()
            || ty.is_bytes()
            || timestamp_tz::is_timestamp_tz(&ty);
        if got > 2 || !takes_format {
            return Err(arity_error(&name, if takes_format { 2 } else { 1 }, got));
        }
        if ty.is_bytes() {
            // Here it is named as it is written.
            let format = format_argument(&name, format, schema)?;
            return crate::encodings::binary_text(value, format);
        }
        // Snowflake names `TO_CHAR` for both.
        let format = format_argument("TO_CHAR", format, schema)?;
        if ty.is_numeric() {
            return crate::number_write::call(value, &ty, format);
        }
        if ty.is_null() {
            return Ok(null(&[value, format], DataType::Utf8));
        }
        if let Some(format) = crate::arith::string_literal(&format) {
            writable(format)?;
        }
        let write = Write::function(self.time_zone.clone(), None, false);
        Ok(write.call(vec![value, format]))
    }

    /// The functions that read a value.
    fn read(
        &self,
        name: &str,
        (target, try_): (Target, bool),
        args: Vec<Expr>,
        schema: &DFSchema,
    ) -> Result<Expr> {
        let name = name.to_ascii_uppercase();
        let got = args.len();
        let mut args = args.into_iter();
        let Some(value) = args.next() else {
            return Err(arity_error(&name, 1, 0));
        };
        let ty = value.type_of(schema)?;
        if got == 1
            && matches!(name.as_str(), "DATE" | "TIME")
            && let Some(other) = short_form(target, &value, &ty, schema)?
        {
            return Ok(convert(target, false, other, &self.time_zone));
        }
        let timestamps = matches!(target, Target::Ntz | Target::Ltz | Target::Tz);
        let whole = ty.is_integer() || matches!(ty, DataType::Decimal128(..));
        let second = args.next();
        let takes_second = ty.is_string() || ty.is_null() || (whole && timestamps);
        if got > 2 || (second.is_some() && !takes_second) {
            return Err(arity_error(&name, if takes_second { 2 } else { 1 }, got));
        }
        let fits = match target {
            _ if ty.is_string() || ty.is_null() || ty.is_nested() => true,
            Target::Date => ty == DataType::Date32 || is_ntz_or_ltz(&ty),
            Target::Time => matches!(ty, DataType::Time64(_)) || is_ntz_or_ltz(&ty),
            _ => whole || ty == DataType::Date32 || is_ntz_or_ltz(&ty),
        };
        // A `TRY_` form refuses these as the plain one does (recorded 2027-01-02, #1716).
        let collection = matches!(
            crate::variant::Kind::of(&ty),
            Some(crate::variant::Kind::Array | crate::variant::Kind::Object)
        );
        if !fits || (try_ && collection) {
            let message = format!(
                "SQL compilation error:\ninvalid type [{name}({value})] for parameter '{}'",
                target.function()
            );
            return Err(sf(SfError::new("001007", "22023", message)));
        }
        // Only a `DATE` can be tried as its own type.
        let itself = target == Target::Date && ty == DataType::Date32;
        if try_ && !(ty.is_string() || ty.is_null() || whole || itself) {
            return Err(untried(&value, schema, &target.type_name(9)));
        }
        if whole {
            return epoch(
                target,
                try_,
                value,
                second.as_ref(),
                &self.time_zone,
                schema,
            );
        }
        let Some(format) = second else {
            return Ok(convert(target, try_, value, &self.time_zone));
        };
        let format = format_argument(target.function(), format, schema)?;
        let value = if ty.is_null() {
            null(std::slice::from_ref(&value), DataType::Utf8)
        } else {
            value
        };
        let session = self.formats.input(target).map(str::to_string);
        let source = Source::Statement(session);
        let read = Read::function(target, try_, self.time_zone.clone(), source);
        Ok(target.scaled(read.call(vec![value, format]), 9))
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let name = expr.func.name().to_string();
        let planned = if WRITERS.contains(&name.as_str()) {
            self.write(&name, expr.args, schema)?
        } else if let Some((_, target, try_)) = READERS.iter().find(|f| f.0 == name) {
            self.read(&name, (*target, *try_), expr.args, schema)?
        } else {
            return Ok(PlannerResult::Original(expr));
        };
        Ok(PlannerResult::Planned(planned))
    }
}

/// What `DATE(value)` and `TIME(value)` read, where that isn't the value itself,
/// as it is for `TO_DATE` and `TO_TIME` (recorded 2027-01-01, #1716). `DATE` reads
/// the text of a number or a boolean, so that digits are seconds since 1970.
/// Snowflake reads a number in a `VARIANT` so too; that stays the cast, as the
/// text of a date in one follows the session's output format. `TIME` casts a number, an object or an array as a `VARIANT`, which
/// fails, reads the text of a boolean and takes midnight for a date.
fn short_form(
    target: Target,
    value: &Expr,
    ty: &DataType,
    schema: &DFSchema,
) -> Result<Option<Expr>> {
    let (kind, value_of) = (variant::Kind::of(ty), Box::new(value.clone()));
    let as_text = || Expr::Cast(Cast::new(value_of.clone(), DataType::Utf8));
    let function = if target == Target::Date {
        "DATE"
    } else {
        "TIME"
    };
    if matches!(ty, DataType::Time64(_)) {
        let message =
            "SQL compilation error:\nincompatible types: [TIME(9)] and [TIMESTAMP_LTZ(9)]";
        return Err(sf(SfError::new("001010", "42846", message)));
    }
    let collection = matches!(kind, Some(variant::Kind::Object | variant::Kind::Array));
    if ty.is_bytes() || (collection && target == Target::Date) {
        let types = type_names([value], schema)?;
        return Err(invalid_arguments(function, &types));
    }
    let number = ty.is_integer() || ty.is_floating() || matches!(ty, DataType::Decimal128(..));
    Ok(match target {
        Target::Date if number || *ty == DataType::Boolean => Some(as_text()),
        Target::Time if number || collection => Some(variant::to_variant_call(value.clone())),
        Target::Time if *ty == DataType::Boolean => Some(as_text()),
        Target::Time if *ty == DataType::Date32 => {
            Some(Expr::Cast(Cast::new(value_of, ntz_type())))
        }
        _ => None,
    })
}

/// NULL as `ty`, in place of a call of `args`.
fn null(args: &[Expr], ty: DataType) -> Expr {
    let null = unread(args, ScalarValue::Null);
    Expr::Cast(Cast::new(Box::new(null), ty))
}

/// The format argument of `function`, which must be a string.
fn format_argument(function: &str, format: Expr, schema: &DFSchema) -> Result<Expr> {
    if format.type_of(schema)?.is_string() {
        return Ok(format);
    }
    let message = format!(
        "SQL compilation error:\nFormat argument for function '{function}' needs to be a string"
    );
    Err(sf(SfError::new("001026", "42601", message)))
}

/// Fails for a format that Snowflake writes in a way that isn't understood: it
/// turns `%Y` into `%-y`, and `%Y-%m` into `%-y-03` (recorded).
fn writable(format: &str) -> Result<()> {
    if format.contains('%') {
        return Err(sf(percent(format)));
    }
    Ok(())
}

fn percent(format: &str) -> SfError {
    SfError::not_supported(format!("'%' in the date format '{format}'"))
}

/// The cast that a call with one argument is.
fn convert(target: Target, try_: bool, value: Expr, time_zone: &str) -> Expr {
    let to = |value: Expr| {
        let (value, ty) = (Box::new(value), target.data_type());
        if try_ {
            Expr::TryCast(TryCast::new(value, ty))
        } else {
            Expr::Cast(Cast::new(value, ty))
        }
    };
    let value = match target {
        Target::Date | Target::Time | Target::Ntz => to(value),
        Target::Ltz => ltz::to_ltz(try_, time_zone).call(vec![value]),
        Target::Tz => timestamp_tz::function(time_zone).call(vec![value, lit(9_i64), lit(try_)]),
    };
    target.scaled(value, 9)
}

/// The error for a `TRY_` function over a value that isn't text.
fn untried(value: &Expr, schema: &DFSchema, to: &str) -> DataFusionError {
    let message = crate::iff::type_name(value, schema).map(|from| {
        format!(
            "SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of types \
             {from} and {to}"
        )
    });
    message.map_or_else(
        |e| e,
        |message| sf(SfError::new("001065", "22023", message)),
    )
}

/// A number as seconds since 1970, or as the parts of a second that `scale`
/// says: 3 for milliseconds.
fn epoch(
    target: Target,
    try_: bool,
    value: Expr,
    scale: Option<&Expr>,
    time_zone: &str,
    schema: &DFSchema,
) -> Result<Expr> {
    let function = target.function();
    let places = places(&value.type_of(schema)?);
    let compile = |code: &str, message: String| {
        sf(SfError::new(
            code,
            "22023",
            format!("SQL compilation error:\n{message}"),
        ))
    };
    let unit = match scale {
        None => 0,
        Some(Expr::Literal(scale, _)) => {
            let whole = match scale {
                ScalarValue::Decimal128(Some(n), _, 0) => Some(*n),
                scale if scale.data_type().is_integer() => scale.to_string().parse::<i128>().ok(),
                _ => None,
            };
            let Some(whole) = whole else {
                let message = format!(
                    "argument 2 to function {function} needs to be an integer, found: '{scale}'"
                );
                return Err(compile("001016", message));
            };
            match u8::try_from(whole) {
                Ok(unit) if unit <= 9 => unit,
                _ => {
                    let message =
                        format!("Invalid value [{whole}] for function '{function}' at position 2");
                    return Err(compile("001040", message));
                }
            }
        }
        Some(other) => {
            let message =
                format!("argument 2 to function {function} needs to be constant, found '{other}'");
            return Err(compile("001015", message));
        }
    };
    // Digits after the ninth are cut off (recorded).
    let result = if scale.is_some() { unit } else { places.min(9) };
    if try_ {
        return Err(untried(&value, schema, &target.type_name(result)));
    }
    if scale.is_some() && places > 0 {
        let what = format!("{function} of a number with decimal places and a scale");
        return Err(sf(SfError::not_supported(what)));
    }
    // A `TIMESTAMP_TZ` is the instant with the offset that the session's zone
    // has then, as that of a `TIMESTAMP_LTZ` (recorded, #225).
    let counted = if target == Target::Tz {
        Target::Ltz
    } else {
        target
    };
    let epoch = ScalarUDF::from(Epoch {
        target: counted,
        unit,
        signature: Signature::any(1, Volatility::Immutable),
    });
    let at = epoch.call(vec![value]);
    Ok(if target == Target::Tz {
        let zoned = timestamp_tz::function(time_zone);
        zoned.call(vec![at, lit(i64::from(result)), lit(false)])
    } else {
        target.scaled(at, result)
    })
}

/// Each argument as an array of the rows, and whether all are constants.
fn arrays(args: &ScalarFunctionArgs) -> Result<(Vec<ArrayRef>, bool)> {
    let constant = args
        .args
        .iter()
        .all(|a| matches!(a, ColumnarValue::Scalar(_)));
    let rows = if constant { 1 } else { args.number_rows };
    let arrays = args.args.iter().map(|a| a.to_array(rows));
    Ok((arrays.collect::<Result<_>>()?, constant))
}

fn result(array: &ArrayRef, constant: bool) -> Result<ColumnarValue> {
    Ok(if constant {
        ColumnarValue::Scalar(ScalarValue::try_from_array(array, 0)?)
    } else {
        ColumnarValue::Array(Arc::clone(array))
    })
}

/// The last format read, as a column usually has one.
struct Formats(Option<(String, Format)>);

impl Formats {
    fn get(&mut self, format: &str) -> &Format {
        let known = self.0.take().filter(|(known, _)| known == format);
        let entry = known.unwrap_or_else(|| (format.to_string(), Format::new(format)));
        &self.0.insert(entry).1
    }
}

/// `value`, a date, time or timestamp, as text in `format`, which the session
/// has for its type.
pub(crate) fn write_call(
    value: Expr,
    schema: &DFSchema,
    time_zone: &str,
    format: &str,
) -> Result<Expr> {
    let (_, field) = value.to_field(schema)?;
    let write = Write::function(time_zone.to_string(), Some(scale_of(&field)), true);
    Ok(write.call(vec![value, lit(format)]))
}

/// The same for the values of a column.
pub(crate) fn write_column(
    array: &ArrayRef,
    field: &Field,
    tz: Tz,
    format: &str,
) -> Result<ArrayRef> {
    writable(format)?;
    let format = Format::new(format);
    let texts = written(array, tz, scale_of(field))?;
    let texts = texts.iter().map(|v| v.as_ref().map(|v| format.write(v)));
    Ok(Arc::new(texts.collect::<StringArray>()))
}

/// `text` as a `target`, read in `format`, which the session has for it.
pub(crate) fn read_call(
    text: Expr,
    target: Target,
    try_: bool,
    time_zone: &str,
    format: &str,
) -> Expr {
    let read = Read::function(target, try_, time_zone.to_string(), Source::Session);
    read.call(vec![text, lit(format)])
}

/// What `text` names in the session's `format`, as text that snowmock writes
/// for itself ([`OWN_TEXT`]).
pub(crate) fn own_text(target: Target, text: &str, format: &str) -> Option<String> {
    let (wall, offset) = target.implied(text, format, &mut Formats(None))?;
    let form = match target {
        Target::Date => "YYYY-MM-DD",
        Target::Time => "HH24:MI:SS.FF9",
        _ => "YYYY-MM-DD HH24:MI:SS.FF9",
    };
    let mut out = format!(
        "{OWN_TEXT}{}",
        Format::new(form).write(&on_clock(wall, 0, 9))
    );
    if let (Target::Ntz | Target::Ltz | Target::Tz, Some(minutes)) = (target, offset) {
        let sign = if minutes < 0 { '-' } else { '+' };
        let minutes = minutes.unsigned_abs();
        let (hours, minutes) = (minutes / 60, minutes % 60);
        out = format!("{out} {sign}{hours:02}:{minutes:02}");
    }
    Some(out)
}

/// The same for the values of a column.
pub(crate) fn read_column(
    array: &ArrayRef,
    target: Target,
    tz: Tz,
    format: &str,
) -> Result<ArrayRef> {
    let texts = cast(array, &DataType::Utf8)?;
    let mut formats = Formats(None);
    let moments = texts
        .as_string::<i32>()
        .iter()
        .map(|text| {
            text.map(|text| {
                target
                    .implied(text, format, &mut formats)
                    .ok_or_else(|| sf(target.unrecognized(text)))
            })
            .transpose()
        })
        .collect::<Result<Vec<_>>>()?;
    target.array(&moments, tz, false)
}

/// `TO_CHAR(<date, time or timestamp>, <format>)`.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Write {
    time_zone: String,
    /// The value's scale, once [`with_fractions`] knows it.
    scale: Option<u8>,
    /// Whether it stands for a cast, in the session's format.
    cast: bool,
    signature: Signature,
}

impl Write {
    fn function(time_zone: String, scale: Option<u8>, cast: bool) -> ScalarUDF {
        ScalarUDF::from(Self {
            time_zone,
            scale,
            cast,
            signature: Signature::any(2, Volatility::Immutable),
        })
    }
}

/// `field`, with the metadata of the value if the function stands for a `cast`:
/// the engine's cast keeps it, and the nodes above were planned with that.
fn as_cast(field: Field, cast: bool, args: &ReturnFieldArgs) -> FieldRef {
    match args.arg_fields.first() {
        Some(input) if cast => Arc::new(field.with_metadata(input.metadata().clone())),
        _ => Arc::new(field),
    }
}

/// How many digits the fraction of a value in `field` has.
pub(crate) fn scale_of(field: &Field) -> u8 {
    let ty = if timestamp_tz::is_timestamp_tz(field.data_type()) {
        Ok(SfType::TimestampTz { scale: 9 })
    } else {
        crate::sf_type_of(field.data_type())
    };
    match ty.map(|ty| now::with_scale(ty, field)) {
        Ok(
            SfType::Time { scale }
            | SfType::TimestampNtz { scale }
            | SfType::TimestampLtz { scale }
            | SfType::TimestampTz { scale },
        ) => scale,
        _ => 0,
    }
}

/// `nanos` since 1970 on a clock that is `offset` minutes ahead of UTC.
fn on_clock(nanos: i128, offset: i32, scale: u8) -> Written {
    Written {
        days: i64::try_from(nanos.div_euclid(DAY)).unwrap_or(0),
        nanos: i64::try_from(nanos.rem_euclid(DAY)).unwrap_or(0),
        offset,
        scale,
    }
}

/// `value` in `format`, where `FF` has `scale` digits.
pub(crate) fn write_typed(value: &Typed, format: &str, scale: u8) -> SfResult<String> {
    if format.contains('%') {
        return Err(percent(format));
    }
    let minutes = |n: i16| i128::from(n) * MINUTE;
    let (wall, offset) = match value {
        Typed::Date(days) => (i128::from(*days) * DAY, 0),
        Typed::Time(nanos, _) => (i128::from(*nanos), 0),
        Typed::Ntz(nanos, _) => (*nanos, 0),
        Typed::Ltz(instant, seconds, _) => (
            *instant + i128::from(*seconds) * 1_000_000_000,
            seconds / 60,
        ),
        Typed::Tz(instant, offset, _) => (*instant + minutes(*offset), i32::from(*offset)),
        Typed::Binary(_) | Typed::Uuid(_) => return Ok(value.text()),
    };
    Ok(Format::new(format).write(&on_clock(wall, offset, scale)))
}

/// The values of `array` to write, with wall clocks in `tz`.
fn written(array: &ArrayRef, tz: Tz, scale: u8) -> Result<Vec<Option<Written>>> {
    Ok(match array.data_type() {
        DataType::Date32 => array
            .as_primitive::<Date32Type>()
            .iter()
            .map(|v| v.map(|days| on_clock(i128::from(days) * DAY, 0, scale)))
            .collect(),
        DataType::Time64(_) => cast(array, &DataType::Time64(TimeUnit::Nanosecond))?
            .as_primitive::<Time64NanosecondType>()
            .iter()
            .map(|v| v.map(|nanos| on_clock(nanos.into(), 0, scale)))
            .collect(),
        // The engine has timestamps in other units.
        DataType::Timestamp(unit, zone) if *unit != TimeUnit::Nanosecond => {
            let held = if zone.is_some() {
                ltz_type()
            } else {
                ntz_type()
            };
            return written(&stamp_cast::cast(array, &held, true)?, tz, scale);
        }
        ty => match Stamp::of(ty) {
            Some(Stamp::Ntz) => instants::values(array)?
                .map(|v| v.map(|wall| on_clock(wall, 0, scale)))
                .collect(),
            Some(Stamp::Ltz) => {
                let zoned = |at: i128| {
                    let wall = local(at, Some(&tz))?;
                    let offset = i32::try_from((wall - at) / MINUTE).ok()?;
                    Some(on_clock(wall, offset, scale))
                };
                instants::values(array)?
                    .map(|v| v.map(|at| zoned(at).ok_or(())).transpose())
                    .collect::<Result<_, ()>>()
                    .or_else(|()| internal_err!("no wall clock for a timestamp"))?
            }
            Some(Stamp::Tz) => instants::zoned(array)?
                .map(|v| {
                    v.map(|(at, minutes)| on_clock(at_offset(at, minutes), minutes.into(), scale))
                })
                .collect(),
            None => return internal_err!("TO_CHAR of {ty} with a format"),
        },
    })
}

impl ScalarUDFImpl for Write {
    fn name(&self) -> &'static str {
        "to_char"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        let field = Field::new(self.name(), DataType::Utf8, nullable);
        Ok(as_cast(field, self.cast, &args))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let field = args.arg_fields.first();
        let scale = self.scale.or_else(|| field.map(|field| scale_of(field)));
        let scale = scale.unwrap_or(0);
        let (arrays, constant) = arrays(&args)?;
        let [values, texts] = arrays.as_slice() else {
            return internal_err!("TO_CHAR takes a value and a format here");
        };
        let texts = cast(texts, &DataType::Utf8)?;
        let mut formats = Formats(None);
        let out = written(values, ltz::zone(&self.time_zone)?, scale)?
            .iter()
            .zip(texts.as_string::<i32>())
            .map(|(value, format)| {
                let (Some(value), Some(format)) = (value, format) else {
                    return Ok(None);
                };
                writable(format)?;
                Ok(Some(formats.get(format).write(value)))
            })
            .collect::<Result<StringArray>>()?;
        result(&(Arc::new(out) as ArrayRef), constant)
    }
}

/// Where the format of a [`Read`] comes from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Source {
    /// The statement. `AUTO` there also reads the session's format, if any.
    Statement(Option<String>),
    /// The session: the statement has a cast.
    Session,
}

/// `TO_DATE(<text>, <format>)` and the like.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Read {
    target: Target,
    try_: bool,
    time_zone: String,
    source: Source,
    signature: Signature,
}

/// What a text names: the wall clock in nanoseconds since 1970, and the minutes
/// east of UTC if it names an offset.
type Moment = (i128, Option<i32>);

impl Read {
    fn function(target: Target, try_: bool, time_zone: String, source: Source) -> ScalarUDF {
        ScalarUDF::from(Self {
            target,
            try_,
            time_zone,
            source,
            signature: Signature::any(2, Volatility::Immutable),
        })
    }

    fn moment(&self, text: &str, format: &str, formats: &mut Formats) -> Option<Moment> {
        match &self.source {
            Source::Session => self.target.implied(text, format, formats),
            Source::Statement(session) if format.eq_ignore_ascii_case("auto") => {
                let session = || formatted(text, session.as_deref()?, formats);
                self.target.detected(text).or_else(session)
            }
            Source::Statement(_) => formatted(text, format, formats),
        }
    }
}

/// What `text` names in `format`.
fn formatted(text: &str, format: &str, formats: &mut Formats) -> Option<Moment> {
    let moment = formats.get(format).parse(text)?;
    let wall = i128::from(moment.days) * DAY + i128::from(moment.nanos);
    Some((wall, moment.offset))
}

impl Target {
    /// What `text` names in the forms that are read without a format.
    fn detected(self, text: &str) -> Option<Moment> {
        match self {
            Self::Date => detect::date(text).map(|days| (i128::from(days) * DAY, None)),
            Self::Time => detect::time(text).map(|nanos| (nanos.into(), None)),
            _ => detect::timestamp(text),
        }
    }

    /// What `text` names in the session's `format`.
    fn implied(self, text: &str, format: &str, formats: &mut Formats) -> Option<Moment> {
        if text.starts_with(OWN_TEXT) {
            return self.detected(text);
        }
        formatted(text.trim(), format, formats)
    }

    /// The error for a text that a cast doesn't read.
    fn unrecognized(self, text: &str) -> SfError {
        let (code, what) = match self {
            Self::Date => ("100040", "Date"),
            Self::Time => ("100108", "Time"),
            _ => ("100035", "Timestamp"),
        };
        not_recognized(code, what, text)
    }

    /// `moments` as values of this kind, with wall clocks in `tz`.
    fn array(self, moments: &[Option<Moment>], tz: Tz, try_: bool) -> Result<ArrayRef> {
        // What can't be held is NULL for a `TRY_` function.
        let held = |at: Option<i128>| match at.filter(|at| instants::fits(*at)) {
            None if !try_ => Err(ltz::overflow()),
            at => Ok(at),
        };
        let zoned = |(wall, offset): Moment| match offset {
            // A wall clock in the session's zone.
            None => {
                let value = timestamp_tz::zoned_wall(wall, tz, true);
                let at = held(value.map(|(at, _)| at))?;
                Ok(at.zip(value.map(|(_, offset)| offset)))
            }
            Some(minutes) => {
                let at = held(Some(wall - i128::from(minutes) * MINUTE))?;
                Ok(at.zip(i16::try_from(minutes).ok()))
            }
        };
        let moments = moments.iter().copied();
        Ok(match self {
            Target::Date => Arc::new(
                moments
                    .map(|v| v.and_then(|(wall, _)| i32::try_from(wall.div_euclid(DAY)).ok()))
                    .collect::<Date32Array>(),
            ),
            Target::Time => Arc::new(
                moments
                    .map(|v| v.and_then(|(wall, _)| i64::try_from(wall.rem_euclid(DAY)).ok()))
                    .collect::<Time64NanosecondArray>(),
            ),
            Target::Ntz => {
                let out = moments.map(|v| v.map_or(Ok(None), |(wall, _)| held(Some(wall))));
                instants::column(false, out, ltz::overflow)?
            }
            Target::Ltz => {
                let at = |(wall, offset): Moment| match offset {
                    None => ltz::from_wall(wall, tz, true),
                    Some(minutes) => Some(wall - i128::from(minutes) * MINUTE),
                };
                let out = moments.map(|v| v.map_or(Ok(None), |moment| held(at(moment))));
                instants::column(true, out, ltz::overflow)?
            }
            Target::Tz => {
                let out = moments.map(|v| v.map_or(Ok(None), zoned));
                instants::zoned_column(out, ltz::overflow)?
            }
        })
    }
}

/// The names of [`Read`], of one that fails for a text it can't read and of one that gives
/// NULL for it.
pub(crate) const READ: &str = "snowmock_read_format";
pub(crate) const TRY_READ: &str = "snowmock_try_read_format";

/// `func` with NULL in place of an error, if it is a [`Read`] that fails. The formats and
/// the time zone are the same.
pub(crate) fn tried(func: &ScalarUDF) -> Option<ScalarUDF> {
    let read = func.inner().downcast_ref::<Read>()?;
    if read.try_ {
        return None;
    }
    let (time_zone, source) = (read.time_zone.clone(), read.source.clone());
    Some(Read::function(read.target, true, time_zone, source))
}

impl ScalarUDFImpl for Read {
    fn name(&self) -> &'static str {
        if self.try_ { TRY_READ } else { READ }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = self.try_ || args.arg_fields.iter().any(|f| f.is_nullable());
        let field = Field::new(self.name(), self.target.data_type(), nullable);
        Ok(as_cast(field, self.source == Source::Session, &args))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let (arrays, constant) = arrays(&args)?;
        let [texts, patterns] = arrays.as_slice() else {
            return internal_err!("{} takes a text and a format", self.name());
        };
        let texts = cast(texts, &DataType::Utf8)?;
        let patterns = cast(patterns, &DataType::Utf8)?;
        let mut formats = Formats(None);
        let moments = texts
            .as_string::<i32>()
            .iter()
            .zip(patterns.as_string::<i32>())
            .map(|(text, format)| {
                let (Some(text), Some(format)) = (text, format) else {
                    return Ok(None);
                };
                match self.moment(text, format, &mut formats) {
                    None if !self.try_ => Err(sf(match self.source {
                        Source::Session => self.target.unrecognized(text),
                        Source::Statement(_) => self.target.unreadable(text, format),
                    })),
                    moment => Ok(moment),
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let tz = ltz::zone(&self.time_zone)?;
        result(&self.target.array(&moments, tz, self.try_)?, constant)
    }
}

/// `TO_TIMESTAMP(<number>)`, in units of `10^-unit` seconds.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Epoch {
    target: Target,
    unit: u8,
    signature: Signature,
}

impl ScalarUDFImpl for Epoch {
    fn name(&self) -> &'static str {
        EPOCH
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        let field = Field::new(self.name(), self.target.data_type(), nullable);
        Ok(Arc::new(field))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let (arrays, constant) = arrays(&args)?;
        let [numbers] = arrays.as_slice() else {
            return internal_err!("{} takes a number", self.name());
        };
        let numbers: Decimal128Array = match numbers.data_type() {
            DataType::Decimal128(..) => numbers.as_primitive::<Decimal128Type>().clone(),
            _ => cast(numbers, &DataType::Decimal128(38, 0))?
                .as_primitive::<Decimal128Type>()
                .clone(),
        };
        let places = u32::try_from(numbers.scale()).unwrap_or(0) + u32::from(self.unit);
        let factor = 10_i128.pow(9_u32.saturating_sub(places));
        let excess = 10_i128.pow(places.saturating_sub(9));
        let nanos = |n: i128| (n / excess).checked_mul(factor).ok_or_else(ltz::overflow);
        let out = numbers.iter().map(|n| n.map(nanos).transpose());
        let out = instants::column(self.target == Target::Ltz, out, ltz::overflow)?;
        result(&out, constant)
    }
}
