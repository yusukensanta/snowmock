//! `ALTER DATABASE | SCHEMA name SET | UNSET DATA_RETENTION_TIME_IN_DAYS`,
//! which the parser does not read.

use snowmock_core::{SfError, SfResult};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;

use crate::Compiled;
use crate::names::obj_name;

const PARAMETER: &str = "DATA_RETENTION_TIME_IN_DAYS";

/// `None` for any other statement, an `ALTER` of another property among them.
pub(crate) fn compile(sql: &str) -> Option<SfResult<Compiled>> {
    // Reading the tokens of any other statement, which can be megabytes, is spared.
    if crate::first_word(sql).as_deref() != Some("ALTER") {
        return None;
    }
    let mut parser = Parser::new(&SnowflakeDialect {}).try_with_sql(sql).ok()?;
    if !parser.parse_keyword(Keyword::ALTER) {
        return None;
    }
    let keyword = parser.parse_one_of_keywords(&[Keyword::DATABASE, Keyword::SCHEMA])?;
    let schema = matches!(keyword, Keyword::SCHEMA);
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let name = parser.parse_object_name(false).ok()?;
    let keyword = parser.parse_one_of_keywords(&[Keyword::SET, Keyword::UNSET])?;
    let set = matches!(keyword, Keyword::SET);
    let is_parameter = matches!(parser.next_token().token, Token::Word(w)
        if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(PARAMETER));
    if !is_parameter || (set && !parser.consume_token(&Token::Eq)) {
        return None;
    }
    let days = if set {
        // One token, with a sign perhaps.
        let mut value = String::new();
        if parser.consume_token(&Token::Minus) {
            value.push('-');
        }
        match parser.next_token().token {
            Token::EOF | Token::SemiColon => return None,
            token => value.push_str(&token.to_string()),
        }
        Some(value)
    } else {
        None
    };
    // Then the end. More statements, or other text, are the parser's to refuse.
    match parser.next_token().token {
        Token::EOF => {}
        Token::SemiColon if parser.peek_token().token == Token::EOF => {}
        Token::Word(_) | Token::Comma => return Some(Err(other_properties())),
        _ => return None,
    }
    let days = match days.map(|value| value.parse().map_err(|_| invalid(&value))) {
        Some(Err(error)) => return Some(Err(error)),
        Some(Ok(days)) => Some(days),
        None => None,
    };
    let parts = if schema { 2 } else { 1 };
    Some(obj_name(&name, parts).map(|name| Compiled::SetRetention {
        name,
        schema,
        if_exists,
        days,
    }))
}

fn other_properties() -> SfError {
    SfError::not_supported(format!(
        "ALTER DATABASE | SCHEMA of a property beside {PARAMETER}"
    ))
}

/// `001008` for a value that is no number of days (recorded 2026-12-27).
fn invalid(value: &str) -> SfError {
    SfError::new(
        "001008",
        "22023",
        format!("SQL compilation error:\ninvalid value [{value}] for parameter '{PARAMETER}'"),
    )
}
