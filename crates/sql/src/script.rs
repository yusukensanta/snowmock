//! Blocks of Snowflake Scripting: turns the text of one into a tree
//! ([ADR 0015](../../../docs/adr/0015-snowflake-scripting.md)).
//!
//! sqlparser reads only a part of the language and drops the text of the
//! statements in a block, so the block is read here from its tokens. The words that
//! shape it are known here; everything else is a statement or an expression, a
//! [`Fragment`] of the text in which each variable is a `?`.
//!
//! The syntax of all of it is checked here, before anything runs. Names aren't.

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult, SfType};
use sqlparser::ast::{Expr, Query, SelectItem, SetExpr, Statement, Visit, Visitor};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

use crate::placeholder::Placeholder;
use crate::{limits, types};

/// How deep blocks and branches can be in each other.
const DEEPEST: usize = 100;

/// A place in the block's text: a line from 1, and a position in it from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    /// The line.
    pub line: u64,
    /// The position in it.
    pub position: u64,
}

impl From<Location> for Place {
    fn from(at: Location) -> Self {
        Self {
            line: at.line,
            position: at.column.saturating_sub(1),
        }
    }
}

/// The name of a variable where a [`Fragment`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// Canonical name.
    pub name: String,
    /// Where it is in the block.
    pub place: Place,
    /// Whether it stands where only a plain number can: `LIMIT :n`.
    pub is_count: bool,
    /// The byte of the fragment's text where its `?` is.
    at: usize,
    /// The bytes that the name took, which the `?` and blanks fill.
    length: usize,
}

/// A statement or an expression in a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    /// The text. A `?` with blanks behind it stands for each variable, so that
    /// everything else keeps its place.
    pub text: String,
    /// The variables, in the order of the `?`.
    pub names: Vec<Reference>,
    /// The session variables (`$name`) that an expression reads.
    pub session: Vec<(String, Placeholder)>,
    /// Where it starts.
    pub place: Place,
    /// Whether an expression has a query in it.
    pub has_query: bool,
    /// An expression that needs no engine if its variables have the right types.
    pub simple: Option<Simple>,
}

/// An expression of variables, constants and a few operators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Simple {
    /// A variable, by its place in [`Fragment::names`].
    Name(usize),
    /// A whole number.
    Number(i128),
    /// A string.
    Text(String),
    /// `TRUE` and `FALSE`
    Boolean(bool),
    /// `NOT …`
    Not(Box<Simple>),
    /// `… IS NULL`, or `IS NOT NULL` (`true`).
    IsNull(Box<Simple>, bool),
    /// Two of them with an operator between.
    Two(Box<Simple>, Operator, Box<Simple>),
}

/// The operators of a [`Simple`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Operator {
    Eq,
    NotEq,
    Less,
    LessEq,
    Greater,
    GreaterEq,
    And,
    Or,
    Plus,
    Minus,
    Times,
    Concat,
}

/// The longest text of a [`Simple`].
const SIMPLE: usize = 1000;

/// Reads `text`, an expression whose names are a `?` each.
fn simple(text: &str) -> Option<Simple> {
    if text.len() > SIMPLE {
        return None;
    }
    let expr = limits::parse_expr(text).ok()?;
    let mut names = 0;
    simple_of(&expr, &mut names)
}

/// The names have to be met in the order of the text.
fn simple_of(expr: &Expr, names: &mut usize) -> Option<Simple> {
    use sqlparser::ast::{BinaryOperator, UnaryOperator, Value};
    let boxed = |simple| Some(Box::new(simple));
    Some(match expr {
        Expr::Nested(inner) => simple_of(inner, names)?,
        Expr::Value(value) => match &value.value {
            Value::Placeholder(text) if text == "?" => {
                *names += 1;
                Simple::Name(*names - 1)
            }
            Value::Number(text, false) if text.bytes().all(|b| b.is_ascii_digit()) => {
                // Longer ones are the engine's.
                (text.len() < 30).then(|| text.parse().ok().map(Simple::Number))??
            }
            Value::SingleQuotedString(text) => Simple::Text(text.clone()),
            Value::Boolean(yes) => Simple::Boolean(*yes),
            _ => return None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Simple::Not(simple_of(expr, names).and_then(boxed)?),
        Expr::IsNull(inner) => Simple::IsNull(simple_of(inner, names).and_then(boxed)?, false),
        Expr::IsNotNull(inner) => Simple::IsNull(simple_of(inner, names).and_then(boxed)?, true),
        Expr::BinaryOp { left, op, right } => {
            let op = match op {
                BinaryOperator::Eq => Operator::Eq,
                BinaryOperator::NotEq => Operator::NotEq,
                BinaryOperator::Lt => Operator::Less,
                BinaryOperator::LtEq => Operator::LessEq,
                BinaryOperator::Gt => Operator::Greater,
                BinaryOperator::GtEq => Operator::GreaterEq,
                BinaryOperator::And => Operator::And,
                BinaryOperator::Or => Operator::Or,
                BinaryOperator::Plus => Operator::Plus,
                BinaryOperator::Minus => Operator::Minus,
                BinaryOperator::Multiply => Operator::Times,
                BinaryOperator::StringConcat => Operator::Concat,
                _ => return None,
            };
            let left = simple_of(left, names).and_then(boxed)?;
            Simple::Two(left, op, simple_of(right, names).and_then(boxed)?)
        }
        _ => return None,
    })
}

impl Fragment {
    /// The variable that this expression is, if it is nothing else.
    #[must_use]
    pub fn variable(&self) -> Option<&Reference> {
        match self.names.as_slice() {
            [one] if self.text.trim() == "?" => Some(one),
            _ => None,
        }
    }

    /// Whether a statement has a query in it.
    #[must_use]
    pub fn has_select(&self) -> bool {
        Reader::new(&self.text)
            .is_ok_and(|reader| (0..reader.tokens.len()).any(|at| reader.is(at, "SELECT")))
    }

    /// The text with `values`, each a text of SQL, in place of the variables.
    #[must_use]
    pub fn with(&self, values: &[String]) -> String {
        let mut text = String::new();
        let mut from = 0;
        for (name, value) in self.names.iter().zip(values) {
            text.push_str(self.text.get(from..name.at).unwrap_or_default());
            text.push_str(value);
            from = name.at + name.length;
        }
        text.push_str(self.text.get(from..).unwrap_or_default());
        text
    }
}

/// A variable that a block declares.
#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    /// Canonical name.
    pub name: String,
    /// Where it is declared.
    pub place: Place,
    /// Its type; `None` where the value tells it.
    pub ty: Option<SfType>,
    /// Whether the type was missing, and is that of the value.
    pub is_inferred: bool,
    /// Its first value.
    pub value: Option<Fragment>,
}

