//! Which written `TRY_CAST` Snowflake takes (recorded 2026-12-30, #303, and
//! 2027-01-01, #1716).
//!
//! A text converts to any type that `CAST` gives a text but an `OBJECT`, an `ARRAY`
//! and a `VARIANT`, and an untyped NULL to any type. Another value stays in its
//! type: a `NUMBER` with the same precision and scale, a `BINARY` into one that is
//! no shorter, a `FLOAT`, `BOOLEAN` or `DATE` as it is, and a `VARIANT`, `OBJECT`
//! or `ARRAY` into a `VARIANT` or its own type. Anything else is `001065` where
//! `CAST` would take it, and `001007` where it wouldn't.
//!
//! A `TRY_CAST` to a `VARIANT`, `OBJECT` or `ARRAY` is written by `snowmock-sql` as
//! `snowmock_try_to_semi(x, type)`, which [`Planner`] replaces. The other targets
//! are looked over in the plan ([`check`]), as are the `TRY_TO_…` functions that
//! are a `TRY_CAST` there.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field};
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable as _, LogicalPlan, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, TryCast, Volatility,
};
use snowmock_core::{SfError, SfType};

use crate::instants::Stamp;
use crate::ltz::input_schema;
use crate::typing::TypeOf as _;
use crate::variant::Kind;
use crate::{iff, sf_type_of, sized, stamp_guard, timestamp_scale, timestamp_tz, uuid_type};

/// `TRY_CAST` to a semi-structured type, as `snowmock-sql` writes it.
const TO_SEMI: &str = "snowmock_try_to_semi";

/// The names, for [`Planner`] to replace.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    std::iter::once(ScalarUDF::from(ToSemi {
        signature: Signature::variadic_any(Volatility::Immutable),
    }))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ToSemi {
    signature: Signature,
}

impl ScalarUDFImpl for ToSemi {
    fn name(&self) -> &'static str {
        TO_SEMI
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("{TO_SEMI} is planned as a conversion")
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{TO_SEMI} is planned as a conversion")
    }
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != TO_SEMI {
            return Ok(PlannerResult::Original(expr));
        }
        let mut args = expr.args.into_iter();
        let (Some(value), Some(Expr::Literal(ScalarValue::Utf8(Some(to)), _))) =
            (args.next(), args.next())
        else {
            return internal_err!("{TO_SEMI} takes a value and a type");
        };
        let to = match to.as_str() {
            "VARIANT" => Kind::Variant,
            "OBJECT" => Kind::Object,
            _ => Kind::Array,
        };
        Ok(PlannerResult::Planned(semi(value, to, schema)?))
    }
}

/// `TRY_CAST(value AS to)` for the semi-structured type `to`.
fn semi(value: Expr, to: Kind, schema: &DFSchema) -> Result<Expr> {
    let ty = value.type_of(schema)?;
    let from = Kind::of(&ty);
    let taken = match to {
        Kind::Variant => from.is_some(),
        _ => from == Some(to),
    };
    if ty == DataType::Null || taken {
        return Ok(crate::variant::to_call(to, value));
    }
    // `CAST` makes an `OBJECT` of a `VARIANT` alone, the others of anything.
    if to == Kind::Object && from != Some(Kind::Variant) {
        let written = stamp_guard::source(&value, schema)?;
        return Err(no_conversion(&written, "TO_OBJECT"));
    }
    Err(no_try_cast(
        &iff::type_name(&value, schema)?,
        &to.sf_type().to_string(),
    ))
}

/// `001065`: a conversion that `CAST` makes and `TRY_CAST` doesn't.
fn no_try_cast(from: &str, to: &str) -> DataFusionError {
    refusal(
        "001065",
        &format!("Function TRY_CAST cannot be used with arguments of types {from} and {to}"),
    )
}

/// `001007`: a conversion that `CAST` doesn't make either.
fn no_conversion(value: &str, function: &str) -> DataFusionError {
    refusal(
        "001007",
        &format!("invalid type [TRY_CAST({value})] for parameter '{function}'"),
    )
}

/// `001007` for the cast `cast`, as it is written.
fn refusal_of(cast: &str, function: &str) -> Result<()> {
    Err(refusal(
        "001007",
        &format!("invalid type [{cast}] for parameter '{function}'"),
    ))
}

fn refusal(code: &str, message: &str) -> DataFusionError {
    let message = format!("SQL compilation error:\n{message}");
    DataFusionError::External(Box::new(SfError::new(code, "22023", message)))
}

