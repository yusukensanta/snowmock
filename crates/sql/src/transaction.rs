//! `BEGIN` and `START TRANSACTION`.
//!
//! ```text
//! BEGIN [ WORK | TRANSACTION ] [ NAME <name> ]
//! START TRANSACTION [ NAME <name> ]
//! ```
//!
//! Only these whole statements are recognised here. A `BEGIN` that opens a
//! Snowflake Scripting block has more after it and goes to the other parsers.

use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::Compiled;

/// The words of a statement that is made of nothing else, in upper case.
/// Comments can stand anywhere, as on Snowflake (recorded 2026-12-26).
fn only_words(sql: &str) -> Option<Vec<String>> {
    let mut tokens = Tokenizer::new(&SnowflakeDialect {}, sql).tokenize().ok()?;
    tokens.retain(|token| !matches!(token, Token::Whitespace(_)));
    while tokens.last() == Some(&Token::SemiColon) {
        tokens.pop();
    }
    let word = |token: Token| match token {
        Token::Word(word) if word.quote_style.is_none() => Some(word.value.to_ascii_uppercase()),
        _ => None,
    };
    tokens.into_iter().map(word).collect()
}

/// `Compiled::Begin` when `sql` is one of the forms above, else `None`.
pub(crate) fn compile(sql: &str) -> Option<Compiled> {
    let first = crate::stage::first_word(sql)?;
    if first != "BEGIN" && first != "START" {
        return None;
    }
    let words = only_words(sql)?;
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    // In this order: `WORK` and `TRANSACTION` are not names.
    let (["BEGIN", "WORK" | "TRANSACTION", rest @ ..]
    | ["START", "TRANSACTION", rest @ ..]
    | ["BEGIN", rest @ ..]) = words.as_slice()
    else {
        return None;
    };
    // The name is only a label.
    let named = matches!(rest, ["NAME", name] if name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$'));
    (rest.is_empty() || named).then_some(Compiled::Begin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_forms_of_begin() {
        for sql in [
            "begin",
            "BEGIN;",
            "Begin Work",
            "BEGIN TRANSACTION",
            "begin name t1",
            "BEGIN TRANSACTION NAME load_1;",
            "start transaction",
            "START TRANSACTION NAME t1 ;",
            "/* a */ begin -- b",
            "begin /* a */ transaction // b\n name t1 /* c */;",
        ] {
            assert_eq!(compile(sql), Some(Compiled::Begin), "{sql}");
        }
        for sql in [
            "BEGIN RETURN 1; END",
            "BEGIN\n  LET x := 1;\nEND;",
            "begin name",
            "begin name a b",
            "start",
            "start transaction read only",
            "begin; transaction",
            "begin /* not closed",
            "begin -- a\n; name x",
            "commit",
            "select 1",
            "",
        ] {
            assert_eq!(compile(sql), None, "{sql}");
        }
    }
}
