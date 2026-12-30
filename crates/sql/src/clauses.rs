//! Takes the values of secret-like keys ([`is_secret`]) out of the clauses of a
//! statement about a generic object, wherever a key stands: as a property, in the
//! list of one, behind a clause without `=`, or with something else than `=` behind
//! it (ADR 0017, #1400). It works on the text, before anything reads it, so that
//! nothing can keep the value or repeat it in an error.
//!
//! The clauses end where a query, a condition or a body begins: what is compared
//! there is data. The clauses of a policy stand behind its body: one begins where a
//! word follows a whole value, with no operator between them.
//!
//! What an older version stored is read the same way ([`redact_kept`]), but for one
//! thing: a string there can have lost the doubling of its quotes.

use std::borrow::Cow;
use std::ops::Range;

use snowmock_catalog::object_types;
use snowmock_core::SfError;

use crate::generic::{MODIFIERS, is_secret};
use crate::redact::{HIDDEN_LITERAL, redact_texts};

/// The words of an expression that a value can follow.
const JOINING: &[&str] = &[
    "ALL", "AND", "ANY", "BETWEEN", "CASE", "COLLATE", "DISTINCT", "ELSE", "ESCAPE", "FROM",
    "ILIKE", "IN", "IS", "LIKE", "NOT", "OR", "PRIOR", "REGEXP", "RLIKE", "THEN", "WHEN", "XOR",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A word or a number.
    Word,
    /// A name in double quotes.
    Quoted,
    /// `'…'` or `$$…$$`.
    Text,
    Open,
    Close,
    Comma,
    /// `=`, `==`, `=>` or `:=`.
    Assign,
    /// `:`
    Colon,
    /// `->`
    Arrow,
    Semicolon,
    Other,
}

#[derive(Clone, Copy, Debug)]
struct Token {
    kind: Kind,
    from: usize,
    to: usize,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii()
}

/// The length of the blank at `at` that is more than one byte, such as U+00A0.
fn blank(text: &str, at: usize) -> Option<usize> {
    let first = text.get(at..)?.chars().next()?;
    first.is_whitespace().then(|| first.len_utf8())
}

/// How the strings of a text end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Quotes {
    /// As in SQL.
    Doubled,
    /// As an older version wrote them back: a quote inside is not doubled.
    Lost,
    /// As that, in a policy, whose body can compare what has the name of a key.
    LostInPolicy,
}

/// The kind of a single mark, with `squares` the number of square brackets that are
/// open. One that closes none is a mark like others.
fn kind_of_mark(mark: u8, squares: &mut usize) -> Kind {
    match mark {
        b'(' => Kind::Open,
        b')' => Kind::Close,
        b'[' => {
            *squares += 1;
            Kind::Open
        }
        b']' if *squares > 0 => {
            *squares -= 1;
            Kind::Close
        }
        b',' => Kind::Comma,
        b';' => Kind::Semicolon,
        _ => Kind::Other,
    }
}

/// The tokens of `text` without its comments.
fn tokens(text: &str, quotes: Quotes) -> Vec<Token> {
    let bytes = text.as_bytes();
    let starts = |at: usize, mark: &str| bytes[at..].starts_with(mark.as_bytes());
    let find = |from: usize, mark: &str| {
        let found = text.get(from..).and_then(|rest| rest.find(mark));
        found.map_or(bytes.len(), |i| from + i + mark.len())
    };
    let mut out: Vec<Token> = Vec::new();
    // Whether it is in a list of headers.
    let mut headers = false;
    let mut squares = 0_usize;
    let mut at = 0;
    while at < bytes.len() {
        let from = at;
        let kind = match bytes[at] {
            b if b.is_ascii_whitespace() || b == 0x0b => {
                at += 1;
                continue;
            }
            b if !b.is_ascii() && blank(text, at).is_some() => {
                at += blank(text, at).unwrap_or(1);
                continue;
            }
            b'-' if starts(at, "--") => {
                at = find(at, "\n");
                continue;
            }
            b'/' if starts(at, "//") => {
                at = find(at, "\n");
                continue;
            }
            b'/' if starts(at, "/*") => {
                at = find(at + 2, "*/");
                continue;
            }
            b'\'' => {
                at = match quotes {
                    Quotes::Doubled => string_end(bytes, at + 1),
                    Quotes::Lost => lost_end(text, at, follows_a_secret(text, &out, headers)),
                    Quotes::LostInPolicy => lost_end(text, at, false),
                };
                Kind::Text
            }
            b'$' if starts(at, "$$") => {
                at = find(at + 2, "$$");
                Kind::Text
            }
            b'"' => {
                at = find(at + 1, "\"");
                while bytes.get(at) == Some(&b'"') {
                    at = find(at + 1, "\"");
                }
                Kind::Quoted
            }
            b if is_word(b) => {
                while at < bytes.len()
                    && is_word(bytes[at])
                    && (bytes[at].is_ascii() || blank(text, at).is_none())
                {
                    at += 1;
                }
                Kind::Word
            }
            // Another statement follows.
            b'-' if starts(at, "->>") => {
                at += 3;
                Kind::Semicolon
            }
            b'-' if starts(at, "->") => {
                at += 2;
                Kind::Arrow
            }
            // A cast.
            b':' if starts(at, "::") => {
                at += 2;
                Kind::Other
            }
            b'=' | b':' => {
                at += 1;
                while at < bytes.len() && matches!(bytes[at], b'=' | b'>') {
                    at += 1;
                }
                if starts(from, ":") && at == from + 1 {
                    Kind::Colon
                } else {
                    Kind::Assign
                }
            }
            b => {
                at += 1;
                kind_of_mark(b, &mut squares)
            }
        };
        out.push(Token { kind, from, to: at });
        headers = kind != Kind::Close && headers || opens_headers(text, &out);
    }
    out
}

/// Behind the quote that ends the string from `at` on.
fn string_end(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'\'' if bytes.get(at + 1) == Some(&b'\'') => at += 2,
            b'\'' => return at + 1,
            _ => at += 1,
        }
    }
    bytes.len()
}

/// Whether the tokens so far end in a secret-like key, with or without an
/// assignment. `headers` says that they end in a list of headers.
fn follows_a_secret(text: &str, before: &[Token], headers: bool) -> bool {
    let mut before = before.iter().rev().peekable();
    let assigned = before.next_if(|t| matches!(t.kind, Kind::Assign | Kind::Colon));
    let Some(&key) = before.next() else {
        return false;
    };
    if headers {
        assigned.is_some() && (names_secret(text, key) || names_secret_header(text, key))
    } else {
        names_secret(text, key)
    }
}

/// Whether the last of `tokens` opens a list of headers.
fn opens_headers(text: &str, tokens: &[Token]) -> bool {
    let [.., name, assign, open] = tokens else {
        return false;
    };
    let name = text[name.from..name.to].trim_matches('"');
    assign.kind == Kind::Assign
        && open.kind == Kind::Open
        && (name.eq_ignore_ascii_case("HEADERS") || name.eq_ignore_ascii_case("WEBHOOK_HEADERS"))
}

/// Behind the quote that ends the string that opens at `at`, whose own quotes are
/// not doubled: the first one that a clause can stand behind. For a secret only a
/// clause is taken for one, so that rather too much of it is masked.
fn lost_end(text: &str, at: usize, secret: bool) -> usize {
    if text[at..].starts_with(HIDDEN_LITERAL) {
        return at + HIDDEN_LITERAL.len();
    }
    let ends = |behind: &str| {
        // What closes a list, or goes on with it, says nothing by itself: it can
        // stand in the string too.
        let next = behind.trim_start_matches(|c: char| c.is_whitespace() || ",);".contains(c));
        let marks = &behind[..behind.len() - next.len()];
        let Some(first) = next.bytes().next() else {
            return true;
        };
        if first == b'\'' {
            // `, 'b' = …`: another header.
            let named = || {
                let name = next[1..].split_once('\'');
                name.is_some_and(|(_, rest)| rest.trim_start().starts_with('='))
            };
            return if secret {
                !marks.is_empty() && named()
            } else {
                marks.contains(',')
            };
        }
        if !is_word(first) {
            return !secret;
        }
        if marks.is_empty() {
            return false;
        }
        let rest = next.trim_start_matches(|c: char| !c.is_ascii() || is_word(c as u8));
        let word = &next[..next.len() - rest.len()];
        if rest.starts_with('\'') {
            return false;
        }
        let known = ["AS", "WITH", "IF", "THEN", "WHEN", "ON"];
        !secret
            || known.iter().any(|k| word.eq_ignore_ascii_case(k))
            || rest.trim_start().starts_with(['=', '('])
    };
    text[at + 1..]
        .match_indices('\'')
        .map(|(i, _)| at + 1 + i + 1)
        .find(|&end| ends(&text[end..]))
        .unwrap_or(text.len())
}