/// What a block declares.
#[derive(Debug, Clone, PartialEq)]
pub enum Declared {
    /// A variable.
    Variable(Declaration),
    /// An exception.
    Exception(ExceptionDeclaration),
}

/// `<name> EXCEPTION [(<number>, '<message>')]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExceptionDeclaration {
    /// Canonical name.
    pub name: String,
    /// Where it is declared.
    pub place: Place,
    /// Its `SQLCODE`.
    pub number: i64,
    /// Its `SQLERRM`.
    pub message: Option<String>,
}

/// `WHEN <exception> [OR …] [EXIT | CONTINUE] THEN …`
#[derive(Debug, Clone, PartialEq)]
pub struct Handler {
    /// The exceptions that it takes; none for `OTHER`, which takes all.
    pub names: Vec<Reference>,
    /// Whether the block goes on after the statement that failed.
    pub goes_on: bool,
    /// What it does.
    pub steps: Vec<Step>,
}

/// One statement of a block.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// `LET x [<type>] [:= <expression>]`, or an exception.
    Let(Declared),
    /// `RAISE [<exception>]`
    Raise {
        /// The exception; `None` for the one that a handler has.
        name: Option<Reference>,
        /// Where the statement is.
        place: Place,
    },
    /// `FOR i IN [REVERSE] <from> TO <to> DO … END FOR [<label>]`
    For {
        /// The variable, which nothing can be assigned to.
        name: String,
        /// Whether it counts down.
        reverse: bool,
        /// The lower bound.
        from: Fragment,
        /// The upper one.
        to: Fragment,
        /// What runs for each number.
        steps: Vec<Step>,
        /// What a `BREAK` or `CONTINUE` can name.
        label: Option<String>,
        /// Where the statement is.
        place: Place,
    },
    /// `WHILE (…) DO … END WHILE`, `REPEAT … UNTIL (…) END REPEAT` and
    /// `LOOP … END LOOP`, each with a label if it has one.
    Loop {
        /// What has to be true before each round.
        condition: Option<Fragment>,
        /// What runs.
        steps: Vec<Step>,
        /// What ends it after a round.
        until: Option<Fragment>,
        /// As in a `FOR`.
        label: Option<String>,
    },
    /// `BREAK [<label>]` and `CONTINUE [<label>]`
    Leave {
        /// Which loop; `None` for the innermost.
        label: Option<String>,
        /// Whether its next round is next.
        goes_on: bool,
        /// Where the statement is.
        place: Place,
    },
    /// `x := <expression>`
    Assign {
        /// Where the `:=` is.
        place: Place,
        /// The variable.
        to: Reference,
        /// Its new value.
        value: Fragment,
    },
    /// `RETURN [<expression>]`
    Return(Option<Fragment>),
    /// `NULL`
    Nothing,
    /// `IF (…) THEN … ELSEIF (…) THEN … ELSE … END IF`, and a `CASE` without an
    /// operand.
    If {
        /// The conditions with what each guards.
        branches: Vec<(Fragment, Vec<Step>)>,
        /// What runs if none is true.
        otherwise: Vec<Step>,
    },
    /// `CASE (<expression>) WHEN <value> THEN … ELSE … END [CASE]`
    Case {
        /// What is compared.
        operand: Fragment,
        /// The values with what each guards.
        branches: Vec<(Fragment, Vec<Step>)>,
        /// What runs if none is equal.
        otherwise: Vec<Step>,
    },
    /// `[DECLARE …] BEGIN … END`
    Block(Block),
    /// `EXECUTE IMMEDIATE <expression> [USING (…)]`
    Execute {
        /// What gives the statement's text.
        text: Fragment,
        /// The variables that are its binds.
        using: Vec<Reference>,
        /// Where the statement is.
        place: Place,
    },
    /// Any other statement, with the variables after `INTO`.
    Sql {
        /// The statement, without its `INTO`.
        statement: Fragment,
        /// Where a `SELECT … INTO` puts its row; else empty.
        into: Vec<Reference>,
    },
}

/// `[DECLARE …] BEGIN … [EXCEPTION …] END`
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// What is before the `BEGIN`.
    pub declared: Vec<Declared>,
    /// The statements.
    pub steps: Vec<Step>,
    /// The handlers after `EXCEPTION`.
    pub handlers: Vec<Handler>,
}

/// Whether `sql` is a block. `BEGIN` alone, or before `TRANSACTION`, `WORK` or
/// `NAME`, opens a transaction.
#[must_use]
pub fn is_block(sql: &str) -> bool {
    match crate::stage::first_word(sql).as_deref() {
        Some("DECLARE") => true,
        Some("BEGIN") => {
            let Ok(reader) = Reader::new(sql) else {
                return true;
            };
            let next = reader.tokens.get(1).map(|t| &t.token);
            !matches!(next, None | Some(Token::SemiColon))
                && !["TRANSACTION", "WORK", "NAME"]
                    .iter()
                    .any(|w| reader.is(1, w))
        }
        _ => false,
    }
}

