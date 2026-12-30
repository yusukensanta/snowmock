//! `QUALIFY` without a `FROM`, and `000992` for one without a window function
//! (#761, recorded on Snowflake 2026-12-26).
//!
//! The parser takes `QUALIFY` after a select list for the name of its last
//! item, so [`without_from`] writes `WHERE TRUE` before it where no clause
//! stands between the two.

use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut};
use crate::{limits, print};
use snowmock_core::SfError;
use sqlparser::ast::{
    BinaryOperator, Expr, Query, Select, SelectItem, SetExpr, Spanned, Value, Visitor, VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Word};

/// Whether the token is the keyword `keyword`, not quoted.
fn is(token: &Token, keyword: Keyword) -> bool {
    matches!(token, Token::Word(Word { keyword: k, quote_style: None, .. }) if *k == keyword)
}

/// Whether `token` can be the last of a select item, which a clause follows.
fn ends_item(token: &Token) -> bool {
    match token {
        Token::Word(word) => {
            // Words after which a value is to come.
            let open = [
                Keyword::SELECT,
                Keyword::DISTINCT,
                Keyword::ALL,
                Keyword::AS,
                Keyword::WHEN,
                Keyword::THEN,
                Keyword::ELSE,
                Keyword::CASE,
                Keyword::NOT,
                Keyword::AND,
                Keyword::OR,
                Keyword::IN,
                Keyword::IS,
                Keyword::LIKE,
                Keyword::ILIKE,
                Keyword::BETWEEN,
                Keyword::EXCLUDE,
                Keyword::FROM,
            ];
            word.quote_style.is_some() || !open.contains(&word.keyword)
        }
        Token::Number(..)
        | Token::SingleQuotedString(_)
        | Token::DollarQuotedString(_)
        | Token::Placeholder(_)
        | Token::RParen
        | Token::RBracket
        | Token::RBrace => true,
        _ => false,
    }
}

/// Whether `token` can begin the condition of a clause.
fn begins_condition(token: &Token) -> bool {
    match token {
        Token::Word(word) => {
            word.quote_style.is_some() || ![Keyword::FROM, Keyword::AS].contains(&word.keyword)
        }
        Token::Number(..)
        | Token::SingleQuotedString(_)
        | Token::Placeholder(_)
        | Token::LParen => true,
        _ => false,
    }
}

/// Whether `token`, after `before`, ends the select list of its `SELECT`.
fn ends_list(token: &Token, before: Option<&Token>) -> bool {
    // `a IS DISTINCT FROM b`, and `v:from`, a key of a path.
    let named = before
        .is_some_and(|b| matches!(b, Token::Colon | Token::Period) || is(b, Keyword::DISTINCT));
    let clause = [
        Keyword::FROM,
        Keyword::WHERE,
        Keyword::GROUP,
        Keyword::HAVING,
        Keyword::WINDOW,
        Keyword::ORDER,
        Keyword::LIMIT,
        Keyword::OFFSET,
        Keyword::FETCH,
        Keyword::UNION,
        Keyword::EXCEPT,
        Keyword::MINUS,
        Keyword::INTERSECT,
    ];
    !named && clause.iter().any(|k| is(token, *k))
}

/// Writes `WHERE TRUE` before each `QUALIFY` of a `SELECT` without a `FROM` or
/// another clause.
pub(crate) fn without_from(tokens: &mut Vec<TokenWithSpan>) {
    let words: Vec<usize> = (0..tokens.len())
        .filter(|&at| !matches!(tokens[at].token, Token::Whitespace(_)))
        .collect();
    // For each level of parentheses, whether a select list is being read.
    let mut lists = vec![false];
    let mut places = Vec::new();
    let mut before: Option<&Token> = None;
    for (n, &at) in words.iter().enumerate() {
        let token = &tokens[at].token;
        match token {
            Token::LParen => lists.push(false),
            Token::RParen => {
                lists.pop();
                if lists.is_empty() {
                    lists.push(false);
                }
            }
            _ => {}
        }
        if let Some(list) = lists.last_mut() {
            if is(token, Keyword::SELECT) {
                *list = true;
            } else if matches!(token, Token::SemiColon) || ends_list(token, before) {
                *list = false;
            } else if *list && is(token, Keyword::QUALIFY) {
                let next = words.get(n + 1).map(|&at| &tokens[at].token);
                if before.is_some_and(ends_item) && next.is_some_and(begins_condition) {
                    places.push(at);
                    *list = false;
                }
            }
        }
        before = Some(token);
    }
    if places.is_empty() {
        return;
    }
    let mut places = places.into_iter().peekable();
    let mut written = Vec::with_capacity(tokens.len());
    for (at, token) in std::mem::take(tokens).into_iter().enumerate() {
        if places.next_if_eq(&at).is_some() {
            let space = || Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
            let clause = [
                Token::make_word("WHERE", None),
                space(),
                Token::make_word("TRUE", None),
                space(),
            ];
            written.extend(clause.map(|t| TokenWithSpan::new(t, token.span)));
        }
        written.push(token);
    }
    *tokens = written;
}

