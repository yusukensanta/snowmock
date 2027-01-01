//! Generic DDL for the object types in `snowmock_catalog::object_types`.
//!
//! sqlparser only knows a few of Snowflake's ~100 object types, but their DDL
//! shares one shape, so this module parses that shape from tokens:
//!
//! ```text
//! CREATE [OR REPLACE] [<modifier> ...] <type> [IF NOT EXISTS] <name> [(<args>)]
//!        [<KEY> = <value> ...] [<anything else: kept as the definition>]
//! ALTER <type> [IF EXISTS] <name> [(<types>)] { RENAME TO <name> | SET <KEY> = <value> ...
//!        | UNSET <KEY> [, ...] | <a task's clauses, `task.rs`>
//!        | <other action: accepted, no effect> }
//! DROP <type> [IF EXISTS] <name> [(<types>)] [CASCADE | RESTRICT]
//! UNDROP <type> <name>
//! COMMENT [IF EXISTS] ON <type> <name> IS '<text>'   (`comment.rs`)
//! { DESCRIBE | DESC } <type> <name> [(<types>)]
//! SHOW [TERSE] <plural> [LIKE '<p>'] [IN { ACCOUNT | DATABASE [<db>] | SCHEMA [<s>] | <s> }]
//!        [STARTS WITH '<s>'] [LIMIT <n>]
//! ```
//!
//! Secret values are masked before storage (see `is_secret`).
//!
//! [`compile`] returns `None` when the statement is not about a generic type
//! (databases, schemas and tables go through sqlparser instead).

use std::collections::BTreeMap;

use crate::literals::Tokenizer;
use snowmock_catalog::object_types::{self, ObjectType, Verb};
use snowmock_catalog::routine::Parameter;
use snowmock_catalog::show::{ShowFilter, checked_limit};
use snowmock_catalog::{CreateMode, parameters, routine, typed};
use snowmock_core::{Ident, SfError, SfResult, SfType};
use sqlparser::tokenizer::{Location, Span, Token};

use crate::block_body::{block_end, body_start};
use crate::names::ObjName;
use crate::stored::{TextAlter, text_alter};
use crate::task::{self, TaskAlter};
use crate::types::sf_type;
use crate::{
    AlteredKey, Compiled, ObjectClone, ParamScope, ShowColumnsIn as ColumnsOf, ShowScope,
    ShownKeys, TableChange,
};
use crate::{alter_text, comment, grant, session, variable};

/// Words that may sit between `CREATE [OR REPLACE]` and the object type.
pub(crate) const MODIFIERS: &[&str] = &[
    "SECURE",
    "TEMPORARY",
    "TEMP",
    "TRANSIENT",
    "VOLATILE",
    "LOCAL",
    "GLOBAL",
    "RECURSIVE",
];

/// Whether a property holds a secret that snowmock must never store
/// (DESCRIBE shows a mask instead). Matching is by whole key or suffix, not
/// substring: `MUST_CHANGE_PASSWORD` is a flag, not a password.
pub(crate) fn is_secret(key: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "SECRET",
        "_TOKEN",
        "PRIVATE_KEY",
        "PASSPHRASE",
        "SECRET_KEY",
        "CREDENTIALS",
    ];
    matches!(key, "PASSWORD" | "TOKEN" | "SECRET_STRING" | "API_KEY")
        || SUFFIXES.iter().any(|s| key.ends_with(s))
}

/// What an `ALTER <type>` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectAlter {
    /// `RENAME TO <name>`
    RenameTo(ObjName),
    /// `SET <KEY> = <value> ...` (`COMMENT` included)
    Set(BTreeMap<String, String>),
    /// `CREATE OR ALTER`, with the options of the statement (`COMMENT`
    /// included): the object gets them if it exists, and is created with them
    /// if not. Sequences only.
    CreateOrAlter(BTreeMap<String, String>),
    /// `SET SECURE` (`true`) or `UNSET SECURE`, of a view, a function or a
    /// procedure.
    Secure(bool),
    /// `UNSET <KEY> [, ...]`
    Unset(Vec<String>),
    /// A change of a task's definition.
    Task(TaskAlter),
    /// A change of the text of a tag or a policy.
    Text(TextAlter),
    /// Any other action (`SUSPEND`, `RESUME`, `ADD ...`): accepted with no
    /// effect at L1. Holds the action text.
    Other(String),
}

/// The parts of a statement after the verb, as a cursor over tokens.
#[derive(Clone)]
pub(crate) struct Cursor<'a> {
    /// Every token, whitespace included (for keeping text as written).
    all: &'a [Token],
    /// Where each token of `all` is in the statement text.
    spans: &'a [Span],
    /// The statement text.
    text: &'a str,
    /// Indexes of the meaningful (non-whitespace) tokens in `all`.
    idx: Vec<usize>,
    pub(crate) pos: usize,
}

/// A token as text. A quoted name reads back as the same name: the tokenizer's
/// own form leaves out the second of two quotes. A string keeps that form, which
/// the readers of stored options know (`stage.rs`, `information_schema.rs`).
fn token_text(token: &Token) -> String {
    match token {
        Token::Word(w) if w.quote_style == Some('"') => {
            format!("\"{}\"", w.value.replace('"', "\"\""))
        }
        other => other.to_string(),
    }
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(all: &'a [Token], spans: &'a [Span], text: &'a str) -> Self {
        let idx = all
            .iter()
            .enumerate()
            .filter(|(_, t)| !matches!(t, Token::Whitespace(_)))
            .map(|(i, _)| i)
            .collect();
        Self {
            all,
            spans,
            text,
            idx,
            pos: 0,
        }
    }

    pub(crate) fn peek_at(&self, ahead: usize) -> Option<&'a Token> {
        self.idx.get(self.pos + ahead).map(|&i| &self.all[i])
    }

    pub(crate) fn peek(&self) -> Option<&'a Token> {
        self.peek_at(0)
    }

    pub(crate) fn next(&mut self) -> Option<&'a Token> {
        let t = self.peek();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    pub(crate) fn done(&self) -> bool {
        self.peek().is_none()
    }

    /// The upper-case keyword at `ahead`, if that token is an unquoted word.
    pub(crate) fn word_at(&self, ahead: usize) -> Option<String> {
        match self.peek_at(ahead) {
            Some(Token::Word(w)) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        }
    }

    /// Where the next token starts (or the text ends), as Snowflake reports
    /// it in errors: 1-based line and 0-based column of the statement text.
    pub(crate) fn location(&self) -> (u64, u64) {
        let at = match self.idx.get(self.pos) {
            Some(&i) => self.spans.get(i).map(|s| s.start),
            None => self.spans.last().map(|s| s.end),
        };
        at.map_or((1, 0), |l| (l.line, l.column.saturating_sub(1)))
    }

    /// The statement text.
    pub(crate) fn text(&self) -> &'a str {
        self.text
    }

    /// `001003` at the next token, or at the end of the statement.
    pub(crate) fn unexpected_or_end(&self) -> SfError {
        if self.done() {
            let tokens = crate::dml_errors::Tokens::of(self.text);
            return tokens.unexpected(&[tokens.end()]);
        }
        self.unexpected()
    }

    /// `001003` at the next token.
    pub(crate) fn unexpected(&self) -> SfError {
        let at = self.idx.get(self.pos).and_then(|&i| self.spans.get(i));
        let tokens = crate::dml_errors::Tokens::of(self.text);
        at.map_or_else(
            || syntax("unexpected end"),
            |span| tokens.unexpected_from(span.start),
        )
    }

    /// `001003` at the next token and at the one behind it.
    pub(crate) fn unexpected_pair(&self) -> SfError {
        let at = self.idx.get(self.pos).and_then(|&i| self.spans.get(i));
        let tokens = crate::dml_errors::Tokens::of(self.text);
        at.map_or_else(
            || syntax("unexpected end"),
            |span| tokens.unexpected_pair_from(span.start),
        )
    }

    /// Goes behind `token`, if it is here.
    fn eat_token(&mut self, token: &Token) -> bool {
        let found = self
            .idx
            .get(self.pos)
            .is_some_and(|at| self.all[*at] == *token);
        self.pos += usize::from(found);
        found
    }

    /// Consumes `words` if they come next.
    pub(crate) fn eat(&mut self, words: &[&str]) -> bool {
        let matches = words
            .iter()
            .enumerate()
            .all(|(i, w)| self.word_at(i).as_deref() == Some(*w));
        if matches {
            self.pos += words.len();
        }
        matches
    }

    /// Upper-case words from here on (stopping at the first non-word), for type lookup.
    pub(crate) fn upcoming_words(&self) -> Vec<String> {
        (0..).map_while(|i| self.word_at(i)).take(6).collect()
    }

    /// The text from the current token to the end, written out from the tokens.
    pub(crate) fn rest_text(&self) -> String {
        self.idx.get(self.pos).map_or_else(String::new, |&start| {
            self.all[start..]
                .iter()
                .map(token_text)
                .collect::<String>()
                .trim()
                .to_string()
        })
    }

    /// The text of the tokens from `from` up to `to`, as written.
    pub(crate) fn text_between(&self, from: usize, to: usize) -> String {
        let Some(tokens) = self.idx.get(from..to) else {
            return String::new();
        };
        match tokens {
            [] => String::new(),
            [first, .., last] => self.all[*first..=*last].iter().map(token_text).collect(),
            [only] => token_text(&self.all[*only]),
        }
    }

    /// The text of the tokens from `from` up to `to`, exactly as written.
    pub(crate) fn written_between(&self, from: usize, to: usize) -> String {
        let span = |at: usize| self.idx.get(at).and_then(|&i| self.spans.get(i));
        let (Some(first), Some(last)) = (span(from), to.checked_sub(1).and_then(span)) else {
            return String::new();
        };
        let from = offset(self.text, first.start);
        let to = offset(self.text, last.end);
        self.text.get(from..to).unwrap_or_default().to_string()
    }

    /// The text from the current token to the last one, exactly as written:
    /// cut from the statement, never written out again from the tokens, which
    /// have lost the quoting and the escapes of every string literal.
    pub(crate) fn written_text(&self) -> String {
        let (Some(first), Some(last)) = (
            self.idx.get(self.pos).and_then(|&i| self.spans.get(i)),
            self.idx.last().and_then(|&i| self.spans.get(i)),
        ) else {
            return String::new();
        };
        let from = offset(self.text, first.start);
        let to = offset(self.text, last.end);
        self.text.get(from..to).unwrap_or_default().to_string()
    }

    /// The text of a balanced `( ... )` group starting here, consumed.
    pub(crate) fn group_text(&mut self) -> SfResult<String> {
        if self.peek() != Some(&Token::LParen) {
            return Err(self.unexpected());
        }
        let start = self.idx[self.pos];
        let mut depth = 0usize;
        while let Some(t) = self.next() {
            match t {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        let end = self.idx[self.pos - 1];
                        return Ok(self.all[start..=end].iter().map(token_text).collect());
                    }
                }
                _ => {}
            }
        }
        Err(syntax("unbalanced parentheses"))
    }
}

/// The byte offset in `text` of a tokenizer location (a 1-based line and a
/// 1-based column counted in characters); the length of `text` for a
/// location past its end.
pub(crate) fn offset(text: &str, at: Location) -> usize {
    let (mut line, mut column) = (1u64, 1u64);
    for (i, c) in text.char_indices() {
        if (line, column) >= (at.line, at.column) {
            return i;
        }
        (line, column) = if c == '\n' {
            (line + 1, 1)
        } else {
            (line, column + 1)
        };
    }
    text.len()
}

pub(crate) fn syntax(detail: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error: {detail}"),
    )
}

fn canon_word(t: &Token) -> Option<String> {
    match t {
        Token::Word(w) => Some(match w.quote_style {
            Some('"') => w.value.clone(),
            _ => Ident::normalize(&w.value).as_str().to_string(),
        }),
        _ => None,
    }
}

