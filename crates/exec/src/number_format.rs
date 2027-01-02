//! The number formats of `TO_NUMBER` and `TO_DOUBLE`, such as `$99,999.99`.
//!
//! A format is digits (`9`, and `0` from which on digits are required), group
//! and decimal separators, a few signs and marks around them, `TM9` and `TME`,
//! or hexadecimal `X`s (recorded on Snowflake 2026-12-26,
//! `recorded_calls/number_formats.txt`). What isn't recorded is refused, so
//! that no text is read other than Snowflake reads it.

use std::sync::Arc;

use arrow::array::{Array, Decimal128Array, Float64Array};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility, lit,
};
use snowmock_core::SfError;

use crate::args::{self, Texts};
use crate::cast;

pub(crate) const NAME: &str = "snowmock_parse_number";

/// Why a format or a text is no good.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Refused {
    /// `100137`, with the reason.
    Model(String),
    /// A form that isn't recorded.
    Unknown,
}

/// A sign or mark before or after the digits.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item {
    Dollar,
    /// `S`: a sign has to be there.
    Sign,
    /// `MI`: a minus may be there.
    Minus,
    Percent,
    /// Text that has to be there.
    Text(String),
    /// Spaces; a text that is read has any number of them, at least one.
    Spaces(usize),
}

#[derive(Debug, PartialEq)]
pub(crate) enum Digits {
    Decimal {
        /// How many digits there can be and have to be before the point.
        most: usize,
        least: usize,
        /// The digits after each group separator, up to the point.
        groups: Vec<usize>,
        /// The same after the point, if the format has one.
        fraction: Option<(usize, usize)>,
        /// `EEEE`: the text has an exponent.
        exponent: bool,
    },
    /// `TM9`, or with `exponent` `TME`.
    Minimal { exponent: bool },
    Hex {
        most: usize,
        least: usize,
        /// Whether the digit of each place is written in lower case, from
        /// the first.
        lower: Vec<bool>,
    },
}

#[derive(Debug, PartialEq)]
pub(crate) struct Format {
    pub(crate) before: Vec<Item>,
    pub(crate) digits: Digits,
    pub(crate) after: Vec<Item>,
    /// `B`: a blank text is zero.
    pub(crate) blank: bool,
}

/// The digits of a text, `-12.5e3`.
#[derive(Debug, PartialEq)]
enum Read {
    Decimal {
        negative: bool,
        whole: String,
        fraction: String,
        exponent: i32,
    },
    Hex {
        negative: bool,
        value: u128,
    },
    /// `inf`, which `TM9` reads for a `FLOAT`.
    Infinite {
        negative: bool,
    },
}

fn model(reason: &str, what: &str) -> Refused {
    Refused::Model(format!("{reason}: '{what}'"))
}

/// The elements of a format as they are found.
#[derive(Default)]
struct Elements<'a> {
    before: Vec<Item>,
    after: Vec<Item>,
    blank: bool,
    /// Digit characters, group separators and the point, in order.
    digits: String,
    exponent: bool,
    /// `TM`, and whether it is `TME`.
    minimal: Option<bool>,
    seen: Vec<&'a str>,
    /// Whether something followed the digits, so no digit may.
    closed: bool,
}