/// Reads the block that `sql` is.
///
/// # Errors
/// - `001003` / `42000` for wrong syntax anywhere in it.
/// - `000008` / `0A000` for more behind it.
/// - `SNOWMOCK-0001` for a part of the language that snowmock doesn't have, and for
///   a statement in it that snowmock doesn't.
pub fn block(sql: &str) -> SfResult<Block> {
    crate::lexical::check(sql)?;
    let mut reader = Reader::new(sql)?;
    let block = reader.block(0)?;
    while reader.is_token(reader.at, &Token::SemiColon) {
        reader.at += 1;
    }
    if reader.at < reader.tokens.len() {
        return Err(SfError::new(
            "000008",
            "0A000",
            "Actual statement count 2 did not match the desired statement count 1.",
        ));
    }
    Ok(block)
}

fn not_yet(what: &str) -> SfError {
    SfError::not_supported(format!("{what} in a block of Snowflake Scripting"))
}

/// What an expression is put behind to be parsed.
const BEFORE: &str = "SELECT (";

/// One token, with the bytes that it takes.
struct Piece {
    token: Token,
    place: Place,
    start: usize,
    end: usize,
}

struct Reader<'a> {
    sql: &'a str,
    /// Without blanks and comments.
    tokens: Vec<Piece>,
    at: usize,
}

/// The words that start a statement of the language which isn't here yet.
const MISSING: [&str; 7] = ["OPEN", "FETCH", "CLOSE", "CANCEL", "AWAIT", "ASYNC", "CALL"];

/// The words that can stand right before a variable (`RETURN:x`), and are no name of a
/// column with a path behind it.
const NO_VALUES: [&str; 30] = [
    "ALL",
    "AND",
    "AS",
    "BETWEEN",
    "BY",
    "CASE",
    "DISTINCT",
    "ELSE",
    "ELSEIF",
    "FROM",
    "HAVING",
    "IMMEDIATE",
    "IN",
    "INTO",
    "IS",
    "LIKE",
    "LIMIT",
    "NOT",
    "OFFSET",
    "ON",
    "OR",
    "QUALIFY",
    "RETURN",
    "SELECT",
    "SET",
    "THEN",
    "TO",
    "USING",
    "WHEN",
    "WHERE",
];

/// What starts a statement that takes binds; in others the values are written.
const BINDS: [&str; 7] = [
    "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE",
];

impl<'a> Reader<'a> {
    fn new(sql: &'a str) -> SfResult<Self> {
        let all = Tokenizer::new(&SnowflakeDialect {}, sql)
            .tokenize_with_location()
            .map_err(|e| {
                SfError::new(
                    "001003",
                    "42000",
                    format!("SQL compilation error:\nsyntax error: {e}"),
                )
            })?;
        let mut tokens: Vec<Piece> = Vec::new();
        let mut chars = sql.char_indices();
        let (mut line, mut column, mut byte) = (1, 1, 0);
        for t in all {
            // Tokens are in the order of the text.
            while (line, column) < (t.span.start.line, t.span.start.column) {
                let Some((at, c)) = chars.next() else { break };
                (line, column) = if c == '\n' {
                    (line + 1, 1)
                } else {
                    (line, column + 1)
                };
                byte = at + c.len_utf8();
            }
            if let Some(last) = tokens.last_mut()
                && last.end == usize::MAX
            {
                last.end = byte;
            }
            if !matches!(t.token, Token::Whitespace(_) | Token::EOF) {
                tokens.push(Piece {
                    token: t.token,
                    place: t.span.start.into(),
                    start: byte,
                    end: usize::MAX,
                });
            }
        }
        if let Some(last) = tokens.last_mut()
            && last.end == usize::MAX
        {
            last.end = sql.len();
        }
        Ok(Self { sql, tokens, at: 0 })
    }

