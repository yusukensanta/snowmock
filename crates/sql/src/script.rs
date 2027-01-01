//! Blocks of Snowflake Scripting: turns the text of one into a tree
//! ([ADR 0015](../../../docs/adr/0015-snowflake-scripting.md)).
//!
//! sqlparser reads only a part of the language and drops the text of the
//! statements in a block, so the block is read here from its tokens. The words that
//! shape it are known here; everything else is a statement or an expression, a
//! [`Fragment`] of the text in which each variable is a `?`.
//!
//! The syntax of all of it is checked here, before anything runs. Names aren't.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use crate::literals::Tokenizer;
use crate::walk::Visit;
use snowmock_core::{SfError, SfResult, SfType};
use sqlparser::ast::{Expr, Query, SelectItem, SetExpr, Statement, Visitor};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Location, Token};

use crate::block_body::{AsToken, block_body, block_end, opens_block};
use crate::names::ObjName;
use crate::placeholder::Placeholder;
use crate::{limits, types};

impl AsToken for Piece {
    fn token(&self) -> &Token {
        &self.token
    }
}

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
    /// The column behind it, if it is a row: `r.a`.
    pub field: Option<String>,
    /// The name as written, without the `:`.
    pub written: String,
    /// Whether it stands where only a plain number can: `LIMIT :n`.
    pub is_count: bool,
    /// Whether it counts rows, and if so whether those of an offset.
    pub offsets: Option<bool>,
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

impl Fragment {
    /// The variables that name a table that is read: `FROM TABLE(:t)`.
    #[must_use]
    pub fn table_names(&self) -> Vec<&Reference> {
        let is_table = |name: &&Reference| {
            let before = self.text.get(..name.at).unwrap_or_default().trim_end();
            let before = before.strip_suffix('(').unwrap_or_default().trim_end();
            let start = before.len().checked_sub("TABLE".len());
            start.is_some_and(|start| {
                before.as_bytes()[start..].eq_ignore_ascii_case(b"TABLE")
                    && crate::identifier_fn::is_table_of_a_name(&self.text, start, name.at)
            })
        };
        self.names.iter().filter(is_table).collect()
    }

    /// The first variable that stands in these bytes of the text, and the line
    /// and position in the text where it is written.
    #[must_use]
    pub fn variable_in(&self, bytes: &std::ops::Range<usize>) -> Option<(&Reference, Place)> {
        let name = self.names.iter().find(|name| bytes.contains(&name.at))?;
        let before = self.text.get(..name.at)?;
        let line = before.matches('\n').count() + 1;
        let start = before.rfind('\n').map_or(0, |at| at + 1);
        let position = before.get(start..)?.chars().count();
        let place = Place {
            line: line as u64,
            position: position as u64,
        };
        Some((name, place))
    }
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
    /// A `RESULTSET` or a cursor.
    Rows(RowsDeclaration),
}

/// `<name> RESULTSET [:= (<statement>)]` or `<name> CURSOR FOR …`
#[derive(Debug, Clone, PartialEq)]
pub struct RowsDeclaration {
    /// Canonical name.
    pub name: String,
    /// Where it is declared.
    pub place: Place,
    /// Where the rows come from.
    pub source: RowsSource,
}

/// Where the rows of a [`RowsDeclaration`] come from.
#[derive(Debug, Clone, PartialEq)]
pub enum RowsSource {
    /// A `RESULTSET` without a first value.
    Nothing,
    /// A `RESULTSET` with one: a [`Step::Sql`] or [`Step::Execute`].
    Statement(Box<Step>),
    /// A cursor for a query, which runs when it is opened.
    Query {
        /// The query. Its `?` are for the `USING` of the `OPEN`.
        text: String,
        /// The first variable in it, which has no value there.
        variable: Option<String>,
    },
    /// A cursor for a `RESULTSET`.
    Of(Reference),
}

impl RowsSource {
    /// Whether it is one of a cursor.
    #[must_use]
    pub fn is_cursor(&self) -> bool {
        matches!(self, Self::Query { .. } | Self::Of(_))
    }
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
    /// `FOR r IN <cursor or RESULTSET> DO … END FOR [<label>]`
    ForRows {
        /// The row.
        name: String,
        /// What is walked over.
        over: Reference,
        /// What runs for each row.
        steps: Vec<Step>,
        /// As in a `FOR`.
        label: Option<String>,
        /// Where the statement is.
        place: Place,
    },
    /// `FOR v IN <array or object> DO … END FOR [<label>]`
    ForEach {
        /// The variable, which has each element in turn.
        name: String,
        /// The expression, computed once.
        values: Fragment,
        /// What runs for each element.
        steps: Vec<Step>,
        /// As in a `FOR`.
        label: Option<String>,
        /// Where the statement is.
        place: Place,
    },
    /// `<resultset> := (<statement>)`
    AssignRows {
        /// The `RESULTSET`.
        to: Reference,
        /// A [`Step::Sql`] or [`Step::Execute`].
        value: Box<Step>,
    },
    /// `CALL p(…) [INTO …]`
    Call {
        /// The procedure and its arguments.
        call: Call,
        /// Where what it returns goes.
        into: Vec<Reference>,
        /// Where the statement is.
        place: Place,
    },
    /// `OPEN <cursor> [USING (…)]`
    Open {
        /// The cursor.
        name: Reference,
        /// The variables that are the binds of its query.
        using: Vec<Reference>,
        /// Where the statement is.
        place: Place,
    },
    /// `FETCH <cursor> INTO …`
    Fetch {
        /// The cursor.
        name: Reference,
        /// Where the values go.
        into: Vec<Reference>,
    },
    /// `CLOSE <cursor>`
    Close {
        /// The cursor.
        name: Reference,
        /// Where the statement is.
        place: Place,
    },
    /// `RETURN TABLE(<resultset>)`, or `TABLE(RESULTSET_FROM_CURSOR(<cursor>))`
    ReturnTable {
        /// The `RESULTSET` or the cursor.
        name: Reference,
        /// Whether it has to be a cursor.
        from_cursor: bool,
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

/// A variable that holds the name of what a `CALL` calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameFrom {
    /// `IDENTIFIER(:x)`, a variable of the block.
    Variable(Reference),
    /// `IDENTIFIER($x)`, one of the session, and where it is read.
    Session(String, Placeholder),
}

/// `p(1, b => 2)`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The name of the procedure; empty until a [`Self::name_from`] is read.
    pub name: ObjName,
    /// Where a block takes the name from: `IDENTIFIER(:x)` or `IDENTIFIER($x)`.
    pub name_from: Option<NameFrom>,
    /// The arguments, each with the name that it was given.
    pub args: Vec<(Option<String>, Fragment)>,
    /// The `WITH` before it, whose procedures are all that it can call (recorded).
    pub with: Option<Box<With>>,
}

/// `WITH <name> AS PROCEDURE …, <name> AS (<query>), … CALL`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct With {
    /// Each procedure, as the `CREATE PROCEDURE` of the same text.
    pub procedures: Vec<Anonymous>,
    /// The queries, which only the arguments can read (recorded).
    pub queries: Vec<Fragment>,
}

/// A procedure of a [`With`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anonymous {
    /// Canonical name.
    pub name: String,
    /// `CREATE PROCEDURE <name> (…) … AS <body>`
    pub create: String,
}

impl Call {
    /// The query that gives the values of the arguments, one in each column.
    #[must_use]
    pub fn values(&self) -> String {
        let args = self.args.iter().map(|(_, arg)| format!("({}\n)", arg.text));
        let select = format!("SELECT {}", args.collect::<Vec<_>>().join(", "));
        let queries = self.queries().map(|query| query.text.as_str());
        let queries = queries.collect::<Vec<_>>().join("\n, ");
        if queries.is_empty() {
            select
        } else {
            format!("WITH {queries}\n{select}")
        }
    }

    fn queries(&self) -> impl Iterator<Item = &Fragment> {
        self.with.iter().flat_map(|with| &with.queries)
    }