impl Elements<'_> {
    /// Notes `element`, which may stand once.
    fn once(&mut self, element: &'static str) -> Result<(), Refused> {
        let conflicts = match element {
            "S" => "MI",
            "MI" => "S",
            _ => "",
        };
        if self.seen.contains(&element) {
            return Err(model("format element occurs more than once", element));
        }
        if self.seen.contains(&conflicts) {
            let reason = "format element conflicts with preceding element(s)";
            return Err(model(reason, element));
        }
        self.seen.push(element);
        Ok(())
    }

    fn item(&mut self, item: Item) {
        if self.digits.is_empty() && self.minimal.is_none() {
            self.before.push(item);
        } else {
            self.closed = true;
            self.after.push(item);
        }
    }

    fn digit(&mut self, c: char, text: &str) -> Result<(), Refused> {
        let c = match c {
            'g' | 'G' => ',',
            'd' | 'D' => '.',
            c => c,
        };
        if c == '.' {
            self.once(".")?;
        }
        if self.minimal.is_some() {
            return Err(mixed_minimal(text));
        }
        if self.closed || self.exponent {
            return Err(Refused::Unknown);
        }
        self.digits.push(c);
        Ok(())
    }

    /// Reads the element that `rest` of the format `text` begins with, and
    /// gives its length.
    fn read(&mut self, rest: &str, text: &str) -> Result<usize, Refused> {
        let Some(c) = rest.chars().next() else {
            return Ok(0);
        };
        let starts = |word: &str| {
            rest.get(..word.len())
                .is_some_and(|next| next.eq_ignore_ascii_case(word))
        };
        let numeric = !self.digits.is_empty() || self.minimal.is_some();
        Ok(if starts("FM") {
            2
        } else if starts("EEEE") && numeric && !self.closed {
            self.once("EEEE")?;
            self.exponent = true;
            4
        } else if starts("TM") {
            if !self.digits.is_empty() {
                return Err(mixed_minimal(text));
            }
            self.once("TM")?;
            self.minimal = Some(starts("TME"));
            if starts("TM9") || starts("TME") { 3 } else { 2 }
        } else if starts("MI") {
            self.once("MI")?;
            self.item(Item::Minus);
            2
        } else if starts("S") {
            self.once("S")?;
            self.item(Item::Sign);
            1
        } else if starts("B") {
            self.once("B")?;
            self.blank = true;
            1
        } else if matches!(c, '9' | '0' | 'x' | 'X' | ',' | 'g' | 'G' | '.' | 'd' | 'D') {
            self.digit(c, text)?;
            1
        } else if c == '$' {
            self.once("$")?;
            self.item(Item::Dollar);
            1
        } else if c == '%' {
            self.once("%")?;
            self.item(Item::Percent);
            1
        } else if c == '"' {
            let Some(end) = rest[1..].find('"') else {
                return Err(model("missing closing \" in the literal", text));
            };
            self.item(Item::Text(rest[1..=end].to_string()));
            end + 2
        } else if c == ' ' {
            let spaces = rest.len() - rest.trim_start_matches(' ').len();
            self.item(Item::Spaces(spaces));
            spaces
        } else if matches!(c, '-' | ':' | ';' | '/' | '(' | ')') {
            self.item(Item::Text(c.to_string()));
            1
        } else if c == '#' {
            let reason = "invalid character in the format string";
            return Err(Refused::Model(reason.to_string()));
        } else if c.is_ascii_alphanumeric() {
            return Err(model("invalid numeric format keyword", rest));
        } else {
            return Err(Refused::Unknown);
        })
    }
}

fn mixed_minimal(text: &str) -> Refused {
    let reason = "cannot mix TM and digit-based numeric format elements";
    model(reason, text)
}

/// The elements of `text`, a format.
///
/// With `writing`, the format is for a number to be written.
pub(crate) fn parse(text: &str, double: bool, writing: bool) -> Result<Format, Refused> {
    let mut found = Elements::default();
    let mut rest = text;
    while !rest.is_empty() {
        let length = found.read(rest, text)?;
        rest = &rest[length..];
    }
    // `TM` beside `EEEE`, and a space in a format that also asks for a mark
    // before the number (the spaces after that mark are skipped), aren't
    // recorded.
    let spaced = found.before.iter().any(|i| matches!(i, Item::Spaces(_)));
    let marked = |i: &Item| matches!(i, Item::Dollar | Item::Sign | Item::Minus);
    if (found.minimal.is_some() && found.exponent)
        || (!writing && spaced && found.before.iter().any(marked))
    {
        return Err(Refused::Unknown);
    }
    // A `$` before the sign of `S` or `MI` doesn't read what one expects, and
    // isn't recorded well.
    let at = |wanted: &[Item]| found.before.iter().position(|i| wanted.contains(i));
    if let (Some(dollar), Some(sign)) = (at(&[Item::Dollar]), at(&[Item::Sign, Item::Minus]))
        && !writing
        && dollar < sign
    {
        return Err(Refused::Unknown);
    }
    let digits = match found.minimal {
        Some(exponent) => Digits::Minimal { exponent },
        None if found.digits.contains(['x', 'X']) => {
            hex(text, &found.digits, found.exponent, double)?
        }
        None => decimal(text, &found.digits, found.exponent)?,
    };
    Ok(Format {
        before: found.before,
        digits,
        after: found.after,
        blank: found.blank,
    })
}

