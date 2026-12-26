//! A text beside another type in a conditional is converted, as on Snowflake
//! (recorded 2026-12-26, #863). `branches` are what the conditional can return,
//! in order:
//!
//! - beside a `FLOAT` every branch is a `FLOAT`;
//! - beside fixed-point numbers a text is a `NUMBER(18,5)`, and the result has
//!   the numbers' common type with that;
//! - beside a date or a timestamp it is one;
//! - with booleans the first branch that isn't `NULL` decides: a boolean reads
//!   the texts, and a text writes the booleans.
//!
//! A string literal beside numbers is a number of its own digits (`'7.125'` is
//! a `NUMBER(4,3)`), and a date or timestamp that a text is read as has the
//! scale of the others. A text that doesn't convert fails when its branch is
//! taken (`100038`, `100040`, `100037`).

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, ExprSchemable, ScalarUDF, cast, lit, when};

use crate::arith::MAX_PRECISION;
use crate::widths::{self, Rule, Width};
use crate::{format_funcs, per_row, sized};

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
    let ty = expr.get_type(schema)?;
    Ok(match ty {
        DataType::Null => Kind::Null,
        DataType::Boolean => Kind::Boolean,
        DataType::Date32 | DataType::Timestamp(..) => Kind::Temporal(ty),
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
    let text = has(&Kind::Text);
    let any_text = text || has(&Kind::Literal);
    if !any_text || has(&Kind::Other) {
        return None;
    }
    let numbers = has(&Kind::Fixed) || has(&Kind::Float);
    let temporal = kinds.iter().find_map(|k| match k {
        Kind::Temporal(t) => Some(t),
        _ => None,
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
/// that say nothing.
fn digits(literal: &Expr) -> Option<DataType> {
    let Expr::Literal(ScalarValue::Utf8(Some(text)), _) = literal else {
        return None;
    };
    let text = text.trim();
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let all_digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() && fraction.is_empty() || !all_digits(whole) || !all_digits(fraction) {
        return None;
    }
    let whole = whole.trim_start_matches('0').len();
    let scale = fraction.trim_end_matches('0').len();
    let precision = u8::try_from(whole + scale).ok()?.max(1);
    let scale = i8::try_from(scale).ok()?;
    (precision <= MAX_PRECISION).then_some(DataType::Decimal128(precision, scale))
}

/// `NULLIF(<text>, <number, boolean, date or timestamp>)`: the text itself,
/// NULL where it reads as the other value. `None` for other arguments.
pub(crate) fn nullif_text(args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
    let [text, other] = args else {
        return Ok(None);
    };
    if !matches!(kind(text, schema)?, Kind::Text | Kind::Literal) {
        return Ok(None);
    }
    let read = match kind(other, schema)? {
        Kind::Fixed => DataType::Decimal128(18, 5),
        Kind::Float => DataType::Float64,
        Kind::Boolean => DataType::Boolean,
        Kind::Temporal(t) => t,
        _ => return Ok(None),
    };
    let equal = cast(text.clone(), read).eq(other.clone());
    let kept = when(equal, lit(ScalarValue::Utf8(None))).otherwise(text.clone())?;
    Ok(Some(sized::varchar_cast().call(vec![
        kept,
        lit(TEXT_LENGTH),
        lit(false),
    ])))
}

/// The length of the text that `NULLIF` keeps.
const TEXT_LENGTH: i64 = 16_777_216;

/// Converts the texts among `branches`, or for a result that is a text the
/// booleans. `tag` is [`widths::tag_function`].
pub(crate) fn convert(
    branches: &mut [&mut Expr],
    schema: &DFSchema,
    tag: &std::sync::Arc<ScalarUDF>,
) -> Result<()> {
    let kinds = branches
        .iter()
        .map(|b| kind(b, schema))
        .collect::<Result<Vec<_>>>()?;
    let Some(to) = target(&kinds) else {
        return Ok(());
    };
    // The scale of the dates and timestamps, which a text read as one takes.
    let mut scales = Vec::new();
    for (branch, kind) in branches.iter().zip(&kinds) {
        if matches!(kind, Kind::Temporal(_)) {
            scales.push(Width::of_expr(branch, schema)?);
        }
    }
    let scale = widths::widest(&scales, Rule::Conditional);
    for (branch, kind) in branches.iter_mut().zip(kinds) {
        let to = match kind {
            Kind::Literal if matches!(to, DataType::Decimal128(..)) => {
                if let Some(own) = digits(branch) {
                    own
                } else {
                    // It fails when its branch is taken, and not while the
                    // engine computes the constants.
                    let held = per_row::function().call(vec![std::mem::take(*branch)]);
                    **branch = held;
                    to.clone()
                }
            }
            Kind::Text | Kind::Literal if to != DataType::Utf8 => to.clone(),
            Kind::Boolean if to == DataType::Utf8 => DataType::Utf8,
            // Fixed-point numbers beside a `FLOAT` are converted elsewhere.
            _ => continue,
        };
        let converted = cast(std::mem::take(*branch), to);
        **branch = match scale {
            Some(_) => format_funcs::tag(tag, converted, scale),
            None => converted,
        };
    }
    Ok(())
}
