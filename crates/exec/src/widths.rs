//! The length or scale of a result that comes from one of several branches.
//!
//! A string or binary value's length, and a `TIME` or `TIMESTAMP_LTZ` value's
//! scale, ride in field metadata ([`crate::sized`], [`crate::now`]); a table
//! column carries its declared one ([`declared`]). Where a result is one of
//! several branches (a `UNION`, `INTERSECT` or `EXCEPT` column, a `CASE`,
//! `IFF`, `COALESCE`, `NVL`, `NVL2`, a `LAG` or `LEAD` with a default),
//! Snowflake gives it the longest length or the largest scale of the branches
//! (recorded in #177 and #191). The engine instead keeps one branch's
//! metadata or none, so it could report a type narrower than the values.
//!
//! [`Width`] is what one branch contributes, [`widest`] the result's, and
//! [`tag`] the engine function that gives an expression that result. A
//! branch's width is its type as snowmock would report it alone, so one
//! without metadata counts as its type's default (`TIME(9)`, an unsized
//! `VARCHAR`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::Transformed;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, lit,
};
use snowmock_core::SfType;

use crate::instants::{is_ltz, is_ntz};
use crate::typing::IsBytes as _;
use crate::{literal, now, sized};

/// What one branch contributes to the result's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Width {
    /// An untyped `NULL`.
    Null,
    /// Text of this length.
    Text(u32),
    /// Bytes of this length.
    Binary(u32),
    /// A `TIME` of this scale.
    Time(u8),
    /// A `TIMESTAMP_LTZ` or a `TIMESTAMP_TZ` of this scale.
    Ltz(u8),
    /// A `TIMESTAMP_NTZ` of this scale.
    Ntz(u8),
    /// A `TIMESTAMP_LTZ` of this scale that some branches give as a
    /// `TIMESTAMP_NTZ`. The engine casts them later, or in an `INTERSECT` or
    /// `EXCEPT` keeps the left type.
    Mixed(u8),
    /// A `DATE`, which has neither, and beside a timestamp takes its scale.
    Date,
    /// A type with neither.
    Other,
}

/// How `NULL` branches count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    /// `CASE`, `IFF`, `COALESCE`, `NVL`, `NVL2`: a `NULL` beside text makes it
    /// `VARCHAR(134217728)`, beside anything else it doesn't count, and only
    /// `NULL`s give `VARCHAR(0)`.
    Conditional,
    /// `UNION`, `INTERSECT`, `EXCEPT`, `LAG` and `LEAD`: a `NULL` branch
    /// doesn't count. A `NULL` that `LAG` or `LEAD` has as a written default
    /// counts as in a conditional.
    Union,
}

/// The length of text beside a `NULL` branch of a conditional.
const TEXT_BESIDE_NULL: u32 = snowmock_sql::CAST_VARCHAR_LENGTH;

impl Width {
    /// The width of a value in `field`.
    pub(crate) fn of_field(field: &Field) -> Self {
        if field.data_type().is_null() {
            return Self::Null;
        }
        let Ok(ty) = crate::sf_type_of(field.data_type()) else {
            return Self::Other;
        };
        match sized::with_length(now::with_scale(ty, field), field) {
            SfType::Varchar { length } => Self::Text(length),
            SfType::Binary { length } => Self::Binary(length),
            SfType::Time { scale } => Self::Time(scale),
            SfType::TimestampLtz { scale } | SfType::TimestampTz { scale } => Self::Ltz(scale),
            SfType::TimestampNtz { scale } => Self::Ntz(scale),
            SfType::Date => Self::Date,
            _ => Self::Other,
        }
    }

