//! A text beside another type in a conditional is converted, as on Snowflake
//! (recorded 2026-12-26, #863). `branches` are what the conditional can return,
//! in order:
//!
//! - beside a `FLOAT` every branch is a `FLOAT`;
//! - beside fixed-point numbers a text counts as a `NUMBER(18,5)`, the result
//!   has the numbers' common type with that, and the text is converted to it;
//! - beside a date, a time or a timestamp it is one, of the type that wins among
//!   them;
//! - with booleans the first branch that isn't `NULL` decides: a boolean reads
//!   the texts, and a text writes the booleans.
//!
//! A number beside a boolean makes a boolean (other than 0 is true), also when a
//! text is among the branches (recorded 2026-12-27, #942).
//!
//! A string literal beside numbers is a number of its own digits (`'7.125'` is
//! a `NUMBER(4,3)`), and a date or timestamp that a text is read as has the
//! scale of the others. A text that doesn't convert fails when its branch is
//! taken (`100038`, `100040`, `100037`).

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::Result;
use datafusion::functions::core::expr_fn::nullif;
use datafusion::logical_expr::{Expr, ScalarUDF, cast, lit, when};

use crate::arith::{Fixed, MAX_PRECISION, Operand, operand};
use crate::coerce;
use crate::instants::{is_ltz, is_ntz, is_ntz_or_ltz};
use crate::typing::TypeOf as _;
use crate::widths::{self, Rule, Width};
use crate::{format_funcs, iff, ltz, per_row, sized};

/// What one branch is.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Null,
    Fixed,
    Float,
    Boolean,
    Temporal(DataType),
    /// A string literal.
    Literal,
    /// Any other text.
    Text,
    Other,
}

fn kind(expr: &Expr, schema: &DFSchema) -> Result<Kind> {
    let ty = expr.type_of(schema)?;
    Ok(match ty {
        DataType::Null => Kind::Null,
        DataType::Boolean => Kind::Boolean,
        DataType::Date32 | DataType::Time64(_) => Kind::Temporal(ty),
        ty if is_ntz_or_ltz(&ty) => Kind::Temporal(ty),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => match expr {
            Expr::Literal(ScalarValue::Utf8(None), _) => Kind::Null,
            Expr::Literal(..) => Kind::Literal,
            _ => Kind::Text,
        },
        t if t.is_floating() => Kind::Float,
        t if t.is_numeric() => Kind::Fixed,
        _ => Kind::Other,
    })
}

/// The type that the branches of `kinds` are all read as, if texts among them
/// are converted.
fn target(kinds: &[Kind]) -> Option<DataType> {
    let has = |kind: &Kind| kinds.contains(kind);
    if has(&Kind::Other) {
        return None;
    }
    let numbers = has(&Kind::Fixed) || has(&Kind::Float);
    let dated = kinds.iter().any(|k| matches!(k, Kind::Temporal(_)));
    if numbers && has(&Kind::Boolean) && !dated {
        return Some(DataType::Boolean);
    }
    if !has(&Kind::Text) && !has(&Kind::Literal) {
        return None;
    }
    // A time is read as no date or timestamp, nor the other way round.
    let time = |k: &Kind| matches!(k, Kind::Temporal(DataType::Time64(_)));
    let date = |k: &Kind| matches!(k, Kind::Temporal(_)) && !time(k);
    if kinds.iter().any(time) && kinds.iter().any(date) {
        return None;
    }
    // `TIMESTAMP_LTZ` before `TIMESTAMP_NTZ` before `DATE`, in any order.
    let temporal = kinds
        .iter()
        .filter_map(|k| match k {
            Kind::Temporal(t) => Some(t),
            _ => None,
        })
        .max_by_key(|t| match t {
            t if is_ltz(t) => 2,
            t if is_ntz(t) => 1,
            _ => 0,
        });
    match (numbers, has(&Kind::Boolean), temporal) {
        (true, false, None) if has(&Kind::Float) => Some(DataType::Float64),
        (true, false, None) => Some(DataType::Decimal128(18, 5)),
        (false, false, Some(t)) => Some(t.clone()),
        (false, true, None) => match kinds.iter().find(|k| **k != Kind::Null) {
            Some(Kind::Boolean) => Some(DataType::Boolean),
            _ => Some(DataType::Utf8),
        },
        _ => None,
    }
}