/// `a[.b[.c]]`, canonical.
pub(crate) fn name(c: &mut Cursor<'_>, max_parts: usize) -> SfResult<ObjName> {
    let mut parts = Vec::new();
    loop {
        let part = c
            .next()
            .and_then(canon_word)
            .ok_or_else(|| syntax("expected an object name"))?;
        parts.push(part);
        if c.peek() == Some(&Token::Period) {
            c.next();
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

/// Canonical argument types, `(NUMBER, VARCHAR)`. In CREATE each argument is
/// `<name> <type> [DEFAULT ...]`; elsewhere it is just `<type>`.
pub(crate) fn signature(c: &mut Cursor<'_>, named: bool) -> SfResult<String> {
    Ok(arguments(c, named)?.types)
}

/// `<name> <type> ...` as the name and the rest. A quoted name can have spaces.
fn named_argument(arg: &str) -> (&str, &str) {
    let mut quoted = false;
    let end = arg
        .find(|c: char| {
            // Two quotes in a quoted name end it and start it again.
            quoted ^= c == '"';
            !quoted && c.is_whitespace()
        })
        .unwrap_or(arg.len());
    (&arg[..end], arg[end..].trim())
}

/// The arguments of a function or procedure in the three ways they are shown.
#[derive(Default)]
pub(crate) struct Arguments {
    /// [`signature`]: `(NUMBER, VARCHAR)`.
    pub(crate) types: String,
    /// With the names in front, `(X NUMBER, Y VARCHAR)`, when they have names.
    pub(crate) named: String,
    /// [`routine::TYPES`]: `(NUMBER, DEFAULT VARCHAR)`.
    pub(crate) marked: String,
    /// [`routine::PARAMETERS`].
    pub(crate) parameters: String,
}

/// The arguments here, each with a name when they are `named`.
pub(crate) fn arguments(c: &mut Cursor<'_>, named: bool) -> SfResult<Arguments> {
    if c.peek() != Some(&Token::LParen) {
        return Ok(Arguments::default());
    }
    let start = c.idx[c.pos];
    c.group_text()?;
    let end = c.idx[c.pos - 1];
    let mut types: Vec<String> = Vec::new();
    let mut with_names = Vec::new();
    let mut marked = Vec::new();
    let mut parameters = Vec::new();
    for (arg, default) in split_arguments(&c.all[start + 1..end]) {
        let arg = arg.trim();
        if arg.is_empty() {
            continue;
        }
        let (name, ty_text) = if named {
            named_argument(arg)
        } else {
            ("", arg)
        };
        let ty_text = &with_one_blank(ty_text);
        if named {
            // One that doesn't parse fails where it is read.
            if let Some(expr) = default
                .as_deref()
                .and_then(|text| crate::limits::parse_expr(text.trim()).ok())
            {
                crate::ddl::no_bare_context_function(&expr)?;
            }
            parameters.push(Parameter {
                name: Ident::normalize(name).as_str().to_string(),
                ty: ty_text.clone(),
                default: default.as_deref().map(|text| text.trim().to_string()),
            });
        }
        let default = if default.is_some() { "DEFAULT " } else { "" };
        let ty = sf_type(ty_text);
        if let Err(e) = &ty
            && crate::types::no_number(e)
        {
            return Err(e.clone());
        }
        types.push(ty.map_or_else(
            |_| ty_text.to_ascii_uppercase(),
            |t| {
                t.to_string()
                    .split('(')
                    .next()
                    .unwrap_or_default()
                    .to_string()
            },
        ));
        if let Some(ty) = types.last() {
            marked.push(format!("{default}{ty}"));
            if named {
                with_names.push(format!("{} {ty}", Ident::normalize(name).as_str()));
            }
        }
    }
    let list = |items: &[String]| format!("({})", items.join(", "));
    Ok(Arguments {
        types: list(&types),
        named: list(&with_names),
        marked: list(&marked),
        parameters: routine::parameters_text(&parameters),
    })
}

/// A type that snowmock doesn't model, as Snowflake shows it in a signature,
/// whatever blanks it was written with: `VECTOR(FLOAT, 3)`.
fn with_one_blank(written: &str) -> String {
    let parts = written.split('"').enumerate().map(|(i, part)| {
        // What is in quotes is a name, and stays.
        if i % 2 == 1 {
            return part.to_string();
        }
        let mut out = String::new();
        for c in part.chars() {
            let c = if c.is_whitespace() { ' ' } else { c };
            // No blank beside another, after `(`, or before `(`, `)` and `,`.
            if c == ' ' && out.ends_with([' ', '(']) {
                continue;
            }
            if matches!(c, '(' | ')' | ',') && out.ends_with(' ') {
                out.pop();
            }
            if out.ends_with(',') && c != ' ' {
                out.push(' ');
            }
            out.push(c);
        }
        out
    });
    parts.collect::<Vec<_>>().join("\"")
}

/// A return type as Snowflake shows it: `INT` is `NUMBER(38,0)`, and a string
/// without a length can have 128 MiB (recorded 2026-12-25).
fn returned_type(written: &str) -> String {
    match sf_type(written) {
        Ok(SfType::Varchar { length: 16_777_216 }) if !written.contains('(') => {
            "VARCHAR(134217728)".to_string()
        }
        Ok(ty) => ty.to_string(),
        Err(_) => written.to_ascii_uppercase(),
    }
}

/// Whose rights `AS OWNER`, `AS CALLER` or `AS RESTRICTED CALLER` after an `EXECUTE` says.
fn rights(c: &mut Cursor<'_>) -> Option<&'static str> {
    let all = ["OWNER", "CALLER", "RESTRICTED CALLER"];
    all.into_iter().find(|rights| {
        let words: Vec<&str> = ["AS"].into_iter().chain(rights.split(' ')).collect();
        c.eat(&words)
    })
}

/// The words that go on a type: `DOUBLE PRECISION`, `TIMESTAMP WITH TIME ZONE`.
fn type_words(c: &mut Cursor<'_>, ty: &mut String) {
    let words = [
        "PRECISION",
        "VARYING",
        "WITH",
        "WITHOUT",
        "LOCAL",
        "TIME",
        "ZONE",
    ];
    while let Some(more) = c.word_at(0).filter(|w| words.contains(&w.as_str())) {
        ty.push(' ');
        ty.push_str(&more);
        c.pos += 1;
    }
}

/// What the text of a function or procedure after its arguments says about
/// it, for `INFORMATION_SCHEMA`: the properties that
/// [`snowmock_catalog::routine`] names, and the comment. Nothing is checked:
/// the text is stored as written too.
fn routine_details(mut c: Cursor<'_>) -> RoutineDetails {
    let mut details = BTreeMap::new();
    let mut comment = None;
    let mut unwritten = None;
    let mut repositories = Vec::new();
    let mut refused = None;
    let mut put = |key: &str, value: String| {
        details.insert(key.to_string(), value);
    };
    loop {
        // Between two properties.
        if c.peek() == Some(&Token::Comma) {
            c.next();
        }
        let Some(word) = c.word_at(0) else { break };
        c.pos += 1;
        match word.as_str() {
            "RETURNS" if c.eat(&["NULL"]) => put(routine::NULL_CALL, "FALSE".into()),
            "STRICT" => put(routine::NULL_CALL, "FALSE".into()),
            "RETURNS" if c.eat(&["TABLE"]) => {
                let columns = match arguments(&mut c, true) {
                    Ok(columns) => columns,
                    Err(e) => {
                        refused = Some(e).filter(crate::types::no_number);
                        break;
                    }
                };
                put(routine::RETURNS, format!("TABLE {}", columns.named));
                put(routine::COLUMNS, columns.parameters);
            }
            "RETURNS" => {
                let mut ty = c.word_at(0).unwrap_or_default();
                c.pos += 1;
                type_words(&mut c, &mut ty);
                if c.peek() == Some(&Token::LParen) {
                    ty += &c.group_text().unwrap_or_default();
                    // `TIMESTAMP(3) WITH TIME ZONE`.
                    type_words(&mut c, &mut ty);
                }
                refused = sf_type(&ty).err().filter(crate::types::no_number);
                put(routine::RETURNS, returned_type(&ty));
            }
            "LANGUAGE" => {
                put(routine::LANGUAGE, c.word_at(0).unwrap_or_default());
                c.pos += 1;
            }
            "VOLATILE" | "IMMUTABLE" => put(routine::VOLATILITY, word),
            "MEMOIZABLE" => put(routine::MEMOIZABLE, "TRUE".into()),
            "AS" => {
                let body = match (c.peek(), c.peek_at(1)) {
                    (Some(Token::SingleQuotedString(_) | Token::DollarQuotedString(_)), None) => {
                        value(&mut c).unwrap_or_default()
                    }
                    _ => c.rest_text(),
                };
                put(routine::BODY, body);
                break;
            }
            _ if c.peek() == Some(&Token::Eq) => {
                c.pos += 1;
                let Ok(value) = value(&mut c) else { break };
                match word.as_str() {
                    "COMMENT" => comment = Some(value),
                    "HANDLER" => put(routine::HANDLER, value),
                    "RUNTIME_VERSION" => put(routine::RUNTIME_VERSION, value),
                    "PACKAGES" => put(routine::PACKAGES, value),
                    "ARTIFACT_REPOSITORY" => repositories.push(value),
                    _ => {
                        unwritten.get_or_insert(word);
                    }
                }
            }
            // Those that change nothing that is written.
            "NOT" | "NULL" | "CALLED" | "ON" | "INPUT" | "COPY" | "GRANTS" => {}
            // `EXECUTE AS CALLER`, ...
            "EXECUTE" => {
                if let Some(rights) = rights(&mut c) {
                    put(routine::EXECUTE_AS, rights.into());
                }
            }
            _ => {
                unwritten.get_or_insert(word);
            }
        }
    }
    // Snowflake's own is written with `PACKAGES`, and no other can be.
    let written = |name: &String| {
        details.contains_key(routine::PACKAGES)
            && name.eq_ignore_ascii_case("SNOWFLAKE.SNOWPARK.PYPI_SHARED_REPOSITORY")
    };
    if !repositories.iter().all(written) {
        unwritten.get_or_insert("ARTIFACT_REPOSITORY".to_string());
    }
    RoutineDetails {
        details,
        comment,
        unwritten,
        refused,
    }
}

/// What [`routine_details`] finds.
struct RoutineDetails {
    details: BTreeMap<String, String>,
    comment: Option<String>,
    /// The first clause that none of the facts is kept of.
    unwritten: Option<String>,
    /// Why a type after `RETURNS` is no type.
    refused: Option<SfError>,
}

/// The facts to store of a routine, with whether there is a clause that none is
/// kept of, and its comment.
pub(crate) fn facts(c: Cursor<'_>) -> (BTreeMap<String, String>, Option<String>) {
    let found = routine_details(c);
    let mut details = found.details;
    let unwritten = found.unwritten.unwrap_or_default();
    details.insert(routine::UNWRITTEN.to_string(), unwritten);
    (details, found.comment)
}

/// [`facts`] of a routine that is created: a type after `RETURNS` has to be one.
fn checked_facts(c: Cursor<'_>) -> SfResult<(BTreeMap<String, String>, Option<String>)> {
    match routine_details(c.clone()).refused {
        Some(refused) => Err(refused),
        None => Ok(facts(c)),
    }
}

/// The tokens of `text` with their places in it.
fn spanned(text: &str) -> Option<(Vec<Token>, Vec<Span>)> {
    let tokens = Tokenizer::new(text).tokenize_with_location();
    Some(tokens.ok()?.into_iter().map(|t| (t.token, t.span)).unzip())
}

/// The first clause of a function's or procedure's stored text that snowmock
/// keeps no facts of, for one that [`routine::UNWRITTEN`] doesn't answer for.
/// A text with a string can fail to be read again, which counts as one.
#[must_use]
pub fn unwritten_routine_clause(definition: &str) -> Option<String> {
    let Some((tokens, spans)) = spanned(definition) else {
        return Some("text".to_string());
    };
    routine_details(Cursor::new(&tokens, &spans, definition)).unwritten
}

/// Whether the stored text of a function or procedure says `NOT NULL` of what
/// it returns, which no fact keeps.
#[must_use]
pub fn returns_not_null(definition: &str) -> bool {
    let Some((tokens, spans)) = spanned(definition) else {
        return false;
    };
    let mut c = Cursor::new(&tokens, &spans, definition);
    // The arguments, whose defaults could hold any word.
    if c.peek() == Some(&Token::LParen) && c.group_text().is_err() {
        return false;
    }
    while let Some(token) = c.peek() {
        if c.eat(&["RETURNS", "NULL"]) {
            continue;
        }
        if c.eat(&["RETURNS"]) {
            c.pos += 1;
            type_words(&mut c, &mut String::new());
            if c.peek() == Some(&Token::LParen) && c.group_text().is_err() {
                return false;
            }
            type_words(&mut c, &mut String::new());
            return c.eat(&["NOT", "NULL"]);
        }
        if matches!(token, Token::Word(w) if w.value.eq_ignore_ascii_case("AS")) {
            break;
        }
        c.pos += 1;
    }
    false
}

/// `[<database>.][<schema>.]<name>(<type>, ...)`, as `GET_DDL` takes a function
/// or procedure: the name and its signature. `None` for anything else, also a
/// type with a precision or length, which matches none (recorded 2026-12-27).
#[must_use]
pub fn routine_reference(text: &str) -> Option<(ObjName, String)> {
    let (tokens, spans) = spanned(text)?;
    let mut c = Cursor::new(&tokens, &spans, text);
    let name = name(&mut c, 3).ok()?;
    if c.peek() != Some(&Token::LParen) {
        return None;
    }
    // A `VECTOR`, and a structured type, have their brackets in the signature.
    let mut after = c.clone();
    after.next();
    let mut bracketed = false;
    let mut depth = 0_usize;
    while let Some(token) = after.next() {
        match token {
            Token::LParen if !bracketed => return None,
            Token::LParen => depth += 1,
            Token::RParen if depth == 0 => break,
            Token::RParen => depth -= 1,
            Token::Word(w) if depth == 0 => {
                let word = w.value.to_ascii_uppercase();
                bracketed = matches!(word.as_str(), "VECTOR" | "ARRAY" | "MAP" | "OBJECT");
            }
            _ => {}
        }
    }
    let signature = signature(&mut c, false).ok()?;
    c.done().then_some((name, signature))
}

/// The arguments between the parentheses of a function, without comments and
/// each only up to its `DEFAULT` or `NOT NULL`, and what follows its `DEFAULT`.
fn split_arguments(tokens: &[Token]) -> Vec<(String, Option<String>)> {
    let mut found: Vec<(String, Option<String>)> = vec![(String::new(), None)];
    let mut depth = 0_usize;
    // Behind the type of the last argument.
    let mut done = false;
    for token in tokens {
        match token {
            // A default can be an array or an object.
            Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
            Token::RParen | Token::RBracket | Token::RBrace => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                found.push((String::new(), None));
                done = false;
                continue;
            }
            // The first word is the argument's name.
            Token::Word(word)
                if depth == 0
                    && word.quote_style.is_none()
                    && found
                        .last()
                        .is_some_and(|(text, _)| !text.trim().is_empty()) =>
            {
                let is_default = word.value.eq_ignore_ascii_case("DEFAULT");
                done |= is_default || word.value.eq_ignore_ascii_case("NOT");
                if let (true, Some(last)) = (is_default, found.last_mut())
                    && last.1.is_none()
                {
                    last.1 = Some(String::new());
                    continue;
                }
            }
            _ => {}
        }
        match found.last_mut() {
            // Read again as SQL when the function is called.
            Some((_, Some(default))) => match token {
                Token::Whitespace(_) => default.push(' '),
                token => default.push_str(&crate::variable::token_text(token)),
            },
            Some((text, None)) if !done => match token {
                Token::Whitespace(_) => text.push(' '),
                token => text.push_str(&token_text(token)),
            },
            _ => {}
        }
    }
    found
}

/// A property value: a string literal (unquoted), a number, a `( ... )` group
/// or a run of words.
fn value(c: &mut Cursor<'_>) -> SfResult<String> {
    match c.peek() {
        Some(Token::SingleQuotedString(s)) => {
            let s = s.clone();
            c.next();
            Ok(s)
        }
        Some(Token::DollarQuotedString(s)) => {
            let s = s.value.clone();
            c.next();
            Ok(s)
        }
        Some(Token::LParen) => c.group_text(),
        Some(Token::Number(n, _)) => {
            let n = n.clone();
            c.next();
            Ok(n)
        }
        Some(Token::Minus) => {
            // Not one call for each, as any number can follow.
            let mut signs = String::new();
            while c.peek() == Some(&Token::Minus) {
                c.next();
                signs.push('-');
            }
            value(c).map(|v| signs + &v)
        }
        Some(Token::Word(_)) => {
            // A word, possibly qualified (`db.schema.obj`).
            Ok(name(c, 3)?.to_string())
        }
        _ => Err(syntax("expected a property value")),
    }
}

/// A name with quotes around the parts that need them, so that reading the
/// text again gives the same name.
fn quoted_name(c: &mut Cursor<'_>) -> SfResult<String> {
    let parts = name(c, 3)?.0;
    let parts: Vec<String> = parts.iter().map(|part| quoted_part(part)).collect();
    Ok(parts.join("."))
}

/// A part of a name as it is written: in quotes where it needs them.
pub(crate) fn quoted_part(part: &str) -> String {
    let plain = part.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        && part
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, '_' | '$'));
    if plain {
        part.to_string()
    } else {
        format!("\"{}\"", part.replace('"', "\"\""))
    }
}

/// `KEY = value` pairs while they continue. Keys are upper-cased.
pub(crate) fn properties(c: &mut Cursor<'_>) -> SfResult<BTreeMap<String, String>> {
    let mut props = BTreeMap::new();
    while let (Some(key), Some(Token::Eq)) = (c.word_at(0), c.peek_at(1)) {
        c.pos += 2;
        let v = if key == "FILE_FORMAT" && matches!(c.peek(), Some(Token::Word(_))) {
            quoted_name(c)?
        } else {
            value(c)?
        };
        let masked = is_secret(&key);
        props.insert(key, if masked { "********".to_string() } else { v });
        if c.peek() == Some(&Token::Comma) {
            c.next();
        }
    }
    Ok(props)
}

/// A whole number, with a minus sign or without, as written.
fn integer(c: &mut Cursor<'_>) -> SfResult<String> {
    let negative = c.peek() == Some(&Token::Minus);
    if negative {
        c.next();
    }
    match c.next() {
        Some(Token::Number(n, _)) if n.contains(|c: char| !c.is_ascii_digit()) => {
            Err(syntax(&format!("unexpected '{n}'")))
        }
        Some(Token::Number(n, _)) => Ok(if negative { format!("-{n}") } else { n.clone() }),
        _ => Err(syntax("expected a number")),
    }
}

/// An error of a sequence's option, with Snowflake's code and words (recorded
/// 2026-12-25).
fn sequence_error(code: &str, detail: &str) -> SfError {
    SfError::new(code, "22023", format!("SQL compilation error:\n{detail}"))
}

/// The options of `CREATE SEQUENCE`, or of `ALTER SEQUENCE` when `altering`,
/// to the end of the statement: `[WITH] [START [WITH] [=] n] [INCREMENT [BY]
/// [=] n] [ORDER | NOORDER] [COMMENT = '...']`, in any order. A sequence's
/// start can't be altered, so `START` is no option then (`001420`), nor is any
/// other `KEY = value`. An option given twice is `001424`.
///
/// The properties are `START`, `INCREMENT`, `ORDER` (`TRUE` or `FALSE`) and
/// `COMMENT`. Whether the numbers fit is checked where they are stored.
fn sequence_options(c: &mut Cursor<'_>, altering: bool) -> SfResult<BTreeMap<String, String>> {
    let mut props = BTreeMap::new();
    // Something follows a `WITH` (recorded 2027-01-01).
    if !altering && c.eat(&["WITH"]) && c.done() {
        return Err(syntax("unexpected '<EOF>'"));
    }
    while let Some(word) = c.word_at(0) {
        let (key, value) = match word.as_str() {
            "START" if altering => {
                return Err(sequence_error(
                    "001420",
                    "invalid property 'SEQUENCE_START' for 'SEQUENCE'",
                ));
            }
            "START" | "INCREMENT" => {
                c.pos += 1;
                let _ = c.eat(&[if word == "START" { "WITH" } else { "BY" }]);
                if c.peek() == Some(&Token::Eq) {
                    c.next();
                }
                (word, integer(c)?)
            }
            "ORDER" | "NOORDER" => {
                c.pos += 1;
                let order = if word == "ORDER" { "TRUE" } else { "FALSE" };
                ("ORDER".to_string(), order.to_string())
            }
            "COMMENT" if c.peek_at(1) == Some(&Token::Eq) => {
                c.pos += 2;
                let text = crate::table_words::comment_value(c)?;
                (word, text)
            }
            _ if altering && c.peek_at(1) == Some(&Token::Eq) => {
                return Err(sequence_error(
                    "001420",
                    &format!("invalid property '{word}' for 'SEQUENCE'"),
                ));
            }
            _ => break,
        };
        if props.insert(key.clone(), value).is_some() {
            let prefix = if key == "COMMENT" { "" } else { "SEQUENCE_" };
            return Err(sequence_error(
                "001424",
                &format!("duplicate property '{prefix}{key}';"),
            ));
        }
    }
    end(c)?;
    Ok(props)
}

fn type_after(c: &mut Cursor<'_>, verb: Verb) -> Option<SfResult<&'static ObjectType>> {
    let words = c.upcoming_words();
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let (ty, n) = object_types::by_name(&refs)?;
    c.pos += n;
    Some(if ty.supports(verb) {
        Ok(ty)
    } else {
        Err(syntax(&format!(
            "{} is not a valid statement for {}",
            verb.keyword(),
            ty.name
        )))
    })
}

pub(crate) fn max_parts(ty: &ObjectType) -> usize {
    match ty.scope {
        object_types::Scope::Account => 1,
        object_types::Scope::Database => 2,
        object_types::Scope::Schema => 3,
    }
}

pub(crate) fn end(c: &Cursor<'_>) -> SfResult<()> {
    if c.done() {
        Ok(())
    } else {
        Err(syntax(&format!("unexpected '{}'", c.rest_text())))
    }
}

/// `CREATE OR ALTER SEQUENCE <name> [options]`, after `CREATE OR ALTER
/// SEQUENCE`.
fn create_or_alter_sequence(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    let (ty, _) = object_types::by_name(&["SEQUENCE"])?;
    Some((|| {
        Ok(Compiled::AlterObject {
            ty,
            name: name(c, max_parts(ty))?,
            signature: String::new(),
            if_exists: false,
            action: ObjectAlter::CreateOrAlter(sequence_options(c, false)?),
        })
    })())
}

/// Whether it is one of the policies that `GET_DDL` writes.
pub(crate) fn is_policy(ty: &ObjectType) -> bool {
    typed::POLICIES.contains(&ty.name)
}

/// The comment of a tag behind its allowed values, or of a policy behind its body.
fn comment_behind(ty: &ObjectType, definition: Option<&str>) -> Option<String> {
    let definition = definition?;
    if ty.name == "TAG" {
        let clauses = crate::stored::tag_columns(definition).others;
        let mut comments = clauses.into_iter().filter(|clause| clause.key == "COMMENT");
        comments.next().map(|clause| clause.value)
    } else if is_policy(ty) {
        crate::stored::policy_clauses(definition).ok()?.comment
    } else {
        None
    }
}

/// What `CREATE` takes as `KEY = value` for the types whose properties are all
/// recorded (2026-12-30). A name in quotes is none of them.
const PROPERTIES: &[(&str, &[&str])] = &[
    (
        "TAG",
        &["COMMENT", "MULTI_VALUE", "ON_CONFLICT", "PROPAGATE"],
    ),
    (
        "STREAM",
        &["APPEND_ONLY", "COMMENT", "INSERT_ONLY", "SHOW_INITIAL_ROWS"],
    ),
    ("MASKING POLICY", &["COMMENT", "EXEMPT_OTHER_POLICIES"]),
    ("ROW ACCESS POLICY", &["COMMENT", "EXEMPT_OTHER_POLICIES"]),
];

/// Parameters that `parameters.rs` doesn't have and that Snowflake doesn't call
/// unknown for a tag or a stream (recorded 2026-12-30).
const OTHER_PARAMETERS: &[&str] = &[
    "AUTO_EVENT_LOGGING",
    "CATALOG",
    "DATA_RETENTION_TIME_IN_DAYS",
    "DEFAULT_DDL_COLLATION",
    "EXTERNAL_VOLUME",
    "MAX_DATA_EXTENSION_TIME_IN_DAYS",
    "METRIC_LEVEL",
    "REPLACE_INVALID_CHARACTERS",
    "STORAGE_SERIALIZATION_POLICY",
    "SUSPEND_TASK_AFTER_NUM_FAILURES",
];

/// Whether `ty`, one of [`PROPERTIES`], takes the property `key`; with `altering`, in an
/// `ALTER`, where a policy takes `COMMENT` only.
pub(crate) fn takes_property(ty: &ObjectType, key: &str, altering: bool) -> bool {
    let key = key.to_ascii_uppercase();
    if altering && is_policy(ty) {
        return key == "COMMENT";
    }
    let known = PROPERTIES.iter().find(|(kind, _)| *kind == ty.name);
    // Those of an account are refused in another way, or taken.
    let parameter = !is_policy(ty) && is_parameter(&key);
    known.is_none_or(|(_, known)| known.contains(&key.as_str())) || parameter
}

/// Whether `key` is a parameter, which Snowflake doesn't call an unknown property.
pub(crate) fn is_parameter(key: &str) -> bool {
    parameters::find(key).is_some() || OTHER_PARAMETERS.contains(&key)
}

pub(crate) fn unknown_property(ty: &ObjectType, key: &str) -> SfError {
    SfError::new(
        "001420",
        "22023",
        format!(
            "SQL compilation error:\ninvalid property '{key}' for '{}'",
            ty.name.replace(' ', "_")
        ),
    )
}

/// The parameters of a table that a tag or a stream refuses, and a tag's comment
/// that is a number (recorded 2027-01-01). A stream has a retention of its own.
fn check_parameters(ty: &ObjectType, clauses: &str) -> SfResult<()> {
    let Ok(tokens) = Tokenizer::new(clauses).tokenize() else {
        return Ok(());
    };
    let tokens: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    let tag = ty.name == "TAG";
    let mut depth = 0_usize;
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        let (Token::Word(word), Some(Token::Eq), Some(value)) =
            (token, tokens.get(at + 1), tokens.get(at + 2))
        else {
            continue;
        };
        if depth > 0 {
            continue;
        }
        let key = word.value.to_ascii_uppercase();
        let invalid = || {
            Err(SfError::new(
                "001008",
                "22023",
                format!("SQL compilation error:\ninvalid value [{value}] for parameter '{key}'"),
            ))
        };
        let whole = match value {
            Token::Number(n, _) => n.bytes().all(|b| b.is_ascii_digit()),
            Token::Minus => true,
            _ => false,
        };
        match key.as_str() {
            "COMMENT" if tag && matches!(value, Token::Number(..)) => return invalid(),
            "DATA_RETENTION_TIME_IN_DAYS" if !whole => return invalid(),
            "DATA_RETENTION_TIME_IN_DAYS" | "MAX_DATA_EXTENSION_TIME_IN_DAYS" if !tag => {}
            "DATA_RETENTION_TIME_IN_DAYS"
            | "DEFAULT_DDL_COLLATION"
            | "MAX_DATA_EXTENSION_TIME_IN_DAYS" => {
                return Err(SfError::new(
                    "001009",
                    "22023",
                    format!(
                        "SQL compilation error:\ncannot set parameter '{key}' at '{}'",
                        ty.name
                    ),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Refuses a property that `ty` doesn't have among `clauses`, the text behind the name
/// of a new object. Of several, Snowflake names the first by the alphabet.
fn check_properties(ty: &ObjectType, clauses: &str) -> SfResult<()> {
    if !PROPERTIES.iter().any(|(kind, _)| *kind == ty.name) {
        return Ok(());
    }
    let is_unknown = |key: &str| !takes_property(ty, key, false);
    let (body, found) = crate::clauses::properties_in(clauses, is_policy(ty));
    let Some(last) = found.iter().rposition(|p| is_unknown(p.key)) else {
        return Ok(());
    };
    // A body that is more than the scanner knows.
    let end = found.get(last + 1).map_or(clauses.len(), |next| next.at);
    if is_policy(ty) && crate::stored::is_whole_expression(&clauses[body..end]) {
        return Ok(());
    }
    let first = found
        .iter()
        .filter(|p| is_unknown(p.key))
        .map(|p| p.shown)
        .min_by_key(|key| key.to_ascii_uppercase());
    // A sequence's words are a syntax error (recorded 2027-01-01).
    if let Some(key) = first
        && ["START", "INCREMENT"]
            .iter()
            .any(|w| key.eq_ignore_ascii_case(w))
    {
        return Err(syntax(&format!("unexpected '{key}'")));
    }
    first.map_or(Ok(()), |key| Err(unknown_property(ty, key)))
}

/// Refuses clauses of a `CREATE` that would only be kept as text.
fn check_clauses(c: &Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    // Nothing would be copied by a `CLONE` further on.
    if clone_at(c.clone()).is_some() {
        return Err(SfError::not_supported(format!(
            "CREATE {} with CLONE after other clauses",
            ty.name
        )));
    }
    // The syntax comes before what a property is.
    if ty.name == "TAG" {
        crate::tag_words::check(c.clone(), ty)?;
    }
    if ty.name == "PIPE" {
        crate::pipe_words::check(c.clone(), ty)?;
    }
    if matches!(ty.name, "TASK" | "ALERT") {
        crate::task_words::check(c.clone(), ty)?;
    }
    if matches!(ty.name, "DYNAMIC TABLE" | "MATERIALIZED VIEW") {
        crate::mview_words::check(c.clone(), ty)?;
    }
    if matches!(ty.name, "STAGE" | "FILE FORMAT") {
        crate::stage_words::check(c.clone(), ty.name == "STAGE")?;
    }
    if ty.name == "VIEW" {
        crate::view_words::check(c.clone())?;
    }
    if ty.name == "EVENT TABLE" {
        crate::event_table_words::check(c.clone())?;
    }
    if WITHOUT_WITH.contains(&ty.name) {
        refuse_with(c.clone())?;
    }
    check_properties(ty, &c.written_text())?;
    // Behind an unknown property, which is the first error.
    if matches!(ty.name, "TAG" | "STREAM") {
        check_parameters(ty, &c.written_text())?;
    }
    if is_policy(ty) {
        crate::policy_words::check(c.clone(), ty)?;
        check_behind_body(c)?;
    } else if BODY_POLICIES.contains(&ty.name) {
        crate::policy_words::check(c.clone(), ty)?;
        refuse_words_behind(c, |text| {
            (text.split_once("->"))
                .is_some_and(|(_, body)| crate::stored::is_whole_expression(body))
        })?;
    }
    Ok(())
}

/// The types whose `CREATE` takes no `WITH`, not even in front of tags (recorded
/// 2027-01-01).
const WITHOUT_WITH: [&str; 4] = [
    "AUTHENTICATION POLICY",
    "NETWORK RULE",
    "PASSWORD POLICY",
    "SESSION POLICY",
];

/// `001003` at a `WITH` outside brackets that is no value.
fn refuse_with(mut c: Cursor<'_>) -> SfResult<()> {
    let mut value = false;
    while let Some(token) = c.peek() {
        match token {
            Token::LParen => {
                c.group_text()?;
                value = false;
                continue;
            }
            _ if !value && c.word_at(0).as_deref() == Some("WITH") => return Err(c.unexpected()),
            _ => value = *token == Token::Eq,
        }
        c.pos += 1;
    }
    Ok(())
}

/// Refuses words that mean nothing behind the body of a new policy (recorded
/// 2027-01-01): one is taken for the key of a property, so the end of the statement
/// is what is wrong, and of several the second.
fn check_behind_body(c: &Cursor<'_>) -> SfResult<()> {
    refuse_words_behind(c, |text| {
        crate::stored::policy_clauses(text)
            .is_ok_and(|read| crate::stored::is_whole_expression(&read.body))
    })
}

/// The policies whose body is kept as text and not read here.
const BODY_POLICIES: [&str; 5] = [
    "AGGREGATION POLICY",
    "JOIN POLICY",
    "PRIVACY POLICY",
    "PROJECTION POLICY",
    "STORAGE LIFECYCLE POLICY",
];

/// `001003` where words stand behind a definition that `whole` takes without them.
pub(crate) fn refuse_words_behind(c: &Cursor<'_>, whole: impl Fn(&str) -> bool) -> SfResult<()> {
    let definition = c.written_text();
    let words = alter_text::words_behind(&definition, whole);
    if words == 0 {
        return Ok(());
    }
    let tokens = crate::dml_errors::Tokens::of(c.text);
    let at = match words {
        1 => tokens.end(),
        _ => tokens.back_from_end(words - 1),
    };
    Err(tokens.unexpected(&[at]))
}

/// A task's block has to begin and end, as a procedure's does.
fn check_block(definition: Option<&str>) -> SfResult<()> {
    let Some(Ok(clauses)) = definition.map(crate::stored::task_clauses) else {
        return Ok(());
    };
    if crate::calls::is_script(&clauses.body) {
        crate::script::check_task_body(&clauses.body)?;
    }
    Ok(())
}

/// The text that is kept of what stands behind the properties of a `CREATE`.
fn definition_of(c: &Cursor<'_>, ty: &ObjectType, as_written: bool) -> Option<String> {
    (!c.done()).then(|| match ty.name {
        "TAG" => crate::stored::without_with(c.written_text()),
        _ if ty.name == "VIEW" || as_written => c.written_text(),
        _ => c.rest_text(),
    })
}

fn create(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    if c.eat(&["OR", "ALTER", "SEQUENCE"]) {
        return create_or_alter_sequence(c);
    }
    let or_replace = c.eat(&["OR", "REPLACE"]);
    let mut modifiers = Vec::new();
    while let Some(w) = c.word_at(0).filter(|w| MODIFIERS.contains(&w.as_str())) {
        modifiers.push(w);
        c.pos += 1;
    }
    let words = c.upcoming_words();
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let (ty, n) = object_types::by_name(&refs)?;
    c.pos += n;
    Some((|| {
        let if_not_exists = c.eat(&["IF", "NOT", "EXISTS"]);
        let mode = crate::ddl::mode(or_replace, if_not_exists)?;
        let obj = name(c, max_parts(ty))?;
        if clone_at(c.clone()) == Some(0) {
            return clone(c, ty, obj, mode, modifiers);
        }
        check_clauses(c, ty)?;
        let arguments = declared(c, ty)?;
        let signature = arguments.types;
        let copy_grants = ty.name != "SEQUENCE" && has_copy_grants(c.clone());
        if copy_grants && !or_replace {
            return Err(crate::ddl::no_grants_source(if ty.signature {
                " Please use OR REPLACE"
            } else {
                ""
            }));
        }
        let (mut properties, tag) = properties_and_tag(c, ty)?;
        let behind = crate::stream::comment(ty.name, c.clone(), &properties)?;
        if PROPERTIES_ONLY.contains(&ty.name) {
            let behind = tags_and_properties(c.clone(), ty.name);
            properties.extend(behind.map_err(|error| without_string(ty.name, error))?);
        }
        if !modifiers.is_empty() {
            properties.insert("MODIFIERS".to_string(), modifiers.join(" "));
        }
        let mut comment = properties.remove("COMMENT").or(behind);
        if ty.signature {
            crate::routine_words::check(c.clone(), ty)?;
            let (details, written) = checked_facts(c.clone())?;
            let is_sql = (details.get(routine::LANGUAGE)).is_none_or(|language| language == "SQL");
            // What Snowpark's `udf.register` and `sproc.register` make for the
            // session: it could only be called, which snowmock can't do.
            let temporary = modifiers.iter().any(|m| m == "TEMPORARY" || m == "TEMP");
            if temporary && (details.get(routine::LANGUAGE)).is_some_and(|l| l == "PYTHON") {
                return Err(SfError::not_supported(format!(
                    "a temporary {} in Python",
                    ty.name.to_ascii_lowercase()
                )));
            }
            if ty.name == "PROCEDURE"
                && is_sql
                && let Some(body) = details.get(routine::BODY)
            {
                crate::script::check_body(body)?;
            }
            properties.extend(details);
            properties.insert(routine::ARGUMENTS.to_string(), arguments.named);
            properties.insert(routine::TYPES.to_string(), arguments.marked);
            properties.insert(routine::PARAMETERS.to_string(), arguments.parameters);
            comment = comment.or(written);
        }
        // A view's text is compiled again when it is read, and `GET_DDL` reads
        // those of the others again.
        let as_written = matches!(ty.name, "STREAM" | "TASK" | "PIPE" | "TAG") || is_policy(ty);
        if as_written {
            properties.insert(typed::AS_WRITTEN.to_string(), "TRUE".to_string());
            // `GET_DDL` doesn't write tags, and refuses an object that has this.
            if let Some(tag) = tag {
                properties.insert("TAG".to_string(), tag);
            }
        }
        let definition = definition_of(c, ty, as_written);
        if ty.name == "TASK" {
            task::check_create(c.clone())?;
            check_block(definition.as_deref())?;
        } else if ty.name == "TAG" {
            alter_text::check_multi_value(properties.get("MULTI_VALUE").map(String::as_str))?;
            alter_text::check_clauses_of_tag(definition.as_deref().unwrap_or_default())?;
        }
        let create = Compiled::CreateObject {
            ty,
            name: obj,
            signature,
            mode,
            comment: comment.or_else(|| comment_behind(ty, definition.as_deref())),
            properties,
            definition,
        };
        Ok(if copy_grants {
            Compiled::CopyGrants(Box::new(create))
        } else {
            create
        })
    })())
}

/// The properties of a `CREATE` of `ty`, also those behind `[WITH] TAG (...)`, which
/// were lost (#1538), and the list of its first such clause. Views and routines read
/// their clauses themselves. A task takes its tags before any property only
/// (`001003`, recorded 2026-12-31).
fn properties_and_tag(
    c: &mut Cursor<'_>,
    ty: &ObjectType,
) -> SfResult<(BTreeMap<String, String>, Option<String>)> {
    let mut tag = None;
    if ty.name == "SEQUENCE" {
        let options = c.clone();
        let read = sequence_options(c, false)
            .map_err(|e| crate::diagnosis::sequence(options).unwrap_or(e))?;
        return Ok((read, tag));
    }
    let mut read = properties_of(c, ty.name)?;
    if ty.signature || matches!(ty.name, "VIEW" | "MATERIALIZED VIEW") {
        return Ok((read, tag));
    }
    loop {
        let mut after = c.clone();
        let _ = after.eat(&["WITH"]);
        if after.word_at(0).as_deref() != Some("TAG") || after.peek_at(1) != Some(&Token::LParen) {
            return Ok((read, tag));
        }
        if ty.name == "TASK" && !read.is_empty() {
            return Err(c.unexpected());
        }
        after.pos += 1;
        let list = after.group_text()?;
        tag.get_or_insert(list);
        *c = after;
        let mut more = properties(c)?;
        properties_behind_with(c, ty.name, &mut more)?;
        without_adaptive(ty.name, &mut more);
        read.extend(more);
    }
}

/// Snowflake takes these two of a warehouse, which snowmock's don't have: behind `WITH`
/// or tags they are left out, as everything there was.
fn without_adaptive(ty: &str, read: &mut BTreeMap<String, String>) {
    if ty == "WAREHOUSE" {
        read.retain(|key, value| {
            !(key == "AUTO_SUSPEND" && value == "NULL"
                || key == "WAREHOUSE_TYPE" && value.eq_ignore_ascii_case("ADAPTIVE"))
        });
    }
}

/// The properties of a `CREATE` of `ty`. A warehouse and a resource monitor can have
/// `WITH` before them.
fn properties_of(c: &mut Cursor<'_>, ty: &str) -> SfResult<BTreeMap<String, String>> {
    if ty == "TASK" {
        task::check_schedule_type(c.clone())?;
    }
    let mut after = c.clone();
    // What can't be read as properties is kept as text, as it was before `WITH` was
    // read (`EXTERNAL TABLE` has its own clauses there).
    if !matches!(ty, "WAREHOUSE" | "RESOURCE MONITOR")
        || !after.eat(&["WITH"])
        || properties(&mut after).is_err()
    {
        let mut read = properties(c)?;
        properties_behind_with(c, ty, &mut read)?;
        return Ok(read);
    }
    c.pos += 1;
    let mut read = properties(c)?;
    without_adaptive(ty, &mut read);
    Ok(read)
}

/// Reads the `WITH KEY = value` that can stand anywhere among the properties of these
/// types, and was lost (#1667, recorded 2027-01-01). Of a property written twice, which
/// Snowflake refuses for a pipe, the last stays, as without `WITH`.
fn properties_behind_with(
    c: &mut Cursor<'_>,
    ty: &str,
    read: &mut BTreeMap<String, String>,
) -> SfResult<()> {
    let takes = matches!(ty, "EVENT TABLE" | "MATERIALIZED VIEW" | "PIPE" | "TAG");
    while takes
        && c.word_at(0).as_deref() == Some("WITH")
        && c.word_at(1).is_some()
        && c.peek_at(2) == Some(&Token::Eq)
    {
        c.pos += 1;
        read.extend(properties(c)?);
    }
    Ok(())
}

/// The types whose `CREATE` is properties, tags and a few clauses of fixed words, and
/// no text of their own.
const PROPERTIES_ONLY: [&str; 13] = [
    "AUTHENTICATION POLICY",
    "BACKUP POLICY",
    "CONTACT",
    "DATABASE ROLE",
    "FILE FORMAT",
    "GIT REPOSITORY",
    "IMAGE REPOSITORY",
    "NETWORK RULE",
    "PACKAGES POLICY",
    "PASSWORD POLICY",
    "SECRET",
    "SESSION POLICY",
    "STAGE",
];

/// `error` of a `CREATE` of a secret, without what it names unless that is a plain
/// word: a stray string can be the secret itself, in whatever quotes.
fn without_string(ty: &str, error: SfError) -> SfError {
    let plain = error
        .message
        .split_once("unexpected '")
        .is_none_or(|(_, rest)| {
            let word = rest.strip_suffix("'.").unwrap_or(rest);
            word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
    if ty != "SECRET" || plain {
        return error;
    }
    syntax("unexpected token")
}

/// What can stand behind the properties of a [`PROPERTIES_ONLY`] object: tags,
/// `COPY GRANTS`, the clauses of `ty` that are no `KEY = value`, and more properties,
/// which are returned. `001003` for anything else.
fn tags_and_properties(mut c: Cursor<'_>, ty: &str) -> SfResult<BTreeMap<String, String>> {
    let mut more = BTreeMap::new();
    while !matches!(c.peek(), None | Some(Token::SemiColon)) {
        if c.eat(&["COPY", "GRANTS"])
            || (ty == "PACKAGES POLICY" && c.eat(&["LANGUAGE", "PYTHON"]))
            || (ty == "BACKUP POLICY" && c.eat(&["WITH", "RETENTION", "LOCK"]))
        {
            continue;
        }
        let with = c.eat(&["WITH"]);
        if c.word_at(0).as_deref() == Some("TAG") && c.peek_at(1) == Some(&Token::LParen) {
            c.pos += 1;
            c.group_text()?;
        } else if c.word_at(0).is_some() && c.peek_at(1) == Some(&Token::Eq) {
            more.extend(properties(&mut c)?);
        } else {
            c.pos -= usize::from(with);
            return Err(c.unexpected());
        }
    }
    Ok(more)
}

/// The properties that `UNSET` of an `ALTER` names, apart by commas; none for
/// `UNSET TAG`. `001003` for anything else (recorded 2026-12-31).
fn unset_keys(c: &mut Cursor<'_>) -> SfResult<Vec<String>> {
    let mut keys = Vec::new();
    if c.word_at(0).as_deref() == Some("TAG") {
        alter_text::tags(c.clone(), false)?;
        return Ok(keys);
    }
    loop {
        let Some(first) = c.word_at(0) else {
            return Err(c.unexpected());
        };
        c.pos += 1;
        let second = c.clone();
        let mut last = None;
        // Forms that aren't recorded are left to run.
        let unrecorded = first == "CONTACT" || first == "RELEASE";
        keys.push(first);
        while let Some(word) = c.word_at(0) {
            c.pos += 1;
            last = Some(word.clone());
            keys.push(word);
        }
        // Else only the name of a policy or of a project has several words.
        if last.is_some_and(|word| !unrecorded && word != "POLICY" && word != "PROJECT") {
            return Err(second.unexpected());
        }
        if c.peek() != Some(&Token::Comma) {
            break;
        }
        c.next();
    }
    if matches!(c.peek(), None | Some(Token::SemiColon)) {
        Ok(keys)
    } else {
        Err(c.unexpected())
    }
}

/// `001003` for words behind an action of `ALTER <ty>` that Snowflake's grammar has no
/// place for (#1456, recorded 2026-12-30). Actions and types that aren't listed take any
/// text.
fn no_trailing_words(mut c: Cursor<'_>, ty: &str) -> SfResult<()> {
    if c.word_at(0).as_deref() == Some("SET") && c.word_at(1).as_deref() == Some("TAG") {
        c.pos += 1;
        return alter_text::tags(c, true);
    }
    let has_properties = match ty {
        "WAREHOUSE" | "USER" if c.eat(&["ABORT", "ALL", "QUERIES"]) => &[][..],
        "USER" if c.eat(&["RESET", "PASSWORD"]) => &[],
        "ALERT" if c.eat(&["MODIFY", "CONDITION", "EXISTS"]) => {
            c.group_text()?;
            &[]
        }
        "EXTERNAL TABLE" if c.eat(&["ADD", "FILES"]) || c.eat(&["REMOVE", "FILES"]) => {
            c.group_text()?;
            &[]
        }
        "WAREHOUSE" if c.eat(&["RESUME"]) => {
            c.eat(&["IF", "SUSPENDED"]);
            &[]
        }
        "WAREHOUSE" | "TASK" | "ALERT" if c.eat(&["SUSPEND"]) => &[],
        "TASK" | "ALERT" if c.eat(&["RESUME"]) => &[],
        "COMPUTE POOL" | "SERVICE" if c.eat(&["SUSPEND"]) || c.eat(&["RESUME"]) => &[],
        "EXTERNAL TABLE" if c.eat(&["REFRESH"]) => {
            if matches!(
                c.peek(),
                Some(
                    Token::SingleQuotedString(_)
                        | Token::DollarQuotedString(_)
                        | Token::Placeholder(_)
                )
            ) {
                c.pos += 1;
            }
            &[]
        }
        "DYNAMIC TABLE" | "MATERIALIZED VIEW" if c.eat(&["SUSPEND"]) || c.eat(&["RESUME"]) => {
            c.eat(&["RECLUSTER"]);
            &[]
        }
        "DYNAMIC TABLE" if c.eat(&["REFRESH"]) => {
            c.eat(&["COPY", "SESSION"]);
            &[]
        }
        "PIPE" if c.eat(&["REFRESH"]) => &["PREFIX", "MODIFIED_AFTER"][..],
        "STAGE" if c.eat(&["REFRESH"]) => &["SUBPATH"],
        _ => return Ok(()),
    };
    while c
        .word_at(0)
        .is_some_and(|w| has_properties.contains(&w.as_str()))
        && c.peek_at(1) == Some(&Token::Eq)
    {
        c.pos += 2;
        if matches!(c.peek(), Some(Token::Placeholder(_))) {
            c.pos += 1;
        } else {
            value(&mut c)?;
        }
    }
    if matches!(c.peek(), None | Some(Token::SemiColon)) {
        Ok(())
    } else {
        Err(c.unexpected())
    }
}

/// The arguments that a `CREATE` of `ty` declares.
fn declared(c: &mut Cursor<'_>, ty: &ObjectType) -> SfResult<Arguments> {
    if !ty.signature {
        return Ok(Arguments::default());
    }
    no_collated_argument(c, ty)?;
    arguments(c, true)
}

/// `001003` for a `COLLATE` behind the name or the type of an argument of the
/// list here, which Snowflake doesn't read (#1328, recorded 2026-12-30). Only
/// `CREATE` looks: a routine that was stored with one still runs.
fn no_collated_argument(c: &Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    let routine = matches!(ty.name, "FUNCTION" | "PROCEDURE" | "EXTERNAL FUNCTION");
    let mut at = c.clone();
    if !routine || at.peek() != Some(&Token::LParen) {
        return Ok(());
    }
    // Of the argument being read: how many words and groups it has, and
    // whether its default has begun, where `COLLATE` is a function.
    let (mut depth, mut seen, mut default) = (0_usize, 0_usize, false);
    loop {
        let here = at.clone();
        let Some(token) = at.next() else {
            return Ok(());
        };
        match token {
            // A default can be an array or an object, with its own commas.
            Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
            Token::RParen if depth <= 1 => return Ok(()),
            Token::RParen | Token::RBracket | Token::RBrace => depth = depth.saturating_sub(1),
            Token::Comma if depth == 1 => (seen, default) = (0, false),
            Token::Word(w) if depth == 1 && w.quote_style.is_none() => {
                // The first word is the argument's name, whatever it is.
                if w.value.eq_ignore_ascii_case("DEFAULT") && seen > 0 {
                    default = true;
                } else if w.value.eq_ignore_ascii_case("COLLATE") && seen > 0 && !default {
                    return Err(here.unexpected());
                }
                seen += 1;
            }
            _ if depth == 1 => seen += 1,
            _ => {}
        }
    }
}

/// How many tokens stand before the word `CLONE`, if the statement has it
/// outside brackets and before its `AS`.
fn clone_at(mut c: Cursor<'_>) -> Option<usize> {
    let mut depth = 0_usize;
    let mut before: Option<&Token> = None;
    let mut passed = 0;
    loop {
        let token = c.next()?;
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            // A value, such as `WAREHOUSE = clone`, or a part of a name.
            Token::Word(w)
                if depth == 0
                    && w.quote_style.is_none()
                    && !matches!(before, Some(Token::Eq | Token::Period)) =>
            {
                match w.value.to_ascii_uppercase().as_str() {
                    // An alert has no `AS`: its action follows `THEN`.
                    "AS" | "THEN" => return None,
                    // Unless the word is the name that `before` asks for, or
                    // no source's name follows it.
                    "CLONE"
                        if !before.is_some_and(names_an_object)
                            && matches!(c.peek(), Some(Token::Word(_)))
                            && c.peek_at(1) != Some(&Token::Eq) =>
                    {
                        return Some(passed);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        before = Some(token);
        passed += 1;
    }
}

/// Whether an object's name can follow `token`.
fn names_an_object(token: &Token) -> bool {
    match token {
        Token::AtSign | Token::Comma => true,
        Token::Word(w) => ["TABLE", "VIEW", "STAGE", "AFTER", "ON", "POOL"]
            .iter()
            .any(|word| w.value.eq_ignore_ascii_case(word)),
        _ => false,
    }
}

/// `CREATE <type> <name> CLONE <source> …`, the cursor at `CLONE`.
fn clone(
    c: &mut Cursor<'_>,
    ty: &'static ObjectType,
    obj: ObjName,
    mode: CreateMode,
    modifiers: Vec<String>,
) -> SfResult<Compiled> {
    c.next();
    match ty.name {
        "FILE FORMAT" | "SEQUENCE" | "STAGE" => {}
        // Snowflake doesn't know these forms (recorded 2026-12-26).
        "VIEW" => {
            let found = c.peek().map(token_text).unwrap_or_default();
            return Err(syntax(&format!("unexpected '{found}'")));
        }
        "FUNCTION" | "PROCEDURE" => return Err(syntax("unexpected 'CLONE'")),
        _ => {
            return Err(SfError::not_supported(format!(
                "CREATE {} ... CLONE",
                ty.name
            )));
        }
    }
    let source = name(c, max_parts(ty))?;
    let mut properties = BTreeMap::new();
    if let Some(token) = c.peek() {
        // Only a file format takes options of its own (recorded 2026-12-26).
        if ty.name == "SEQUENCE" {
            return Err(syntax(&format!("unexpected '{}'", token_text(token))));
        }
        if ty.name == "STAGE" {
            return Err(SfError::not_supported(
                "CREATE STAGE ... CLONE with options",
            ));
        }
        properties = self::properties(c)?;
        if !c.done() || properties.contains_key("TYPE") || properties.contains_key("COPY") {
            return Err(SfError::not_supported(
                "CREATE FILE FORMAT ... CLONE with this clause",
            ));
        }
    }
    Ok(Compiled::CloneObject(Box::new(ObjectClone {
        ty,
        name: obj,
        mode,
        source,
        modifiers,
        properties,
    })))
}

/// Whether the words `COPY GRANTS` stand among a definition's clauses: outside
/// brackets and before its `AS`.
fn has_copy_grants(mut c: Cursor<'_>) -> bool {
    let mut depth = 0_usize;
    loop {
        if depth == 0 {
            match c.word_at(0).as_deref() {
                Some("COPY") if c.word_at(1).as_deref() == Some("GRANTS") => return true,
                // An alert has no `AS`: its action follows `THEN`.
                Some("AS" | "THEN") => return false,
                _ => {}
            }
        }
        match c.next() {
            Some(Token::LParen) => depth += 1,
            Some(Token::RParen) => depth = depth.saturating_sub(1),
            Some(_) => {}
            None => return false,
        }
    }
}

/// A name in a view's column list, and its comment.
type ListedColumn = (String, Option<String>);

/// The column names, with their comments, and the query text of a view, from the definition that
/// `CREATE VIEW` kept: `[(<column> [COMMENT '<text>'], ...)] [COMMENT = '<text>']
/// [COPY GRANTS] AS <query>`. `COPY GRANTS` changes nothing where there are
/// no grants.
///
/// # Errors
/// `SNOWMOCK-0001` for any other clause (a policy, a tag), `001003` when
/// there is no query.
pub(crate) fn view_parts(definition: &str) -> SfResult<(Vec<ListedColumn>, String)> {
    let (tokens, spans): (Vec<Token>, Vec<Span>) = Tokenizer::new(definition)
        .tokenize_with_location()
        .map_err(|e| syntax(&e.to_string()))?
        .into_iter()
        .map(|t| (t.token, t.span))
        .unzip();
    let mut c = Cursor::new(&tokens, &spans, definition);
    let mut columns = Vec::new();
    if c.peek() == Some(&Token::LParen) {
        c.next();
        loop {
            let column = c
                .next()
                .and_then(canon_word)
                .ok_or_else(|| syntax("expected a column name"))?;
            let comment = if c.eat(&["COMMENT"]) {
                match c.next() {
                    Some(Token::SingleQuotedString(text)) => Some(text.clone()),
                    Some(Token::DollarQuotedString(text)) => Some(text.value.clone()),
                    _ => return Err(syntax("expected a comment")),
                }
            } else {
                None
            };
            columns.push((column, comment));
            match c.next() {
                Some(Token::Comma) => {}
                Some(Token::RParen) => break,
                _ => return Err(SfError::not_supported("a view column with options")),
            }
        }
    }
    loop {
        if c.eat(&["AS"]) {
            break;
        }
        if c.eat(&["COPY", "GRANTS"]) {
            continue;
        }
        if c.word_at(0).as_deref() == Some("COMMENT") && c.peek_at(1) == Some(&Token::Eq) {
            c.pos += 2;
            value(&mut c)?;
            continue;
        }
        return Err(match c.word_at(0) {
            Some(word) => SfError::not_supported(format!("a view with {word}")),
            None => syntax("a view needs AS and a query"),
        });
    }
    Ok((columns, c.written_text()))
}

/// The first word of each item of the column list that `definition` begins
/// with, canonical; none without such a list.
pub(crate) fn listed_names(definition: &str) -> Vec<String> {
    let Ok(tokens) = Tokenizer::new(definition).tokenize() else {
        return Vec::new();
    };
    let mut tokens = tokens
        .iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)));
    let mut names = Vec::new();
    if tokens.next() != Some(&Token::LParen) {
        return names;
    }
    let (mut depth, mut begins) = (0_usize, true);
    for token in tokens {
        if begins {
            names.extend(canon_word(token));
        }
        begins = false;
        match token {
            Token::LParen => depth += 1,
            Token::RParen if depth == 0 => break,
            Token::RParen => depth -= 1,
            Token::Comma => begins = depth == 0,
            _ => {}
        }
    }
    names
}

/// [`listed_names`] without the items that are constraints or indexes of a
/// table and name no column.
pub(crate) fn listed_columns(definition: &str) -> Vec<String> {
    let Ok(tokens) = Tokenizer::new(definition).tokenize() else {
        return Vec::new();
    };
    let tokens: Vec<&Token> = tokens
        .iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();
    let mut names = Vec::new();
    if tokens.first() != Some(&&Token::LParen) {
        return names;
    }
    let word = |at: usize| match tokens.get(at) {
        Some(Token::Word(w)) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
        _ => String::new(),
    };
    let (mut depth, mut begins) = (0_usize, true);
    for (at, token) in tokens.iter().enumerate().skip(1) {
        let constraint = match word(at).as_str() {
            "PRIMARY" | "FOREIGN" => word(at + 1) == "KEY",
            // Reserved words, which no column is called unquoted.
            "UNIQUE" | "CHECK" | "CONSTRAINT" => true,
            "INDEX" => tokens.get(at + 2) == Some(&&Token::LParen),
            _ => false,
        };
        if begins && !constraint {
            names.extend(canon_word(token));
        }
        begins = false;
        match token {
            Token::LParen => depth += 1,
            Token::RParen if depth == 0 => break,
            Token::RParen => depth -= 1,
            Token::Comma => begins = depth == 0,
            _ => {}
        }
    }
    names
}

/// Whether `ALTER` is followed by `SESSION`, and not by the object type
/// `SESSION POLICY`.
fn is_session(c: &Cursor<'_>) -> bool {
    c.word_at(0).as_deref() == Some("SESSION") && c.word_at(1).as_deref() != Some("POLICY")
}

/// Snowflake takes no `IF EXISTS` where a view is made secure or not
/// (recorded 2026-12-26).
fn no_if_exists(ty: &ObjectType, if_exists: bool) -> SfResult<()> {
    if ty.name == "VIEW" && if_exists {
        return Err(SfError::new(
            "000002",
            "0A000",
            "Unsupported feature 'IF EXISTS in ALTER VIEW SET/UNSET SECURE'.",
        ));
    }
    Ok(())
}

/// The types that `ALTER ... SET SECURE` is for.
const SECURABLE: &[&str] = &[
    "VIEW",
    "MATERIALIZED VIEW",
    "FUNCTION",
    "EXTERNAL FUNCTION",
    "PROCEDURE",
];

/// `ALTER TABLE [IF EXISTS] <t> RENAME CONSTRAINT <old> TO <new>`, after
/// `ALTER`: sqlparser doesn't read it. `None` for any other statement.
fn rename_constraint(c: &Cursor<'_>) -> Option<SfResult<Compiled>> {
    let mut c = c.clone();
    if !c.eat(&["TABLE"]) {
        return None;
    }
    let if_exists = c.eat(&["IF", "EXISTS"]);
    let table = name(&mut c, 3).ok()?;
    if !c.eat(&["RENAME", "CONSTRAINT"]) {
        return None;
    }
    Some((|| {
        let old = name(&mut c, 1)?.last().to_string();
        if !c.eat(&["TO"]) {
            return Err(syntax("expected TO"));
        }
        let new = name(&mut c, 1)?.last().to_string();
        end(&c)?;
        Ok(Compiled::AlterTable {
            name: table,
            if_exists,
            changes: vec![TableChange::RenameConstraint { old, new }],
        })
    })())
}

/// The words that can't be the new name of a column unless quoted: of the words
/// tried on 2026-12-26, those that Snowflake refused.
pub(crate) const RESERVED_WORDS: &[&str] = &[
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "BETWEEN",
    "BY",
    "CHECK",
    "COLUMN",
    "CONNECT",
    "CREATE",
    "CURRENT",
    "DELETE",
    "DISTINCT",
    "DROP",
    "ELSE",
    "EXISTS",
    "FOLLOWING",
    "FOR",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INCREMENT",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "LIKE",
    "MINUS",
    "NOT",
    "NULL",
    "OF",
    "ON",
    "OR",
    "ORDER",
    "QUALIFY",
    "REGEXP",
    "REVOKE",
    "RLIKE",
    "ROW",
    "ROWS",
    "SAMPLE",
    "SELECT",
    "SET",
    "SOME",
    "START",
    "TABLE",
    "TABLESAMPLE",
    "THEN",
    "TO",
    "TRIGGER",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "VALUES",
    "WHENEVER",
    "WHERE",
    "WITH",
];

/// `ALTER TABLE [IF EXISTS] <t> RENAME COLUMN [IF EXISTS] <c> TO <new>`, after
/// `ALTER` (recorded 2026-12-26). `None` for any other statement; `001003` at
/// `RENAME` for every other `RENAME` than these three.
fn rename_column(c: &Cursor<'_>) -> Option<SfResult<Compiled>> {
    let mut c = c.clone();
    if !c.eat(&["TABLE"]) {
        return None;
    }
    let if_exists = c.eat(&["IF", "EXISTS"]);
    let table = name(&mut c, 3).ok()?;
    if c.word_at(0).as_deref() != Some("RENAME")
        || matches!(c.word_at(1).as_deref(), Some("TO" | "CONSTRAINT"))
    {
        return None;
    }
    let wrong = c.unexpected();
    c.next();
    let read = move || {
        if !c.eat(&["COLUMN"]) {
            return None;
        }
        let skip = c.eat(&["IF", "EXISTS"]);
        let column = name(&mut c, 4).ok()?;
        if !c.eat(&["TO"]) {
            return None;
        }
        let reserved = c
            .word_at(0)
            .is_some_and(|w| RESERVED_WORDS.contains(&w.as_str()));
        let new = name(&mut c, 4).ok()?.last().to_string();
        end(&c).ok()?;
        (!reserved).then(|| Compiled::AlterTable {
            name: table,
            if_exists,
            changes: vec![TableChange::RenameColumn {
                column,
                to: new,
                if_exists: skip,
            }],
        })
    };
    Some(read().ok_or(wrong))
}

/// `ALTER TABLE [IF EXISTS] <t> {ALTER | MODIFY} {CONSTRAINT <name> | PRIMARY
/// KEY | UNIQUE (…) | FOREIGN KEY (…)} [NO]RELY`, after `ALTER` (recorded
/// 2026-12-26). `None` for any other statement.
fn alter_constraint(c: &Cursor<'_>) -> Option<SfResult<Compiled>> {
    let mut c = c.clone();
    if !c.eat(&["TABLE"]) {
        return None;
    }
    let if_exists = c.eat(&["IF", "EXISTS"]);
    let table = name(&mut c, 3).ok()?;
    if !c.eat(&["ALTER"]) && !c.eat(&["MODIFY"]) {
        return None;
    }
    let columns = |c: &mut Cursor<'_>| -> SfResult<Vec<String>> {
        let mut found = Vec::new();
        while c.eat_token(if found.is_empty() {
            &Token::LParen
        } else {
            &Token::Comma
        }) {
            found.push(name(c, 1)?.last().to_string());
        }
        if found.is_empty() || !c.eat_token(&Token::RParen) {
            return Err(syntax("expected the columns of the key"));
        }
        Ok(found)
    };
    let key = if c.eat(&["CONSTRAINT"]) {
        name(&mut c, 1).map(|n| AlteredKey::Named(n.last().to_string()))
    } else if c.eat(&["PRIMARY", "KEY"]) {
        Ok(AlteredKey::Primary)
    } else if c.eat(&["UNIQUE"]) {
        columns(&mut c).map(AlteredKey::Unique)
    } else if c.eat(&["FOREIGN", "KEY"]) {
        columns(&mut c).map(AlteredKey::Foreign)
    } else {
        return None;
    };
    Some((|| {
        let key = key?;
        let rely = if c.eat(&["RELY"]) {
            true
        } else if c.eat(&["NORELY"]) {
            false
        } else {
            return Err(SfError::not_supported(
                "ALTER TABLE ... ALTER of a constraint with anything but RELY or NORELY",
            ));
        };
        end(&c)?;
        Ok(Compiled::AlterTable {
            name: table,
            if_exists,
            changes: vec![TableChange::AlterConstraint { key, rely }],
        })
    })())
}

/// The forms of `ALTER TABLE` and `ALTER VIEW` that are read here; `None` for
/// any other statement.
fn alter_relation(c: &Cursor<'_>) -> Option<SfResult<Compiled>> {
    rename_constraint(c)
        .or_else(|| rename_column(c))
        .or_else(|| alter_constraint(c))
        .or_else(|| crate::cluster::alter_table(c).map(Ok))
        .or_else(|| crate::table_words::alter_table(c))
        .or_else(|| {
            comment::alter_table(c)
                .or_else(|| comment::alter_view_columns(c))
                .map(Ok)
        })
}

fn alter(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    if let Some(altered) = alter_relation(c) {
        return Some(altered);
    }
    let ty = match type_after(c, Verb::Alter)? {
        Ok(ty) => ty,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let if_exists = c.eat(&["IF", "EXISTS"]);
        let obj = name(c, max_parts(ty))?;
        let signature = if ty.signature {
            signature(c, false)?
        } else {
            String::new()
        };
        // An `ALTER STREAM` sets or unsets, and there is no other one: no stream is
        // renamed (recorded 2027-01-01, #1654).
        if ty.name == "STREAM" && !matches!(c.word_at(0).as_deref(), Some("SET" | "UNSET")) {
            return Err(no_such_alter(c.text, ty.name));
        }
        // Nor is a pipe or a secret renamed (recorded 2027-01-01, #1660).
        if matches!(ty.name, "PIPE" | "SECRET") && c.word_at(0).as_deref() == Some("RENAME") {
            return Err(c.unexpected());
        }
        let has_text = ty.name == "TAG" || is_policy(ty);
        let text = has_text.then(|| text_alter(c, is_policy(ty))).flatten();
        if has_text {
            alter_text::check(c.clone(), ty, text.as_ref())?;
        }
        // `UNSET TAG` and `UNSET MASKING POLICY` name no property.
        let of_others = has_text && alter_text::names_others(c, ty);
        let of_stream = crate::stream::alter(c.clone(), ty);
        let action = if let Some(change) = of_stream {
            change?
        } else if let Some(change) = text {
            ObjectAlter::Text(change)
        } else if c.eat(&["RENAME", "TO"]) {
            let new = name(c, max_parts(ty))?;
            end(c)?;
            ObjectAlter::RenameTo(new)
        } else if ty.name == "SEQUENCE" && c.word_at(0).as_deref() != Some("UNSET") {
            let _ = c.eat(&["SET"]);
            let props = sequence_options(c, true)?;
            if props.is_empty() {
                return Err(syntax("expected INCREMENT, ORDER, NOORDER or COMMENT"));
            }
            ObjectAlter::Set(props)
        } else if SECURABLE.contains(&ty.name) && c.eat(&["SET", "SECURE"]) {
            end(c)?;
            no_if_exists(ty, if_exists)?;
            ObjectAlter::Secure(true)
        } else if SECURABLE.contains(&ty.name) && c.eat(&["UNSET", "SECURE"]) {
            end(c)?;
            no_if_exists(ty, if_exists)?;
            ObjectAlter::Secure(false)
        } else if c.word_at(0).as_deref() == Some("SET") && matches!(c.peek_at(2), Some(Token::Eq))
        {
            if ty.name == "TASK" {
                task::check_schedule_type(c.clone())?;
            }
            c.pos += 1;
            let props = properties(c)?;
            end(c)?;
            ObjectAlter::Set(props)
        } else if ty.name == "PROCEDURE" && c.eat(&["EXECUTE"]) {
            let rights = rights(c).ok_or_else(|| syntax("expected AS OWNER or AS CALLER"))?;
            end(c)?;
            ObjectAlter::Set(BTreeMap::from([(
                routine::EXECUTE_AS.to_string(),
                rights.to_string(),
            )]))
        } else if !of_others && c.eat(&["UNSET"]) {
            let keys = unset_keys(c)?;
            // No keys are tags, which have no effect here. A sequence takes none
            // (recorded 2026-12-31).
            if ty.name == "SEQUENCE" && keys != ["COMMENT"] {
                return Err(syntax("only COMMENT can be unset for a sequence"));
            }
            ObjectAlter::Unset(keys)
        } else if ty.name == "TASK"
            && let Some(change) = task::alter(c)
        {
            ObjectAlter::Task(change?)
        } else {
            alter_text::check_action(c.clone(), ty, &obj)?;
            no_trailing_words(c.clone(), ty.name)?;
            ObjectAlter::Other(c.rest_text())
        };
        Ok(Compiled::AlterObject {
            ty,
            name: obj,
            signature,
            if_exists,
            action,
        })
    })())
}

/// `001003` with two lines, at the type of an `ALTER` and at what comes behind it.
pub(crate) fn no_such_alter(text: &str, ty: &str) -> SfError {
    let tokens = crate::dml_errors::Tokens::of(text);
    let at = tokens.find(ty).unwrap_or(1);
    tokens.unexpected(&[at, at + 1])
}

fn drop(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    let ty = match type_after(c, Verb::Drop)? {
        Ok(ty) => ty,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let if_exists = c.eat(&["IF", "EXISTS"]);
        let obj = name(c, max_parts(ty))?;
        let signature = if ty.signature {
            signature(c, false)?
        } else {
            String::new()
        };
        let _ = c.eat(&["CASCADE"]) || c.eat(&["RESTRICT"]);
        end(c)?;
        Ok(Compiled::DropObject {
            ty,
            name: obj,
            signature,
            if_exists,
        })
    })())
}

fn undrop(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    if c.eat(&["SCHEMA"]) {
        return Some((|| {
            let name = name(c, 2)?;
            end(c)?;
            Ok(Compiled::UndropSchema(name))
        })());
    }
    // Not a `DATABASE ROLE`.
    if c.word_at(0).as_deref() == Some("DATABASE") && c.word_at(1).as_deref() != Some("ROLE") {
        c.next();
        return Some((|| {
            let name = name(c, 1)?;
            end(c)?;
            Ok(Compiled::UndropDatabase(name))
        })());
    }
    if c.eat(&["TABLE"]) {
        return Some((|| {
            let name = name(c, 3)?;
            end(c)?;
            Ok(Compiled::UndropTable(name))
        })());
    }
    let ty = match type_after(c, Verb::Undrop)? {
        Ok(ty) => ty,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let obj = name(c, max_parts(ty))?;
        let signature = if ty.signature {
            signature(c, false)?
        } else {
            String::new()
        };
        end(c)?;
        Ok(Compiled::UndropObject {
            ty,
            name: obj,
            signature,
        })
    })())
}

fn describe(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    // `DESCRIBE DATABASE ROLE r` is about a database role.
    let role = c.word_at(1).as_deref() == Some("ROLE") && c.word_at(2).is_some();
    let container = if c.eat(&["SCHEMA"]) {
        Some(true)
    } else if !role && c.eat(&["DATABASE"]) {
        Some(false)
    } else {
        None
    };
    if let Some(schema) = container {
        return Some((|| {
            let name = name(c, if schema { 2 } else { 1 })?;
            end(c)?;
            Ok(Compiled::DescribeContainer { schema, name })
        })());
    }
    let ty = match type_after(c, Verb::Describe)? {
        Ok(ty) => ty,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let obj = name(c, max_parts(ty))?;
        let signature = if ty.signature {
            signature(c, false)?
        } else {
            String::new()
        };
        end(c)?;
        Ok(Compiled::DescribeObject {
            ty,
            name: obj,
            signature,
        })
    })())
}