    /// The width of `expr`, planned over `schema`. A string or binary literal
    /// has its own length, which it carries only once the plan is finished
    /// ([`literal::with_lengths`]).
    pub(crate) fn of_expr(expr: &Expr, schema: &DFSchema) -> Result<Self> {
        if let Some(width) = crate::format_funcs::waiting(expr) {
            return Ok(width);
        }
        if let Some(width) = crate::format_funcs::number_width(expr, schema)? {
            return Ok(width);
        }
        if let Expr::Literal(value, None) = expr {
            if value.is_null() && value.data_type().is_null() {
                return Ok(Self::Null);
            }
            match (literal::length(value), value.data_type()) {
                (Some(n), DataType::Binary | DataType::LargeBinary | DataType::BinaryView) => {
                    return Ok(Self::Binary(u32::try_from(n).unwrap_or(u32::MAX)));
                }
                (Some(n), _) => return Ok(Self::Text(u32::try_from(n).unwrap_or(u32::MAX))),
                (None, _) => {}
            }
        }
        let (_, field) = expr.to_field(schema)?;
        Ok(Self::of_field(&field))
    }
}

/// The result's width, when every branch is `NULL` or of one kind; `None`
/// otherwise (the engine's type then stands, without a length or scale).
pub(crate) fn widest(branches: &[Width], rule: Rule) -> Option<Width> {
    let mut kind: Option<Width> = None;
    let mut null = false;
    for branch in branches {
        kind = match (kind, *branch) {
            (_, Width::Other) => return None,
            (k, Width::Null) => {
                null = true;
                k
            }
            (None, w) => Some(w),
            (Some(Width::Text(a)), Width::Text(b)) => Some(Width::Text(a.max(b))),
            (Some(Width::Binary(a)), Width::Binary(b)) => Some(Width::Binary(a.max(b))),
            (Some(Width::Time(a)), Width::Time(b)) => Some(Width::Time(a.max(b))),
            (Some(Width::Ltz(a)), Width::Ltz(b)) => Some(Width::Ltz(a.max(b))),
            (Some(Width::Ltz(s)), Width::Date) | (Some(Width::Date), Width::Ltz(s)) => {
                Some(Width::Ltz(s))
            }
            // The largest scale too (recorded 2026-12-25, #355).
            (Some(Width::Ntz(a)), Width::Ntz(b)) => Some(Width::Ntz(a.max(b))),
            (Some(Width::Ntz(s)), Width::Date) | (Some(Width::Date), Width::Ntz(s)) => {
                Some(Width::Ntz(s))
            }
            (
                Some(Width::Ltz(a) | Width::Ntz(a) | Width::Mixed(a)),
                Width::Ltz(b) | Width::Ntz(b) | Width::Mixed(b),
            ) => Some(Width::Mixed(a.max(b))),
            (Some(Width::Mixed(s)), Width::Date) | (Some(Width::Date), Width::Mixed(s)) => {
                Some(Width::Mixed(s))
            }
            (Some(Width::Date), Width::Date) => Some(Width::Date),
            (Some(_), _) => return None,
        };
    }
    match (kind, rule, null) {
        (Some(Width::Text(_)), Rule::Conditional, true) => Some(Width::Text(TEXT_BESIDE_NULL)),
        (None, Rule::Conditional, true) => Some(Width::Text(0)),
        (k, _, _) => k,
    }
}

/// The metadata entry recording `width`; `None` for a type without one.
fn entry(width: Width) -> Option<(&'static str, String)> {
    match width {
        Width::Text(n) | Width::Binary(n) => Some((sized::LENGTH, n.to_string())),
        Width::Time(s) | Width::Ltz(s) | Width::Ntz(s) | Width::Mixed(s) => {
            Some((now::SCALE, s.to_string()))
        }
        Width::Null | Width::Date | Width::Other => None,
    }
}

/// Whether `field` records the length or scale that its type has. A cast can
/// leave the entry of the type before it.
pub(crate) fn recorded(field: &Field) -> bool {
    let key = match field.data_type() {
        ty if is_ntz(ty) => now::NTZ_SCALE,
        DataType::Time32(_) | DataType::Time64(_) => now::SCALE,
        ty if is_ltz(ty) => now::SCALE,
        ty if ty.is_string() || ty.is_bytes() => sized::LENGTH,
        ty if crate::timestamp_tz::is_timestamp_tz(ty) => now::SCALE,
        _ => return false,
    };
    field.metadata().contains_key(key)
}