    fn is(&self, at: usize, word: &str) -> bool {
        matches!(self.tokens.get(at).map(|t| &t.token),
            Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    }

    fn is_token(&self, at: usize, token: &Token) -> bool {
        self.tokens.get(at).is_some_and(|t| t.token == *token)
    }

    /// `001003` for the token at `at`, or for the end.
    fn unexpected(&self, at: usize) -> SfError {
        let (place, found) = match self.tokens.get(at) {
            Some(t) => (t.place, t.token.to_string()),
            None => (self.end(), "<EOF>".to_string()),
        };
        SfError::new(
            "001003",
            "42000",
            format!(
                "SQL compilation error:\nsyntax error line {} at position {} unexpected '{found}'.",
                place.line, place.position
            ),
        )
    }

    /// The place after the last token.
    fn end(&self) -> Place {
        let end = self.tokens.last().map_or(0, |t| t.end);
        let before = self.sql.get(..end).unwrap_or_default();
        let number = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        Place {
            line: number(before.matches('\n').count() + 1),
            position: number(before.chars().rev().take_while(|c| *c != '\n').count()),
        }
    }

    fn place(&self, at: usize) -> Place {
        self.tokens.get(at).map_or_else(|| self.end(), |t| t.place)
    }

    fn word(&mut self, word: &str) -> SfResult<()> {
        if !self.is(self.at, word) {
            return Err(self.unexpected(self.at));
        }
        self.at += 1;
        Ok(())
    }

    fn token(&mut self, token: &Token) -> SfResult<()> {
        if !self.is_token(self.at, token) {
            return Err(self.unexpected(self.at));
        }
        self.at += 1;
        Ok(())
    }

    /// The name at `at`, which can also be a word of the language.
    fn name(&self, at: usize) -> SfResult<String> {
        match self.tokens.get(at).map(|t| &t.token) {
            Some(Token::Word(w)) if w.quote_style.is_none() => {
                Ok(snowmock_core::Ident::normalize(&w.value)
                    .as_str()
                    .to_string())
            }
            Some(Token::Word(w)) if w.quote_style == Some('"') => Ok(w.value.clone()),
            _ => Err(self.unexpected(at)),
        }
    }

    /// The first token from `from` on for which `stops` is true, outside brackets and
    /// `CASE … END`; else the end.
    fn find(&self, from: usize, stops: &dyn Fn(usize) -> bool) -> usize {
        let (mut depth, mut cases) = (0usize, 0usize);
        for (at, piece) in self.tokens.iter().enumerate().skip(from) {
            if depth == 0 && cases == 0 && stops(at) {
                return at;
            }
            match &piece.token {
                Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
                Token::RParen | Token::RBracket | Token::RBrace => depth = depth.saturating_sub(1),
                Token::SemiColon => return at,
                Token::Word(w) if w.quote_style.is_none() && depth == 0 => match w.keyword {
                    Keyword::CASE => cases += 1,
                    Keyword::END => cases = cases.saturating_sub(1),
                    _ => {}
                },
                _ => {}
            }
        }
        self.tokens.len()
    }

    /// The end of the statement or expression from `from` on: its `;`, which has to
    /// be there.
    fn semicolon(&self, from: usize) -> SfResult<usize> {
        let end = self.find(from, &|_| false);
        if self.is_token(end, &Token::SemiColon) {
            Ok(end)
        } else {
            Err(self.unexpected(end))
        }
    }

    fn block(&mut self, depth: usize) -> SfResult<Block> {
        if depth > DEEPEST {
            return Err(not_yet(&format!("more than {DEEPEST} levels")));
        }
        let mut declared = Vec::new();
        if self.is(self.at, "DECLARE") {
            self.at += 1;
            while !self.is(self.at, "BEGIN") || self.is_token(self.at + 1, &Token::Assignment) {
                declared.push(self.declared()?);
                self.token(&Token::SemiColon)?;
            }
            if declared.is_empty() {
                return Err(self.unexpected(self.at));
            }
        }
        self.word("BEGIN")?;
        let steps = self.steps(depth, &["EXCEPTION", "END"])?;
        let mut handlers = Vec::new();
        if self.is(self.at, "EXCEPTION") {
            self.at += 1;
            handlers = self.handlers(depth)?;
        }
        self.word("END")?;
        Ok(Block {
            declared,
            steps,
            handlers,
        })
    }

    fn handlers(&mut self, depth: usize) -> SfResult<Vec<Handler>> {
        let mut handlers: Vec<Handler> = Vec::new();
        let mut last = self.place(self.at);
        loop {
            if handlers
                .last()
                .is_some_and(|handler| handler.names.is_empty())
                && self.is(self.at, "WHEN")
            {
                return Err(SfError::new(
                    "092203",
                    "P0000",
                    format!(
                        "SQL compilation error: error line {} at position {}\nThe OTHER handler must be the last handler",
                        last.line, last.position
                    ),
                ));
            }
            last = self.place(self.at);
            self.word("WHEN")?;
            let mut names = Vec::new();
            if self.is(self.at, "OTHER") {
                self.at += 1;
            } else {
                loop {
                    names.push(self.reference(self.at)?);
                    self.at += 1;
                    if !self.is(self.at, "OR") {
                        break;
                    }
                    self.at += 1;
                }
            }
            let goes_on = self.is(self.at, "CONTINUE");
            if goes_on || self.is(self.at, "EXIT") {
                self.at += 1;
            }
            self.word("THEN")?;
            let steps = self.steps(depth + 1, &["WHEN", "END"])?;
            handlers.push(Handler {
                names,
                goes_on,
                steps,
            });
            if self.is(self.at, "END") {
                return Ok(handlers);
            }
        }
    }

    /// `<name> EXCEPTION [(<number>, '<message>')]`, or a variable.
    fn declared(&mut self) -> SfResult<Declared> {
        let start = self.at;
        if !self.is(start + 1, "EXCEPTION") {
            return self.declaration().map(Declared::Variable);
        }
        let mut exception = ExceptionDeclaration {
            name: self.name(start)?,
            place: self.place(start),
            number: -20_000,
            message: None,
        };
        self.at = start + 2;
        if self.is_token(self.at, &Token::LParen) {
            self.at += 1;
            let minus = self.is_token(self.at, &Token::Minus);
            self.at += usize::from(minus);
            let Some(Token::Number(number, _)) = self.tokens.get(self.at).map(|t| &t.token) else {
                return Err(self.unexpected(self.at));
            };
            let Ok(number) = number.parse::<i64>() else {
                return Err(self.unexpected(self.at));
            };
            let number = if minus { -number } else { number };
            self.at += 1;
            self.token(&Token::Comma)?;
            exception.message = match self.tokens.get(self.at).map(|t| &t.token) {
                Some(Token::SingleQuotedString(text)) => Some(text.clone()),
                Some(Token::DollarQuotedString(text)) => Some(text.value.clone()),
                _ => return Err(self.unexpected(self.at)),
            };
            self.at += 1;
            self.token(&Token::RParen)?;
            // The bounds don't belong to it, whatever the message says (recorded).
            if !(-20_998..=-20_001).contains(&number) {
                return Err(SfError::new(
                    "092207",
                    "P0000",
                    format!(
                        "SQL compilation error: error line {} at position {}\n Invalid error code '{}'. Must be between -20,999 and -20,000",
                        exception.place.line,
                        exception.place.position,
                        grouped(number)
                    ),
                ));
            }
            exception.number = number;
        }
        Ok(Declared::Exception(exception))
    }

    /// `<name> [<type>] [{ := | DEFAULT } <expression>]`
    fn declaration(&mut self) -> SfResult<Declaration> {
        let start = self.at;
        let name = self.name(start)?;
        let end = self.semicolon(start)?;
        let assigns = |at: usize| self.is_token(at, &Token::Assignment) || self.is(at, "DEFAULT");
        let value_at = self.find(start + 1, &assigns).min(end);
        for (word, what) in [("CURSOR", "a cursor"), ("RESULTSET", "a RESULTSET")] {
            if self.is(start + 1, word) {
                return Err(not_yet(what));
            }
        }
        let ty = if value_at == start + 1 {
            None
        } else {
            let text = self.slice(start + 1, value_at);
            let sql = format!("CAST(NULL AS {text})");
            let Ok(Expr::Cast { data_type, .. }) = limits::parse_expr(&sql) else {
                return Err(self.unexpected((start + 2).min(value_at)));
            };
            Some(types::sf_type(&data_type.to_string())?)
        };
        let value = if value_at < end {
            Some(self.expression(value_at + 1, end)?)
        } else {
            None
        };
        let place = self.place(start);
        self.at = end;
        Ok(Declaration {
            name,
            place,
            ty,
            is_inferred: false,
            value,
        })
    }

    /// The statements up to one of the words `until`; at least one.
    fn steps(&mut self, depth: usize, until: &[&str]) -> SfResult<Vec<Step>> {
        let mut steps = Vec::new();
        loop {
            let ends = until.iter().any(|word| self.is(self.at, word))
                && !self.is_token(self.at + 1, &Token::Assignment);
            if ends && !steps.is_empty() {
                return Ok(steps);
            }
            if ends || self.at >= self.tokens.len() {
                return Err(self.unexpected(self.at));
            }
            steps.push(self.step(depth)?);
            self.token(&Token::SemiColon)?;
        }
    }

    fn step(&mut self, depth: usize) -> SfResult<Step> {
        if depth > DEEPEST {
            return Err(not_yet(&format!("more than {DEEPEST} levels")));
        }
        let start = self.at;
        let colon = usize::from(self.is_token(start, &Token::Colon));
        if self.is_token(start + colon + 1, &Token::Assignment) {
            let to = self.reference(start + colon)?;
            let end = self.semicolon(start)?;
            let value = self.expression(start + colon + 2, end)?;
            self.at = end;
            return Ok(Step::Assign {
                place: self.place(start + colon + 1),
                to,
                value,
            });
        }
        if self.is(start, "LET") {
            self.at += 1;
            return self.declared().map(Step::Let);
        }
        if self.is(start, "RETURN") {
            let end = self.semicolon(start)?;
            self.at = end;
            if self.is(start + 1, "TABLE") {
                return Err(not_yet("RETURN TABLE(…)"));
            }
            let value = (end > start + 1).then(|| self.expression(start + 1, end));
            return Ok(Step::Return(value.transpose()?));
        }
        if self.is(start, "RAISE") {
            let end = self.semicolon(start)?;
            self.at = end;
            if end > start + 2 {
                return Err(self.unexpected(start + 2));
            }
            let name = (end > start + 1).then(|| self.reference(start + 1));
            return Ok(Step::Raise {
                name: name.transpose()?,
                place: self.place(start),
            });
        }
        if self.is(start, "NULL") {
            self.at += 1;
            return Ok(Step::Nothing);
        }
        if self.is(start, "IF") {
            return self.branches_of_if(depth);
        }
        if self.is(start, "CASE") {
            return self.case(depth);
        }
        let transaction = self.is(start, "BEGIN") && self.is(start + 1, "TRANSACTION");
        if self.is(start, "DECLARE") || self.is(start, "BEGIN") && !transaction {
            return self.block(depth + 1).map(Step::Block);
        }
        if self.is(start, "EXECUTE") && self.is(start + 1, "IMMEDIATE") {
            return self.execute();
        }
        if self.is(start, "FOR") {
            return self.for_loop(depth);
        }
        if ["WHILE", "REPEAT", "LOOP"]
            .iter()
            .any(|word| self.is(start, word))
        {
            return self.other_loop(depth);
        }
        let goes_on = self.is(start, "CONTINUE") || self.is(start, "ITERATE");
        if goes_on || self.is(start, "BREAK") || self.is(start, "EXIT") {
            self.at += 1;
            return Ok(Step::Leave {
                label: self.label()?,
                goes_on,
                place: self.place(start),
            });
        }
        if let Some(word) = MISSING.iter().find(|word| self.is(start, word)) {
            return Err(not_yet(word));
        }
        self.sql()
    }

    /// The name before the `;`, if there is one.
    fn label(&mut self) -> SfResult<Option<String>> {
        if self.is_token(self.at, &Token::SemiColon) {
            return Ok(None);
        }
        let name = self.name(self.at)?;
        self.at += 1;
        Ok(Some(name))
    }

    /// `{ DO | LOOP } … END { <word> | LOOP } [<label>]`
    fn body(&mut self, depth: usize, word: &str) -> SfResult<(Vec<Step>, Option<String>)> {
        let end = if self.is(self.at, "LOOP") {
            "LOOP"
        } else {
            word
        };
        if end == word {
            self.word("DO")?;
        } else {
            self.at += 1;
        }
        let steps = self.steps(depth + 1, &["END"])?;
        self.word("END")?;
        self.word(end)?;
        Ok((steps, self.label()?))
    }

    fn for_loop(&mut self, depth: usize) -> SfResult<Step> {
        let start = self.at;
        let name = self.name(start + 1)?;
        self.at += 2;
        self.word("IN")?;
        let reverse = self.is(self.at, "REVERSE");
        self.at += usize::from(reverse);
        let starts = |at: usize| self.is(at, "DO") || self.is(at, "LOOP");
        let end = self.find(self.at, &starts);
        if !starts(end) {
            return Err(self.unexpected(end));
        }
        let to_at = self.find(self.at, &|at| self.is(at, "TO")).min(end);
        if to_at == end {
            return Err(not_yet("FOR over a cursor or a RESULTSET"));
        }
        let from = self.expression(self.at, to_at)?;
        let to = self.expression(to_at + 1, end)?;
        self.at = end;
        let (steps, label) = self.body(depth, "FOR")?;
        Ok(Step::For {
            name,
            reverse,
            from,
            to,
            steps,
            label,
            place: self.place(start),
        })
    }

    fn other_loop(&mut self, depth: usize) -> SfResult<Step> {
        let start = self.at;
        if self.is(start, "LOOP") {
            let (steps, label) = self.body(depth, "")?;
            return Ok(Step::Loop {
                condition: None,
                steps,
                until: None,
                label,
            });
        }
        self.at += 1;
        if self.is(start, "WHILE") {
            let condition = self.condition()?;
            let (steps, label) = self.body(depth, "WHILE")?;
            return Ok(Step::Loop {
                condition: Some(condition),
                steps,
                until: None,
                label,
            });
        }
        let steps = self.steps(depth + 1, &["UNTIL"])?;
        self.word("UNTIL")?;
        let until = self.condition()?;
        self.word("END")?;
        self.word("REPEAT")?;
        Ok(Step::Loop {
            condition: None,
            steps,
            until: Some(until),
            label: self.label()?,
        })
    }

    /// `(<expression>)`
    fn condition(&mut self) -> SfResult<Fragment> {
        let start = self.at;
        if !self.is_token(start, &Token::LParen) {
            return Err(self.unexpected(start));
        }
        let end = self.find(start + 1, &|at| self.is_token(at, &Token::RParen));
        if !self.is_token(end, &Token::RParen) {
            return Err(self.unexpected(end));
        }
        self.at = end + 1;
        self.expression(start + 1, end)
    }

    fn branches_of_if(&mut self, depth: usize) -> SfResult<Step> {
        let (mut branches, mut otherwise) = (Vec::new(), Vec::new());
        self.word("IF")?;
        loop {
            let condition = self.condition()?;
            self.word("THEN")?;
            let steps = self.steps(depth + 1, &["ELSEIF", "ELSE", "END"])?;
            branches.push((condition, steps));
            if !self.is(self.at, "ELSEIF") {
                break;
            }
            self.at += 1;
        }
        if self.is(self.at, "ELSE") {
            self.at += 1;
            otherwise = self.steps(depth + 1, &["END"])?;
        }
        self.word("END")?;
        self.word("IF")?;
        Ok(Step::If {
            branches,
            otherwise,
        })
    }

    fn case(&mut self, depth: usize) -> SfResult<Step> {
        self.word("CASE")?;
        let until = |from: usize, word: &str| {
            let end = self.find(from, &|at| self.is(at, word));
            if self.is(end, word) {
                Ok(end)
            } else {
                Err(self.unexpected(end))
            }
        };
        let when = until(self.at, "WHEN")?;
        let operand = if when > self.at {
            Some(self.expression(self.at, when)?)
        } else {
            None
        };
        self.at = when;
        let (mut branches, mut otherwise) = (Vec::new(), Vec::new());
        while self.is(self.at, "WHEN") {
            let then = self.find(self.at + 1, &|at| self.is(at, "THEN"));
            if !self.is(then, "THEN") {
                return Err(self.unexpected(then));
            }
            let value = self.expression(self.at + 1, then)?;
            self.at = then + 1;
            let steps = self.steps(depth + 1, &["WHEN", "ELSE", "END"])?;
            branches.push((value, steps));
        }
        if self.is(self.at, "ELSE") {
            self.at += 1;
            otherwise = self.steps(depth + 1, &["END"])?;
        }
        self.word("END")?;
        if self.is(self.at, "CASE") {
            self.at += 1;
        }
        Ok(match operand {
            None => Step::If {
                branches,
                otherwise,
            },
            Some(operand) => Step::Case {
                operand,
                branches,
                otherwise,
            },
        })
    }

    fn execute(&mut self) -> SfResult<Step> {
        let start = self.at;
        let end = self.semicolon(start)?;
        if self.is(start + 2, "FROM") {
            return Err(SfError::not_supported("EXECUTE IMMEDIATE FROM"));
        }
        let using_at = self.find(start + 2, &|at| self.is(at, "USING")).min(end);
        let text = self.expression(start + 2, using_at)?;
        let mut using = Vec::new();
        if using_at < end {
            self.at = using_at + 1;
            self.token(&Token::LParen)?;
            loop {
                self.at += usize::from(self.is_token(self.at, &Token::Colon));
                using.push(self.reference(self.at)?);
                self.at += 1;
                if !self.is_token(self.at, &Token::Comma) {
                    break;
                }
                self.at += 1;
            }
            self.token(&Token::RParen)?;
            if self.at < end {
                return Err(self.unexpected(self.at));
            }
        }
        self.at = end;
        Ok(Step::Execute {
            text,
            using,
            place: self.place(start),
        })
    }

    /// The variable that the token at `at` names, with its place alone.
    fn reference(&self, at: usize) -> SfResult<Reference> {
        Ok(Reference {
            name: self.name(at)?,
            place: self.place(at),
            is_count: false,
            at: 0,
            length: 0,
        })
    }

    /// The text of the tokens from `from` to `to`.
    fn slice(&self, from: usize, to: usize) -> &'a str {
        let (Some(first), Some(last)) = (self.tokens.get(from), self.tokens.get(to.max(1) - 1))
        else {
            return "";
        };
        self.sql.get(first.start..last.end).unwrap_or_default()
    }

