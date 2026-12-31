//! Statements about staged files: `PUT`, `GET`, `LIST`, `REMOVE`,
//! `COPY INTO <table>` and `COPY INTO <location>` (`stage/unload.rs`).
//!
//! sqlparser doesn't know `PUT`, and a stage location (`@db.schema.stage/path`,
//! `@~`, `@%table`) and a `file://` path are not SQL tokens, so these statements
//! are read from the text by a small scanner of their own.
//!
//! This module only reads the syntax. Every clause after the location is a
//! `KEY = value` option, kept in the order written; the service decides which
//! options it knows and what they mean, and refuses the others.
//!
//! ```text
//! PUT file://<path> <location> [ <KEY> = <value> ... ]
//! GET <location> file://<path> [ <KEY> = <value> ... ]
//! { LIST | LS } <location> [ PATTERN = '<regex>' ]
//! { REMOVE | RM } <location> [ PATTERN = '<regex>' ]
//! SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '<location>', FILE_FORMAT => '<name>'))
//! COPY INTO <table> [ ( <column>, ... ) ]
//!   FROM { <location> | ( SELECT <item>, ... FROM <location> [ <alias> ] ) }
//!   [ <KEY> = <value> ... ]
//! <item> ::= an expression over [ <alias>. ] $<n> [ :<element> ] [ [ AS ] <name> ]
//! ```

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::ops::ControlFlow;

use snowmock_core::{Ident, SfError, SfResult};
use sqlparser::ast::Expr;

use crate::names::ObjName;
use crate::walk::visit_expressions;
use crate::{Compiled, limits};

pub(crate) mod source;
mod unload;

pub use source::{StagedSource, is_staged, resolve_staged_arguments};
pub use unload::Unload;

/// Which stage a location names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageRef {
    /// `@[db.][schema.]name`: a named stage.
    Named(ObjName),
    /// `@~`: the current user's stage.
    User,
    /// `@%[db.][schema.]table`: a table's stage.
    Table(ObjName),
}

/// A stage and a path in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageLocation {
    /// The stage.
    pub stage: StageRef,
    /// What follows the stage's name, without the first `/`; empty when
    /// nothing follows. Files are found by this prefix.
    pub path: String,
}

/// The value of an option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionValue {
    /// A string constant, without its quotes.
    Text(String),
    /// A bare word or number, as written: `TRUE`, `CSV`, `4`, `my_format`.
    Word(String),
    /// `( 'a', 'b' )`: strings or words.
    List(Vec<String>),
    /// `( KEY = value ... )`.
    Options(Vec<(String, OptionValue)>),
    /// `?`: the bind at this position, counted from 1 over the statement.
    Bind(usize),
}

/// One item of the `SELECT` of a `COPY` with a transformation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyItem {
    /// The item without its name, as a query's expression over a table that
    /// holds the records: `$<n>` is its column `"$<n>"`.
    pub expr: String,
    /// The `<n>` of the fields that it reads.
    pub reads: BTreeSet<usize>,
    /// The same when it is only a field, or an element of one.
    pub field: Option<CopyField>,
}

/// A field of the staged file's records, as one item of a transformation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyField {
    /// `$<n>`: the n-th field of a record, counted from 1. A file whose
    /// records are objects (Parquet, JSON) has one field, the object.
    pub field: usize,
    /// `:<element>`: the element of that name in the field, as written
    /// (quoted or not, a path element keeps its case).
    pub element: Option<String>,
    /// `::<type>`: the type the value is cast to, as written.
    pub cast: Option<String>,
}

/// `KEY = value` options in the order written, keys upper-case.
pub type Options = Vec<(String, OptionValue)>;

/// Where a `PUT` puts files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutLocation {
    /// A location in the statement.
    Written(StageLocation),
    /// `?`: the bind at this position holds the text of one.
    Bind(usize),
}

/// `PUT file://<path> <location> [options]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Put {
    /// The local file or pattern, as written, `file://` included. Only the
    /// driver reads it.
    pub source: String,
    /// Where the files go.
    pub location: PutLocation,
    /// `PARALLEL`, `AUTO_COMPRESS`, `SOURCE_COMPRESSION`, `OVERWRITE`.
    pub options: Options,
}

/// `LIST <location> [PATTERN = '<regex>']`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    /// Which files.
    pub location: StageLocation,
    /// `PATTERN`.
    pub options: Options,
}

/// `GET <location> file://<path> [options]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Get {
    /// Which files.
    pub location: StageLocation,
    /// The local directory, as written, `file://` included. Only the driver
    /// reads it.
    pub target: String,
    /// `PARALLEL`, `PATTERN`.
    pub options: Options,
}

/// `REMOVE <location> [PATTERN = '<regex>']`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remove {
    /// Which files.
    pub location: StageLocation,
    /// `PATTERN`.
    pub options: Options,
}

/// `SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => ..., FILE_FORMAT => ...))`:
/// the columns of staged files. Only this form of the statement is known, and
/// the same with `COLUMN_NAME, TYPE` for the `*`. The function also takes
/// `FILES`, `IGNORE_CASE`, `MAX_FILE_COUNT`, `MAX_RECORDS_PER_FILE` and
/// `KIND => 'STANDARD'`, in any order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferSchema {
    /// `LOCATION`: a string that holds a stage location, or a bind.
    pub location: OptionValue,
    /// `FILE_FORMAT`: a string that holds a file format's name, or a bind.
    pub format: OptionValue,
    /// `FILES`: a string or a list of them, paths behind the location.
    pub files: Option<OptionValue>,
    /// `IGNORE_CASE`.
    pub ignore_case: Option<OptionValue>,
    /// `MAX_FILE_COUNT`.
    pub max_file_count: Option<OptionValue>,
    /// `MAX_RECORDS_PER_FILE`.
    pub max_records_per_file: Option<OptionValue>,
    /// `COLUMN_NAME, TYPE` in place of `*`: only the first two columns.
    pub names_and_types: bool,
    /// Whether `ORDER BY ORDER_ID, COLUMN_NAME` follows, as Snowpark writes.
    pub ordered: bool,
}

/// `COPY INTO <table> [(columns)] FROM <location> [options]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyInto {
    /// Target table.
    pub table: ObjName,
    /// Target columns, canonical; empty means all, in table order.
    pub columns: Vec<String>,
    /// Which files.
    pub location: StageLocation,
    /// With a transformation: what each target column is loaded from, in the
    /// order of the columns.
    pub select: Option<Vec<CopyItem>>,
    /// The name that the transformation gives the location, canonical.
    pub alias: Option<String>,
    /// `FILES`, `PATTERN`, `FILE_FORMAT` and the copy options.
    pub options: Options,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// An identifier or keyword; `quoted` for `"..."`.
    Word {
        text: String,
        quoted: bool,
    },
    /// A string constant.
    Str(String),
    /// A number.
    Number(String),
    Eq,
    LParen,
    RParen,
    Comma,
    Period,
    /// `?`: a bind, with its position.
    Placeholder(usize),
    /// Any other character.
    Other(char),
}

fn syntax(detail: impl std::fmt::Display) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error: {detail}"),
    )
}

struct Scanner<'a> {
    text: &'a str,
    pos: usize,
    /// For text the catalog kept: its string constants were unescaped when
    /// the statement was stored, so they are read as they are.
    stored: bool,
    /// How many `?` placeholders were read so far.
    binds: usize,
    /// How many lists of options the cursor is inside.
    depth: usize,
}

/// How deep lists of options may nest. Snowflake has two levels at most; the
/// reader calls itself for each, so without a limit a long statement ends the
/// process.
const DEEPEST_OPTIONS: usize = 50;

