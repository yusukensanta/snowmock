//! What `CREATE PIPE` takes between the name and `AS` (#1456, recorded 2027-01-01):
//!
//! ```text
//! [WITH] TAG (...)
//! [WITH] KEY = value [,]
//! ```

use snowmock_catalog::object_types::ObjectType;
use snowmock_core::SfResult;
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, unknown_property};
use crate::tag_words::{at_end, is_property, value};

const PROPERTIES: [&str; 6] = [
    "AUTO_INGEST",
    "AWS_SNS_TOPIC",
    "COMMENT",
    "ERROR_INTEGRATION",
    "INTEGRATION",
    "PIPE_EXECUTION_PAUSED",
];

/// Fails for what Snowflake's grammar has no place for, and then for a property that a
/// pipe doesn't have. What follows `AS` isn't looked at.
///
/// # Errors
/// `001003`; `001420`.
pub(crate) fn check(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    let mut unknown = Vec::new();
    while !at_end(&c) && !c.eat(&["AS"]) {
        let _ = c.eat(&["WITH"]);
        if c.eat(&["TAG"]) {
            c.group_text()?;
        } else if is_property(&c) {
            let key = c.peek().map(ToString::to_string).unwrap_or_default();
            if !PROPERTIES.contains(&key.to_ascii_uppercase().as_str()) {
                unknown.push(key);
            }
            c.pos += 2;
            value(&mut c)?;
            if c.peek() == Some(&Token::Comma) {
                c.next();
            }
        } else {
            // A word is taken for the key of a property, so what is wrong is what
            // stands behind it.
            if matches!(c.peek(), Some(Token::Word(_))) {
                c.next();
            }
            return Err(c.unexpected_or_end());
        }
    }
    // Of several, Snowflake names the first by the alphabet.
    let first = unknown.iter().min_by_key(|key| key.to_ascii_uppercase());
    first.map_or(Ok(()), |key| Err(unknown_property(ty, key)))
}
