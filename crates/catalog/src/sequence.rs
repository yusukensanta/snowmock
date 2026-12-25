//! Sequences (fidelity L2): validated options, the values they hand out, and
//! their `SHOW` and `DESCRIBE` rows.
//!
//! A Snowflake sequence generates numbers that are unique across sessions and
//! statements. Its state is metadata in the cloud services layer: a start
//! value, an increment and the next value to hand out. Snowflake promises
//! that values are distinct and, for a sequence with `ORDER`, that a later
//! statement gets larger values (smaller ones for a negative increment). It
//! does not promise that no value is skipped.
//!
//! In snowmock a sequence is a generic object ([`crate::object_types`]) whose
//! properties this module gives a meaning:
//! - `START` and `INCREMENT`, as written in `CREATE SEQUENCE` or 1;
//! - `ORDER`, `TRUE` or `FALSE`, only when the statement said `ORDER` or
//!   `NOORDER`;
//! - [`NEXT`], the next value to hand out, once one was handed out.
//!
//! [`next_values`] hands out a block of values and moves [`NEXT`] past it in
//! one step, so two statements never get the same value.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use snowmock_core::{SfError, SfResult, Value};

use crate::object::{CatalogObject, ObjectKey};
use crate::show::{ShowColumn, ShowResult, ltz, text};
use crate::store::MetadataStore;

/// The storage type of sequences.
pub const KIND: &str = "SEQUENCE";
/// The first value.
pub const START: &str = "START";
/// The step between two values.
pub const INCREMENT: &str = "INCREMENT";
/// `TRUE` for `ORDER`, `FALSE` for `NOORDER`.
pub const ORDER: &str = "ORDER";
/// The next value to hand out. Lower case, so no statement can set it: the
/// parser upper-cases every key.
pub const NEXT: &str = "snowmock.next";

/// Serialises [`next_values`] and [`next_identity_values`]: reading a sequence
/// (or a table with an identity column) and writing it back are two calls of
/// the store.
static HANDING_OUT: Mutex<()> = Mutex::new(());

/// Keeps every sequence from handing out values until the guard is dropped.
/// For a change that reads a sequence or a table and writes it back (`ALTER
/// SEQUENCE`, `ALTER TABLE`): values taken in between would be handed out
/// again.
pub fn hold() -> MutexGuard<'static, ()> {
    HANDING_OUT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn integer(props: &BTreeMap<String, String>, key: &str) -> SfResult<Option<i64>> {
    props
        .get(key)
        .map(|v| {
            v.parse::<i64>().map_err(|_| {
                crate::parameters::invalid_value(key, &crate::parameters::as_written(v))
            })
        })
        .transpose()
}

/// Validates the properties of a sequence after `CREATE` or `ALTER`.
///
/// # Errors
/// `001008` for a `START` or `INCREMENT` that is not a 64-bit integer, and
/// for an `INCREMENT` of 0.
pub fn normalize(props: &mut BTreeMap<String, String>) -> SfResult<()> {
    integer(props, START)?;
    if integer(props, INCREMENT)? == Some(0) {
        return Err(crate::parameters::invalid_value(INCREMENT, "0"));
    }
    Ok(())
}

/// The sequence's first value.
fn start(o: &CatalogObject) -> SfResult<i64> {
    Ok(integer(&o.properties, START)?.unwrap_or(1))
}

/// The sequence's step.
fn increment(o: &CatalogObject) -> SfResult<i64> {
    Ok(integer(&o.properties, INCREMENT)?.unwrap_or(1))
}

/// The value the sequence hands out next.
fn next(o: &CatalogObject) -> SfResult<i64> {
    match integer(&o.properties, NEXT)? {
        Some(next) => Ok(next),
        None => start(o),
    }
}

/// Whether the sequence has `ORDER`. One created without `ORDER` or `NOORDER`
/// follows the default of the `NOORDER_SEQUENCE_AS_DEFAULT` parameter, which
/// is true: no order.
fn ordered(o: &CatalogObject) -> bool {
    o.properties.get(ORDER).is_some_and(|v| v == "TRUE")
}