impl<'a> Scanner<'a> {
    /// At the start of a statement.
    fn new(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            stored: false,
            binds: 0,
            depth: 0,
        }
    }

    fn rest(&self) -> &'a str {
        &self.text[self.pos..]
    }

    fn peek_char(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek_char()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    /// Skips whitespace and comments.
    fn skip(&mut self) {
        loop {
            let rest = self.rest();
            if let Some(c) = rest.chars().next().filter(|c| c.is_whitespace()) {
                self.pos += c.len_utf8();
            } else if rest.starts_with("--") || rest.starts_with("//") {
                self.pos += rest.find('\n').unwrap_or(rest.len());
            } else if let Some(comment) = rest.strip_prefix("/*") {
                // `/*/` opens a comment and doesn't close it.
                self.pos += comment.find("*/").map_or(rest.len(), |end| end + 4);
            } else {
                return;
            }
        }
    }

    /// Whether only semicolons, whitespace and comments are left.
    fn done(&mut self) -> bool {
        loop {
            self.skip();
            if self.peek_char() == Some(';') {
                self.pos += 1;
            } else {
                return self.rest().is_empty();
            }
        }
    }

    /// A single-quoted string constant at the cursor, with Snowflake's escape
    /// sequences.
    fn string(&mut self) -> SfResult<String> {
        if self.stored {
            return self.stored_string();
        }
        let start = self.pos;
        self.bump();
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(syntax("unterminated string constant")),
                Some('\'') => {
                    if self.peek_char() == Some('\'') {
                        self.bump();
                        out.push('\'');
                    } else {
                        return Ok(out);
                    }
                }
                Some('\\') => out.push(self.escape(start)?),
                Some(c) => out.push(c),
            }
        }
    }

    /// The character that the escape sequence after a backslash stands for, in
    /// a string constant that starts at `start`. As recorded on Snowflake.
    fn escape(&mut self, start: usize) -> SfResult<char> {
        let c = self
            .bump()
            .ok_or_else(|| syntax("unterminated string constant"))?;
        Ok(match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'x' => self.hex_escape('x', 2, start)?,
            'u' => self.hex_escape('u', 4, start)?,
            '0'..='7' => {
                // Up to three octal digits, as far as they make one byte.
                let mut value = c.to_digit(8).unwrap_or_default();
                for _ in 0..2 {
                    let next = self.peek_char().and_then(|d| d.to_digit(8));
                    let Some(next) = next.map(|d| value * 8 + d).filter(|v| *v <= 0xff) else {
                        break;
                    };
                    value = next;
                    self.bump();
                }
                char::from_u32(value).unwrap_or_default()
            }
            // Before any other character the backslash is dropped.
            other => other,
        })
    }

    /// The character of `\xhh` or `\uhhhh`, after the letter.
    fn hex_escape(&mut self, letter: char, digits: usize, start: usize) -> SfResult<char> {
        let found: String = self
            .rest()
            .chars()
            .take(digits)
            .take_while(char::is_ascii_hexdigit)
            .collect();
        let value = u32::from_str_radix(&found, 16)
            .ok()
            .and_then(char::from_u32);
        if let (true, Some(value)) = (found.len() == digits, value) {
            self.pos += digits;
            return Ok(value);
        }
        let (code, kind) = if letter == 'x' {
            ("001830", "hex")
        } else {
            ("001831", "unicode")
        };
        let before = &self.text[..start];
        let line = before.matches('\n').count() + 1;
        let position = before.chars().rev().take_while(|c| *c != '\n').count();
        Err(SfError::new(
            code,
            "42601",
            format!(
                "SQL compilation error: error line {line} at position {position}\nInvalid {kind} \
                 escape sequence '\\{letter}{found}'; should be exactly {digits} digits."
            ),
        ))
    }

    /// A string constant of stored text at the cursor. Nothing in it is an
    /// escape, and a quote ends it only where a value can end: before
    /// whitespace, `,`, `)` or the end of the text.
    fn stored_string(&mut self) -> SfResult<String> {
        self.bump();
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(syntax("unterminated string constant")),
                Some('\'')
                    if self
                        .peek_char()
                        .is_none_or(|c| c.is_whitespace() || c == ',' || c == ')') =>
                {
                    return Ok(out);
                }
                Some(c) => out.push(c),
            }
        }
    }

    /// A `$$...$$` string constant at the cursor: nothing in it is an escape.
    fn dollar_string(&mut self) -> SfResult<String> {
        self.pos += 2;
        let rest = self.rest();
        let end = rest
            .find("$$")
            .ok_or_else(|| syntax("unterminated string constant"))?;
        self.pos += end + 2;
        Ok(rest[..end].to_string())
    }

    /// A `"..."` identifier at the cursor, without its quotes.
    fn quoted_ident(&mut self) -> SfResult<String> {
        self.bump();
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(syntax("unterminated identifier")),
                Some('"') => {
                    if self.peek_char() == Some('"') {
                        self.bump();
                        out.push('"');
                    } else {
                        return Ok(out);
                    }
                }
                Some(c) => out.push(c),
            }
        }
    }

    fn take_while(&mut self, keep: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest();
        let len = rest.find(|c| !keep(c)).unwrap_or(rest.len());
        self.pos += len;
        &rest[..len]
    }

    fn next(&mut self) -> SfResult<Option<Tok>> {
        self.skip();
        let Some(c) = self.peek_char() else {
            return Ok(None);
        };
        Ok(Some(match c {
            '\'' => Tok::Str(self.string()?),
            '$' if self.rest().starts_with("$$") => Tok::Str(self.dollar_string()?),
            '"' => Tok::Word {
                text: self.quoted_ident()?,
                quoted: true,
            },
            c if c.is_alphabetic() || c == '_' => Tok::Word {
                text: self
                    .take_while(|c| c.is_alphanumeric() || c == '_' || c == '$')
                    .to_string(),
                quoted: false,
            },
            c if c.is_ascii_digit() => Tok::Number(
                self.take_while(|c| c.is_ascii_digit() || c == '.')
                    .to_string(),
            ),
            _ => {
                self.bump();
                match c {
                    '=' => Tok::Eq,
                    '(' => Tok::LParen,
                    ')' => Tok::RParen,
                    ',' => Tok::Comma,
                    '.' => Tok::Period,
                    '?' => {
                        self.binds += 1;
                        Tok::Placeholder(self.binds)
                    }
                    other => Tok::Other(other),
                }
            }
        }))
    }

    fn peek(&mut self) -> SfResult<Option<Tok>> {
        let at = (self.pos, self.binds);
        let tok = self.next();
        (self.pos, self.binds) = at;
        tok
    }

    /// The next token if it is the keyword `word`.
    fn eat_word(&mut self, word: &str) -> bool {
        let at = self.pos;
        match self.next() {
            Ok(Some(Tok::Word {
                text,
                quoted: false,
            })) if text.eq_ignore_ascii_case(word) => true,
            _ => {
                self.pos = at;
                false
            }
        }
    }

    fn expect(&mut self, tok: &Tok, what: &str) -> SfResult<()> {
        match self.next()? {
            Some(found) if found == *tok => Ok(()),
            _ => Err(syntax(format!("expected {what}"))),
        }
    }

    /// `a[.b[.c]]`, canonical, with at most `max_parts` parts.
    fn name(&mut self, max_parts: usize) -> SfResult<ObjName> {
        let mut parts = Vec::new();
        loop {
            match self.next()? {
                Some(Tok::Word { text, quoted: true }) => parts.push(text),
                Some(Tok::Word {
                    text,
                    quoted: false,
                }) => parts.push(Ident::normalize(&text).as_str().to_string()),
                _ => return Err(syntax("expected an object name")),
            }
            // A period right after the part, not one after a space.
            if self.peek_char() == Some('.') {
                self.bump();
            } else {
                break;
            }
        }
        if parts.len() > max_parts {
            return Err(SfError::new(
                "002003",
                "02000",
                format!(
                    "SQL compilation error:\nInvalid object name '{}'.",
                    parts.join(".")
                ),
            ));
        }
        Ok(ObjName(parts))
    }

    /// A stage location at the cursor: bare (it ends at whitespace, `)` or
    /// `;`) or as a string constant.
    fn location(&mut self) -> SfResult<StageLocation> {
        self.skip();
        match self.peek_char() {
            Some('\'') => {
                let text = self.string()?;
                let mut inner = Scanner {
                    text: &text,
                    pos: 0,
                    stored: false,
                    binds: 0,
                    depth: 0,
                };
                // Inside quotes the path runs to the end, spaces included.
                inner.location_text(|_| true)
            }
            Some('@') => self.location_text(|c| !c.is_whitespace() && c != ')' && c != ';'),
            _ => Err(syntax("expected a stage location that starts with '@'")),
        }
    }

    fn location_text(&mut self, in_path: impl Fn(char) -> bool) -> SfResult<StageLocation> {
        if self.bump() != Some('@') {
            return Err(SfError::not_supported(
                "a location that is not an internal stage ('@...')",
            ));
        }
        let stage = match self.peek_char() {
            Some('~') => {
                self.bump();
                StageRef::User
            }
            Some('%') => {
                self.bump();
                StageRef::Table(self.name(3)?)
            }
            _ => StageRef::Named(self.name(3)?),
        };
        let path = match self.peek_char() {
            Some('/') => {
                self.bump();
                self.take_while(in_path).to_string()
            }
            Some(c) if in_path(c) => {
                return Err(syntax(format!("unexpected '{c}' in a stage location")));
            }
            _ => String::new(),
        };
        Ok(StageLocation { stage, path })
    }

    /// The value after `KEY =`.
    fn value(&mut self) -> SfResult<OptionValue> {
        Ok(match self.next()? {
            Some(Tok::Str(s)) => OptionValue::Text(s),
            Some(Tok::Number(n)) => OptionValue::Word(n),
            Some(Tok::Placeholder(position)) => OptionValue::Bind(position),
            Some(Tok::Word { text, quoted }) => {
                // A word may be a qualified name (`FORMAT_NAME = db.schema.fmt`).
                let written = |text: String, quoted: bool| {
                    if quoted {
                        format!("\"{}\"", text.replace('"', "\"\""))
                    } else {
                        text
                    }
                };
                let mut parts = vec![written(text, quoted)];
                while self.peek_char() == Some('.') {
                    self.bump();
                    match self.next()? {
                        Some(Tok::Word { text, quoted }) => parts.push(written(text, quoted)),
                        _ => return Err(syntax("expected a name after '.'")),
                    }
                }
                OptionValue::Word(parts.join("."))
            }
            Some(Tok::LParen) => {
                // `( KEY = value ... )` or `( 'a', 'b' )`.
                let at = (self.pos, self.binds);
                let keyed = matches!(self.next()?, Some(Tok::Word { quoted: false, .. }))
                    && self.next()? == Some(Tok::Eq);
                (self.pos, self.binds) = at;
                if keyed {
                    let options = self.nested(Self::options)?;
                    self.expect(&Tok::RParen, "')'")?;
                    OptionValue::Options(options)
                } else {
                    let mut items = Vec::new();
                    loop {
                        match self.next()? {
                            Some(Tok::RParen) => break,
                            Some(Tok::Comma) => {}
                            Some(Tok::Str(s) | Tok::Number(s)) => items.push(s),
                            Some(Tok::Word { text, .. }) => items.push(text),
                            _ => return Err(syntax("expected a value or ')'")),
                        }
                    }
                    OptionValue::List(items)
                }
            }
            _ => return Err(syntax("expected a value after '='")),
        })
    }

    /// Reads a list of options that is inside another.
    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> SfResult<T>) -> SfResult<T> {
        if self.depth == DEEPEST_OPTIONS {
            return Err(SfError::not_supported(
                "a list of options nested more than 50 levels deep",
            ));
        }
        self.depth += 1;
        let read = read(self);
        self.depth -= 1;
        read
    }

    /// `KEY = value` pairs while they continue, with or without commas between.
    fn options(&mut self) -> SfResult<Options> {
        let mut options = Vec::new();
        loop {
            let at = self.pos;
            let Some(Tok::Word {
                text,
                quoted: false,
            }) = self.next()?
            else {
                self.pos = at;
                return Ok(options);
            };
            self.expect(
                &Tok::Eq,
                &format!("'=' after {}", text.to_ascii_uppercase()),
            )?;
            options.push((text.to_ascii_uppercase(), self.value()?));
            if self.peek()? == Some(Tok::Comma) {
                self.next()?;
            }
        }
    }

    fn end(&mut self) -> SfResult<()> {
        if self.done() {
            Ok(())
        } else {
            let rest: String = self.rest().chars().take(40).collect();
            Err(syntax(format!("unexpected '{}'", rest.trim())))
        }
    }
}

