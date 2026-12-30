//! The escapes of a string literal (#1401).
//!
//! `sqlparser` knows `\b \f \n \r \t \0`, but drops the backslash of `\x41`,
//! `\101` and `\u00e9` and keeps the digits, and reads `\a` and `\Z` as control
//! characters where Snowflake has the letters. Every reader of tokens here
//! takes them from [`Tokenizer`], which gives each string the value Snowflake
//! has and leaves its place, and so the text as written, alone.
//!
//! Recorded on Snowflake 2026-12-30.

use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, TokenizerError};

/// The tokenizer of `sqlparser`, with strings as Snowflake reads them.
pub(crate) struct Tokenizer<'a> {
    sql: &'a str,
}

impl<'a> Tokenizer<'a> {
    pub(crate) fn new(sql: &'a str) -> Self {
        Self { sql }
    }

    pub(crate) fn tokenize(&mut self) -> Result<Vec<Token>, TokenizerError> {
        let tokens = self.tokenize_with_location()?;
        Ok(tokens.into_iter().map(|token| token.token).collect())
    }

    pub(crate) fn tokenize_with_location(&mut self) -> Result<Vec<TokenWithSpan>, TokenizerError> {
        let dialect = SnowflakeDialect {};
        let mut tokens =
            sqlparser::tokenizer::Tokenizer::new(&dialect, self.sql).tokenize_with_location()?;
        if self.sql.contains('\\') {
            let mut place = Place::of(self.sql);
            for token in &mut tokens {
                if let Token::SingleQuotedString(value) = &mut token.token
                    && let Some(written) = place.from(&token.span.start)
                    // A local path in quotes has no escapes.
                    && !written.get(1..8).is_some_and(|s| s.eq_ignore_ascii_case("file://"))
                    && let Ok(read) = read(written)
                {
                    *value = read;
                }
            }
        }
        Ok(tokens)
    }
}

/// A place in the text that only moves on: tokens come in the order of the
/// text, so finding all of them reads it once.
struct Place<'a> {
    rest: &'a str,
    line: u64,
    column: u64,
}

impl<'a> Place<'a> {
    fn of(sql: &'a str) -> Self {
        Self {
            rest: sql,
            line: 1,
            column: 1,
        }
    }

    /// The text from the string that begins at `at`, which is no earlier than
    /// the one before.
    fn from(&mut self, at: &Location) -> Option<&'a str> {
        while self.line < at.line {
            self.rest = self.rest.split_once('\n')?.1;
            (self.line, self.column) = (self.line + 1, 1);
        }
        let mut chars = self.rest.chars();
        while self.column < at.column {
            chars.next()?;
            self.column += 1;
        }
        self.rest = chars.as_str();
        self.rest.starts_with('\'').then_some(self.rest)
    }
}

/// An escape that Snowflake refuses: its code and what it says.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refused {
    pub(crate) code: &'static str,
    pub(crate) what: String,
}

/// The value of the string literal that `text` begins with.
pub(crate) fn read(text: &str) -> Result<String, Refused> {
    let mut chars = text.chars().skip(1).peekable();
    let mut value = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\'' if chars.peek() == Some(&'\'') => {
                chars.next();
                value.push('\'');
            }
            '\'' => break,
            '\\' => {
                let Some(escaped) = chars.next() else { break };
                value.push(match escaped {
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'x' => hex(&mut chars)?,
                    'u' => unicode(&mut chars)?,
                    '0'..='7' => octal(escaped, &mut chars),
                    other => other,
                });
            }
            other => value.push(other),
        }
    }
    Ok(value)
}

type Chars<'a> = std::iter::Peekable<std::iter::Skip<std::str::Chars<'a>>>;

/// Up to `most` hexadecimal digits.
fn digits(chars: &mut Chars<'_>, most: usize) -> String {
    std::iter::from_fn(|| chars.next_if(char::is_ascii_hexdigit))
        .take(most)
        .collect()
}