/// Whether a string in `tokens` ends or begins within a word, so that it has lost the
/// doubling of a quote.
fn lost_quotes(text: &str, tokens: &[Token]) -> bool {
    let bytes = text.as_bytes();
    let broken = |t: &Token| {
        let behind = bytes.get(t.to).is_some_and(|b| is_word(*b) || *b == b'\'');
        let word = bytes[..t.from].iter().rev().take_while(|b| is_word(**b));
        let closed = t.to - t.from > 1 && bytes[t.to - 1] == bytes[t.from];
        behind || word.take(2).count() > 1 || !closed
    };
    tokens.iter().any(|t| t.kind == Kind::Text && broken(t))
}

/// Whether a key, in quotes or not, is one that [`is_secret`] names.
fn names_secret(text: &str, token: Token) -> bool {
    let key = &text[token.from..token.to];
    let key = match token.kind {
        Kind::Word => key,
        Kind::Quoted => key.trim_matches('"'),
        Kind::Text => key.trim_matches(['\'', '$']),
        _ => return false,
    };
    key.len() < 200 && is_secret(&key.to_ascii_uppercase())
}

/// Whether a string is the name of a header whose value is a secret: `Authorization`, or
/// one such as `x-api-key`, which has a word for a secret anywhere in it.
fn names_secret_header(text: &str, token: Token) -> bool {
    let name = &text[token.from..token.to];
    if !matches!(token.kind, Kind::Text | Kind::Quoted | Kind::Word) {
        return false;
    }
    let name = name
        .trim_matches(['\'', '"', '$', ' '])
        .to_ascii_lowercase();
    [
        "authorization",
        "proxy-authorization",
        "proxy_authorization",
    ]
    .contains(&name.as_str())
        || ["token", "key", "secret", "password", "credential"]
            .into_iter()
            .any(|word| name.contains(word))
}

/// Whether the value of a header only says where the secret of a notification
/// integration goes: `'Bearer SNOWFLAKE_WEBHOOK_SECRET'`.
fn is_placeholder(value: &str) -> bool {
    let mut words = value.trim_matches(['\'', '$']).split(' ').rev();
    words.next() == Some("SNOWFLAKE_WEBHOOK_SECRET")
        && words.next().is_none_or(|scheme| {
            let known = ["Basic", "Bearer", "Token"];
            known.iter().any(|k| scheme.eq_ignore_ascii_case(k))
        })
        && words.next().is_none()
}

/// Whether anything in `text` can be such a key: most texts have none.
fn can_name_a_secret(text: &str) -> bool {
    let parts: [&[u8]; 6] = [
        b"PASSWORD",
        b"TOKEN",
        b"SECRET",
        b"PRIVATE_KEY",
        b"PASSPHRASE",
        b"CREDENTIALS",
    ];
    let has = |part: &[u8]| {
        text.as_bytes()
            .windows(part.len())
            .any(|w| w.eq_ignore_ascii_case(part))
    };
    parts.into_iter().any(has) || has(b"API_KEY") || has(b"HEADERS")
}

/// The condition behind the clauses.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Condition {
    #[default]
    None,
    /// `WHEN`
    OfTask,
    /// `IF (`, and `THEN` before the action.
    OfAlert,
}

/// Where the clauses of a type of object end.
#[derive(Clone, Copy, Default)]
struct Ends {
    /// `AS` begins a query or a body.
    at_as: bool,
    condition: Condition,
    /// What stands in brackets are columns and expressions, but for the list of a
    /// property.
    lists_only: bool,
}

impl Ends {
    fn of(kind: &str) -> Self {
        let has = |word: &str| kind.split(' ').any(|w| w == word);
        Self {
            at_as: [
                "TABLE",
                "VIEW",
                "FUNCTION",
                "PROCEDURE",
                "TASK",
                "PIPE",
                "SEARCH",
            ]
            .into_iter()
            .any(has),
            condition: match kind {
                "TASK" => Condition::OfTask,
                "ALERT" => Condition::OfAlert,
                _ => Condition::None,
            },
            lists_only: has("TABLE") || has("VIEW"),
        }
    }
}

/// What a type of object can have among its clauses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Forms {
    /// Keys and values only: a value can also follow a key that lacks its `=`.
    Keys,
    /// Also columns and expressions, in which a bracket or a `:` can follow a name.
    Expressions,
    /// The list of a property as it is stored, which can be the text of a string.
    Stored,
}

struct Scan<'a> {
    text: &'a str,
    /// The values in `CREDENTIALS = (…)` of a stage are masked one by one, so that
    /// its keys stay (`redact.rs`).
    stage: bool,
    forms: Forms,
    tokens: &'a [Token],
}

impl<'a> Scan<'a> {
    fn new(text: &'a str, tokens: &'a [Token], kind: &str) -> Self {
        let has = |word: &str| kind.split(' ').any(|w| w == word);
        let expressions = Ends::of(kind).at_as || has("POLICY") || has("ALERT") || has("STREAM");
        Self {
            text,
            stage: kind == "STAGE",
            forms: if expressions {
                Forms::Expressions
            } else {
                Forms::Keys
            },
            tokens,
        }
    }
}