/// The options of a file format that is kept as text: a stage's
/// `FILE_FORMAT = ( ... )` property, parentheses included.
///
/// # Errors
/// `001003` when the text is not `( KEY = value ... )`.
pub fn format_options(text: &str) -> SfResult<Options> {
    let mut s = Scanner {
        text,
        pos: 0,
        stored: true,
        binds: 0,
        depth: 0,
    };
    s.expect(&Tok::LParen, "'('")?;
    let options = s.options()?;
    s.expect(&Tok::RParen, "')'")?;
    s.end()?;
    Ok(options)
}

/// The strings of a list that is kept as text: a file format's
/// `NULL_IF = ( ... )` property, parentheses included.
///
/// # Errors
/// `001003` when the text is not a list.
pub fn list_items(text: &str) -> SfResult<Vec<String>> {
    let mut s = Scanner {
        text,
        pos: 0,
        stored: true,
        binds: 0,
        depth: 0,
    };
    match s.value()? {
        OptionValue::List(items) => {
            s.end()?;
            Ok(items)
        }
        _ => Err(syntax("expected a list in parentheses")),
    }
}

/// Whether kept text is a `NULL_IF` list and not one string in parentheses,
/// as `(x)`. A list starts with a string or is `()`. snowmock also keeps a
/// number or `NULL` as an item; Snowflake refuses those, as it does any bare
/// word (recorded 2026-12-30).
#[must_use]
pub fn is_null_if_list(text: &str) -> bool {
    let mut s = Scanner {
        text,
        pos: 0,
        stored: true,
        binds: 0,
        depth: 0,
    };
    if !matches!(s.next(), Ok(Some(Tok::LParen))) {
        return false;
    }
    match s.next() {
        Ok(Some(Tok::Str(_) | Tok::Number(_) | Tok::RParen)) => true,
        Ok(Some(Tok::Word { text, quoted })) => !quoted && text.eq_ignore_ascii_case("NULL"),
        _ => false,
    }
}

/// A stage location that is kept as text: the `LOCATION` of `INFER_SCHEMA`.
///
/// # Errors
/// `001003` when the text is not a location; `SNOWMOCK-0001` when it is not
/// an internal stage's.
pub fn location(text: &str) -> SfResult<StageLocation> {
    let mut s = Scanner {
        text,
        pos: 0,
        stored: false,
        binds: 0,
        depth: 0,
    };
    s.location_text(|_| true)
}

/// An object name that is kept as text: the `FORMAT_NAME` of a file format.
///
/// # Errors
/// `001003` when the text is not a name, `002003` for more than three parts.
pub fn object_name(text: &str) -> SfResult<ObjName> {
    let written = crate::double_dot::written_out(text);
    let mut s = Scanner {
        text: written.as_deref().unwrap_or(text),
        pos: 0,
        stored: true,
        binds: 0,
        depth: 0,
    };
    let name = s.name(3)?;
    s.end()?;
    Ok(name)
}

/// A local path at the cursor: `file://...` up to whitespace, or in quotes. A
/// location in quotes can follow without a space, as the Node.js driver has it.
fn file_url(s: &mut Scanner<'_>, statement: &str) -> SfResult<String> {
    s.skip();
    let url = if s.peek_char() == Some('\'') {
        // Kept as written: a Windows path has backslashes that are not escapes.
        s.bump();
        let rest = s.rest();
        let end = rest
            .find('\'')
            .ok_or_else(|| syntax("unterminated string constant"))?;
        s.pos += end + 1;
        rest[..end].to_string()
    } else {
        let rest = s.rest();
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let end = rest[..end].find("'@").unwrap_or(end);
        s.pos += end;
        rest[..end].to_string()
    };
    if url.starts_with("file://") {
        Ok(url)
    } else {
        Err(syntax(format!(
            "expected a local path as 'file://<path>' in {statement}"
        )))
    }
}

fn put(s: &mut Scanner<'_>) -> SfResult<Compiled> {
    let source = file_url(s, "PUT")?;
    let at = (s.pos, s.binds);
    let location = if let Some(Tok::Placeholder(position)) = s.next()? {
        PutLocation::Bind(position)
    } else {
        (s.pos, s.binds) = at;
        PutLocation::Written(s.location()?)
    };
    let options = s.options()?;
    s.end()?;
    Ok(Compiled::Put(Put {
        source,
        location,
        options,
    }))
}

