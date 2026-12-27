//! The options of a `CREATE SCHEMA` which the parser does not read: they are
//! taken off the text here, and the rest compiles as usual. `TRANSIENT` and
//! `COMMENT = '…'` are kept, and `GET_DDL` writes both, and so is
//! `DATA_RETENTION_TIME_IN_DAYS = n`. `WITH MANAGED ACCESS` is not kept, so it
//! is refused.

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
    let mut taken = Vec::new();
    let transient = is(place, "TRANSIENT");
    if transient {
        taken.push(at[place]);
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
    let mut depth = 0_usize;
    while place < at.len() {
        match &tokens[at[place]] {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0
            && comment.is_none()
            && is(place, "COMMENT")
            && at.get(place + 1).map(|i| &tokens[*i]) == Some(&Token::Eq)
            && let Some(Token::SingleQuotedString(text)) = at.get(place + 2).map(|i| &tokens[*i])
        {
            comment = Some(text.clone());
            taken.extend_from_slice(&at[place..place + 3]);
            place += 3;
            continue;
        }
        if depth == 0 && is(place, "WITH") && is(place + 1, "MANAGED") && is(place + 2, "ACCESS") {
            unkept = unkept.or(Some("WITH MANAGED ACCESS"));
            taken.extend_from_slice(&at[place..place + 3]);
            place += 3;
            continue;
        }
        if depth == 0
            && retention_days.is_none()
            && is(place, "DATA_RETENTION_TIME_IN_DAYS")
            && at.get(place + 1).map(|i| &tokens[*i]) == Some(&Token::Eq)
            && let Some(Token::Number(days, _)) = at.get(place + 2).map(|i| &tokens[*i])
            && let Ok(days) = days.parse()
        {
            retention_days = Some(days);
            taken.extend_from_slice(&at[place..place + 3]);
            place += 3;
            continue;
        }
        place += 1;
    }
    if taken.is_empty() {
        return None;
    }
    let kept = tokens
        .iter()
        .enumerate()
        .filter(|(i, _)| !taken.contains(i));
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
    })
}