impl Scan<'_> {
    fn is(&self, at: usize, kind: Kind) -> bool {
        self.tokens.get(at).is_some_and(|t| t.kind == kind)
    }

    fn word(&self, at: usize, word: &str) -> bool {
        self.tokens.get(at).is_some_and(|t| {
            t.kind == Kind::Word && self.text[t.from..t.to].eq_ignore_ascii_case(word)
        })
    }

    /// Behind the bracket that closes the one at `at`.
    fn group_end(&self, at: usize) -> usize {
        let mut depth = 0_usize;
        for (i, t) in self.tokens.iter().enumerate().skip(at) {
            match t.kind {
                Kind::Open => depth += 1,
                Kind::Close => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 {
                return i + 1;
            }
        }
        self.tokens.len()
    }

    /// Where the value of the key at `at` begins, if it is a secret-like one that
    /// has a value.
    fn value_of(&self, at: usize) -> Option<usize> {
        let key = *self.tokens.get(at)?;
        if !names_secret(self.text, key) {
            return None;
        }
        // The part of a path: `v:token`, `t.token`.
        let inner =
            at > 0 && (self.is(at - 1, Kind::Colon) || self.text.as_bytes()[key.from - 1] == b'.');
        if inner && self.forms == Forms::Expressions {
            return None;
        }
        // Not the `:` of a variable behind a `=`.
        let mut value = at + 1;
        value += usize::from(self.forms == Forms::Keys && self.is(value, Kind::Colon));
        while self.is(value, Kind::Assign) {
            value += 1;
        }
        let assigned = value > at + 1;
        if self.stage && assigned && self.word(at, "CREDENTIALS") {
            return None;
        }
        // Where the assignment was forgotten.
        let text =
            self.is(value, Kind::Text) || (self.word(value, "x") && self.is(value + 1, Kind::Text));
        let bare = key.kind != Kind::Text
            && match self.forms {
                Forms::Keys => text || self.is(value, Kind::Open),
                Forms::Expressions => text,
                Forms::Stored => false,
            };
        // `SECRETS = ('token' = my_secret)` names an object.
        if key.kind == Kind::Text && !self.is(value, Kind::Text) {
            return None;
        }
        let none = [Kind::Comma, Kind::Close, Kind::Semicolon];
        let there = self
            .tokens
            .get(value)
            .is_some_and(|t| !none.contains(&t.kind));
        ((assigned || bare) && there).then_some(value)
    }

    /// Adds the values of the secret headers in the list that opens at `at`, and gives
    /// the index behind it.
    fn headers(&self, at: usize, found: &mut Vec<Range<usize>>) -> usize {
        let end = self.group_end(at);
        let closed = end - usize::from(end > at + 1 && self.is(end - 1, Kind::Close));
        let assigned = |at: usize| self.is(at, Kind::Assign) || self.is(at, Kind::Colon);
        let mut at = at + 1;
        while at < closed {
            let key = self.tokens[at];
            let from = at + 2;
            if !assigned(at + 1) {
                at += 1;
                continue;
            }
            // Up to a comma, or to the next name, which can stand there without one.
            at = from;
            while at < closed && !self.is(at, Kind::Comma) && (at == from || !assigned(at + 1)) {
                at = if self.is(at, Kind::Open) {
                    self.group_end(at).min(closed)
                } else {
                    at + 1
                };
            }
            let secret = names_secret(self.text, key) || names_secret_header(self.text, key);
            if secret && at > from {
                let value = self.tokens[from].from..self.tokens[at - 1].to;
                if !is_placeholder(&self.text[value]) {
                    found.push(from..at);
                }
            }
        }
        end
    }

    /// Whether every token from `at` to `end` is a minus sign.
    fn all_minus(&self, at: usize, end: usize) -> bool {
        self.tokens[at..end]
            .iter()
            .all(|t| &self.text[t.from..t.to] == "-")
    }

    /// Behind the value that begins at `at`, with all that is no clause of its own:
    /// `abc-1`, `'a' || v`, `f('a')`.
    fn value_end(&self, at: usize) -> usize {
        let past = |i: usize| {
            if self.is(i, Kind::Open) {
                self.group_end(i)
            } else {
                i + 1
            }
        };
        let mut end = past(at);
        while let Some(next) = self.tokens.get(end) {
            let last = self.tokens[end - 1];
            let mark = &self.text[last.from..last.to];
            // A word goes with `||`, or with the mark that it touches. A `?` at
            // the start is a value itself.
            let joined = mark == "|"
                || mark == "."
                // `- 1`, with any number of marks.
                || mark == "-" && self.all_minus(at, end)
                || matches!(last.kind, Kind::Other | Kind::Colon)
                    && last.to == next.from
                    && (mark != "?" || end - 1 > at);
            match next.kind {
                Kind::Comma | Kind::Close | Kind::Semicolon | Kind::Arrow => break,
                Kind::Word | Kind::Quoted if !joined => break,
                _ => end = past(end),
            }
        }
        end
    }

    /// Adds the values of the keys from `at` on, up to where the clauses end, and
    /// gives that place.
    fn clauses(&self, mut at: usize, ends: Ends, found: &mut Vec<Range<usize>>) -> usize {
        let mut depth = 0_usize;
        while let Some(token) = self.tokens.get(at) {
            match token.kind {
                Kind::Open => depth += 1,
                Kind::Close => depth = depth.saturating_sub(1),
                Kind::Semicolon | Kind::Arrow if depth == 0 => break,
                _ => {}
            }
            if ends.at_as && self.word(at, "AS") && !(at > 0 && self.word(at - 1, "EXECUTE")) {
                if depth == 0 {
                    break;
                }
                // The expression of a column.
                at = if self.is(at + 1, Kind::Open) {
                    self.group_end(at + 1)
                } else {
                    at + 1
                };
                continue;
            }
            // A query in brackets, as in `ALTER DATASET … FROM (SELECT …)`.
            if at > 0 && self.is(at - 1, Kind::Open) && self.word(at, "SELECT") {
                depth = depth.saturating_sub(1);
                at = self.group_end(at - 1);
                continue;
            }
            let condition = match ends.condition {
                Condition::None => false,
                Condition::OfTask => self.word(at, "WHEN") || self.word(at, "MODIFY"),
                Condition::OfAlert => {
                    self.word(at, "THEN")
                        || self.word(at, "MODIFY")
                        || self.word(at, "IF") && self.is(at + 1, Kind::Open)
                }
            };
            if condition && depth == 0 {
                break;
            }
            if opens_headers(self.text, &self.tokens[..self.tokens.len().min(at + 3)]) {
                at = self.headers(at + 2, found);
                continue;
            }
            // The names of tags and of the columns of a partition are no keys.
            let names = self.word(at, "TAG") || self.word(at, "PARTITION");
            if names && self.is(at + 1, Kind::Open) {
                at = self.group_end(at + 1);
                continue;
            }
            if self.word(at, "TAG") && at > 0 && self.word(at - 1, "SET") {
                return self.tokens.len();
            }
            let list = at > 0 && self.is(at - 1, Kind::Assign);
            if ends.lists_only && depth == 1 && token.kind == Kind::Open && !list {
                depth = 0;
                at = self.group_end(at);
                continue;
            }
            if let Some(value) = self.value_of(at) {
                at = self.value_end(value);
                found.push(value..at);
            } else {
                at += 1;
            }
        }
        at
    }

    /// Adds the values of the clauses behind the body of a policy, which begins at
    /// `body`. The body is an expression: a word that follows a whole value in it
    /// without an operator begins a clause.
    fn behind_body(&self, body: usize, found: &mut Vec<Range<usize>>) {
        let mut at = body;
        while let Some(token) = self.tokens.get(at) {
            if token.kind == Kind::Open {
                at = self.group_end(at);
                continue;
            }
            // No expression has a comma outside brackets.
            let follows = at > body && (self.is_whole(at - 1) || self.is(at - 1, Kind::Comma));
            let key = follows && matches!(token.kind, Kind::Word | Kind::Quoted);
            if key && let Some(value) = self.value_of(at) {
                at = self.value_end(value);
                found.push(value..at);
            } else if key && self.is(at + 1, Kind::Assign) && self.is(at + 2, Kind::Open) {
                // The list of another clause.
                let end = self.group_end(at + 2);
                let list = Scan {
                    text: self.text,
                    tokens: &self.tokens[..end],
                    ..*self
                };
                list.clauses(at + 2, Ends::default(), found);
                at = end;
            } else {
                at += 1;
            }
        }
    }

    fn is_dot(&self, at: usize) -> bool {
        let token = self.tokens[at];
        &self.text[token.from..token.to] == "."
    }

    /// Whether the word at `at` follows a whole value, and is no part of it: in
    /// `DOUBLE PRECISION`, `TIMESTAMP WITH TIME ZONE` and `INTERVAL '1' DAY` it is one.
    fn follows_a_value(&self, at: usize) -> bool {
        let before = |back: usize, words: &[&str]| {
            at >= back && words.iter().any(|word| self.word(at - back, word))
        };
        let part = self.word(at, "PRECISION") && before(1, &["DOUBLE"])
            || self.word(at, "VARYING") && before(1, &["CHAR", "CHARACTER", "NCHAR", "BINARY"])
            || self.word(at, "ZONE")
                && before(1, &["TIME"])
                && before(2, &["WITH", "WITHOUT", "LOCAL"])
            || self.is(at - 1, Kind::Text) && before(2, &["INTERVAL"]);
        !part && (self.is_whole(at - 1) || self.is(at - 1, Kind::Comma))
    }

    /// Whether a value can end with the token at `at`.
    fn is_whole(&self, at: usize) -> bool {
        let joins = || JOINING.iter().any(|word| self.word(at, word));
        match self.tokens[at].kind {
            Kind::Text | Kind::Close | Kind::Quoted => true,
            Kind::Word => !joins(),
            _ => false,
        }
    }

    /// The values in all clauses of an object of `kind`, from the token `at` on, and
    /// where a query or a body begins behind them.
    fn all(&self, at: usize, kind: &str) -> (Vec<Range<usize>>, usize) {
        let mut found = Vec::new();
        let end = self.clauses(at, Ends::of(kind), &mut found);
        if !self.is(end, Kind::Arrow) {
            return (found, end);
        }
        self.behind_body(end + 1, &mut found);
        (found, self.tokens.len())
    }

    /// The bytes of the values at `found`.
    fn bytes(&self, found: &[Range<usize>]) -> Vec<Range<usize>> {
        let bytes = |v: &Range<usize>| self.tokens[v.start].from..self.tokens[v.end - 1].to;
        found.iter().map(bytes).collect()
    }
}