/// `NUMBER(p,s)` of a string literal that writes a number, without the zeros
/// that say nothing. One with an exponent counts by its value, but not with
/// spaces around it (recorded 2026-12-27, #942).
pub(crate) fn digits(literal: &Expr) -> Option<Fixed> {
    let Expr::Literal(ScalarValue::Utf8(Some(written)), _) = literal else {
        return None;
    };
    let text = written.trim();
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some(_) if text != written => return None,
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all_digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() && fraction.is_empty() || !all_digits(whole) || !all_digits(fraction) {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    let zeros = digits.len() - significant.len();
    let significant = significant.trim_end_matches('0');
    if significant.is_empty() {
        return Some((1, 0));
    }
    // Where the point is, counted from the first digit that isn't 0.
    let point =
        i64::try_from(whole.len()).ok()? + i64::from(exponent) - i64::try_from(zeros).ok()?;
    let length = i64::try_from(significant.len()).ok()?;
    let scale = (length - point).max(0);
    let precision = u8::try_from(point.max(0) + scale).ok()?.max(1);
    let scale = u8::try_from(scale).ok()?;
    (precision <= MAX_PRECISION).then_some((precision, scale))
}

/// The type of a conditional of numbers and texts. A text is converted to it,
/// and not to the `NUMBER(18,5)` that it counts as.
fn number_type(branches: &[&mut Expr], kinds: &[Kind], schema: &DFSchema) -> DataType {
    let fixed = branches
        .iter()
        .zip(kinds)
        .filter_map(|(branch, kind)| match kind {
            Kind::Text => Some(TEXT_NUMBER),
            Kind::Literal => Some(digits(branch).unwrap_or(TEXT_NUMBER)),
            Kind::Fixed => match operand(branch, schema) {
                Some(Operand::Number(f)) => Some(f),
                _ => None,
            },
            _ => None,
        });
    let (precision, scale) = fixed.reduce(iff::common).unwrap_or(TEXT_NUMBER);
    DataType::Decimal128(precision, i8::try_from(scale).unwrap_or(0))
}

/// `text` as `to`. A column that is text by now can still become a number, which is read as
/// no timestamp ([`ltz::hold_texts`]).
fn read_as(text: Expr, to: DataType, time_zone: &str) -> Expr {
    if is_ntz_or_ltz(&to) && !matches!(text, Expr::Literal(..)) {
        ltz::hold(text, to, time_zone)
    } else {
        cast(text, to)
    }
}

/// `NULLIF(<text>, <number, boolean, date or timestamp>)`: the text itself,
/// NULL where it reads as the other value. `None` for other arguments.
pub(crate) fn nullif_text(
    args: &[Expr],
    schema: &DFSchema,
    time_zone: &str,
) -> Result<Option<Expr>> {
    let [text, other] = args else {
        return Ok(None);
    };
    if !matches!(kind(text, schema)?, Kind::Text | Kind::Literal) {
        return Ok(None);
    }
    let read = match kind(other, schema)? {
        // As in a comparison (#1237).
        Kind::Fixed => {
            let scale = match operand(other, schema) {
                Some(Operand::Number((_, scale))) => scale.max(5),
                _ => 5,
            };
            coerce::number_for_text(text, scale, matches!(other, Expr::Literal(..)))?
        }
        Kind::Float => DataType::Float64,
        Kind::Boolean => DataType::Boolean,
        Kind::Temporal(t) => t,
        _ => return Ok(None),
    };
    let equal = read_as(text.clone(), read, time_zone).eq(other.clone());
    let kept = when(equal, lit(ScalarValue::Utf8(None))).otherwise(text.clone())?;
    Ok(Some(sized::varchar_cast().call(vec![
        kept,
        lit(i64::from(TEXT_LENGTH)),
        lit(false),
    ])))
}

/// A number as the boolean it is beside one: other than 0 is true.
fn is_true(number: Expr) -> Expr {
    number.not_eq(lit(0_i64))
}

/// `NULLIF` of a number and a boolean: its first argument, NULL where the two are
/// equal as booleans. `by_boolean` is [`crate::branches`]' function for a number
/// first, which takes each argument once. `None` for other arguments.
pub(crate) fn nullif_boolean(
    args: &[Expr],
    schema: &DFSchema,
    by_boolean: &ScalarUDF,
) -> Result<Option<Expr>> {
    let [first, second] = args else {
        return Ok(None);
    };
    Ok(match (kind(first, schema)?, kind(second, schema)?) {
        (Kind::Boolean, Kind::Fixed | Kind::Float) => {
            Some(nullif(first.clone(), is_true(second.clone())))
        }
        (Kind::Fixed | Kind::Float, Kind::Boolean) => {
            // A whole number has its own digits, not those of the engine's integer.
            let first = match operand(first, schema) {
                Some(Operand::Number((p, 0))) if matches!(first, Expr::Literal(..)) => {
                    cast(first.clone(), DataType::Decimal128(p, 0))
                }
                _ => first.clone(),
            };
            Some(by_boolean.call(vec![first, second.clone()]))
        }
        _ => None,
    })
}

/// What a text counts as beside fixed-point numbers.
const TEXT_NUMBER: Fixed = (18, 5);

/// The length of the text that `NULLIF` keeps, that of a cast to text (recorded
/// 2027-01-01, #1716).
const TEXT_LENGTH: u32 = snowmock_sql::CAST_VARCHAR_LENGTH;

/// Whether `COALESCE` over `args` has to be read two at a time from the right, as
/// `NVL(a, NVL(b, c))`: with a text and a boolean, what each pair is decides.
pub(crate) fn pairwise(args: &[Expr], schema: &DFSchema) -> Result<bool> {
    let kinds = args
        .iter()
        .map(|a| kind(a, schema))
        .collect::<Result<Vec<_>>>()?;
    Ok(kinds.len() > 2
        && kinds.contains(&Kind::Boolean)
        && kinds
            .iter()
            .any(|k| matches!(k, Kind::Text | Kind::Literal)))
}

/// Whether there are texts, numbers and booleans at once. Snowflake reads such a
/// searched `CASE` from the right ([`crate::branches`] does) and such a `DECODE`
/// or `CASE x WHEN` from the left, which is refused.
pub(crate) fn three_ways(branches: &[&mut Expr], schema: &DFSchema) -> Result<bool> {
    let kinds = branches
        .iter()
        .map(|b| kind(b, schema))
        .collect::<Result<Vec<_>>>()?;
    Ok(kinds.contains(&Kind::Boolean)
        && kinds
            .iter()
            .any(|k| matches!(k, Kind::Text | Kind::Literal))
        && kinds.iter().any(|k| matches!(k, Kind::Fixed | Kind::Float)))
}

/// Whether [`convert`] would read a text among `args` as another type.
pub(crate) fn reads_texts(args: &[Expr], schema: &DFSchema) -> Result<bool> {
    let kinds = args
        .iter()
        .map(|a| kind(a, schema))
        .collect::<Result<Vec<_>>>()?;
    Ok(kinds
        .iter()
        .any(|k| matches!(k, Kind::Text | Kind::Literal))
        && target(&kinds).is_some_and(|to| to != DataType::Utf8))
}

/// Converts the texts among `branches`, for a result that is a text the
/// booleans, and for one that is a boolean the numbers. `tag` is
/// [`widths::tag_function`].
pub(crate) fn convert(
    branches: &mut [&mut Expr],
    schema: &DFSchema,
    tag: &std::sync::Arc<ScalarUDF>,
    time_zone: &str,
) -> Result<()> {
    let kinds = branches
        .iter()
        .map(|b| kind(b, schema))
        .collect::<Result<Vec<_>>>()?;
    let Some(mut to) = target(&kinds) else {
        return Ok(());
    };
    if matches!(to, DataType::Decimal128(..)) {
        to = number_type(branches, &kinds, schema);
    }
    // The scale of the dates and timestamps, which a text read as one takes.
    let mut scales = Vec::new();
    for (branch, kind) in branches.iter().zip(&kinds) {
        if matches!(kind, Kind::Temporal(_)) {
            scales.push(Width::of_expr(branch, schema)?);
        }
    }
    let scale = widths::widest(&scales, Rule::Conditional);
    for (branch, kind) in branches.iter_mut().zip(kinds) {
        // A literal that may not convert fails when its branch is taken, and
        // not while the engine computes the constants.
        let may_fail = match to {
            DataType::Decimal128(..) => digits(branch).is_none(),
            DataType::Float64 | DataType::Boolean => true,
            _ => false,
        };
        if kind == Kind::Literal && may_fail {
            let held = per_row::function().call(vec![std::mem::take(*branch)]);
            **branch = held;
        }
        let to = match kind {
            Kind::Fixed | Kind::Float if to == DataType::Boolean => {
                **branch = is_true(std::mem::take(*branch));
                continue;
            }
            Kind::Text | Kind::Literal if to != DataType::Utf8 => to.clone(),
            Kind::Boolean if to == DataType::Utf8 => DataType::Utf8,
            // Fixed-point numbers beside a `FLOAT` are converted elsewhere.
            _ => continue,
        };
        let converted = read_as(std::mem::take(*branch), to, time_zone);
        **branch = match scale {
            Some(_) => format_funcs::tag(tag, converted, scale),
            None => converted,
        };
    }
    Ok(())
}
