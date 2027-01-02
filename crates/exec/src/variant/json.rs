//! The value inside a `VARIANT`, and its text forms.
//!
//! A value is read from JSON text ([`parse`]) and written in three forms:
//!
//! - [`Json::stored`], the canonical text that the engine holds and a
//!   partition stores. It has no white space, sorted keys, and every digit of
//!   a double, so [`read`] gives the same value back.
//!   A date, a time, a timestamp or binary is a word that JSON doesn't have
//!   ([`super::typed`]).
//! - [`Json::compact`], what `TO_JSON` returns: the same, with a double as
//!   Snowflake prints one, and dates and the like as strings.
//! - [`Json::pretty`], what a driver receives: that on several lines.
//!
//! Numbers follow Snowflake's two kinds. A number written without an exponent
//! that fits 128 bits is exact, with trailing fractional zeros dropped. One
//! with an exponent, or with more digits, is a double. Snowflake prints a
//! double with 15 fractional digits and an exponent (`1.912000000000000e+02`),
//! which is one digit short of what tells two doubles apart; the stored text
//! has the shortest form that does (`1.912e2`). Either way the exponent says
//! that the number is a double.

use std::fmt::Write as _;

use snowmock_core::SfError;

use arrow::array::timezone::Tz;

use super::typed::{self, Scale, Typed};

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
    /// A date, a time, a timestamp or binary.
    Typed(Typed),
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

/// Reads the JSON that Snowflake reads, which is more than the standard has
/// (recorded 2026-12-25): names and strings without or with single quotes as
/// keys, a missing element as `undefined`, a comma at the end of an object,
/// `NaN` and `Infinity`, words in any case, numbers such as `+.5`, `007` and
/// `0x1F`, and the escapes of C.
struct Parser<'a> {
    text: &'a str,
    pos: usize,
    duplicates: Duplicates,
    /// Whether the text is one that [`Json::stored`] wrote.
    stored: bool,
    /// Whether numbers are kept as written ([`records_as_written`]).
    written: bool,
}

/// What [`records_as_written`] puts where a number is that it can't tell the
/// type of: a value that no file holds, and that an object keeps.
fn unread() -> Json {
    Json::Typed(Typed::Binary(Vec::new()))
}

/// Whether `c` separates tokens.
fn is_space(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\n' | '\r' | '\u{c}' | '\u{a0}' | '\u{feff}'
    )
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