/// `\xhh`: the character with that number.
fn hex(chars: &mut Chars<'_>) -> Result<char, Refused> {
    let written = digits(chars, 2);
    u8::from_str_radix(&written, 16)
        .ok()
        .filter(|_| written.len() == 2)
        .map(char::from)
        .ok_or_else(|| Refused {
            code: "001830",
            what: format!(
                "Invalid hex escape sequence '\\x{written}'; should be exactly 2 digits."
            ),
        })
}

/// The four digits of a `\u`.
fn unit(chars: &mut Chars<'_>) -> Result<u32, Refused> {
    let written = digits(chars, 4);
    u32::from_str_radix(&written, 16)
        .ok()
        .filter(|_| written.len() == 4)
        .ok_or_else(|| Refused {
            code: "001831",
            what: format!(
                "Invalid unicode escape sequence '\\u{written}'; should be exactly 4 digits."
            ),
        })
}

/// `\uhhhh`, or the two of a surrogate pair.
fn unicode(chars: &mut Chars<'_>) -> Result<char, Refused> {
    let first = unit(chars)?;
    let alone = |code, which: &str, unit: u32, needs: &str| Refused {
        code,
        what: format!(
            "Invalid Unicode string literal; {which} surrogate '\\u{unit:04X}' must be {needs}."
        ),
    };
    let high = || {
        alone(
            "001834",
            "high",
            first,
            "followed by a low surrogate ('\\uDC00'-'\\uDFFF')",
        )
    };
    let code = match first {
        0xD800..=0xDBFF => {
            if chars.next() != Some('\\') || chars.next() != Some('u') {
                return Err(high());
            }
            let second = unit(chars)?;
            if !(0xDC00..=0xDFFF).contains(&second) {
                return Err(high());
            }
            0x1_0000 + ((first - 0xD800) << 10) + (second - 0xDC00)
        }
        0xDC00..=0xDFFF => {
            return Err(alone(
                "001835",
                "low",
                first,
                "preceded by a high surrogate ('\\uD800'-'\\uDBFF')",
            ));
        }
        other => other,
    };
    char::from_u32(code).ok_or_else(high)
}

/// `\o`, `\oo` or `\ooo`: as many digits as stay below 256.
fn octal(first: char, chars: &mut Chars<'_>) -> char {
    let mut value = first.to_digit(8).unwrap_or_default();
    for _ in 0..2 {
        let next = chars.peek().and_then(|c| c.to_digit(8));
        match next.map(|digit| value * 8 + digit) {
            Some(longer) if longer < 256 => value = longer,
            _ => break,
        }
        chars.next();
    }
    char::from(u8::try_from(value).unwrap_or_default())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Minutes, were each string looked for from the start of its line.
    #[test]
    fn a_long_line_is_read_once() {
        let sql = format!("insert into t values {}", r"('\x41'),".repeat(100_000));
        let tokens = Tokenizer::new(&sql).tokenize().unwrap();
        let strings = tokens
            .iter()
            .filter(|t| **t == Token::SingleQuotedString("A".to_string()));
        assert_eq!(strings.count(), 100_000);
    }

    #[test]
    fn escapes_read_as_recorded() {
        for (written, value) in [
            (r"'\x41\101\u00e9'", "AA\u{e9}"),
            (r"'\q\a\v\Z\N\%\_'", "qavZN%_"),
            (r"'\b\f\n\r\t\0'", "\u{8}\u{c}\n\r\t\0"),
            (r"'\U00E9\X41'", "U00E9X41"),
            (r"'\1011\377\200\xff\x80'", "A1\u{ff}\u{80}\u{ff}\u{80}"),
            (r"'\18\400\478\3777\000\08'", "\u{1}8 0'8\u{ff}7\0\u{0}8"),
            (r"'\ud83d\ude00'", "\u{1f600}"),
            (r"'it''s\'\\x41'", r"it's'\x41"),
        ] {
            assert_eq!(read(written).as_deref(), Ok(value), "{written}");
        }
        for (written, code) in [
            (r"'\x4'", "001830"),
            (r"'\xg1'", "001830"),
            (r"'\u00'", "001831"),
            (r"'\ud83d'", "001834"),
            (r"'\ud83dx'", "001834"),
            (r"'\ude00'", "001835"),
        ] {
            assert_eq!(read(written).map_err(|r| r.code), Err(code), "{written}");
        }
    }
}
