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
    let mut parser = Parser::new(&SnowflakeDialect {}).try_with_sql(sql).ok()?;
    if !parser.parse_keyword(Keyword::ALTER) {
        return None;
    }
    let schema = match parser.parse_one_of_keywords(&[Keyword::DATABASE, Keyword::SCHEMA])? {
        Keyword::SCHEMA => true,
        _ => false,
    };
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let name = parser.parse_object_name(false).ok()?;
    let set = match parser.parse_one_of_keywords(&[Keyword::SET, Keyword::UNSET])? {
        Keyword::SET => true,
        _ => false,
    };
    let is_parameter = matches!(parser.next_token().token, Token::Word(w)
        if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(PARAMETER));
    if !is_parameter || (set && !parser.consume_token(&Token::Eq)) {
        return None;
    }
    // The value as written, to the end of the statement.
    let mut value = String::new();
    loop {
        match parser.next_token().token {
            Token::EOF | Token::SemiColon => break,
            token => value.push_str(&token.to_string()),
        }
    }
    let days = if set {
        match value.parse() {
            Ok(days) => Some(days),
            // More than a value: another property behind it.
            Err(_) if !is_one_value(&value) => return Some(Err(other_properties())),
            Err(_) => return Some(Err(invalid(&value))),
        }
    } else if value.is_empty() {
        None
    } else {
        return Some(Err(other_properties()));
    };
    let parts = if schema { 2 } else { 1 };
    Some(obj_name(&name, parts).map(|name| Compiled::SetRetention {
        name,
        schema,
        if_exists,
        days,
    }))
}

/// Whether `text` is one constant: a number with its sign, or a string.
fn is_one_value(text: &str) -> bool {
    let number = text.strip_prefix(['-', '+']).unwrap_or(text);
    number.parse::<f64>().is_ok()
        || (text.len() >= 2 && text.starts_with('\'') && text.ends_with('\''))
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