/// `text` with what is at `found` masked. Two that overlap are one.
fn masked(text: &str, mut found: Vec<Range<usize>>) -> String {
    found.sort_by_key(|value| (value.start, value.end));
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for value in found {
        if value.start >= done {
            out.push_str(&text[done..value.start]);
            out.push_str(HIDDEN_LITERAL);
        }
        done = done.max(value.end);
    }
    out.push_str(&text[done..]);
    out
}

/// The error of a statement that is wrong as it was written and isn't, or is in another
/// way, without the secrets among its clauses: a string that doesn't end has an end then. The statement
/// must not run. The text of its own error can hold a secret. `named` puts names for
/// `IDENTIFIER(…)`.
pub fn refused_as_written(sql: &str, named: impl Fn(&str) -> String) -> Option<SfError> {
    let Cow::Owned(clean) = redact_clauses_of(sql) else {
        return None;
    };
    let read = |sql: &str| {
        let sql = &named(sql);
        crate::check_binary_literals(sql)?;
        crate::compile(sql).map(drop)
    };
    // The clauses of a stage are masked in another way, which can make them right.
    let error = read(&redact_texts(sql)).err()?;
    // Refused for the same reason without them, with an error that says more.
    if read(&clean).is_err_and(|e| e.code == error.code) {
        return None;
    }
    let text = "SQL compilation error:\nsyntax error in the value of a password, key or token.";
    Some(SfError::new(&error.code, &error.sqlstate, text))
}

/// The statement without the values of the secret-like keys among its clauses, if it
/// is one about a generic object. Any other is left as it is.
pub(crate) fn redact_clauses_of(sql: &str) -> Cow<'_, str> {
    redact_clauses_at(sql, |at, _| at == 0)
}

/// [`redact_clauses_of`] for each statement of a block too, as a log may show it.
pub(crate) fn redact_clauses_in(sql: &str) -> Cow<'_, str> {
    match headers_in_strings(sql) {
        Cow::Borrowed(sql) => redact_block(sql),
        Cow::Owned(sql) => Cow::Owned(redact_block(&sql).into_owned()),
    }
}

/// `sql` without the secret headers of the statements in its strings, for a log: what
/// else is a secret there is found by its key alone (`redact.rs`).
fn headers_in_strings(sql: &str) -> Cow<'_, str> {
    let lists = |text: &str| {
        let mut words = text.as_bytes().windows(b"HEADERS".len());
        words.any(|word| word.eq_ignore_ascii_case(b"HEADERS"))
    };
    if !lists(sql) {
        return Cow::Borrowed(sql);
    }
    let mut out = String::new();
    let mut done = 0;
    for token in tokens(sql, Quotes::Doubled) {
        let text = &sql[token.from..token.to];
        if token.kind != Kind::Text || !lists(text) {
            continue;
        }
        let inner = text.trim_matches('$').trim_start_matches('\'');
        let inner = inner.strip_suffix('\'').unwrap_or(inner);
        let quoted = text.starts_with('\'');
        let statement = if quoted {
            inner.replace("''", "'").replace("\\'", "'")
        } else {
            inner.to_string()
        };
        let clean = redact_clauses_in(&statement);
        if clean == statement {
            continue;
        }
        out.push_str(&sql[done..token.from]);
        let (mark, clean) = if quoted {
            ("'", clean.replace('\'', "''"))
        } else {
            ("$$", clean.into_owned())
        };
        out.push_str(mark);
        out.push_str(&clean);
        out.push_str(mark);
        done = token.to;
    }
    if done == 0 {
        return Cow::Borrowed(sql);
    }
    out.push_str(&sql[done..]);
    Cow::Owned(out)
}

fn redact_block(sql: &str) -> Cow<'_, str> {
    redact_clauses_at(sql, |at, before| {
        let begins = ["BEGIN", "THEN", "ELSE", "DO", "LOOP", "REPEAT"];
        at == 0 || before == ";" || begins.iter().any(|w| before.eq_ignore_ascii_case(w))
    })
}

/// Masks each statement about a generic object that begins at a token for which
/// `begins` holds, given its place and the text of the token before it.
fn redact_clauses_at(sql: &str, begins: impl Fn(usize, &str) -> bool) -> Cow<'_, str> {
    if !can_name_a_secret(sql) {
        return Cow::Borrowed(sql);
    }
    let tokens = tokens(sql, Quotes::Doubled);
    let mut found = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        let before = at.checked_sub(1).map_or("", |i| {
            let t: Token = tokens[i];
            &sql[t.from..t.to]
        });
        let statement = begins(at, before)
            .then(|| Scan::new(sql, &tokens, "").object(at))
            .flatten();
        let Some((kind, name)) = statement else {
            at += 1;
            continue;
        };
        let scan = Scan::new(sql, &tokens, kind);
        let (values, end) = scan.all(name, kind);
        found.extend(scan.bytes(&values));
        at = end.max(at + 1);
    }
    if found.is_empty() {
        Cow::Borrowed(sql)
    } else {
        Cow::Owned(masked(sql, found))
    }
}

impl Scan<'_> {
    /// The type of the object that the statement at the token `at` is about, and the
    /// token behind its name.
    fn object(&self, mut at: usize) -> Option<(&'static str, usize)> {
        let upper = |at: usize| {
            let t = self.tokens.get(at).filter(|t| t.kind == Kind::Word)?;
            Some(self.text[t.from..t.to].to_ascii_uppercase())
        };
        let verb = upper(at)?;
        at += 1;
        match verb.as_str() {
            "CREATE" => {
                if self.word(at, "OR") {
                    at += 2;
                }
                while upper(at).is_some_and(|w| MODIFIERS.contains(&w.as_str())) {
                    at += 1;
                }
            }
            "ALTER" | "DROP" | "UNDROP" | "DESCRIBE" | "DESC" | "SHOW" => {}
            _ => return None,
        }
        let words: Vec<String> = (at..at + 6).map_while(upper).collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let (ty, taken) = object_types::by_name(&words)
            .or_else(|| object_types::by_plural(&words).filter(|_| verb == "SHOW"))?;
        at += taken;
        if self.word(at, "IF") {
            at += 1 + usize::from(self.word(at + 1, "NOT")) + 1;
        }
        // The name of the object can be that of a key.
        if verb != "SHOW" {
            let is_name = |at: usize| self.is(at, Kind::Word) || self.is(at, Kind::Quoted);
            at += usize::from(is_name(at));
            while self
                .tokens
                .get(at)
                .is_some_and(|t| &self.text[t.from..t.to] == ".")
                && is_name(at + 1)
            {
                at += 2;
            }
        }
        Some((ty.name, at))
    }
}

/// A property `KEY = value` of a statement.
pub(crate) struct Property<'a> {
    /// Its key, as written.
    pub key: &'a str,
    /// What an error can say for the key: a secret-like one in front of it without its
    /// `=`, since the key can be the secret then.
    pub shown: &'a str,
    /// Where it begins.
    pub at: usize,
}

