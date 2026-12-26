//! `QUALIFY` without a `FROM`, and `000992` for one without a window function
//! (#761, recorded on Snowflake 2026-12-26).
//!
//! The parser takes `QUALIFY` after a select list for the name of its last
//! item, so [`without_from`] writes `WHERE TRUE` before it where no clause
//! stands between the two.

use std::ops::ControlFlow;

use snowmock_core::SfError;
use sqlparser::ast::{Expr, Query, Select, SetExpr, Spanned, Statement, Visit, Visitor};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Word};

/// Whether the token is the keyword `keyword`, not quoted.
fn is(token: &Token, keyword: Keyword) -> bool {
    matches!(token, Token::Word(Word { keyword: k, quote_style: None, .. }) if *k == keyword)
}

/// Whether the `QUALIFY` after `before`, the tokens of the statement that are
/// no space, follows a select list.
fn follows_list(before: &[&Token]) -> bool {
    let named = before.last().is_none_or(|last| {
        matches!(last, Token::Period | Token::Comma | Token::LParen)
            || [
                Keyword::AS,
                Keyword::SELECT,
                Keyword::DISTINCT,
                Keyword::ALL,
            ]
            .iter()
            .any(|k| is(last, *k))
    });
    if named {
        return false;
    }
    let mut depth = 0_usize;
    for token in before.iter().rev() {
        match token {
            Token::RParen => depth += 1,
            Token::LParen if depth == 0 => return false,
            Token::LParen => depth -= 1,
            Token::SemiColon => return false,
            token if depth == 0 => {
                if is(token, Keyword::SELECT) {
                    return true;
                }
                let clause = [
                    Keyword::FROM,
                    Keyword::WHERE,
                    Keyword::GROUP,
                    Keyword::HAVING,
                    Keyword::WINDOW,
                ];
                if clause.iter().any(|k| is(token, *k)) {
                    return false;
                }
            }
            _ => {}
        }
    }
    false
}

/// Writes `WHERE TRUE` before each `QUALIFY` of a `SELECT` without a `FROM` or
/// another clause.
pub(crate) fn without_from(tokens: &mut Vec<TokenWithSpan>) {
    let mut before: Vec<&Token> = Vec::new();
    let mut places = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        if matches!(token.token, Token::Whitespace(_)) {
            continue;
        }
        if is(&token.token, Keyword::QUALIFY) && follows_list(&before) {
            places.push(at);
        }
        before.push(&token.token);
    }
    for at in places.into_iter().rev() {
        let span = tokens[at].span;
        let words = ["WHERE", " ", "TRUE", " "].map(|word| {
            let token = match word {
                " " => Token::Whitespace(sqlparser::tokenizer::Whitespace::Space),
                word => Token::make_word(word, None),
            };
            TokenWithSpan::new(token, span)
        });
        tokens.splice(at..at, words);
    }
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

/// `000992` for a `QUALIFY` in a query without a window function, at the
/// keyword in `sql`, the text of `statement`.
pub(crate) fn check(statement: &Statement, sql: &str) -> Result<(), SfError> {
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