fn get(s: &mut Scanner<'_>) -> SfResult<Compiled> {
    let location = s.location()?;
    let target = file_url(s, "GET")?;
    let options = s.options()?;
    s.end()?;
    Ok(Compiled::Get(Get {
        location,
        target,
        options,
    }))
}

fn remove(s: &mut Scanner<'_>) -> SfResult<Compiled> {
    let location = s.location()?;
    let options = s.options()?;
    s.end()?;
    Ok(Compiled::Remove(Remove { location, options }))
}

fn list(s: &mut Scanner<'_>) -> SfResult<Compiled> {
    let location = s.location()?;
    let options = s.options()?;
    s.end()?;
    Ok(Compiled::List(List { location, options }))
}

/// The words that some type names go on with after their first.
const TYPE_WORDS: [&str; 7] = [
    "WITH",
    "WITHOUT",
    "LOCAL",
    "TIME",
    "ZONE",
    "PRECISION",
    "VARYING",
];

/// The element name after the `:` of an item: quoted or bare, with its case.
fn element(s: &mut Scanner<'_>) -> Option<String> {
    let name = if s.peek_char() == Some('"') {
        s.quoted_ident().ok()?
    } else {
        s.take_while(|c| c.is_alphanumeric() || c == '_' || c == '$')
            .to_string()
    };
    let path = matches!(s.peek_char(), Some('.' | '[' | ':')) && !s.rest().starts_with("::");
    (!name.is_empty() && !path).then_some(name)
}

/// The type after the `::` of an item, as written: a word, a parenthesised
/// size (`NUMBER(10, 2)`), and the words that some type names go on with.
fn cast_type(s: &mut Scanner<'_>) -> SfResult<String> {
    let start = s.pos;
    if !matches!(s.next()?, Some(Tok::Word { quoted: false, .. })) {
        return Err(syntax("expected a type after '::'"));
    }
    loop {
        let at = s.pos;
        match s.next()? {
            Some(Tok::LParen) => loop {
                match s.next()? {
                    Some(Tok::RParen) => break,
                    Some(Tok::Number(_) | Tok::Comma) => {}
                    _ => return Err(syntax("expected a size in the type of a cast")),
                }
            },
            Some(Tok::Word {
                text,
                quoted: false,
            }) if TYPE_WORDS.contains(&text.to_ascii_uppercase().as_str()) => {}
            _ => {
                s.pos = at;
                return Ok(s.text[start..s.pos].trim().to_string());
            }
        }
    }
}

/// The item at the cursor if it is only a field or an element of one, up to
/// the comma or the `FROM` after it.
fn copy_field(s: &mut Scanner<'_>) -> Option<CopyField> {
    s.skip();
    // `t.$1`: the alias of the location says nothing more.
    let at = s.pos;
    if matches!(s.next(), Ok(Some(Tok::Word { .. }))) && s.peek_char() == Some('.') {
        s.bump();
    } else {
        s.pos = at;
    }
    let field = if let Some(field) = quoted_field(s) {
        field
    } else {
        if s.bump() != Some('$') {
            return None;
        }
        s.take_while(|c| c.is_ascii_digit())
            .parse()
            .ok()
            .filter(|n| *n > 0)?
    };
    let mut item = CopyField {
        field,
        element: None,
        cast: None,
    };
    if s.peek_char() == Some(':') && !s.rest().starts_with("::") {
        s.bump();
        item.element = Some(element(s)?);
    }
    if s.rest().starts_with("::") {
        s.pos += 2;
        item.cast = Some(cast_type(s).ok()?);
    }
    // `[AS] name`: the columns are matched by position, so the name says nothing.
    let named = s.eat_word("AS");
    let at = s.pos;
    match s.next().ok()? {
        Some(Tok::Word { text, quoted }) if quoted || !text.eq_ignore_ascii_case("FROM") => {}
        _ if named => return None,
        _ => s.pos = at,
    }
    let from = |text: &str| text.eq_ignore_ascii_case("FROM");
    match s.peek().ok()? {
        Some(Tok::Comma) => Some(item),
        Some(Tok::Word {
            text,
            quoted: false,
        }) if from(&text) => Some(item),
        _ => None,
    }
}

/// `"$<n>"` at the cursor, which is read past: the same field as `$<n>`, as a
/// staged file has no column of that name (recorded 2026-12-26). Snowpark
/// quotes it. `None`, with the cursor where it was, for anything else.
fn quoted_field(s: &mut Scanner<'_>) -> Option<usize> {
    let digits = s.rest().strip_prefix("\"$")?;
    let digits = &digits[..digits.find('"')?];
    let plain = !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit());
    let field = digits.parse().ok()?;
    // Not one half of a doubled quote.
    let after = s.pos + digits.len() + 3;
    let doubled = s.text[after..].starts_with('"');
    (plain && !doubled && field <= MAX_FIELD).then(|| {
        s.pos = after;
        field
    })
}

/// The fields that `expr` names as columns `"$<n>"`. Only the parsed expression
/// tells them from an element's name (`$1:"$2"`) and from an alias.
fn quoted_fields(expr: &Expr) -> BTreeSet<usize> {
    let mut fields = BTreeSet::new();
    let _ = visit_expressions(expr, |expr| {
        let name = match expr {
            Expr::Identifier(name) => Some(name),
            Expr::CompoundIdentifier(names) => names.last(),
            _ => None,
        };
        let digits = name
            .filter(|name| name.quote_style == Some('"'))
            .and_then(|name| name.value.strip_prefix('$'))
            .filter(|digits| !digits.starts_with('0'));
        let field: Option<usize> = digits.and_then(|digits| digits.parse().ok());
        fields.extend(field.filter(|n| *n <= MAX_FIELD));
        ControlFlow::<()>::Continue(())
    });
    fields
}

/// The highest `n` of a field `$<n>` (recorded 2026-12-25).
pub(crate) const MAX_FIELD: usize = 4096;

/// One item of a transformation, at the cursor, and the comma or `FROM`
/// after it. The second value is whether another item follows.
fn copy_item(s: &mut Scanner<'_>) -> SfResult<(CopyItem, bool)> {
    s.skip();
    let at = (s.pos, s.binds);
    let field = copy_field(s);
    (s.pos, s.binds) = at;
    let (mut text, mut depth) = (String::new(), 0_usize);
    let mut reads = BTreeSet::new();
    // Whether a FROM here is a name in a path (`$1:from`) or belongs to
    // `IS DISTINCT FROM`.
    let mut inside = false;
    loop {
        let before = s.pos;
        s.skip();
        if s.pos > before {
            // White space or a comment.
            text.push(' ');
        }
        let start = s.pos;
        let digits = |rest: &str| rest.starts_with(|c: char| c.is_ascii_digit());
        if s.rest().strip_prefix('$').is_some_and(digits) {
            s.bump();
            let n = s.take_while(|c| c.is_ascii_digit());
            let _ = write!(text, "\"${n}\"");
            match n.parse() {
                Ok(n) if (1..=MAX_FIELD).contains(&n) => reads.insert(n),
                _ => {
                    return Err(SfError::new(
                        "001431",
                        "42601",
                        format!("SQL compilation error:\ncolumn '${n}' does not exist"),
                    ));
                }
            };
            inside = false;
        } else {
            let token = s.next()?;
            let from_inside = std::mem::replace(
                &mut inside,
                match &token {
                    Some(Tok::Period) => true,
                    Some(Tok::Other(':')) => !text.ends_with(':'),
                    Some(Tok::Word {
                        text,
                        quoted: false,
                    }) => text.eq_ignore_ascii_case("DISTINCT"),
                    _ => false,
                },
            );
            let more = match token {
                Some(Tok::Comma) if depth == 0 => Some(true),
                Some(Tok::Word {
                    text,
                    quoted: false,
                }) if depth == 0 && !from_inside && text.eq_ignore_ascii_case("FROM") => {
                    Some(false)
                }
                Some(Tok::LParen | Tok::Other('[' | '{')) => {
                    depth += 1;
                    None
                }
                Some(Tok::RParen | Tok::Other(']' | '}')) if depth > 0 => {
                    depth -= 1;
                    None
                }
                None | Some(Tok::RParen) => {
                    return Err(syntax("expected FROM after the items of the SELECT"));
                }
                Some(_) => None,
            };
            if let Some(more) = more {
                let expr = limits::unnamed_item(&text)?;
                if let Ok(parsed) = limits::parse_expr(&expr) {
                    crate::types::check_numbers(&parsed)?;
                    // `*` would stand for whatever snowmock has read of the files.
                    if crate::star::is_in(&parsed) {
                        return Err(SfError::not_supported(
                            "a * as the argument of a function in a COPY transformation",
                        ));
                    }
                    reads.extend(quoted_fields(&parsed));
                }
                return Ok((CopyItem { expr, reads, field }, more));
            }
            text.push_str(&s.text[start..s.pos]);
        }
    }
}

