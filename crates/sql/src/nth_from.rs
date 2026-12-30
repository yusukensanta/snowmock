//! `NTH_VALUE(x, n) FROM FIRST` and `FROM LAST`, which the parser does not read.
//! `FROM FIRST` says what the function does without it and is left out. For
//! `FROM LAST` the call gets a third argument, [`FROM_LAST`], which the engine's
//! planner of window functions reads and takes off.

use sqlparser::tokenizer::{Token, TokenWithSpan};

/// The third argument of an `NTH_VALUE` that counts from the last row.
pub const FROM_LAST: &str = "snowmock:from_last";

/// `shown`, a printed call, without the third argument that stands for
/// `FROM LAST`.
pub(crate) fn unmarked(shown: &str) -> String {
    shown.replace(&format!(", '{FROM_LAST}'"), "")
}

fn word_is(token: Option<&Token>, text: &str) -> bool {
    matches!(token, Some(Token::Word(w))
        if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(text))
}

/// Rewrites each `NTH_VALUE(…) FROM FIRST|LAST [IGNORE|RESPECT NULLS] OVER (`.
/// Without that `OVER` the words mean something else, such as a table named
/// `first`, and stay.
pub(crate) fn rewrite(tokens: &mut Vec<TokenWithSpan>) {
    // Most statements have none.
    if !tokens.iter().any(|t| word_is(Some(&t.token), "nth_value")) {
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
    // What to take out (`false`), and where the third argument goes (`true`).
    let mut edits: Vec<(usize, bool)> = Vec::new();
    for at in 0..shown.len() {
        if !(word_is(token(at), "nth_value") && token(at + 1) == Some(&Token::LParen)) {
            continue;
        }
        let Some(end) = closing(at + 1) else {
            continue;
        };
        let last = word_is(token(end + 2), "last");
        if !word_is(token(end + 1), "from") || !(last || word_is(token(end + 2), "first")) {
            continue;
        }
        let treated = (word_is(token(end + 3), "ignore") || word_is(token(end + 3), "respect"))
            && word_is(token(end + 4), "nulls");
        let over = end + if treated { 5 } else { 3 };
        if !(word_is(token(over), "over") && token(over + 1) == Some(&Token::LParen)) {
            continue;
        }
        edits.push((shown[end + 1], false));
        edits.push((shown[end + 2], false));
        if last {
            edits.push((shown[end], true));
        }
    }
    // From the back, so that the places before stay. A call can stand in the
    // arguments of another, so they are not found in order.
    edits.sort_unstable();
    for (place, added) in edits.into_iter().rev() {
        if !added {
            tokens.remove(place);
            continue;
        }
        let span = tokens[place].span;
        let marker = [
            Token::Comma,
            Token::SingleQuotedString(FROM_LAST.to_string()),
        ];
        tokens.splice(
            place..place,
            marker.map(|token| TokenWithSpan { token, span }),
        );
    }
}