/// Marks a `TRY_CAST` that snowmock adds for itself, which nobody wrote.
const OWN: &str = "snowmock.own_try_cast";

/// A `TRY_CAST` of `value` to `to` that the rule doesn't look at.
pub(crate) fn own(value: Expr, to: DataType) -> Expr {
    let marks = HashMap::from([(OWN.to_string(), String::new())]);
    let field = Field::new("", to, true).with_metadata(marks);
    Expr::TryCast(TryCast::new_from_field(Box::new(value), Arc::new(field)))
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
        Expr::TryCast(c) if c.field.metadata().contains_key(OWN) => return Ok(None),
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

/// The value and the target of the `CAST` that `e` is, however the rewrite and
/// the planner made it.
fn written_cast(e: &Expr) -> Result<Option<(&Expr, SfType)>> {
    let target = |ty: &DataType| sf_type_of(ty).map_err(|e| DataFusionError::External(Box::new(e)));
    let number = |arg: Option<&Expr>| match arg {
        Some(Expr::Literal(n, _)) => n.to_string().parse::<u32>().ok(),
        _ => None,
    };
    let f = match e {
        Expr::Cast(c) => return Ok(Some((&c.expr, target(c.field.data_type())?))),
        Expr::ScalarFunction(f) => f,
        _ => return Ok(None),
    };
    let (name, Some(value), Some(n)) = (f.func.name(), f.args.first(), number(f.args.get(1)))
    else {
        return Ok(None);
    };
    let is_cast = f.args.get(2) == Some(&datafusion::logical_expr::lit(false));
    Ok(match (name, value) {
        ("snowmock_time_scale", Expr::Cast(c)) => u8::try_from(n)
            .ok()
            .map(|scale| (c.expr.as_ref(), SfType::Time { scale })),
        ("snowmock_cast_binary", value) if is_cast => Some((value, SfType::Binary { length: n })),
        _ => None,
    })
}

/// Fails for a `CAST` of a value that is no text, no timestamp and not semi-structured
/// to a type that Snowflake has no cast to. Those of the other values are refused
/// where they are converted ([`stamp_guard::check_casts`], [`crate::variant`]).
fn refuse_cast(value: &Expr, to: &SfType, schema: &DFSchema) -> Result<()> {
    let ty = value.type_of(schema)?;
    let (Some(source), Some(function)) = (Source::of(&ty), parameter(to)) else {
        return Ok(());
    };
    // The engine's own casts between numbers, booleans and dates are in the plan too
    // (`NOT n` is one), so only these pairs are looked at: a date, a time or bytes from
    // or to another type.
    let odd = |s: Source| matches!(s, Source::Date | Source::Time | Source::Binary);
    let odd_target = matches!(
        to,
        SfType::Date | SfType::Time { .. } | SfType::Binary { .. }
    );
    if matches!(source, Source::Stamp | Source::Semi(_))
        || !(odd(source) || odd_target)
        || source.casts_to(to)
    {
        return Ok(());
    }
    // A `FLOAT` to a timestamp is refused by [`crate::format_funcs`].
    let stamp = matches!(
        to,
        SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } | SfType::TimestampTz { .. }
    );
    if source == Source::Float && stamp {
        return Ok(());
    }
    let written = stamp_guard::source(value, schema)?;
    refusal_of(&format!("CAST({written} AS {to})"), function)
}

/// What a value that isn't a text or an untyped NULL is, for the rule.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Source {
    Number,
    Float,
    Boolean,
    Binary,
    Date,
    Time,
    Stamp,
    Semi(Kind),
}

impl Source {
    fn of(ty: &DataType) -> Option<Self> {
        if uuid_type::is_uuid(ty) {
            return None;
        }
        if Stamp::of(ty).is_some() {
            return Some(Self::Stamp);
        }
        if let Some(kind) = Kind::of(ty) {
            return Some(Self::Semi(kind));
        }
        Some(match ty {
            DataType::Boolean => Self::Boolean,
            DataType::Date32 => Self::Date,
            DataType::Time64(_) => Self::Time,
            DataType::Binary | DataType::LargeBinary | DataType::BinaryView => Self::Binary,
            ty if ty.is_floating() => Self::Float,
            ty if ty.is_numeric() => Self::Number,
            _ => return None,
        })
    }

