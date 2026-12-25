//! The value inside a `VARIANT`, and its text forms.
//!
//! A value is read from JSON text ([`parse`]) and written in three forms:
//!
//! - [`Json::stored`], the canonical text that the engine holds and a
//!   partition stores. It has no white space, sorted keys, and every digit of
//!   a double, so [`read`] gives the same value back.
//! - [`Json::compact`], what `TO_JSON` returns: the same, with a double as
//!   Snowflake prints one.
//! - [`Json::pretty`], what a driver receives: that on several lines.
//!
//! Numbers follow Snowflake's two kinds. A number written without an exponent
//! that fits `NUMBER(38, s)` is exact, with trailing fractional zeros dropped.
//! One with an exponent, or with more digits, is a double. Snowflake prints a
//! double with 15 fractional digits and an exponent (`1.912000000000000e+02`),
//! which is one digit short of what tells two doubles apart; the stored text
//! has the shortest form that does (`1.912e2`). Either way the exponent says
//! that the number is a double.

use std::fmt::Write as _;

use snowmock_core::{SfError, Value};

/// A number inside a `VARIANT`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    /// An exact number: `unscaled / 10^scale`.
    Fixed {
        /// The value times 10^scale.
        unscaled: i128,
        /// Digits after the decimal point.
        scale: u8,
    },
    /// A double.
    Double(f64),
}

/// A semi-structured value.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    /// JSON `null`, which is a value and not SQL NULL.
    Null,
    /// The place of a SQL NULL in an array, printed as `undefined`.
    Undefined,
    /// `true` or `false`.
    Bool(bool),
    /// A number.
    Number(Number),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Json>),
    /// An object: its keys in order of their code points, each once.
    Object(Vec<(String, Json)>),
}

/// What [`parse`] does with a key that an object has twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Duplicates {
    /// Fail (`PARSE_JSON`'s default, `'s'`).
    Reject,
    /// Keep the last value (`'d'`).
    KeepLast,
}

/// Why text is not JSON, and where: Snowflake's words and its way to count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    /// What is wrong, as after `Error parsing JSON: `.
    pub reason: String,
    /// The line that the parser had come to, from 1.
    pub line: u64,
    /// How many bytes of that line it had taken; the end of the text counts
    /// as one.
    pub character: usize,
}

/// The two errors that Snowflake gives without a place.
const GARBAGE: &str = "garbage after valid input document";
const SEVERAL: &str = "more than one document in the input";

impl From<Broken> for SfError {
    fn from(broken: Broken) -> Self {
        let Broken {
            reason,
            line,
            character,
        } = broken;
        let place = match line {
            _ if reason == GARBAGE || reason == SEVERAL => String::new(),
            1 => format!(", pos {character}"),
            _ => format!(", line {line}, pos {character}"),
        };
        Self::new(
            "100069",
            "22P02",
            format!("Error parsing JSON: {reason}{place}"),
        )
    }
}

/// How deep arrays and objects can nest; deeper text fails instead of
/// exhausting the stack.
pub const MAX_DEPTH: usize = 1000;

/// Reads values as Snowflake does, which is more than JSON: names and strings
/// in single quotes, names without quotes, a comma before a `}`, no value
/// between two commas of an array, `NaN` and `Infinity`, numbers such as
/// `+1`, `.5`, `01` and `0x1F`, and any character after a backslash
/// (recorded 2026-12-25).
struct Parser<'a> {
    text: &'a str,
    pos: usize,
    duplicates: Duplicates,
}