    /// Whether the token at `at` is the colon of a variable (`:x`): one that opens a
    /// path has a value right before it.
    fn is_bind(&self, at: usize) -> bool {
        self.is_token(at, &Token::Colon)
            && self.tokens.get(at + 1).is_some_and(|next| {
                next.start == self.tokens[at].end && matches!(next.token, Token::Word(_))
            })
            && !at.checked_sub(1).is_some_and(|before| {
                let is_name = matches!(self.tokens[before].token, Token::Word(_))
                    && !NO_VALUES.iter().any(|word| self.is(before, word));
                let ends_a_value = matches!(
                    self.tokens[before].token,
                    Token::Placeholder(_)
                        | Token::RParen
                        | Token::RBracket
                        | Token::RBrace
                        | Token::SingleQuotedString(_)
                );
                self.tokens[before].end == self.tokens[at].start && (is_name || ends_a_value)
            })
    }

    /// The tokens from `from` to `to`, with a `?` for each `:x`.
    fn fragment(&self, from: usize, to: usize) -> SfResult<Fragment> {
        let start = self.tokens.get(from).map_or(self.sql.len(), |t| t.start);
        let mut fragment = Fragment {
            text: self.slice(from, to).to_string(),
            names: Vec::new(),
            session: Vec::new(),
            place: self.place(from),
            has_query: false,
            simple: None,
        };
        for at in from..to {
            if let Token::Placeholder(text) = &self.tokens[at].token
                && !text.starts_with('$')
            {
                return Err(unnamed(self.place(at)));
            }
            if self.is_bind(at) && at + 1 < to {
                let mut name = self.reference(at + 1)?;
                name.at = self.tokens[at].start - start;
                name.length = self.tokens[at + 1].end - self.tokens[at].start;
                name.is_count = at > from && {
                    let arrow = usize::from(self.is_token(at - 1, &Token::RArrow));
                    let before = (at - 1).saturating_sub(arrow);
                    let words: &[&str] = if arrow == 1 {
                        &["ROWCOUNT", "TIMELIMIT"]
                    } else {
                        &["LIMIT", "OFFSET", "FETCH", "FIRST", "NEXT", "TOP"]
                    };
                    words.iter().any(|word| self.is(before, word))
                };
                fragment.names.push(name);
            }
        }
        fragment.fill();
        Ok(fragment)
    }

