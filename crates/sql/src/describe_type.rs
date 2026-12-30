//! `TYPE = COLUMNS | STAGE` of a `DESCRIBE TABLE | VIEW`, which the parser does
//! not read. snowflake-sqlalchemy reflects columns with it (#871). It can be written
//! more than once, and then the last one counts (recorded 2026-12-30, #1342).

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

/// The statement without the clauses, and whether the type is `STAGE`; `None`
/// for a statement without one.
///
/// # Errors
/// `001008` for a type that Snowflake doesn't have.
fn take(sql: &str) -> Option<SfResult<(String, bool)>> {
    // `DESC` or `DESCRIBE`; the tokens of a long text are not read for nothing.
    if !crate::lexical::mentions(sql, "desc") {
        return None;
    }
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
    let mut end = at.len()
        - usize::from(matches!(
            at.last().map(|i| &tokens[*i]),
            Some(Token::SemiColon)
        ));
    // After the name: `TYPE`, `=` and the value, once or more. From the last.
    let mut values = Vec::new();
    while let Some(clause) = end.checked_sub(3).filter(|&n| n > 2) {
        if !is(clause, "TYPE") || tokens[at[clause + 1]] != Token::Eq {
            break;
        }
        values.push(match &tokens[at[clause + 2]] {
            Token::Word(w) => &w.value,
            Token::SingleQuotedString(text) => text,
            _ => break,
        });
        end = clause;
    }
    let stage = values.first()?.eq_ignore_ascii_case("STAGE");
    // Right behind a `;` they are no clauses of this statement: left to the parser.
    if tokens[at[end - 1]] == Token::SemiColon {
        return None;
    }
    let known = |v: &str| v.eq_ignore_ascii_case("STAGE") || v.eq_ignore_ascii_case("COLUMNS");
    if let Some(value) = values.iter().rev().find(|v| !known(v)) {
        return Some(Err(SfError::new(
            "001008",
            "22023",
            format!("SQL compilation error:\ninvalid value [{value}] for parameter 'TYPE'"),
        )));
    }
    let kept = tokens[..at[end]].iter().map(|t| match t {
        Token::Word(w) if w.quote_style == Some('"') => {
            format!("\"{}\"", w.value.replace('"', "\"\""))
        }
        other => other.to_string(),
    });
    Some(Ok((kept.collect(), stage)))
}