/// Whether a word can go on with `b`.
fn in_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    /// The line of the byte at `at` and the bytes of that line before it.
    fn place(&self, at: usize) -> (u64, usize) {
        let before = &self.text.as_bytes()[..at.min(self.text.len())];
        let start = before
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |n| n + 1);
        #[allow(clippy::naive_bytecount)]
        let lines = before.iter().filter(|b| **b == b'\n').count();
        (1 + u64::try_from(lines).unwrap_or(u64::MAX), at - start)
    }

    /// The error for a parser that has taken `taken` bytes.
    fn bad(&self, reason: impl Into<String>, taken: usize) -> Broken {
        let (line, character) = self.place(taken);
        Broken {
            reason: reason.into(),
            line,
            character,
        }
    }

    /// The error for the character at the cursor, or the end of the text.
    fn here(&self, reason: impl Into<String>) -> Broken {
        let c = self.text[self.pos..].chars().next();
        self.bad(reason, self.pos + c.map_or(1, char::len_utf8))
    }

    /// The error for something at the cursor that can't come there; `what` is
    /// said of a value, which is all right in itself.
    fn unexpected(&self, what: &str) -> Broken {
        let Some(c) = self.text[self.pos..].chars().next() else {
            return self.here(what);
        };
        match c {
            '}' | ']' | '{' | '[' => self.here(format!("misplaced {c}")),
            ':' => self.here("misplaced colon"),
            ',' => self.here("misplaced comma"),
            '"' | '\'' | '-' | '+' | '.' | '_' => self.here(what),
            c if c.is_ascii_alphanumeric() => self.here(what),
            c if c.is_ascii() => self.here(format!("invalid character outside of a string: '{c}'")),
            c => self.here(format!(
                "invalid character outside of a string: U+{:04X}",
                u32::from(c)
            )),
        }
    }

    /// Fails for an array or object inside `depth` others when that is too deep.
    fn enter(&self, depth: usize) -> Result<(), Broken> {
        if depth >= MAX_DEPTH {
            return Err(self.here("nested too deep"));
        }
        Ok(())
    }

    /// The value at the cursor, which is not at white space or the end.
    fn value(&mut self, depth: usize) -> Result<Json, Broken> {
        match self.peek() {
            Some(b'"' | b'\'') => self.string().map(Json::String),
            Some(b'[') => self.array(depth),
            Some(b'{') => self.object(depth),
            Some(b'-' | b'+' | b'.' | b'0'..=b'9') => self.number(),
            Some(b) if in_word(b) => self.word(self.pos),
            _ => Err(self.unexpected("missing value")),
        }
    }

    /// The word at the cursor, which can have a sign before it, at `start`.
    fn word(&mut self, start: usize) -> Result<Json, Broken> {
        while self.peek().is_some_and(in_word) {
            self.pos += 1;
        }
        let word = &self.text[start..self.pos];
        let lower = word.to_ascii_lowercase();
        let double = |v| Ok(Json::Number(Number::Double(v)));
        match lower.as_str() {
            "null" => Ok(Json::Null),
            "true" => Ok(Json::Bool(true)),
            "false" => Ok(Json::Bool(false)),
            "undefined" => Ok(Json::Undefined),
            "nan" => double(f64::NAN),
            "infinity" | "inf" | "+infinity" | "+inf" => double(f64::INFINITY),
            "-infinity" | "-inf" => double(f64::NEG_INFINITY),
            // It has seen the character after the word.
            _ => Err(self.here(format!("unknown keyword \"{word}\""))),
        }
    }

    fn number(&mut self) -> Result<Json, Broken> {
        let start = self.pos;
        let bytes = self.text.as_bytes();
        let sign = bytes[start];
        if matches!(sign, b'-' | b'+') {
            self.pos += 1;
            match self.peek() {
                Some(b'-') => return Err(self.here("stray minus sign")),
                Some(b'+') => return Err(self.here("stray plus sign")),
                Some(b'.' | b'0'..=b'9') => {}
                Some(b) if in_word(b) => return self.word(start),
                _ => return Err(self.here("no number after a sign")),
            }
        }
        let from = self.pos;
        let hex = bytes[from] == b'0' && matches!(bytes.get(from + 1), Some(b'x' | b'X'));
        while let Some(b) = self.peek() {
            let sign = matches!(b, b'+' | b'-')
                && !hex
                && self.pos > from
                && matches!(bytes[self.pos - 1], b'e' | b'E');
            if !(in_word(b) || b == b'.' || sign) {
                break;
            }
            self.pos += 1;
        }
        let (all, digits) = (&self.text[start..self.pos], &self.text[from..self.pos]);
        let negative = sign == b'-';
        let number = if hex {
            hexadecimal(&digits[2..], all)
        } else {
            decimal(digits, all)
        };
        match number.map_err(|reason| self.here(reason))? {
            Number::Fixed { unscaled, scale } => Ok(Json::Number(Number::Fixed {
                unscaled: if negative { -unscaled } else { unscaled },
                scale,
            })),
            Number::Double(v) => Ok(Json::Number(Number::Double(if negative { -v } else { v }))),
        }
    }

    /// `count` hexadecimal digits of an escape such as `\u0041`.
    fn hex(&mut self, count: usize, form: &str) -> Result<u32, Broken> {
        let mut code = 0;
        for _ in 0..count {
            let digit = self.peek().and_then(|b| char::from(b).to_digit(16));
            let Some(digit) = digit else {
                return Err(match self.peek() {
                    None => self.here("unfinished string"),
                    Some(_) => {
                        self.here(format!("hex digit is expected in {form} escape sequence"))
                    }
                });
            };
            code = code * 16 + digit;
            self.pos += 1;
        }
        Ok(code)
    }

    /// The character after a backslash, which is behind the cursor.
    fn escape(&mut self, out: &mut String) -> Result<(), Broken> {
        let Some(c) = self.text[self.pos..].chars().next() else {
            return Err(self.here("unfinished string"));
        };
        self.pos += c.len_utf8();
        let code = match c {
            'b' => 0x8,
            'f' => 0xC,
            'n' => 0xA,
            'r' => 0xD,
            't' => 0x9,
            'x' => self.hex(2, "\\x??")?,
            'u' => self.unicode()?,
            '0'..='7' => {
                let mut code = c.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    let Some(digit) = self.peek().and_then(|b| char::from(b).to_digit(8)) else {
                        break;
                    };
                    code = code * 8 + digit;
                    self.pos += 1;
                }
                code
            }
            // Any other character stands for itself.
            c => u32::from(c),
        };
        match char::from_u32(code) {
            Some(c) => out.push(c),
            // Half of a surrogate pair: its three bytes are no character.
            None => out.push_str("\u{FFFD}\u{FFFD}\u{FFFD}"),
        }
        Ok(())
    }

    /// The code of a `\u` escape, of both when two make a surrogate pair.
    fn unicode(&mut self) -> Result<u32, Broken> {
        let form = "\\u????";
        let high = self.hex(4, form)?;
        let after = self.pos;
        if (0xD800..0xDC00).contains(&high) && self.text[after..].starts_with("\\u") {
            self.pos += 2;
            let low = self.hex(4, form)?;
            if (0xDC00..0xE000).contains(&low) {
                return Ok(0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00));
            }
            self.pos = after;
        }
        Ok(high)
    }

    /// The string whose quote, of either kind, is at the cursor.
    fn string(&mut self) -> Result<String, Broken> {
        let quote = char::from(self.text.as_bytes()[self.pos]);
        self.pos += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text[self.pos..];
            let Some(stop) = rest.find([quote, '\\', '\n', '\r']) else {
                self.pos = self.text.len();
                return Err(self.here("unfinished string"));
            };
            out.push_str(&rest[..stop]);
            self.pos += stop + 1;
            match rest.as_bytes()[stop] {
                b'\\' => self.escape(&mut out)?,
                b'\n' | b'\r' => return Err(self.bad("unterminated string", self.pos)),
                _ => return Ok(out),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, Broken> {
        const OPEN: &str = "incomplete array value";
        self.enter(depth)?;
        self.pos += 1;
        let mut items = Vec::new();
        // Whether a value has to come: after the comma that follows one.
        let mut due = false;
        loop {
            self.skip_space();
            match self.peek() {
                None => return Err(self.here(OPEN)),
                Some(b',') => {
                    items.push(Json::Undefined);
                    self.pos += 1;
                    continue;
                }
                Some(b']') => {
                    if due {
                        items.push(Json::Undefined);
                    }
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                Some(_) => items.push(self.value(depth + 1)?),
            }
            self.skip_space();
            match self.peek() {
                None => return Err(self.here(OPEN)),
                Some(b',') => {
                    self.pos += 1;
                    due = true;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                Some(b'{' | b'[') => return Err(self.here("missing comma")),
                Some(_) => return Err(self.unexpected("missing comma")),
            }
        }
    }

    /// The name of an attribute, with or without quotes.
    fn name(&mut self) -> Result<String, Broken> {
        match self.peek() {
            Some(b'"' | b'\'') => self.string(),
            Some(b'-' | b'+' | b'.' | b'0'..=b'9') => {
                Err(self.here("object attribute name cannot be a number"))
            }
            Some(b) if in_word(b) => {
                let start = self.pos;
                while self.peek().is_some_and(in_word) {
                    self.pos += 1;
                }
                Ok(self.text[start..self.pos].to_string())
            }
            _ => Err(self.unexpected("incomplete object value")),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, Broken> {
        const OPEN: &str = "incomplete object value";
        self.enter(depth)?;
        self.pos += 1;
        let mut pairs: Vec<(String, Json)> = Vec::new();
        loop {
            self.skip_space();
            // Also after a comma.
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Json::Object(pairs));
            }
            let key = self.name()?;
            let at = pairs.binary_search_by(|(k, _)| k.as_str().cmp(&key));
            if at.is_ok() && self.duplicates == Duplicates::Reject {
                let reason = format!("duplicate object attribute \"{key}\"");
                return Err(self.bad(reason, self.pos));
            }
            self.skip_space();
            match self.peek() {
                None => return Err(self.here(OPEN)),
                Some(b':') => self.pos += 1,
                Some(_) => return Err(self.unexpected("missing colon")),
            }
            self.skip_space();
            if self.peek().is_none() {
                return Err(self.here(OPEN));
            }
            let value = match self.value(depth + 1)? {
                Json::Undefined => Json::Null,
                value => value,
            };
            match at {
                Ok(at) => pairs[at].1 = value,
                Err(at) => pairs.insert(at, (key, value)),
            }
            self.skip_space();
            match self.peek() {
                None => return Err(self.here(OPEN)),
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Object(pairs));
                }
                Some(b'{' | b'[') => return Err(self.here("missing comma")),
                Some(_) => return Err(self.unexpected("missing comma")),
            }
        }
    }

    fn document(mut self) -> Result<Json, Broken> {
        self.skip_space();
        let value = match self.peek() {
            None => return Ok(Json::Undefined),
            Some(b',') => Json::Null,
            Some(_) => self.value(0)?,
        };
        self.skip_space();
        if self.peek() == Some(b',') {
            self.pos += 1;
            self.skip_space();
        }
        match self.peek() {
            None => Ok(value),
            Some(b',') => Err(self.here(SEVERAL)),
            Some(b'{' | b'[') => Err(self.here(GARBAGE)),
            Some(_) => Err(self.unexpected(GARBAGE)),
        }
    }
}

/// A number in decimal digits, without its sign; `all` is the literal with it.
fn decimal(digits: &str, all: &str) -> Result<Number, String> {
    let bytes = digits.as_bytes();
    let garbage = || format!("garbage in the numeric literal: {all} ");
    let run = |from: usize| {
        let more = bytes[from..].iter().take_while(|b| b.is_ascii_digit());
        from + more.count()
    };
    let whole = run(0);
    let mut end = whole;
    let mut fraction = "";
    if bytes.get(whole) == Some(&b'.') {
        end = run(whole + 1);
        fraction = &digits[whole + 1..end];
        if digits == "." {
            return Err(format!("not a number: '{all}'"));
        }
    }
    let units = match digits[..whole].trim_start_matches('0') {
        "" => "0",
        units => units,
    };
    let plain = match fraction.trim_end_matches('0') {
        "" => units.to_string(),
        fraction => format!("{units}.{fraction}"),
    };
    if !matches!(bytes.get(end), Some(b'e' | b'E')) {
        if end < bytes.len() {
            return Err(garbage());
        }
        return match Value::numeric_literal(&plain) {
            Some(Value::Number { unscaled, scale }) => Ok(Number::fixed(unscaled, scale)),
            _ => plain.parse().map(Number::Double).map_err(|_| garbage()),
        };
    }
    let mut exponent = end + 1;
    if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
        exponent += 1;
    }
    let last = run(exponent);
    if last < bytes.len() {
        return Err(garbage());
    }
    if last == exponent {
        return Err(format!("missing decimal exponent digits: '{all}'"));
    }
    // Too large a number is infinite.
    format!("{plain}{}", &digits[end..])
        .parse()
        .map(Number::Double)
        .map_err(|_| garbage())
}

