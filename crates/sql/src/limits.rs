//! How deep and how long a statement can be.
//!
//! Everything that reads a parsed statement recurses over it: once for each level of
//! an expression, a set operation or a join, and a chain such as `a + b + c` is as
//! many levels deep as it has operators. A statement runs on a thread with a large
//! stack (`snowmock_core::stack`), and [`parse`] turns away what would not fit in it:
//!
//! - before it builds a tree, one that could be too deep to read or even to drop;
//! - then one with more than [`LEVELS`] levels, or [`CONDITIONS`] in `AND`s and `OR`s.
//!
//! Long chains of `AND` or `OR` are common in generated SQL, so those are made shallow
//! instead ([`balance`]). The engine then takes time in proportion to their length.

use std::collections::HashMap;
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    BinaryOperator, Expr, Ident, JoinConstraint, JoinOperator, ObjectName, ObjectNamePart, Query,
    Select, SelectItem, SetExpr, Statement, TableFactor, Value, VisitMut, VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

/// The most tokens that can form one chain, or one `CASE`. A level takes at least two.
const TOKENS: usize = 400_000;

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

/// The conditions from which a chain is balanced. Shorter ones stay as they are
/// written.
const LONG: usize = 500;

/// Parses `sql`, if it is not too deep or too long, and balances its long chains of
/// conditions.
///
/// # Errors
/// - `001003` / `42000` when the text does not parse.
/// - `001796` / `42601` for too many conditions, `SNOWMOCK-0001` / `0A000` for other
///   statements that are too deep.
pub(crate) fn parse(sql: &str) -> SfResult<Vec<Statement>> {
    let dialect = SnowflakeDialect {};
    let tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .map_err(|e| syntax(&e.into()))?;
    let shape = Shape::of(&tokens);
    shape.check()?;
    let mut statements = Parser::new(&dialect)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .map_err(|e| shape.error(&e))?;
    for statement in &mut statements {
        settle(statement)?;
    }
    Ok(statements)
}

/// The next item of a select list, as [`parse`] leaves it in a statement that it has
/// parsed before. `None` if there is none.
pub(crate) fn parse_item(parser: &mut Parser<'_>) -> Option<SelectItem> {
    let mut item = parser.parse_select_item().ok()?;
    settle(&mut item).ok()?;
    Some(item)
}

