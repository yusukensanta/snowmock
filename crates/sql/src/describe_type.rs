//! `TYPE = COLUMNS | STAGE` of a `DESCRIBE TABLE | VIEW`, which the parser does
//! not read. snowflake-sqlalchemy reflects columns with it (#871).

use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use snowmock_core::{SfError, SfResult};

use crate::Compiled;

/// Compiles a `DESCRIBE` with the clause, or `None` for another statement.
pub(crate) fn compile(sql: &str) -> Option<SfResult<Compiled>> {
    Some(take(sql)?.and_then(|(rest, stage)| {
        let compiled = crate::compile(&rest)?;
        if !stage {
            return Ok(compiled);
        }
        let (name, named) = match compiled {
            Compiled::DescribeTable(name) => (name, "Table"),
            Compiled::DescribeObject { ty, name, .. } if ty.name == "VIEW" => (name, "View"),
            _ => return Err(SfError::not_supported("DESCRIBE … TYPE = STAGE")),
        };
        Ok(Compiled::DescribeTableStage { name, named })
    }))
}

/// The statement without the clause, and whether the type is `STAGE`; `None`
/// for a statement without the clause.
///
/// # Errors
/// `001008` for a type that Snowflake doesn't have.
fn take(sql: &str) -> Option<SfResult<(String, bool)>> {
    let tokens = Tokenizer::new(&SnowflakeDialect {}, sql).tokenize().ok()?;
    let at: Vec<usize> = (0..tokens.len())
        .filter(|i| !matches!(tokens[*i], Token::Whitespace(_)))
        .collect();
    let is = |place: usize, word: &str| {
        matches!(at.get(place).map(|i| &tokens[*i]), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    };
    if !(is(0, "DESC") || is(0, "DESCRIBE")) || !(is(1, "TABLE") || is(1, "VIEW")) {
        return None;
    }
    let end = at.len()
        - usize::from(matches!(
            at.last().map(|i| &tokens[*i]),
            Some(Token::SemiColon)
        ));
    // After the name: `TYPE`, `=` and the value.
    let clause = end.checked_sub(3).filter(|&n| n > 2)?;
    let is_clause = |n: usize| is(n, "TYPE") && tokens[at[n + 1]] == Token::Eq;
    // A clause written twice is left to the parser, which refuses it.
    if !is_clause(clause) || (clause > 5 && is_clause(clause - 3)) {
        return None;
    }
    let value = match &tokens[at[clause + 2]] {
        Token::Word(w) => w.value.clone(),
        Token::SingleQuotedString(text) => text.clone(),
        _ => return None,
    };
    let stage = value.eq_ignore_ascii_case("STAGE");
    if !stage && !value.eq_ignore_ascii_case("COLUMNS") {
        return Some(Err(SfError::new(
            "001008",
            "22023",
            format!("SQL compilation error:\ninvalid value [{value}] for parameter 'TYPE'"),
        )));
    }
    let kept = tokens[..at[clause]].iter().map(|t| match t {
        Token::Word(w) if w.quote_style == Some('"') => {
            format!("\"{}\"", w.value.replace('"', "\"\""))
        }
        other => other.to_string(),
    });
    Some(Ok((kept.collect(), stage)))
}