fn hex(text: &str, digits: &str, exponent: bool, double: bool) -> Result<Digits, Refused> {
    if digits.contains(['9', '.']) || exponent {
        return Err(model(
            "cannot mix hexadecimal and decimal format elements",
            text,
        ));
    }
    if digits.contains(',') {
        return Err(model(
            "hexadecimal digit group separators are not supported",
            text,
        ));
    }
    if double {
        let missing = "missing required input format element(s)";
        return Err(Refused::Model(missing.to_string()));
    }
    let most = digits.len();
    let least = digits.find('0').map_or(1, |at| most - at);
    // A `0` has the case of the next `X` to its right.
    let mut case = false;
    let mut lower: Vec<bool> = digits
        .chars()
        .rev()
        .map(|c| {
            if c != '0' {
                case = c == 'x';
            }
            case
        })
        .collect();
    lower.reverse();
    Ok(Digits::Hex { most, least, lower })
}

fn decimal(text: &str, digits: &str, exponent: bool) -> Result<Digits, Refused> {
    let (whole, fraction) = match digits.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (digits, None),
    };
    let number = |s: &str| s.bytes().filter(u8::is_ascii_digit).count();
    let most = number(whole);
    let after = fraction.map_or(0, number);
    if most + after == 0 {
        if text.is_empty() {
            let missing = "missing required input format element(s)";
            return Err(Refused::Model(missing.to_string()));
        }
        return Err(model("no digit format elements in a numeric format", text));
    }
    if most + after > 38 {
        return Err(model("too many digits in numeric format", text));
    }
    // A separator before every digit is a blank when it is a `G`, which is recorded;
    // one written `,` shows, which isn't understood.
    let upper = text.to_ascii_uppercase();
    let leading = upper.trim_start_matches("FM").trim_start_matches('$');
    // A second separator beside it isn't recorded, and neither is a format with no
    // digit before the point.
    let first_is_g = leading.starts_with('G') && !whole.starts_with(",,") && number(whole) > 0;
    if (whole.starts_with(',') && !first_is_g)
        || fraction.is_some_and(|f| f.contains(',') && after > 0)
    {
        return Err(Refused::Unknown);
    }
    let least = whole.find('0').map_or(1, |at| number(&whole[at..]).max(1));
    let groups = whole
        .match_indices(',')
        .map(|(at, _)| number(&whole[at..]))
        .collect();
    let fraction = fraction.map(|f| {
        let least = f.rfind('0').map_or(0, |at| number(&f[..=at]));
        (number(f), least)
    });
    Ok(Digits::Decimal {
        most,
        least,
        groups,
        fraction,
        exponent,
    })
}

/// A text as it is read, from the front.
struct Cursor<'a>(&'a str);

impl<'a> Cursor<'a> {
    fn spaces(&mut self) -> bool {
        let trimmed = self.0.trim_start_matches(' ');
        let some = trimmed.len() < self.0.len();
        self.0 = trimmed;
        some
    }

    fn take(&mut self, c: char) -> bool {
        self.0.strip_prefix(c).map(|rest| self.0 = rest).is_some()
    }

    /// Whether it was a `+` (`false`) or `-` (`true`).
    fn sign(&mut self) -> Option<bool> {
        if self.take('-') {
            Some(true)
        } else {
            self.take('+').then_some(false)
        }
    }

    fn while_(&mut self, keep: impl Fn(char) -> bool) -> &'a str {
        let end = self.0.find(|c| !keep(c)).unwrap_or(self.0.len());
        let (taken, rest) = self.0.split_at(end);
        self.0 = rest;
        taken
    }
}

/// The sign and `%` that the text has shown.
struct Marks {
    negative: bool,
    percent: bool,
}