/// `metadata` without a length or scale, then with `width`'s.
fn with_width(
    mut metadata: HashMap<String, String>,
    width: Option<Width>,
) -> HashMap<String, String> {
    metadata.remove(sized::LENGTH);
    metadata.remove(now::SCALE);
    metadata.remove(now::NTZ_SCALE);
    if let Some(Width::Ntz(scale)) = width {
        metadata.insert(now::NTZ_SCALE.to_string(), scale.to_string());
    }
    if let Some((key, value)) = width.and_then(entry) {
        metadata.insert(key.to_string(), value);
    }
    metadata
}

/// `field` with `width`'s length or scale in place of its own.
pub(crate) fn field_with(field: &Field, width: Option<Width>) -> Field {
    let width = match (width, field.data_type()) {
        (Some(Width::Mixed(scale)), ty) if is_ntz(ty) => Some(Width::Ntz(scale)),
        (width, _) => width,
    };
    field
        .clone()
        .with_metadata(with_width(HashMap::from(field.metadata()), width))
}

/// Field metadata recording a table column's declared length or scale, so
/// expressions and unions over it see the type it was declared with.
pub(crate) fn declared(ty: SfType) -> HashMap<String, String> {
    let width = match ty {
        SfType::Varchar { length } => Some(Width::Text(length)),
        SfType::Binary { length } => Some(Width::Binary(length)),
        SfType::Time { scale } => Some(Width::Time(scale)),
        SfType::TimestampLtz { scale } | SfType::TimestampTz { scale } => Some(Width::Ltz(scale)),
        SfType::TimestampNtz { scale } => Some(Width::Ntz(scale)),
        _ => None,
    };
    with_width(HashMap::new(), width)
}

/// The name of the engine function [`tag`] calls.
pub(crate) const TAG: &str = "snowmock_width";

/// `expr` with `width`'s length or scale, and no other: `None` removes any it
/// carries (from one branch, say). The value is unchanged.
pub(crate) fn tag(udf: &Arc<ScalarUDF>, expr: Expr, width: Option<Width>) -> Expr {
    let value = width
        .and_then(entry)
        .and_then(|(_, v)| v.parse::<i64>().ok());
    udf.call(vec![expr, lit(ScalarValue::Int64(value))])
}

/// The value and length of `expr`, if it is a [`tag`] that records one.
pub(crate) fn tagged_length(expr: &Expr) -> Option<(&Expr, i64)> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == TAG => match f.args.as_slice() {
            [value, Expr::Literal(ScalarValue::Int64(Some(length)), _)] => Some((value, *length)),
            _ => None,
        },
        _ => None,
    }
}

/// `expr` without the [`tag`] around it.
pub(crate) fn untagged(expr: &Expr) -> &Expr {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == TAG => f.args.first().unwrap_or(expr),
        _ => expr,
    }
}

/// `expr`, a [`tag`] with the scale of a time or timestamp, with the scale that
/// its branches have over `schema` now, if that is larger. A conditional is
/// tagged while the query is planned, and a column of a `UNION` has only one
/// branch's scale until the plan is finished ([`crate::plan_widths`]); a result
/// with fewer places than its values is cut. Never narrows.
pub(crate) fn retagged(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    if let Expr::ScalarFunction(f) = &mut expr
        && f.func.name() == TAG
        && let [value, Expr::Literal(ScalarValue::Int64(Some(scale)), _)] = f.args.as_mut_slice()
        && let Some(branches) = branches(value)
    {
        // Only a branch that records a scale counts: a `DATE` cast to a
        // timestamp records none, and would count as 9.
        let mut now = *scale;
        for branch in branches {
            let (_, field) = branch.to_field(schema)?;
            if recorded(&field)
                && let Width::Time(s) | Width::Ltz(s) | Width::Ntz(s) = Width::of_field(&field)
            {
                now = now.max(i64::from(s));
            }
        }
        if now > *scale {
            *scale = now;
            return Ok(Transformed::yes(expr));
        }
    }
    Ok(Transformed::no(expr))
}