    /// The variables in the arguments, in the order of their `?` in [`Self::values`].
    #[must_use]
    pub fn names(&self) -> Vec<Reference> {
        let args = self.args.iter().map(|(_, arg)| arg);
        let fragments = self.queries().chain(args);
        fragments.flat_map(|f| &f.names).cloned().collect()
    }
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
        return Err(two_statements());
    }
    Ok(block)
}

/// `sql` with `_` for each character of every unquoted or quoted `file://` path.
fn without_local_paths(sql: &str) -> String {
    let mut parts = sql.split("file://");
    let mut out = String::from(parts.next().unwrap_or_default());
    for part in parts {
        let end = part.find(|c: char| c.is_whitespace() || c == ';' || c == '\'');
        let (path, rest) = part.split_at(end.unwrap_or(part.len()));
        out.push_str("file:__");
        out.extend(path.chars().map(|_| '_'));
        out.push_str(rest);
    }
    out
}

/// The statements of `sql`, as a request with `MULTI_STATEMENT_COUNT` runs them: cut at
/// each `;` that isn't in a string, a comment or the body of a block. A part without a
/// word, such as a comment behind the last `;`, is none. A text that can't be read into
/// words is one statement, whose own reader then says what is wrong with it.
#[must_use]
pub fn statements(sql: &str) -> Vec<String> {
    // A path of a stage may hold what starts a string or a comment; lines and the
    // number of characters stay.
    let blank = crate::lexical::blank_paths(sql);
    // As may the local path of a `PUT` or a `GET`, whose `//` and `/*` start no comment.
    let blank = without_local_paths(&blank);
    let Ok(reader) = Reader::new(&blank) else {
        return vec![sql.to_string()];
    };
    // The place in `sql` of each byte offset in `blank`.
    let ends: Vec<usize> = sql.char_indices().map(|(at, _)| at).collect();
    // The places are asked for from the front to the back, so what was counted stays.
    let (mut byte, mut characters) = (0, 0);
    let mut in_sql = |at: usize| {
        characters += blank.get(byte..at).map_or(0, |text| text.chars().count());
        byte = at;
        ends.get(characters).copied().unwrap_or(sql.len())
    };
    let tokens: Vec<&Token> = reader.tokens.iter().map(|piece| &piece.token).collect();
    let mut out = Vec::new();
    let (mut from, mut start) = (0, 0);
    while start < tokens.len() {
        // Behind the body of a block, whose `;` end none of these statements.
        let rest = &tokens[start..];
        let is_block = matches!(reader.tokens.get(start).map(|t| &t.token), Some(Token::Word(w)) if w.value.eq_ignore_ascii_case("DECLARE"))
            || opens_block(rest, 0);
        let body = if is_block {
            block_end(rest, 0)
        } else {
            block_body(rest).map(|(_, end)| end)
        };
        let after = start + body.unwrap_or(0);
        let end = (after..tokens.len()).find(|&at| *tokens[at] == Token::SemiColon);
        let to = end.map_or(sql.len(), |at| in_sql(reader.tokens[at].start));
        if end != Some(start) {
            out.push(sql[from..to].trim().to_string());
        }
        let Some(end) = end else { break };
        from = in_sql(reader.tokens[end].end);
        start = end + 1;
    }
    out
}

/// One statement of a chain of the pipe operator, `->>`.
#[derive(Debug, Clone)]
pub struct Link {
    /// Its text, as written.
    text: String,
    /// The line it begins on, the first is 1.
    pub line: u64,
    /// The character of that line it begins at, the first is 0.
    pub position: u64,
    /// Where `$n` stands for a result, in `text`, and `n`.
    results: Vec<(std::ops::Range<usize>, usize)>,
    /// The chain up to the link, blank but for its lines, so that a place in the
    /// link is that of the chain.
    before: String,
}

impl Link {
    /// The first `$n` of the link, at `at` in its chain, that stands for a table
    /// further back than the statement before the first.
    #[must_use]
    pub fn past_the_chain(&self, at: usize) -> Option<usize> {
        let back = self.results.iter().map(|(_, back)| *back);
        back.into_iter().find(|back| *back > at + 1)
    }

    /// The link as far as its syntax goes, at its place in the chain.
    #[must_use]
    pub fn outline(&self) -> String {
        let mut text = self.text.clone();
        for (at, _) in &self.results {
            // A name of the same length.
            text.replace_range(at.start..=at.start, "_");
        }
        format!("{}{text}", self.before)
    }

    /// The statement to run, where `id` is the query id of the link so many before
    /// this one; `None` if it has none for a `$n` of the link.
    #[must_use]
    pub fn statement<'a>(&self, id: impl Fn(usize) -> Option<&'a str>) -> Option<String> {
        let mut text = self.text.clone();
        for (at, back) in self.results.iter().rev() {
            text.replace_range(at.clone(), &format!("TABLE(RESULT_SCAN('{}'))", id(*back)?));
        }
        Some(text)
    }
}

/// The statements of the pipe operator that `sql` is; `None` if it is no chain.
/// A block, and the statement that a task or an alert is created with, are not
/// cut, and neither is a chain with an empty link: their own readers say what
/// is wrong with them.
#[must_use]
pub fn pipe(sql: &str) -> Option<Vec<Link>> {
    if !sql.contains("->>") {
        return None;
    }
    // A `//` or `/*` in the path of a stage begins no comment.
    let read = without_stage_paths(sql);
    let reader = Reader::new(&read).ok()?;
    // `BEGIN ->>` begins a transaction, not a block.
    let transaction = matches!(reader.tokens.get(1), Some(p) if p.token == Token::LongArrow);
    if !transaction && is_block(sql) {
        return None;
    }
    let mut links = Vec::new();
    let (mut from, mut depth) = (0, 0_usize);
    for (at, piece) in reader.tokens.iter().enumerate() {
        match piece.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            // What a task or an alert runs is the rest of the text.
            Token::LongArrow if depth == 0 && !keeps_statements(&reader.tokens[from..at]) => {
                links.push(link(sql, &reader.tokens[from..at])?);
                from = at + 1;
            }
            _ => {}
        }
    }
    if links.is_empty() {
        return None;
    }
    links.push(link(sql, &reader.tokens[from..])?);
    Some(links)
}

/// `001003` for a text that `EXECUTE IMMEDIATE` runs in which an empty statement
/// stands before another one, or is a link of the pipe operator (recorded
/// 2027-01-01, #1618). A text of empty statements only is left to be `000900`.
///
/// # Errors
/// As above, at the word behind the empty statements, and in a chain at the `;`
/// of the empty link.
pub fn empty_statement_first(sql: &str) -> SfResult<()> {
    // What can't be cut into tokens is refused where it is read. A `/*` in the
    // path of a stage begins no comment.
    let read = without_stage_paths(sql);
    if let Ok(reader) = Reader::new(&read)
        && reader.is_token(0, &Token::SemiColon)
    {
        let word = reader
            .tokens
            .iter()
            .position(|t| t.token != Token::SemiColon);
        return word.map_or(Ok(()), |at| Err(reader.unexpected(at)));
    }
    for link in pipe(sql).iter().flatten().skip(1) {
        let read = without_stage_paths(&link.text);
        if Reader::new(&read).is_ok_and(|r| r.is_token(0, &Token::SemiColon)) {
            return Err(unexpected_at(link.line, link.position, ";"));
        }
    }
    Ok(())
}

/// `sql` from behind the comments that it begins with. The `EXECUTE IMMEDIATE`
/// of a block counts the places of an error from there, and a client's doesn't
/// (recorded 2027-01-01). Blanks before a text without a comment count.
#[must_use]
pub fn without_leading_comments(sql: &str) -> &str {
    let mut rest = sql;
    loop {
        let word = rest.trim_start();
        let end = match word.get(..2) {
            Some("--" | "//") => "\n",
            Some("/*") => "*/",
            _ => return rest,
        };
        let Some(found) = word.get(2..).and_then(|body| body.find(end)) else {
            return rest;
        };
        rest = word[2 + found + end.len()..].trim_start();
    }
}

fn unexpected_at(line: u64, position: u64, found: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!(
            "SQL compilation error:\nsyntax error line {line} at position {position} unexpected '{found}'."
        ),
    )
}

