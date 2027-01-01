//! What `CREATE MATERIALIZED VIEW` and `CREATE DYNAMIC TABLE` take between the name and
//! `AS` (#1456, recorded 2027-01-01). A materialized view:
//!
//! ```text
//! [COPY GRANTS] [(<columns>)]
//! [[WITH] KEY = value] [CLUSTER BY (...)] [[WITH] TAG (...)] [WITH CONTACT (...)]
//! [[WITH] ROW ACCESS POLICY p ON (...)] [[WITH] AGGREGATION POLICY p [ENTITY KEY (...)]]
//! ```
//!
//! A dynamic table also takes `COPY TAGS`, `REQUIRE USER`, `FROZEN | IMMUTABLE WHERE
//! (...)`, `[WITH] STORAGE LIFECYCLE POLICY p ON (...)`, `BACKFILL FROM t [AT | BEFORE
//! (...)]`, `START AT (...)`, `PARTITION BY (...)`, `EXECUTE AS USER u [USE SECONDARY
//! ROLES ...]` and `REFRESH USING (...)` in place of `AS`.

use std::collections::BTreeSet;

use snowmock_catalog::object_types::ObjectType;
use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, is_parameter, name, unknown_property};
use crate::tag_words::{at_end, is_property, value};

/// What a materialized view has of its own.
const VIEW: [&str; 3] = ["COMMENT", "COPY", "DATA_METRIC_SCHEDULE"];

/// What a dynamic table has of its own, besides [`VIEW`]. `LAG` is the older name of
/// `TARGET_LAG`.
const TABLE: [&str; 17] = [
    "BASE_LOCATION",
    "CATALOG",
    "DATA_RETENTION_TIME_IN_DAYS",
    "EXTERNAL_VOLUME",
    "ICEBERG_VERSION",
    "INITIALIZATION_WAREHOUSE",
    "INITIALIZE",
    "LAG",
    "PATH_LAYOUT",
    "REFRESH_MODE",
    "ROW_TIMESTAMP",
    "SCHEDULER",
    "STORAGE_SERIALIZATION_POLICY",
    "TABLE_PROPERTIES",
    "TARGET_FILE_SIZE",
    "TARGET_LAG",
    "WAREHOUSE",
];

/// The clauses that only a dynamic table has, past their first word: `true` when
/// there was one here.
fn of_a_dynamic_table(c: &mut Cursor<'_>) -> SfResult<bool> {
    if c.eat(&["COPY", "TAGS"]) || c.eat(&["REQUIRE", "USER"]) {
    } else if c.eat(&["FROZEN", "WHERE"])
        || c.eat(&["IMMUTABLE", "WHERE"])
        || c.eat(&["START", "AT"])
        || c.eat(&["PARTITION", "BY"])
    {
        c.group_text()?;
    } else if c.eat(&["BACKFILL", "FROM"]) {
        name(c, 3)?;
        if c.eat(&["AT"]) || c.eat(&["BEFORE"]) {
            c.group_text()?;
        }
    } else if c.eat(&["EXECUTE", "AS", "USER"]) {
        name(c, 1)?;
        if c.eat(&["USE", "SECONDARY", "ROLES"]) {
            name(c, 1)?;
            while c.peek() == Some(&Token::Comma) {
                c.next();
                name(c, 1)?;
            }
        }
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// Fails for what Snowflake's grammar has no place for, then for a property written
/// twice, then for one that the type doesn't have. `DATA METRIC FUNCTION` and what
/// follows it isn't looked at.
///
/// # Errors
/// `001003`; `001424`; `001420`, which names `TABLE` for a materialized view.
pub(crate) fn check(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    let dynamic = ty.name == "DYNAMIC TABLE";
    let mut seen = BTreeSet::new();
    let (mut twice, mut unknown) = (None, Vec::new());
    while !at_end(&c) && c.word_at(0).as_deref() != Some("AS") {
        if dynamic && c.word_at(0).as_deref() == Some("REFRESH") {
            break;
        }
        if dynamic && of_a_dynamic_table(&mut c)? {
        } else if c.peek() == Some(&Token::LParen) {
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
            } else if dynamic && c.eat(&["STORAGE", "LIFECYCLE", "POLICY"]) {
                name(&mut c, 3)?;
                if c.eat(&["ON"]) {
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
                let own = VIEW.contains(&key.as_str()) || dynamic && TABLE.contains(&key.as_str());
                if !(own || is_parameter(&key)) {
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
        if dynamic {
            return Err(unknown_property(ty, key));
        }
        Err(SfError::new(
            "001420",
            "22023",
            format!("SQL compilation error:\ninvalid property '{key}' for 'TABLE'"),
        ))
    })
}