/// The properties in `clauses`: what follows the name of an object. With them, where the
/// body of a policy begins.
pub(crate) fn properties_in(clauses: &str, policy: bool) -> (usize, Vec<Property<'_>>) {
    let tokens = tokens(clauses, Quotes::Doubled);
    let scan = Scan::new(clauses, &tokens, "");
    let mut found = Vec::new();
    let mut at = 0;
    let mut from = 0;
    if policy {
        while at < tokens.len() && !scan.is(at, Kind::Arrow) {
            at = if scan.is(at, Kind::Open) {
                scan.group_end(at)
            } else {
                at + 1
            };
        }
        from = at + 1;
        at = from;
    }
    // How many `CASE` are open.
    let mut cases = 0_usize;
    // The secret-like key that has no `=`.
    let mut bare = None;
    while let Some(token) = tokens.get(at) {
        if token.kind == Kind::Open {
            at = scan.group_end(at);
            continue;
        }
        // `v:end` is a path.
        let part = at > 0 && (scan.is(at - 1, Kind::Colon) || scan.is_dot(at - 1));
        if scan.word(at, "CASE") && !part {
            cases += 1;
        } else if scan.word(at, "END") && !part && cases > 0 {
            cases -= 1;
            at += 1;
            continue;
        }
        let assign = tokens.get(at + 1).is_some_and(|next| {
            next.kind == Kind::Assign && matches!(&clauses[next.from..next.to], "=" | "==")
        });
        // In front of a clause of a policy stands its body.
        let begins = if policy {
            at > from && scan.follows_a_value(at)
        } else {
            !part
                && !["TABLE", "VIEW", "STAGE"]
                    .iter()
                    .any(|w| at > 0 && scan.word(at - 1, w))
        };
        let name = matches!(token.kind, Kind::Word | Kind::Quoted);
        let text = &clauses[token.from..token.to];
        if assign && name && (begins || !policy) {
            found.push(Property {
                key: text,
                shown: bare.take().unwrap_or(text),
                at: token.from,
            });
            // Its value can be a word.
            at += 2 + usize::from(!scan.is(at + 2, Kind::Open));
        } else {
            if name && begins && bare.is_none() && names_secret(clauses, *token) {
                bare = Some(text);
            }
            at += 1;
        }
    }
    (tokens.get(from).map_or(0, |t| t.from), found)
}

/// The clauses that an object of `kind` keeps without the values of secret-like keys:
/// for what v0.22.0 and earlier stored (#1400). `written` says that the text is as the
/// statement had it, so that its strings are whole. What is masked already stays.
#[must_use]
pub fn redact_kept(kind: &str, text: &str, written: bool) -> String {
    redact_stored_as(kind, text, written, None)
}

/// [`redact_kept`] for the list that the property `name` of an object of `kind` has.
#[must_use]
pub fn redact_kept_list(kind: &str, name: &str, text: &str) -> String {
    if !["HEADERS", "WEBHOOK_HEADERS"].contains(&name) {
        return redact_stored_as(kind, text, false, Some(Forms::Stored));
    }
    let clause = format!("{name}={text}");
    let plain = tokens(&clause, Quotes::Doubled);
    // One reading only, so that the other headers stay.
    let lost = lost_quotes(&clause, &plain).then(|| tokens(&clause, Quotes::Lost));
    let scan = Scan::new(&clause, lost.as_ref().unwrap_or(&plain), "");
    let (found, _) = scan.all(0, "");
    masked(&clause, scan.bytes(&found)).split_off(name.len() + 1)
}

fn redact_stored_as(kind: &str, text: &str, written: bool, forms: Option<Forms>) -> String {
    if !can_name_a_secret(text) {
        return text.to_string();
    }
    // What is in a list has no end of its own.
    let kind = if forms.is_some() { "" } else { kind };
    let read = |tokens: &[Token]| {
        let mut scan = Scan::new(text, tokens, kind);
        scan.forms = forms.unwrap_or(scan.forms);
        let (found, end) = scan.all(0, kind);
        let end = tokens.get(end).map_or(text.len(), |t| t.from);
        (scan.bytes(&found), end)
    };
    let plain = tokens(text, Quotes::Doubled);
    let (mut found, _) = read(&plain);
    if !written && lost_quotes(text, &plain) {
        let policy = kind.ends_with("POLICY");
        let quotes = if policy {
            Quotes::LostInPolicy
        } else {
            Quotes::Lost
        };
        let lost = tokens(text, quotes);
        let (mut values, end) = read(&lost);
        if policy && !before_clauses(text, &lost, &values) {
            values.clear();
        }
        // Neither reading is sure, so what either finds is masked, but nothing where
        // a query begins. A policy's body can't be told by the plain one.
        found.retain(|value| !policy && value.end <= end);
        found.extend(values);
    }
    masked(text, found)
}