/// `sql` with `_` for what the path of a stage holds behind its `@`, byte for
/// byte, so that a reader sees no comment there. A path ends at a blank, a `;`, a
/// bracket, a `,` or a `->>`.
fn without_stage_paths(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = bytes.to_vec();
    let find = |from: usize, end: &str| {
        sql.get(from..)
            .and_then(|rest| rest.find(end))
            .map_or(sql.len(), |found| from + found + end.len())
    };
    let (mut at, mut in_path) = (0, false);
    while at < bytes.len() {
        let rest = &bytes[at..];
        match bytes[at] {
            b'\'' => {
                // A `\` escapes what follows it.
                at += 1;
                while at < bytes.len() && bytes[at] != b'\'' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'"' => at = find(at + 1, "\""),
            _ if rest.starts_with(b"$$") => at = find(at + 2, "$$"),
            b'@' => {
                in_path = true;
                at += 1;
            }
            byte if byte.is_ascii_whitespace() || matches!(byte, b';' | b'(' | b')' | b',') => {
                in_path = false;
                at += 1;
            }
            _ if rest.starts_with(b"->>") => {
                in_path = false;
                at += 3;
            }
            b'/' | b'*' | b'-' if in_path => {
                out[at] = b'_';
                at += 1;
            }
            _ if rest.starts_with(b"--") || rest.starts_with(b"//") => at = find(at + 2, "\n"),
            _ if rest.starts_with(b"/*") => at = find(at + 2, "*/"),
            _ => at += 1,
        }
    }
    // Only ASCII bytes were written, each over an ASCII byte.
    String::from_utf8(out).unwrap_or_else(|_| sql.to_string())
}

/// `001013`, or `None`: a `$n` stands where a table's name does in a statement
/// that has no result for it, and `sql` is otherwise one that can be read
/// (recorded 2026-12-30, #1439). Snowflake's text has no place or name for `$0`.
pub(crate) fn pipe_reference(sql: &str, reads: impl Fn(&str) -> bool) -> Option<SfError> {
    if !sql.contains('$') {
        return None;
    }
    let reader = Reader::new(sql).ok()?;
    let found = result_names(&reader.tokens, 0);
    let (first, number) = found.first()?;
    let mut named = sql.to_string();
    for (at, _) in &found {
        named.replace_range(at.start..=at.start, "_");
    }
    if !reads(&named) {
        return None;
    }
    let message = if *number == 0 {
        "SQL compilation error: error line 0 at position {1}\ninvalid pipe reference '{2}'"
            .to_string()
    } else {
        let before = sql.get(..first.start)?;
        let line = before.matches('\n').count() + 1;
        let position = before
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count();
        format!(
            "SQL compilation error: error line {line} at position {position}\ninvalid pipe \
             reference 'SqlNamedExpression{{ aliasName=<null>, expression={number}}}'"
        )
    };
    Some(SfError::new("001013", "42601", message))
}

/// The word that `piece` is, unless it is quoted.
fn unquoted(piece: &Piece) -> Option<String> {
    match &piece.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

/// Whether `tokens` begin a statement that keeps another one: `CREATE [OR …]
/// TASK` or `ALERT`, and `ALTER TASK … MODIFY AS` or `ALTER ALERT … MODIFY …`.
fn keeps_statements(tokens: &[Piece]) -> bool {
    let words = || {
        tokens
            .iter()
            .map(|piece| unquoted(piece).unwrap_or_default())
    };
    let mut first = words();
    let verb = first.next().unwrap_or_default();
    let object = first.find(|word| !matches!(word.as_str(), "OR" | "REPLACE" | "ALTER"));
    let keeps = object.is_some_and(|word| word == "TASK" || word == "ALERT");
    match verb.as_str() {
        "CREATE" => keeps,
        "ALTER" => {
            let pairs = words().zip(words().skip(1));
            keeps
                && pairs.into_iter().any(|(word, next)| {
                    word == "MODIFY" && matches!(next.as_str(), "AS" | "ACTION" | "CONDITION")
                })
        }
        _ => false,
    }
}

fn link(sql: &str, tokens: &[Piece]) -> Option<Link> {
    let (first, last) = (tokens.first()?, tokens.last()?);
    let text = sql.get(first.start..last.end)?;
    if is_block(text) {
        return None;
    }
    let before = sql.get(..first.start)?;
    Some(Link {
        text: text.to_string(),
        line: first.place.line,
        position: first.place.position,
        results: result_names(tokens, first.start)
            .into_iter()
            .filter(|(_, back)| *back > 0)
            .collect(),
        before: before
            .chars()
            .map(|c| if c == '\n' { '\n' } else { ' ' })
            .collect(),
    })
}

/// Where `$n` stands where a table's name does: behind `FROM`, `JOIN` or `USING`
/// of a query or a DML statement, and behind a `,` of its `FROM`. Elsewhere it
/// is the column at that place.
fn result_names(tokens: &[Piece], offset: usize) -> Vec<(std::ops::Range<usize>, usize)> {
    /// What the brackets that are open hold.
    #[derive(Clone, Copy, Default)]
    struct Level {
        query: bool,
        tables: bool,
    }
    let mut levels = vec![Level::default()];
    let mut found = Vec::new();
    let (mut before, mut two_before) = (String::new(), String::new());
    for piece in tokens {
        let mut word = String::new();
        match &piece.token {
            // Brackets where a table's name can stand hold one as well.
            Token::LParen
                if matches!(before.as_str(), "FROM" | "JOIN" | ",")
                    && levels.last().is_some_and(|level| level.tables) =>
            {
                levels.push(Level {
                    query: true,
                    tables: true,
                });
                continue;
            }
            Token::LParen => levels.push(Level::default()),
            Token::RParen if levels.len() > 1 => {
                levels.pop();
            }
            Token::Comma => word.push(','),
            Token::Word(w) if w.quote_style.is_none() => word = w.value.to_ascii_uppercase(),
            _ => {}
        }
        let Some(level) = levels.last_mut() else {
            break;
        };
        match word.as_str() {
            "SELECT" | "UPDATE" | "DELETE" | "MERGE" => {
                (level.query, level.tables) = (true, false);
            }
            // Not of `IS DISTINCT FROM`.
            "FROM" if before != "DISTINCT" => level.tables = level.query,
            "JOIN" | "USING" => level.tables = level.query,
            // Not `ON`: more tables can follow a join's condition.
            "WHERE" | "GROUP" | "HAVING" | "QUALIFY" | "ORDER" | "LIMIT" | "SET" | "UNION"
            | "EXCEPT" | "MINUS" | "INTERSECT" | "WHEN" => level.tables = false,
            _ => {}
        }
        if let Token::Placeholder(name) = &piece.token
            && level.tables
            && (matches!(before.as_str(), "JOIN" | "USING" | ",")
                || before == "FROM" && two_before != "DISTINCT")
            && let Some(back) = name.strip_prefix('$').and_then(|n| n.parse().ok())
        {
            found.push((piece.start - offset..piece.end - offset, back));
        }
        two_before = std::mem::replace(&mut before, word);
    }
    found
}

/// Whether `sql` is a `CALL` with a `WITH` before it.
#[must_use]
pub fn is_with_call(sql: &str) -> bool {
    let is_with = crate::first_word(sql).as_deref() == Some("WITH");
    is_with && Reader::new(sql).is_ok_and(|reader| reader.with_items().is_some())
}

pub(crate) fn two_statements() -> SfError {
    SfError::new(
        "000008",
        "0A000",
        "Actual statement count 2 did not match the desired statement count 1.",
    )
}

/// Reads a `CALL` that is a statement of its own.
///
/// # Errors
/// `001003` / `42000` for wrong syntax, `001138` for an `INTO`, `SNOWMOCK-0001` for an
/// argument that snowmock can't read.
pub fn call(sql: &str) -> SfResult<Call> {
    crate::lexical::check(sql)?;
    let mut reader = Reader::new(sql)?;
    while reader
        .tokens
        .last()
        .is_some_and(|t| t.token == Token::SemiColon)
    {
        reader.tokens.pop();
    }
    let call = reader.called_statement()?;
    if reader.is(reader.at, "INTO") {
        let place = reader.place(reader.at);
        return Err(SfError::new(
            "001138",
            "42601",
            format!(
                "SQL compilation error: error line {} at position {} INTO clause is not allowed in this context",
                place.line, place.position
            ),
        ));
    }
    if reader.at < reader.tokens.len() {
        return Err(reader.unexpected(reader.at));
    }
    Ok(call)
}

/// Checks the body of a procedure as far as `CREATE PROCEDURE` does it here: whether
/// its blocks, branches and loops begin and end. A statement or an expression in it
/// that snowmock can't read may be one that Snowflake can.
///
/// # Errors
/// `001003` / `42000` when `text` is no block or has another shape.
pub fn check_body(text: &str) -> SfResult<()> {
    crate::lexical::check(text)?;
    let mut reader = Reader::new(text)?;
    if !reader.is(0, "BEGIN") && !reader.is(0, "DECLARE") {
        return Err(reader.unexpected(0));
    }
    reader.is_outline = true;
    match reader.block(0) {
        Err(e) if e.code == "001003" => Err(e),
        // What comes behind something that snowmock lacks isn't checked.
        _ => Ok(()),
    }
}

/// [`check_body`] for a task's block, which stands in the statement itself, so
/// nothing may follow it.
///
/// # Errors
/// Those of [`check_body`]; `000008` for a statement behind the block.
pub(crate) fn check_task_body(text: &str) -> SfResult<()> {
    crate::lexical::check(text)?;
    let mut reader = Reader::new(text)?;
    if !reader.is(0, "BEGIN") && !reader.is(0, "DECLARE") {
        return Err(reader.unexpected(0));
    }
    reader.is_outline = true;
    match reader.block(0) {
        Err(e) if e.code == "001003" => return Err(e),
        // Behind something that snowmock lacks, only the end of the block is found.
        Err(_) => {
            let end = block_end(&reader.tokens, 0).unwrap_or(reader.tokens.len());
            let behind = reader.tokens.iter().skip(end);
            let mut behind = behind.skip_while(|t| t.token != Token::SemiColon);
            return if behind.any(|t| t.token != Token::SemiColon) {
                Err(two_statements())
            } else {
                Ok(())
            };
        }
        Ok(_) => {}
    }
    while reader.is_token(reader.at, &Token::SemiColon) {
        reader.at += 1;
    }
    if reader.at < reader.tokens.len() {
        return Err(two_statements());
    }
    Ok(())
}

/// Reads the block that is the body of a function. Snowflake has less of the language
/// there: no statement of SQL, no query, no cursor and no call of a function of the user.
///
/// # Errors
/// Those of [`block`]; `602000` and `602003` / `0A000` for what a function can't have.
/// Only a call (`is_call`) fails for an aggregate, as on Snowflake.
pub fn function_block(text: &str, is_call: bool) -> SfResult<Block> {
    let block = block(text)?;
    Allowed { is_call }.block(&block)?;
    Ok(block)
}

/// Whether the block in `text` can give another value each time it runs with the same
/// arguments.
#[must_use]
pub fn gives_new_values(text: &str) -> bool {
    Reader::new(text).is_ok_and(|reader| {
        reader.tokens.iter().any(|t| match &t.token {
            Token::Word(word) => {
                let word = word.value.to_uppercase();
                crate::query::NEW_VALUES.contains(&word.as_str())
                    || crate::merge::VOLATILE.contains(&word.as_str())
            }
            _ => false,
        })
    })
}

/// The first of `names`, in capitals, that is a word of `text`.
#[must_use]
pub fn names_one_of<'a>(text: &str, names: &[&'a str]) -> Option<&'a str> {
    let reader = Reader::new(text).ok()?;
    reader.tokens.iter().find_map(|t| match &t.token {
        Token::Word(word) => {
            let word = word.value.to_uppercase();
            names.iter().find(|name| **name == word).copied()
        }
        _ => None,
    })
}