impl Marks {
    /// Whether `text` goes on with `item`, which is taken off it.
    fn take(&mut self, item: &Item, text: &mut Cursor<'_>) -> Result<bool, Refused> {
        Ok(match item {
            Item::Sign => {
                let sign = text.sign();
                self.negative = sign.unwrap_or(self.negative);
                sign.is_some()
            }
            Item::Minus => {
                self.negative |= text.take('-');
                true
            }
            Item::Percent => {
                self.percent = true;
                text.take('%')
            }
            Item::Dollar => text.take('$'),
            Item::Text(wanted) => literal(text, wanted)?,
            Item::Spaces(_) => text.spaces(),
        })
    }
}

impl Format {
    /// What `text` says in this format; `None` where it doesn't fit, and `Err`
    /// where it isn't recorded whether it does.
    fn read(&self, text: &str, double: bool) -> Result<Option<Read>, Refused> {
        if self.blank && text.trim_matches(' ').is_empty() {
            // Only `B` among digits is recorded.
            if !(self.before.is_empty()
                && self.after.is_empty()
                && matches!(self.digits, Digits::Decimal { .. }))
            {
                return Err(Refused::Unknown);
            }
            return Ok(Some(Read::Decimal {
                negative: false,
                whole: "0".to_string(),
                fraction: String::new(),
                exponent: 0,
            }));
        }
        let mut text = Cursor(text);
        let mut negative = false;
        let percent = false;
        let signed = self
            .before
            .iter()
            .chain(&self.after)
            .any(|i| matches!(i, Item::Sign | Item::Minus));
        if !matches!(self.before.first(), Some(Item::Spaces(_))) {
            text.spaces();
        }
        // Without `S` or `MI` a sign comes before everything.
        if !signed && let Some(sign) = text.sign() {
            // A format of hexadecimal digits alone takes no sign (recorded
            // 2027-01-01, #1716).
            let hex = matches!(self.digits, Digits::Hex { .. });
            if hex && !self.blank && self.before.is_empty() && self.after.is_empty() {
                return Ok(None);
            }
            // Where it goes beside a literal or a space isn't recorded, nor a
            // sign of hexadecimal digits without `S`.
            let unclear = |i: &Item| matches!(i, Item::Text(_));
            if self.before.iter().chain(&self.after).any(unclear)
                || matches!(self.before.first(), Some(Item::Spaces(_)))
                || matches!(self.digits, Digits::Hex { .. })
            {
                return Err(Refused::Unknown);
            }
            negative = sign;
            text.spaces();
        }
        let mut marks = Marks { negative, percent };
        for item in &self.before {
            if !marks.take(item, &mut text)? {
                return Ok(None);
            }
            // Spaces after a `$` are skipped.
            if *item == Item::Dollar {
                text.spaces();
            }
        }
        let Some(mut number) = self.number(&mut text, double) else {
            return Ok(None);
        };
        for item in &self.after {
            if !marks.take(item, &mut text)? {
                return Ok(None);
            }
        }
        let Marks { negative, percent } = marks;
        text.spaces();
        if !text.0.is_empty() {
            return Ok(None);
        }
        // Past 127 bits only 32 `F`s are recorded, which are -1.
        if let Read::Hex { value, .. } = number
            && i128::try_from(value).is_err()
            && (value != u128::MAX || negative)
        {
            return Err(Refused::Unknown);
        }
        match &mut number {
            Read::Decimal {
                negative: n,
                exponent,
                ..
            } => {
                *n = negative;
                if percent {
                    *exponent = exponent.saturating_sub(2);
                }
            }
            Read::Hex { negative: n, .. } | Read::Infinite { negative: n } => {
                if percent {
                    return Err(Refused::Unknown);
                }
                *n = negative;
            }
        }
        Ok(Some(number))
    }

