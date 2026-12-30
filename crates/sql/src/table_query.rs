//! `TABLE <name>` as a query. The parser reads it in few places and knows names
//! of at most two parts, so it is read as the `SELECT * FROM <name>` that
//! Snowflake answers it like (recorded 2026-12-30).

use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Whitespace};

/// The words that a query can stand behind.
const BEFORE: [&str; 8] = [
    "UNION",
    "ALL",
    "INTERSECT",
    "MINUS",
    "EXCEPT",
    "AS",
    "NAME",
    // `CURSOR FOR TABLE t`
    "FOR",
];

/// The words that can follow the name: Snowflake takes no alias, `WHERE` or
/// `SAMPLE` behind it (recorded 2026-12-30).
const AFTER: [&str; 8] = [
    "ORDER",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "UNION",
    "INTERSECT",
    "MINUS",
    "EXCEPT",
];

fn word_is(token: Option<&Token>, words: &[&str]) -> bool {
    matches!(token, Some(Token::Word(w))
        if w.quote_style.is_none() && words.iter().any(|x| w.value.eq_ignore_ascii_case(x)))
}

fn is_name(token: Option<&Token>) -> bool {
    matches!(token, Some(Token::Word(_)))
}

/// Puts `SELECT * FROM` for each `TABLE` that begins a query. The added tokens
/// stand where `TABLE` does, so the text stays as typed.
pub(crate) fn rewrite(tokens: &mut Vec<TokenWithSpan>) {
    let is_table = |t: &TokenWithSpan| matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.keyword == Keyword::TABLE);
    // Most statements have none.
    if !tokens.iter().any(is_table) {
        return;
    }
    // The tokens that are no space or comment.
    let shown: Vec<usize> = (0..tokens.len())
        .filter(|at| !matches!(tokens[*at].token, Token::Whitespace(_)))
        .collect();
    let token = |at: usize| shown.get(at).map(|at| &tokens[*at].token);
    // Where a name that begins at `at` ends.
    let name_end = |at: usize| {
        if word_is(token(at), &["IDENTIFIER"]) && token(at + 1) == Some(&Token::LParen) {
            return (token(at + 3) == Some(&Token::RParen)).then_some(at + 4);
        }
        if !is_name(token(at)) {
            return None;
        }
        let mut end = at + 1;
        while token(end) == Some(&Token::Period) {
            end += 1;
            // `database..name`
            end += usize::from(token(end) == Some(&Token::Period));
            if !is_name(token(end)) {
                return None;
            }
            end += 1;
        }
        Some(end)
    };
    // Whether the `(` at `open` begins a list of columns or arguments, in which
    // `table int` defines one with that name.
    let lists_definitions = |open: usize| {
        let Some(before) = open.checked_sub(1) else {
            return false;
        };
        // The word before the name that stands before the `(`.
        let mut at = before;
        while at >= 2 && token(at - 1) == Some(&Token::Period) {
            at -= 2;
        }
        word_is(token(before), &["TABLE", "ADD", "OBJECT"])
            || (at > 0 && word_is(token(at - 1), &["TABLE", "EXISTS", "FUNCTION", "PROCEDURE"]))
    };
    // Whether a query can begin at `at`.
    let begins = |at: usize| {
        let Some(before) = at.checked_sub(1) else {
            return true;
        };
        match token(before) {
            Some(Token::LParen) => !lists_definitions(before),
            // `)` ends a list of `WITH` queries or the columns of a view or an
            // `INSERT`.
            Some(Token::RParen | Token::SemiColon) => true,
            word if word_is(word, &BEFORE) => true,
            // `INSERT [OVERWRITE] INTO <name> TABLE …`
            _ => (0..before)
                .rev()
                .take(6)
                .any(|i| word_is(token(i), &["INTO"]) && name_end(i + 1) == Some(at)),
        }
    };
    let ends = |at: usize| {
        matches!(token(at), None | Some(Token::RParen | Token::SemiColon))
            || word_is(token(at), &AFTER)
    };
    let places: Vec<usize> = (0..shown.len())
        .filter(|at| is_table(&tokens[shown[*at]]) && begins(*at))
        .filter(|at| name_end(at + 1).is_some_and(ends))
        .map(|at| shown[at])
        .collect();
    // From the back, so that the places before stay.
    for place in places.into_iter().rev() {
        let span = tokens[place].span;
        let added = [
            Token::make_keyword("SELECT"),
            Token::Whitespace(Whitespace::Space),
            Token::Mul,
            Token::Whitespace(Whitespace::Space),
            Token::make_keyword("FROM"),
        ];
        tokens.splice(
            place..=place,
            added.map(|token| TokenWithSpan { token, span }),
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::tokenizer::Tokenizer;

    #[test]
    fn a_column_named_table_stays_a_definition() {
        for sql in [
            "create table k (table int)",
            "create or replace table if not exists d.s.k (table int)",
            "create function f(table int) returns int as '1'",
            "create function f() returns table (table int) as 'select 1'",
            "alter table k add (table int)",
            "grant select on table t to role r",
            "drop table t",
        ] {
            let mut tokens = Tokenizer::new(&SnowflakeDialect {}, sql)
                .tokenize_with_location()
                .unwrap();
            let before = tokens.len();
            super::rewrite(&mut tokens);
            assert_eq!(tokens.len(), before, "{sql}");
        }
    }
}