    /// Whether `CAST` takes this to `to`.
    fn casts_to(self, to: &SfType) -> bool {
        use Source::{Binary, Boolean, Date, Float, Number, Semi, Stamp, Time};
        match to {
            SfType::Varchar { .. } => true,
            _ if self == Semi(Kind::Variant) => true,
            SfType::Number { .. } => matches!(self, Number | Float | Boolean),
            SfType::Float => matches!(self, Number | Float),
            SfType::Boolean => matches!(self, Number | Boolean),
            SfType::Binary { .. } => self == Binary,
            SfType::Date => matches!(self, Date | Stamp),
            SfType::Time { .. } => matches!(self, Time | Stamp),
            SfType::TimestampNtz { .. }
            | SfType::TimestampLtz { .. }
            | SfType::TimestampTz { .. } => matches!(self, Number | Date | Stamp),
            _ => false,
        }
    }
}

/// The parameter that `001007` names for the target `to`.
fn parameter(to: &SfType) -> Option<&'static str> {
    Some(match to {
        SfType::Varchar { .. } => "TO_VARCHAR",
        SfType::Date => "TO_DATE",
        SfType::Time { .. } => "TO_TIME",
        SfType::TimestampNtz { .. } => "TO_TIMESTAMP_NTZ",
        SfType::TimestampLtz { .. } => "TO_TIMESTAMP_LTZ",
        SfType::TimestampTz { .. } => "TO_TIMESTAMP_TZ",
        SfType::Number { .. } => "TO_NUMBER",
        SfType::Float => "TO_DOUBLE",
        SfType::Boolean => "TO_BOOLEAN",
        SfType::Binary { .. } => "TO_BINARY",
        _ => return None,
    })
}

/// Whether the value stays in its type, so that `TRY_CAST` takes it.
fn stays(value: &Expr, source: Source, to: &SfType, schema: &DFSchema) -> Result<bool> {
    Ok(match (source, to) {
        (Source::Number, SfType::Number { .. }) => iff::type_name(value, schema)? == to.to_string(),
        (Source::Binary, SfType::Binary { length }) => value
            .to_field(schema)?
            .1
            .metadata()
            .get(sized::LENGTH)
            .and_then(|own| own.parse::<u32>().ok())
            .is_none_or(|own| own <= *length),
        (Source::Float, SfType::Float)
        | (Source::Boolean, SfType::Boolean)
        | (Source::Date, SfType::Date) => true,
        _ => false,
    })
}

/// A number read as a timestamp keeps its scale, which the message gives: `to` with
/// that of the number type `from`, if it is a timestamp.
fn scaled_as(to: SfType, from: &DataType) -> SfType {
    let scale = match from {
        DataType::Decimal128(_, s) => u8::try_from(*s).unwrap_or(0).min(9),
        _ => 0,
    };
    match to {
        SfType::TimestampNtz { .. } => SfType::TimestampNtz { scale },
        SfType::TimestampLtz { .. } => SfType::TimestampLtz { scale },
        SfType::TimestampTz { .. } => SfType::TimestampTz { scale },
        other => other,
    }
}

/// Fails for a `TRY_CAST` of `value` to `to` that Snowflake doesn't take.
fn refuse(value: &Expr, to: &SfType, schema: &DFSchema) -> Result<()> {
    let ty = value.type_of(schema)?;
    let (Some(source), Some(function)) = (Source::of(&ty), parameter(to)) else {
        return Ok(());
    };
    if stays(value, source, to, schema)? {
        return Ok(());
    }
    if source.casts_to(to) {
        let to = match source {
            Source::Number => scaled_as(*to, &ty),
            _ => *to,
        };
        return Err(no_try_cast(
            &iff::type_name(value, schema)?,
            &to.to_string(),
        ));
    }
    let written = if source == Source::Stamp {
        stamp_guard::written(value, schema)?
    } else {
        stamp_guard::source(value, schema)?
    };
    Err(no_conversion(&written, function))
}

/// Refuses each `TRY_CAST` that Snowflake doesn't take. It comes before the engine
/// adds casts of its own.
pub(crate) fn check(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.apply_with_subqueries(|node| {
        let schema = input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                if let Some((value, to)) = tried(e)? {
                    refuse(value, &to, &schema)?;
                }
                if let Some((value, to)) = written_cast(e)? {
                    refuse_cast(value, &to, &schema)?;
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })
    })?;
    Ok(plan)
}
