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

/// `100069`: text that is not JSON.
fn bad(reason: impl std::fmt::Display, pos: usize) -> SfError {
    SfError::new(
        "100069",
        "22P02",
        format!("Error parsing JSON: {reason}, pos {pos}"),
    )
}

/// How deep arrays and objects can nest; deeper text fails instead of
/// exhausting the stack.
pub const MAX_DEPTH: usize = 1000;

struct Parser<'a> {
    text: &'a str,
    pos: usize,
    duplicates: Duplicates,
    /// Whether `undefined` is a value: only in text snowmock wrote itself.
    own: bool,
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

    fn word(&mut self, word: &str, value: Json) -> Result<Json, SfError> {
        if self.text[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(bad("unknown keyword", self.pos))
        }
    }

    /// Fails for an array or object inside `depth` others when that is too deep.
    fn enter(&self, depth: usize) -> Result<(), SfError> {
        if depth >= MAX_DEPTH {
            return Err(bad("nested too deep", self.pos));
        }
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Result<Json, SfError> {
        self.skip_space();
        match self.peek() {
            None => Err(bad("unexpected end of text", self.pos)),
            Some(b'n') => self.word("null", Json::Null),
            Some(b't') => self.word("true", Json::Bool(true)),
            Some(b'f') => self.word("false", Json::Bool(false)),
            Some(b'u') if self.own => self.word("undefined", Json::Undefined),
            Some(b'"') => self.string().map(Json::String),
            Some(b'[') => self.array(depth),
            Some(b'{') => self.object(depth),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(bad("unexpected character", self.pos)),
        }
    }

    fn number(&mut self) -> Result<Json, SfError> {
        let start = self.pos;
        let bytes = self.text.as_bytes();
        let digits = |pos: &mut usize| {
            let from = *pos;
            while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
                *pos += 1;
            }
            *pos > from
        };
        let mut pos = self.pos;
        if bytes.get(pos) == Some(&b'-') {
            pos += 1;
        }
        let whole = pos;
        if !digits(&mut pos) || (bytes[whole] == b'0' && pos > whole + 1) {
            return Err(bad("bad number", start));
        }
        if bytes.get(pos) == Some(&b'.') {
            pos += 1;
            if !digits(&mut pos) {
                return Err(bad("bad number", start));
            }
        }
        let mut exponent = false;
        if matches!(bytes.get(pos), Some(b'e' | b'E')) {
            exponent = true;
            pos += 1;
            if matches!(bytes.get(pos), Some(b'+' | b'-')) {
                pos += 1;
            }
            if !digits(&mut pos) {
                return Err(bad("bad number", start));
            }
        }
        let text = &self.text[start..pos];
        self.pos = pos;
        let number = if exponent {
            text.parse().ok().map(Number::Double)
        } else {
            match Value::numeric_literal(text) {
                Some(Value::Number { unscaled, scale }) => Some(Number::Fixed { unscaled, scale }),
                Some(Value::Float(f)) => Some(Number::Double(f)),
                _ => None,
            }
        };
        match number {
            Some(Number::Double(f)) if !f.is_finite() => Err(bad("number out of range", start)),
            Some(n) => Ok(Json::Number(n)),
            None => Err(bad("bad number", start)),
        }
    }

    fn hex4(&mut self) -> Result<u32, SfError> {
        let digits = self
            .text
            .get(self.pos..self.pos + 4)
            .filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| bad("bad \\u escape", self.pos))?;
        self.pos += 4;
        u32::from_str_radix(digits, 16).map_err(|_| bad("bad \\u escape", self.pos))
    }

    fn escape(&mut self, out: &mut String) -> Result<(), SfError> {
        let at = self.pos;
        let c = self.peek().ok_or_else(|| bad("unterminated string", at))?;
        self.pos += 1;
        out.push(match c {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let high = self.hex4()?;
                let code = if (0xD800..0xDC00).contains(&high) {
                    // A surrogate pair is one character.
                    if !self.text[self.pos..].starts_with("\\u") {
                        return Err(bad("bad \\u escape", at));
                    }
                    self.pos += 2;
                    let low = self.hex4()?;
                    if !(0xDC00..0xE000).contains(&low) {
                        return Err(bad("bad \\u escape", at));
                    }
                    0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
                } else {
                    high
                };
                char::from_u32(code).ok_or_else(|| bad("bad \\u escape", at))?
            }
            _ => return Err(bad("bad escape in string", at)),
        });
        Ok(())
    }

    fn string(&mut self) -> Result<String, SfError> {
        let start = self.pos;
        self.pos += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text[self.pos..];
            let Some(stop) = rest.find(['"', '\\']) else {
                return Err(bad("unterminated string", start));
            };
            if let Some(control) = rest[..stop].bytes().position(|b| b < 0x20) {
                return Err(bad("control character in a string", self.pos + control));
            }
            out.push_str(&rest[..stop]);
            self.pos += stop + 1;
            if rest.as_bytes()[stop] == b'"' {
                return Ok(out);
            }
            self.escape(&mut out)?;
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, SfError> {
        self.enter(depth)?;
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_space();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.skip_space();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(bad("expected ',' or ']' in an array", self.pos)),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, SfError> {
        self.enter(depth)?;
        self.pos += 1;
        let mut pairs: Vec<(String, Json)> = Vec::new();
        self.skip_space();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Object(pairs));
        }
        loop {
            self.skip_space();
            if self.peek() != Some(b'"') {
                return Err(bad("expected a quoted attribute name", self.pos));
            }
            let key = self.string()?;
            let after_key = self.pos;
            self.skip_space();
            if self.peek() != Some(b':') {
                return Err(bad("expected ':' after an attribute name", self.pos));
            }
            self.pos += 1;
            let value = self.value(depth + 1)?;
            match pairs.binary_search_by(|(k, _)| k.as_str().cmp(&key)) {
                Ok(_) if self.duplicates == Duplicates::Reject => {
                    return Err(bad(
                        format!("duplicate object attribute \"{key}\""),
                        after_key,
                    ));
                }
                Ok(at) => pairs[at].1 = value,
                Err(at) => pairs.insert(at, (key, value)),
            }
            self.skip_space();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Object(pairs));
                }
                _ => return Err(bad("expected ',' or '}' in an object", self.pos)),
            }
        }
    }

    fn document(mut self) -> Result<Json, SfError> {
        let value = self.value(0)?;
        self.skip_space();
        if self.pos < self.text.len() {
            return Err(bad("text after the value", self.pos));
        }
        Ok(value)
    }
}