    /// The expression that the tokens from `from` to `to` are.
    fn expression(&self, from: usize, to: usize) -> SfResult<Fragment> {
        if from >= to {
            return Err(self.unexpected(to));
        }
        let mut fragment = self.fragment(from, to)?;
        let sql = format!("{BEFORE}{}\n)", fragment.text);
        let mut statements = limits::parse(&sql)?;
        let (Some(Statement::Query(query)), true) = (statements.pop(), statements.is_empty())
        else {
            return Err(self.unexpected(from));
        };
        let mut expr = only_item(&query).ok_or_else(|| self.unexpected(from))?;
        crate::calls::date_parts_as_text(&mut expr);
        let mut names = Names::default();
        if Visit::visit(&expr, &mut names).is_break() {
            return Err(names
                .failure
                .unwrap_or_else(|| SfError::internal("names of an expression")));
        }
        let start = self.tokens[from].start;
        for (name, at) in names.found {
            // The first line has the words before the expression.
            let column = if at.line == 1 {
                at.column.saturating_sub(BEFORE.len() as u64)
            } else {
                at.column
            };
            let (line, first) = (fragment.place.line, fragment.place.position);
            let place = Place {
                line: line + at.line.saturating_sub(1),
                position: column.saturating_sub(1) + if at.line == 1 { first } else { 0 },
            };
            let Some(token) = self.tokens[from..to].iter().find(|t| t.place == place) else {
                return Err(SfError::internal("the place of a name in an expression"));
            };
            fragment.names.push(Reference {
                name,
                place,
                is_count: false,
                at: token.start - start,
                length: token.end - token.start,
            });
        }
        fragment.names.sort_by_key(|name| name.at);
        fragment.has_query = names.has_query;
        for t in &self.tokens[from..to] {
            if let Token::Placeholder(text) = &t.token
                && let Some(name) = text.strip_prefix('$')
            {
                let at = Placeholder {
                    text: text.clone(),
                    line: t.place.line,
                    position: t.place.position,
                };
                let name = snowmock_core::Ident::normalize(name).as_str().to_string();
                fragment.session.push((name, at));
            }
        }
        fragment.fill();
        fragment.simple = simple(&fragment.text);
        Ok(fragment)
    }

