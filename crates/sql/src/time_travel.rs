//! `AT` and `BEFORE` behind a table: the Time Travel clauses, and two words that
//! can be an alias there (recorded 2027-01-01, `docs/internals/time-travel.md`).

use sqlparser::ast::{Expr, FunctionArg, FunctionArgOperator, FunctionArguments, Ident, Statement};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

/// What a version can be chosen by. `VERSION` is read and then refused.
const KEYS: [&str; 5] = ["OFFSET", "STATEMENT", "STREAM", "TIMESTAMP", "VERSION"];

/// Makes plain names of the words `AT` and `BEFORE` that no bracket follows: the
/// parser takes each behind a table for the start of a clause. Only what the
/// parser knows of the word changes, not its text, which can be in a header.
pub(crate) fn names(tokens: &mut [TokenWithSpan]) {
    for at in 0..tokens.len() {
        let Token::Word(word) = &tokens[at].token else {
            continue;
        };
        if !matches!(word.keyword, Keyword::AT | Keyword::BEFORE) {
            continue;
        }
        let next = tokens[at + 1..]
            .iter()
            .map(|t| &t.token)
            .find(|t| !matches!(t, Token::Whitespace(_)));
        // `AT TIME ZONE` is an operator of the parser.
        let other = matches!(next, Some(Token::LParen))
            || matches!(next, Some(Token::Word(w)) if w.keyword == Keyword::TIME);
        if !other && let Token::Word(word) = &mut tokens[at].token {
            word.keyword = Keyword::NoKeyword;
        }
    }
}

/// The statements of a text that this crate wrote from a parsed one, in which
/// an alias `at` stands as it was written.
pub(crate) fn read_again(sql: &str) -> Option<Vec<Statement>> {
    let dialect = SnowflakeDialect {};
    let mut tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .ok()?;
    names(&mut tokens);
    Parser::new(&dialect)
        .with_recursion_limit(2500)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .ok()
}

/// The word of a clause, which the parser reads as a call, unless it is
/// `(<key> => <value>)`.
pub(crate) fn malformed(clause: &Expr) -> Option<String> {
    let Expr::Function(call) = clause else {
        return Some(clause.to_string());
    };
    let word = || Some(call.name.to_string().to_lowercase());
    let FunctionArguments::List(list) = &call.args else {
        return word();
    };
    let key = |name: &Ident| {
        name.quote_style.is_none() && KEYS.iter().any(|k| name.value.eq_ignore_ascii_case(k))
    };
    match list.args.as_slice() {
        [
            FunctionArg::Named {
                name,
                operator: FunctionArgOperator::RightArrow,
                ..
            },
        ] if key(name) => None,
        _ => word(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::{Compiled, compile};

    fn code(sql: &str) -> String {
        compile(sql).map_or_else(|e| e.code, |_| "ok".to_string())
    }

    #[test]
    fn at_and_before_are_aliases_where_no_bracket_follows() {
        for sql in [
            "select at.id from t at",
            "select before.id from t before",
            "select at.id from t At where at.id = 1",
            "select at.id, b.id from t at join t before on at.id = before.id join t b",
            "select at.id from (select 1 id) at",
            "select id from t as at",
            "select at, before from t",
            "select 1 at",
        ] {
            assert_eq!(code(sql), "ok", "{sql}");
        }
        // The name is the one that a bare word has.
        let Ok(Compiled::Query(query)) = compile("select at.id from t at") else {
            panic!("no query");
        };
        assert!(format!("{query:?}").contains("AT"));
    }

    #[test]
    fn a_clause_that_is_not_one_key_and_a_value_is_a_syntax_error() {
        for clause in [
            "()",
            "(offset => 0, offset => 0)",
            "(offset -1)",
            "(offset = 0)",
            "(foo => 1)",
            "(\"OFFSET\" => 0)",
            "(0)",
            "(select 1)",
        ] {
            for word in ["at", "before"] {
                let sql = format!("select * from t {word} {clause}");
                assert_eq!(code(&sql), "001003", "{sql}");
            }
        }
    }

    #[test]
    fn a_clause_is_still_refused_and_never_dropped() {
        for clause in [
            "(offset => -1)",
            "(timestamp => current_timestamp())",
            "(statement => 'x')",
            "(stream => 's')",
            "(version => 1)",
            "(OFFSET=>-60*5)",
        ] {
            for sql in [
                format!("select * from t at {clause}"),
                format!("select * from t before{clause} b"),
                format!("insert into u select * from t at {clause}"),
                format!("select * from t join t at {clause} at on true"),
            ] {
                assert_eq!(code(&sql), "SNOWMOCK-0001", "{sql}");
            }
        }
    }
}