/// Where the `QUALIFY` keywords of `sql` are.
fn places(sql: &str) -> Vec<Location> {
    let tokens = Tokenizer::new(&SnowflakeDialect {}, sql).tokenize_with_location();
    let tokens = tokens.unwrap_or_default();
    tokens
        .iter()
        .filter(|t| is(&t.token, Keyword::QUALIFY))
        .map(|t| t.span.start)
        .collect()
}

/// Whether `expr` calls a window function, in a subquery too if `subqueries`.
fn has_window(expr: &impl Visit, subqueries: bool) -> bool {
    struct Windows {
        subqueries: bool,
        inside: usize,
    }
    impl Visitor for Windows {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.inside += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.inside -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(f) if f.over.is_some() && (self.subqueries || self.inside == 0) => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    let mut windows = Windows {
        subqueries,
        inside: 0,
    };
    expr.visit(&mut windows).is_break()
}

fn without_window(select: &Select) -> Option<&Expr> {
    let qualify = select.qualify.as_ref()?;
    let found = has_window(qualify, true) || has_window(&select.projection, false);
    (!found).then_some(qualify)
}

/// The first window function of the select list that isn't in a subquery.
fn window_of(projection: &[SelectItem]) -> Option<Expr> {
    struct First {
        found: Option<Expr>,
        inside: usize,
    }
    impl Visitor for First {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.inside += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.inside -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(f) if f.over.is_some() && self.inside == 0 => {
                    self.found = Some(expr.clone());
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    let mut first = First {
        found: None,
        inside: 0,
    };
    // Breaks at the first one.
    let _ = projection
        .iter()
        .try_for_each(|item| item.visit(&mut first));
    first.found
}

/// `sql`, the text for the engine, with a window function of the select list
/// named in each `QUALIFY` that has none, in a condition that is always TRUE.
/// The engine looks for one in the `QUALIFY` alone, so it refuses `QUALIFY x = 1`
/// beside `ROW_NUMBER() OVER (…)`, which Snowflake runs (#1343). `None` if there
/// is no such `QUALIFY`.
#[must_use]
pub fn name_window_in_qualify(sql: &str) -> Option<String> {
    struct Name(bool);
    impl Name {
        fn body(&mut self, body: &mut SetExpr) {
            match body {
                SetExpr::Select(select) => {
                    let Some(qualify) = &select.qualify else {
                        return;
                    };
                    if has_window(qualify, false) {
                        return;
                    }
                    let Some(window) = window_of(&select.projection) else {
                        return;
                    };
                    let always = Expr::BinaryOp {
                        left: Box::new(Expr::IsNull(Box::new(window))),
                        op: BinaryOperator::Or,
                        right: Box::new(Expr::value(Value::Boolean(true))),
                    };
                    select.qualify = Some(Expr::BinaryOp {
                        left: Box::new(Expr::Nested(Box::new(qualify.clone()))),
                        op: BinaryOperator::And,
                        right: Box::new(Expr::Nested(Box::new(always))),
                    });
                    self.0 = true;
                }
                SetExpr::SetOperation { left, right, .. } => {
                    self.body(left);
                    self.body(right);
                }
                _ => {}
            }
        }
    }
    impl VisitorMut for Name {
        type Break = ();

        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            self.body(&mut query.body);
            ControlFlow::Continue(())
        }
    }
    let mut statements = limits::parse(sql).ok()?;
    let mut statement = statements.pop().filter(|_| statements.is_empty())?;
    let mut name = Name(false);
    let _ = VisitMut::visit(&mut statement, &mut name);
    name.0.then(|| print::sql_text(statement))
}

/// `000992` for a `QUALIFY` in a query without a window function, at the
/// keyword in `sql`, the text of `statement`.
pub(crate) fn check(statement: &impl Visit, sql: &str) -> Result<(), SfError> {
    struct Check<'a>(&'a str);
    impl Check<'_> {
        fn body(&self, body: &SetExpr) -> ControlFlow<SfError> {
            match body {
                SetExpr::Select(select) => {
                    let Some(qualify) = without_window(select) else {
                        return ControlFlow::Continue(());
                    };
                    let start = qualify.span().start;
                    let places = places(self.0);
                    let at = places.iter().rev().find(|p| **p < start);
                    let (line, position) = at.map_or((0, 0), |p| (p.line, p.column - 1));
                    let message = format!(
                        "SQL compilation error: error line {line} at position {position}\nfound \
                         QUALIFY clause but no window function."
                    );
                    ControlFlow::Break(SfError::new("000992", "42601", message))
                }
                SetExpr::SetOperation { left, right, .. } => {
                    self.body(left)?;
                    self.body(right)
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    impl Visitor for Check<'_> {
        type Break = SfError;

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<SfError> {
            self.body(&query.body)
        }
    }
    match statement.visit(&mut Check(sql)) {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(()),
    }
}