/// A number in hexadecimal digits, the text after `0x`. One with a point is
/// a double.
fn hexadecimal(digits: &str, all: &str) -> Result<Number, String> {
    let garbage = || format!("garbage in the numeric literal: {all} ");
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if !(whole.bytes().chain(fraction.bytes())).all(|b| b.is_ascii_hexdigit()) {
        return Err(garbage());
    }
    // Without digits, or with too many.
    let value = |digits: &str| {
        i128::from_str_radix(digits, 16)
            .map_err(|_| format!("hexadecimal integer number conversion error: {all}"))
    };
    if !digits.contains('.') {
        return value(whole).map(|unscaled| Number::Fixed { unscaled, scale: 0 });
    }
    #[allow(clippy::cast_precision_loss)]
    let mut double = value(whole)? as f64;
    let mut unit = 1.0;
    for digit in fraction.chars().filter_map(|c| c.to_digit(16)) {
        unit /= 16.0;
        double += f64::from(digit) * unit;
    }
    Ok(Number::Double(double))
}

/// JSON text as a value, as `PARSE_JSON` reads it. Text without a value, and
/// `undefined`, are [`Json::Undefined`], which is SQL NULL.
///
/// # Errors
/// `100069` for text that is not JSON, or that has a key twice under
/// [`Duplicates::Reject`].
pub fn parse(text: &str, duplicates: Duplicates) -> Result<Json, SfError> {
    let parser = Parser {
        text,
        pos: 0,
        duplicates,
    };
    parser.document().map_err(SfError::from)
}