impl Parser<'_> {
    /// `reason` with the place where Snowflake had read `read` bytes: the
    /// line, unless it is the first, and the bytes read of that line.
    fn at(&self, reason: impl Into<String>, read: usize) -> Broken {
        let (line, start) = self.line(read);
        Broken {
            reason: reason.into(),
            line,
            character: read - start,
        }
    }

    /// The line, from 1, in which byte `at` is, and where it starts.
    fn line(&self, at: usize) -> (u64, usize) {
        let before = &self.text.as_bytes()[..at.min(self.text.len())];
        let lines = before.split(|b| *b == b'\n').count();
        let start = before.iter().rposition(|b| *b == b'\n');
        (
            u64::try_from(lines).unwrap_or(u64::MAX),
            start.map_or(0, |at| at + 1),
        )
    }

    fn rest(&self) -> &str {
        &self.text[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    /// How much is read with the next character; the end counts as one.
    fn with_next(&self) -> usize {
        self.pos + self.peek().map_or(1, char::len_utf8)
    }

    /// The next character that is not white space.
    fn next(&mut self) -> Option<char> {
        self.pos = self.text.len() - self.rest().trim_start_matches(is_space).len();
        self.peek()
    }

    /// The end of the run of characters from `start` that `f` takes.
    fn run(&self, start: usize, f: impl Fn(char) -> bool) -> usize {
        self.text.len() - self.text[start..].trim_start_matches(f).len()
    }

    /// The error for `c` where it can't be. `None` for what starts a value.
    fn misplaced(&self, c: char) -> Option<Broken> {
        let reason = match c {
            ',' => "misplaced comma".to_string(),
            ':' => "misplaced colon".to_string(),
            '[' | ']' | '{' | '}' => format!("misplaced {c}"),
            '"' | '\'' | '+' | '-' | '.' => return None,
            c if is_word(c) => return None,
            c => return Some(self.invalid(c)),
        };
        Some(self.at(reason, self.with_next()))
    }

    fn invalid(&self, c: char) -> Broken {
        let shown = match c {
            '\\' => "'\\\\'".to_string(),
            c if c.is_ascii_graphic() => format!("'{c}'"),
            c => format!("U+{:04X}", u32::from(c)),
        };
        self.at(
            format!("invalid character outside of a string: {shown}"),
            self.with_next(),
        )
    }

    /// Fails for an array or object inside `depth` others when that is too deep.
    fn enter(&self, depth: usize) -> Result<(), Broken> {
        if depth >= MAX_DEPTH {
            return Err(self.at("nested too deep", self.with_next()));
        }
        Ok(())
    }

    /// The value that starts with `c`, the next character.
    fn value(&mut self, c: char, depth: usize) -> Result<Json, Broken> {
        match c {
            '"' | '\'' => self.string(c).map(Json::String),
            '[' => self.array(depth),
            '{' => self.object(depth),
            '+' | '-' | '.' | '0'..='9' => self.number(),
            c if is_word(c) => self.word(None),
            '@' if self.stored => self.typed(),
            c => Err(self.misplaced(c).unwrap_or_else(|| self.invalid(c))),
        }
    }

    /// A word of [`Typed::stored`].
    fn typed(&mut self) -> Result<Json, Broken> {
        let end = self.run(self.pos, |c| {
            is_word(c) || matches!(c, '@' | '/' | '-' | '~')
        });
        let value = Typed::read(&self.text[self.pos..end]).ok_or_else(|| self.invalid('@'))?;
        self.pos = end;
        Ok(Json::Typed(value))
    }

    /// `true`, `null`, `NaN` and the like, after the `sign` if it has one.
    fn word(&mut self, sign: Option<char>) -> Result<Json, Broken> {
        let end = self.run(self.pos, is_word);
        let word = &self.text[self.pos..end];
        let infinite = |v: f64| Json::Number(Number::Double(v));
        let value = match (sign, word.to_ascii_lowercase().as_str()) {
            (Some('-'), "inf" | "infinity") => infinite(f64::NEG_INFINITY),
            (None | Some('+'), "inf" | "infinity") => infinite(f64::INFINITY),
            (Some('+'), "true" | "false" | "null" | "undefined" | "nan") => {
                return Err(self.at(format!("invalid sign before keyword \"{word}\""), end + 1));
            }
            (None, "true") => Json::Bool(true),
            (None, "false") => Json::Bool(false),
            (None, "null") => Json::Null,
            (None, "undefined") => Json::Undefined,
            (None, "nan") => infinite(f64::NAN),
            _ => {
                let sign = sign.map(String::from).unwrap_or_default();
                return Err(self.at(format!("unknown keyword \"{sign}{word}\""), end + 1));
            }
        };
        self.pos = end;
        if self.written && matches!(value, Json::Number(_)) {
            return Ok(unread());
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<Json, Broken> {
        let mut sign = self.peek().filter(|c| matches!(c, '+' | '-'));
        if let Some(c) = sign {
            self.pos += 1;
            match self.next() {
                None => return Err(self.at("no number after a sign", self.with_next())),
                Some('.' | '0'..='9') => {}
                Some(c) if is_word(c) => return self.word(sign),
                Some(_) => {
                    let name = if c == '-' { "minus" } else { "plus" };
                    return Err(self.at(format!("stray {name} sign"), self.with_next()));
                }
            }
        } else if self.rest().starts_with("0x") || self.rest().starts_with("0X") {
            let value = self.hexadecimal()?;
            return Ok(if self.written { unread() } else { value });
        }
        let start = self.pos;
        let digits = |from: usize| self.run(from, |c| c.is_ascii_digit());
        let next = |at: usize| self.text.as_bytes().get(at).copied();
        let mut end = digits(start);
        if next(end) == Some(b'.') {
            end = digits(end + 1);
        }
        let mantissa = end;
        if mantissa > start && matches!(next(end), Some(b'e' | b'E')) {
            end += 1;
            if matches!(next(end), Some(b'+' | b'-')) {
                end += 1;
            }
            if digits(end) == end {
                let sign = sign.take().map(String::from).unwrap_or_default();
                let written = &self.text[start..end];
                return Err(self.at(
                    format!("missing decimal exponent digits: '{sign}{written}'"),
                    end + 1,
                ));
            }
            end = digits(end);
        }
        self.no_garbage(sign, start, end)?;
        let text = &self.text[start..end];
        if text == "." && sign.is_none() {
            return Err(self.at("not a number: '.'", end + 1));
        }
        self.pos = end;
        let negative = sign == Some('-');
        let exact = (mantissa == end)
            .then(|| Number::exact(text, negative))
            .flatten();
        if let Some(number) = exact {
            return Ok(Json::Number(if self.written {
                number.padded(text)
            } else {
                number
            }));
        }
        // Too many digits for an exact number: not an exponent's double.
        if self.written && mantissa == end {
            return Ok(unread());
        }
        // `.e5` is 0.
        let v: f64 = format!("0{text}")
            .parse()
            .map_err(|_| self.at(format!("not a number: '{text}'"), end + 1))?;
        Ok(Json::Number(Number::Double(if negative { -v } else { v })))
    }

    /// Fails when the number from `start` to `end` goes on with something
    /// that is no part of one.
    fn no_garbage(&self, sign: Option<char>, start: usize, end: usize) -> Result<(), Broken> {
        let stop = self.run(end, |c| is_word(c) || matches!(c, '.' | '+' | '-'));
        if stop == end {
            return Ok(());
        }
        let sign = sign.map(String::from).unwrap_or_default();
        let after = self.text[stop..].chars().next().unwrap_or(' ');
        Err(self.at(
            format!(
                "garbage in the numeric literal: {sign}{}{after}",
                &self.text[start..stop]
            ),
            stop + 1,
        ))
    }

    /// `0x1F`, a whole number, or `0x1.8`, a double.
    fn hexadecimal(&mut self) -> Result<Json, Broken> {
        let start = self.pos;
        let whole = self.run(start + 2, |c| c.is_ascii_hexdigit());
        let fraction = self.text[whole..]
            .starts_with('.')
            .then(|| self.run(whole + 1, |c| c.is_ascii_hexdigit()));
        let end = fraction.unwrap_or(whole);
        self.no_garbage(None, start, end)?;
        let digits = &self.text[start + 2..whole];
        let Ok(unscaled) = i128::from_str_radix(digits, 16) else {
            let written = &self.text[start..end];
            return Err(self.at(
                format!("hexadecimal integer number conversion error: {written}"),
                end + 1,
            ));
        };
        self.pos = end;
        let Some(fraction) = fraction else {
            return Ok(Json::Number(Number::Fixed { unscaled, scale: 0 }));
        };
        #[allow(clippy::cast_precision_loss)] // a double is what it is
        let mut v = unscaled as f64;
        let mut place = 1.0;
        for digit in self.text[whole + 1..fraction]
            .chars()
            .filter_map(|c| c.to_digit(16))
        {
            place /= 16.0;
            v += f64::from(digit) * place;
        }
        Ok(Json::Number(Number::Double(v)))
    }

    /// The four digits of a `\u` escape.
    fn hex4(&mut self) -> Result<u32, Broken> {
        let mut code = 0;
        for _ in 0..4 {
            let digit = self.peek().and_then(|c| c.to_digit(16)).ok_or_else(|| {
                self.at(
                    "hex digit is expected in \\u???? escape sequence",
                    self.with_next(),
                )
            })?;
            code = code * 16 + digit;
            self.pos += 1;
        }
        Ok(code)
    }

    /// The character of an escape, after its backslash; none for a line break.
    fn escape(&mut self) -> Result<Option<char>, Broken> {
        let c = self
            .peek()
            .ok_or_else(|| self.at("unfinished string", self.with_next()))?;
        self.pos += c.len_utf8();
        Ok(Some(match c {
            '\n' => return Ok(None),
            'a' => '\u{7}',
            'b' => '\u{8}',
            'e' => '\u{1b}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\u{b}',
            '0'..='7' => {
                let start = self.pos - 1;
                while self.pos < start + 3
                    && let Some('0'..='7') = self.peek()
                {
                    self.pos += 1;
                }
                let code = u32::from_str_radix(&self.text[start..self.pos], 8).unwrap_or(u32::MAX);
                let code = u8::try_from(code)
                    .map_err(|_| self.at("octal character code is too large", self.pos))?;
                char::from(code)
            }
            'x' => {
                let mut code = 0;
                for name in ["hex", "hexadecimal"] {
                    let digit = self.peek().and_then(|c| c.to_digit(16)).ok_or_else(|| {
                        self.at(
                            format!("{name} digit is expected in \\x?? escape sequence"),
                            self.with_next(),
                        )
                    })?;
                    code = code * 16 + digit;
                    self.pos += 1;
                }
                char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            'u' => {
                let high = self.hex4()?;
                let mut code = high;
                if (0xD800..0xDC00).contains(&high) && self.rest().starts_with("\\u") {
                    // Two of them can be one character.
                    let after = self.pos;
                    self.pos += 2;
                    let low = self.hex4()?;
                    if (0xDC00..0xE000).contains(&low) {
                        code = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
                    } else {
                        self.pos = after;
                    }
                }
                char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            c => c,
        }))
    }

    /// The string that starts here with the quotation mark `quote`.
    fn string(&mut self, quote: char) -> Result<String, Broken> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let rest = self.rest();
            let Some(stop) = rest.find([quote, '\\', '\n', '\r']) else {
                return Err(self.at("unfinished string", self.text.len() + 1));
            };
            out.push_str(&rest[..stop]);
            let c = rest.as_bytes()[stop];
            self.pos += stop + 1;
            match c {
                b'\\' => out.extend(self.escape()?),
                b'\n' | b'\r' => return Err(self.at("unterminated string", self.pos)),
                _ => return Ok(out),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, Broken> {
        self.enter(depth)?;
        self.pos += 1;
        let mut items = Vec::new();
        // Whether an element comes next, and whether there was one that is
        // written out: `[1,]` has a second element, `[,]` only one.
        let mut expected = true;
        let mut any = false;
        loop {
            let Some(c) = self.next() else {
                return Err(self.at("incomplete array value", self.with_next()));
            };
            match c {
                ',' if expected => items.push(Json::Undefined),
                ',' => expected = true,
                ']' => {
                    if expected && any {
                        items.push(Json::Undefined);
                    }
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                c if expected => {
                    items.push(self.value(c, depth + 1)?);
                    (expected, any) = (false, true);
                    continue;
                }
                c => {
                    return Err(self
                        .misplaced(c)
                        .unwrap_or_else(|| self.at("missing comma", self.with_next())));
                }
            }
            self.pos += 1;
        }
    }

    /// The name of an attribute, and how much is read when it is known.
    fn key(&mut self, c: char) -> Result<(String, usize), Broken> {
        if matches!(c, '"' | '\'') {
            let key = self.string(c)?;
            return Ok((key, self.pos));
        }
        let what = match c {
            '0'..='9' | '.' => "object attribute name cannot be a number",
            '-' => "invalid minus sign in object attribute name",
            '+' => "invalid plus sign in object attribute name",
            c if is_word(c) => {
                let start = self.pos;
                self.pos = self.run(start, is_word);
                return Ok((self.text[start..self.pos].to_string(), self.pos + 1));
            }
            c => return Err(self.misplaced(c).unwrap_or_else(|| self.invalid(c))),
        };
        Err(self.at(what, self.with_next()))
    }

    fn object(&mut self, depth: usize) -> Result<Json, Broken> {
        self.enter(depth)?;
        self.pos += 1;
        let mut pairs: Vec<(String, Json)> = Vec::new();
        let incomplete = |p: &Self| p.at("incomplete object value", p.with_next());
        loop {
            let c = self.next().ok_or_else(|| incomplete(self))?;
            if c == '}' {
                self.pos += 1;
                return Ok(Json::Object(pairs));
            }
            let (key, read) = self.key(c)?;
            let place = pairs.binary_search_by(|(k, _)| k.as_str().cmp(&key));
            if place.is_ok() && self.duplicates == Duplicates::Reject {
                return Err(self.at(format!("duplicate object attribute \"{key}\""), read));
            }
            match self.next().ok_or_else(|| incomplete(self))? {
                ':' => self.pos += 1,
                c => {
                    return Err(self
                        .misplaced(c)
                        .unwrap_or_else(|| self.at("missing colon", self.with_next())));
                }
            }
            let c = self.next().ok_or_else(|| incomplete(self))?;
            let value = match self.value(c, depth + 1)? {
                Json::Undefined => Json::Null,
                value => value,
            };
            match place {
                Ok(at) => pairs[at].1 = value,
                Err(at) => pairs.insert(at, (key, value)),
            }
            match self.next().ok_or_else(|| incomplete(self))? {
                ',' => self.pos += 1,
                '}' => {}
                c => {
                    return Err(self
                        .misplaced(c)
                        .unwrap_or_else(|| self.at("missing comma", self.with_next())));
                }
            }
        }
    }

    /// The error for a colon behind the document, at its place. Snowflake names it
    /// where a value or a word follows and then more text, as in a time of day
    /// (`13:45:06`); else the text behind the document is garbage (recorded
    /// 2027-01-01, #1716).
    fn stray_colon(&mut self) -> Option<Broken> {
        let colon = self.at("misplaced colon", self.with_next());
        self.pos += 1;
        let first = self.next()?;
        // A number is read whole, with its point and exponent.
        if is_word(first) && !first.is_ascii_digit() {
            self.pos = self.run(self.pos, is_word);
        } else if matches!(first, '0'..='9' | '"' | '\'' | '[' | '{' | '+' | '-' | '.') {
            self.value(first, 0).ok()?;
        } else {
            return None;
        }
        self.next().map(|_| colon)
    }

    /// The one value of the text; `Undefined` when there is none.
    fn document(mut self) -> Result<Json, Broken> {
        let Some(first) = self.next() else {
            return Ok(Json::Undefined);
        };
        let value = match first {
            // A comma after nothing.
            ',' => Json::Null,
            first => self.value(first, 0)?,
        };
        let end = self.pos;
        let mut next = self.next();
        // One comma may follow.
        let comma = next == Some(',');
        if comma {
            self.pos += 1;
            next = self.next();
        }
        let garbage = self.at(GARBAGE, self.with_next());
        let more = self.at(SEVERAL, self.with_next());
        let Some(c) = next else {
            return Ok(value);
        };
        if matches!(c, '"' | '\'') {
            return Err(self.string(c).map_or(garbage, |_| more));
        }
        if c == ',' {
            return Err(more);
        }
        let word = !matches!(first, '"' | '\'' | '[' | '{');
        Err(match c {
            // Directly after a word it is a part of that.
            ']' | '}' if !word || self.pos > end => self.misplaced(c).unwrap_or(garbage),
            '[' | '{' if !word => more,
            ':' => self.stray_colon().unwrap_or(garbage),
            c if !word && self.pos == end => self.misplaced(c).unwrap_or(garbage),
            _ => garbage,
        })
    }
}

/// JSON text as a value, as `PARSE_JSON` reads it; `None`, which is SQL NULL,
/// for `undefined` and for text with nothing in it.
///
/// # Errors
/// `100069` for text that is not JSON, or that has a key twice under
/// [`Duplicates::Reject`].
pub fn parse(text: &str, duplicates: Duplicates) -> Result<Option<Json>, SfError> {
    let value = Parser {
        text,
        pos: 0,
        duplicates,
        stored: false,
        written: false,
    }
    .document()?;
    Ok((value != Json::Undefined).then_some(value))
}

/// What is wrong with a file of JSON values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenFile {
    /// The error and its place.
    pub broken: Broken,
    /// How many values the file has before it.
    pub row: u64,
    /// The line on which the value before it ended, or the comma behind that,
    /// where Snowflake says that the broken one starts.
    pub start: u64,
    /// The bytes of the file before the place where reading goes on, which is
    /// behind the broken value.
    pub end: usize,
}

/// Where a file with `STRIP_OUTER_ARRAY` is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outer {
    /// Not in an array, or without that option.
    Outside,
    /// In an array whose elements are the values.
    Inside,
    /// Right behind such an array, where nothing may come.
    Behind,
}

/// Reads the values of a file and gives them to `found`, and what is wrong
/// with the broken ones, until it returns false. White space can be between
/// the values, a comma, or nothing at all; a comma without a value before it
/// stands for `null`. With `strip` the elements of an array are values.
/// All of it is recorded (2026-12-25).
pub(super) fn read_values(
    text: &str,
    duplicates: Duplicates,
    (strip, written): (bool, bool),
    found: &mut dyn FnMut(Result<Json, BrokenFile>, usize) -> bool,
) {
    let mut parser = Parser {
        text,
        pos: 0,
        duplicates,
        stored: false,
        written,
    };
    // The parser has the text behind the last error, which starts in line
    // `line` behind `taken` bytes of it: a file of errors is read once.
    let (mut line, mut taken) = (1_u64, 0);
    let mut row = 0;
    let mut outer = Outer::Outside;
    // Whether a comma would have no value before it.
    let mut bare = true;
    loop {
        let start = parser.pos;
        let Some(c) = parser.next() else { return };
        let from = parser.pos;
        let mut opens = false;
        let value = match (outer, c) {
            (Outer::Behind, c) => Err(parser
                .misplaced(c)
                .unwrap_or_else(|| parser.at("garbage after outer ]", parser.with_next()))),
            (Outer::Outside, '[') if strip => {
                parser.pos += 1;
                (outer, bare) = (Outer::Inside, true);
                continue;
            }
            (Outer::Inside, ']') => {
                parser.pos += 1;
                outer = Outer::Behind;
                continue;
            }
            (_, ',') => {
                parser.pos += 1;
                if !bare {
                    bare = true;
                    continue;
                }
                Ok(Json::Null)
            }
            (_, ':') => {
                opens = true;
                let reason = "misplaced colon, possibly caused by missing { earlier";
                Err(parser.at(reason, parser.with_next()))
            }
            (_, c) => {
                bare = false;
                parser.value(c, 0)
            }
        };
        let broken = match value {
            Ok(value) => {
                row += 1;
                let end = text.len() - parser.text.len() + parser.pos;
                if !found(Ok(value), end) {
                    return;
                }
                continue;
            }
            Err(mut broken) => {
                if broken.line == 1 {
                    broken.character += taken;
                }
                broken.line += line - 1;
                broken
            }
        };
        let start = parser.line(start).0 + line - 1;
        let next = behind_broken(parser.text, from, parser.pos, opens);
        let end = text.len() - parser.text.len() + next;
        let broken = BrokenFile {
            broken,
            row,
            start,
            end,
        };
        if !found(Err(broken), end) {
            return;
        }
        row += 1;
        bare = false;
        if outer == Outer::Behind {
            outer = Outer::Outside;
        }
        let (read, rest) = parser.text.split_at(next);
        line += u64::try_from(read.matches('\n').count()).unwrap_or(0);
        taken = match read.rfind('\n') {
            Some(at) => read.len() - at - 1,
            None => taken + read.len(),
        };
        (parser.text, parser.pos) = (rest, 0);
    }
}

/// Where Snowflake goes on after a value that starts at `from` and is broken
/// at `at`: when every bracket that it opened is closed. What is wrong in
/// between is not told. `opens`: the value is a colon that counts as an
/// opening brace.
fn behind_broken(text: &str, from: usize, at: usize, opens: bool) -> usize {
    let mut open = Vec::new();
    let mut pos = from;
    while let Some(c) = text[pos..].chars().next() {
        // Commas and the like don't end what is left out.
        let mut token = true;
        let run = |f: fn(char) -> bool| text.len() - text[pos..].trim_start_matches(f).len();
        pos = match c {
            '"' | '\'' => behind_string(text, pos),
            '[' | '{' => {
                open.push(c);
                pos + 1
            }
            ']' | '}' => {
                let opener = if c == ']' { '[' } else { '{' };
                // One that nothing opened closes everything.
                open.truncate(open.iter().rposition(|o| *o == opener).unwrap_or(0));
                pos + 1
            }
            ':' if opens && pos == from => {
                open.push('{');
                pos + 1
            }
            '0'..='9' | '.' | '+' | '-' => {
                let end = run(|c| is_word(c) || matches!(c, '.' | '+' | '-'));
                // Nor does a sign without a number.
                token = !text[pos..end].bytes().all(|b| matches!(b, b'+' | b'-'));
                end
            }
            c if is_word(c) => run(is_word),
            c => {
                token = false;
                pos + c.len_utf8()
            }
        };
        if token && open.is_empty() && pos >= at {
            return pos;
        }
    }
    text.len()
}

/// The end of the string that starts at `from`: behind its quotation mark or
/// the line break that it can't have.
fn behind_string(text: &str, from: usize) -> usize {
    let mut chars = text[from..].char_indices();
    let quote = chars.next().map(|(_, c)| c);
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            c if matches!(c, '\n' | '\r') || Some(c) == quote => return from + at + 1,
            _ => {}
        }
    }
    text.len()
}

/// The values of a file; with `strip` the elements of an array are values.
///
/// # Errors
/// [`BrokenFile`] for the first value that is not JSON.
pub fn records(text: &str, duplicates: Duplicates, strip: bool) -> Result<Vec<Json>, BrokenFile> {
    let (mut values, mut broken) = (Vec::new(), None);
    read_values(text, duplicates, (strip, false), &mut |value, _| {
        match value {
            Ok(value) => values.push(value),
            Err(e) => broken = Some(e),
        }
        broken.is_none()
    });
    broken.map_or(Ok(values), Err)
}

/// [`records`] for `INFER_SCHEMA`, which reads the type of a number from how
/// it is written: an exact number keeps the zeros at the end of its fraction.
/// A number whose type Snowflake gives isn't recorded (`NaN`, `Infinity`,
/// `0x1F`, more digits than an exact number has) is a [`Json::Typed`], which
/// no file holds.
///
/// # Errors
/// As [`records`].
pub fn records_as_written(
    text: &str,
    duplicates: Duplicates,
    strip: bool,
) -> Result<Vec<Json>, BrokenFile> {
    let (mut values, mut broken) = (Vec::new(), None);
    read_values(text, duplicates, (strip, true), &mut |value, _| {
        match value {
            Ok(value) => values.push(value),
            Err(e) => broken = Some(e),
        }
        broken.is_none()
    });
    broken.map_or(Ok(values), Err)
}

/// What a `COPY` that goes on after an error reads of a file.
#[derive(Debug, PartialEq, Eq)]
pub struct Readable<T> {
    /// The values with their numbers in the file, from 1.
    pub values: Vec<(u64, T)>,
    /// The first broken value.
    pub first: Option<BrokenFile>,
    /// How many are broken.
    pub broken: u64,
}

/// [`records`] for a `COPY` that goes on after an error.
#[must_use]
pub fn records_all(text: &str, duplicates: Duplicates, strip: bool) -> Readable<Json> {
    let mut all = Readable {
        values: Vec::new(),
        first: None,
        broken: 0,
    };
    let mut row = 0;
    read_values(text, duplicates, (strip, false), &mut |value, _| {
        row += 1;
        match value {
            Ok(value) => all.values.push((row, value)),
            Err(e) => {
                all.first.get_or_insert(e);
                all.broken += 1;
            }
        }
        true
    });
    all
}

/// Every broken value of a file, for a `COPY` that only looks for errors.
#[must_use]
pub fn every_broken(text: &str, duplicates: Duplicates, strip: bool) -> Vec<BrokenFile> {
    let mut all = Vec::new();
    read_values(text, duplicates, (strip, false), &mut |value, _| {
        all.extend(value.err());
        true
    });
    all
}

/// What a value of a file is, as far as an `OBJECT` or `ARRAY` column asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// An object.
    Object,
    /// An array.
    Array,
    /// JSON `null`.
    Null,
    /// A string, a number, `true` or `false`.
    Other,
    /// What isn't JSON.
    Broken,
}

/// The shape of every value of a file, in its order, and where Snowflake says
/// that it ends: behind its last byte, and one further for a number or a
/// word, which it has to read past (recorded 2026-12-26).
#[must_use]
pub fn shapes(text: &str, duplicates: Duplicates, strip: bool) -> Vec<(Shape, usize)> {
    let mut all = Vec::new();
    read_values(text, duplicates, (strip, false), &mut |value, end| {
        all.push(match value {
            Ok(Json::Object(_)) => (Shape::Object, end),
            Ok(Json::Array(_)) => (Shape::Array, end),
            Ok(Json::String(_)) => (Shape::Other, end),
            Ok(Json::Null) => (Shape::Null, end + 1),
            Ok(_) => (Shape::Other, end + 1),
            Err(broken) => (Shape::Broken, broken.end),
        });
        true
    });
    all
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
        stored: true,
        written: false,
    }
    .document()
    .map_err(|e| SfError::internal(format!("stored VARIANT is not canonical: {}", e.reason)))
}

/// How a double that has no digits is written.
const fn not_finite(v: f64) -> &'static str {
    if v.is_nan() {
        "NaN"
    } else if v > 0.0 {
        "Infinity"
    } else {
        "-Infinity"
    }
}

