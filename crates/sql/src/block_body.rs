//! Where a body of `BEGIN … END` without `$$` ends, so that a `;` in it doesn't
//! end the statement that keeps it.
//!
//! Only the words that open and close a block are read, not what stands between
//! them: the body's own names mean nothing here.

use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::generic::MODIFIERS;

/// A token, with or without its place.
pub(crate) trait AsToken {
    fn token(&self) -> &Token;
}

impl AsToken for &Token {
    fn token(&self) -> &Token {
        self
    }
}

impl AsToken for &TokenWithSpan {
    fn token(&self) -> &Token {
        &self.token
    }
}

/// The word at `at` in capitals, if there is one without quotes.
fn word(tokens: &[impl AsToken], at: usize) -> String {
    match tokens.get(at).map(AsToken::token) {
        Some(Token::Word(word)) if word.quote_style.is_none() => word.value.to_ascii_uppercase(),
        _ => String::new(),
    }
}

fn is_semicolon(tokens: &[impl AsToken], at: usize) -> bool {
    tokens.get(at).map(AsToken::token) == Some(&Token::SemiColon)
}

/// For a `CREATE PROCEDURE`, `FUNCTION` or `TASK`, an `ALTER TASK` or an anonymous
/// procedure whose body is a block: where the body starts and where the `END` that closes it is.
/// `tokens` are those from the start of the statement on, without blanks and
/// comments.
pub(crate) fn block_body(tokens: &[impl AsToken]) -> Option<(usize, usize)> {
    let start = body_start(tokens)?;
    Some((start, block_end(tokens, start)?))
}

pub(crate) fn body_start(tokens: &[impl AsToken]) -> Option<usize> {
    let kind = match word(tokens, 0).as_str() {
        "CREATE" => {
            let mut at = 1;
            let skipped = |word: &str| {
                ["OR", "REPLACE", "ALTER", "AGGREGATE"].contains(&word) || MODIFIERS.contains(&word)
            };
            while skipped(&word(tokens, at)) {
                at += 1;
            }
            word(tokens, at)
        }
        "ALTER" => Some(word(tokens, 1)).filter(|kind| kind == "TASK")?,
        // `WITH q AS PROCEDURE … AS BEGIN … END CALL q()`
        "WITH"
            if (1..tokens.len())
                .any(|at| word(tokens, at - 1) == "AS" && word(tokens, at) == "PROCEDURE") =>
        {
            "PROCEDURE".to_string()
        }
        _ => return None,
    };
    if !["PROCEDURE", "FUNCTION", "TASK"].contains(&kind.as_str()) {
        return None;
    }
    let mut depth = 0_usize;
    for (at, token) in tokens.iter().enumerate() {
        match token.token() {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::SemiColon if depth == 0 => return None,
            _ if depth == 0
                && word(tokens, at) == "AS"
                && (word(tokens, at + 1) == "DECLARE" || opens_block(tokens, at + 1)) =>
            {
                return Some(at + 1);
            }
            _ => {}
        }
    }
    None
}

/// Whether the word at `at` is a `BEGIN` of a block, not of a transaction.
pub(crate) fn opens_block(tokens: &[impl AsToken], at: usize) -> bool {
    word(tokens, at) == "BEGIN"
        && at + 1 < tokens.len()
        && !is_semicolon(tokens, at + 1)
        // `work := 1` sets a variable of that name.
        && (!["TRANSACTION", "WORK", "NAME"].contains(&word(tokens, at + 1).as_str())
            || tokens.get(at + 2).map(AsToken::token) == Some(&Token::Assignment))
}

/// The `END` that closes the block which starts at `start` with `BEGIN` or
/// `DECLARE`.
pub(crate) fn block_end(tokens: &[impl AsToken], start: usize) -> Option<usize> {
    // Whether each thing that is open is a `CASE`.
    let mut open: Vec<bool> = Vec::new();
    // Where the body of a `CREATE` or `ALTER` in this block starts.
    let mut nested = start;
    for at in start..tokens.len() {
        let before = at.checked_sub(1).map(|at| word(tokens, at));
        let before = before.as_deref().unwrap_or_default();
        let previous = at.checked_sub(1).map(|at| tokens[at].token());
        // A field of a value, such as `v:case`, is only a name.
        if matches!(previous, Some(Token::Colon | Token::Period)) {
            continue;
        }
        let after_semicolon = previous == Some(&Token::SemiColon);
        let starts_statement = at == start
            || at == nested
            || after_semicolon
            || ["BEGIN", "THEN", "ELSE", "DO", "LOOP", "REPEAT"].contains(&before);
        match word(tokens, at).as_str() {
            "CREATE" | "ALTER" | "WITH" if starts_statement => {
                if let Some(body) = body_start(&tokens[at..]) {
                    nested = at + body;
                }
            }
            "BEGIN" if starts_statement && opens_block(tokens, at) => open.push(false),
            "CASE" if before != "END" => open.push(true),
            // `END IF;` and its like close what isn't counted here. Without a `;`
            // before it, such as in `… ELSE 2 END LOOP`, the word ends a `CASE`.
            "END"
                if !(after_semicolon
                    && ["IF", "FOR", "WHILE", "LOOP", "REPEAT"]
                        .contains(&word(tokens, at + 1).as_str())) =>
            {
                match open.last() {
                    Some(true) => {
                        open.pop();
                    }
                    // Elsewhere `end` is a name.
                    Some(false) if after_semicolon || before == "BEGIN" => {
                        open.pop();
                        if open.is_empty() {
                            return Some(at);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    None
}