/// What is wrong with a file of JSON values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenFile {
    /// The error and its place.
    pub broken: Broken,
    /// How many values the file has before it.
    pub row: u64,
    /// The line on which the value before it ended, where Snowflake says that
    /// the broken one starts.
    pub start: u64,
}

/// The values of a file. White space or commas can be between them, or
/// nothing at all.
///
/// # Errors
/// [`BrokenFile`] for the first value that is not JSON.
pub fn records(text: &str, duplicates: Duplicates) -> Result<Vec<Json>, BrokenFile> {
    let mut parser = Parser {
        text,
        pos: 0,
        duplicates,
    };
    let mut values = Vec::new();
    loop {
        let start = parser.pos;
        while matches!(parser.peek(), Some(b' ' | b'\t' | b'\n' | b'\r' | b',')) {
            parser.pos += 1;
        }
        if parser.peek().is_none() {
            return Ok(values);
        }
        let value = parser.value(0).map_err(|broken| BrokenFile {
            broken,
            row: u64::try_from(values.len()).unwrap_or(u64::MAX),
            start: parser.place(start).0,
        })?;
        values.push(value);
    }
}

/// The value of text that [`Json::stored`] wrote.
///
/// # Errors
/// `SNOWMOCK-0500` for any other text: stored values are always canonical.
pub fn read(text: &str) -> Result<Json, SfError> {
    parse(text, Duplicates::KeepLast)
        .map_err(|e| SfError::internal(format!("stored VARIANT is not canonical: {}", e.message)))
}