/// Whether nothing but another clause stands behind each of `values`: in the body of a
/// policy, a part of a string can look like a clause where its quotes are lost.
fn before_clauses(text: &str, tokens: &[Token], values: &[Range<usize>]) -> bool {
    values.iter().all(|value| {
        let behind = tokens.partition_point(|t| t.from < value.end);
        // A string behind a word is none of its value, but for `x'…'`.
        let first = tokens.partition_point(|t| t.from < value.start);
        let broken = tokens[first..behind].windows(2).any(|two| {
            let word = &text[two[0].from..two[0].to];
            two[0].kind == Kind::Word
                && two[1].kind == Kind::Text
                && !word.eq_ignore_ascii_case("x")
        });
        if broken {
            return false;
        }
        let is = |at: usize, kind: Kind| tokens.get(at).is_some_and(|t| t.kind == kind);
        let name = |at: usize| is(at, Kind::Word) || is(at, Kind::Quoted);
        let mut at = behind;
        while is(at, Kind::Close) {
            at += 1;
        }
        // `KEY =`, `TAG (` or `WITH TAG (`.
        at >= tokens.len()
            || is(at, Kind::Semicolon)
            || is(at, Kind::Comma) && name(at + 1) && is(at + 2, Kind::Assign)
            || name(at)
                && (is(at + 1, Kind::Assign) || is(at + 1, Kind::Open) || is(at + 2, Kind::Open))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const HIDDEN: &str = "'********'";

    /// `~` stands for the secret, `^` for one without quotes, `#` for the mask.
    #[track_caller]
    fn masks(sql: &str, want: &str) {
        let secret = "'s''1'";
        let sql = sql.replace('~', secret).replace('^', "s-1");
        let want = want.replace('~', secret).replace('#', HIDDEN);
        assert_eq!(redact_clauses_of(&sql), want);
        // Once more changes nothing.
        assert_eq!(redact_clauses_of(&want), want);
    }

    #[test]
    fn a_value_is_masked_wherever_its_key_stands() {
        for (sql, want) in [
            (
                "create user u password = ~ b = 1",
                "create user u password = # b = 1",
            ),
            (
                "create user u foo password=~",
                "create user u foo password=#",
            ),
            (
                "create user u password ~ b = 1",
                "create user u password # b = 1",
            ),
            ("create user u password => ~", "create user u password => #"),
            ("create user u password := ~", "create user u password := #"),
            (
                "create user u \"PASSWORD\" = ~",
                "create user u \"PASSWORD\" = #",
            ),
            (
                "create user u password (~) b = 1",
                "create user u password # b = 1",
            ),
            (
                "create user u password /* c */ = -- d\n ~",
                "create user u password /* c */ = -- d\n #",
            ),
            (
                "create user u password = $$a$$ b = 1",
                "create user u password = # b = 1",
            ),
            (
                "create user u password = x'00' b = 1",
                "create user u password = # b = 1",
            ),
            (
                "create user u password = ^ b = 1",
                "create user u password = # b = 1",
            ),
            (
                "create user u password = 'a' || ~",
                "create user u password = #",
            ),
            (
                "create user u password = - ^ b = 1",
                "create user u password = # b = 1",
            ),
            (
                "create user u password = a?^ b = ?",
                "create user u password = # b = ?",
            ),
            (
                "create user u password = 'a' ~, b = 1",
                "create user u password = #, b = 1",
            ),
            (
                "create user u password = concat('a', ~) b = 1",
                "create user u password = # b = 1",
            ),
            (
                "create user u as password = ~",
                "create user u as password = #",
            ),
            (
                "create or replace user if not exists password password = ~",
                "create or replace user if not exists password password = #",
            ),
            (
                "alter user u set password = ~",
                "alter user u set password = #",
            ),
            ("drop user u password = ~", "drop user u password = #"),
            ("show users password = ~", "show users password = #"),
        ] {
            masks(sql, want);
        }
    }

    #[test]
    fn a_value_is_masked_in_lists_and_behind_other_clauses() {
        for (sql, want) in [
            (
                "create stage s url = 'u' credentials = (aws_key_id = 'k' aws_secret_key = ~)",
                "create stage s url = 'u' credentials = (aws_key_id = 'k' aws_secret_key = #)",
            ),
            (
                "create catalog integration i a = (b = (type = x bearer_token = ~) c = 'd')",
                "create catalog integration i a = (b = (type = x bearer_token = #) c = 'd')",
            ),
            (
                "alter integration i set a = (type as x token = ~)",
                "alter integration i set a = (type as x token = #)",
            ),
            (
                "create external function token(a string) returns variant headers = ('token' = ~) as 'u'",
                "create external function token(a string) returns variant headers = ('token' = #) as 'u'",
            ),
            (
                "create view v foo password = ~ as select 1",
                "create view v foo password = # as select 1",
            ),
            (
                "create stream s on table t password = ~",
                "create stream s on table t password = #",
            ),
            (
                "create tag t allowed_values 'a' credentials = (a = ~) comment = 'c'",
                "create tag t allowed_values 'a' credentials = # comment = 'c'",
            ),
            (
                "create masking policy p as (v string) returns string -> v = 'a' token = ~ comment = 'c'",
                "create masking policy p as (v string) returns string -> v = 'a' token = # comment = 'c'",
            ),
            (
                "alter masking policy p set body -> v password = ~",
                "alter masking policy p set body -> v password = #",
            ),
            (
                "create masking policy p as (v string) returns string -> v api_key = ~ with tag (t = 'x')",
                "create masking policy p as (v string) returns string -> v api_key = # with tag (t = 'x')",
            ),
        ] {
            masks(sql, want);
        }
    }

    #[test]
    fn data_and_names_stay() {
        for sql in [
            "create view v (token) as select * from t where token = 'd'",
            "create dynamic table d warehouse = w as select 1 from t where password = 'd'",
            "create task k warehouse = w when password = 'd' as update t set password = 'd'",
            "create alert a if (exists (select 1 from t where token = 'd')) then update t set token = 'd'",
            "create function password(token string default 'd') returns string as $$ token = 'd' $$",
            "create procedure p() returns string execute as caller as 'token = 1'",
            "create external table e (token string as (value:token = 'd')) location = @s",
            "create masking policy p as (token string) returns string -> token = 'd'",
            "create masking policy p as (token string) returns string -> 'a' = 'b' or token = 'd' comment = 'c'",
            "alter masking policy p set body -> case when token = 'd' then 'x' end",
            "create stream s on table t with tag (cost_token = 'blue')",
            "create secret s type = password username = 'u'",
            "create user token display_name = '(token = 5)' comment = 'password = 1'",
            "create file format f null_if = ('token', 'password')",
            "create table t (token string default 'd')",
            "insert into t select 1 where password = 'd'",
            "set token = 'd'",
            "create user",
            "create user u password =",
        ] {
            assert_eq!(redact_clauses_of(sql), sql);
        }
    }

    /// v0.22.0 stored a string with its quotes no longer doubled.
    #[test]
    fn what_an_older_version_kept() {
        for (kind, text, want) in [
            ("USER", "foo password = 'x' b = 1", "foo password = # b = 1"),
            (
                "USER",
                "comment = 'it's' password = 'x' display_name = 'O'Brien'",
                "comment = 'it's' password = # display_name = 'O'Brien'",
            ),
            (
                "USER",
                "comment = 'it's' password = 'x'y'",
                "comment = 'it's' password = #",
            ),
            (
                "USER",
                "foo password = 'z' b x' comment = 'c'",
                "foo password = # comment = 'c'",
            ),
            (
                "USER",
                "foo password = 'x'y' comment = 'c'd'",
                "foo password = # comment = 'c'd'",
            ),
            ("USER", "password 'x' a = 'it's'", "password # a = 'it's'"),
            (
                "INTEGRATION",
                "(a = 'it's' bearer_token = 'x' b = 'O'B')",
                "(a = 'it's' bearer_token = # b = 'O'B')",
            ),
            (
                "INTEGRATION",
                "(type = bearer bearer_token => 'x')",
                "(type = bearer bearer_token => #)",
            ),
            (
                "DYNAMIC TABLE",
                "foo credentials = (a = 'x') comment = 'it's' as select count(*) c, 'x' b from t where a in (1)",
                "foo credentials = # comment = 'it's' as select count(*) c, 'x' b from t where a in (1)",
            ),
            (
                "MASKING POLICY",
                "as (v string) returns string -> v = 'it's' password = 'x'",
                "as (v string) returns string -> v = 'it's' password = #",
            ),
        ] {
            let want = want.replace('#', HIDDEN);
            assert_eq!(redact_kept(kind, text, false), want, "{text}");
            assert_eq!(redact_kept(kind, &want, false), want, "{text}");
        }
        for (kind, text, written) in [
            ("VIEW", "as select * from t where token = 'd'", true),
            (
                "TASK",
                "when password = 'd' as update t set password = 'd'",
                true,
            ),
            (
                "MASKING POLICY",
                "as (token string) returns boolean -> token = 'd'",
                true,
            ),
            (
                "STREAM",
                "on table t password='********'comment='keep'",
                true,
            ),
            ("USER", "foo comment = 'it's' a = 'O'B'", false),
        ] {
            assert_eq!(redact_kept(kind, text, written), text);
        }
        let policy = "as (token string) returns string -> \
                      case when token = 'it's' then 'n' when token = 'keep' then 'y' end";
        assert_eq!(redact_kept("MASKING POLICY", policy, false), policy);
    }

    #[test]
    fn a_value_ends_where_the_next_clause_begins() {
        for (sql, want) in [
            (
                "create user u password = ? comment = 'c' default_role = 'r'",
                "create user u password = # comment = 'c' default_role = 'r'",
            ),
            (
                "create user u password = * comment = 'c'",
                "create user u password = # comment = 'c'",
            ),
            (
                "create user u password = :v comment = 'c'",
                "create user u password = # comment = 'c'",
            ),
            (
                "create user u password = ~ || v || ~ comment = 'c'",
                "create user u password = # comment = 'c'",
            ),
            (
                "create stage s foo credentials (~) url = 'u'",
                "create stage s foo credentials # url = 'u'",
            ),
            (
                "create semantic view v rest = (password = ~) tables (t)",
                "create semantic view v rest = (password = #) tables (t)",
            ),
            (
                "create user u password\u{a0}=\u{b}~ a = 1",
                "create user u password\u{a0}=\u{b}# a = 1",
            ),
        ] {
            masks(sql, want);
        }
    }

    /// Of any kind of policy.
    #[test]
    fn a_clause_behind_a_body() {
        for clause in [
            "password ~",
            "password = 'a' || ~",
            "foo password = ^",
            "comment = 'c' key = (a = 'b' password = ~)",
            "comment = 'c', token = ~",
        ] {
            for body in [
                "v",
                "v = 'a' or token = 'd'",
                "case token when 'a' then 'b' end",
                "f(v)",
            ] {
                let sql = format!(
                    "create projection policy p as (v string) returns string -> {body} {clause}"
                )
                .replace('~', "'dummy1'")
                .replace('^', "dummy-1");
                let kept = redact_clauses_of(&sql).into_owned();
                assert!(!kept.contains("dummy"), "{kept}");
                assert!(kept.contains(&format!("-> {body} ")), "{kept}");
            }
        }
    }

    /// Each is one that Snowflake takes.
    #[test]
    fn names_that_look_like_keys_stay() {
        for sql in [
            "create function f() returns string secrets = ('api_key' = my_secret) as 'x'",
            "create function f(a string default get_token('x')) returns string as 'a'",
            "create hybrid table t (id int, token string, index user_token (token))",
            "create hybrid table t (id int, foreign key (id) references access_token (id))",
            "create dynamic table t cluster by (mask_token(a)) warehouse = w as select 1 a",
            "create dynamic table t cluster by (credentials:region::string) as select 1 a",
            "create external table t (token string as value:credentials:id::string) location = @s",
            "create masking policy p as (token string) returns string -> \
             token not ilike all ('a', 'b') escape 'c' and token = 'd'",
            "create masking policy p as (token string) returns string -> v || token = 'd'",
            "create masking policy p as (v variant) returns string -> v:token = 'd' or v:a:token = 'd'",
            "alter alert a modify condition exists (select 1 from t where token = 'd')",
            "alter alert a modify action update t set token = 'd'",
            "alter task k modify as update t set token = 'd'",
            "alter warehouse w set tag cost_token = 'blue'",
            "alter external table t add partition (api_token = 'x') location 'y'",
        ] {
            assert_eq!(redact_clauses_of(sql), sql);
        }
    }

    /// What only looks like a clause (#1400).
    #[test]
    fn queries_columns_and_bodies_stay() {
        let policy = "create masking policy p as (v string, token string) returns string ->";
        for sql in [
            "create cortex search service c on a attributes token warehouse = w \
             as select a, token from t where token = 'd'"
                .to_string(),
            "alter dataset d add version 'v' from (select a from t where token = 'd')".into(),
            "create hybrid table t (id int, token string check (token = 'd'))".into(),
            "create materialized view v cluster by (token = 'd') as select 1 a".into(),
            "show users ->> select * from t where token = 'd'".into(),
            format!("{policy} case when v is distinct from token = 'd' then 'y' else 'n' end"),
            format!("{policy} case when [1, token = 'd'][1]::boolean then 'y' else 'n' end"),
            // A blank of more than one byte in front of the name.
            "create view v (a,\u{a0}token) as select a, token from t".into(),
            "create view v (a,\u{3000}token) as select a, token from t".into(),
        ] {
            assert_eq!(redact_clauses_of(&sql), sql);
        }
        masks(
            "create user u comment = 'c'\u{a0}password = ~",
            "create user u comment = 'c'\u{a0}password = #",
        );
        masks(
            "create user u password = [~] a = 1",
            "create user u password = # a = 1",
        );
        masks(
            "create user u password = a]^ b = 1",
            "create user u password = # b = 1",
        );
        for body in [
            "v = 'say 'hi' token = 5' then 'a' else 'b' end",
            "v = 'say 'hi' token = 5' or v = 'x'",
            "v = 'a 'b' token = 5, x' then 'a' end",
            "v = 'the 'b' password = c)' then 'a' end",
        ] {
            let text = format!("as (v string) returns string -> case when {body}");
            assert_eq!(redact_kept("MASKING POLICY", &text, false), text);
        }
        let text = "as (v string) returns string -> v = 'it's' password = 'x' comment = 'c'";
        let kept = redact_kept("MASKING POLICY", text, false);
        assert_eq!(kept, text.replace("'x'", HIDDEN));
    }

    #[test]
    fn the_secret_of_a_header() {
        for (list, want) in [
            ("'Authorization' = ~", "'Authorization' = #"),
            (
                "authorization = ~, x_key : ~",
                "authorization = #, x_key : #",
            ),
            (
                "'x-token ' = ('a' || ~) , 'b' = 'c'",
                "'x-token ' = # , 'b' = 'c'",
            ),
            (
                "'x-key'=, 'x-token'=~, 'x-key'=",
                "'x-key'=, 'x-token'=#, 'x-key'=",
            ),
            (
                "'Proxy-authorization'=~, 'b'='c'",
                "'Proxy-authorization'=#, 'b'='c'",
            ),
            ("'a'='b', 'X-Token' = ~", "'a'='b', 'X-Token' = #"),
            ("\"x_api_key\" = ~", "\"x_api_key\" = #"),
            ("'My-Credentials' = 'a' || ~", "'My-Credentials' = #"),
            (
                "'SecretName' = ~ 'Passwords' = ~",
                "'SecretName' = # 'Passwords' = #",
            ),
        ] {
            for head in [
                "create notification integration i type = webhook webhook_headers = (",
                "alter integration i set webhook_headers=(",
                "create external function f(a int) returns variant headers = (",
            ] {
                masks(
                    &format!("{head}{list}) comment = 'c'"),
                    &format!("{head}{want}) comment = 'c'"),
                );
            }
        }
        for sql in [
            "create notification integration i webhook_headers = ('Content-Type'='application/json')",
            "create notification integration i webhook_headers = ('Authorization'='Bearer SNOWFLAKE_WEBHOOK_SECRET')",
            "create notification integration i webhook_headers = ('X-Key'='SNOWFLAKE_WEBHOOK_SECRET')",
            "create external function f(a int) returns int context_headers = (current_user) as 'key'",
            // Not the headers of a request.
            "create catalog integration i a = ('x-key' = 'b')",
        ] {
            assert_eq!(redact_clauses_of(sql), sql);
        }
        for (kept, want) in [
            (
                "('Authorization'='Bearer dummy1' 'a'='b')",
                "('Authorization'=# 'a'='b')",
            ),
            (
                "('a'='it's', 'x-key'='it's dummy1', 'b'='c')",
                "('a'='it's', 'x-key'=#, 'b'='c')",
            ),
            (
                "('X-Key'='SNOWFLAKE_WEBHOOK_SECRET')",
                "('X-Key'='SNOWFLAKE_WEBHOOK_SECRET')",
            ),
        ] {
            let want = want.replace('#', HIDDEN);
            assert_eq!(
                redact_kept_list("INTEGRATION", "WEBHOOK_HEADERS", kept),
                want
            );
            assert_eq!(
                redact_kept_list("INTEGRATION", "WEBHOOK_HEADERS", &want),
                want
            );
        }
        for kept in [
            "('Authorization'='Bearer SNOWFLAKE_WEBHOOK_SECRET' 'a'='it's')",
            "('Authorization'='bearer SNOWFLAKE_WEBHOOK_SECRET' , 'a'='it's')",
            "('x-key'=, 'a'='it's')",
            "('x-key'=)",
        ] {
            assert_eq!(
                redact_kept_list("INTEGRATION", "WEBHOOK_HEADERS", kept),
                kept
            );
        }
    }

    #[test]
    fn lists_of_headers_and_others() {
        for (value, rest) in [
            ("'it's dummy1'", ", 'b'='c')"),
            ("'dummy1''", ", 'b'='c')"),
            ("'it'dummy1'", " , 'b'='c')"),
            ("'it'dummy1'", " 'b'='c')"),
            ("'it'dummy1'", ")"),
        ] {
            let list = |value: &str| format!("('x-key'={value}{rest}");
            assert_eq!(
                redact_kept_list("INTEGRATION", "WEBHOOK_HEADERS", &list(value)),
                list(HIDDEN)
            );
        }
        // Only a list of headers has such names.
        let list = "('hotkey'='it's', \"password\"='dummy1')";
        assert_eq!(
            redact_kept_list("INTEGRATION", "A", list),
            list.replace("'dummy1'", HIDDEN)
        );
        for log in [
            "execute immediate 'create integration i webhook_headers = (''x-key''=''dummy1'')'",
            "execute immediate $$begin create integration i headers = ('x-key'='dummy1'); end$$",
        ] {
            assert!(!redact_clauses_in(log).contains("dummy"), "{log}");
        }
        let many = format!(
            "create integration i headers = ({})",
            "'x-key'='a' ".repeat(50_000)
        );
        assert_eq!(redact_clauses_of(&many).matches(HIDDEN).count(), 50_000);
        let kept = "returns variant api_integration = i headers = ('x-token' = 'dummy1') as 'u'";
        assert_eq!(
            redact_kept("EXTERNAL FUNCTION", kept, false),
            kept.replace("'dummy1'", HIDDEN)
        );
    }

    /// Masking must not make a statement right that isn't (#1400).
    #[test]
    fn what_is_refused_stays_refused() {
        let secret = format!("dummy{}", std::process::id());
        for clause in [
            "password = '~",
            "password = $$~",
            "password = \"~",
            "password = '~' /* c",
            "password = '~' \"c",
            "password = '~' || 'c",
            "password = ('~'",
            "credentials = (a = '~'",
            "credentials = (a = '~",
            "a = (password = '~'",
            "a = (password = '~",
            "a = (credentials = (b = '~')",
            "password = ? '~'",
            "password = $~",
            "password = @~",
            "password = {'~'}",
            "password = x'~'",
            "password = = '~'",
            "password = - '~",
        ] {
            for head in [
                "create user u",
                "alter user u set",
                "create secret s type = password",
                "create stream s on table t",
                "create masking policy p as (v string) returns string -> v",
                "create view v",
                "create task k",
            ] {
                let sql = format!("{head} {}", clause.replace('~', &secret));
                let clean = redact_clauses_of(&sql);
                assert!(!clean.contains(&secret), "{clean}");
                let binary = crate::check_binary_literals(&sql).err();
                let error = binary.or(crate::compile(&sql).err());
                let refused =
                    refused_as_written(&sql, str::to_string).or(crate::compile(&clean).err());
                assert_eq!(
                    error.map(|e| e.code),
                    refused.as_ref().map(|e| e.code.clone()),
                    "{sql} -> {clean}"
                );
                assert!(
                    refused.is_none_or(|e| !e.message.contains(&secret)),
                    "{sql}"
                );
            }
        }
    }

    fn names_in(clauses: &str, policy: bool) -> Vec<&str> {
        let (_, found) = properties_in(clauses, policy);
        found.into_iter().map(|p| p.shown).collect()
    }

    #[test]
    fn the_names_of_properties() {
        for (clauses, names) in [
            (
                "allowed_values 'a', 'b = c' Foo = bar comment='c'",
                vec!["Foo", "comment"],
            ),
            (
                "on table a.b at (offset => 0) \"x y\" == (z = 1) append_only = true",
                vec!["\"x y\"", "append_only"],
            ),
            ("with tag (a = 'b') on table t foo => 1", vec![]),
            ("foo = foo bar = 1", vec!["foo", "bar"]),
            (
                "allowed_values 'a', 'secret' comment = 'c'",
                vec!["comment"],
            ),
            ("on table a.user_token foo = 1", vec!["foo"]),
            ("on table \"password\" foo = 1", vec!["foo"]),
            ("on table t token ab-c = 1", vec!["token"]),
        ] {
            assert_eq!(names_in(clauses, false), names, "{clauses}");
        }
        let head = "as (v varchar, foo varchar) returns varchar ->";
        for (behind, names) in [
            ("foo = 'a'", vec![]),
            ("v || foo = 'a' and not foo = v", vec![]),
            ("v is distinct from foo = true", vec![]),
            (
                "case foo when 'a' then foo = 'b' else foo = 'c' end",
                vec![],
            ),
            ("[1, foo = 'a'][1]::boolean", vec![]),
            ("(select 1 from t where a = 1)", vec![]),
            (
                "case when v = 'a' then 1 else case v when 'b' then 2 end end = 1",
                vec![],
            ),
            ("case v when 'a' then 1 end = 1 end = 2", vec!["end"]),
            ("n::double precision = 1 and v::char varying = 'a'", vec![]),
            ("t::timestamp with time zone = t", vec![]),
            ("interval '1' day = interval '1' day", vec![]),
            ("v precision = 1 zone = 2", vec!["precision", "zone"]),
            ("v password abc = 1", vec!["password"]),
            ("v password abc = 1 b = 2", vec!["password", "b"]),
            ("password comment = 'c'", vec!["comment"]),
            ("v || token foo = 1", vec!["foo"]),
            ("'secret' comment = 'c'", vec!["comment"]),
            (
                "case when v:end::int = 1 then 1 end = -1 and v.case = 1",
                vec![],
            ),
            ("t::timestamp with local time zone = t", vec![]),
            ("v foo = v", vec!["foo"]),
            ("foo foo = 'a'", vec!["foo"]),
            ("upper(v) foo = -1 bar = (a = 1)", vec!["foo", "bar"]),
            (
                "v:foo::varchar comment = 'c', baz = a.b",
                vec!["comment", "baz"],
            ),
        ] {
            let clauses = format!("{head} {behind}");
            assert_eq!(names_in(&clauses, true), names, "{behind}");
        }
    }

    #[test]
    fn a_log_hides_it_in_a_block() {
        let secret = "'dummy1'";
        for sql in [
            format!("begin create user u foo password ({secret}); return 1; end"),
            format!("begin if (true) then alter user u set password {secret}; end if; end"),
        ] {
            assert!(!redact_clauses_in(&sql).contains("dummy"), "{sql}");
        }
        let data = "begin insert into t select 1 where token = 'd'; end";
        assert_eq!(redact_clauses_in(data), data);
    }

    /// Where quotes are lost, a text can be read in more than one way.
    #[test]
    fn old_texts_with_quotes_next_to_other_marks() {
        for text in [
            "foo comment = 'says 'hi', then' password = 'dummy1'",
            "comment = '('q')' password = 'dummy1'",
            "comment = 'a 'b';c' password = 'dummy1' d = 'O'B'",
            "foo password = 'z', dummy1' c = 1",
            "foo password = 'z' b dummy1'",
            "password = 'a') dummy1' c = 'd'",
        ] {
            let kept = redact_kept("USER", text, false);
            assert!(!kept.contains("dummy"), "{kept}");
            assert_eq!(redact_kept("USER", &kept, false), kept);
        }
        let list = "(a = 'the 'x', y' bearer_token = 'dummy1')";
        assert!(!redact_kept_list("INTEGRATION", "A", list).contains("dummy"));
        for body in [
            "token = 'it's' or token = 'd'",
            "case when token = 'it's' then 'n' when token = 'keep' then 'y' end",
            "token in ('it's', 'O'B') and token = 'd'",
        ] {
            let text = format!("as (token string) returns string -> {body}");
            assert_eq!(redact_kept("MASKING POLICY", &text, false), text);
        }
        for title in ["(beta token: ask Bob)", "(the token 'x')", "(token)"] {
            assert_eq!(redact_kept_list("STREAMLIT", "TITLE", title), title);
        }
    }

    /// Each takes time by its length, not by its square.
    #[test]
    fn long_texts() {
        let many = |n: usize, part: &str| part.repeat(n);
        let stream = format!(
            "create stream s on table t{}",
            many(50_000, " password = 'x'")
        );
        assert_eq!(redact_clauses_of(&stream).matches(HIDDEN).count(), 50_000);
        let policy = format!(
            "create masking policy p as (v string) returns string -> v token = 'x'{}",
            many(50_000, " b = (1)")
        );
        assert_eq!(redact_clauses_of(&policy).matches(HIDDEN).count(), 1);
        let user = format!("foo{} password = 'x'", many(50_000, " a = 'it's'"));
        assert_eq!(redact_kept("USER", &user, false).matches(HIDDEN).count(), 1);
        let open = format!("create user u {} password = 'x'", many(50_000, "("));
        assert_eq!(redact_clauses_of(&open).matches(HIDDEN).count(), 1);
    }

    #[test]
    fn letters_of_more_than_one_byte() {
        masks(
            "create user ü é = 'ß' password = ~ ñ = 'ł'",
            "create user ü é = 'ß' password = # ñ = 'ł'",
        );
        let kept = redact_kept("USER", "é = 'l'été' password = 'ß'ü' ñ = 'ł'", false);
        assert_eq!(kept, format!("é = 'l'été' password = {HIDDEN} ñ = 'ł'"));
    }
}