/// What a `COPY` with a transformation reads: the items, the location and its
/// alias.
type CopySelect = (Vec<CopyItem>, StageLocation, Option<String>);

/// `SELECT <item>, ... FROM <location> [<alias>] )`, after the opening parenthesis.
fn copy_select(s: &mut Scanner<'_>) -> SfResult<CopySelect> {
    if !s.eat_word("SELECT") {
        return Err(syntax("expected SELECT after '(' in COPY INTO ... FROM"));
    }
    if s.eat_word("DISTINCT") {
        return Err(SfError::not_supported("COPY with SELECT DISTINCT"));
    }
    s.eat_word("ALL");
    if s.eat_word("TOP") {
        return Err(SfError::new(
            "002355",
            "0A000",
            "SQL compilation error:\nLIMIT and TOP are not supported for COPY with transform \
             during loading.",
        ));
    }
    let mut items = Vec::new();
    loop {
        let (item, more) = copy_item(s)?;
        items.push(item);
        if !more {
            break;
        }
    }
    let location = s.location()?;
    let named = s.eat_word("AS");
    let alias = match s.next()? {
        Some(Tok::RParen) if !named => None,
        // An alias for the location.
        Some(Tok::Word { text, quoted }) if s.peek()? == Some(Tok::RParen) => {
            s.next()?;
            Some(if quoted {
                text
            } else {
                text.to_ascii_uppercase()
            })
        }
        None => return Err(syntax("expected ')' after the location")),
        // Recorded 2026-12-25.
        _ => {
            return Err(SfError::new(
                "002098",
                "0A000",
                "SQL compilation error: \n COPY statement only supports simple SELECT from stage \
                 statements for import.",
            ));
        }
    };
    Ok((items, location, alias))
}

fn copy_into(s: &mut Scanner<'_>) -> SfResult<Compiled> {
    s.skip();
    if matches!(s.peek_char(), Some('@' | '\'')) {
        return unload::parse(s);
    }
    let table = s.name(3)?;
    let mut columns = Vec::new();
    if s.peek()? == Some(Tok::LParen) {
        s.next()?;
        loop {
            columns.push(s.name(1)?.last().to_string());
            match s.next()? {
                Some(Tok::Comma) => {}
                Some(Tok::RParen) => break,
                _ => return Err(syntax("expected ',' or ')' in the column list")),
            }
        }
    }
    if !s.eat_word("FROM") {
        return Err(syntax("expected FROM after the table of COPY INTO"));
    }
    let (select, location, alias) = if s.peek()? == Some(Tok::LParen) {
        s.next()?;
        let (items, location, alias) = copy_select(s)?;
        (Some(items), location, alias)
    } else {
        (None, s.location()?, None)
    };
    let options = s.options()?;
    s.end()?;
    Ok(Compiled::CopyInto(CopyInto {
        table,
        columns,
        location,
        select,
        alias,
        options,
    }))
}

/// `* FROM TABLE(INFER_SCHEMA(LOCATION => v, FILE_FORMAT => v))`, or
/// `COLUMN_NAME, TYPE FROM` the same, after `SELECT`, or `None` when the statement is anything else.
fn infer_schema(s: &mut Scanner<'_>) -> Option<Compiled> {
    let word = |s: &mut Scanner<'_>, word: &str| s.eat_word(word).then_some(());
    let tok = |s: &mut Scanner<'_>, tok: Tok| (s.next().ok()? == Some(tok)).then_some(());
    let names_and_types = s.eat_word("COLUMN_NAME");
    if names_and_types {
        tok(s, Tok::Comma)?;
        word(s, "TYPE")?;
    } else {
        tok(s, Tok::Other('*'))?;
    }
    word(s, "FROM")?;
    word(s, "TABLE")?;
    tok(s, Tok::LParen)?;
    word(s, "INFER_SCHEMA")?;
    tok(s, Tok::LParen)?;
    let mut given: Vec<(String, OptionValue)> = Vec::new();
    loop {
        let Ok(Some(Tok::Word {
            text,
            quoted: false,
        })) = s.next()
        else {
            return None;
        };
        let name = text.to_ascii_uppercase();
        tok(s, Tok::Eq)?;
        tok(s, Tok::Other('>'))?;
        let at = (s.pos, s.binds);
        let value = if s.next().ok()? == Some(Tok::Other('-')) {
            let Ok(Some(Tok::Number(n))) = s.next() else {
                return None;
            };
            OptionValue::Word(format!("-{n}"))
        } else {
            (s.pos, s.binds) = at;
            s.value().ok()?
        };
        if given.iter().any(|(other, _)| *other == name) {
            return None;
        }
        given.push((name, value));
        match s.next().ok()? {
            Some(Tok::Comma) => {}
            Some(Tok::RParen) => break,
            _ => return None,
        }
    }
    tok(s, Tok::RParen)?;
    let mut take = |name: &str| {
        let at = given.iter().position(|(other, _)| other == name)?;
        Some(given.remove(at).1)
    };
    let location = take("LOCATION")?;
    let format = take("FILE_FORMAT")?;
    let files = take("FILES");
    let ignore_case = take("IGNORE_CASE");
    let max_file_count = take("MAX_FILE_COUNT");
    let max_records_per_file = take("MAX_RECORDS_PER_FILE");
    // The only kind of schema that is inferred here.
    match take("KIND") {
        None => {}
        Some(OptionValue::Text(kind)) if kind.eq_ignore_ascii_case("STANDARD") => {}
        Some(_) => return None,
    }
    if !given.is_empty() {
        return None;
    }
    // Snowpark's order.
    let ordered = !names_and_types && s.eat_word("ORDER");
    if ordered {
        word(s, "BY")?;
        word(s, "ORDER_ID")?;
        tok(s, Tok::Comma)?;
        word(s, "COLUMN_NAME")?;
    }
    s.done().then_some(Compiled::InferSchema(InferSchema {
        location,
        format,
        files,
        ignore_case,
        max_file_count,
        max_records_per_file,
        names_and_types,
        ordered,
    }))
}

/// The first word of a statement in upper case, after any comments.
#[must_use]
pub fn first_word(sql: &str) -> Option<String> {
    match Scanner::new(sql).next() {
        Ok(Some(Tok::Word {
            text,
            quoted: false,
        })) => Some(text.to_ascii_uppercase()),
        _ => None,
    }
}

/// Whether `sql` begins as `UPDATE`, `DELETE`, `MERGE` or `INSERT OVERWRITE`: it
/// rewrites rows, and takes turns with the others that do so to the same table.
/// Or whether it is another `INSERT` with a query, a `CREATE TABLE … AS` or a
/// `COPY INTO <location>`, which take turns with the others that consume the
/// same stream.
#[must_use]
pub fn changes_rows_of_a_table(sql: &str) -> bool {
    let mut scanner = Scanner::new(sql);
    let mut word = || match scanner.next() {
        Ok(Some(Tok::Word {
            text,
            quoted: false,
        })) => Some(text.to_ascii_uppercase()),
        _ => None,
    };
    match word().as_deref() {
        Some("UPDATE" | "DELETE" | "MERGE") => true,
        Some("INSERT") => match word().as_deref() {
            Some("OVERWRITE" | "ALL" | "FIRST") => true,
            Some("INTO") => selects(&mut scanner),
            _ => false,
        },
        // Into a table it begins with a name.
        Some("COPY") => {
            word().as_deref() == Some("INTO")
                && !matches!(scanner.next(), Ok(None | Some(Tok::Word { .. })) | Err(_))
        }
        Some("CREATE") => loop {
            match word().as_deref() {
                Some("TABLE") => return is_from_a_query(&mut scanner),
                Some(
                    "OR" | "REPLACE" | "LOCAL" | "GLOBAL" | "TEMP" | "TEMPORARY" | "VOLATILE"
                    | "TRANSIENT",
                ) => {}
                _ => return false,
            }
        },
        _ => false,
    }
}

