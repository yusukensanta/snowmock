//! `PRIOR` inside brackets in `CONNECT BY` (#1269).
//!
//! The parser reads `PRIOR` only outside brackets: in them it starts over as in
//! any expression, and takes the word for a column. So before parsing, each
//! `PRIOR name` in brackets after `CONNECT BY` is written as a call that no
//! statement has, and after it the call is the parser's `PRIOR` again.
//!
//! A subquery is left as it is: `prior` can be a column there. So are
//! `prior (id)` and `prior in (…)`, which Snowflake doesn't take either
//! (recorded 2026-12-31).

use std::ops::ControlFlow;

use sqlparser::ast::{Expr, FunctionArg, FunctionArgExpr, FunctionArguments};
use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::walk::{VisitMut, visit_expressions_mut};

pub(crate) const CALL: &str = "snowmock_prior_of";

/// The words that can follow a column named `prior`.
const AFTER_A_COLUMN: &[&str] = &[
    "AND", "AS", "ASC", "BETWEEN", "COLLATE", "DESC", "ELSE", "END", "FROM", "ILIKE", "IN", "IS",
    "LIKE", "NOT", "NULLS", "OR", "REGEXP", "RLIKE", "THEN", "WHEN",
];

/// The words that begin a clause after the conditions of a `CONNECT BY`.
const AFTER_THE_CLAUSE: &[&str] = &[
    "EXCEPT",
    "FETCH",
    "GROUP",
    "INTERSECT",
    "LIMIT",
    "MINUS",
    "OFFSET",
    "ORDER",
    "QUALIFY",
    "START",
    "UNION",
];

fn word_is(token: Option<&Token>, words: &[&str]) -> bool {
    matches!(token, Some(Token::Word(w))
        if w.quote_style.is_none() && words.iter().any(|x| w.value.eq_ignore_ascii_case(x)))
}

/// Writes each `PRIOR name` in brackets after a `CONNECT BY` as a call, and says
/// whether there was one.
pub(crate) fn take(tokens: &mut Vec<TokenWithSpan>) -> bool {
    // Most statements have none.
    if !tokens.iter().any(|t| word_is(Some(&t.token), &["prior"])) {
        return false;
    }
    // The tokens that are no space or comment.
    let shown: Vec<usize> = (0..tokens.len())
        .filter(|at| !matches!(tokens[*at].token, Token::Whitespace(_)))
        .collect();
    let token = |at: usize| shown.get(at).map(|at| &tokens[*at].token);
    // The brackets open after `CONNECT BY`, and whether each holds a query.
    let mut open: Option<Vec<bool>> = None;
    // Where in `shown` each call starts and its name ends.
    let mut calls = Vec::new();
    for at in 0..shown.len() {
        if word_is(token(at), &["connect"]) && word_is(token(at + 1), &["by"]) {
            open = Some(Vec::new());
            continue;
        }
        let Some(brackets) = open.as_mut() else {
            continue;
        };
        match token(at) {
            Some(Token::LParen) => brackets.push(word_is(token(at + 1), &["select", "with"])),
            // The clause ends with the query around it.
            Some(Token::RParen) => {
                if brackets.pop().is_none() {
                    open = None;
                }
            }
            Some(Token::SemiColon) => open = None,
            found if brackets.is_empty() && word_is(found, AFTER_THE_CLAUSE) => open = None,
            found => {
                let in_brackets = !brackets.is_empty() && !brackets.contains(&true);
                let named = matches!(token(at + 1), Some(Token::Word(_)))
                    && !word_is(token(at + 1), AFTER_A_COLUMN);
                // `t.prior` is a column, and so is the name after a `PRIOR`.
                let after = at.checked_sub(1).and_then(token) == Some(&Token::Period)
                    || calls.last().is_some_and(|(_, last)| at <= *last);
                if !(in_brackets && named && !after && word_is(found, &["prior"])) {
                    continue;
                }
                let mut last = at + 1;
                while token(last + 1) == Some(&Token::Period)
                    && matches!(token(last + 2), Some(Token::Word(_)))
                {
                    last += 2;
                }
                // A function of the parent's row is left to fail.
                if token(last + 1) != Some(&Token::LParen) {
                    calls.push((at, last));
                }
            }
        }
    }
    let found = !calls.is_empty();
    // From the back, so that the places before stay where they are.
    for (prior, last) in calls.into_iter().rev() {
        let (prior, last) = (shown[prior], shown[last]);
        let span = tokens[last].span;
        tokens.insert(last + 1, TokenWithSpan::new(Token::RParen, span));
        let span = tokens[prior].span;
        tokens[prior] = TokenWithSpan::new(Token::make_word(CALL, None), span);
        tokens.insert(prior + 1, TokenWithSpan::new(Token::LParen, span));
    }
    found
}

/// Makes each call that [`take`] wrote the parser's `PRIOR`.
pub(crate) fn restore(node: &mut impl VisitMut) {
    let _ = visit_expressions_mut(node, |expr| {
        if let Expr::Function(function) = expr
            && function.name.to_string() == CALL
            && let FunctionArguments::List(list) = &mut function.args
            && let [FunctionArg::Unnamed(FunctionArgExpr::Expr(of))] = list.args.as_mut_slice()
        {
            let of = std::mem::replace(of, Expr::Identifier("".into()));
            *expr = Expr::Prior(Box::new(of));
        }
        ControlFlow::<()>::Continue(())
    });
}