fn string_lit(c: &mut Cursor<'_>) -> SfResult<String> {
    match c.next() {
        Some(Token::SingleQuotedString(s)) => Ok(s.clone()),
        _ => Err(syntax("expected a string literal")),
    }
}

/// `SHOW PARAMETERS [LIKE '<p>'] [{ IN | FOR } { SESSION | ACCOUNT | USER [<u>] | WAREHOUSE <w> }]`
fn show_parameters(c: &mut Cursor<'_>) -> SfResult<Compiled> {
    let mut filter = ShowFilter::default();
    if c.eat(&["LIKE"]) {
        filter.like = Some(string_lit(c)?);
    }
    let scope = if c.eat(&["IN"]) || c.eat(&["FOR"]) {
        match c.word_at(0).as_deref() {
            Some("SESSION") => {
                c.pos += 1;
                ParamScope::Session
            }
            Some("ACCOUNT") => {
                c.pos += 1;
                ParamScope::Account
            }
            Some("USER") => {
                c.pos += 1;
                if c.done() {
                    ParamScope::User(None)
                } else {
                    ParamScope::User(Some(name(c, 1)?))
                }
            }
            Some("WAREHOUSE") => {
                c.pos += 1;
                ParamScope::Warehouse(name(c, 1)?)
            }
            Some(other @ ("DATABASE" | "SCHEMA" | "TABLE" | "TASK" | "PIPE")) => {
                return Err(SfError::not_supported(format!(
                    "SHOW PARAMETERS IN {other}"
                )));
            }
            _ => return Err(syntax("expected SESSION, ACCOUNT, USER or WAREHOUSE")),
        }
    } else {
        ParamScope::Session
    };
    end(c)?;
    Ok(Compiled::ShowParameters { scope, filter })
}

