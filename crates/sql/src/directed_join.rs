//! `DIRECTED JOIN`, which the parser does not read. The word asks Snowflake to
//! join in the order written and changes no answer, so it is left out.
//! Snowflake takes it behind a join type only: a bare, `NATURAL` or `ASOF`
//! `DIRECTED JOIN` is a syntax error there (recorded 2026-12-30).

use sqlparser::tokenizer::{Token, TokenWithSpan};

fn word_is(token: Option<&Token>, words: &[&str]) -> bool {
    matches!(token, Some(Token::Word(w))
        if w.quote_style.is_none() && words.iter().any(|x| w.value.eq_ignore_ascii_case(x)))
}

/// Takes out each `DIRECTED` between a join type and `JOIN`.
pub(crate) fn take(tokens: &mut Vec<TokenWithSpan>) {
    // Most statements have none.
    if !tokens
        .iter()
        .any(|t| word_is(Some(&t.token), &["directed"]))
    {
        return;
    }
    // The tokens that are no space or comment.
    let shown: Vec<usize> = (0..tokens.len())
        .filter(|at| !matches!(tokens[*at].token, Token::Whitespace(_)))
        .collect();
    let token = |at: usize| shown.get(at).map(|at| &tokens[*at].token);
    let behind_a_type = |at: usize| {
        let before = |n: usize| at.checked_sub(n).and_then(token);
        word_is(before(1), &["INNER", "CROSS", "LEFT", "RIGHT", "FULL"])
            || word_is(before(1), &["OUTER"]) && word_is(before(2), &["LEFT", "RIGHT", "FULL"])
    };
    let places: Vec<usize> = (0..shown.len())
        .filter(|at| {
            word_is(token(*at), &["directed"])
                && word_is(token(at + 1), &["JOIN"])
                && behind_a_type(*at)
        })
        .map(|at| shown[at])
        .collect();
    // From the back, so that the places before stay.
    for place in places.into_iter().rev() {
        tokens.remove(place);
    }
}

#[cfg(test)]
mod tests {
    /// A policy body is read as an expression alone.
    #[test]
    fn an_expression_reads_these_queries_too() {
        for sql in [
            "exists (select 1 from a inner directed join b on a.k = b.k) or v = 'x'",
            "exists (table t) or v = 'x'",
            "v in (select nth_value(a, 1) from last over (order by a) from t)",
        ] {
            assert!(crate::limits::parse_expr(sql).is_ok(), "{sql}");
        }
    }
}