/// A double as Snowflake prints one inside a `VARIANT`: 15 fractional digits
/// and an exponent of at least two digits.
fn double(out: &mut String, v: f64) {
    if v.is_nan() {
        out.push_str("NaN");
        return;
    }
    if v.is_infinite() {
        out.push_str(if v < 0.0 { "-Infinity" } else { "Infinity" });
        return;
    }
    let text = format!("{v:.15e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let (sign, digits) = match exponent.strip_prefix('-') {
        Some(d) => ('-', d),
        None => ('+', exponent),
    };
    let _ = write!(out, "{mantissa}e{sign}{digits:0>2}");
}

fn fixed(out: &mut String, unscaled: i128, scale: u8) {
    let digits = unscaled.unsigned_abs().to_string();
    if unscaled < 0 {
        out.push('-');
    }
    let scale = usize::from(scale);
    if scale == 0 {
        out.push_str(&digits);
        return;
    }
    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (int_part, frac_part) = padded.split_at(padded.len() - scale);
    let _ = write!(out, "{int_part}.{frac_part}");
}

fn quoted(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Number {
    /// The number as text: plain digits for an exact one, and for a double
    /// the form Snowflake prints, which is rounded to 16 digits.
    #[must_use]
    pub fn text(self) -> String {
        let mut out = String::new();
        self.write(&mut out, false);
        out
    }

    /// `stored` writes a double with all its digits, so that it reads back
    /// as the same double.
    fn write(self, out: &mut String, stored: bool) {
        match self {
            Self::Fixed { unscaled, scale } => fixed(out, unscaled, scale),
            Self::Double(v) if stored => {
                let _ = write!(out, "{v:e}");
            }
            Self::Double(v) => double(out, v),
        }
    }

    /// An exact number without the trailing zeros of its fraction.
    #[must_use]
    pub fn fixed(mut unscaled: i128, mut scale: u8) -> Self {
        while scale > 0 && unscaled % 10 == 0 {
            unscaled /= 10;
            scale -= 1;
        }
        Self::Fixed { unscaled, scale }
    }
}

impl Json {
    fn write(&self, out: &mut String, indent: Option<usize>, stored: bool) {
        let line = |out: &mut String, level: usize| {
            out.push('\n');
            out.extend(std::iter::repeat_n(' ', level * 2));
        };
        match self {
            Self::Null => out.push_str("null"),
            Self::Undefined => out.push_str("undefined"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Number(n) => n.write(out, stored),
            Self::String(s) => quoted(out, s),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if let Some(level) = indent {
                        line(out, level + 1);
                    }
                    item.write(out, indent.map(|l| l + 1), stored);
                }
                if let Some(level) = indent.filter(|_| !items.is_empty()) {
                    line(out, level);
                }
                out.push(']');
            }
            Self::Object(pairs) => {
                out.push('{');
                for (i, (key, value)) in pairs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if let Some(level) = indent {
                        line(out, level + 1);
                    }
                    quoted(out, key);
                    out.push(':');
                    if indent.is_some() {
                        out.push(' ');
                    }
                    value.write(out, indent.map(|l| l + 1), stored);
                }
                if let Some(level) = indent.filter(|_| !pairs.is_empty()) {
                    line(out, level);
                }
                out.push('}');
            }
        }
    }

    /// The canonical text, which the engine holds and stores: no white
    /// space, keys sorted, every digit of a double. [`read`] gives the same
    /// value back.
    #[must_use]
    pub fn stored(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, None, true);
        out
    }

    /// What `TO_JSON` returns: no white space, keys sorted, a double as
    /// Snowflake prints it.
    #[must_use]
    pub fn compact(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, None, false);
        out
    }

    /// How many arrays and objects are inside each other at the deepest
    /// place; 0 for a value that is neither.
    #[must_use]
    pub fn depth(&self) -> usize {
        match self {
            Self::Array(items) => 1 + items.iter().map(Self::depth).max().unwrap_or(0),
            Self::Object(pairs) => 1 + pairs.iter().map(|(_, v)| v.depth()).max().unwrap_or(0),
            _ => 0,
        }
    }

    /// The text a driver receives: one element or attribute on each line,
    /// indented by two spaces.
    #[must_use]
    pub fn pretty(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, Some(0), false);
        out
    }

    /// An object from pairs in any order; a later pair replaces an earlier
    /// one of the same key.
    #[must_use]
    pub fn object(pairs: impl IntoIterator<Item = (String, Self)>) -> Self {
        let mut sorted: Vec<(String, Self)> = Vec::new();
        for (key, value) in pairs {
            match sorted.binary_search_by(|(k, _)| k.as_str().cmp(&key)) {
                Ok(at) => sorted[at].1 = value,
                Err(at) => sorted.insert(at, (key, value)),
            }
        }
        Self::Object(sorted)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn compact(text: &str) -> String {
        parse(text, Duplicates::Reject).unwrap().compact()
    }

    #[test]
    fn values_are_written_in_canonical_form() {
        assert_eq!(
            compact(" { \"b\" : [1, \"x\", null, true ], \"a\": {} } "),
            r#"{"a":{},"b":[1,"x",null,true]}"#
        );
        assert_eq!(compact("[]"), "[]");
        assert_eq!(
            compact(r#""a\"b\\c\n\u00e9\ud83d\ude00""#),
            "\"a\\\"b\\\\c\\né😀\""
        );
        assert_eq!(compact("\"\\u0001\""), "\"\\u0001\"");
    }

    #[test]
    fn numbers_are_exact_or_doubles() {
        assert_eq!(compact("1"), "1");
        assert_eq!(compact("-17"), "-17");
        assert_eq!(compact("1.50"), "1.5");
        assert_eq!(compact("1.0"), "1");
        assert_eq!(compact("-0"), "0");
        assert_eq!(compact("123.12"), "123.12");
        assert_eq!(compact("0.001"), "0.001");
        assert_eq!(compact("1.912e2"), "1.912000000000000e+02");
        assert_eq!(compact("1E-3"), "1.000000000000000e-03");
        assert_eq!(
            compact("12345678901234567890123456789012345678"),
            "12345678901234567890123456789012345678"
        );
        assert_eq!(
            compact("123456789012345678901234567890123456789"),
            "1.234567890123457e+38"
        );
        for (text, value) in [
            ("1.", "1"),
            (".5", "0.5"),
            ("+1", "1"),
            ("010", "10"),
            ("-00.5", "-0.5"),
            ("00", "0"),
            ("-0.0", "0"),
            ("0x1F", "31"),
            ("0x1F.5", "3.131250000000000e+01"),
            (".e1", "0.000000000000000e+00"),
            ("1.e1", "1.000000000000000e+01"),
            ("1e999", "Infinity"),
            ("inf", "Infinity"),
            ("-Infinity", "-Infinity"),
            ("nan", "NaN"),
            (
                "99999999999999999999999999999999999999.5",
                "1.000000000000000e+38",
            ),
        ] {
            assert_eq!(compact(text), value, "{text}");
            let stored = parse(text, Duplicates::Reject).unwrap().stored();
            assert_eq!(read(&stored).unwrap().stored(), stored, "{text}");
        }
    }

    #[test]
    fn canonical_text_reads_back() {
        for text in [
            r#"{"a":[1,undefined,null,1.5e0,"x"],"b":{"c":false}}"#,
            "1.5",
            "\"\\u0001\"",
            "1.7976931348623157e308",
            "3.0000000000000004e-1",
            "-0e0",
            "5e-324",
        ] {
            assert_eq!(read(text).unwrap().stored(), text);
        }
        assert!(read("{").is_err());
        // What is printed is rounded; what is stored is not.
        let value = parse("1.7976931348623157e308", Duplicates::Reject).unwrap();
        assert_eq!(value.compact(), "1.797693134862316e+308");
        assert_eq!(read(&value.stored()).unwrap(), value);
    }

    #[test]
    fn pretty_text_has_one_element_on_each_line() {
        let value = parse(r#"{"b":[1,{"c":[]}],"a":"x","e":{}}"#, Duplicates::Reject).unwrap();
        assert_eq!(
            value.pretty(),
            "{\n  \"a\": \"x\",\n  \"b\": [\n    1,\n    {\n      \"c\": []\n    }\n  ],\n  \"e\": {}\n}"
        );
        assert_eq!(parse("1", Duplicates::Reject).unwrap().pretty(), "1");
    }

    /// Recorded from Snowflake 2026-12-25.
    #[test]
    fn more_than_json_is_read() {
        for (text, value) in [
            ("{\"a\": 1,}", "{\"a\":1}"),
            ("{a: 1}", "{\"a\":1}"),
            ("{'a': 1}", "{\"a\":1}"),
            ("{true: 1}", "{\"true\":1}"),
            ("{\"\":1}", "{\"\":1}"),
            ("[1,,2]", "[1,undefined,2]"),
            ("[1,]", "[1,undefined]"),
            ("[,]", "[undefined]"),
            ("[,1]", "[undefined,1]"),
            ("[,,]", "[undefined,undefined]"),
            ("[1,,]", "[1,undefined,undefined]"),
            ("[undefined]", "[undefined]"),
            ("{\"a\":undefined,\"b\":1}", "{\"a\":null,\"b\":1}"),
            (",", "null"),
            ("1,", "1"),
            ("TRUE", "true"),
            ("Null", "null"),
            ("'it\\'s'", "\"it's\""),
            ("\"a\\qb\"", "\"aqb\""),
            ("\"a\\x41b\"", "\"aAb\""),
            ("\"a\\101b\"", "\"aAb\""),
            ("\"a\tb\"", "\"a\\tb\""),
            ("\"\\ud83d\"", "\"\u{FFFD}\u{FFFD}\u{FFFD}\""),
        ] {
            assert_eq!(compact(text), value, "{text}");
        }
        for nothing in ["", " \n", "undefined"] {
            assert_eq!(parse(nothing, Duplicates::Reject).unwrap(), Json::Undefined);
        }
    }

    /// Recorded from Snowflake 2026-12-25.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn text_that_is_not_json_fails() {
        for (bad, message) in [
            ("{\"a\": }", "misplaced }, pos 7"),
            ("{\"a\" 1}", "missing colon, pos 6"),
            ("{\"a\": 1", "incomplete object value, pos 8"),
            ("{\"a\"", "incomplete object value, pos 5"),
            ("{\"a\":", "incomplete object value, pos 6"),
            ("{\"a\":1,", "incomplete object value, pos 8"),
            ("{", "incomplete object value, pos 2"),
            ("{1: 2}", "object attribute name cannot be a number, pos 2"),
            ("[1, 2", "incomplete array value, pos 6"),
            ("[", "incomplete array value, pos 2"),
            ("[1 2]", "missing comma, pos 4"),
            ("{\"a\": 1 \"b\": 2}", "missing comma, pos 9"),
            ("{\"a\":\"b\"c}", "missing comma, pos 9"),
            ("{a b: 1}", "missing colon, pos 4"),
            ("{a-b: 1}", "missing colon, pos 3"),
            ("{a.b: 1}", "missing colon, pos 3"),
            (
                "{a1_$: 1}",
                "invalid character outside of a string: '$', pos 5",
            ),
            ("abc", "unknown keyword \"abc\", pos 4"),
            ("nulls", "unknown keyword \"nulls\", pos 6"),
            ("-a", "unknown keyword \"-a\", pos 3"),
            ("-", "no number after a sign, pos 2"),
            ("--1", "stray minus sign, pos 2"),
            (".", "not a number: '.', pos 2"),
            ("1e", "missing decimal exponent digits: '1e', pos 3"),
            ("12abc", "garbage in the numeric literal: 12abc , pos 6"),
            ("1_000", "garbage in the numeric literal: 1_000 , pos 6"),
            ("1.5.5", "garbage in the numeric literal: 1.5.5 , pos 6"),
            ("0xZ", "garbage in the numeric literal: 0xZ , pos 4"),
            (
                "0x",
                "hexadecimal integer number conversion error: 0x, pos 3",
            ),
            ("\"abc", "unfinished string, pos 5"),
            ("\"\\", "unfinished string, pos 3"),
            ("{'a\": 1}", "unfinished string, pos 9"),
            (
                "\"a\\u12G4\"",
                "hex digit is expected in \\u???? escape sequence, pos 7",
            ),
            ("\"a\nb\"", "unterminated string, line 2, pos 0"),
            ("\"a\rb\"", "unterminated string, pos 3"),
            ("}", "misplaced }, pos 1"),
            ("]", "misplaced ], pos 1"),
            (":", "misplaced colon, pos 1"),
            ("{,}", "misplaced comma, pos 2"),
            ("{\"a\":1,,\"b\":2}", "misplaced comma, pos 8"),
            ("{:1}", "misplaced colon, pos 2"),
            ("[1:2]", "misplaced colon, pos 3"),
            ("[\"a\":1]", "misplaced colon, pos 5"),
            ("[}", "misplaced }, pos 2"),
            ("{]", "misplaced ], pos 2"),
            ("[1,2}", "misplaced }, pos 5"),
            ("{\"a\":1]", "misplaced ], pos 7"),
            ("{[1]:2}", "misplaced [, pos 2"),
            ("{{}}", "misplaced {, pos 2"),
            ("{\"a\": 1}}", "misplaced }, pos 9"),
            ("{\"a\": 1} x", "garbage after valid input document"),
            ("1 2", "garbage after valid input document"),
            ("null null", "garbage after valid input document"),
            ("1, 2", "garbage after valid input document"),
            ("1,,", "more than one document in the input"),
            ("{\"a\"}", "misplaced }, pos 5"),
            ("{\"a\":,}", "misplaced comma, pos 6"),
            ("++1", "stray plus sign, pos 2"),
            (
                "0x1ffffffffffffffffffffffffffffffffff",
                "hexadecimal integer number conversion error: \
                 0x1ffffffffffffffffffffffffffffffffff, pos 38",
            ),
            (
                "/* c */ 1",
                "invalid character outside of a string: '/', pos 1",
            ),
            (
                "{\"a\":1;\"b\":2}",
                "invalid character outside of a string: ';', pos 7",
            ),
            (
                "\u{e9}",
                "invalid character outside of a string: U+00E9, pos 2",
            ),
            ("{\"\u{e9}\": }", "misplaced }, pos 8"),
            (
                "{\"a\": 1, \"a\": 2}",
                "duplicate object attribute \"a\", pos 12",
            ),
        ] {
            let e = parse(bad, Duplicates::Reject).unwrap_err();
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str(), e.message.as_str()),
                (
                    "100069",
                    "22P02",
                    format!("Error parsing JSON: {message}").as_str()
                ),
                "{bad}"
            );
        }
    }

    /// Recorded from Snowflake 2026-12-25.
    #[test]
    fn a_file_has_values_one_after_another() {
        let values = |text: &str| {
            let all = records(text, Duplicates::Reject).unwrap();
            all.iter().map(Json::compact).collect::<Vec<_>>()
        };
        assert_eq!(values("{\"a\":1},{\"a\":2}"), ["{\"a\":1}", "{\"a\":2}"]);
        assert_eq!(values("1 2"), ["1", "2"]);
        assert_eq!(values("\n {\"a\":1}\n\n"), ["{\"a\":1}"]);
        assert_eq!(values(","), Vec::<String>::new());
        for (text, reason, line, character, row, start) in [
            ("{\"a\": 1\n", "incomplete object value", 2, 1, 0, 1),
            ("{\"a\":1}x", "unknown keyword \"x\"", 1, 9, 1, 1),
            ("{\"a\":1}\nabc\n", "unknown keyword \"abc\"", 3, 0, 1, 1),
            ("{\"a\":1}}", "misplaced }", 1, 8, 1, 1),
            (
                "{\"a\":1}{\"b\": tru}",
                "unknown keyword \"tru\"",
                1,
                17,
                1,
                1,
            ),
            (
                "{\n \"a\": 1,\n \"a\": 2\n}",
                "duplicate object attribute \"a\"",
                3,
                4,
                0,
                1,
            ),
        ] {
            let broken = Broken {
                reason: reason.into(),
                line,
                character,
            };
            assert_eq!(
                records(text, Duplicates::Reject).unwrap_err(),
                BrokenFile { broken, row, start },
                "{text}"
            );
        }
    }

    #[test]
    fn a_repeated_key_fails_or_keeps_the_last_value() {
        let e = parse(r#"{"a": 1, "a": 2}"#, Duplicates::Reject).unwrap_err();
        assert!(
            e.message.contains("duplicate object attribute \"a\""),
            "{}",
            e.message
        );
        assert_eq!(
            parse(r#"{"a": 1, "b": 0, "a": 2}"#, Duplicates::KeepLast)
                .unwrap()
                .compact(),
            r#"{"a":2,"b":0}"#
        );
    }

    #[test]
    fn deep_nesting_fails_without_overflowing() {
        let deep = "[".repeat(100_000);
        assert!(parse(&deep, Duplicates::Reject).is_err());
        let nested = |levels: usize| format!("{}1{}", "[".repeat(levels), "]".repeat(levels));
        let most = parse(&nested(MAX_DEPTH), Duplicates::Reject).unwrap();
        assert_eq!(most.depth(), MAX_DEPTH);
        assert_eq!(read(&most.stored()).unwrap(), most);
        assert!(parse(&nested(MAX_DEPTH + 1), Duplicates::Reject).is_err());
    }
}