    /// A statement of SQL.
    fn sql(&mut self) -> SfResult<Step> {
        let start = self.at;
        let end = self.semicolon(start)?;
        if start == end {
            return Err(self.unexpected(start));
        }
        self.at = end;
        let queries = self.is(start, "SELECT") || self.is(start, "WITH");
        let into_at = if queries {
            self.find(start, &|at| self.is(at, "INTO")).min(end)
        } else {
            end
        };
        let mut statement = self.fragment(start, end)?;
        let mut into = Vec::new();
        if into_at < end {
            let mut at = into_at + 1;
            loop {
                at += usize::from(self.is_token(at, &Token::Colon));
                into.push(self.reference(at)?);
                at += 1;
                if !self.is_token(at, &Token::Comma) {
                    break;
                }
                at += 1;
            }
            // Snowflake counts the places in the statement without its `INTO`.
            let from = self.tokens[into_at].start - self.tokens[start].start;
            let to = self
                .tokens
                .get(at)
                .map_or(self.sql.len(), |t| t.start)
                .min(self.tokens[end].start)
                - self.tokens[start].start;
            let to = to.min(statement.text.len());
            statement.names.retain(|n| n.at < from || n.at >= to);
            for name in &mut statement.names {
                if name.at >= to {
                    name.at -= to - from;
                }
            }
            statement.text.replace_range(from..to, "");
            if let Some(values) = columns(&statement.text)
                && values != into.len()
            {
                return Err(into_mismatch(statement.place, values, into.len()));
            }
        }
        self.check(start, &statement)?;
        Ok(Step::Sql { statement, into })
    }

