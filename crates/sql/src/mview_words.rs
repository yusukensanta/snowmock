//! What `CREATE MATERIALIZED VIEW` takes between the name and `AS` (#1456, recorded
//! 2027-01-01):
//!
//! ```text
//! [COPY GRANTS] [(<columns>)]
//! [[WITH] KEY = value] [CLUSTER BY (...)] [[WITH] TAG (...)] [WITH CONTACT (...)]
//! [[WITH] ROW ACCESS POLICY p ON (...)] [[WITH] AGGREGATION POLICY p [ENTITY KEY (...)]]
//! ```

use std::collections::BTreeSet;

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, is_parameter, name};
use crate::tag_words::{at_end, is_property, value};

/// What a materialized view has of its own.
const PROPERTIES: [&str; 3] = ["COMMENT", "COPY", "DATA_METRIC_SCHEDULE"];

/// Fails for what Snowflake's grammar has no place for, then for a property written
/// twice, then for one that a materialized view doesn't have. `DATA METRIC FUNCTION`
/// and what follows it isn't looked at.
///
/// # Errors
/// `001003`; `001424`; `001420`, which names `TABLE`.
pub(crate) fn check(mut c: Cursor<'_>) -> SfResult<()> {
    let mut seen = BTreeSet::new();
    let (mut twice, mut unknown) = (None, Vec::new());
    while !at_end(&c) && c.word_at(0).as_deref() != Some("AS") {
        if c.peek() == Some(&Token::LParen) {
            c.group_text()?;
        } else if c.peek() == Some(&Token::Comma) {
            c.next();
        } else if c.eat(&["COPY", "GRANTS"]) {
        } else if c.eat(&["CLUSTER", "BY"]) {
            let _ = c.eat(&["LINEAR"]);
            c.group_text()?;
        } else {
            let _ = c.eat(&["WITH"]);
            if c.eat(&["TAG"]) || c.eat(&["CONTACT"]) {
                c.group_text()?;
            } else if c.eat(&["ROW", "ACCESS", "POLICY"]) {
                name(&mut c, 3)?;
                if c.eat(&["ON"]) {
                    c.group_text()?;
                }
            } else if c.eat(&["AGGREGATION", "POLICY"]) {
                name(&mut c, 3)?;
                if c.eat(&["ENTITY", "KEY"]) {
                    c.group_text()?;
                }
            } else if c.eat(&["DATA", "METRIC", "FUNCTION"]) {
                break;
            } else if is_property(&c) {
                let written = c.peek().map(ToString::to_string).unwrap_or_default();
                let key = written.to_ascii_uppercase();
                if !seen.insert(key.clone()) {
                    twice.get_or_insert_with(|| written.clone());
                }
                if !(PROPERTIES.contains(&key.as_str()) || is_parameter(&key)) {
                    unknown.push(written);
                }
                c.pos += 2;
                value(&mut c)?;
            } else {
                // Any other word than `SECURE` is taken for the key of a property.
                if c.word_at(0).is_some_and(|word| word != "SECURE") {
                    c.next();
                }
                return Err(c.unexpected_or_end());
            }
        }
    }
    if let Some(key) = twice {
        return Err(SfError::new(
            "001424",
            "42601",
            format!("SQL compilation error:\nduplicate property '{key}';"),
        ));
    }
    // Of several, Snowflake names the first by the alphabet.
    let first = unknown.iter().min_by_key(|key| key.to_ascii_uppercase());
    first.map_or(Ok(()), |key| {
        Err(SfError::new(
            "001420",
            "22023",
            format!("SQL compilation error:\ninvalid property '{key}' for 'TABLE'"),
        ))
    })
}