/// [`parse`] for an expression alone.
pub(crate) fn parse_expr(sql: &str) -> SfResult<Expr> {
    let dialect = SnowflakeDialect {};
    let tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .map_err(|e| syntax(&e.into()))?;
    let shape = Shape::of(&tokens);
    shape.check()?;
    let mut expr = Parser::new(&dialect)
        .with_tokens_with_locations(tokens)
        .parse_expr()
        .map_err(|e| shape.error(&e))?;
    settle(&mut expr)?;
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

fn too_nested() -> SfError {
    SfError::not_supported("a statement nested this deep (about 50 levels at most)")
}

/// How deep the tree of some tokens can be at most.
#[derive(Debug, Default, PartialEq, Eq)]
struct Shape {
    /// The tokens of the longest chain, with those of the brackets inside it.
    tokens: usize,
    /// The `AND`s and `OR`s in that chain.
    conditions: usize,
    /// The brackets inside each other.
    brackets: usize,
    /// The brackets and `NOT`s inside each other.
    nesting: usize,
    /// The set operators in one bracket.
    set_operators: usize,
}

/// An open bracket or `CASE`.
#[derive(Default)]
struct Open {
    is_case: bool,
    /// The tokens and conditions since the last comma: a new element of a list is not a
    /// level below the one before it.
    tokens: usize,
    conditions: usize,
    /// The most of them in a bracket that these contain.
    inner: (usize, usize),
    /// The most of them in all elements.
    most: (usize, usize),
    /// The `NOT`s just read.
    nots: usize,
    /// The set operators so far. They form one chain past the commas of the queries that
    /// they join.
    set_operators: usize,
}

impl Open {
    fn next_element(&mut self) {
        let this = (self.tokens + self.inner.0, self.conditions + self.inner.1);
        self.most = (self.most.0.max(this.0), self.most.1.max(this.1));
        (self.tokens, self.conditions, self.inner) = (0, 0, (0, 0));
    }
}

impl Shape {
    fn of(tokens: &[TokenWithSpan]) -> Self {
        let mut shape = Self::default();
        let mut open = vec![Open::default()];
        // The `NOT`s before the open brackets.
        let mut nots = 0;
        let mut before = &Token::EOF;
        for token in tokens {
            let Some(last) = open.last_mut() else { break };
            let keyword = match &token.token {
                Token::Whitespace(_) => continue,
                // A name, as in `t.case`.
                Token::Word(_) if is_before_name(before) => Keyword::NoKeyword,
                Token::Word(word) => word.keyword,
                _ => Keyword::NoKeyword,
            };
            before = &token.token;
            last.tokens += 1;
            match &token.token {
                Token::LParen | Token::LBracket | Token::LBrace => {
                    nots += last.nots;
                    open.push(Open::default());
                }
                _ if keyword == Keyword::CASE => {
                    nots += last.nots;
                    open.push(Open {
                        is_case: true,
                        ..Open::default()
                    });
                }
                Token::RParen | Token::RBracket | Token::RBrace => {
                    // A `CASE` with no `END` ends here.
                    while open.last().is_some_and(|o| o.is_case) {
                        close(&mut open, &mut nots);
                    }
                    close(&mut open, &mut nots);
                }
                _ if keyword == Keyword::END && last.is_case => close(&mut open, &mut nots),
                Token::Comma => last.next_element(),
                Token::SemiColon => {
                    last.next_element();
                    last.set_operators = 0;
                }
                _ if keyword == Keyword::NOT => last.nots += 1,
                _ => {
                    last.nots = 0;
                    last.conditions += usize::from(matches!(keyword, Keyword::AND | Keyword::OR));
                    last.set_operators += usize::from(is_set_operator(keyword));
                }
            }
            shape.brackets = shape.brackets.max(open.len() - 1);
            let (run, set_operators) = open.last().map_or((0, 0), |o| (o.nots, o.set_operators));
            shape.set_operators = shape.set_operators.max(set_operators);
            shape.nesting = shape.nesting.max(open.len() - 1 + nots + run);
        }
        while open.len() > 1 {
            close(&mut open, &mut nots);
        }
        if let Some(mut whole) = open.pop() {
            whole.next_element();
            (shape.tokens, shape.conditions) = whole.most;
            shape.set_operators = shape.set_operators.max(whole.set_operators);
        }
        shape
    }

    /// Fails for what must not be parsed.
    fn check(&self) -> SfResult<()> {
        if self.brackets > BRACKETS {
            return Err(too_nested());
        }
        if self.set_operators > LEVELS {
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

/// Whether a word after `token` is a name, also if it is a keyword elsewhere.
fn is_before_name(token: &Token) -> bool {
    match token {
        Token::Period | Token::Colon => true,
        Token::Word(word) => word.keyword == Keyword::AS,
        _ => false,
    }
}

fn is_set_operator(keyword: Keyword) -> bool {
    matches!(
        keyword,
        Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT | Keyword::MINUS
    )
}

/// Ends the last open bracket, if there is one.
fn close(open: &mut Vec<Open>, nots: &mut usize) {
    if open.len() < 2 {
        return;
    }
    let Some(mut inner) = open.pop() else { return };
    inner.next_element();
    if let Some(outer) = open.last_mut() {
        if inner.is_case {
            // Added up, as `CASE` and `END` can be names in the middle of a chain.
            outer.tokens += inner.most.0;
            outer.conditions += inner.most.1;
            outer.set_operators += inner.set_operators;
        } else {
            outer.inner.0 = outer.inner.0.max(inner.most.0);
            outer.inner.1 = outer.inner.1.max(inner.most.1);
        }
        *nots -= outer.nots;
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
            return self.reach(Cost::default());
        };
        // A long chain counts here, and is visited as the shallow tree it becomes.
        let conditions = chain_length(expr, &op);
        let conditions = if conditions < LONG { 1 } else { conditions };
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
        if and_or(expr).is_some() {
            self.conditions -= self.joined.pop().unwrap_or(0);
        } else {
            self.levels -= 1;
        }
        ControlFlow::Continue(())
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
        snowmock_core::stack::on_deep_stack(|| parse(sql).err().map(|e| e.code)).unwrap()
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
        let deep: [fn(usize) -> String; 12] = [
            |n| format!("select {} from t", chain(n, " + ", |i| i.to_string())),
            |n| format!("select {} from t", chain(n, " || ", |i| format!("'{i}'"))),
            |n| format!("select a{} from t", "::int".repeat(n)),
            |n| format!("select a{} from t", " is null".repeat(n)),
            |n| format!("select a = 1{} from t", " = true".repeat(n)),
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

    #[test]
    fn a_shape_counts_the_deepest_element() {
        let shape = |sql: &str| {
            let mut tokens = Tokenizer::new(&SnowflakeDialect {}, sql);
            Shape::of(&tokens.tokenize_with_location().unwrap())
        };
        let of = |tokens, conditions, brackets, nesting| Shape {
            tokens,
            conditions,
            brackets,
            nesting,
            set_operators: 0,
        };
        assert_eq!(shape("a, b + c, d"), of(4, 0, 0, 0));
        assert_eq!(shape("a or (b and c, d) or e"), of(9, 3, 1, 1));
        assert_eq!(
            shape("case when a then b when c then d + e end + f"),
            of(14, 0, 1, 1)
        );
        assert_eq!(shape("not not (not a) * - b"), of(9, 0, 1, 4));
        // Unbalanced brackets.
        assert_eq!(shape(") ( ( a"), of(4, 0, 2, 2));
        let operators = |sql: &str| shape(sql).set_operators;
        assert_eq!(
            operators("select 1, 2 union select 1, 2 minus (a except b)"),
            2
        );
        assert_eq!(operators("a union b; a union b"), 1);
        assert_eq!(operators("a.union + a.minus, \"UNION\""), 0);
        assert_eq!(operators("select 1, 1. union select 1"), 1);
    }

    /// What the scan of the tokens must see by itself, before a tree is built.
    #[test]
    fn a_chain_goes_on_past_commas_and_names() {
        let check = |sql: &str| {
            let mut tokens = Tokenizer::new(&SnowflakeDialect {}, sql);
            Shape::of(&tokens.tokenize_with_location().unwrap()).check()
        };
        let repeat = |count: usize, op: &str, item: &str| vec![item; count].join(op);
        let ones = " + 1".repeat(40_000);
        let casts = "::int".repeat(40_000);
        let names = format!(
            "select 1 case, 1 union {} union select 1 end, 1",
            repeat(300, " union ", "select 1")
        );
        for sql in [
            repeat(2000, " union all ", "select 1, 1"),
            repeat(2000, " except ", "select 1, 1"),
            repeat(2000, " intersect ", "select 1, 1"),
            repeat(2000, " minus ", "select 1, 1"),
            repeat(2000, " union ", "values (1), (2)"),
            repeat(2000, " union ", "select a from t group by a, b"),
            repeat(
                1000,
                " union ",
                "select 1 as case, 1 union select 1 as end, 1",
            ),
            repeat(10, " union ", &names),
            format!("insert into t {}", repeat(2000, " union ", "select 1, 1")),
            format!("select 1, 1; {}", repeat(2000, " union ", "select 1, 1")),
            format!(
                "select case when 1{} then 1 end",
                " + a.when".repeat(200_000)
            ),
            format!("select case when 1{} then 1 end", " + when".repeat(210_000)),
            format!(
                "select case when 1{} then 1 end",
                " + when + then".repeat(110_000)
            ),
            format!(
                "select case when 1{} then 1 end",
                " + a.end".repeat(110_000)
            ),
            format!("select 1{}", format!(" + a.case{ones} + a.end").repeat(6)),
            format!("select 1{}", format!(" + a:case{ones} + a:end").repeat(6)),
            format!("select 1{}", format!("::case{casts}::end").repeat(6)),
        ] {
            assert!(check(&sql).is_err(), "{}", &sql[..60]);
        }

        // Long but flat.
        for sql in [
            format!(
                "insert into t values {}",
                repeat(100_000, ", ", "(1, 2 + 3, 'a')")
            ),
            format!(
                "select a from t where a in ({})",
                repeat(300_000, ", ", "1")
            ),
            format!(
                "select {}",
                repeat(50_000, ", ", "case when a then 1 else 2 end")
            ),
            format!("select case a{} end", " when 1 then 2".repeat(40_000)),
            format!("select {}", repeat(2000, ", ", "(select 1 union select 2)")),
            repeat(2000, "; ", "select 1 union select 2"),
        ] {
            assert_eq!(check(&sql).map_err(|e| e.code), Ok(()), "{}", &sql[..60]);
        }
    }

    #[test]
    fn long_chains_are_balanced() {
        fn depth(expr: &Expr) -> usize {
            match expr {
                Expr::Nested(inner) => depth(inner),
                Expr::BinaryOp { left, right, .. } if and_or(expr).is_some() => {
                    1 + depth(left).max(depth(right))
                }
                _ => 0,
            }
        }
        let long = chain(3000, " and ", |i| format!("a <> {i}"));
        let sql = format!("({long} or b = 1) and not c");
        let mut expr = snowmock_core::stack::on_deep_stack(|| parse_expr(&sql).unwrap()).unwrap();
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