    /// Fails for a statement whose syntax is wrong, or that snowmock doesn't have.
    fn check(&self, start: usize, statement: &Fragment) -> SfResult<()> {
        if self.is(start, "SET")
            && let Some(name) = statement.names.first()
        {
            let at = self.tokens.iter().position(|t| {
                t.place.line == name.place.line && t.place.position + 1 == name.place.position
            });
            return Err(self.unexpected(at.unwrap_or(start)));
        }
        if self.is(start, "PUT") || self.is(start, "GET") {
            let file = if self.is(start, "PUT") {
                "PUT_FILES"
            } else {
                "GET_FILES"
            };
            return Err(SfError::new(
                "090236",
                "42601",
                format!("Stored procedure execution error: Unsupported statement type '{file}'."),
            ));
        }
        // Snowflake keeps the name in the table, and each INSERT fails (recorded).
        let default = statement.names.iter().find(|name| {
            let before = (start..self.at).find(|at| self.tokens[*at].place == name.place);
            before.is_some_and(|at| at > start + 1 && self.is(at - 2, "DEFAULT"))
        });
        if default.is_some() && (self.is(start, "CREATE") || self.is(start, "ALTER")) {
            return Err(not_yet("a variable as the DEFAULT of a column"));
        }
        // What stands for a name isn't one yet.
        let names = (start..self.at).any(|at| self.is(at, "IDENTIFIER"));
        let has_binds = !statement.names.is_empty();
        if names || has_binds && !BINDS.iter().any(|word| self.is(start, word)) {
            return Ok(());
        }
        match crate::compile(&statement.text) {
            Err(e) if e.code == "001003" || e.code.starts_with("SNOWMOCK") => Err(e),
            _ => Ok(()),
        }
    }
}

/// Whether `statement` makes a view whose query reads a variable, which can't be.
#[must_use]
pub fn is_view_of_variables(statement: &Fragment) -> bool {
    let Ok(reader) = Reader::new(&statement.text) else {
        return false;
    };
    let Some(query) = (0..reader.tokens.len()).find(|at| reader.is(*at, "AS")) else {
        return false;
    };
    reader.is(0, "CREATE")
        && (0..query).any(|at| reader.is(at, "VIEW"))
        && statement
            .names
            .iter()
            .any(|name| name.at > reader.tokens[query].start)
}

/// Whether `sql` is an `INSERT OVERWRITE`.
#[must_use]
pub fn overwrites(sql: &str) -> bool {
    Reader::new(sql).is_ok_and(|reader| reader.is(1, "OVERWRITE"))
}

/// Snowflake's error when a `SELECT … INTO` has `values` columns for `variables`.
#[must_use]
pub fn into_mismatch(place: Place, values: usize, variables: usize) -> SfError {
    SfError::new(
        "092216",
        "P0000",
        format!(
            "SQL compilation error: error line {} at position {}\n Number of SELECT values ({values}) does not match the number of INTO variables ({variables}).",
            place.line, place.position
        ),
    )
}

/// Whether `text` is a statement that takes binds.
#[must_use]
pub fn takes_binds(text: &str) -> bool {
    crate::stage::first_word(text).is_none_or(|word| BINDS.contains(&word.as_str()))
}

impl Fragment {
    /// Writes the `?` of the names.
    fn fill(&mut self) {
        for name in &self.names {
            let filled = format!("{:<1$}", "?", name.length);
            let end = name.at + name.length;
            if self.text.get(name.at..end).is_some() {
                self.text.replace_range(name.at..end, &filled);
            }
        }
    }
}

/// How many columns the query `sql` has, if that can be told without its tables.
fn columns(sql: &str) -> Option<usize> {
    let statements = limits::parse(sql).ok()?;
    let [Statement::Query(query)] = statements.as_slice() else {
        return None;
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let told = |item: &SelectItem| {
        matches!(
            item,
            SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. }
        )
    };
    let all = select.projection.iter().all(told);
    all.then_some(select.projection.len())
}

/// A number with a comma between each three digits.
fn grouped(number: i64) -> String {
    let digits = number.unsigned_abs().to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if number < 0 { format!("-{out}") } else { out }
}

/// Snowflake's error for a `?` in a block.
fn unnamed(place: Place) -> SfError {
    SfError::new(
        "092240",
        "P0000",
        format!(
            "SQL compilation error: error line {} at position {}\n Unexpected unnamed bind in SQL stored procedure.",
            place.line, place.position
        ),
    )
}

/// The one item of `SELECT (…)`.
fn only_item(query: &Query) -> Option<Expr> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let is_one = select.from.is_empty()
        && select.selection.is_none()
        && query.with.is_none()
        && query.order_by.is_none()
        && query.limit_clause.is_none();
    match select.projection.as_slice() {
        [SelectItem::UnnamedExpr(expr @ (Expr::Nested(_) | Expr::Subquery(_)))] if is_one => {
            Some(expr.clone())
        }
        _ => None,
    }
}

/// The names in an expression outside its queries.
#[derive(Default)]
struct Names {
    found: Vec<(String, Location)>,
    depth: usize,
    has_query: bool,
    failure: Option<SfError>,
}

impl Visitor for Names {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth += 1;
        self.has_query = true;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.depth > 0 {
            return ControlFlow::Continue(());
        }
        match expr {
            Expr::Identifier(id) => {
                self.found.push((crate::names::canon(id), id.span.start));
            }
            Expr::CompoundIdentifier(ids) => {
                self.failure = Some(match ids.first() {
                    Some(first) => {
                        let names: Vec<&str> = ids.iter().map(|id| id.value.as_str()).collect();
                        let _ = first;
                        not_yet(&format!("the name {}", names.join(".")))
                    }
                    None => SfError::internal("a name without parts"),
                });
                return ControlFlow::Break(());
            }
            Expr::Lambda(_) => {
                self.failure = Some(not_yet("a lambda in an expression"));
                return ControlFlow::Break(());
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}
