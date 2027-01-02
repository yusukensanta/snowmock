//! `TO_CHAR` of a `NUMBER` or `FLOAT` with a format, such as `$999,999.00`.
//!
//! The digits are right-aligned in the format's positions, the sign and the
//! `$` stand before the first digit that shows, and a number with too many
//! digits is `#`s (recorded on Snowflake 2026-12-26,
//! `crates/service/tests/it/number_formats_written.rs`). A `FLOAT` is written
//! from its 16 significant digits, and a zero keeps its sign (2026-12-27). A
//! `NUMBER` is also written in hexadecimal, with `X`s (2026-12-30).
//! Forms that aren't recorded are refused.

use std::fmt::Write as _;
use std::sync::Arc;

use arrow::array::{Array, Decimal128Array, Float64Array, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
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
    /// Whether the `T` and the `M` of `TM9` or `TME` are small, which the
    /// exponent's `E`, `INF` and `NAN` follow.
    small: (bool, bool),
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
fn parse(text: &str, kind: &str) -> Result<Option<Written>> {
    if text.is_empty() {
        return Ok(None);
    }
    let format = number_format::parse(text, false, true).map_err(|refused| match refused {
        Refused::Model(reason) => external(SfError::new(
            "100138",
            "22007",
            format!("Bad output format model '{text}' for {kind}: {reason}"),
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
    // `EEEE` in small letters writes a small `e`; in both cases it isn't recorded.
    let scientific = matches!(format.digits, Digits::Decimal { exponent: true, .. });
    // The digit before the point is recorded as a `9` alone.
    let zero = bare.trim_start_matches("FM").starts_with('0');
    let one_case = text.contains("EEEE") != text.contains("eeee");
    if scientific && (zero || !bare.contains("EEEE") || !one_case) {
        return Err(unknown(text));
    }
    let upper = text.to_ascii_uppercase();
    let small_at = |at: usize| text[at..].starts_with(|c: char| c.is_ascii_lowercase());
    let small = upper.find("TM").map_or_else(
        || (scientific && text.contains("eeee"), false),
        |at| (small_at(at), small_at(at + 1)),
    );
    let written = Written {
        format,
        filled,
        small,
    };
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
    let minimal = !bare.contains("TM") || matches!(bare, "TM" | "TM9" | "TME" | "FMTME");
    blank && minimal && !part.contains([',', 'G']) && !doubled.iter().any(|d| bare.contains(d))
}

impl Written {
    fn recorded(&self) -> bool {
        let Written { format, filled, .. } = self;
        let (before, after) = (&format.before, &format.after);
        match &format.digits {
            Digits::Decimal {
                most,
                exponent,
                groups,
                ..
            } => {
                let bare = before.is_empty() && after.is_empty();
                // With `EEEE` one digit before the point is recorded, and nothing else.
                if *exponent {
                    return *most == 1 && groups.is_empty() && bare && !format.blank;
                }
                *most > 0 && (!format.blank || bare) && placed(before, after, *filled)
            }
            Digits::Minimal { .. } => !format.blank && before.is_empty() && after.is_empty(),
            // Past 32 places only spaces are recorded, up to 36 places.
            Digits::Hex { least, lower, .. } => {
                let sign = |i: &Item| *i == Item::Sign;
                let narrow = *least <= 32 && lower.len() <= 64;
                narrow && !format.blank && before.iter().all(sign) && after.iter().all(sign)
            }
        }
    }

    /// The number `unscaled` × 10^-`scale` in this format. `minus` is the sign
    /// of a `FLOAT`, which a zero has too.
    fn write(&self, unscaled: i128, scale: u32, minus: bool) -> Option<String> {
        if let Digits::Minimal { exponent: true } = self.format.digits {
            let sign = if minus || unscaled < 0 { "-" } else { "" };
            let digits = unscaled.unsigned_abs().to_string();
            // The places of the first digit; zero has the exponent 0.
            let places = i64::try_from(digits.len()).ok()? - 1 - i64::from(scale);
            let places = if unscaled == 0 { 0 } else { places };
            return Some(format!("{sign}{}", self.with_exponent(&digits, places)));
        }
        if let Digits::Hex { least, lower, .. } = &self.format.digits {
            return self.write_hex(unscaled, scale, *least, lower);
        }
        if let Digits::Decimal { exponent: true, .. } = self.format.digits {
            return self.scientific_number(unscaled, scale, minus);
        }
        let Digits::Decimal {
            most,
            least,
            groups,
            fraction,
            ..
        } = &self.format.digits
        else {
            let sign = if minus && unscaled == 0 { "-" } else { "" };
            return Some(format!("{sign}{}", plain(unscaled, scale)));
        };
        // `B`: a whole part of zero doesn't show.
        let (most, least) = (*most, if self.format.blank { 0 } else { *least });
        let mut scale = scale;
        let mut unscaled = unscaled;
        if self.format.after.contains(&Item::Percent) {
            let shift = 2u32.saturating_sub(scale);
            unscaled = unscaled.checked_mul(10i128.pow(shift))?;
            scale = scale.saturating_sub(2);
        }
        let negative = minus || unscaled < 0;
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

impl Written {
    /// `INF`, `-INF` or `NAN` as `TM9` and `TME` write them.
    fn word(&self, nan: bool, minus: bool) -> String {
        let word = match (self.small, nan) {
            ((false, false), false) => "INF",
            ((false, false), true) => "NAN",
            ((true, true), false) => "inf",
            ((true, true), true) => "nan",
            ((false, true), false) => "Inf",
            ((false, true), true) => "NaN",
            ((true, false), false) => "iNF",
            ((true, false), true) => "nAn",
        };
        let sign = if minus && !nan { "-" } else { "" };
        format!("{sign}{word}")
    }

    /// `digits`, the first of which stands for 10^`exponent`, as `TME` writes them.
    fn with_exponent(&self, digits: &str, exponent: i64) -> String {
        let (first, rest) = digits.split_at(1);
        let rest = rest.trim_end_matches('0');
        let point = if rest.is_empty() { "" } else { "." };
        let e = if self.small.0 { 'e' } else { 'E' };
        format!("{first}{point}{rest}{e}{exponent}")
    }

    /// `unscaled` × 10^-`scale` as `9.99EEEE` writes it.
    fn scientific_number(&self, unscaled: i128, scale: u32, minus: bool) -> Option<String> {
        let digits = unscaled.unsigned_abs().to_string();
        let exponent = if unscaled == 0 {
            0
        } else {
            i64::try_from(digits.len()).ok()? - 1 - i64::from(scale)
        };
        self.scientific(minus || unscaled < 0, &digits, exponent)
    }

    /// `digits`, the first of which stands for 10^`exponent`, as `9.99EEEE` writes
    /// them: rounded half away from zero to one digit and the format's decimals
    /// (recorded 2027-01-01, #1716).
    fn scientific(&self, negative: bool, digits: &str, exponent: i64) -> Option<String> {
        let Digits::Decimal { fraction, .. } = &self.format.digits else {
            return None;
        };
        let (places, least) = fraction.unwrap_or((0, 0));
        let kept = places + 1;
        let padded = format!("{digits:0<width$}", width = kept + 1);
        let up = padded.as_bytes().get(kept).is_some_and(|d| *d >= b'5');
        let mut number = padded.get(..kept)?.parse::<u128>().ok()? + u128::from(up);
        let mut exponent = exponent;
        if number.to_string().len() > kept {
            number /= 10;
            exponent += 1;
        }
        let text = format!("{number:0>kept$}");
        let (whole, part) = text.split_at(1);
        let shown = part.trim_end_matches('0').len().max(least);
        let mut out = String::new();
        out.push_str(match (negative, self.filled) {
            (true, _) => "-",
            (false, false) => " ",
            (false, true) => "",
        });
        out.push_str(whole);
        if fraction.is_some() {
            out.push('.');
            out.push_str(part.get(..shown)?);
        }
        if !self.filled {
            out.push_str(&" ".repeat(places - shown));
        }
        out.push(if self.small.0 { 'e' } else { 'E' });
        out.push(if exponent < 0 { '-' } else { '+' });
        match exponent.unsigned_abs() {
            power @ 0..100 => write!(out, "{power:02}").ok()?,
            _ => out.push_str("##"),
        }
        Some(out)
    }

    /// `unscaled` × 10^-`scale`, rounded half away from zero, in the places
    /// of an `X` format. Without `S` a negative number is its two's
    /// complement, of 32 digits at most.
    fn write_hex(
        &self,
        unscaled: i128,
        scale: u32,
        least: usize,
        lower: &[bool],
    ) -> Option<String> {
        let unit = 10_u128.checked_pow(scale)?;
        let value = unscaled.unsigned_abs();
        let magnitude = value / unit + u128::from(value % unit >= unit - unit / 2 && scale > 0);
        let signed = [&self.format.before, &self.format.after]
            .iter()
            .any(|items| items.contains(&Item::Sign));
        let places = lower.len();
        let width = places.min(32);
        let limit = u32::try_from(4 * width)
            .ok()
            .and_then(|bits| 1_u128.checked_shl(bits));
        let digits = if limit.is_some_and(|limit| magnitude >= limit) {
            None
        } else if unscaled < 0 && magnitude > 0 && !signed {
            // `limit` is 2^128 for 32 places, which wraps to zero.
            Some(limit.unwrap_or(0).wrapping_sub(magnitude))
        } else {
            Some(magnitude)
        };
        let body: String = match digits {
            None => "#".repeat(places),
            Some(digits) => {
                let text = format!("{digits:X}");
                let text = format!("{text:0>least$}");
                let skipped = places.checked_sub(text.len())?;
                text.chars()
                    .zip(&lower[skipped..])
                    .map(|(c, lower)| if *lower { c.to_ascii_lowercase() } else { c })
                    .collect()
            }
        };
        let sign = if unscaled < 0 { "-" } else { "+" };
        let before = self.format.before.contains(&Item::Sign);
        let after = self.format.after.contains(&Item::Sign);
        let mut out = String::new();
        if !self.filled {
            out.push_str(&" ".repeat(places.saturating_sub(body.len())));
        }
        if before {
            out.push_str(sign);
        }
        out.push_str(&body);
        if after {
            out.push_str(sign);
        }
        Some(out)
    }

    /// `x` in this format: its 16 significant digits, written as a number's. A
    /// value too large for the format, or none at all, fills it with `#`s.
    fn write_float(&self, x: f64) -> Option<String> {
        let minus = x.is_sign_negative() && !x.is_nan();
        // No `FLOAT` is written in hexadecimal, not even 0 (recorded 2027-01-01,
        // #1716): every place is a `#`, beside the sign that `S` asks for.
        if let Digits::Hex { lower, .. } = &self.format.digits {
            let sign = |items: &[Item]| {
                let asked = items.contains(&Item::Sign);
                asked.then_some(if minus { "-" } else { "+" })
            };
            let before = sign(&self.format.before).unwrap_or_default();
            let after = sign(&self.format.after).unwrap_or_default();
            return Some(format!("{before}{}{after}", "#".repeat(lower.len())));
        }
        if let Digits::Minimal { exponent: true } = self.format.digits
            && x.is_finite()
        {
            // Any size, from the same 16 significant digits.
            let text = format!("{:.15e}", x.abs());
            let (mantissa, exponent) = text.split_once('e')?;
            let sign = if minus { "-" } else { "" };
            let digits = mantissa.replace('.', "");
            let written = self.with_exponent(&digits, exponent.parse().ok()?);
            return Some(format!("{sign}{written}"));
        }
        if let Digits::Decimal { exponent: true, .. } = self.format.digits {
            // Nothing is recorded of `inf` and `NaN`.
            if !x.is_finite() {
                return None;
            }
            let text = format!("{:.15e}", x.abs());
            let (mantissa, exponent) = text.split_once('e')?;
            let digits = mantissa.replace('.', "");
            return self.scientific(minus, &digits, exponent.parse().ok()?);
        }
        let layout = matches!(self.format.digits, Digits::Decimal { .. });
        let sign = |n: i128| if minus { -n } else { n };
        let exact = x.is_finite().then(|| digits(x)).flatten();
        // No layout has 37 places, so a smaller value shows as nothing there;
        // without a layout, its digits would be cut.
        let exact = exact.and_then(|(unscaled, scale)| match scale.checked_sub(37) {
            None | Some(0) => Some((unscaled, scale)),
            Some(cut) if layout => {
                let unit = 10_i128.checked_pow(cut);
                let half_up = |unit: i128| (unscaled + unit / 2) / unit;
                Some((unit.map_or(0, half_up), 37))
            }
            Some(_) => None,
        });
        let written = exact.and_then(|(unscaled, scale)| self.write(sign(unscaled), scale, minus));
        if written.is_some() {
            return written;
        }
        let Digits::Decimal { most, .. } = &self.format.digits else {
            // Of such a value without a layout, nothing is recorded.
            return (!x.is_finite()).then(|| self.word(x.is_nan(), minus));
        };
        // One digit more than the format has.
        let over = 10_i128.checked_pow(u32::try_from(*most).ok()?)?;
        self.write(sign(over), 0, minus)
    }
}

/// The 16 significant digits of the finite `x`, without its sign, as
/// `unscaled` × 10^-`scale`; `None` if it has more digits than an `i128` holds.
fn digits(x: f64) -> Option<(i128, u32)> {
    let text = format!("{:.15e}", x.abs());
    let (mantissa, exponent) = text.split_once('e')?;
    let mut unscaled: i128 = mantissa.replace('.', "").parse().ok()?;
    let mut scale = 15 - exponent.parse::<i64>().ok()?;
    while unscaled % 10 == 0 && scale > 0 {
        unscaled /= 10;
        scale -= 1;
    }
    if scale < 0 {
        let unit = 10_i128.checked_pow(u32::try_from(-scale).ok()?)?;
        return Some((unscaled.checked_mul(unit)?, 0));
    }
    Some((unscaled, u32::try_from(scale).ok()?))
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
    let kind = if ty.is_floating() { "REAL" } else { "FIXED" };
    if let Some(format) = crate::arith::string_literal(&format) {
        parse(format, kind)?;
    }
    let value = match ty {
        DataType::Decimal128(_, scale) if *scale >= 0 => value,
        ty if ty.is_integer() => datafusion::logical_expr::cast(value, DataType::Decimal128(38, 0)),
        ty if ty.is_floating() => datafusion::logical_expr::cast(value, DataType::Float64),
        _ => {
            return Err(external(SfError::not_supported(
                "TO_CHAR with a format of this type",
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

    /// `VARCHAR` of the greatest length, whatever the format (recorded 2027-01-01,
    /// #1716).
    fn return_field_from_args(&self, _args: ReturnFieldArgs) -> Result<FieldRef> {
        let field = Field::new(NAME, DataType::Utf8, true);
        Ok(Arc::new(crate::sized::longest(field)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = args.number_rows;
        let [value, format] =
            <[ColumnarValue; 2]>::try_from(args.args).map_err(|_| internal("two arguments"))?;
        let value = value.to_array(rows)?;
        let floats = value.as_any().downcast_ref::<Float64Array>();
        let numbers = value.as_any().downcast_ref::<Decimal128Array>();
        let (kind, scale) = match numbers {
            Some(n) => (
                "FIXED",
                u32::try_from(n.scale()).map_err(|_| internal("a scale"))?,
            ),
            None => ("REAL", 0),
        };
        let formats = Texts::new(&format)?;
        let mut parsed: Option<(&str, Option<Written>)> = None;
        let mut out = Vec::with_capacity(rows);
        for row in 0..rows {
            let Some(text) = formats.get(row) else {
                out.push(None);
                continue;
            };
            if value.is_null(row) {
                out.push(None);
                continue;
            }
            if parsed.as_ref().is_none_or(|(of, _)| *of != text) {
                parsed = Some((text, parse(text, kind)?));
            }
            let written = match parsed.as_ref() {
                Some((_, Some(format))) => match (numbers, floats) {
                    (Some(n), _) => format.write(n.value(row), scale, false),
                    (_, Some(f)) => format.write_float(f.value(row)),
                    _ => return Err(internal("a number")),
                }
                .ok_or_else(|| unknown(text))?,
                _ => String::new(),
            };
            out.push(Some(written));
        }
        Ok(ColumnarValue::Array(Arc::new(StringArray::from(out))))
    }
}