/// A double as Snowflake prints one inside a `VARIANT`: 15 fractional digits
/// and an exponent of at least two digits.
fn double(out: &mut String, v: f64) {
    if !v.is_finite() {
        out.push_str(not_finite(v));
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

/// `value / one`, rounded half away from zero.
pub(super) const fn rounded(value: i128, one: i128) -> i128 {
    let (whole, rest) = (value / one, value % one);
    // Twice the rest can be past 128 bits with a sign.
    if rest.unsigned_abs() * 2 >= one.unsigned_abs() {
        whole + value.signum()
    } else {
        whole
    }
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

    /// The nearest double.
    #[must_use]
    pub fn double(self) -> f64 {
        match self {
            // Reading the digits rounds once; a division would round twice.
            Self::Fixed { .. } => self.text().parse().unwrap_or(f64::NAN),
            Self::Double(v) => v,
        }
    }

    /// `stored` writes a double with all its digits, so that it reads back
    /// as the same double.
    fn write(self, out: &mut String, stored: bool) {
        match self {
            Self::Fixed { unscaled, scale } => fixed(out, unscaled, scale),
            Self::Double(v) if stored && v.is_finite() => {
                let _ = write!(out, "{v:e}");
            }
            Self::Double(v) => double(out, v),
        }
    }

    /// The exact number `text` writes with digits and at most one point.
    /// `None` where Snowflake has a double instead (recorded 2026-12-25): more
    /// than 37 places without their trailing zeros, or digits past 128 bits.
    fn exact(text: &str, negative: bool) -> Option<Self> {
        let (whole, places) = text.split_once('.').unwrap_or((text, ""));
        let places = places.trim_end_matches('0');
        let scale = u8::try_from(places.len()).ok().filter(|s| *s <= 37)?;
        let digits = format!("{}0{whole}{places}", if negative { "-" } else { "" });
        let unscaled = digits.parse().ok()?;
        Some(Self::Fixed { unscaled, scale })
    }

    /// This number with the digits after the point that `text` has, where
    /// they fit; [`Self::exact`] drops the zeros at their end.
    fn padded(self, text: &str) -> Self {
        let Self::Fixed { unscaled, scale } = self else {
            return self;
        };
        let written = text.split_once('.').map_or(0, |(_, places)| places.len());
        u8::try_from(written)
            .ok()
            .and_then(|written| {
                let zeros = 10_i128.checked_pow(written.checked_sub(scale)?.into())?;
                let unscaled = unscaled.checked_mul(zeros)?;
                Some(Self::Fixed {
                    unscaled,
                    scale: written,
                })
            })
            .unwrap_or(self)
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
            Self::Typed(v) if stored => out.push_str(&v.stored()),
            Self::Typed(v) => quoted(out, &v.text()),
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

    /// Makes every `TIMESTAMP_LTZ` in the value one that is printed in `zone`,
    /// the time zone of the session that reads it.
    pub(super) fn show_in(&mut self, zone: Tz) {
        match self {
            Self::Typed(Typed::Ltz(at, offset, _)) => {
                *offset = typed::offset(*at, zone).unwrap_or_default();
            }
            Self::Array(items) => items.iter_mut().for_each(|item| item.show_in(zone)),
            Self::Object(pairs) => pairs.iter_mut().for_each(|(_, v)| v.show_in(zone)),
            _ => {}
        }
    }

    /// Gives every time and timestamp in the value the full scale, so that
    /// values that are equal have one stored text.
    pub(crate) fn drop_scales(&mut self) {
        match self {
            Self::Typed(
                Typed::Time(_, scale)
                | Typed::Ntz(_, scale)
                | Typed::Ltz(_, _, scale)
                | Typed::Tz(_, _, scale),
            ) => *scale = Scale::FULL,
            Self::Array(items) => items.iter_mut().for_each(Self::drop_scales),
            Self::Object(pairs) => pairs.iter_mut().for_each(|(_, v)| v.drop_scales()),
            _ => {}
        }
    }

    /// What a cast to `VARCHAR` gives, and what a function that takes a string
    /// reads: a string without its quotes, a double as a `FLOAT` is cast, and
    /// [`Self::compact`] for the rest. `None`, which is NULL, for JSON `null`.
    #[must_use]
    pub fn varchar(self) -> Option<String> {
        match self {
            Self::Null | Self::Undefined => None,
            Self::String(s) => Some(s),
            Self::Typed(v) => Some(v.text()),
            Self::Number(Number::Double(v)) => Some(crate::as_text::float(v)),
            other => Some(other.compact()),
        }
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

    fn value(text: &str) -> Json {
        parse(text, Duplicates::Reject).unwrap().unwrap()
    }

    fn compact(text: &str) -> String {
        value(text).compact()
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
    fn canonical_text_reads_back() {
        for text in [
            r#"{"a":[1,undefined,null,1.5e0,"x"],"b":{"c":false}}"#,
            "1.5",
            "\"\\u0001\"",
            "1.7976931348623157e308",
            "3.0000000000000004e-1",
            "-0e0",
            "5e-324",
            "[NaN,Infinity,-Infinity]",
            "170141183460469231731687303715884105727",
        ] {
            assert_eq!(read(text).unwrap().stored(), text, "{text}");
        }
        assert!(read("{").is_err());
        // What is printed is rounded; what is stored is not.
        let value = value("1.7976931348623157e308");
        assert_eq!(value.compact(), "1.797693134862316e+308");
        assert_eq!(read(&value.stored()).unwrap(), value);
    }

    #[test]
    fn pretty_text_has_one_element_on_each_line() {
        let pretty = |text| value(text).pretty();
        assert_eq!(
            pretty(r#"{"b":[1,{"c":[]}],"a":"x","e":{}}"#),
            "{\n  \"a\": \"x\",\n  \"b\": [\n    1,\n    {\n      \"c\": []\n    }\n  ],\n  \"e\": {}\n}"
        );
        assert_eq!(pretty("1"), "1");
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
        let most = value(&nested(MAX_DEPTH));
        assert_eq!(most.depth(), MAX_DEPTH);
        assert_eq!(read(&most.stored()).unwrap(), most);
        assert!(parse(&nested(MAX_DEPTH + 1), Duplicates::Reject).is_err());
    }
}