/// Fails for what the body of a function can't have.
struct Allowed {
    is_call: bool,
}

fn no_statement(kind: &str) -> SfError {
    let detail = format!("Unsupported statement type for Snowscript UDF: {kind}");
    SfError::new("602000", "0A000", detail)
}

impl Allowed {
    fn block(&self, block: &Block) -> SfResult<()> {
        for declared in &block.declared {
            self.declared(declared)?;
        }
        self.steps(&block.steps)?;
        let mut handlers = block.handlers.iter();
        handlers.try_for_each(|handler| self.steps(&handler.steps))
    }

    fn declared(&self, declared: &Declared) -> SfResult<()> {
        match declared {
            Declared::Variable(variable) => self.maybe(variable.value.as_ref()),
            Declared::Exception(_) => Ok(()),
            Declared::Rows(rows) if rows.source.is_cursor() => {
                Err(no_statement("cursor declaration"))
            }
            Declared::Rows(_) => Err(no_statement("resultset declaration")),
        }
    }

    fn maybe(&self, value: Option<&Fragment>) -> SfResult<()> {
        value.map_or(Ok(()), |value| self.expression(value))
    }

    fn steps(&self, steps: &[Step]) -> SfResult<()> {
        steps.iter().try_for_each(|step| self.step(step))
    }

    fn branches(&self, branches: &[(Fragment, Vec<Step>)], otherwise: &[Step]) -> SfResult<()> {
        for (condition, steps) in branches {
            self.expression(condition)?;
            self.steps(steps)?;
        }
        self.steps(otherwise)
    }

    fn step(&self, step: &Step) -> SfResult<()> {
        match step {
            Step::Let(declared) => self.declared(declared),
            Step::Raise { .. } | Step::Leave { .. } | Step::Nothing => Ok(()),
            Step::For {
                from, to, steps, ..
            } => {
                self.expression(from)?;
                self.expression(to)?;
                self.steps(steps)
            }
            Step::Loop {
                condition,
                steps,
                until,
                ..
            } => {
                self.maybe(condition.as_ref())?;
                self.steps(steps)?;
                self.maybe(until.as_ref())
            }
            Step::Assign { value, .. } => self.expression(value),
            Step::Return(value) => self.maybe(value.as_ref()),
            Step::If {
                branches,
                otherwise,
            } => self.branches(branches, otherwise),
            Step::Case {
                operand,
                branches,
                otherwise,
            } => {
                self.expression(operand)?;
                self.branches(branches, otherwise)
            }
            Step::Block(block) => self.block(block),
            // As Snowflake calls it (recorded).
            Step::Execute { .. } => Err(no_statement("UNKNOWN")),
            Step::Call { .. } => Err(no_statement("SELECT")),
            Step::Sql { statement, into } => Err(if into.is_empty() {
                no_statement(&kind(&statement.text))
            } else {
                no_statement("select into statement")
            }),
            // It has no cursor, so this is over an array or object.
            Step::ForRows { steps, .. } => self.steps(steps),
            Step::ForEach { values, steps, .. } => {
                self.expression(values)?;
                self.steps(steps)
            }
            Step::AssignRows { .. }
            | Step::Open { .. }
            | Step::Fetch { .. }
            | Step::Close { .. }
            | Step::ReturnTable { .. } => Err(no_statement("cursor")),
        }
    }

    fn expression(&self, expression: &Fragment) -> SfResult<()> {
        let sql = format!("{BEFORE}{}\n)", expression.text);
        let mut statements = limits::parse(&sql)?;
        let Some(Statement::Query(query)) = statements.pop() else {
            return Ok(());
        };
        let Some(expr) = only_item(&query) else {
            return Ok(());
        };
        let mut calls = Calls {
            is_call: self.is_call,
        };
        if Visit::visit(&expr, &mut calls).is_break() {
            let names: Vec<String> = expression.names.iter().map(|n| n.name.clone()).collect();
            return Err(SfError::new(
                "602003",
                "0A000",
                format!(
                    "Unsupported expression for Snowscript UDF: {}",
                    expression.with(&names)
                ),
            ));
        }
        Ok(())
    }
}