/// What a sequence is and where it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    /// The first value.
    pub start: i64,
    /// The step between two values.
    pub increment: i64,
    /// The value handed out next.
    pub next: i64,
    /// Whether the sequence has `ORDER`.
    pub ordered: bool,
}

/// The state of the sequence `o`.
///
/// # Errors
/// An internal error for a stored property that is no integer.
pub fn state(o: &CatalogObject) -> SfResult<State> {
    Ok(State {
        start: start(o)?,
        increment: increment(o)?,
        next: next(o)?,
        ordered: ordered(o),
    })
}

/// Refuses `ALTER SEQUENCE ... SET ORDER` on a sequence that has `NOORDER`,
/// which Snowflake doesn't allow. `changes` are the properties being set.
///
/// # Errors
/// `SNOWMOCK-0001`: Snowflake's own code for this is not recorded.
pub fn check_alter(o: &CatalogObject, changes: &BTreeMap<String, String>) -> SfResult<()> {
    if changes.get(ORDER).is_some_and(|v| v == "TRUE") && !ordered(o) {
        return Err(SfError::not_supported(
            "ALTER SEQUENCE ... SET ORDER on a sequence with NOORDER (Snowflake refuses it too)",
        ));
    }
    Ok(())
}

/// Values handed out by one call of [`next_values`]: `first`, `first +
/// increment`, and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    /// The first value.
    pub first: i64,
    /// The step between two values.
    pub increment: i64,
}

fn out_of_range(key: &ObjectKey) -> SfError {
    // Snowflake fails the query too; its code and wording are not recorded.
    SfError::not_supported(format!(
        "A value of sequence '{}' outside the range of a 64-bit integer",
        key.qualified()
    ))
}

/// Hands out `count` values of the sequence `key` and moves it past them.
/// `None` when no such sequence exists. With a `count` of 0 nothing changes.
///
/// # Errors
/// `SNOWMOCK-0001` when the next value after the block doesn't fit a 64-bit
/// integer: the statement fails and the sequence stays where it was.
pub fn next_values(
    store: &dyn MetadataStore,
    key: &ObjectKey,
    count: u64,
) -> SfResult<Option<Block>> {
    let _one_at_a_time = hold();
    let Some(mut sequence) = store.object(key)? else {
        return Ok(None);
    };
    let block = Block {
        first: next(&sequence)?,
        increment: increment(&sequence)?,
    };
    if count == 0 {
        return Ok(Some(block));
    }
    let after = i64::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(block.increment))
        .and_then(|span| block.first.checked_add(span))
        .ok_or_else(|| out_of_range(key))?;
    sequence.properties.insert(NEXT.into(), after.to_string());
    store.update_object(key, sequence)?;
    Ok(Some(block))
}

/// Hands out `count` values of the `AUTOINCREMENT` / `IDENTITY` column
/// `column` of `table` (database, schema, name) and moves it past them.
/// `None` when the table or the column is gone, or the column is no such
/// column any more.
///
/// # Errors
/// `SNOWMOCK-0001` when the next value after the block doesn't fit a 64-bit
/// integer: the statement fails and the column's sequence stays where it was.
pub fn next_identity_values(
    store: &dyn MetadataStore,
    table: (&str, &str, &str),
    column: &str,
    count: u64,
) -> SfResult<Option<Block>> {
    let _one_at_a_time = hold();
    let (database, schema, name) = table;
    let Some(mut stored) = store.table(database, schema, name)? else {
        return Ok(None);
    };
    let Some(identity) = stored
        .columns
        .iter_mut()
        .find(|c| c.name == column)
        .and_then(|c| c.identity.as_mut())
    else {
        return Ok(None);
    };
    let block = Block {
        first: identity.next,
        increment: identity.increment,
    };
    if count == 0 {
        return Ok(Some(block));
    }
    identity.next = i64::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(block.increment))
        .and_then(|span| block.first.checked_add(span))
        .ok_or_else(|| {
            SfError::not_supported(format!(
                "A value of the identity column '{column}' of '{database}.{schema}.{name}' \
                 outside the range of a 64-bit integer"
            ))
        })?;
    store.update_table(table, stored)?;
    Ok(Some(block))
}