/// `SHOW PARAMETERS` and `SHOW VARIABLES`, which describe the session and not
/// a generic object type.
fn show_session(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    if c.eat(&["PARAMETERS"]) {
        Some(show_parameters(c))
    } else if c.eat(&["VARIABLES"]) {
        Some(show_variables(c))
    } else {
        None
    }
}

/// `SHOW VARIABLES [LIKE '<p>']`. Snowflake's parser has no other clause here
/// (recorded in #114: `IN` is a syntax error).
fn show_variables(c: &mut Cursor<'_>) -> SfResult<Compiled> {
    let mut filter = ShowFilter::default();
    if c.eat(&["LIKE"]) {
        filter.like = Some(string_lit(c)?);
    }
    end(c)?;
    Ok(Compiled::ShowVariables(filter))
}

/// `EVENT ROUTING TABLE` as `Event Routing Table`, as Snowflake names a type
/// in object-not-found errors.
fn title_case(name: &str) -> String {
    name.split(' ')
        .map(|w| {
            let mut ch = w.chars();
            ch.next().map_or_else(String::new, |f| {
                f.to_uppercase()
                    .chain(ch.flat_map(char::to_lowercase))
                    .collect()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What follows `IN`: `ACCOUNT`, `DATABASE [<db>]`, `SCHEMA [<s>]` or `<s>`.
fn show_scope(c: &mut Cursor<'_>) -> SfResult<ShowScope> {
    let named = |c: &Cursor<'_>| {
        matches!(c.peek(), Some(Token::Word(_)))
            && !c.word_at(0).is_some_and(|w| w == "STARTS" || w == "LIMIT")
    };
    Ok(if c.eat(&["ACCOUNT"]) {
        ShowScope::Account
    } else if c.eat(&["DATABASE"]) {
        if named(c) {
            ShowScope::Database(name(c, 1)?)
        } else {
            ShowScope::CurrentDatabase
        }
    } else if c.eat(&["SCHEMA"]) {
        if named(c) {
            ShowScope::Schema(name(c, 2)?)
        } else {
            ShowScope::CurrentSchema
        }
    } else {
        ShowScope::Schema(name(c, 2)?)
    })
}

/// What follows `IN` for objects of type `ty`.
fn scope_of(c: &mut Cursor<'_>, ty: &ObjectType) -> SfResult<ShowScope> {
    if ty.name == "DATABASE ROLE" {
        database_role_scope(c)
    } else {
        show_scope(c)
    }
}

/// What follows `IN` for database roles, which only a database holds: a name
/// alone is one (recorded 2026-12-28, as are the errors).
fn database_role_scope(c: &mut Cursor<'_>) -> SfResult<ShowScope> {
    match c.word_at(0).as_deref() {
        Some("DATABASE") => show_scope(c),
        Some("SCHEMA") => Err(SfError::new(
            "002041",
            "42601",
            "SQL compilation error:\nUnsupported statement type 'Cannot show objects of type \
             DATABASE ROLE in SCHEMA'.",
        )),
        Some("ACCOUNT") => Err(SfError::new(
            "391839",
            "42601",
            "SQL compilation error: Cannot show objects of type DATABASE_ROLE on ACCOUNT.",
        )),
        _ => {
            let name = name(c, 2)?;
            if name.0.len() > 1 {
                return Err(SfError::new(
                    "002043",
                    "02000",
                    "SQL compilation error:\nObject does not exist, or operation cannot be \
                     performed.",
                ));
            }
            Ok(ShowScope::Database(name))
        }
    }
}

/// `[STARTS WITH '<p>'] [LIMIT <n> [FROM '<name>']]`.
fn starts_and_limit(c: &mut Cursor<'_>, filter: &mut ShowFilter) -> SfResult<()> {
    if c.eat(&["STARTS", "WITH"]) {
        filter.starts_with = Some(string_lit(c)?);
    }
    if c.eat(&["LIMIT"]) {
        match c.next() {
            Some(Token::Number(n, _)) => {
                filter.limit = Some(checked_limit(n)?);
            }
            _ => return Err(syntax("expected a number after LIMIT")),
        }
        if c.eat(&["FROM"]) {
            filter.after = Some(string_lit(c)?);
        }
    }
    Ok(())
}

/// `SHOW OBJECTS`, after the keyword: tables and views.
fn show_relations(c: &mut Cursor<'_>) -> SfResult<Compiled> {
    let mut filter = ShowFilter::default();
    let mut scope = ShowScope::Default;
    if c.eat(&["LIKE"]) {
        filter.like = Some(string_lit(c)?);
    }
    if c.eat(&["IN"]) {
        scope = show_scope(c)?;
    }
    starts_and_limit(c, &mut filter)?;
    end(c)?;
    Ok(Compiled::ShowRelations { scope, filter })
}

/// What follows `IN` for columns and keys: a scope, or `[TABLE | VIEW] <name>`.
fn relation_or_scope(c: &mut Cursor<'_>) -> SfResult<ColumnsOf> {
    let scoped = matches!(
        c.word_at(0).as_deref(),
        Some("ACCOUNT" | "DATABASE" | "SCHEMA")
    );
    Ok(if scoped {
        ColumnsOf::Scope(show_scope(c)?)
    } else {
        let word = c.eat(&["TABLE"]) || c.eat(&["VIEW"]);
        if word && (c.done() || c.word_at(0).is_some_and(|w| w == "LIMIT" || w == "STARTS")) {
            // Every table of the account (recorded 2026-12-25).
            return Ok(ColumnsOf::Scope(ShowScope::Account));
        }
        ColumnsOf::Relation(name(c, 3)?)
    })
}

/// `SHOW ... KEYS [IN ...]`, after `KEYS`. There is no `LIKE` (recorded
/// 2026-12-25).
fn show_keys(c: &mut Cursor<'_>, keys: ShownKeys) -> SfResult<Compiled> {
    let within = if c.eat(&["IN"]) {
        relation_or_scope(c)?
    } else {
        ColumnsOf::Scope(ShowScope::Default)
    };
    end(c)?;
    Ok(Compiled::ShowKeys { keys, within })
}

/// `SHOW COLUMNS [LIKE '<p>'] [IN { ACCOUNT | DATABASE [<db>] | SCHEMA [<s>] |
/// [TABLE | VIEW] <name> }]`, after the keyword. A name alone is a table's.
fn show_columns(c: &mut Cursor<'_>) -> SfResult<Compiled> {
    let mut filter = ShowFilter::default();
    let mut within = ColumnsOf::Scope(ShowScope::Default);
    if c.eat(&["LIKE"]) {
        filter.like = Some(string_lit(c)?);
    }
    if c.eat(&["IN"]) {
        within = relation_or_scope(c)?;
    }
    starts_and_limit(c, &mut filter)?;
    end(c)?;
    Ok(Compiled::ShowColumns { within, filter })
}

/// `SHOW AS RESOURCE <objects> …` is the `SHOW` without those two words, which
/// are blanked so that an error still names its place in the text.
fn show_as_resource(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    if c.word_at(1).as_deref() != Some("RESOURCE") {
        return None;
    }
    // Looked at before the text is compiled again: with anything else here it
    // could be this form once more, one compile inside the other without end.
    let served = match c.word_at(2).as_deref() {
        Some(
            "DATABASES" | "SCHEMAS" | "TABLES" | "VIEWS" | "STAGES" | "TASKS" | "WAREHOUSES"
            | "PROCEDURES",
        ) => true,
        // Only the user's own: Snowflake's aren't listed here.
        Some("USER") => c.word_at(3).as_deref() == Some("FUNCTIONS"),
        _ => false,
    };
    if !served {
        return Some(Err(SfError::not_supported(
            "SHOW AS RESOURCE of anything but DATABASES, SCHEMAS, TABLES, VIEWS, STAGES, TASKS, \
             WAREHOUSES, PROCEDURES and USER FUNCTIONS",
        )));
    }
    let mut rest = c.text.to_string();
    for _ in 0..2 {
        let span = c.idx.get(c.pos).map(|&i| c.spans[i])?;
        let (from, to) = (offset(c.text, span.start), offset(c.text, span.end));
        rest.replace_range(from..to, &" ".repeat(to - from));
        c.pos += 1;
    }
    Some(crate::compile(&rest).and_then(|shown| {
        // An object has no place for the time at which its table was dropped.
        if matches!(shown, Compiled::ShowTables { history: true, .. }) {
            return Err(SfError::not_supported("SHOW AS RESOURCE ... HISTORY"));
        }
        Ok(Compiled::ShowAsResource(Box::new(shown)))
    }))
}

fn show(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    let terse = c.eat(&["TERSE"]);
    if c.eat(&["COLUMNS"]) {
        // TERSE changes nothing here (recorded 2026-12-25).
        return Some(show_columns(c));
    }
    for (word, keys) in [
        ("PRIMARY", ShownKeys::Primary),
        ("UNIQUE", ShownKeys::Unique),
        ("IMPORTED", ShownKeys::Imported),
        ("EXPORTED", ShownKeys::Exported),
    ] {
        if c.eat(&[word, "KEYS"]) {
            return Some(show_keys(c, keys));
        }
    }
    if c.eat(&["OBJECTS"]) {
        return Some(show_relations(c).map(|shown| if terse { shown.terse() } else { shown }));
    }
    if let Some(session) = show_session(c) {
        return Some(session);
    }
    // `SHOW USER FUNCTIONS` leaves out Snowflake's own, which aren't listed here.
    if ["FUNCTIONS", "PROCEDURES"].contains(&c.word_at(1).as_deref().unwrap_or_default()) {
        let _ = c.eat(&["USER"]);
    }
    let words = c.upcoming_words();
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let (ty, n) = object_types::by_plural(&refs)?;
    c.pos += n;
    Some((|| {
        let mut filter = ShowFilter::default();
        let mut scope = ShowScope::Default;
        if c.eat(&["LIKE"]) {
            filter.like = Some(string_lit(c)?);
        }
        if !ty.show_in && c.word_at(0).as_deref() == Some("IN") {
            // Recorded (#115): Snowflake's parser has no IN clause for this
            // type. It names IN but points at the token after it.
            c.pos += 1;
            let (line, position) = c.location();
            if c.done() {
                return Err(SfError::new(
                    "001003",
                    "42000",
                    format!(
                        "SQL compilation error:\nsyntax error line {line} at position {position} unexpected '<EOF>'."
                    ),
                ));
            }
            return Err(SfError::new(
                "000904",
                "42000",
                format!(
                    "SQL compilation error: error line {line} at position {position}\ninvalid identifier 'TOK_IN'"
                ),
            ));
        }
        if c.eat(&["IN"]) {
            scope = scope_of(c, ty)?;
        }
        if !ty.show_filters {
            if c.eat(&["STARTS", "WITH"]) {
                // Recorded (#132): like IN, it points at the token after.
                let (line, position) = c.location();
                if c.done() {
                    return Err(SfError::new(
                        "001003",
                        "42000",
                        format!(
                            "SQL compilation error:\nsyntax error line {line} at position {position} unexpected '<EOF>'."
                        ),
                    ));
                }
                return Err(SfError::new(
                    "000904",
                    "42000",
                    format!(
                        "SQL compilation error: error line {line} at position {position}\ninvalid identifier 'TOK_STARTS_WITH'"
                    ),
                ));
            }
            if c.word_at(0).as_deref() == Some("LIMIT") {
                // Recorded (#132): LIMIT is read as an object name.
                return Err(snowmock_catalog::does_not_exist(
                    &title_case(ty.name),
                    "LIMIT",
                ));
            }
        }
        starts_and_limit(c, &mut filter)?;
        end(c)?;
        if ["FUNCTION", "PROCEDURE"].contains(&ty.name) {
            // Read and ignored (recorded 2026-12-26).
            filter.starts_with = None;
            filter.limit = None;
            filter.after = None;
        }
        let shown = Compiled::ShowObjects { ty, scope, filter };
        // The types without a TERSE form of their own here are shown in full.
        Ok(if terse && matches!(ty.name, "VIEW" | "STREAM") {
            shown.terse()
        } else {
            shown
        })
    })())
}

/// Where a `CREATE VIEW` statement has the view's name, and its `COMMENT`
/// clause with one blank behind it, in bytes.
type ViewSpans = (Option<Bytes>, Option<(Bytes, String)>);

/// Where something starts and ends.
type Bytes = (usize, usize);

fn view_spans(sql: &str) -> ViewSpans {
    let Ok(tokens) = Tokenizer::new(sql).tokenize_with_location() else {
        return (None, None);
    };
    let mut rest = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .peekable();
    let is = |token: &Token, word: &str| matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word));
    if !rest.by_ref().any(|t| is(&t.token, "VIEW")) {
        return (None, None);
    }
    // All three words, as a view can be called `if`.
    let mut ahead = rest.clone();
    if ["IF", "NOT", "EXISTS"]
        .iter()
        .all(|word| ahead.next().is_some_and(|t| is(&t.token, word)))
    {
        rest = ahead;
    }
    let mut name = None;
    while let Some(part) = rest.next_if(|t| matches!(t.token, Token::Word(_))) {
        let start = name.map_or_else(|| offset(sql, part.span.start), |(start, _)| start);
        name = Some((start, offset(sql, part.span.end)));
        if rest.next_if(|t| t.token == Token::Period).is_none() {
            break;
        }
    }
    let (mut depth, mut comment) = (0usize, None);
    while let Some(token) = rest.next() {
        match &token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            word if depth == 0 && is(word, "AS") => break,
            word if depth == 0 && is(word, "COMMENT") => {
                if rest.next_if(|t| t.token == Token::Eq).is_some()
                    && let Some(value) = rest.next()
                {
                    let mut end = offset(sql, value.span.end);
                    if sql[end..].starts_with(' ') {
                        end += 1;
                    }
                    // Of another value there is no comment to write back.
                    let text = match &value.token {
                        Token::SingleQuotedString(text) => text.clone(),
                        Token::DollarQuotedString(text) => text.value.clone(),
                        _ => continue,
                    };
                    comment = Some(((offset(sql, token.span.start), end), text));
                }
            }
            _ => {}
        }
    }
    (name, comment)
}

/// Compiles generic-object DDL, or returns `None` when `sql` is not about a
/// generic object type.
/// `compiled` with the statement's text, when it creates a view.
fn with_text(mut compiled: Compiled, sql: &str) -> Compiled {
    let create = match &mut compiled {
        Compiled::CopyGrants(inner) => inner.as_mut(),
        other => other,
    };
    if let Compiled::CreateObject {
        ty,
        properties,
        comment,
        ..
    } = create
        && ty.name == "VIEW"
    {
        let text = sql.trim();
        let (name, clause) = view_spans(text);
        // Also a clause behind the list of columns gives the view its comment.
        if comment.is_none() {
            *comment = clause.as_ref().map(|(_, value)| value.clone());
        }
        let clause = clause.map(|(span, _)| span);
        for (key, span) in [(typed::TEXT_NAME, name), (typed::TEXT_COMMENT, clause)] {
            if let Some((start, end)) = span {
                properties.insert(key.to_string(), format!("{start}:{end}"));
            }
        }
        properties.insert(typed::TEXT.to_string(), text.to_string());
    }
    compiled
}

/// Whether the `;` in `tokens` are those of a body which is a block without quotes,
/// in a `CREATE` of a function, procedure or task or in an `ALTER TASK`.
///
/// `Some(Err)` for a statement behind the block.
fn has_script(tokens: &[Token]) -> Option<SfResult<()>> {
    let tokens: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_) | Token::EOF))
        .collect();
    let start = body_start(&tokens)?;
    // A block that doesn't end, or has more behind it without a `;`, is read on if its
    // last word is `END`: what checks the block says what is wrong with it.
    let ends = matches!(tokens.last(), Some(Token::Word(w)) if w.value.eq_ignore_ascii_case("END"));
    let Some(end) = block_end(&tokens, start) else {
        return ends.then_some(Ok(()));
    };
    match tokens.get(end + 1) {
        None => Some(Ok(())),
        Some(Token::SemiColon) => {
            let behind = tokens[end + 1..].iter().any(|t| **t != Token::SemiColon);
            Some(if behind {
                Err(crate::script::two_statements())
            } else {
                Ok(())
            })
        }
        Some(_) => ends.then_some(Ok(())),
    }
}