    fn number(&self, text: &mut Cursor<'_>, double: bool) -> Option<Read> {
        let digit = |c: char| c.is_ascii_digit();
        match &self.digits {
            Digits::Hex { most, least, .. } => {
                let digits = text.while_(|c| c.is_ascii_hexdigit());
                if digits.len() < *least || digits.len() > (*most).min(32) {
                    return None;
                }
                Some(Read::Hex {
                    negative: false,
                    value: u128::from_str_radix(digits, 16).ok()?,
                })
            }
            Digits::Minimal { exponent } => {
                if double
                    && text
                        .0
                        .get(..3)
                        .is_some_and(|w| w.eq_ignore_ascii_case("inf"))
                {
                    text.0 = &text.0[3..];
                    return Some(Read::Infinite { negative: false });
                }
                let whole = text.while_(digit);
                if whole.is_empty() {
                    return None;
                }
                let fraction = if text.take('.') {
                    text.while_(digit)
                } else {
                    ""
                };
                let exponent = if *exponent { power(text)? } else { 0 };
                Some(decimal_read(whole.to_string(), fraction, exponent))
            }
            Digits::Decimal {
                most,
                least,
                groups,
                fraction,
                exponent,
            } => {
                let grouped = text.while_(|c| c.is_ascii_digit() || c == ',');
                let whole: String = grouped.chars().filter(char::is_ascii_digit).collect();
                if whole.len() < *least || whole.len() > *most {
                    return None;
                }
                if grouped.starts_with(',') || grouped.ends_with(',') || grouped.contains(",,") {
                    return None;
                }
                // A separator stands where the format has one, counted from the point.
                let misplaced = grouped.match_indices(',').any(|(at, _)| {
                    let left = grouped[at..].chars().filter(char::is_ascii_digit).count();
                    !groups.contains(&left)
                });
                if misplaced {
                    return None;
                }
                let point = fraction.is_some() && text.take('.');
                let decimals = if point { text.while_(digit) } else { "" };
                if let Some((most, least)) = fraction
                    && (decimals.len() > *most || decimals.len() < *least)
                {
                    return None;
                }
                let exponent = if *exponent { power(text)? } else { 0 };
                Some(decimal_read(whole, decimals, exponent))
            }
        }
    }
}

fn decimal_read(whole: String, fraction: &str, exponent: i32) -> Read {
    Read::Decimal {
        negative: false,
        whole,
        fraction: fraction.to_string(),
        exponent,
    }
}

/// `E+10`.
fn power(text: &mut Cursor<'_>) -> Option<i32> {
    if !(text.take('e') || text.take('E')) {
        return None;
    }
    let negative = text.sign() == Some(true);
    let digits = text.while_(|c| c.is_ascii_digit());
    if digits.is_empty() {
        return None;
    }
    let power: i32 = digits.parse().unwrap_or(i32::MAX);
    Some(if negative { -power } else { power })
}

/// Whether `wanted` is next; the case of a letter counts in a way that isn't
/// recorded well.
fn literal(text: &mut Cursor<'_>, wanted: &str) -> Result<bool, Refused> {
    let Some(next) = text.0.get(..wanted.len()) else {
        return Ok(false);
    };
    if next == wanted {
        text.0 = &text.0[wanted.len()..];
        Ok(true)
    } else if next.eq_ignore_ascii_case(wanted) {
        Err(Refused::Unknown)
    } else {
        Ok(false)
    }
}

/// `read` with `scale` digits after the point, rounded half away from zero;
/// `None` past 128 bits.
fn fixed(read: &Read, scale: i8) -> Option<i128> {
    let scale = i32::from(scale);
    match read {
        Read::Infinite { .. } => None,
        #[allow(clippy::cast_possible_wrap)]
        Read::Hex { negative, value } => {
            // 32 `F`s are -1, as two's complement has it.
            let value = *value as i128;
            let value = if *negative {
                value.checked_neg()?
            } else {
                value
            };
            value.checked_mul(10_i128.checked_pow(scale.try_into().ok()?)?)
        }
        Read::Decimal {
            negative,
            whole,
            fraction,
            exponent,
        } => {
            let digits = format!("{whole}{fraction}");
            let digits = digits.trim_start_matches('0');
            if digits.is_empty() {
                return Some(0);
            }
            // How many of `digits` come before the last place kept.
            let dropped = i32::try_from(fraction.len())
                .ok()?
                .saturating_sub(*exponent)
                .saturating_sub(scale);
            let length = i32::try_from(digits.len()).ok()?;
            let kept = length.saturating_sub(dropped);
            if kept > 39 {
                return None;
            }
            let number = if dropped <= 0 {
                let zeros = u32::try_from(dropped.checked_neg()?).ok()?;
                digits
                    .parse::<i128>()
                    .ok()?
                    .checked_mul(10_i128.checked_pow(zeros)?)?
            } else if kept < 0 {
                0
            } else {
                let (kept, rest) = digits.split_at(usize::try_from(kept).ok()?);
                let kept: i128 = if kept.is_empty() {
                    0
                } else {
                    kept.parse().ok()?
                };
                kept.checked_add(i128::from(rest.starts_with(['5', '6', '7', '8', '9'])))?
            };
            Some(if *negative { -number } else { number })
        }
    }
}

