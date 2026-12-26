//! `TO_CHAR` of a `NUMBER` with a format, such as `$999,999.00`.
//!
//! The digits are right-aligned in the format's positions, the sign and the
//! `$` stand before the first digit that shows, and a number with too many
//! digits is `#`s (recorded on Snowflake 2026-12-26,
//! `crates/service/tests/number_formats_written.rs`). Forms that aren't
//! recorded are refused, `FLOAT` values among them.

use std::sync::Arc;

use arrow::array::{Array, Decimal128Array, StringArray};
use arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

use crate::args::Texts;
use crate::number_format::{self, Digits, Item, Refused};

const NAME: &str = "snowmock_write_number";

/// A format as it is written.
struct Written {
    format: number_format::Format,
    /// `FM`: without padding.
    filled: bool,
}

fn external(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

fn unknown(text: &str) -> DataFusionError {
    external(SfError::not_supported(format!(
        "TO_CHAR of a number with the format '{text}'"
    )))
}

/// The format `text`; `None` is the empty one, which writes nothing.
fn parse(text: &str) -> Result<Option<Written>> {
    if text.is_empty() {
        return Ok(None);
    }
    let format = number_format::parse(text, false, true).map_err(|refused| match refused {
        Refused::Model(reason) => external(SfError::new(
            "100138",
            "22007",
            format!("Bad output format model '{text}' for FIXED: {reason}"),
        )),
        Refused::Unknown => unknown(text),
    })?;
    // `FM` is recorded before everything but literals.
    let bare: String = text.split('"').step_by(2).collect::<String>();
    let bare = bare.to_ascii_uppercase();
    let filled = bare.starts_with("FM");
    if bare.matches("FM").count() > usize::from(filled) {
        return Err(unknown(text));
    }
    let written = Written { format, filled };
    if !written.recorded() || !spelled(&bare) {
        return Err(unknown(text));
    }
    Ok(Some(written))
}

/// Whether the marks before and after the digits are as in a recorded format.
fn placed(before: &[Item], after: &[Item], filled: bool) -> bool {
    use Item::{Dollar, Minus, Percent, Sign, Spaces, Text};
    // `:`, `;` and `/` aren't recorded.
    let literal = |i: &Item| match i {
        Text(text) => !matches!(text.as_str(), ":" | ";" | "/"),
        Spaces(_) => !filled,
        _ => false,
    };
    match (before, after) {
        // A mark that is the number's, on one side only.
        ([] | [Sign | Dollar | Minus] | [Sign | Minus, Dollar] | [Dollar, Sign], [])
        | ([], [Dollar | Minus | Sign | Percent]) => true,
        ([Spaces(_), Dollar], []) => !filled,
        // Literals and spaces around it.
        ([], [a]) => literal(a),
        ([b], []) => literal(b),
        ([b], [a]) => literal(b) && literal(a),
        _ => false,
    }
}

/// Whether the elements of a format, `bare` of its literals and in capitals,
/// stand as in a recorded one.
fn spelled(bare: &str) -> bool {
    let elements = bare.strip_prefix("FM").unwrap_or(bare);
    let point = elements.find(['.', 'D']);
    let (whole, part) = elements.split_at(point.unwrap_or(elements.len()));
    let doubled = [",,", ",G", "G,", "GG"];
    // `B` leads, and before the point has only `9`s.
    let blank = !elements.contains('B')
        || (elements.starts_with('B') && !elements[1..].contains('B') && !whole.contains('0'));
    let minimal = !bare.contains("TM") || bare == "TM" || bare == "TM9";
    blank && minimal && !part.contains([',', 'G']) && !doubled.iter().any(|d| bare.contains(d))
}

impl Written {
    fn recorded(&self) -> bool {
        let Written { format, filled } = self;
        let (before, after) = (&format.before, &format.after);
        match &format.digits {
            Digits::Decimal { most, exponent, .. } => {
                let bare = before.is_empty() && after.is_empty();
                *most > 0 && !exponent && (!format.blank || bare) && placed(before, after, *filled)
            }
            Digits::Minimal { exponent } => {
                !exponent && !format.blank && before.is_empty() && after.is_empty()
            }
            Digits::Hex { .. } => false,
        }
    }

    /// The number `unscaled` × 10^-`scale` in this format.
    fn write(&self, unscaled: i128, scale: u32) -> Option<String> {
        let Digits::Decimal {
            most,
            least,
            groups,
            fraction,
            ..
        } = &self.format.digits
        else {
            return Some(plain(unscaled, scale));
        };
        let (most, mut least) = (*most, *least);
        // `B`: a whole part of zero doesn't show.
        if self.format.blank {
            least = 0;
        }
        let mut scale = scale;
        let mut unscaled = unscaled;
        if self.format.after.contains(&Item::Percent) {
            let shift = 2u32.saturating_sub(scale);
            unscaled = unscaled.checked_mul(10i128.pow(shift))?;
            scale = scale.saturating_sub(2);
        }
        let negative = unscaled < 0;
        let places = fraction.map_or(0, |(places, _)| places);
        let places32 = u32::try_from(places).ok()?;
        let mut rounded = unscaled.unsigned_abs();
        if scale > places32 {
            let shift = 10u128.checked_pow(scale - places32)?;
            rounded = (rounded + shift / 2) / shift;
            scale = places32;
        }
        let text = plain(i128::try_from(rounded).ok()?, scale);
        let (whole, part) = text.split_once('.').unwrap_or((&text, ""));
        let whole = whole.trim_start_matches('0');

        let Body {
            digits: body,
            blanks,
            trailing,
        } = body(whole, part, (most, least), groups, *fraction);
        let mut out = String::new();
        let mut floating = String::new();
        let signs = |i: &Item| matches!(i, Item::Sign | Item::Minus);
        if !self
            .format
            .before
            .iter()
            .chain(&self.format.after)
            .any(signs)
        {
            floating.push_str(match (negative, self.filled) {
                (true, _) => "-",
                (false, false) => " ",
                (false, true) => "",
            });
        }
        let mark = |out: &mut String, item: &Item| match item {
            Item::Dollar => out.push('$'),
            Item::Percent => out.push('%'),
            Item::Sign => out.push(if negative { '-' } else { '+' }),
            Item::Minus if negative => out.push('-'),
            Item::Minus if !self.filled => out.push(' '),
            Item::Minus => {}
            Item::Text(text) => out.push_str(text),
            Item::Spaces(n) => out.push_str(&" ".repeat(*n)),
        };
        let mut dollar = false;
        for item in &self.format.before {
            match item {
                Item::Sign => mark(&mut floating, item),
                // After the sign, whichever the format names first.
                Item::Dollar => dollar = true,
                item => mark(&mut out, item),
            }
        }
        if dollar {
            floating.push('$');
        }
        if !self.filled {
            out.push_str(&" ".repeat(blanks));
        }
        out.push_str(&floating);
        out.push_str(&body);
        if !self.filled {
            out.push_str(&" ".repeat(trailing));
        }
        for item in &self.format.after {
            mark(&mut out, item);
        }
        Some(out)
    }
}

/// The digits of a number as they stand, and the places around them that
/// stay blank.
struct Body {
    digits: String,
    blanks: usize,
    trailing: usize,
}

/// `whole`, without leading zeros, and `part` in the positions of a format.
fn body(
    whole: &str,
    part: &str,
    (most, least): (usize, usize),
    groups: &[usize],
    fraction: Option<(usize, usize)>,
) -> Body {
    let overflow = whole.len() > most;
    // The whole part, and how many of its positions stay blank.
    let shown = if overflow {
        most
    } else {
        whole.len().max(least)
    };
    let digits: Vec<char> = if overflow {
        vec!['#'; most]
    } else {
        format!("{whole:0>shown$}").chars().take(shown).collect()
    };
    let mut body = String::new();
    let mut blanks = 0;
    for after in (0..=most).rev() {
        // A separator with `after` digits after it.
        for _ in groups.iter().filter(|g| **g == after) {
            if shown > after {
                body.push(',');
            } else {
                blanks += 1;
            }
        }
        if after == 0 {
            break;
        }
        if after <= shown {
            body.push(digits[shown - after]);
        } else {
            blanks += 1;
        }
    }

    let mut trailing = 0;
    if let Some((places, required)) = fraction {
        body.push('.');
        if overflow {
            body.push_str(&"#".repeat(places));
        } else {
            let part = format!("{part:0<places$}");
            let kept = part.trim_end_matches('0').len().max(required);
            body.push_str(&part[..kept]);
            trailing = places - kept;
        }
    }

    Body {
        digits: body,
        blanks,
        trailing,
    }
}

/// `unscaled` with `scale` digits after the point, as `::VARCHAR` writes it.
fn plain(unscaled: i128, scale: u32) -> String {
    let sign = if unscaled < 0 { "-" } else { "" };
    let width = scale as usize + 1;
    let digits = format!("{:0>width$}", unscaled.unsigned_abs());
    let (whole, part) = digits.split_at(digits.len() - scale as usize);
    let point = if part.is_empty() { "" } else { "." };
    format!("{sign}{whole}{point}{part}")
}

fn internal(what: &str) -> DataFusionError {
    DataFusionError::Internal(format!("{NAME} takes {what}"))
}

/// The call that writes `value`, of the type `ty`, by `format`.
pub(crate) fn call(value: Expr, ty: &DataType, format: Expr) -> Result<Expr> {
    if let Some(format) = crate::arith::string_literal(&format) {
        parse(format)?;
    }
    let value = match ty {
        DataType::Decimal128(_, scale) if *scale >= 0 => value,
        ty if ty.is_integer() => datafusion::logical_expr::cast(value, DataType::Decimal128(38, 0)),
        _ => {
            return Err(external(SfError::not_supported(
                "TO_CHAR of a FLOAT with a format",
            )));
        }
    };
    Ok(ScalarUDF::from(Write::new()).call(vec![value, format]))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Write {
    signature: Signature,
}

impl Write {
    fn new() -> Self {
        Self {
            signature: Signature::any(2, Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for Write {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _args: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        let [value, format] =
            <[ColumnarValue; 2]>::try_from(args.args).map_err(|_| internal("two arguments"))?;
        let value = value.to_array(rows)?;
        let numbers = value
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .ok_or_else(|| internal("a decimal"))?;
        let scale = u32::try_from(numbers.scale()).map_err(|_| internal("a scale"))?;
        let formats = Texts::new(&format)?;
        let mut parsed: Option<(&str, Option<Written>)> = None;
        let mut out = Vec::with_capacity(rows);
        for row in 0..rows {
            let Some(text) = formats.get(row) else {
                out.push(None);
                continue;
            };
            if numbers.is_null(row) {
                out.push(None);
                continue;
            }
            if parsed.as_ref().is_none_or(|(of, _)| *of != text) {
                parsed = Some((text, parse(text)?));
            }
            let written = match parsed.as_ref() {
                Some((_, Some(format))) => format
                    .write(numbers.value(row), scale)
                    .ok_or_else(|| unknown(text))?,
                _ => String::new(),
            };
            out.push(Some(written));
        }
        Ok(ColumnarValue::Array(Arc::new(StringArray::from(out))))
    }
}