/// The columns of `SHOW SEQUENCES` and of `DESCRIBE SEQUENCE`.
pub const SHOW_SEQUENCES: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("database_name"),
    text("schema_name"),
    crate::show::number("next_value"),
    crate::show::number("interval"),
    text("owner"),
    text("comment"),
    text("owner_role_type"),
    text("ordered"),
];

fn integer_value(n: i64) -> Value {
    Value::Number {
        unscaled: i128::from(n),
        scale: 0,
    }
}

fn row(o: &CatalogObject) -> SfResult<Vec<Value>> {
    Ok(vec![
        Value::timestamp_ltz(o.created_on),
        Value::text(&o.key.name),
        Value::opt_text(o.key.database.clone()),
        Value::opt_text(o.key.schema.clone()),
        integer_value(next(o)?),
        integer_value(increment(o)?),
        Value::text(&o.owner),
        Value::text(o.comment.as_deref().unwrap_or_default()),
        Value::text("ROLE"),
        Value::text(if ordered(o) { "Y" } else { "N" }),
    ])
}

/// `SHOW SEQUENCES`: one row for each of `objects`.
///
/// # Errors
/// An internal error for a stored property that is no integer.
pub fn show(objects: &[CatalogObject]) -> SfResult<ShowResult> {
    Ok(ShowResult {
        columns: SHOW_SEQUENCES,
        rows: objects.iter().map(row).collect::<SfResult<_>>()?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use snowmock_core::Timestamp;

    use super::*;
    use crate::{CreateMode, Database, MemoryStore, Schema};

    fn key(name: &str) -> ObjectKey {
        ObjectKey {
            kind: KIND.into(),
            database: Some("DB".into()),
            schema: Some("S".into()),
            name: name.into(),
            signature: String::new(),
        }
    }

    fn store_with(name: &str, props: &[(&str, &str)]) -> MemoryStore {
        let store = MemoryStore::default();
        let at = Timestamp::from_micros(0);
        let db = Database {
            name: "DB".into(),
            created_on: at,
            owner: "R".into(),
            comment: None,
            transient: false,
        };
        store.create_database(db, CreateMode::Fail).unwrap();
        let schema = Schema {
            database: "DB".into(),
            name: "S".into(),
            created_on: at,
            owner: "R".into(),
            comment: None,
            transient: false,
        };
        store.create_schema(schema, CreateMode::Fail).unwrap();
        let mut properties: BTreeMap<String, String> = props
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        normalize(&mut properties).unwrap();
        let sequence = CatalogObject {
            key: key(name),
            subtype: None,
            created_on: at,
            owner: "R".into(),
            comment: None,
            properties,
            definition: None,
        };
        store.create_object(sequence, CreateMode::Fail).unwrap();
        store
    }

    #[test]
    fn blocks_follow_each_other() {
        let store = store_with("SEQ", &[]);
        let block = |count| next_values(&store, &key("SEQ"), count).unwrap().unwrap();
        assert_eq!(
            block(1),
            Block {
                first: 1,
                increment: 1
            }
        );
        assert_eq!(
            block(3),
            Block {
                first: 2,
                increment: 1
            }
        );
        // Asking for nothing hands out nothing.
        assert_eq!(
            block(0),
            Block {
                first: 5,
                increment: 1
            }
        );
        assert_eq!(
            block(1),
            Block {
                first: 5,
                increment: 1
            }
        );
        assert_eq!(next_values(&store, &key("OTHER"), 1).unwrap(), None);

        let store = store_with("SEQ", &[(START, "10"), (INCREMENT, "-3")]);
        let block = |count| next_values(&store, &key("SEQ"), count).unwrap().unwrap();
        assert_eq!(
            block(2),
            Block {
                first: 10,
                increment: -3
            }
        );
        assert_eq!(
            block(1),
            Block {
                first: 4,
                increment: -3
            }
        );
    }

    #[test]
    fn a_block_past_the_range_fails_and_changes_nothing() {
        let max = i64::MAX.to_string();
        let store = store_with("SEQ", &[(START, &max)]);
        let failed = next_values(&store, &key("SEQ"), 1).unwrap_err();
        assert_eq!(failed.code, "SNOWMOCK-0001");
        let shown = show(&store.objects(KIND, None, None).unwrap()).unwrap();
        assert_eq!(shown.rows[0][4], integer_value(i64::MAX));
    }

    #[test]
    fn an_identity_column_has_a_sequence_of_its_own() {
        use crate::{ColumnDef, Identity, Table, TableKind};
        use snowmock_core::SfType;

        let store = store_with("SEQ", &[]);
        let mut id = ColumnDef::new("ID", SfType::INTEGER);
        id.identity = Some(Identity {
            start: 10,
            increment: 5,
            order: None,
            next: 10,
        });
        let table = Table {
            database: "DB".into(),
            schema: "S".into(),
            name: "T".into(),
            kind: TableKind::Permanent,
            created_on: Timestamp::from_micros(0),
            owner: "R".into(),
            comment: None,
            columns: vec![id, ColumnDef::new("V", SfType::INTEGER)],
        };
        store.create_table(table, CreateMode::Fail).unwrap();
        let t = ("DB", "S", "T");
        let block = |column, count| next_identity_values(&store, t, column, count).unwrap();
        assert_eq!(
            block("ID", 2),
            Some(Block {
                first: 10,
                increment: 5
            })
        );
        assert_eq!(
            block("ID", 1),
            Some(Block {
                first: 20,
                increment: 5
            })
        );
        assert_eq!(block("V", 1), None);
        assert_eq!(block("NONE", 1), None);
        assert_eq!(
            next_identity_values(&store, ("DB", "S", "X"), "ID", 1).unwrap(),
            None
        );
        let stored = store.table("DB", "S", "T").unwrap().unwrap();
        assert_eq!(stored.columns[0].identity.unwrap().next, 25);
        assert_eq!(
            stored.columns[0].identity.unwrap().describe(),
            "IDENTITY START 10 INCREMENT 5 NOORDER"
        );
        // The sequence of the same schema is another one.
        assert_eq!(
            next_values(&store, &key("SEQ"), 1).unwrap().unwrap().first,
            1
        );
    }

    #[test]
    fn options_are_checked() {
        let props = |k: &str, v: &str| BTreeMap::from([(k.to_string(), v.to_string())]);
        assert_eq!(
            normalize(&mut props(INCREMENT, "0")).unwrap_err().code,
            "001008"
        );
        assert_eq!(
            normalize(&mut props(START, "1.5")).unwrap_err().code,
            "001008"
        );
        let too_large = normalize(&mut props(START, "9223372036854775808")).unwrap_err();
        assert_eq!(too_large.code, "001008");
        assert!(normalize(&mut props(START, "-9223372036854775808")).is_ok());
    }

    #[test]
    fn show_has_the_next_value_the_interval_and_the_order() {
        let store = store_with("SEQ", &[(START, "5"), (INCREMENT, "2"), (ORDER, "TRUE")]);
        next_values(&store, &key("SEQ"), 2).unwrap();
        let objects = store.objects(KIND, None, None).unwrap();
        let shown = show(&objects).unwrap();
        let names: Vec<&str> = shown.columns.iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            [
                "created_on",
                "name",
                "database_name",
                "schema_name",
                "next_value",
                "interval",
                "owner",
                "comment",
                "owner_role_type",
                "ordered"
            ]
        );
        assert_eq!(
            shown.rows[0][1..],
            [
                Value::text("SEQ"),
                Value::text("DB"),
                Value::text("S"),
                integer_value(9),
                integer_value(2),
                Value::text("R"),
                Value::text(""),
                Value::text("ROLE"),
                Value::text("Y"),
            ]
        );
        // NOORDER can't become ORDER.
        let plain = store_with("SEQ", &[])
            .objects(KIND, None, None)
            .unwrap()
            .remove(0);
        let set = |v: &str| BTreeMap::from([(ORDER.to_string(), v.to_string())]);
        assert!(check_alter(&plain, &set("TRUE")).is_err());
        assert!(check_alter(&plain, &set("FALSE")).is_ok());
        assert!(check_alter(&objects[0], &set("TRUE")).is_ok());
    }
}