/// What Snowflake calls a statement in its error, as far as that is recorded.
fn kind(sql: &str) -> String {
    let words = Reader::new(sql).map_or(Vec::new(), |reader| {
        let words = reader.tokens.iter().map_while(|t| match &t.token {
            Token::Word(word) => Some(word.value.to_uppercase()),
            _ => None,
        });
        words.take(2).collect()
    });
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["BEGIN" | "START", ..] => "BEGIN_TRANSACTION".to_string(),
        [word @ ("CREATE" | "DROP" | "ALTER"), what] => format!("{word}_{what}"),
        ["WITH", ..] => "SELECT".to_string(),
        [word, ..] => (*word).to_string(),
        [] => "UNKNOWN".to_string(),
    }
}

/// Stops at a query, a call of a function that isn't Snowflake's, and an aggregate.
struct Calls {
    is_call: bool,
}

impl Visitor for Calls {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        ControlFlow::Break(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        let Expr::Function(function) = expr else {
            return ControlFlow::Continue(());
        };
        let name = match function.name.0.as_slice() {
            [one] => one.as_ident().map(|id| id.value.to_lowercase()),
            _ => None,
        };
        let is_known = match name {
            // Recorded: both are refused.
            Some(name) => {
                !["last_query_id", "current_session"].contains(&name.as_str())
                    && crate::functions::is_function(&name)
            }
            // The functions in Snowflake's own database, which snowmock lacks.
            None => (function.name.0.first())
                .and_then(|part| part.as_ident())
                .is_some_and(|id| id.value.eq_ignore_ascii_case("SNOWFLAKE")),
        };
        let is_aggregate = function.over.is_some() || crate::aliases::is_aggregate(function);
        if !is_known || self.is_call && is_aggregate {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// A call of a procedure in a `FROM`: `TABLE(p(1))`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCall {
    /// The procedure and its arguments.
    pub call: Call,
    /// The bytes of the statement between the brackets of `TABLE`.
    pub at: std::ops::Range<usize>,
    /// Those of `TABLE(…)` if new names for its columns are behind it: `AS t (a, b)`.
    pub renamed: Option<std::ops::Range<usize>>,
}

/// The calls in a `FROM` of `sql` that can be ones of procedures: those that aren't
/// Snowflake's own table functions.
#[must_use]
pub fn table_calls(sql: &str) -> Vec<TableCall> {
    let has_table = sql
        .as_bytes()
        .windows(5)
        .any(|w| w.eq_ignore_ascii_case(b"TABLE"));
    if !has_table {
        return Vec::new();
    }
    let Ok(mut reader) = Reader::new(sql) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for at in 0..reader.tokens.len() {
        if !reader.is(at, "TABLE") || !reader.is_token(at + 1, &Token::LParen) {
            continue;
        }
        reader.at = at + 2;
        let start = reader.tokens.get(at + 2).map_or(sql.len(), |t| t.start);
        let Ok(call) = reader.called() else { continue };
        let own = matches!(call.name.0.as_slice(), [name] if crate::functions::is_function(name));
        let end = reader.tokens.get(reader.at).map(|t| t.start);
        if let Some(end) = end
            && !own
            && reader.is_token(reader.at, &Token::RParen)
        {
            let close = reader.at;
            let name = close + 1 + usize::from(reader.is(close + 1, "AS"));
            let is_renamed = reader.name(name).is_ok() && reader.is_token(name + 1, &Token::LParen);
            let all = reader.tokens[at].start..reader.tokens[close].end;
            found.push(TableCall {
                call,
                at: start..end,
                renamed: is_renamed.then_some(all),
            });
        }
    }
    found
}

/// Whether `sql` is a `CREATE TABLE`.
#[must_use]
pub fn creates_table(sql: &str) -> bool {
    let Ok(reader) = Reader::new(sql) else {
        return false;
    };
    let kinds = [
        "OR",
        "REPLACE",
        "LOCAL",
        "GLOBAL",
        "TEMP",
        "TEMPORARY",
        "VOLATILE",
        "TRANSIENT",
        "SCOPED",
    ];
    let after = (1..reader.tokens.len()).find(|at| !kinds.iter().any(|kind| reader.is(*at, kind)));
    reader.is(0, "CREATE") && after.is_some_and(|at| reader.is(at, "TABLE"))
}

/// Whether `sql` is an `ALTER SESSION`.
#[must_use]
pub fn alters_session(sql: &str) -> bool {
    Reader::new(sql).is_ok_and(|reader| reader.is(1, "SESSION"))
}

/// Whether `sql` has a session variable (`$name`) in it.
#[must_use]
pub fn reads_session_variables(sql: &str) -> Option<String> {
    if !sql.contains('$') {
        return None;
    }
    let reader = Reader::new(sql).ok()?;
    let mut tokens = reader.tokens.iter();
    tokens.find_map(|t| match &t.token {
        Token::Placeholder(text) => text
            .strip_prefix('$')
            .filter(|name| name.starts_with(|c: char| c.is_alphabetic() || c == '_'))
            .map(str::to_uppercase),
        _ => None,
    })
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

/// What a name is, as far as the syntax depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Cursor,
    ResultSet,
    /// A variable or a row.
    Other,
    /// A cursor or `RESULTSET` that a `LET` made, in a handler of its block.
    Hidden,
}

/// An item of a `WITH` in front of a `CALL`, by its tokens.
struct WithItem {
    /// Its name, where it starts.
    name: usize,
    is_procedure: bool,
    /// The token after it.
    end: usize,
}

struct Reader<'a> {
    sql: &'a str,
    /// Without blanks and comments.
    tokens: Vec<Piece>,
    at: usize,
    /// The bracket that ends the statement in brackets that is read.
    closing: Option<usize>,
    /// Whether only the shape of the block is checked.
    is_outline: bool,
    /// What each name is, scope by scope.
    kinds: Vec<BTreeMap<String, Kind>>,
}

/// The words that start a statement of the language which isn't here yet.
const MISSING: [&str; 3] = ["CANCEL", "AWAIT", "ASYNC"];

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
        let all = Tokenizer::new(sql).tokenize_with_location().map_err(|e| {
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
        Ok(Self {
            sql,
            tokens,
            at: 0,
            closing: None,
            is_outline: false,
            kinds: Vec::new(),
        })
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
        unexpected_at(place.line, place.position, &found)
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
        if let Some(closing) = self.closing {
            return Ok(closing);
        }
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
        self.kinds.push(BTreeMap::new());
        let block = self.block_in_scope(depth);
        self.kinds.pop();
        block
    }

    fn block_in_scope(&mut self, depth: usize) -> SfResult<Block> {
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
        let own = self.kinds.last().cloned().unwrap_or_default();
        let steps = self.steps_in_scope(depth, &["EXCEPTION", "END"])?;
        if let Some(scope) = self.kinds.last_mut() {
            for (name, kind) in scope {
                if !own.contains_key(name) && *kind != Kind::Other {
                    *kind = Kind::Hidden;
                }
            }
        }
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
        if self.is(start + 1, "PROCEDURE") {
            return Err(not_yet("a procedure"));
        }
        if self.is(start + 1, "CURSOR") || self.is(start + 1, "RESULTSET") {
            return self.rows_declared().map(Declared::Rows);
        }
        if !self.is(start + 1, "EXCEPTION") {
            let variable = self.declaration()?;
            self.declare(&variable.name, Kind::Other);
            return Ok(Declared::Variable(variable));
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

    /// `<name> RESULTSET …` or `<name> CURSOR …`
    fn rows_declared(&mut self) -> SfResult<RowsDeclaration> {
        let start = self.at;
        let name = self.name(start)?;
        let end = self.semicolon(start)?;
        let from = start + 3;
        if self.is(from, "ASYNC") {
            return Err(not_yet("ASYNC"));
        }
        let source = if self.is(start + 1, "CURSOR") {
            if !self.is(start + 2, "FOR") {
                return Err(self.unexpected(start + 2));
            }
            if end == from + 1 && matches!(self.tokens[from].token, Token::Word(_)) {
                let of = self.reference(from)?;
                if self.kind(&of.name) != Some(Kind::ResultSet) {
                    return Err(unknown(&of));
                }
                RowsSource::Of(of)
            } else {
                let starts = ["SELECT", "WITH", "TABLE"].iter().any(|w| self.is(from, w));
                if !starts && !self.is_token(from, &Token::LParen) {
                    return Err(self.unexpected(from));
                }
                let text = self.slice(from, end).to_string();
                if !self.is_outline {
                    Self::check_query(&text)?;
                }
                let variable = (from..end).find(|at| self.is_bind(*at));
                RowsSource::Query {
                    text,
                    variable: variable.map(|at| self.name(at + 1)).transpose()?,
                }
            }
        } else if end == start + 2 {
            RowsSource::Nothing
        } else {
            let assigns =
                self.is_token(start + 2, &Token::Assignment) || self.is(start + 2, "DEFAULT");
            if !assigns {
                return Err(self.unexpected(start + 2));
            }
            RowsSource::Statement(Box::new(self.in_brackets(from, end)?))
        };
        self.at = end;
        let kind = if source.is_cursor() {
            Kind::Cursor
        } else {
            Kind::ResultSet
        };
        self.declare(&name, kind);
        Ok(RowsDeclaration {
            name,
            place: self.place(start),
            source,
        })
    }

    /// Fails for a query of a cursor whose syntax is wrong, or that snowmock lacks.
    fn check_query(text: &str) -> SfResult<()> {
        let mut text = text.to_string();
        // The variables, which have no value there, are no syntax error.
        if let Ok(reader) = Reader::new(&text) {
            let end = reader.tokens.len();
            text = reader.replaced(0, end)?.text;
        }
        match crate::compile(&text) {
            Err(e) if crate::refused_when_read(&e) || e.code.starts_with("SNOWMOCK") => Err(e),
            _ => Ok(()),
        }
    }

    /// The statement in the brackets from the token at `open` to `end`.
    fn in_brackets(&mut self, open: usize, end: usize) -> SfResult<Step> {
        let close = self.find(open + 1, &|at| self.is_token(at, &Token::RParen));
        if !self.is_token(open, &Token::LParen) {
            return Err(self.unexpected(open));
        }
        if close + 1 != end || close == open + 1 {
            return Err(self.unexpected((close + 1).min(end)));
        }
        self.at = open + 1;
        self.closing = Some(close);
        let step = if self.is(self.at, "EXECUTE") && self.is(self.at + 1, "IMMEDIATE") {
            self.execute()
        } else if self.is(self.at, "CALL") || self.with_items().is_some() {
            self.call()
        } else if ["BEGIN", "DECLARE"]
            .iter()
            .any(|word| self.is(self.at, word))
        {
            Err(not_yet("such a statement as the value of a RESULTSET"))
        } else {
            self.sql()
        };
        self.closing = None;
        self.at = end;
        let mut step = step?;
        match &mut step {
            Step::Sql { statement, into } if into.is_empty() => {
                statement.place = self.place(open);
            }
            Step::Execute { place, .. } => *place = self.place(open),
            Step::Call { place, into, .. } if into.is_empty() => *place = self.place(open),
            _ => return Err(self.unexpected(open + 1)),
        }
        Ok(step)
    }

    /// `(a, b)`, from the bracket on.
    fn variables(&mut self) -> SfResult<Vec<Reference>> {
        self.token(&Token::LParen)?;
        let names = self.list()?;
        self.token(&Token::RParen)?;
        Ok(names)
    }

    /// `a, :b`
    fn list(&mut self) -> SfResult<Vec<Reference>> {
        let mut names = Vec::new();
        loop {
            self.at += usize::from(self.is_token(self.at, &Token::Colon));
            names.push(self.reference(self.at)?);
            self.at += 1;
            if !self.is_token(self.at, &Token::Comma) {
                return Ok(names);
            }
            self.at += 1;
        }
    }

    /// The `IDENTIFIER(…)` of a `CALL`, from its bracket: a text, a variable or a
    /// session variable (recorded).
    fn identifier(&mut self) -> SfResult<(ObjName, Option<NameFrom>)> {
        let at = self.at + 1;
        let (from, end) = match self.tokens.get(at).map(|t| &t.token) {
            Some(Token::SingleQuotedString(_)) => {
                let text = format!("IDENTIFIER({})", self.slice(at, at + 1));
                let nothing = crate::Given {
                    bind: &|_| Ok(None),
                    variable: &|_| None,
                };
                let named = crate::resolve_identifiers(&text, nothing)?;
                let name = named.map(|named| named.sql).unwrap_or_default();
                let called = call(&format!("CALL {name}()"))?;
                self.at = at + 1;
                self.token(&Token::RParen)?;
                return Ok((called.name, None));
            }
            Some(Token::Placeholder(text)) if text.starts_with('$') => {
                let name = snowmock_core::Ident::normalize(&text[1..]);
                let read = Placeholder {
                    text: text.clone(),
                    line: self.tokens[at].place.line,
                    position: self.tokens[at].place.position,
                };
                (NameFrom::Session(name.as_str().to_string(), read), at + 1)
            }
            Some(Token::Colon) if self.is_bind(at) => {
                (NameFrom::Variable(self.reference(at + 1)?), at + 2)
            }
            _ => return Err(self.unexpected(at)),
        };
        self.at = end;
        self.token(&Token::RParen)?;
        Ok((ObjName(Vec::new()), Some(from)))
    }

    /// The name of a `CALL`: `p`, `s.p`, `d.s.p` or `d..p`.
    fn called_name(&mut self) -> SfResult<(ObjName, Option<NameFrom>)> {
        let mut name = vec![self.name(self.at)?];
        self.at += 1;
        if self.is(self.at - 1, "IDENTIFIER") && self.is_token(self.at, &Token::LParen) {
            return self.identifier();
        }
        // `db..p` is `db.PUBLIC.p`.
        if self.is_token(self.at, &Token::Period) && self.is_token(self.at + 1, &Token::Period) {
            name.push("PUBLIC".to_string());
            name.push(self.name(self.at + 2)?);
            self.at += 3;
        }
        while self.is_token(self.at, &Token::Period) && name.len() < 3 {
            name.push(self.name(self.at + 1)?);
            self.at += 2;
        }
        Ok((ObjName(name), None))
    }

    /// `<name>(<arguments>)`, from the name on.
    fn called(&mut self) -> SfResult<Call> {
        let (name, name_from) = self.called_name()?;
        self.token(&Token::LParen)?;
        let mut args = Vec::new();
        while !self.is_token(self.at, &Token::RParen) {
            let start = self.at;
            let named = self.is_token(start + 1, &Token::RArrow);
            let from = if named { start + 2 } else { start };
            let ends =
                |at: usize| self.is_token(at, &Token::Comma) || self.is_token(at, &Token::RParen);
            let end = self.find(from, &ends);
            if !ends(end) || end == from {
                return Err(self.unexpected(end));
            }
            let arg = self.replaced(from, end)?;
            let name = if named { Some(self.name(start)?) } else { None };
            args.push((name, arg));
            self.at = end;
            if self.is_token(end, &Token::Comma) {
                self.at += 1;
                if self.is_token(self.at, &Token::RParen) {
                    return Err(self.unexpected(self.at));
                }
            }
        }
        self.token(&Token::RParen)?;
        Ok(Call {
            name,
            name_from,
            with: None,
            args,
        })
    }

    /// Where the `CALL` of a `WITH … CALL` that starts here is, and the items before
    /// it: the name, whether it is a procedure, and the tokens of each.
    fn with_items(&self) -> Option<(usize, Vec<WithItem>)> {
        let mut at = self.at;
        if !self.is(at, "WITH") {
            return None;
        }
        let mut items = Vec::new();
        let is_text = |at: usize| {
            matches!(
                self.tokens.get(at).map(|t| &t.token),
                Some(Token::SingleQuotedString(_) | Token::DollarQuotedString(_))
            )
        };
        let closing = |open: usize| {
            let end = self.find(open + 1, &|at| self.is_token(at, &Token::RParen));
            self.is_token(end, &Token::RParen).then_some(end + 1)
        };
        loop {
            let name = at + 1;
            at += 2;
            if self.is_token(at, &Token::LParen) {
                at = closing(at)?;
            }
            if !self.is(at, "AS") {
                return None;
            }
            at += 1;
            let is_procedure = self.is(at, "PROCEDURE");
            if is_procedure {
                // The body is the first text behind an `AS`.
                let body =
                    (at..self.tokens.len()).find(|at| self.is(*at, "AS") && is_text(at + 1))?;
                at = body + 2;
            } else if self.is_token(at, &Token::LParen) {
                at = closing(at)?;
            } else {
                return None;
            }
            items.push(WithItem {
                name,
                is_procedure,
                end: at,
            });
            if !self.is_token(at, &Token::Comma) {
                return self.is(at, "CALL").then_some((at, items));
            }
        }
    }

    /// `[WITH …] CALL p(…)`
    fn called_statement(&mut self) -> SfResult<Call> {
        let Some((call_at, items)) = self.with_items() else {
            self.word("CALL")?;
            return self.called();
        };
        let mut with = With {
            procedures: Vec::new(),
            queries: Vec::new(),
        };
        for WithItem {
            name: at,
            is_procedure,
            end,
        } in items
        {
            if !is_procedure {
                with.queries.push(self.replaced(at, end)?);
                continue;
            }
            // The column names of a query's kind.
            if self.is_token(at + 1, &Token::LParen) {
                return Err(SfError::new(
                    "090275",
                    "42601",
                    "Column aliases are not allowed for anonymous function/procedure blocks.",
                ));
            }
            let definition = at + 3..end;
            let as_owner = definition.clone().any(|at| {
                self.is(at, "EXECUTE") && self.is(at + 1, "AS") && self.is(at + 2, "OWNER")
            });
            if as_owner {
                return Err(SfError::new(
                    "090274",
                    "42601",
                    "Anonymous procedures are callers rights only. Explicitly setting this property is not needed.",
                ));
            }
            with.procedures.push(Anonymous {
                name: self.name(at)?,
                create: format!(
                    "CREATE PROCEDURE {} {}",
                    self.slice(at, at + 1),
                    self.slice(definition.start, definition.end)
                ),
            });
        }
        self.at = call_at + 1;
        let mut call = self.called()?;
        call.with = Some(Box::new(with));
        Ok(call)
    }

    /// `CALL p(…) [INTO …]`
    fn call(&mut self) -> SfResult<Step> {
        let start = self.at;
        let end = self.semicolon(start)?;
        let unnamed_at = (start..end).find(|at| {
            matches!(&self.tokens[*at].token, Token::Placeholder(text) if !text.starts_with('$'))
        });
        if let Some(at) = unnamed_at {
            return Err(unnamed(self.place(at)));
        }
        let call = self.called_statement()?;
        let mut into = Vec::new();
        if self.is(self.at, "INTO") {
            self.at += 1;
            into = self.list()?;
        }
        if self.at < end {
            return Err(self.unexpected(self.at));
        }
        self.at = end;
        Ok(Step::Call {
            call,
            into,
            place: self.place(start),
        })
    }

    /// `OPEN`, `FETCH` and `CLOSE`.
    fn cursor(&mut self) -> SfResult<Step> {
        let start = self.at;
        let place = self.place(start);
        let name = self.reference(start + 1)?;
        self.check_visible(&name)?;
        if self.kind(&name.name) != Some(Kind::Cursor) {
            return Err(unknown(&name));
        }
        self.at += 2;
        if self.is(start, "CLOSE") {
            return Ok(Step::Close { name, place });
        }
        if self.is(start, "FETCH") {
            self.word("INTO")?;
            let into = self.list()?;
            return Ok(Step::Fetch { name, into });
        }
        let mut using = Vec::new();
        if self.is(self.at, "USING") {
            self.at += 1;
            using = self.variables()?;
        }
        Ok(Step::Open { name, using, place })
    }

    /// `RETURN TABLE(…)`
    fn return_table(&mut self) -> SfResult<Step> {
        self.at += 2;
        self.token(&Token::LParen)?;
        let from_cursor = self.is(self.at, "RESULTSET_FROM_CURSOR");
        if from_cursor {
            self.at += 1;
            self.token(&Token::LParen)?;
        }
        let name = self.reference(self.at)?;
        self.at += 1;
        for _ in 0..=usize::from(from_cursor) {
            self.token(&Token::RParen)?;
        }
        self.check_visible(&name)?;
        let wanted = if from_cursor {
            Kind::Cursor
        } else {
            Kind::ResultSet
        };
        if self.kind(&name.name) != Some(wanted) {
            return Err(unknown(&name));
        }
        Ok(Step::ReturnTable { name, from_cursor })
    }

    /// The statements up to one of the words `until`; at least one.
    /// They have a scope of their own, but for those of a block, which has it already.
    fn steps(&mut self, depth: usize, until: &[&str]) -> SfResult<Vec<Step>> {
        self.kinds.push(BTreeMap::new());
        let steps = self.steps_in_scope(depth, until);
        self.kinds.pop();
        steps
    }

    fn declare(&mut self, name: &str, kind: Kind) {
        if let Some(scope) = self.kinds.last_mut() {
            scope.insert(name.to_string(), kind);
        }
    }

    fn kind(&self, name: &str) -> Option<Kind> {
        let mut scopes = self.kinds.iter().rev();
        scopes.find_map(|scope| scope.get(name)).copied()
    }

    /// Fails for a name that a handler can't read: an internal error on Snowflake
    /// (recorded).
    fn check_visible(&self, name: &Reference) -> SfResult<()> {
        if self.kind(&name.name) == Some(Kind::Hidden) {
            return Err(not_yet(&format!(
                "{}, which a LET of the block made, in a handler of it",
                name.name
            )));
        }
        Ok(())
    }

    fn steps_in_scope(&mut self, depth: usize, until: &[&str]) -> SfResult<Vec<Step>> {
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

    #[allow(clippy::too_many_lines)] // one part for each kind of step
    fn step(&mut self, depth: usize) -> SfResult<Step> {
        if depth > DEEPEST {
            return Err(not_yet(&format!("more than {DEEPEST} levels")));
        }
        let start = self.at;
        let colon = usize::from(self.is_token(start, &Token::Colon));
        if self.is_token(start + colon + 1, &Token::Assignment) {
            let to = self.reference(start + colon)?;
            let end = self.semicolon(start)?;
            self.check_visible(&to)?;
            if let Some(kind @ (Kind::Cursor | Kind::ResultSet)) = self.kind(&to.name) {
                let value = start + colon + 2;
                if self.is(value, "ASYNC") {
                    return Err(not_yet("ASYNC"));
                }
                if kind == Kind::Cursor {
                    return Err(unknown(&to));
                }
                if !self.is_token(value, &Token::LParen) {
                    return Err(match self.tokens.get(value).map(|t| &t.token) {
                        Some(Token::Word(_)) if !self.is(value, "NULL") => self.unexpected(value),
                        _ => SfError::new(
                            "002088",
                            "22000",
                            "SQL compilation error:\nInvalid expression value (1) for assignment.",
                        ),
                    });
                }
                let value = Box::new(self.in_brackets(value, end)?);
                return Ok(Step::AssignRows { to, value });
            }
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
            if self.is(start + 1, "TABLE") {
                return self.return_table();
            }
            self.at = end;
            if end == start + 2
                && let Ok(name) = self.reference(start + 1)
                && let Some(kind @ (Kind::Cursor | Kind::ResultSet)) = self.kind(&name.name)
            {
                return Err(returned_whole(
                    &name,
                    kind == Kind::Cursor,
                    self.place(start),
                ));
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
        if ["OPEN", "FETCH", "CLOSE"]
            .iter()
            .any(|word| self.is(start, word))
        {
            return self.cursor();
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
        if self.is(start, "CALL") || self.with_items().is_some() {
            return self.call();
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
        // The variable or row is one in the loop only.
        self.kinds.push(BTreeMap::new());
        let step = self.for_loop_in_scope(depth);
        self.kinds.pop();
        step
    }

    fn for_loop_in_scope(&mut self, depth: usize) -> SfResult<Step> {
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
            // A cursor or `RESULTSET` by its name, or else any expression that gives an
            // array or an object. `REVERSE` isn't a word of the latter (recorded).
            let held = (end == self.at + 1)
                .then(|| self.name(self.at).ok())
                .flatten()
                .and_then(|name| self.kind(&name))
                .is_some_and(|kind| kind != Kind::Other);
            if held {
                let over = self.reference(self.at)?;
                self.check_visible(&over)?;
                if reverse {
                    return Err(self.unexpected(self.at + 1));
                }
                self.at = end;
                self.declare(&name, Kind::Other);
                let (steps, label) = self.body(depth, "FOR")?;
                return Ok(Step::ForRows {
                    name,
                    over,
                    steps,
                    label,
                    place: self.place(start),
                });
            }
            // The expression reads the new variable, which is NULL (recorded).
            self.declare(&name, Kind::Other);
            let values = self.expression(self.at - usize::from(reverse), end)?;
            self.at = end;
            let (steps, label) = self.body(depth, "FOR")?;
            return Ok(Step::ForEach {
                name,
                values,
                steps,
                label,
                place: self.place(start),
            });
        }
        let from = self.expression(self.at, to_at)?;
        let to = self.expression(to_at + 1, end)?;
        self.at = end;
        self.declare(&name, Kind::Other);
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
            using = self.variables()?;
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
            field: None,
            written: String::new(),
            is_count: false,
            offsets: None,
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

    /// The tokens from `from` to `to`, with a `?` for each `:x`, and no other.
    fn fragment(&self, from: usize, to: usize) -> SfResult<Fragment> {
        let unnamed_at = (from..to).find(|at| {
            matches!(&self.tokens[*at].token, Token::Placeholder(text) if !text.starts_with('$'))
        });
        match unnamed_at {
            Some(at) => Err(unnamed(self.place(at))),
            None => self.replaced(from, to),
        }
    }

    fn replaced(&self, from: usize, to: usize) -> SfResult<Fragment> {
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
            if self.is_bind(at) && at + 1 < to {
                let mut name = self.reference(at + 1)?;
                name.at = self.tokens[at].start - start;
                name.length = self.tokens[at + 1].end - self.tokens[at].start;
                let written = self.tokens[at + 1].start..self.tokens[at + 1].end;
                name.written = self.sql.get(written).unwrap_or_default().to_string();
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
                name.offsets = (name.is_count && !self.is_token(at - 1, &Token::RArrow))
                    .then(|| self.is(at - 1, "OFFSET"));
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
        if self.is_outline {
            return self.replaced(from, to);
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
        for (name, field, at) in names.found {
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
            let found = (from..to).find(|at| self.tokens[*at].place == place);
            // `r.a` is three tokens.
            let last = found.map(|at| at + if field.is_some() { 2 } else { 0 });
            let (Some(token), Some(last)) = (
                found.map(|at| &self.tokens[at]),
                last.and_then(|at| self.tokens.get(at)),
            ) else {
                return Err(SfError::internal("the place of a name in an expression"));
            };
            fragment.names.push(Reference {
                name,
                place,
                field,
                written: String::new(),
                is_count: false,
                offsets: None,
                at: token.start - start,
                length: last.end - token.start,
            });
        }
        fragment.names.sort_by_key(|name| name.at);
        fragment.has_query = names.has_query;
        for t in &self.tokens[from..to] {
            if let Token::Placeholder(text) = &t.token
                && let Some(name) = text.strip_prefix('$')
                // `$1` is a column.
                && !name.starts_with(|c: char| c.is_ascii_digit())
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
        // A body that is a block has its own `;`.
        let body = block_body(&self.tokens[start..]);
        let end = self.semicolon(body.map_or(start, |(_, last)| start + last))?;
        if start == end {
            return Err(self.unexpected(start));
        }
        self.at = end;
        // Of a chain of the pipe operator, only the last statement has an `INTO`.
        let mut last = start;
        loop {
            let arrow = self.find(last, &|at| self.is_token(at, &Token::LongArrow));
            // `find` also stops at a `;`, of which a body that is a block has many.
            if arrow >= end || !self.is_token(arrow, &Token::LongArrow) {
                break;
            }
            last = arrow + 1;
        }
        let queries = self.is(last, "SELECT") || self.is(last, "WITH");
        let into_at = if queries {
            self.find(last, &|at| self.is(at, "INTO")).min(end)
        } else {
            end
        };
        // The body is taken as written: what looks like a variable there is its own.
        let read = body.map_or(end, |(first, _)| start + first);
        let mut statement = self.fragment(start, read)?;
        if read < end {
            let written = self.tokens[read - 1].end..self.tokens[end].start;
            statement.text.push_str(&self.sql[written]);
        }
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
            let selects = pipe(&statement.text).and_then(|links| links.last().map(Link::outline));
            if let Some(values) = columns(selects.as_deref().unwrap_or(&statement.text))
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
        if self.is_outline {
            return Ok(());
        }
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
        let texts = pipe(&statement.text).map_or_else(
            || vec![statement.text.clone()],
            |links| links.iter().map(Link::outline).collect(),
        );
        // Snowflake counts the place of a syntax error from the start of the block.
        // The `ALTER` of a stream, a pipe or a secret is read where it stands there
        // (#1654, #1660).
        let placed = self.is(start, "ALTER")
            && ["STREAM", "PIPE", "SECRET"]
                .iter()
                .any(|ty| self.is(start + 1, ty));
        let before = if placed {
            let place = statement.place;
            let lines = usize::try_from(place.line.saturating_sub(1)).unwrap_or(0);
            let columns = usize::try_from(place.position).unwrap_or(0);
            "\n".repeat(lines) + &" ".repeat(columns)
        } else {
            String::new()
        };
        for text in texts {
            match crate::compile(&(before.clone() + &text)) {
                Err(e) if crate::refused_when_read(&e) || e.code.starts_with("SNOWMOCK") => {
                    return Err(e);
                }
                _ => {}
            }
        }
        Ok(())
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

fn unknown(name: &Reference) -> SfError {
    SfError::new(
        "000904",
        "42000",
        format!(
            "SQL compilation error: error line {} at position {}\ninvalid identifier '{}'",
            name.place.line, name.place.position, name.name
        ),
    )
}

/// Snowflake's error for the `RETURN` of a cursor or a `RESULTSET` without `TABLE`.
fn returned_whole(name: &Reference, is_cursor: bool, place: Place) -> SfError {
    let error = |code: &str, sqlstate: &str, detail: &str| {
        SfError::new(
            code,
            sqlstate,
            format!(
                "SQL compilation error: error line {} at position {}\n {detail}",
                place.line, place.position
            ),
        )
    };
    if is_cursor {
        let detail = format!("Invalid use of cursor '{}'.", name.name);
        error("092224", "42601", &detail)
    } else {
        let detail = "return resultset need to be wrapped with table";
        error("092227", "P0000", detail)
    }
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
    /// Each with its column, if it is a row.
    found: Vec<(String, Option<String>, Location)>,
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
                self.found
                    .push((crate::names::canon(id), None, id.span.start));
            }
            Expr::CompoundIdentifier(ids) => {
                let [row, column] = ids.as_slice() else {
                    self.failure = Some(not_yet("a name with more than two parts"));
                    return ControlFlow::Break(());
                };
                let (row_name, column) = (crate::names::canon(row), crate::names::canon(column));
                self.found.push((row_name, Some(column), row.span.start));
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

#[cfg(test)]
mod statement_tests {
    use super::statements;

    #[test]
    fn a_text_is_cut_where_a_statement_ends() {
        let cases: [(&str, &[&str]); 11] = [
            ("select 1", &["select 1"]),
            ("select 1;;", &["select 1"]),
            ("select 1; -- c;", &["select 1"]),
            (";", &[]),
            (
                "put file:///tmp/a/*.csv @s; select 1",
                &["put file:///tmp/a/*.csv @s", "select 1"],
            ),
            ("select ';'; select $$;$$", &["select ';'", "select $$;$$"]),
            (
                "list @s/a//b; select 'é;'; x",
                &["list @s/a//b", "select 'é;'", "x"],
            ),
            (
                "begin return 1; end; declare x int; begin null; end",
                &["begin return 1; end", "declare x int; begin null; end"],
            ),
            ("begin; commit", &["begin", "commit"]),
            (
                "create task k as begin select 1; end; select 2",
                &["create task k as begin select 1; end", "select 2"],
            ),
            ("select 'open; select 2", &["select 'open; select 2"]),
        ];
        for (sql, expected) in cases {
            assert_eq!(statements(sql), expected, "{sql}");
        }
    }
}