/// The expressions whose value the conditional `expr` returns.
pub(crate) fn branches(expr: &Expr) -> Option<Vec<&Expr>> {
    match expr {
        Expr::Case(case) => {
            let thens = case.when_then_expr.iter().map(|(_, then)| then.as_ref());
            Some(thens.chain(case.else_expr.as_deref()).collect())
        }
        Expr::ScalarFunction(f) => match f.func.name() {
            "snowmock_nullable" | TAG => f.args.first().and_then(branches),
            "coalesce" | "nvl" | "ifnull" | "greatest" | "least" => Some(f.args.iter().collect()),
            "nvl2" => Some(f.args.iter().skip(1).collect()),
            "nullif" => Some(f.args.iter().take(1).collect()),
            _ => None,
        },
        _ => None,
    }
}

/// The engine function behind [`tag`].
pub(crate) fn tag_function() -> ScalarUDF {
    ScalarUDF::from(Tag {
        signature: Signature::any(2, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Tag {
    signature: Signature,
}

impl ScalarUDFImpl for Tag {
    fn name(&self) -> &'static str {
        TAG
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{TAG} takes two arguments");
        };
        let value = match args.scalar_arguments.get(1).copied().flatten() {
            Some(ScalarValue::Int64(v)) => *v,
            _ => return internal_err!("{TAG} takes a constant width"),
        };
        let width = value.and_then(|v| {
            let n = u32::try_from(v).ok()?;
            Some(match input.data_type() {
                DataType::Binary | DataType::LargeBinary | DataType::BinaryView => Width::Binary(n),
                DataType::Time32(_) | DataType::Time64(_) => Width::Time(u8::try_from(n).ok()?),
                ty if is_ntz(ty) => Width::Ntz(u8::try_from(n).ok()?),
                ty if is_ltz(ty) => Width::Ltz(u8::try_from(n).ok()?),
                ty if crate::timestamp_tz::is_timestamp_tz(ty) => Width::Ltz(u8::try_from(n).ok()?),
                _ => Width::Text(n),
            })
        });
        let metadata: BTreeMap<String, String> = with_width(HashMap::from(input.metadata()), width)
            .into_iter()
            .collect();
        Ok(Arc::new(FieldMetadata::from(metadata).add_to_field(
            Field::new(TAG, input.data_type().clone(), input.is_nullable()),
        )))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.into_iter().next() else {
            return internal_err!("{TAG} takes two arguments");
        };
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use Width::{Binary, Ltz, Null, Other, Text, Time};

    #[test]
    fn conditionals_widen_and_text_beside_null_is_unsized() {
        let c = |b: &[Width]| widest(b, Rule::Conditional);
        assert_eq!(c(&[Text(5), Text(20), Text(1)]), Some(Text(20)));
        assert_eq!(c(&[Text(5), Null]), Some(Text(TEXT_BESIDE_NULL)));
        assert_eq!(c(&[Null, Null]), Some(Text(0)));
        assert_eq!(c(&[Binary(4), Null, Binary(8)]), Some(Binary(8)));
        assert_eq!(c(&[Time(2), Null]), Some(Time(2)));
        assert_eq!(c(&[Time(2), Time(5)]), Some(Time(5)));
        assert_eq!(c(&[Ltz(3), Ltz(6)]), Some(Ltz(6)));
        assert_eq!(c(&[Text(5), Other]), None);
        assert_eq!(c(&[Time(2), Ltz(6)]), None);
        assert_eq!(c(&[Text(5), Binary(4)]), None);
    }

    #[test]
    fn unions_ignore_null_branches() {
        let u = |b: &[Width]| widest(b, Rule::Union);
        assert_eq!(u(&[Text(5), Null]), Some(Text(5)));
        assert_eq!(u(&[Null, Time(2), Time(5)]), Some(Time(5)));
        assert_eq!(u(&[Null, Null]), None);
        assert_eq!(u(&[Text(5), Other]), None);
    }
}