/// JSON text as a value, as `PARSE_JSON` reads it.
///
/// # Errors
/// `100069` for text that is not JSON, or that has a key twice under
/// [`Duplicates::Reject`].
pub fn parse(text: &str, duplicates: Duplicates) -> Result<Json, SfError> {
    Parser {
        text,
        pos: 0,
        duplicates,
        own: false,
    }
    .document()
}

/// The value of text that [`Json::stored`] wrote.
///
/// # Errors
/// `SNOWMOCK-0500` for any other text: stored values are always canonical.
pub fn read(text: &str) -> Result<Json, SfError> {
    Parser {
        text,
        pos: 0,
        duplicates: Duplicates::KeepLast,
        own: true,
    }
    .document()
    .map_err(|e| SfError::internal(format!("stored VARIANT is not canonical: {}", e.message)))
}

/// A double as Snowflake prints one inside a `VARIANT`: 15 fractional digits
/// and an exponent of at least two digits.
fn double(out: &mut String, v: f64) {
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
        assert!(parse("1e400", Duplicates::Reject).is_err());
        for bad in ["01x", "1.", "-", "1e", ".5", "+1", "01", "-00.5", "00"] {
            assert!(parse(bad, Duplicates::Reject).is_err(), "{bad}");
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

    #[test]
    fn text_that_is_not_json_fails() {
        for bad in [
            "{a: 1}",
            "{'a': 1}",
            "[1, 2",
            "nonsense",
            "1 2",
            "",
            "[1,]",
            "{\"a\":1,}",
            "\"abc",
            "undefined",
            "\"\\x\"",
            "\"a\tb\"",
        ] {
            let e = parse(bad, Duplicates::Reject).unwrap_err();
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                ("100069", "22P02"),
                "{bad}"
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
