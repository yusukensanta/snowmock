//! How deep and how long a statement can be.
//!
//! Everything that reads a parsed statement recurses over it: once for each level of
//! an expression, a set operation or a join, and a chain such as `a + b + c` is as
//! many levels deep as it has operators. A statement runs on a thread with a large
//! stack (`snowmock_core::stack`), and [`parse`] turns away what would not fit in it:
//!
//! - before it builds a tree, one that could be too deep to read or even to drop
//!   ([`Shape`]);
//! - then one with more than [`LEVELS`] levels, or [`CONDITIONS`] in `AND`s and `OR`s.
//!
//! The first is what keeps the process alive. It doesn't depend on what a word means, and
//! the stack holds the deepest tree that it lets pass, also where the parser calls itself
//! without counting. The second is exact, and is what a user meets. The thread's stack is
//! as large as the words of the statement can need ([`stack_size`]).
//!
//! Long chains of `AND` or `OR` are common in generated SQL, so those are made shallow
//! instead ([`balance`]). The engine then takes time in proportion to their length.

use std::cell::Cell;
use std::collections::HashMap;
use std::ops::ControlFlow;

use crate::walk::VisitMut;
use snowmock_core::{SfError, SfResult, stack};
use sqlparser::ast::{
    BinaryOperator, Expr, Ident, JoinConstraint, JoinOperator, ObjectName, ObjectNamePart, Query,
    Select, SelectItem, SetExpr, Statement, TableFactor, Value, VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;

use crate::literals::Tokenizer;
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::like_any;
use crate::qualify;
use crate::{alter_actions, key_options};

/// The most tokens between two commas. All of them can form one chain, in which a level
/// takes two or more.
const TOKENS: usize = 400_000;

/// The most set operators in one bracket, before the exact count of [`LEVELS`]. More than
/// that one, as a name can be spelled like an operator.
const SET_OPERATORS: usize = 10_000;

/// The most `JOIN`s in one bracket, before the exact count. They are the most expensive to
/// parse: 7 kB of stack for each, so 100 MB.
const JOINS: usize = 15_000;

/// The most queries and statements in a text, for the memory that their trees take.
const QUERIES: usize = 50_000;

/// The most brackets inside each other. The parser allows fewer levels than this, but
/// doesn't count them in every place.
const BRACKETS: usize = 200;

/// The levels of nesting that the parser takes at least.
const NESTING: usize = 45;

/// The most levels, other than those of `AND` and `OR`.
const LEVELS: usize = 1000;

/// The most levels of the select lists on the way to a table. The engine puts the
/// expressions of one query into those of the query that reads it.
const ITEMS: usize = 2000;

/// The most conditions in `AND`s and `OR`s inside each other. Snowflake runs 10,000 and
/// not 50,000.
const CONDITIONS: usize = 12_000;

/// The most tables, each as often as the statement reads it: `WITH` queries that read the
/// one before them twice double it each time.
const TABLES: usize = 50_000;

/// The most expressions that the engine makes of those in `WITH` queries by planning them
/// more than once.
const COPIES: usize = 1_000_000;

/// The most columns that the keys of full joins become, one for each table wherever a key
/// is read. The engine needs a gigabyte to plan these.
const MERGED: usize = 50_000;

/// The most other columns that a statement with a `USING` or `NATURAL` join names once its
/// wildcards and keys are written out.
const WRITTEN: usize = 200_000;

/// The most columns that wildcards become where they repeat a name, those of a `WITH` query
/// as often as it is read, since the engine plans it each time. Three such statements at once
/// fit in 512 MB with 12,000 each, and not always with 24,000.
const REPEATED: usize = 12_500;

/// The most columns that the wildcards of subqueries and `WITH` queries read, looked at to
/// find those repeats: `WITH` queries that read the one before them twice double them.
const READ: usize = 1_000_000;

/// The most columns that a short statement is written out to.
const SHORT_WRITTEN: usize = 500;

/// The most that are looked at for it: only names, so this can be more.
const SHORT_READ: usize = 20_000;

/// The conditions from which a chain is balanced, with those of the chains around it.
/// Shorter ones stay as they are written.
const LONG: usize = 500;

/// The longest text of a short statement, in bytes, and the most words and operators in
/// it.
const SHORT_TEXT: usize = 1000;
const SHORT_WORDS: usize = 80;

/// The stack for a word or an operator. The most that was measured is 106 kB in a debug
/// build and 16.5 kB in a release build, for the types in `a::timestamp_ltz::time` and
/// more such casts. This is half as much again.
const WORD_STACK: usize = if cfg!(debug_assertions) {
    160 << 10
} else {
    24 << 10
};

/// The stack for brackets, up to where the parser stops. The most that was measured in a
/// debug build is 3 MB without a word for each, and 5 MB for 40 function calls, whose names
/// count too. A release build needs 1 MB.
const NESTED_STACK: usize = if cfg!(debug_assertions) {
    4 << 20
} else {
    2 << 20
};

/// Parses `sql`, if it is not too deep or too long, and balances its long chains of
/// conditions.
///
/// # Errors
/// - `001003` / `42000` when the text does not parse.
/// - `001796` / `42601` for too many conditions, `SNOWMOCK-0001` / `0A000` for other
///   statements that are too deep.
pub(crate) fn parse(sql: &str) -> SfResult<Vec<Statement>> {
    parse_with_keys(sql).map(|(statements, _)| statements)
}

/// What the parser takes and Snowflake doesn't (recorded 2026-12-26), where the
/// parsed statement no longer tells it apart: `LIMIT ALL`, `OFFSET` on the wrong
/// side of a `LIMIT` or a `FETCH`, and `TRIM(FROM …)`.
fn clause_order(tokens: &[TokenWithSpan]) -> SfResult<()> {
    let words: Vec<&Token> = tokens
        .iter()
        .map(|t| &t.token)
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    let word = |at: usize| match words.get(at) {
        Some(Token::Word(w)) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
        _ => String::new(),
    };
    let count = |at: usize| {
        matches!(
            words.get(at),
            Some(Token::Number(..) | Token::SingleQuotedString(_) | Token::Placeholder(_))
        ) || word(at) == "NULL"
    };
    // Where a count at `at`, with its words, ends.
    let behind = |at: usize| at + 1 + usize::from(matches!(word(at + 1).as_str(), "ROW" | "ROWS"));
    let wrong = |found: &str| {
        Err(SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\nsyntax error: unexpected '{found}'"),
        ))
    };
    for at in 0..words.len() {
        match word(at).as_str() {
            "LIMIT" if word(at + 1) == "ALL" => return wrong("all"),
            "TRIM" if words.get(at + 1) == Some(&&Token::LParen) && word(at + 2) == "FROM" => {
                return wrong("from");
            }
            "OFFSET" if count(at + 1) && word(behind(at + 1)) == "LIMIT" => return wrong("limit"),
            "FETCH" => {
                let at = at + 1 + usize::from(matches!(word(at + 1).as_str(), "FIRST" | "NEXT"));
                if count(at) {
                    let next = behind(at) + usize::from(word(behind(at)) == "ONLY");
                    if word(next) == "OFFSET" {
                        return wrong("offset");
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `FROM <table> RESAMPLE (USING …)`, which makes rows that the engine has no
/// operator for. Without this the parser calls a valid query a syntax error.
fn resample(tokens: &[TokenWithSpan]) -> SfResult<()> {
    let mut words = tokens
        .iter()
        .map(|t| &t.token)
        .filter(|t| !matches!(t, Token::Whitespace(_)));
    let is = |token: &Token, word: &str| {
        matches!(token, Token::Word(w)
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    };
    let (mut before, mut last) = (None::<&Token>, None::<&Token>);
    let found = words.any(|token| {
        let found = before.is_some_and(|t| is(t, "resample"))
            && last == Some(&Token::LParen)
            && is(token, "using");
        (before, last) = (last, Some(token));
        found
    });
    if found {
        return Err(SfError::not_supported("RESAMPLE"));
    }
    Ok(())
}

/// [`parse`], and what the statement has written behind its keys.
///
/// # Errors
/// Those of [`parse`], and those of [`key_options::take`].
pub(crate) fn parse_with_keys(sql: &str) -> SfResult<(Vec<Statement>, key_options::Written)> {
    let dialect = SnowflakeDialect {};
    let mut tokens = Tokenizer::new(sql)
        .tokenize_with_location()
        .map_err(|e| syntax(&e.into()))?;
    let shape = Shape::of(&tokens);
    shape.check()?;
    clause_order(&tokens)?;
    resample(&tokens)?;
    let optional = alter_actions::take(sql, &mut tokens)?;
    let mut keys = key_options::take(&mut tokens)?;
    keys.optional = optional;
    // Before the pass that looks for the `FROM` of the select list.
    crate::nth_from::rewrite(&mut tokens);
    crate::directed_join::take(&mut tokens);
    qualify::without_from(&mut tokens);
    crate::sample::wrap_table_functions(&mut tokens);
    crate::from_values::wrap(&mut tokens);
    crate::table_query::rewrite(&mut tokens);
    crate::star::braced(&mut tokens);
    let priors = crate::prior_brackets::take(&mut tokens);
    let mut statements = Parser::new(&dialect)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .map_err(|e| {
            let mut error = shape.error(&e);
            error.message = error.message.replace(crate::prior_brackets::CALL, "PRIOR");
            error
        })?;
    for statement in &mut statements {
        settle(statement)?;
        // After `settle`, which bounds how deep a walk goes.
        if priors {
            crate::prior_brackets::restore(statement);
        }
        like_any::expand(statement)?;
    }
    Ok((statements, keys))
}

/// The next item of a select list, as [`parse`] leaves it in a statement that it has
/// parsed before. `None` if there is none.
pub(crate) fn parse_item(parser: &mut Parser<'_>) -> Option<SelectItem> {
    let mut item = parser.parse_select_item().ok()?;
    settle(&mut item).ok()?;
    crate::prior_brackets::restore(&mut item);
    like_any::expand(&mut item).ok()?;
    Some(item)
}

/// The select list of the one statement, a `SELECT`.
fn projection(statements: &mut [Statement]) -> Option<&mut Vec<SelectItem>> {
    let [Statement::Query(query)] = statements else {
        return None;
    };
    match &mut *query.body {
        SetExpr::Select(select) => Some(&mut select.projection),
        _ => None,
    }
}

/// The one item of a select list that `text` is, without its name, printed
/// as this crate prints a statement.
pub(crate) fn unnamed_item(text: &str) -> SfResult<String> {
    let mut statements = parse(&format!("SELECT {text}"))?;
    // Anything but the list, such as a LIMIT, would be lost.
    let mut bare = parse("SELECT 1")?;
    let projection = projection(&mut statements)
        .cloned()
        .ok_or_else(|| SfError::internal("a select list is no SELECT"))?;
    if let Some(list) = self::projection(&mut bare) {
        list.clone_from(&projection);
    }
    if bare != statements {
        return Err(SfError::new(
            "001003",
            "42000",
            "SQL compilation error:\nsyntax error: expected ',' or FROM after an item of the SELECT",
        ));
    }
    match <[SelectItem; 1]>::try_from(projection) {
        Ok([SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }]) => {
            Ok(crate::print::sql_text(expr))
        }
        _ => Err(SfError::not_supported(
            "an item of a COPY transformation that is not an expression",
        )),
    }
}

/// The stack that reading, planning and dropping `sql` can need. `sql` can be the text of a
/// statement or what it becomes for the engine.
///
/// Every level of a tree comes from a word or an operator, whatever its commas and
/// brackets say, so those are counted, and each counts as the most expensive level. Values
/// and brackets don't count, so that a long `INSERT` stays cheap; the parser limits how
/// deep brackets can be.
#[must_use]
pub fn stack_size(sql: &str) -> usize {
    let Some(words) = words(sql) else {
        return stack::STATEMENT;
    };
    (NESTED_STACK + words * WORD_STACK).clamp(stack::ORDINARY, stack::STATEMENT)
}

/// Whether planning `sql` can take much memory, time or stack as far as its text tells: a
/// statement with a long text, or with many words in a short one.
#[must_use]
pub fn is_large(sql: &str) -> bool {
    sql.len() > SHORT_TEXT || words(sql).is_none_or(|words| words > SHORT_WORDS)
}

/// The words and operators of `sql`, or `None` if it can't be read.
fn words(sql: &str) -> Option<usize> {
    let tokens = Tokenizer::new(sql).tokenize().ok()?;
    let counts = |token: &&Token| {
        !matches!(
            token,
            Token::Whitespace(_)
                | Token::Comma
                | Token::Period
                | Token::SemiColon
                | Token::Number(..)
                | Token::SingleQuotedString(_)
                | Token::LParen
                | Token::RParen
        )
    };
    Some(tokens.iter().filter(counts).count())
}

/// Counts the columns that a query is written out to, over all the passes that do so
/// (`using.rs`, `QualifyWildcards` in `query.rs` and `unnamed.rs`). Each of them counts
/// before it copies, so that nobody has to estimate it, and stops when it is too much.
#[derive(Debug)]
pub(crate) struct Budget {
    /// The most of each.
    most: Columns,
    used: Cell<Columns>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Columns {
    /// Those that the keys of full joins become.
    merged: usize,
    /// The others that a statement with a `USING` or `NATURAL` join names.
    written: usize,
    /// Those of wildcards that repeat a name.
    repeated: usize,
    /// The same with those that a `RENAME` writes out. Only a short statement has a limit
    /// for them.
    expanded: usize,
    /// Those whose names are looked at.
    read: usize,
}

/// The columns that are written out in a query and in all that it reads, those of a `WITH`
/// query each time, as the engine plans it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Planned {
    /// Those with a limit: of wildcards in a subquery or `WITH` query that repeat a name.
    pub(crate) repeated: usize,
    /// The same with those of a wildcard beside a column of its name (`*, 1 AS id`).
    pub(crate) expanded: usize,
}

impl Budget {
    fn new(most: Columns) -> Self {
        Self {
            most,
            used: Cell::default(),
        }
    }

    /// What any statement may take.
    pub(crate) fn full() -> Self {
        Self::new(Columns {
            merged: MERGED,
            written: WRITTEN,
            repeated: REPEATED,
            expanded: usize::MAX,
            read: READ,
        })
    }

    /// What one may take that isn't planned as a large one.
    pub(crate) fn short() -> Self {
        Self::new(Columns {
            merged: SHORT_WRITTEN,
            written: SHORT_WRITTEN,
            repeated: SHORT_WRITTEN,
            expanded: SHORT_WRITTEN,
            read: SHORT_READ,
        })
    }

    fn uses(&self, more: Columns) -> bool {
        let used = self.used.get();
        self.used.set(Columns {
            merged: used.merged.saturating_add(more.merged),
            written: used.written.saturating_add(more.written),
            repeated: used.repeated.saturating_add(more.repeated),
            expanded: used.expanded.saturating_add(more.expanded),
            read: used.read.saturating_add(more.read),
        });
        self.check().is_ok()
    }

    /// Counts `columns` that a key of full joins becomes. Whether they are not too many.
    pub(crate) fn merges(&self, columns: usize) -> bool {
        self.uses(Columns {
            merged: columns,
            ..Columns::default()
        })
    }

    /// Counts `columns` of a statement that merges keys. Whether they are not too many.
    pub(crate) fn writes(&self, columns: usize) -> bool {
        self.uses(Columns {
            written: columns,
            ..Columns::default()
        })
    }

    /// Counts `columns` that wildcards become as they repeat a name. Whether they are not
    /// too many.
    pub(crate) fn repeats(&self, columns: usize) -> bool {
        self.uses(Columns {
            repeated: columns,
            expanded: columns,
            ..Columns::default()
        })
    }

    /// Counts `columns` that a wildcard with a `RENAME` becomes. Whether they are not too
    /// many.
    pub(crate) fn renames(&self, columns: usize) -> bool {
        self.uses(Columns {
            expanded: columns,
            ..Columns::default()
        })
    }

    /// Whether a query may be planned for which `planned` is written out. If not, there are
    /// too many.
    pub(crate) fn plans(&self, planned: Planned) -> bool {
        let over = |columns, most| if columns > most { columns } else { 0 };
        self.uses(Columns {
            repeated: over(planned.repeated, self.most.repeated),
            expanded: over(planned.expanded, self.most.expanded),
            ..Columns::default()
        })
    }

    /// Counts `columns` whose names are looked at. Whether they are not too many.
    pub(crate) fn reads(&self, columns: usize) -> bool {
        self.uses(Columns {
            read: columns,
            ..Columns::default()
        })
    }

    /// Whether `columns` could be written out, without counting them.
    pub(crate) fn fits(&self, columns: usize) -> bool {
        self.used.get().written.saturating_add(columns) <= self.most.written
    }

    pub(crate) fn has_repeats(&self) -> bool {
        self.used.get().repeated > 0
    }

    /// Fails when there were too many.
    pub(crate) fn check(&self) -> SfResult<()> {
        let used = self.used.get();
        if used.merged > self.most.merged {
            return Err(too_many_keys());
        }
        if used.written > self.most.written {
            return Err(too_many_columns());
        }
        if used.repeated > self.most.repeated
            || used.expanded > self.most.expanded
            || used.read > self.most.read
        {
            return Err(too_many_repeats());
        }
        Ok(())
    }
}

/// Fails if `query` is too deep or too large, after a rewrite that adds to it.
pub(crate) fn check(query: &mut Query) -> SfResult<()> {
    settle(query)
}

/// [`parse`] for an expression alone.
pub(crate) fn parse_expr(sql: &str) -> SfResult<Expr> {
    let dialect = SnowflakeDialect {};
    let mut tokens = Tokenizer::new(sql)
        .tokenize_with_location()
        .map_err(|e| syntax(&e.into()))?;
    let shape = Shape::of(&tokens);
    shape.check()?;
    crate::nth_from::rewrite(&mut tokens);
    crate::directed_join::take(&mut tokens);
    crate::from_values::wrap(&mut tokens);
    crate::table_query::rewrite(&mut tokens);
    let mut expr = Parser::new(&dialect)
        .with_tokens_with_locations(tokens)
        .parse_expr()
        .map_err(|e| shape.error(&e))?;
    settle(&mut expr)?;
    like_any::expand(&mut expr)?;
    Ok(expr)
}

fn syntax(e: &ParserError) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error: {e}"),
    )
}

fn too_many_conditions() -> SfError {
    SfError::new(
        "001796",
        "42601",
        "SQL compilation error: error line 1 at position 0\nstatement is too large",
    )
}

fn too_deep() -> SfError {
    SfError::not_supported(format!(
        "a statement with more than {LEVELS} operators, joins or set operations on each other"
    ))
}

fn too_many_copies() -> SfError {
    SfError::not_supported(format!(
        "a statement whose WITH queries read each other so often (more than {TABLES} tables or \
         {COPIES} expressions in all)"
    ))
}

/// The error for the joins that merge their keys (`using.rs`).
fn too_many_keys() -> SfError {
    SfError::not_supported(format!(
        "a statement that reads the keys of USING and NATURAL joins so often (more than \
         {MERGED} columns in all)"
    ))
}

fn too_many_columns() -> SfError {
    SfError::not_supported(format!(
        "a statement with a USING or NATURAL join, or a wildcard with options, whose wildcards and keys name more than \
         {WRITTEN} columns"
    ))
}

fn too_many_repeats() -> SfError {
    SfError::not_supported(format!(
        "a statement whose subqueries have so many columns (more than {REPEATED} in wildcards \
         that repeat a name, each as often as it is read, or {READ} in all)"
    ))
}

fn too_many_queries() -> SfError {
    SfError::not_supported(format!(
        "a text with more than {QUERIES} queries or statements"
    ))
}

fn too_nested() -> SfError {
    SfError::not_supported("a statement nested this deep (about 50 levels at most)")
}

/// What some tokens hold, counted so that no tree can be deeper than this allows.
///
/// Words are not told apart from names spelled the same (`t.union`, `1 AS end`): the
/// parser decides that by rules of its own, and a name taken for an operator only
/// makes a count too high. Nothing that a word can be makes one too low.
#[derive(Debug, Default, PartialEq, Eq)]
struct Shape {
    /// The most tokens between two commas of one bracket, with those of the brackets
    /// inside.
    tokens: usize,
    /// The `AND`s and `OR`s in them.
    conditions: usize,
    /// The set operators in one bracket, also past commas, with those of the brackets
    /// inside.
    set_operators: usize,
    /// The `JOIN`s, counted in the same way: the parser calls itself for each in
    /// `a JOIN b JOIN c …`. Also the `|`s of a `MATCH_RECOGNIZE` pattern, where it does so
    /// too.
    joins: usize,
    /// The brackets inside each other.
    brackets: usize,
    /// The queries and statements.
    queries: usize,
    /// The brackets, `CASE`s and `NOT`s inside each other. Only for the text of an error.
    nesting: usize,
}

/// An open bracket.
#[derive(Default)]
struct Open {
    /// The tokens and conditions since the last comma: a new element of a list is not a
    /// level below the one before it.
    tokens: usize,
    conditions: usize,
    /// The most of them in a bracket that these contain.
    inner: (usize, usize),
    /// The most of them in all elements.
    most: (usize, usize),
    /// The set operators and joins since the last semicolon, and the most of them in a
    /// bracket that these contain.
    links: (usize, usize),
    inner_links: (usize, usize),
    /// The `CASE`s without an `END` yet.
    cases: usize,
    /// The `NOT`s just read.
    nots: usize,
}

impl Open {
    fn next_element(&mut self) {
        let this = (self.tokens + self.inner.0, self.conditions + self.inner.1);
        self.most = (self.most.0.max(this.0), self.most.1.max(this.1));
        (self.tokens, self.conditions, self.inner) = (0, 0, (0, 0));
    }

    /// The set operators and the joins, with those inside.
    fn all_links(&self) -> (usize, usize) {
        (
            self.links.0 + self.inner_links.0,
            self.links.1 + self.inner_links.1,
        )
    }
}

impl Shape {
    fn of(tokens: &[TokenWithSpan]) -> Self {
        let mut shape = Self::default();
        let mut open = vec![Open::default()];
        // The `CASE`s and `NOT`s around the last open bracket.
        let mut around = 0;
        for token in tokens {
            let Some(last) = open.last_mut() else { break };
            let keyword = match &token.token {
                Token::Whitespace(_) => continue,
                Token::Word(word) => word.keyword,
                _ => Keyword::NoKeyword,
            };
            last.tokens += 1;
            match (&token.token, keyword) {
                (Token::LParen | Token::LBracket | Token::LBrace, _) => {
                    around += last.cases + last.nots;
                    open.push(Open::default());
                }
                (Token::RParen | Token::RBracket | Token::RBrace, _) => {
                    close(&mut open, &mut around);
                }
                (Token::Comma, _) => last.next_element(),
                (Token::SemiColon, _) => {
                    last.next_element();
                    shape.add_links(last.all_links());
                    (last.links, last.inner_links) = ((0, 0), (0, 0));
                    shape.queries += 1;
                }
                (Token::Pipe, _) | (_, Keyword::JOIN) => last.links.1 += 1,
                (_, Keyword::NOT) => last.nots += 1,
                _ => {
                    last.nots = 0;
                    match keyword {
                        Keyword::AND | Keyword::OR => last.conditions += 1,
                        Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT | Keyword::MINUS => {
                            last.links.0 += 1;
                        }
                        Keyword::SELECT => shape.queries += 1,
                        Keyword::CASE => last.cases += 1,
                        Keyword::END => last.cases = last.cases.saturating_sub(1),
                        _ => {}
                    }
                }
            }
            shape.brackets = shape.brackets.max(open.len() - 1);
            if let Some(last) = open.last() {
                let nesting = open.len() - 1 + around + last.cases + last.nots;
                shape.nesting = shape.nesting.max(nesting);
            }
        }
        while open.len() > 1 {
            close(&mut open, &mut around);
        }
        if let Some(mut whole) = open.pop() {
            whole.next_element();
            shape.add_links(whole.all_links());
            (shape.tokens, shape.conditions) = whole.most;
        }
        shape
    }

    fn add_links(&mut self, links: (usize, usize)) {
        self.set_operators = self.set_operators.max(links.0);
        self.joins = self.joins.max(links.1);
    }

    /// Fails for what must not be parsed.
    fn check(&self) -> SfResult<()> {
        if self.brackets > BRACKETS {
            return Err(too_nested());
        }
        if self.queries > QUERIES {
            return Err(too_many_queries());
        }
        if self.set_operators > SET_OPERATORS || self.joins > JOINS {
            return Err(too_deep());
        }
        if self.tokens > TOKENS {
            return Err(if self.conditions > CONDITIONS {
                too_many_conditions()
            } else {
                too_deep()
            });
        }
        Ok(())
    }

    /// The error for tokens that don't parse because of `e`. The parser tries some
    /// things in more than one way, so what it says of a statement that is too deep can
    /// be about something else.
    fn error(&self, e: &ParserError) -> SfError {
        if *e == ParserError::RecursionLimitExceeded || self.nesting > NESTING {
            return too_nested();
        }
        syntax(e)
    }
}

/// Ends the last open bracket, if there is one.
fn close(open: &mut Vec<Open>, around: &mut usize) {
    if open.len() < 2 {
        return;
    }
    let Some(mut inner) = open.pop() else { return };
    inner.next_element();
    if let Some(outer) = open.last_mut() {
        outer.inner.0 = outer.inner.0.max(inner.most.0);
        outer.inner.1 = outer.inner.1.max(inner.most.1);
        let links = inner.all_links();
        outer.inner_links.0 = outer.inner_links.0.max(links.0);
        outer.inner_links.1 = outer.inner_links.1.max(links.1);
        *around -= outer.cases + outer.nots;
        outer.nots = 0;
    }
}

/// Fails if `node` has too many levels, and balances its long chains of conditions.
fn settle(node: &mut impl VisitMut) -> SfResult<()> {
    match node.visit(&mut Depth::default()) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}

/// How deep and how large a query is, with what it reads.
#[derive(Clone, Copy, Default)]
struct Cost {
    levels: usize,
    /// The levels of the select lists on the way to a table.
    items: usize,
    /// The conditions of the `WHERE`, `HAVING` and `ON` clauses on the way to a table. The
    /// engine moves them down to it, so that they become one `AND`.
    filters: usize,
    /// The tables it reads, each as often as it does, and the `SELECT`s without one.
    tables: usize,
    /// The expressions, those of a `WITH` query as often as it is read.
    expressions: usize,
}

/// A query being visited, or the whole statement.
#[derive(Default)]
struct Frame {
    /// Its `WITH` queries that are still to be visited, the last one first. They come
    /// before any other query in it.
    with: Vec<String>,
    /// Its name, if it is a `WITH` query itself.
    name: Option<String>,
    /// What is around it.
    around: Cost,
    /// The levels it adds for itself.
    own: usize,
    /// The most levels and filters at any place in it, with those around it, and the
    /// tables read so far.
    most: Cost,
    /// What the names of its `WITH` queries stood for outside of it.
    hidden: Vec<(String, Option<Cost>)>,
}

/// What a `SELECT` or a table adds to the levels around what is in it.
#[derive(Default)]
struct Added {
    levels: usize,
    filters: usize,
    /// The levels of a select list, which is visited before the tables, and whether that
    /// is still so.
    items: usize,
    in_items: bool,
}

/// The levels around what is visited.
struct Depth {
    levels: usize,
    /// The expressions around it, in all queries.
    expressions: usize,
    /// The expressions visited so far.
    visited: usize,
    items: usize,
    filters: usize,
    conditions: usize,
    /// The `AND`s and `OR`s around it in the tree, after grouping.
    joints: usize,
    /// The queries around it, after one for the statement.
    frames: Vec<Frame>,
    /// The `WITH` queries that can be read here. The engine plans one anew for each
    /// place that reads it.
    with: HashMap<String, Cost>,
    /// Each `SELECT` and table around it.
    added: Vec<Added>,
    /// The conditions that each `AND` and `OR` around it adds.
    joined: Vec<usize>,
}

impl Default for Depth {
    fn default() -> Self {
        Self {
            levels: 0,
            expressions: 0,
            visited: 0,
            items: 0,
            filters: 0,
            conditions: 0,
            joints: 0,
            frames: vec![Frame::default()],
            with: HashMap::new(),
            added: Vec::new(),
            joined: Vec::new(),
        }
    }
}

impl Depth {
    /// Fails if there is too much around this place, with `cost` below it.
    fn reach(&mut self, cost: Cost) -> ControlFlow<SfError> {
        let levels = self.levels + cost.levels;
        let items = self.items + cost.items;
        let filters = self.filters + cost.filters;
        if levels > LEVELS || items > ITEMS {
            return ControlFlow::Break(too_deep());
        }
        if filters > CONDITIONS {
            return ControlFlow::Break(too_many_conditions());
        }
        if let Some(frame) = self.frames.last_mut() {
            frame.most.levels = frame.most.levels.max(levels);
            frame.most.items = frame.most.items.max(items);
            frame.most.filters = frame.most.filters.max(filters);
            frame.most.tables += cost.tables;
            frame.most.expressions += cost.expressions;
            // Those written once are the statement's own length.
            let copies = frame.most.expressions.saturating_sub(self.visited);
            if frame.most.tables > TABLES || copies > COPIES {
                return ControlFlow::Break(too_many_copies());
            }
        }
        ControlFlow::Continue(())
    }

    fn enter(&mut self, added: Added) -> ControlFlow<SfError> {
        self.levels += added.levels;
        self.filters += added.filters;
        self.added.push(added);
        self.reach(Cost::default())
    }

    fn leave(&mut self) -> ControlFlow<SfError> {
        let added = self.added.pop().unwrap_or_default();
        self.levels -= added.levels;
        self.filters -= added.filters;
        if !added.in_items {
            self.items -= added.items;
        }
        ControlFlow::Continue(())
    }
}

/// The operator of `expr`, if it is `AND` or `OR`.
fn and_or(expr: &Expr) -> Option<BinaryOperator> {
    match expr {
        Expr::BinaryOp { op, .. } if matches!(op, BinaryOperator::And | BinaryOperator::Or) => {
            Some(op.clone())
        }
        _ => None,
    }
}

/// The names and subscripts of an access such as `a.b.c` or `a[0][1]`. They are a list
/// here, but the engine nests a call for each.
fn steps(expr: &Expr) -> usize {
    match expr {
        Expr::CompoundIdentifier(names) => names.len(),
        Expr::CompoundFieldAccess { access_chain, .. } => access_chain.len(),
        Expr::JsonAccess { path, .. } => path.path.len(),
        _ => 0,
    }
}

/// The set operations of `body`, without those of queries in it.
fn set_operations(body: &SetExpr) -> usize {
    let mut count = 0;
    let mut bodies = vec![body];
    while let Some(body) = bodies.pop() {
        if let SetExpr::SetOperation { left, right, .. } = body {
            count += 1;
            bodies.extend([left.as_ref(), right.as_ref()]);
        }
    }
    count
}

/// The conditions that `AND` joins in the clauses of `select` that drop rows.
fn filters(select: &Select) -> usize {
    let joins = select.from.iter().flat_map(|tables| &tables.joins);
    let on = joins.filter_map(|join| match &join.join_operator {
        JoinOperator::Join(JoinConstraint::On(on))
        | JoinOperator::Inner(JoinConstraint::On(on))
        | JoinOperator::Left(JoinConstraint::On(on))
        | JoinOperator::LeftOuter(JoinConstraint::On(on))
        | JoinOperator::Right(JoinConstraint::On(on))
        | JoinOperator::RightOuter(JoinConstraint::On(on)) => Some(on),
        _ => None,
    });
    let clauses = [&select.selection, &select.having, &select.qualify];
    let mut rest: Vec<_> = clauses.into_iter().flatten().chain(on).collect();
    let mut count = 0;
    while let Some(expr) = rest.pop() {
        match expr {
            Expr::Nested(inner) => rest.push(inner),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => rest.extend([left.as_ref(), right.as_ref()]),
            _ => count += 1,
        }
    }
    count
}

/// `name` as unquoted and quoted ones are compared.
fn canonical(name: &Ident) -> String {
    match name.quote_style {
        Some(_) => name.value.clone(),
        None => name.value.to_uppercase(),
    }
}

impl VisitorMut for Depth {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        let name = self.frames.last_mut().and_then(|outer| outer.with.pop());
        let with = query.with.iter().flat_map(|with| &with.cte_tables);
        let mut with: Vec<_> = with.map(|cte| canonical(&cte.alias.name)).collect();
        with.reverse();
        let own = 1 + set_operations(&query.body);
        let around = Cost {
            levels: self.levels,
            items: self.items,
            filters: self.filters,
            ..Cost::default()
        };
        self.levels += own;
        self.frames.push(Frame {
            with,
            name,
            around,
            own,
            most: around,
            hidden: Vec::new(),
        });
        self.reach(Cost::default())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<SfError> {
        let Some(frame) = self.frames.pop() else {
            return ControlFlow::Continue(());
        };
        self.levels -= frame.own;
        for (name, outside) in frame.hidden.into_iter().rev() {
            match outside {
                Some(cost) => self.with.insert(name, cost),
                None => self.with.remove(&name),
            };
        }
        let cost = Cost {
            levels: frame.most.levels - frame.around.levels,
            items: frame.most.items - frame.around.items,
            filters: frame.most.filters - frame.around.filters,
            tables: frame.most.tables,
            expressions: frame.most.expressions,
        };
        let Some(name) = frame.name else {
            return self.reach(cost);
        };
        // Counts where it is read.
        let outside = self.with.insert(name.clone(), cost);
        if let Some(outer) = self.frames.last_mut() {
            outer.hidden.push((name, outside));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &mut ObjectName) -> ControlFlow<SfError> {
        let with = match relation.0.as_slice() {
            [ObjectNamePart::Identifier(name)] => self.with.get(&canonical(name)).copied(),
            _ => None,
        };
        self.reach(with.unwrap_or(Cost {
            tables: 1,
            ..Cost::default()
        }))
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<SfError> {
        // Tables after a comma are joined too.
        let joins = select.from.iter().map(|tables| 1 + tables.joins.len());
        if select.from.is_empty() {
            self.reach(Cost {
                tables: 1,
                ..Cost::default()
            })?;
        }
        self.enter(Added {
            levels: joins.sum(),
            filters: filters(select),
            items: 0,
            in_items: true,
        })
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<SfError> {
        self.leave()
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<SfError> {
        let joins = match factor {
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => table_with_joins.joins.len(),
            _ => 0,
        };
        if let Some(select) = self.added.last_mut().filter(|added| added.in_items) {
            select.in_items = false;
            self.items += select.items;
        }
        self.enter(Added {
            levels: 1 + joins,
            ..Added::default()
        })
    }

    fn post_visit_table_factor(&mut self, _: &mut TableFactor) -> ControlFlow<SfError> {
        self.leave()
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<SfError> {
        self.expressions += 1;
        self.visited += 1;
        if let Some(frame) = self.frames.last_mut() {
            frame.most.expressions += 1;
        }
        if let Some(select) = self.added.last_mut().filter(|added| added.in_items) {
            select.items = select.items.max(self.expressions);
        }
        let Some(op) = and_or(expr) else {
            self.levels += 1;
            return self.reach(Cost {
                levels: steps(expr),
                ..Cost::default()
            });
        };
        // A long chain counts here, and is visited as the shallow tree it becomes. So is a
        // shorter one if it would add up to a long one with those around it.
        let conditions = chain_length(expr, &op);
        let is_long = conditions > 2 && self.joints + conditions >= LONG;
        let conditions = if is_long { conditions } else { 1 };
        self.joints += 1;
        self.joined.push(conditions);
        self.conditions += conditions;
        if self.conditions > CONDITIONS {
            return ControlFlow::Break(too_many_conditions());
        }
        if conditions > 1 {
            balance(expr, &op);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<SfError> {
        self.expressions -= 1;
        if let Expr::Rollup(sets) | Expr::Cube(sets) = expr {
            keep_whole(sets);
        }
        if and_or(expr).is_some() {
            self.conditions -= self.joined.pop().unwrap_or(0);
            self.joints -= 1;
        } else {
            self.levels -= 1;
        }
        ControlFlow::Continue(())
    }
}

/// Puts the keys of a `ROLLUP` or `CUBE` that begin with a bracket in brackets of their own.
/// Otherwise the engine takes the first for the start of a list of keys: `ROLLUP ((a OR b) OR
/// (c OR d))` can't be read, but `ROLLUP (((a OR b) OR (c OR d)))` can.
fn keep_whole(sets: &mut [Vec<Expr>]) {
    for set in sets {
        let [key] = set.as_mut_slice() else {
            continue;
        };
        let mut first = &*key;
        while let Expr::BinaryOp { left, .. } = first {
            first = left;
        }
        if matches!(key, Expr::BinaryOp { .. }) && matches!(first, Expr::Nested(_)) {
            let whole = std::mem::replace(key, Expr::value(Value::Null));
            *key = Expr::Nested(Box::new(whole));
        }
    }
}

/// The conditions that `op` joins in `expr`. Chains grow to the left.
fn chain_length(mut expr: &Expr, op: &BinaryOperator) -> usize {
    let mut count = 1;
    while let Expr::BinaryOp { left, op: this, .. } = expr
        && this == op
    {
        count += 1;
        expr = left;
    }
    count
}

/// Groups the chain `expr` in halves: `((a OR b) OR (c OR d))` in place of
/// `a OR b OR c OR d`. The conditions keep their order, and both `AND` and `OR` give the
/// same in any grouping.
fn balance(expr: &mut Expr, op: &BinaryOperator) {
    let mut conditions = Vec::new();
    let mut rest = std::mem::replace(expr, Expr::value(Value::Null));
    loop {
        match rest {
            Expr::BinaryOp {
                left,
                op: this,
                right,
            } if this == *op => {
                conditions.push(*right);
                rest = *left;
            }
            first => {
                conditions.push(first);
                break;
            }
        }
    }
    conditions.reverse();
    let count = conditions.len();
    if let Some(balanced) = halves(op, &mut conditions.into_iter(), count) {
        *expr = balanced;
    }
}

/// The next `count` conditions, joined by `op`.
fn halves(
    op: &BinaryOperator,
    conditions: &mut impl Iterator<Item = Expr>,
    count: usize,
) -> Option<Expr> {
    if count < 2 {
        return conditions.next();
    }
    let mut half = |count| {
        let half = halves(op, conditions, count)?;
        // In brackets, as it is written for the engine to parse again.
        Some(Box::new(if count > 1 {
            Expr::Nested(Box::new(half))
        } else {
            half
        }))
    };
    let left = half(count.div_ceil(2))?;
    let right = half(count / 2)?;
    Some(Expr::BinaryOp {
        left,
        op: op.clone(),
        right,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// `count` numbered terms with `separator` between them.
    fn chain(count: usize, separator: &str, term: impl Fn(usize) -> String) -> String {
        (0..count).map(term).collect::<Vec<_>>().join(separator)
    }

    fn select(condition: &str) -> String {
        format!("select a from t where {condition}")
    }

    /// The error of `sql`, parsed on a stack as large as the service's.
    fn error(sql: &str) -> Option<String> {
        stack::on_deep_stack(|| parse(sql).err().map(|e| e.code)).unwrap()
    }

    #[test]
    fn chains_of_conditions_have_a_limit() {
        for operator in [" or ", " and "] {
            let ok = select(&chain(10_000, operator, |i| format!("a = {i}")));
            assert_eq!(error(&ok), None);
            let long = select(&chain(12_001, operator, |i| format!("a = {i}")));
            assert_eq!(error(&long).as_deref(), Some("001796"));
        }
        // Pairs, as tools write lists of composite keys.
        let ok = select(&chain(10_000, " or ", |i| format!("(a = {i} and b = {i})")));
        assert_eq!(error(&ok), None);
        let long = select(&chain(50_000, " or ", |i| format!("(a = {i} and b = {i})")));
        assert_eq!(error(&long).as_deref(), Some("001796"));
        // Conditions inside each other count together.
        let all_of = chain(6000, " and ", |i| format!("a <> {i}"));
        let ors = chain(7000, " or ", |i| format!("b = {i}"));
        let nested = select(&format!("({all_of} and c) or {ors}"));
        assert_eq!(error(&nested).as_deref(), Some("001796"));
    }

    #[test]
    fn other_chains_have_a_lower_limit() {
        let deep: [fn(usize) -> String; 15] = [
            |n| format!("select {} from t", chain(n, " + ", |i| i.to_string())),
            |n| format!("select {} from t", chain(n, " || ", |i| format!("'{i}'"))),
            |n| format!("select a{} from t", "::int".repeat(n)),
            |n| format!("select a{} from t", " is null".repeat(n)),
            |n| format!("select a = 1{} from t", " = true".repeat(n)),
            |n| format!("select a{} from t", ".b".repeat(n)),
            |n| format!("select a{} from t", "[0]".repeat(n)),
            |n| format!("select a:b{} from t", ".c".repeat(n)),
            |n| chain(n, " union all ", |i| format!("select {i}")),
            |n| format!("select 1 from t {}", "join t using (a) ".repeat(n)),
            |n| format!("select 1 from {}", chain(n, ", ", |i| format!("t t{i}"))),
            |n| {
                let pivot = "pivot (sum(a) for b in (1)) ";
                format!("select 1 from t {}", pivot.repeat(n))
            },
            |n| {
                format!(
                    "insert into t values ({})",
                    chain(n, " + ", |i| i.to_string())
                )
            },
            |n| format!("set x = {}", chain(n, " + ", |i| i.to_string())),
            |n| {
                let sum = chain(n, " + ", |i| i.to_string());
                format!("create table t (a int default {sum})")
            },
        ];
        for sql in deep {
            assert_eq!(error(&sql(900)), None, "{}", sql(3));
            for count in [1100, 5000, 300_000] {
                let error = error(&sql(count));
                assert_eq!(error.as_deref(), Some("SNOWMOCK-0001"), "{}", sql(3));
            }
        }
    }

    #[test]
    fn with_queries_count_where_they_are_read() {
        // Each reads the one before it.
        let with = |count: usize, query: &dyn Fn(usize) -> String| {
            let with = chain(count, ", ", |i| format!("c{} as ({})", i + 1, query(i)));
            format!("with c0 as (select a from t), {with} select a from C{count}")
        };
        let sum = |i: usize| format!("select a + 1 + 2 + 3 + 4 as a from c{i}");
        assert_eq!(error(&with(300, &sum)), None);
        assert_eq!(error(&with(350, &sum)).as_deref(), Some("SNOWMOCK-0001"));
        // The engine makes one sum of them.
        let long = |i: usize| format!("select a{} as a from c{i}", " + 1".repeat(100));
        assert_eq!(error(&with(15, &long)), None);
        assert_eq!(error(&with(25, &long)).as_deref(), Some("SNOWMOCK-0001"));
        // Not each other's.
        let table = |_: usize| "select a + 1 + 2 + 3 + 4 as a from t".to_string();
        assert_eq!(error(&with(5000, &table)), None);

        let twice = |i: usize| format!("select x.a from c{i} x, c{i} y");
        assert_eq!(error(&with(15, &twice)), None);
        assert_eq!(error(&with(16, &twice)).as_deref(), Some("SNOWMOCK-0001"));
        assert_eq!(error(&with(500, &twice)).as_deref(), Some("SNOWMOCK-0001"));

        let from =
            |first: &str, count: usize| with(count, &twice).replacen("select a from t", first, 1);
        assert_eq!(error(&from("select 1 a", 15)), None);
        assert_eq!(
            error(&from("select 1 a", 50)).as_deref(),
            Some("SNOWMOCK-0001")
        );
        let ones = chain(500, " union all ", |_| "select 1 a".into());
        assert_eq!(error(&from(&ones, 10)).as_deref(), Some("SNOWMOCK-0001"));
        let wide = format!("select a, {} from t", chain(2000, ", ", |i| i.to_string()));
        assert_eq!(error(&from(&wide, 8)), None);
        assert_eq!(error(&from(&wide, 10)).as_deref(), Some("SNOWMOCK-0001"));
        // Long, but read once.
        let values = chain(1_200_000, ", ", |_| "(1)".into());
        let once = format!("with c as (select column1 a from values {values}) select a from c");
        assert_eq!(error(&once), None);

        // The conditions of all of them become one filter.
        let all_of = |count: usize| chain(count, " and ", |i| format!("a <> {i}"));
        let filter = |i: usize| format!("select a from c{i} where {}", all_of(400));
        assert_eq!(error(&with(25, &filter)), None);
        assert_eq!(error(&with(35, &filter)).as_deref(), Some("001796"));
        let derived =
            |i: usize| format!("select a from (select a from c{i} where {}) d", all_of(400));
        assert_eq!(error(&with(35, &derived)).as_deref(), Some("001796"));

        // A name stands for the nearest one.
        let inner = "with c as (select a from t) select a from c";
        let union = chain(600, " union all ", |_| "select a from t".to_string());
        let hidden = format!("with c as ({union}) select a from ({inner}) d, ({inner}) e, c");
        assert_eq!(error(&hidden), None);
        let both = format!(
            "with c as ({union}), d as ({union} union all select a from c) select a from d"
        );
        assert_eq!(error(&both).as_deref(), Some("SNOWMOCK-0001"));
    }

    #[test]
    fn long_lists_are_not_deep() {
        for sql in [
            format!(
                "insert into t values {}",
                "(1, 'a', -2), ".repeat(110_000) + "(1, 'a', 3)"
            ),
            select(&format!(
                "a in ({})",
                chain(100_000, ", ", |i| i.to_string())
            )),
            format!(
                "select case {} end from t",
                "when a = 1 and b = 2 then 3 ".repeat(30_000)
            ),
            format!(
                "select {} from t",
                chain(20_000, ", ", |i| format!("a + {i} * 2"))
            ),
        ] {
            assert_eq!(error(&sql), None, "{}", &sql[..60]);
        }
    }

    #[test]
    fn nesting_has_a_limit() {
        let nested = |open: &str, count: usize, close: &str| {
            let (open, close) = (open.repeat(count), close.repeat(count));
            format!("select {open}a{close} from t")
        };
        for (open, close) in [
            ("(", ")"),
            ("not ", ""),
            ("- ", ""),
            ("abs(", ")"),
            ("(select ", ")"),
            ("case when a = 1 then ", " end"),
            ("not (", ")"),
            ("[", "]"),
        ] {
            assert_eq!(error(&nested(open, 10, close)), None, "{open}");
            for count in [60, 500, 90_000] {
                let error = error(&nested(open, count, close));
                assert_eq!(error.as_deref(), Some("SNOWMOCK-0001"), "{open} {count}");
            }
            // Not closed, so that only a part of the tree is built.
            let error = error(&nested(open, 90_000, ""));
            assert_eq!(error.as_deref(), Some("SNOWMOCK-0001"), "{open}");
        }
        assert_eq!(error("select ((1 from t").as_deref(), Some("001003"));
        assert_eq!(error("select )) + end , case").as_deref(), Some("001003"));
    }

    fn shape(sql: &str) -> Shape {
        let mut tokens = Tokenizer::new(sql);
        Shape::of(&tokens.tokenize_with_location().unwrap())
    }

    #[test]
    fn a_shape_counts_the_deepest_element() {
        let of = |tokens, conditions, brackets, nesting| Shape {
            tokens,
            conditions,
            brackets,
            nesting,
            ..Shape::default()
        };
        assert_eq!(shape("a, b + c, d"), of(4, 0, 0, 0));
        assert_eq!(shape("a or (b and c, d) or e"), of(9, 3, 1, 1));
        assert_eq!(
            shape("case when a then b when c then d + e end + f"),
            of(14, 0, 0, 1)
        );
        assert_eq!(shape("not not (not a) * - b"), of(9, 0, 1, 4));
        // Unbalanced brackets.
        assert_eq!(shape(") ( ( a"), of(4, 0, 2, 2));

        let operators = |sql: &str| shape(sql).set_operators;
        let sql = "select 1, 2 union select 1, 2 minus (select 1 except select 2)";
        assert_eq!(operators(sql), 3);
        assert_eq!(operators("a union b; a union b"), 1);
        assert_eq!(shape(sql).queries, 4);
        assert_eq!(shape("commit; commit;").queries, 2);
        // Also what may be a name.
        assert_eq!(operators("select t.as union select t.union, 1 as minus"), 3);
        assert_eq!(operators("select 1, \"UNION\""), 0);
        // With those of the bracket inside that has the most.
        assert_eq!(operators("(a union b union c), (a union b) union d"), 3);

        let joins = |sql: &str| shape(sql).joins;
        assert_eq!(
            joins("select 1 from a join b, c left join d on (e) join f"),
            3
        );
        assert_eq!(joins("a join (b join (c join d), e join f), (g join h)"), 4);
        assert_eq!(joins("a join b; a join b join c; a"), 2);
        assert_eq!(joins("pattern (a | b | (c | d)*)"), 3);
    }

    const NAMES: [&str; 16] = [
        "case",
        "when",
        "then",
        "else",
        "end",
        "as",
        "union",
        "except",
        "intersect",
        "minus",
        "and",
        "or",
        "not",
        "select",
        "from",
        "x",
    ];
    const OPERATORS: [&str; 24] = [
        "+",
        "-",
        "*",
        "/",
        "||",
        "=",
        "<>",
        "<",
        "and",
        "or",
        "is null",
        "is not null",
        "isnull",
        "::int",
        "::number(10, 2)",
        "::case",
        "::end",
        ":b",
        "[1]",
        "in (1, 2)",
        "between 1 and 2",
        "like",
        "collate 'en'",
        "at time zone 'UTC'",
    ];
    const SETS: [&str; 6] = [
        "union",
        "union all",
        "union distinct",
        "except",
        "intersect",
        "minus",
    ];

    /// A chain of random operators, or set operators, over random operands, with keywords
    /// as names.
    fn random_chain(sets: bool, random: &mut dyn FnMut(usize) -> usize) -> String {
        // A few kinds in each, as most mixtures don't parse.
        let kinds: Vec<(String, String)> = (0..=random(3))
            .map(|_| {
                let name = NAMES[random(NAMES.len())];
                let operand = match random(8) {
                    0 => name.to_string(),
                    1 => format!("t.{name}"),
                    2 => format!("t:{name}"),
                    3 => format!("\"{name}\""),
                    4 => format!("{name}(1, 2)"),
                    5 => "case when a then 1 else 2 end".into(),
                    6 => "(select 1, 2)".into(),
                    _ => "1".into(),
                };
                if sets {
                    let item = match random(6) {
                        0 => format!("select 1, {operand}"),
                        1 => format!("select 1 as {name}, 2"),
                        2 => format!("select 1 {name}, 2 as {name}"),
                        3 => format!("select a from t group by a, {operand}"),
                        4 => "values (1), (2)".into(),
                        _ => format!("select a from t as {name}, u as {name}"),
                    };
                    (SETS[random(SETS.len())].to_string(), item)
                } else {
                    let operator = OPERATORS[random(OPERATORS.len())];
                    let binary =
                        random(16) > 0 && OPERATORS.iter().position(|o| *o == operator) < Some(10);
                    let operand = if binary || operator == "like" {
                        &operand
                    } else {
                        ""
                    };
                    (operator.to_string(), operand.to_string())
                }
            })
            .collect();
        let start = if sets { "select 1, 2" } else { "1" };
        let mut chain = start.to_string();
        for _ in 0..1200 {
            let (operator, operand) = &kinds[random(kinds.len())];
            chain.extend([" ", operator, " ", operand]);
        }
        match (sets, random(4)) {
            (true, 0) => format!("insert into t {chain}"),
            (true, 1) => format!("select 1, 2; {chain}"),
            (true, _) => chain,
            (false, 0) => format!("select case when {chain} then 1 end"),
            (false, 1) => format!("select 1 as end, {chain}, 2 as case"),
            (false, 2) => format!("select f(1, {chain}, 2)"),
            _ => format!("select {chain} from t"),
        }
    }

    /// Where the exact count finds too many levels, the scan must have seen as many.
    #[test]
    fn a_scan_counts_no_chain_too_low() {
        let mut seed = 341_u64;
        let mut random = |below: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            usize::try_from((seed >> 33) % below as u64).unwrap()
        };
        let mut deep = 0;
        for round in 0..1500 {
            let sql = random_chain(round % 2 == 1, &mut random);
            let shape = shape(&sql);
            let mut parser = Parser::new(&SnowflakeDialect {})
                .try_with_sql(&sql)
                .unwrap();
            let Ok(mut statements) = parser.parse_statements() else {
                continue;
            };
            if statements.iter_mut().any(|s| settle(s).is_err()) {
                deep += 1;
                let counted = shape.tokens.max(shape.set_operators);
                assert!(counted >= LEVELS, "{counted} in {}", &sql[..300]);
            }
        }
        assert!(deep > 300, "only {deep} chains were deep");
    }

    /// The most that the scan lets pass, on the stack that it is meant for.
    #[test]
    fn the_stack_holds_what_the_scan_lets_pass() {
        let run = |sql: String| {
            shape(&sql).check().unwrap();
            let result = stack::on_stack(stack_size(&sql), || parse(&sql).map(|_| ()));
            assert!(result.unwrap().is_err(), "{}", &sql[..60]);
        };
        for (link, tokens) in [
            (" + t.when", 4),
            (" + 1", 2),
            (" || 'a'", 2),
            (" = 1", 2),
            (" or a", 2),
            ("::int", 2),
            (" is null", 2),
            (" like 'a'", 2),
            (" in (1)", 4),
            (" between 1 and 2", 4),
        ] {
            run(format!("select 1{}", link.repeat(TOKENS / tokens - 10)));
        }
        run(vec!["select 1, t.as"; SET_OPERATORS].join(" union "));
        run(vec!["select 1 as end, 1 as union"; SET_OPERATORS / 2].join(" except "));
        run(vec!["values (1)"; SET_OPERATORS].join(" union "));
        // The first query of each bracket is another set operation.
        let union = " union select 1".repeat(SET_OPERATORS / 40);
        run(format!(
            "{}select 1{}",
            "(".repeat(40),
            format!("{union})").repeat(40)
        ));

        // The parser calls itself for each of these.
        let joins = " join t".repeat(JOINS);
        for sql in [
            format!("select 1 from t{joins}"),
            format!("select 1 from t{}", " left join t".repeat(JOINS)),
            format!("select 1 from t{joins}{}", " on a".repeat(JOINS)),
            format!("select 1 from t{joins}{}", " using (a)".repeat(JOINS)),
            format!("insert into t select 1 from t{joins}"),
            format!("set v = (select 1 from t{joins})"),
            format!("select 1 from t, (select 1 from t{joins}) x"),
        ] {
            run(sql);
        }
        // Flat once it is parsed.
        let pattern = |count| {
            let or = " | a".repeat(count);
            format!("select 1 from t match_recognize (pattern (a{or}) define a as true)")
        };
        let sql = pattern(JOINS);
        let parsed = stack::on_stack(stack_size(&sql), || parse(&sql).is_ok());
        assert_eq!(parsed, Ok(true));

        // And more is turned away, whatever is between.
        for sql in [
            vec!["select 1, t.as"; SET_OPERATORS + 2].join(" union "),
            vec!["select 1 as case, 1"; SET_OPERATORS + 2].join(" minus "),
            format!("select 1{}", " + t.when".repeat(TOKENS / 4)),
            format!("select 1{}", " + t.case + t.end".repeat(TOKENS / 8)),
            "select 1;".repeat(QUERIES),
            pattern(JOINS + 1),
            format!("select 1 from t{}", " join t".repeat(JOINS + 1)),
            format!("select 1 from t{}", " join t, t".repeat(JOINS + 1)),
            format!(
                "select 1 from t{} join (select 1 from t{})",
                " join t".repeat(JOINS / 2),
                " join t".repeat(JOINS / 2)
            ),
        ] {
            assert!(shape(&sql).check().is_err(), "{}", &sql[..60]);
        }
    }

    #[test]
    fn long_and_flat_passes_the_scan() {
        let repeat = |count: usize, op: &str, item: &str| vec![item; count].join(op);
        let rows = repeat(100_000, ", ", "(1, 2 + 3, 'a')");
        for sql in [
            format!("insert into t values {rows}"),
            format!(
                "select a from t where a in ({})",
                repeat(300_000, ", ", "1")
            ),
            format!(
                "select {}",
                repeat(50_000, ", ", "case when a then 1 end as end")
            ),
            format!("select {}", repeat(20_000, ", ", "a + 1 as b")),
            format!("select {}", repeat(4_500, ", ", "t.union as minus")),
            format!("select case a{} end", " when 1 then 2".repeat(90_000)),
            format!(
                "select {}",
                repeat(20_000, ", ", "(select 1 union select 2)")
            ),
        ] {
            assert_eq!(
                shape(&sql).check().map_err(|e| e.code),
                Ok(()),
                "{}",
                &sql[..60]
            );
        }
    }

    /// How many `AND`s and `OR`s are inside each other.
    fn depth(expr: &Expr) -> usize {
        match expr {
            Expr::Nested(inner) => depth(inner),
            Expr::BinaryOp { left, right, .. } if and_or(expr).is_some() => {
                1 + depth(left).max(depth(right))
            }
            _ => 0,
        }
    }

    #[test]
    fn chains_inside_each_other_do_not_add_up() {
        // Each is short enough to stay as it is.
        for (levels, length) in [(16, LONG - 2), (20, 100), (20, 20)] {
            for first in [true, false] {
                let nested = (0..levels).fold("a = 0".to_string(), |inner, level| {
                    let op = if level % 2 == 0 { " and " } else { " or " };
                    let chain = chain(length, op, |i| format!("a <> {i}"));
                    if first {
                        format!("({inner}){op}{chain}")
                    } else {
                        format!("{chain}{op}({inner})")
                    }
                });
                let expr = stack::on_deep_stack(|| parse_expr(&nested).unwrap()).unwrap();
                let depth = depth(&expr);
                assert!(depth < LONG + 10 * levels, "{levels} x {length}: {depth}");
            }
        }
    }

    #[test]
    fn a_stack_grows_with_the_words_of_a_statement() {
        let mb = |sql: &str| stack_size(sql) >> 20;
        let ordinary = stack::ORDINARY >> 20;
        assert_eq!(mb("select 1"), ordinary);
        assert_eq!(
            mb("select x.a from t x join t y on x.a = y.a where x.b > 0"),
            ordinary
        );
        let rows = vec!["(1, 'a')"; 50_000].join(", ");
        assert_eq!(mb(&format!("insert into t values {rows}")), ordinary);
        // Whatever stands between the levels.
        for link in [
            "::int",
            " + t.a",
            " union select 1, 2",
            ", (select 1 from c)",
        ] {
            let some = stack_size(&format!("select 1{}", link.repeat(400)));
            assert!(some >= 400 * WORD_STACK, "{link}");
            let most = stack_size(&format!("select 1{}", link.repeat(9000)));
            assert_eq!(most, stack::STATEMENT, "{link}");
        }
        // Text that can't be read.
        assert_eq!(stack_size("select 'a"), stack::STATEMENT);
    }

    #[test]
    fn a_statement_with_a_long_text_or_many_words_is_large() {
        assert!(!is_large("select 1"));
        assert!(!is_large("insert into t values (1, 'a'), (2, 'b')"));
        let sum = |terms| format!("select {}", chain(terms, " + ", |i| i.to_string()));
        assert!(!is_large(&sum(50)));
        assert!(is_large(&sum(200)));
        let rows = |i| format!("({i}, 'a')");
        let insert = format!("insert into t values {}", chain(1000, ", ", rows));
        assert!(is_large(&insert));
        // Text that can't be read.
        assert!(is_large("select 'a"));
        // The server's own threads have the stack for each short one.
        const {
            assert!(
                cfg!(debug_assertions)
                    || NESTED_STACK + SHORT_WORDS * WORD_STACK <= stack::ORDINARY
            );
        }
    }

    #[test]
    fn long_chains_are_balanced() {
        let long = chain(3000, " and ", |i| format!("a <> {i}"));
        let sql = format!("({long} or b = 1) and not c");
        let mut expr = stack::on_deep_stack(|| parse_expr(&sql).unwrap()).unwrap();
        assert_eq!(depth(&expr), 14);
        // Each condition once and in its place.
        let text = expr.to_string().replace(['(', ')'], "");
        assert_eq!(
            text,
            sql.replace(['(', ')'], "")
                .replace("or", "OR")
                .replace("and", "AND")
                .replace("not", "NOT")
        );
        // And no more is done to it.
        let before = expr.clone();
        settle(&mut expr).unwrap();
        assert_eq!(expr, before);

        let short = chain(LONG - 1, " or ", |i| format!("a = {i}"));
        assert_eq!(depth(&parse_expr(&short).unwrap()), LONG - 2);
    }
}