/// Whether an `AS` with a query behind it comes. A `WITH` alone is a tag's or a
/// policy's.
fn is_from_a_query(scanner: &mut Scanner<'_>) -> bool {
    let mut after_as = false;
    while let Ok(Some(token)) = scanner.next() {
        after_as = match token {
            Tok::Word {
                text,
                quoted: false,
            } => {
                let is = |word: &str| text.eq_ignore_ascii_case(word);
                if after_as && (is("SELECT") || is("WITH")) {
                    return true;
                }
                is("AS")
            }
            Tok::LParen => after_as,
            _ => false,
        };
    }
    false
}

/// Whether a query comes before a `VALUES`, whose rows can be long.
fn selects(scanner: &mut Scanner<'_>) -> bool {
    while let Ok(Some(token)) = scanner.next() {
        if let Tok::Word {
            text,
            quoted: false,
        } = token
        {
            if text.eq_ignore_ascii_case("SELECT") || text.eq_ignore_ascii_case("WITH") {
                return true;
            }
            if text.eq_ignore_ascii_case("VALUES") {
                return false;
            }
        }
    }
    false
}

/// Compiles a statement about staged files, or returns `None` when `sql` is
/// not one.
pub(crate) fn compile(sql: &str) -> Option<SfResult<Compiled>> {
    let mut s = Scanner::new(sql);
    let verb = match s.next() {
        Ok(Some(Tok::Word {
            text,
            quoted: false,
        })) => text.to_ascii_uppercase(),
        _ => return None,
    };
    match verb.as_str() {
        "PUT" => Some(put(&mut s)),
        "GET" => Some(get(&mut s)),
        "LIST" | "LS" => Some(list(&mut s)),
        "REMOVE" | "RM" => Some(remove(&mut s)),
        "COPY" if s.eat_word("INTO") => Some(copy_into(&mut s)),
        "SELECT" => infer_schema(&mut s).map(Ok),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn name(parts: &[&str]) -> ObjName {
        ObjName(parts.iter().map(ToString::to_string).collect())
    }

    fn named(parts: &[&str], path: &str) -> StageLocation {
        StageLocation {
            stage: StageRef::Named(name(parts)),
            path: path.to_string(),
        }
    }

    fn word(w: &str) -> OptionValue {
        OptionValue::Word(w.to_string())
    }

    fn text(t: &str) -> OptionValue {
        OptionValue::Text(t.to_string())
    }

    fn compiled(sql: &str) -> Compiled {
        compile(sql).unwrap().unwrap()
    }

    fn error(sql: &str) -> SfError {
        compile(sql).unwrap().unwrap_err()
    }

    #[test]
    fn put_keeps_the_source_as_written() {
        assert_eq!(
            compiled("PUT file:///tmp/data/a*.csv @my_stage"),
            Compiled::Put(Put {
                source: "file:///tmp/data/a*.csv".into(),
                location: PutLocation::Written(named(&["MY_STAGE"], "")),
                options: Vec::new(),
            })
        );
        assert_eq!(
            compiled(
                "put 'file://C:\\temp\\my data.csv' '@db.\"s\".stg/in box/' \
                 auto_compress=false OVERWRITE = TRUE parallel=8 source_compression = gzip;"
            ),
            Compiled::Put(Put {
                source: "file://C:\\temp\\my data.csv".into(),
                location: PutLocation::Written(named(&["DB", "s", "STG"], "in box/")),
                options: vec![
                    ("AUTO_COMPRESS".into(), word("false")),
                    ("OVERWRITE".into(), word("TRUE")),
                    ("PARALLEL".into(), word("8")),
                    ("SOURCE_COMPRESSION".into(), word("gzip")),
                ],
            })
        );
        // What the Node.js driver sends for large array binds.
        assert_eq!(
            compiled("PUT file://1'@SYSTEM$BIND/a-b' overwrite=true"),
            Compiled::Put(Put {
                source: "file://1".into(),
                location: PutLocation::Written(named(&["SYSTEM$BIND"], "a-b")),
                options: vec![("OVERWRITE".into(), word("true"))],
            })
        );
        assert_eq!(
            compiled("PUT 'file:///tmp/a.csv' ? parallel=4"),
            Compiled::Put(Put {
                source: "file:///tmp/a.csv".into(),
                location: PutLocation::Bind(1),
                options: vec![("PARALLEL".into(), word("4"))],
            })
        );
        assert_eq!(error("PUT /tmp/a.csv @s").code, "001003");
        assert_eq!(error("PUT file:///tmp/a.csv s").code, "001003");
        assert_eq!(error("PUT file:///tmp/a.csv @s nonsense").code, "001003");
    }

    #[test]
    fn locations_name_the_three_kinds_of_internal_stage() {
        let location = |sql: &str| match compiled(sql) {
            Compiled::List(l) => l.location,
            other => panic!("{other:?}"),
        };
        assert_eq!(location("LIST @s"), named(&["S"], ""));
        assert_eq!(location("ls @s/"), named(&["S"], ""));
        assert_eq!(
            location("LIST @sc.s/a/b.csv.gz"),
            named(&["SC", "S"], "a/b.csv.gz")
        );
        assert_eq!(location("LIST @\"My Stage\"/x"), named(&["My Stage"], "x"));
        assert_eq!(
            location("LIST @~/staged"),
            StageLocation {
                stage: StageRef::User,
                path: "staged".into()
            }
        );
        assert_eq!(
            location("LIST @%t"),
            StageLocation {
                stage: StageRef::Table(name(&["T"])),
                path: String::new()
            }
        );
        assert_eq!(
            location("LIST '@%db.sc.\"t\"/my dir/'"),
            StageLocation {
                stage: StageRef::Table(name(&["DB", "SC", "t"])),
                path: "my dir/".into()
            }
        );
        assert_eq!(error("LIST @a.b.c.d").code, "002003");
        assert_eq!(error("LIST 's3://bucket/x'").code, "SNOWMOCK-0001");
        assert_eq!(error("LIST").code, "001003");
    }

    #[test]
    fn escape_sequences_in_string_constants() {
        let pattern = |constant: &str| match compile(&format!("LIST @s PATTERN = {constant}")) {
            Some(Ok(Compiled::List(list))) => list.options[0].1.clone(),
            other => panic!("{constant}: {other:?}"),
        };
        // Recorded on Snowflake 10.44 on 2026-12-25.
        for (constant, value) in [
            (r"'\x41\u3042\101'", "A\u{3042}A"),
            (r"'\001\0\12'", "\u{1}\0\n"),
            (r"'\8\1010\400'", "8A0 0"),
            (r"'\b\f\a\v'", "\u{8}\u{c}av"),
            (r"'\n\t\r\\\'\q'", "\n\t\r\\'q"),
        ] {
            assert_eq!(pattern(constant), text(value), "{constant}");
        }
        let bad = error(r"LIST @s PATTERN = '\x4'");
        assert_eq!(bad.code, "001830");
        assert!(
            bad.message
                .ends_with(r"Invalid hex escape sequence '\x4'; should be exactly 2 digits."),
            "{}",
            bad.message
        );
        assert_eq!(error(r"LIST @s PATTERN = '\u30'").code, "001831");
    }

    #[test]
    fn get_and_remove() {
        assert_eq!(
            compiled("GET @s/dir/ file:///tmp/out PARALLEL = 2 PATTERN = '.*[.]gz'"),
            Compiled::Get(Get {
                location: named(&["S"], "dir/"),
                target: "file:///tmp/out".into(),
                options: vec![
                    ("PARALLEL".into(), word("2")),
                    ("PATTERN".into(), text(".*[.]gz")),
                ],
            })
        );
        assert_eq!(
            compiled("get '@~/my dir/a.csv' 'file://C:\\temp\\my out';"),
            Compiled::Get(Get {
                location: StageLocation {
                    stage: StageRef::User,
                    path: "my dir/a.csv".into()
                },
                target: "file://C:\\temp\\my out".into(),
                options: Vec::new(),
            })
        );
        assert_eq!(error("GET @s /tmp/out").code, "001003");
        assert_eq!(error("GET file:///tmp/out @s").code, "001003");
        assert_eq!(
            compiled("REMOVE @s/dir PATTERN = '.*[.]gz'"),
            Compiled::Remove(Remove {
                location: named(&["S"], "dir"),
                options: vec![("PATTERN".into(), text(".*[.]gz"))],
            })
        );
        assert_eq!(
            compiled("rm @%t"),
            Compiled::Remove(Remove {
                location: StageLocation {
                    stage: StageRef::Table(name(&["T"])),
                    path: String::new()
                },
                options: Vec::new(),
            })
        );
        assert_eq!(error("REMOVE s").code, "001003");
    }

    #[test]
    fn list_takes_a_pattern() {
        assert_eq!(
            compiled("LIST @s/in PATTERN = '.*[.]csv'"),
            Compiled::List(List {
                location: named(&["S"], "in"),
                options: vec![("PATTERN".into(), text(".*[.]csv"))],
            })
        );
        assert_eq!(
            compiled("LIST @s pattern=$$.*\\.csv$$"),
            Compiled::List(List {
                location: named(&["S"], ""),
                options: vec![("PATTERN".into(), text(".*\\.csv"))],
            })
        );
        // `\\.` is not one of Snowflake's escape sequences: the backslash goes.
        assert_eq!(
            compiled("LIST @s PATTERN = '.*\\.csv'"),
            Compiled::List(List {
                location: named(&["S"], ""),
                options: vec![("PATTERN".into(), text(".*.csv"))],
            })
        );
    }

    #[test]
    fn copy_into_a_table_with_options() {
        assert_eq!(
            compiled("COPY INTO t FROM @s"),
            Compiled::CopyInto(CopyInto {
                table: name(&["T"]),
                columns: Vec::new(),
                location: named(&["S"], ""),
                select: None,
                alias: None,
                options: Vec::new(),
            })
        );
        let sql = "copy into db.sc.\"t\" (id, \"Name\")\n  from @s/dir/\n  \
                   files = ('a.csv', 'b.csv')\n  \
                   file_format = (type = csv field_delimiter = '\\t' skip_header = 1, \
                   null_if = ('NULL', '') field_optionally_enclosed_by = '\"')\n  \
                   on_error = abort_statement force = true -- again\n";
        assert_eq!(
            compiled(sql),
            Compiled::CopyInto(CopyInto {
                table: name(&["DB", "SC", "t"]),
                columns: vec!["ID".into(), "Name".into()],
                location: named(&["S"], "dir/"),
                select: None,
                alias: None,
                options: vec![
                    (
                        "FILES".into(),
                        OptionValue::List(vec!["a.csv".into(), "b.csv".into()])
                    ),
                    (
                        "FILE_FORMAT".into(),
                        OptionValue::Options(vec![
                            ("TYPE".into(), word("csv")),
                            ("FIELD_DELIMITER".into(), text("\t")),
                            ("SKIP_HEADER".into(), word("1")),
                            (
                                "NULL_IF".into(),
                                OptionValue::List(vec!["NULL".into(), String::new()])
                            ),
                            ("FIELD_OPTIONALLY_ENCLOSED_BY".into(), text("\"")),
                        ])
                    ),
                    ("ON_ERROR".into(), word("abort_statement")),
                    ("FORCE".into(), word("true")),
                ],
            })
        );
        assert_eq!(
            compiled("COPY INTO t FROM @s FILE_FORMAT = (FORMAT_NAME = db.sc.\"my fmt\")"),
            Compiled::CopyInto(CopyInto {
                table: name(&["T"]),
                columns: Vec::new(),
                location: named(&["S"], ""),
                select: None,
                alias: None,
                options: vec![(
                    "FILE_FORMAT".into(),
                    OptionValue::Options(vec![("FORMAT_NAME".into(), word("db.sc.\"my fmt\""))])
                )],
            })
        );
    }

    /// Snowpark quotes the fields: `F.col("$1")`.
    #[test]
    fn a_quoted_field_of_a_transformation_is_the_field() {
        let copy = |items: &str| compiled(&format!("copy into t from (select {items} from @s)"));
        for (quoted, plain) in [
            ("\"$1\", \"$2\"", "$1, $2"),
            ("t.\"$1\", \"$2\"::int as n", "t.$1, $2::int as n"),
            ("\"$1\":a, upper(\"$2\")", "$1:a, upper($2)"),
        ] {
            assert_eq!(copy(quoted), copy(plain), "{quoted}");
        }
        // An alias or an element of that name reads no field.
        for item in [
            "$1 as \"$3\"",
            "$1 \"$3\"",
            "upper($1)as \"$3\"",
            "$1:\"$3\"",
            "$1:a.\"$3\"",
            "upper($1:\"$3\") \"$4\"",
        ] {
            let Compiled::CopyInto(copied) = copy(item) else {
                panic!("not a COPY");
            };
            let items = copied.select.unwrap_or_default();
            assert_eq!(items[0].reads, BTreeSet::from([1]), "{item}");
        }
    }

    #[test]
    fn copy_with_a_transformation_and_binds() {
        let item = |expr: &str, field: usize, element: Option<&str>, cast: Option<&str>| CopyItem {
            expr: expr.into(),
            reads: BTreeSet::from([field]),
            field: Some(CopyField {
                field,
                element: element.map(str::to_string),
                cast: cast.map(str::to_string),
            }),
        };
        // What the Python connector's write_pandas sends.
        let sql = "COPY INTO \"PEOPLE\" (\"id\", \"name\") \
                   FROM (SELECT $1:\"id\"::NUMBER(38, 0) AS \"id\", $1:\"name\" AS \"name\" \
                   FROM '@\"DB\".\"PUBLIC\".\"st\"') \
                   FILE_FORMAT = (TYPE=PARQUET COMPRESSION=auto) PURGE=TRUE ON_ERROR=?";
        assert_eq!(
            compiled(sql),
            Compiled::CopyInto(CopyInto {
                table: name(&["PEOPLE"]),
                columns: vec!["id".into(), "name".into()],
                location: named(&["DB", "PUBLIC", "st"], ""),
                select: Some(vec![
                    item(
                        "\"$1\":\"id\"::NUMBER(38, 0)",
                        1,
                        Some("id"),
                        Some("NUMBER(38, 0)")
                    ),
                    item("\"$1\":\"name\"", 1, Some("name"), None),
                ]),
                alias: None,
                options: vec![
                    (
                        "FILE_FORMAT".into(),
                        OptionValue::Options(vec![
                            ("TYPE".into(), word("PARQUET")),
                            ("COMPRESSION".into(), word("auto")),
                        ])
                    ),
                    ("PURGE".into(), word("TRUE")),
                    ("ON_ERROR".into(), OptionValue::Bind(1)),
                ],
            })
        );
        let select = |sql: &str| match compiled(sql) {
            Compiled::CopyInto(copy) => copy.select.unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            select(
                "copy into t from (select t.$2, $1::date d, $3:Key::timestamp_ntz(9) from @s/dir/ t) force = ?"
            ),
            [
                item("t.\"$2\"", 2, None, None),
                item("\"$1\"::DATE", 1, None, Some("date")),
                item(
                    "\"$3\":Key::TIMESTAMP_NTZ(9)",
                    3,
                    Some("Key"),
                    Some("timestamp_ntz(9)")
                ),
            ]
        );
        // Any other expression.
        let exprs: Vec<_> = select(
            "copy into t from (select upper(t.$1:a.b[0]) as x, trim('$1 from,' from $2) || ', ' y, \
             case when $1 -- first,\n > 1 then 'a' else $10 end, metadata$filename, $1:a.b::int, 1 from @s t)",
        )
        .into_iter()
        .map(|item| {
            assert_eq!(item.field, None);
            item.expr
        })
        .collect();
        assert_eq!(
            exprs,
            [
                "upper(t.\"$1\":a.b[0])",
                "TRIM('$1 from,' FROM \"$2\") || ', '",
                "CASE WHEN \"$1\" > 1 THEN 'a' ELSE \"$10\" END",
                "metadata$filename",
                "\"$1\":a.b::INT",
                "1",
            ]
        );
        for sql in [
            "COPY INTO t FROM (SELECT $1 FROM @s",
            "COPY INTO t FROM (SELECT $1, FROM @s)",
            "COPY INTO t FROM (SELECT $1 +)",
        ] {
            assert_eq!(error(sql).code, "001003", "{sql}");
        }
        let e = error("COPY INTO t FROM (SELECT $1 FROM @s WHERE $1 > 0)");
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("002098", "0A000"));
        // A placeholder in a string is no bind.
        match compiled("LIST @s PATTERN = '.?' ") {
            Compiled::List(list) => assert_eq!(list.options[0].1, text(".?")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn infer_schema_in_its_two_forms() {
        assert_eq!(
            compiled("SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => ?, FILE_FORMAT => ?))"),
            Compiled::InferSchema(InferSchema {
                location: OptionValue::Bind(1),
                format: OptionValue::Bind(2),
                files: None,
                ignore_case: None,
                max_file_count: None,
                max_records_per_file: None,
                names_and_types: false,
                ordered: false,
            })
        );
        // What `write_pandas` of the Python connector 4.x sends.
        assert_eq!(
            compiled(
                "SELECT COLUMN_NAME, TYPE FROM table(infer_schema(location=>?, file_format=>?))"
            ),
            Compiled::InferSchema(InferSchema {
                location: OptionValue::Bind(1),
                format: OptionValue::Bind(2),
                files: None,
                ignore_case: None,
                max_file_count: None,
                max_records_per_file: None,
                names_and_types: true,
                ordered: false,
            })
        );
        assert_eq!(
            compiled(
                "select * from table(infer_schema(location => '@s/dir', file_format => 'ff'));"
            ),
            Compiled::InferSchema(InferSchema {
                location: text("@s/dir"),
                format: text("ff"),
                files: None,
                ignore_case: None,
                max_file_count: None,
                max_records_per_file: None,
                names_and_types: false,
                ordered: false,
            })
        );
        // What Snowpark sends.
        assert!(matches!(
            compiled(
                "SELECT  * FROM TABLE (INFER_SCHEMA(LOCATION  => '@s', FILE_FORMAT  => 'ff')) ORDER BY ORDER_ID, COLUMN_NAME"
            ),
            Compiled::InferSchema(_)
        ));
        // Any other statement goes to the query parser.
        for sql in [
            "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s', FILE_FORMAT => 'ff')) ORDER BY ORDER_ID, COLUMN_NAME DESC",
            "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s', FILE_FORMAT => 'ff')) ORDER BY COLUMN_NAME",
            "SELECT * FROM t",
            "SELECT column_name FROM TABLE(INFER_SCHEMA(LOCATION => '@s', FILE_FORMAT => 'ff'))",
            "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s', FILE_FORMAT => 'ff')) WHERE 1 = 1",
            "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s'))",
        ] {
            assert!(compile(sql).is_none(), "{sql}");
        }
        assert_eq!(
            location("@db.sc.s/a b/").unwrap(),
            named(&["DB", "SC", "S"], "a b/")
        );
        assert!(location("s").is_err());
    }

    #[test]
    fn copy_forms_that_are_not_supported_say_so() {
        for sql in [
            "COPY INTO 's3://b/x' FROM t",
            "COPY INTO t FROM (SELECT * FROM @s)",
            "COPY INTO t FROM (SELECT DISTINCT $1 FROM @s)",
            "COPY INTO t FROM 's3://bucket/data/'",
        ] {
            assert_eq!(error(sql).code, "SNOWMOCK-0001", "{sql}");
        }
        assert_eq!(error("COPY INTO t").code, "001003");
        assert_eq!(error("COPY INTO t FROM @s FILES").code, "001003");
        assert_eq!(error("COPY INTO t FROM @s; SELECT 1").code, "001003");
    }

    #[test]
    fn other_statements_are_left_to_the_other_parsers() {
        for sql in [
            "SELECT 1",
            "COPY GRANTS",
            "REMOVE_ME(1)",
            "GET_DDL('table', 't')",
            "",
        ] {
            assert!(compile(sql).is_none(), "{sql}");
        }
    }

    #[test]
    fn stored_format_text_is_read_back() {
        assert_eq!(
            format_options("(TYPE = CSV SKIP_HEADER = 1)").unwrap(),
            vec![
                ("TYPE".into(), word("CSV")),
                ("SKIP_HEADER".into(), word("1"))
            ]
        );
        assert_eq!(list_items("('NULL', '')").unwrap(), ["NULL", ""]);
        assert!(format_options("TYPE = CSV").is_err());
        // Stored text was unescaped once already: a backslash and a quote are data.
        assert_eq!(
            format_options(
                "(NULL_IF = ('\\N', '') ESCAPE_UNENCLOSED_FIELD = '\\' \
                 FIELD_OPTIONALLY_ENCLOSED_BY = ''' SKIP_HEADER = 1)"
            )
            .unwrap(),
            vec![
                (
                    "NULL_IF".into(),
                    OptionValue::List(vec!["\\N".into(), String::new()])
                ),
                ("ESCAPE_UNENCLOSED_FIELD".into(), text("\\")),
                ("FIELD_OPTIONALLY_ENCLOSED_BY".into(), text("'")),
                ("SKIP_HEADER".into(), word("1")),
            ]
        );
        assert_eq!(
            object_name("db.sc.\"my fmt\"").unwrap(),
            name(&["DB", "SC", "my fmt"])
        );
        assert!(object_name("a b").is_err());
    }

    #[test]
    fn options_nest_only_so_deep() {
        let nested = |levels: usize| format!("{}1{}", "(a=".repeat(levels), ")".repeat(levels));
        // The parentheses of the property, and 50 lists inside them.
        assert!(format_options(&nested(51)).is_ok());
        let deep = nested(100_000);
        let unload = format!(
            "(FILE_FORMAT={}TYPE=CSV{})",
            "(FILE_FORMAT=".repeat(100_000),
            ")".repeat(100_000)
        );
        let load = format!("copy into t from @s file_format={deep}");
        let put = format!("put file:///x @s parallel={deep}");
        let unload = format!("copy into @s from t file_format={unload}");
        let too_deep = [
            format_options(&nested(52)).unwrap_err(),
            format_options(&deep).unwrap_err(),
            crate::compile(&load).unwrap_err(),
            crate::compile(&put).unwrap_err(),
            crate::compile(&unload).unwrap_err(),
        ];
        for error in too_deep {
            assert!(error.to_string().contains("50 levels"), "{error}");
        }
    }
}

#[cfg(test)]
mod first_words_tests {
    use super::changes_rows_of_a_table;

    #[test]
    fn statements_that_rewrite_rows_are_known_by_their_first_words() {
        for sql in [
            "update t set a = 1",
            "  -- why\n /* and */ DELETE from t",
            "Merge into t using s on 1 when matched then delete",
            "insert overwrite into t select 1",
            // These can wait for a stream.
            "insert into t (a, \"values\") select 1, 2",
            "insert into t with c as (select 1) select * from c",
            "create or replace local temporary table if not exists t (a int) as (select 1)",
            "create table t copy grants as select 1",
            "create table t (a int) with tag (x = 'y') as with c as (select 1) select * from c",
            "insert all into t values (a) select 1 a",
            "insert first when a > 1 then into t select 1 a",
            "copy into @s/a from (select 1)",
            "copy into 's3://b/a' from t",
        ] {
            assert!(changes_rows_of_a_table(sql), "{sql}");
        }
        // These run on a shared thread, as before.
        for sql in [
            "insert into t values (1)",
            "insert into t (a) values ('select')",
            "create table t (a int default 1)",
            "create table t (a int with tag (x = 'y')) with tag (x = 'as select')",
            "create external table t with location = @s",
            "create dynamic table t as select 1",
            "create view v as select 1",
            "copy into t from @s",
            "copy into \"T\" from @s",
            "copy into",
            "select 'update'",
            "begin update t set a = 1; end",
            "execute immediate 'delete from t'",
            "call p()",
            "\"UPDATE\"",
            "",
            "'",
        ] {
            assert!(!changes_rows_of_a_table(sql), "{sql}");
        }
    }
}
