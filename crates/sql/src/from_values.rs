//! `FROM a, VALUES (…)`: rows without parentheses around them behind a comma.
//! The parser reads `VALUES` there as a reserved word and ends the list, so the
//! rows are put in parentheses, which it reads as the same table.

use sqlparser::tokenizer::{Token, TokenWithSpan};

/// What ends the search for the `FROM` that a comma belongs to.
const OTHER_CLAUSES: [&str; 7] = ["SELECT", "WHERE", "BY", "HAVING", "QUALIFY", "SET", "INTO"];

fn is_word(token: Option<&Token>, text: &str) -> bool {
    matches!(token, Some(Token::Word(w))
        if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(text))
}

/// Puts `VALUES (…), (…)` behind a comma of a `FROM` in parentheses. Rows with
/// another comma behind them are left: Snowflake refuses a table there unless
/// an alias stands between (recorded 2026-12-30). The added tokens stand where
/// `VALUES` and the last `)` do, so the text stays as typed.
pub(crate) fn wrap(tokens: &mut Vec<TokenWithSpan>) {
    // Most statements have none.
    if !tokens.iter().any(|t| is_word(Some(&t.token), "values")) {
        return;
    }
    // The tokens that are no space or comment.
    let shown: Vec<usize> = (0..tokens.len())
        .filter(|at| !matches!(tokens[*at].token, Token::Whitespace(_)))
        .collect();
    let token = |at: usize| shown.get(at).map(|at| &tokens[*at].token);
    // The `)` that closes the `(` at `open`.
    let closing = |open: usize| {
        let mut depth = 0_usize;
        (open..shown.len()).find(|at| {
            match token(*at) {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen) => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0
        })
    };
    // Where the rows of a `VALUES (…), (…)` at `at` end.
    let rows = |at: usize| {
        let mut end = closing(at + 1)?;
        while token(end + 1) == Some(&Token::Comma) && token(end + 2) == Some(&Token::LParen) {
            end = closing(end + 2)?;
        }
        Some(end)
    };
    // The ends of all rows: Snowflake reads no `VALUES` behind one and a comma.
    let ends: Vec<usize> = (0..shown.len())
        .filter(|at| is_word(token(*at), "values") && token(at + 1) == Some(&Token::LParen))
        .filter_map(rows)
        .collect();
    let mut places = Vec::new();
    // Whether a `FROM` list is open, for each depth of parentheses.
    let mut listing = vec![false];
    for at in 0..shown.len() {
        match token(at) {
            Some(Token::LParen) => listing.push(false),
            Some(Token::RParen) if listing.len() > 1 => {
                listing.pop();
            }
            Some(Token::SemiColon) => listing = vec![false],
            // `IS DISTINCT FROM` lists nothing, and `v:from` and `t.from`
            // are names.
            word if is_word(word, "from")
                && !(at > 0
                    && (is_word(token(at - 1), "distinct")
                        || matches!(token(at - 1), Some(Token::Colon | Token::Period)))) =>
            {
                if let Some(open) = listing.last_mut() {
                    *open = true;
                }
            }
            word if OTHER_CLAUSES.iter().any(|clause| is_word(word, clause)) => {
                if let Some(open) = listing.last_mut() {
                    *open = false;
                }
            }
            Some(Token::Comma)
                if listing.last() == Some(&true)
                    && is_word(token(at + 1), "values")
                    && token(at + 2) == Some(&Token::LParen) =>
            {
                let Some(end) = rows(at + 1) else {
                    continue;
                };
                if token(end + 1) != Some(&Token::Comma) && !(at > 0 && ends.contains(&(at - 1))) {
                    places.push((shown[at + 1], true));
                    places.push((shown[end] + 1, false));
                }
            }
            _ => {}
        }
    }
    // From the back, so that the places before stay.
    places.sort_unstable();
    for (place, opens) in places.into_iter().rev() {
        let (beside, added) = if opens {
            (place, Token::LParen)
        } else {
            (place - 1, Token::RParen)
        };
        let span = tokens[beside].span;
        tokens.insert(place, TokenWithSpan { token: added, span });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::tokenizer::Tokenizer;

    #[test]
    fn rows_without_parentheses_stand_behind_a_comma() {
        for sql in [
            "select (s), column1 from t, values (1)",
            "select * from t, values (1), (2) order by 1",
            "select * from t, values (1) as v(a), values (2) w, u",
            "select * from t, values (1) join values (2) on true",
            "select * from (select * from t, values ((1 + 1), 'a)')) x",
            "select 1 from a join b on a.x = b.x, values (1) where true",
            "update t set a = 1 from u, values (1)",
        ] {
            assert!(crate::limits::parse(sql).is_ok(), "{sql}");
        }
        // A comma of no `FROM` list, and rows that a table follows.
        for sql in [
            "select * from t, values (1), u",
            "select 1, values (1)",
            "select x is distinct from y, values (1)",
            "select a from t where x in (1), values (1)",
            "select a from t order by 1, values (1)",
            "select * from values (1), values (2)",
            "select v:from, values (1) from t",
            "select t.from, values (1) from t",
        ] {
            let mut tokens = Tokenizer::new(&SnowflakeDialect {}, sql)
                .tokenize_with_location()
                .unwrap();
            let before = tokens.len();
            super::wrap(&mut tokens);
            assert_eq!(tokens.len(), before, "{sql}");
        }
    }
}
