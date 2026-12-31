//! The words that `CREATE EVENT TABLE` takes behind the name (#1456, recorded
//! 2026-12-31): these clauses, in any order:
//!
//! ```text
//! CLUSTER BY [LINEAR] (...)
//! COPY GRANTS
//! [WITH] ROW ACCESS POLICY <name> ON (...)
//! [WITH] STORAGE LIFECYCLE POLICY <name> ON (...)
//! [WITH] TAG (...)
//! [WITH] KEY = value [,]
//! ```

use snowmock_core::SfResult;
use sqlparser::tokenizer::Token;

use crate::generic::Cursor;
use crate::tag_words::{at_end, is_property, value};

/// Fails for what Snowflake's grammar has no place for. A comma may follow a
/// property, also the last one, and no other clause.
///
/// # Errors
/// `001003`.
pub(crate) fn check(mut c: Cursor<'_>) -> SfResult<()> {
    while !at_end(&c) {
        if c.eat(&["COPY", "GRANTS"]) {
            continue;
        }
        if c.eat(&["CLUSTER", "BY"]) {
            let _ = c.eat(&["LINEAR"]);
            c.group_text()?;
            continue;
        }
        let _ = c.eat(&["WITH"]);
        if c.eat(&["ROW", "ACCESS", "POLICY"]) || c.eat(&["STORAGE", "LIFECYCLE", "POLICY"]) {
            value(&mut c)?;
            if !c.eat(&["ON"]) {
                return Err(c.unexpected());
            }
            c.group_text()?;
        } else if c.eat(&["TAG"]) {
            c.group_text()?;
        } else if is_property(&c) {
            c.pos += 2;
            value(&mut c)?;
            if c.peek() == Some(&Token::Comma) {
                c.next();
            }
        } else {
            return Err(c.unexpected());
        }
    }
    Ok(())
}