fn float(read: &Read) -> f64 {
    match read {
        Read::Infinite { negative: false } => f64::INFINITY,
        Read::Infinite { negative: true } => f64::NEG_INFINITY,
        #[allow(clippy::cast_precision_loss)]
        Read::Hex { negative, value } => {
            let value = *value as f64;
            if *negative { -value } else { value }
        }
        Read::Decimal {
            negative,
            whole,
            fraction,
            exponent,
        } => {
            let sign = if *negative { "-" } else { "" };
            format!("{sign}{whole}.{fraction}e{exponent}")
                .parse()
                .unwrap_or(f64::NAN)
        }
    }
}

/// `value` read in `format` as `to`, a `NUMBER` or a `FLOAT`; NULL where it
/// can't be if `try_`.
pub(crate) fn call(value: Expr, format: Expr, to: &DataType, try_: bool) -> Expr {
    ScalarUDF::from(ParseNumber {
        to: to.clone(),
        signature: Signature::any(3, Volatility::Immutable),
    })
    .call(vec![value, format, lit(try_)])
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ParseNumber {
    to: DataType,
    signature: Signature,
}

fn sf(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

impl ParseNumber {
    fn refused(&self, format: &str, refused: Refused) -> DataFusionError {
        sf(match refused {
            Refused::Model(reason) => {
                let kind = if self.to == DataType::Float64 {
                    "REAL"
                } else {
                    "FIXED"
                };
                let message = format!("Bad input format model '{format}' for {kind}: {reason}");
                SfError::new("100137", "22007", message)
            }
            Refused::Unknown => SfError::not_supported(format!("the number format '{format}'")),
        })
    }

    /// The `NUMBER` that `text`, read as `read`, is; `Ok(None)` if it doesn't fit
    /// the format.
    fn number(
        text: &str,
        read: &Read,
        precision: u8,
        scale: i8,
    ) -> Option<std::result::Result<i128, SfError>> {
        let number = fixed(read, scale)?;
        // Past the bytes that the precision is stored in, the text is refused
        // as one that doesn't fit the format.
        let width = u32::from(cast::width_of_precision(precision.into()));
        let most = i128::MAX >> (128 - 8 * width);
        if number > most || number < -most - 1 {
            return None;
        }
        Some(
            if number.unsigned_abs() < 10_u128.pow(u32::from(precision)) {
                Ok(number)
            } else {
                let message = format!("Numeric value '{text}' is out of range");
                Err(SfError::new("100039", "22003", message))
            },
        )
    }
}

impl ScalarUDFImpl for ParseNumber {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(self.to.clone())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = !matches!(
            args.scalar_arguments[2],
            Some(ScalarValue::Boolean(Some(false)))
        ) || args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(NAME, self.to.clone(), nullable)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let text = Texts::new(&call.args[0])?;
        let format = Texts::new(&call.args[1])?;
        let try_ = matches!(
            &call.args[2],
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true)))
        );
        let double = self.to == DataType::Float64;
        args::result(&call.args, call.number_rows, |rows| {
            // The format of the last row, as most calls have one only.
            let mut parsed: Option<(String, std::result::Result<Format, Refused>)> = None;
            let mut floats = Vec::new();
            let mut numbers = Vec::new();
            for row in 0..rows {
                let mut number = None;
                let mut float_value = None;
                if let (Some(text), Some(format)) = (text.get(row), format.get(row)) {
                    if parsed.as_ref().is_none_or(|(f, _)| f != format) {
                        parsed = Some((format.to_string(), parse(format, double, false)));
                    }
                    let Some((_, found)) = &parsed else {
                        continue;
                    };
                    let read = found
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|f| f.read(text, double));
                    let value = match read {
                        Err(Refused::Model(_)) if try_ => None,
                        Err(refused) => return Err(self.refused(format, refused)),
                        Ok(read) => match (read, &self.to) {
                            (Some(read), DataType::Float64) => {
                                float_value = Some(float(&read));
                                Some(())
                            }
                            (Some(read), DataType::Decimal128(p, s)) => {
                                match Self::number(text, &read, *p, *s) {
                                    Some(Ok(n)) => {
                                        number = Some(n);
                                        Some(())
                                    }
                                    Some(Err(_)) if try_ => None,
                                    Some(Err(error)) => return Err(sf(error)),
                                    None => None,
                                }
                            }
                            _ => None,
                        },
                    };
                    if value.is_none() && !try_ {
                        let message =
                            format!("Can't parse '{text}' as number with format '{format}'");
                        return Err(sf(SfError::new("100140", "22007", message)));
                    }
                }
                floats.push(float_value);
                numbers.push(number);
            }
            Ok(if double {
                Arc::new(Float64Array::from(floats)) as Arc<dyn Array>
            } else {
                let numbers: Decimal128Array = numbers.into();
                Arc::new(numbers.with_data_type(self.to.clone()))
            })
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{Refused, fixed, parse};

    fn read(format: &str, text: &str) -> Option<i128> {
        let read = parse(format, false, false)
            .unwrap()
            .read(text, false)
            .unwrap()?;
        fixed(&read, 4)
    }

    #[test]
    fn digits_and_separators() {
        for (format, text, number) in [
            ("$99,999.99", "$12,345.67", Some(123_456_700)),
            ("$99,999.99", "12,345.67", None),
            ("99,999", "12,34", None),
            ("9,9,9", "12,3", Some(1_230_000)),
            ("0999", "012", None),
            ("9099", "012", Some(120_000)),
            ("999.00", "1.2", None),
            ("999.09", "1.2", Some(12_000)),
            ("999S", "12-", Some(-120_000)),
            ("99.99%", "12.5%", Some(1_250)),
            ("9.9EEEE", "-1.2e-2", Some(-120)),
            ("SXX", "-1A", Some(-260_000)),
            // Recorded 2027-01-01: hexadecimal digits alone take no sign (#1716).
            ("XX", "-FF", None),
        ] {
            assert_eq!(read(format, text), number, "{format} {text}");
        }
    }

    #[test]
    fn what_is_not_recorded_is_refused() {
        let minus = format!("-{}", "F".repeat(32));
        let high = format!("F{}", "0".repeat(31));
        let hex = "X".repeat(32);
        for (format, text) in [
            ("TM9EEEE", "12"),
            ("$ 999", "$ 5"),
            (" 999", "-12"),
            (&format!("S{hex}"), minus.as_str()),
            (&hex, high.as_str()),
            ("B$999S", ""),
            ("BXX", "  "),
            ("999-", "-12-"),
            ("999\"x\"", "-12x"),
        ] {
            let got = parse(format, false, false).and_then(|f| f.read(text, false));
            assert_eq!(got, Err(Refused::Unknown), "{format} {text}");
        }
    }

    #[test]
    fn bad_formats() {
        for (format, reason) in [
            ("999PR", "invalid numeric format keyword: 'PR'"),
            ("9.9.9", "format element occurs more than once: '.'"),
            ("$", "no digit format elements in a numeric format: '$'"),
            ("", "missing required input format element(s)"),
        ] {
            let refused = parse(format, false, false).err();
            assert_eq!(refused, Some(Refused::Model(reason.into())), "{format}");
        }
    }
}
