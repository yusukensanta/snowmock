//! The options of a `CREATE SCHEMA` which the parser does not read: they are
//! taken off the text here, and the rest compiles as usual. `TRANSIENT` and
//! `COMMENT = '…'` are kept, and `GET_DDL` writes both, and so is
//! `DATA_RETENTION_TIME_IN_DAYS = n`. `WITH MANAGED ACCESS` is not kept, so it
//! is refused.
//!
//! All are taken in one pass: a statement can repeat them without end. A name written
//! twice in the same spelling is an error, as on Snowflake. Of one spelled two ways
//! the first counts; Snowflake picks by the spellings (recorded 2026-12-30, #1342).

use std::collections::BTreeSet;

use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

/// A `CREATE SCHEMA` without those words, and what they said.
pub(crate) struct SchemaOptions {
    pub(crate) rest: String,
    pub(crate) transient: bool,
    pub(crate) comment: Option<String>,
    pub(crate) retention_days: Option<u64>,
    /// The first option that snowmock can't keep.
    pub(crate) unkept: Option<&'static str>,
    /// The first name written twice, as it was written.
    pub(crate) duplicate: Option<String>,
}

/// `None` for any other statement, and for one that has none of these.
pub(crate) fn take(sql: &str) -> Option<SchemaOptions> {
    let tokens = Tokenizer::new(&SnowflakeDialect {}, sql).tokenize().ok()?;
    let at: Vec<usize> = (0..tokens.len())
        .filter(|i| !matches!(tokens[*i], Token::Whitespace(_)))
        .collect();
    let is = |place: usize, word: &str| {
        matches!(at.get(place).map(|i| &tokens[*i]), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    };
    let mut place = usize::from(is(0, "CREATE"));
    if place == 0 {
        return None;
    }
    if is(place, "OR") && is(place + 1, "REPLACE") {
        place += 2;
    }
    // By the place of the token.
    let mut taken = vec![false; tokens.len()];
    let transient = is(place, "TRANSIENT");
    if transient {
        taken[at[place]] = true;
        place += 1;
    }
    if !is(place, "SCHEMA") {
        return None;
    }
    // A clone reads both words itself (`clone.rs`).
    if (place..at.len()).any(|i| is(i, "CLONE")) {
        return None;
    }
    let mut comment = None;
    let mut unkept = None;
    let mut retention_days = None;
    let mut written = BTreeSet::new();
    let mut duplicate = None;
    // Names written twice are looked for in the first statement alone.
    let mut first_statement = true;
    let mut depth = 0_usize;
    while place < at.len() {
        match &tokens[at[place]] {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::SemiColon if depth == 0 => first_statement = false,
            _ => {}
        }
        if depth == 0
            && is(place, "COMMENT")
            && at.get(place + 1).map(|i| &tokens[*i]) == Some(&Token::Eq)
            && let Some(Token::SingleQuotedString(text)) = at.get(place + 2).map(|i| &tokens[*i])
        {
            comment.get_or_insert_with(|| text.clone());
            let name = tokens[at[place]].to_string();
            if first_statement && !written.insert(name.clone()) {
                duplicate.get_or_insert(name);
            }
            at[place..place + 3].iter().for_each(|&i| taken[i] = true);
            place += 3;
            continue;
        }
        if depth == 0 && is(place, "WITH") && is(place + 1, "MANAGED") && is(place + 2, "ACCESS") {
            unkept = unkept.or(Some("WITH MANAGED ACCESS"));
            at[place..place + 3].iter().for_each(|&i| taken[i] = true);
            place += 3;
            continue;
        }
        if depth == 0
            && is(place, "DATA_RETENTION_TIME_IN_DAYS")
            && at.get(place + 1).map(|i| &tokens[*i]) == Some(&Token::Eq)
            && let Some(Token::Number(days, _)) = at.get(place + 2).map(|i| &tokens[*i])
            && let Ok(days) = days.parse()
        {
            retention_days.get_or_insert(days);
            let name = tokens[at[place]].to_string();
            if first_statement && !written.insert(name.clone()) {
                duplicate.get_or_insert(name);
            }
            at[place..place + 3].iter().for_each(|&i| taken[i] = true);
            place += 3;
            continue;
        }
        place += 1;
    }
    if !taken.contains(&true) {
        return None;
    }
    let kept = tokens.iter().enumerate().filter(|(i, _)| !taken[*i]);
    let rest = kept.map(|(_, t)| match t {
        Token::Word(w) if w.quote_style == Some('"') => {
            format!("\"{}\"", w.value.replace('"', "\"\""))
        }
        other => other.to_string(),
    });
    Some(SchemaOptions {
        rest: rest.collect(),
        transient,
        comment,
        retention_days,
        unkept,
        duplicate,
    })
}