pub(crate) fn compile(sql: &str) -> Option<SfResult<Compiled>> {
    // None of these statements, and with no `;` not several: its tokens, of
    // which an `INSERT` of rows has millions, are not read here (#1227).
    let insert = sql
        .get(..7)
        .is_some_and(|start| start.eq_ignore_ascii_case("insert "));
    if insert && !sql.contains(';') {
        return None;
    }
    let (mut tokens, mut spans): (Vec<Token>, Vec<Span>) = Tokenizer::new(sql)
        .tokenize_with_location()
        .ok()?
        .into_iter()
        .map(|t| (t.token, t.span))
        .unzip();
    // Trailing semicolons (and whitespace) belong to no statement.
    while matches!(tokens.last(), Some(Token::SemiColon | Token::Whitespace(_))) {
        tokens.pop();
        spans.pop();
    }
    // Several statements: let the main path report the count error.
    if tokens.contains(&Token::SemiColon)
        && let Err(e) = has_script(&tokens)?
    {
        return Some(Err(e));
    }
    let mut c = Cursor::new(&tokens, &spans, sql);
    let verb = c.word_at(0)?;
    c.pos += 1;
    match verb.as_str() {
        "CREATE" => create(&mut c).map(|compiled| compiled.map(|c| with_text(c, sql))),
        "ALTER" if is_session(&c) => {
            c.pos += 1;
            let end = spans.last().map_or(Location::new(1, 1), |s| s.end);
            let from = c.idx.get(c.pos).copied().unwrap_or(tokens.len());
            Some(session::compile(sql, &tokens[from..], &spans[from..], end))
        }
        "ALTER" => alter(&mut c),
        "COMMENT" => Some(comment::compile(&mut c)),
        "DROP" => drop(&mut c),
        "UNDROP" => undrop(&mut c),
        "DESCRIBE" | "DESC" => describe(&mut c),
        "SHOW" if c.word_at(0).as_deref() == Some("AS") => show_as_resource(&mut c),
        // Snowflake has no `TERSE` here (recorded 2026-12-28).
        "SHOW"
            if c.word_at(0).as_deref() == Some("TERSE")
                && c.word_at(1).as_deref() == Some("AS") =>
        {
            c.pos += 1;
            Some(Err(c.unexpected()))
        }
        "SHOW" => grant::show(&mut c).or_else(|| show(&mut c)),
        "GRANT" => Some(grant::compile(&mut c, false)),
        "REVOKE" => Some(grant::compile(&mut c, true)),
        "SET" | "UNSET" => {
            let from = c.idx.get(c.pos).copied().unwrap_or(tokens.len());
            Some(variable::compile(
                &verb,
                sql,
                &tokens[from..],
                &spans[from..],
            ))
        }
        _ => None,
    }
}
