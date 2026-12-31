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
//! - [`NEXT`], the next value to hand out, once one was handed out;
//! - [`RESERVED`], for a sequence without `ORDER`: the end of the block that
//!   was set aside for it, once a value was handed out.
//!
//! [`next_values`] hands out a block of values and moves [`NEXT`] past it in
//! one step, so two statements never get the same value.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use snowmock_core::engine_locks::Held;
use snowmock_core::{SfError, SfResult, Timestamp, Value};

use crate::model::ColumnDef;
use crate::model::Table;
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
/// The first value after the ones that are set aside. Snowflake sets values
/// of a sequence without `ORDER` aside in blocks of [`BLOCK`], shows this one
/// as the sequence's `next_value`, and goes on from it when the increment
/// changes (recorded 2026-12-25).
pub const RESERVED: &str = "snowmock.reserved";
/// How many values Snowflake sets aside at a time.
const BLOCK: u64 = 100;

/// Serialises [`next_values`] and [`next_identity_values`]: reading a sequence
/// (or a table with an identity column) and writing it back are two calls of
/// the store.
static HANDING_OUT: Mutex<()> = Mutex::new(());

/// Keeps every sequence from handing out values until the guard is dropped.
/// For a change that reads a sequence or a table and writes it back (`ALTER
/// SEQUENCE`, `ALTER TABLE`): values taken in between would be handed out
/// again. Every `CREATE` and `DROP`, `ALTER` of a generic object, `GRANT` and
/// `REVOKE` hold it too, so that none undoes another. It can't be taken twice in
/// one thread.
///
/// The engine's threads take it to hand out values, so whoever holds it never
/// waits for them or for a turn (#1629).
pub fn hold() -> Alone {
    let lock = HANDING_OUT.lock().unwrap_or_else(PoisonError::into_inner);
    Alone {
        _lock: lock,
        _held: Held::new(),
    }
}

/// [`hold`], until this is dropped.
#[must_use]
pub struct Alone {
    _lock: MutexGuard<'static, ()>,
    _held: Held,
}

fn error(code: &str, state: &str, text: &str) -> SfError {
    SfError::new(code, state, format!("SQL compilation error:\n{text}"))
}

/// `001422`: an increment of 0, which no sequence can have (recorded
/// 2026-12-25, for `CREATE SEQUENCE`, `ALTER SEQUENCE` and `IDENTITY(1, 0)`).
#[must_use]
pub fn zero_increment() -> SfError {
    error(
        "001422",
        "22023",
        "invalid value '0' for property 'SEQUENCE_INCREMENT'",
    )
}

/// `text`, the value of [`START`] or [`INCREMENT`], as a 64-bit integer.
///
/// # Errors
/// `001008` when it doesn't fit (recorded 2026-12-25).
pub fn parse_integer(key: &str, text: &str) -> SfResult<i64> {
    text.parse().map_err(|_| {
        crate::parameters::invalid_value(
            &format!("SEQUENCE_{key}"),
            &crate::parameters::as_written(text),
        )
    })
}

fn integer(props: &BTreeMap<String, String>, key: &str) -> SfResult<Option<i64>> {
    props.get(key).map(|v| parse_integer(key, v)).transpose()
}

/// Validates the properties of a sequence after `CREATE` or `ALTER`.
///
/// # Errors
/// `001008` for a `START` or `INCREMENT` that is not a 64-bit integer,
/// `001422` for an `INCREMENT` of 0.
pub fn normalize(props: &mut BTreeMap<String, String>) -> SfResult<()> {
    integer(props, START)?;
    if integer(props, INCREMENT)? == Some(0) {
        return Err(zero_increment());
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
    /// The value Snowflake shows as the next one: for a sequence without
    /// `ORDER`, the first one after the block that is set aside.
    pub next: i64,
    /// Whether the sequence has `ORDER`.
    pub ordered: bool,
}

/// The value that `SHOW` and `INFORMATION_SCHEMA` call the next one.
fn shown_next(o: &CatalogObject) -> SfResult<i64> {
    match integer(&o.properties, RESERVED)? {
        Some(reserved) => Ok(reserved),
        None => next(o),
    }
}

/// The end of the values that are set aside once the sequence stands at
/// `after`: whole blocks after `reserved`, up to the end of the range.
fn reserve(reserved: i64, after: i64, increment: i64) -> i64 {
    let step = i128::from(increment);
    let missing = (i128::from(after) - i128::from(reserved)) / step;
    if missing <= 0 {
        return reserved;
    }
    let size = i128::from(BLOCK);
    let end = i128::from(reserved) + (missing + size - 1) / size * size * step;
    i64::try_from(end).unwrap_or(if step > 0 { i64::MAX } else { i64::MIN })
}

/// The state of the sequence `o`.
///
/// # Errors
/// An internal error for a stored property that is no integer.
pub fn state(o: &CatalogObject) -> SfResult<State> {
    Ok(State {
        start: start(o)?,
        increment: increment(o)?,
        next: shown_next(o)?,
        ordered: ordered(o),
    })
}

/// Sets `changes`, the options of `ALTER SEQUENCE`, on the sequence `o`.
///
/// # Errors
/// `002008` for `ORDER` on a sequence that has `NOORDER`; `001008` and
/// `001422` as for [`normalize`].
pub fn alter(o: &mut CatalogObject, mut changes: BTreeMap<String, String>) -> SfResult<()> {
    if changes.get(ORDER).is_some_and(|v| v == "TRUE") && !ordered(o) {
        return Err(error(
            "002008",
            "55000",
            "Invalid operation ALTER NOORDER SEQUENCE TO ORDER",
        ));
    }
    normalize(&mut changes)?;
    if let Some(new) = integer(&changes, INCREMENT)?
        && new != increment(o)?
        && let Some(reserved) = o.properties.remove(RESERVED)
    {
        // What was set aside counted in the old steps: it is given up.
        o.properties.insert(NEXT.into(), reserved);
    }
    if let Some(comment) = changes.remove("COMMENT") {
        o.comment = Some(comment);
    }
    o.properties.append(&mut changes);
    Ok(())
}

/// `CREATE OR ALTER SEQUENCE` for the sequence `o`, which exists: `wanted` are
/// the options of the statement. An increment or a comment that it doesn't
/// name goes back to its default; the start and the order stay.
///
/// # Errors
/// `001521` for another start, `002008` for `ORDER` on a sequence that has
/// `NOORDER`; `001008` and `001422` as for [`normalize`].
pub fn create_or_alter(
    o: &mut CatalogObject,
    mut wanted: BTreeMap<String, String>,
) -> SfResult<()> {
    normalize(&mut wanted)?;
    if let Some(new) = integer(&wanted, START)?
        && new != start(o)?
    {
        return Err(SfError::new(
            "001521",
            "55000",
            "SQL compilation error: Property 'SEQUENCE_START' cannot be changed in CREATE OR ALTER.",
        ));
    }
    if wanted.get(ORDER).is_some_and(|v| v == "TRUE") && !ordered(o) {
        return Err(error(
            "002008",
            "55000",
            "Invalid operation Cannot change a NOORDER sequence to ORDER. \
             A sequence set to NOORDER cannot be converted back to ORDER.",
        ));
    }
    wanted.remove(START);
    wanted
        .entry(INCREMENT.into())
        .or_insert_with(|| "1".to_string());
    o.comment = None;
    alter(o, wanted)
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

/// How a sequence stood before a block was handed out: its stored [`NEXT`] and
/// [`RESERVED`]. Both are empty for an identity column.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Before {
    /// [`NEXT`], if one was stored.
    pub next: Option<i64>,
    /// [`RESERVED`], if one was stored.
    pub reserved: Option<i64>,
}

/// `090151`: the value after the ones asked for doesn't fit 64 bits. For the
/// last value of the range too, as on Snowflake (recorded 2026-12-25). An
/// identity column's sequence is called `AUTOINCREMENT` there.
fn out_of_range(sequence: &str) -> SfError {
    SfError::new(
        "090151",
        "22000",
        format!("Sequence value has exceeded valid range in sequence object {sequence}."),
    )
}

/// `first` moved on by `count` steps, if that fits.
fn after(first: i64, increment: i64, count: u64) -> Option<i64> {
    let span = i64::try_from(count).ok()?.checked_mul(increment)?;
    first.checked_add(span)
}

/// Hands out `count` values of the sequence `key` and moves it past them.
/// `None` when no such sequence exists. With a `count` of 0 nothing changes.
///
/// # Errors
/// `090151` when the next value after the block doesn't fit a 64-bit
/// integer: the statement fails and the sequence stays where it was.
pub fn next_values(
    store: &dyn MetadataStore,
    key: &ObjectKey,
    count: u64,
) -> SfResult<Option<Block>> {
    Ok(hand_out(store, key, count)?.map(|(block, _)| block))
}

/// [`next_values`], with how the sequence stood before, for [`give_back`].
///
/// # Errors
/// As [`next_values`].
pub fn hand_out(
    store: &dyn MetadataStore,
    key: &ObjectKey,
    count: u64,
) -> SfResult<Option<(Block, Before)>> {
    let _one_at_a_time = hold();
    let Some(mut sequence) = store.object(key)? else {
        return Ok(None);
    };
    let block = Block {
        first: next(&sequence)?,
        increment: increment(&sequence)?,
    };
    let stored = |name| {
        if sequence.properties.contains_key(name) {
            integer(&sequence.properties, name)
        } else {
            Ok(None)
        }
    };
    let before = Before {
        next: stored(NEXT)?,
        reserved: stored(RESERVED)?,
    };
    if count == 0 {
        return Ok(Some((block, before)));
    }
    let after =
        after(block.first, block.increment, count).ok_or_else(|| out_of_range(&key.name))?;
    if ordered(&sequence) {
        sequence.properties.remove(RESERVED);
    } else {
        let reserved = integer(&sequence.properties, RESERVED)?.unwrap_or(block.first);
        let reserved = reserve(reserved, after, block.increment);
        sequence
            .properties
            .insert(RESERVED.into(), reserved.to_string());
    }
    sequence.properties.insert(NEXT.into(), after.to_string());
    store.update_object(key, sequence)?;
    Ok(Some((block, before)))
}

/// Puts the sequence `key` back to `before`, if it still stands where the
/// `count` values of `block` left it. Otherwise others took values after them,
/// and these stay taken: none is handed out twice.
///
/// # Errors
/// When the store fails.
pub fn give_back(
    store: &dyn MetadataStore,
    key: &ObjectKey,
    block: Block,
    count: u64,
    before: Before,
) -> SfResult<()> {
    let _one_at_a_time = hold();
    let Some(mut sequence) = store.object(key)? else {
        return Ok(());
    };
    if after(block.first, block.increment, count) != Some(next(&sequence)?) {
        return Ok(());
    }
    for (name, value) in [(NEXT, before.next), (RESERVED, before.reserved)] {
        match value {
            Some(value) => sequence.properties.insert(name.into(), value.to_string()),
            None => sequence.properties.remove(name),
        };
    }
    store.update_object(key, sequence)
}

/// [`give_back`] for the identity column of [`next_identity_values`].
///
/// # Errors
/// When the store fails.
pub fn give_back_identity_values(
    store: &dyn MetadataStore,
    table: (&str, &str, &str),
    created_on: Timestamp,
    column: &str,
    block: Block,
    count: u64,
) -> SfResult<()> {
    let _one_at_a_time = hold();
    let Some(mut stored) = table_now(store, table, created_on)? else {
        return Ok(());
    };
    let identity = stored
        .columns
        .iter_mut()
        .find(|c| c.name == column)
        .and_then(|c| c.identity.as_mut());
    let Some(identity) = identity else {
        return Ok(());
    };
    if after(block.first, block.increment, count) != Some(identity.next) {
        return Ok(());
    }
    identity.next = block.first;
    let [database, schema, name] =
        [&stored.database, &stored.schema, &stored.name].map(Clone::clone);
    store.update_table((&database, &schema, &name), stored)
}

/// Hands out `count` values of the `AUTOINCREMENT` / `IDENTITY` column
/// `column` of the table that was `table` (database, schema, name) and was
/// created at `created_on`, and moves it past them. `None` when the column is
/// gone or is no such column any more. When the table is gone the values are
/// for rows that nothing will hold: any do.
///
/// # Errors
/// `090151` when the next value after the block doesn't fit a 64-bit
/// integer: the statement fails and the column's sequence stays where it was.
pub fn next_identity_values(
    store: &dyn MetadataStore,
    table: (&str, &str, &str),
    created_on: Timestamp,
    column: &str,
    count: u64,
) -> SfResult<Option<Block>> {
    let _one_at_a_time = hold();
    let Some(mut stored) = table_now(store, table, created_on)? else {
        // Dropped meanwhile. `UNDROP` can bring it back with the rows, so its
        // kept version hands out the values.
        let mut taken = None;
        store.amend_dropped(table, created_on, &mut |version| {
            taken = Some(take(&mut version.table, column, count));
        })?;
        return taken.unwrap_or(Ok(Some(Block {
            first: 0,
            increment: 0,
        })));
    };
    let block = take(&mut stored, column, count)?;
    if block.is_none() || count == 0 {
        return Ok(block);
    }
    let [database, schema, name] =
        [&stored.database, &stored.schema, &stored.name].map(Clone::clone);
    store.update_table((&database, &schema, &name), stored)?;
    Ok(block)
}

/// The next `count` values of the identity column `column`, which `table` moves
/// past. `None` for a column that is no identity column.
fn take(table: &mut Table, column: &str, count: u64) -> SfResult<Option<Block>> {
    let Some(identity) = table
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
    if count > 0 {
        identity.next = after(block.first, block.increment, count)
            .ok_or_else(|| out_of_range("AUTOINCREMENT"))?;
    }
    Ok(Some(block))
}

/// The table that was `table` (database, schema, name) and was created at
/// `created_on`, by the name that it has now. `None` when it is gone, also when
/// another one has its name.
///
/// # Errors
/// When the store fails.
pub fn table_now(
    store: &dyn MetadataStore,
    (database, schema, name): (&str, &str, &str),
    created_on: Timestamp,
) -> SfResult<Option<Table>> {
    let same = |now: &Table| now.created_on == created_on;
    let found = store.table(database, schema, name)?.filter(same);
    if found.is_some() {
        return Ok(found);
    }
    // It can have been renamed.
    Ok(store.tables(None, None)?.into_iter().find(same))
}

/// What Snowflake shows as the default of a column whose sequence is gone.
const LOST_DEFAULT: &str = "[sequence cannot be found or accessed]";

/// The text that a column keeps for `DEFAULT <sequence>.NEXTVAL`: the
/// sequence's full name, as Snowflake shows it (recorded 2026-12-25).
#[must_use]
pub fn default_text(name: [&str; 3]) -> String {
    let part = |name: &str| {
        let plain = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || "_$".contains(c);
        let starts = name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_');
        if starts && name.chars().all(plain) {
            name.to_string()
        } else {
            format!("\"{}\"", name.replace('"', "\"\""))
        }
    };
    format!("{}.NEXTVAL", name.map(part).join("."))
}

/// The sequence of a default that [`default_text`] wrote; `None` for any other
/// default.
#[must_use]
pub fn default_sequence(default: &str) -> Option<ObjectKey> {
    let mut rest = default.strip_suffix("NEXTVAL")?;
    let mut parts = Vec::new();
    while !rest.is_empty() {
        let part = if let Some(quoted) = rest.strip_prefix('"') {
            let mut name = String::new();
            let mut chars = quoted.char_indices().peekable();
            let end = loop {
                match (chars.next()?, chars.peek()) {
                    ((_, '"'), Some((_, '"'))) => {
                        chars.next();
                        name.push('"');
                    }
                    ((at, '"'), _) => break at + 1,
                    ((_, c), _) => name.push(c),
                }
            };
            rest = &quoted[end..];
            name
        } else {
            let end = rest.find('.')?;
            let name = rest[..end].to_string();
            rest = &rest[end..];
            name
        };
        parts.push(part);
        rest = rest.strip_prefix('.')?;
    }
    let [database, schema, name] = <[String; 3]>::try_from(parts).ok()?;
    // Only the exact form: `s.t.u.NEXTVAL` in lower case is a text as written.
    let key = ObjectKey {
        kind: KIND.to_string(),
        database: Some(database.clone()),
        schema: Some(schema.clone()),
        name: name.clone(),
        signature: String::new(),
    };
    (default_text([&database, &schema, &name]) == default).then_some(key)
}

/// The DEFAULT of `column` as `DESCRIBE TABLE` and `INFORMATION_SCHEMA` show
/// it, without the sequence of an identity column.
///
/// # Errors
/// Metadata store failures.
pub fn shown_default(store: &dyn MetadataStore, column: &ColumnDef) -> SfResult<Option<String>> {
    let Some(default) = &column.default else {
        return Ok(None);
    };
    if let Some(key) = default_sequence(default)
        && store.object(&key)?.is_none()
    {
        return Ok(Some(LOST_DEFAULT.to_string()));
    }
    Ok(Some(default.clone()))
}

/// [`default_text`] for the sequence `key`.
#[must_use]
pub fn default_of(key: &ObjectKey) -> String {
    let part = |p: &Option<String>| p.clone().unwrap_or_default();
    default_text([&part(&key.database), &part(&key.schema), &key.name])
}

/// The columns of `SHOW SEQUENCES` and of `DESCRIBE SEQUENCE` (recorded
/// 2026-12-25).
pub const SHOW_SEQUENCES: &[ShowColumn] = &[
    text("name"),
    text("database_name"),
    text("schema_name"),
    crate::show::number("next_value"),
    crate::show::number("interval"),
    ltz("created_on"),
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
        Value::text(&o.key.name),
        Value::opt_text(o.key.database.clone()),
        Value::opt_text(o.key.schema.clone()),
        integer_value(shown_next(o)?),
        integer_value(increment(o)?),
        Value::timestamp_ltz(o.created_on),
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
            retention_days: None,
        };
        store.create_database(db, CreateMode::Fail).unwrap();
        let schema = Schema {
            database: "DB".into(),
            name: "S".into(),
            created_on: at,
            owner: "R".into(),
            comment: None,
            transient: false,
            retention_days: None,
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
    fn a_block_goes_back_only_where_it_left_the_sequence() {
        let store = store_with("SEQ", &[]);
        let take = || hand_out(&store, &key("SEQ"), 10).unwrap().unwrap();
        let back = |(block, before)| give_back(&store, &key("SEQ"), block, 10, before).unwrap();
        let next = || next_values(&store, &key("SEQ"), 0).unwrap().unwrap().first;
        let first = take();
        let second = take();
        back(first);
        assert_eq!(next(), 21);
        back(second);
        back(first);
        assert_eq!(next(), 1);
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
        assert_eq!(failed.code, "090151");
        let shown = show(&store.objects(KIND, None, None).unwrap()).unwrap();
        assert_eq!(shown.rows[0][3], integer_value(i64::MAX));
    }

    #[test]
    fn an_identity_column_has_a_sequence_of_its_own() {
        use crate::{Identity, TableKind};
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
            constraints: Vec::new(),
            changed: None,
            settings: crate::TableSettings::default(),
        };
        store.create_table(table, CreateMode::Fail).unwrap();
        let (t, at) = (("DB", "S", "T"), Timestamp::from_micros(0));
        let block = |column, count| next_identity_values(&store, t, at, column, count).unwrap();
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
            next_identity_values(&store, t, Timestamp::from_micros(1), "ID", 1).unwrap(),
            Some(Block {
                first: 0,
                increment: 0
            }),
            "another table of the name"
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
            "001422"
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
                "name",
                "database_name",
                "schema_name",
                "next_value",
                "interval",
                "created_on",
                "owner",
                "comment",
                "owner_role_type",
                "ordered"
            ]
        );
        assert_eq!(
            shown.rows[0],
            [
                Value::text("SEQ"),
                Value::text("DB"),
                Value::text("S"),
                integer_value(9),
                integer_value(2),
                Value::timestamp_ltz(Timestamp::from_micros(0)),
                Value::text("R"),
                Value::text(""),
                Value::text("ROLE"),
                Value::text("Y"),
            ]
        );
    }

    /// The `next_value` and then the value that the next statement gets.
    fn next_after(store: &MemoryStore, taken: u64) -> (i64, i64) {
        let key = key("SEQ");
        next_values(store, &key, taken).unwrap();
        let shown = state(&store.object(&key).unwrap().unwrap()).unwrap().next;
        (shown, next_values(store, &key, 0).unwrap().unwrap().first)
    }

    #[test]
    fn values_without_order_are_set_aside_in_blocks() {
        // Each pair recorded on 2026-12-25.
        let store = store_with("SEQ", &[(START, "7"), (INCREMENT, "3")]);
        assert_eq!(next_after(&store, 1), (307, 10));
        assert_eq!(next_after(&store_with("SEQ", &[]), 250), (301, 251));
        let down = store_with("SEQ", &[(START, "0"), (INCREMENT, "-1")]);
        assert_eq!(next_after(&down, 1), (-100, -1));
        // A block that is used up exactly, and the end of the range.
        assert_eq!(next_after(&store_with("SEQ", &[]), 100), (101, 101));
        let last = store_with("SEQ", &[(START, "9223372036854775800")]);
        assert_eq!(next_after(&last, 1), (i64::MAX, 9_223_372_036_854_775_801));
        // With ORDER nothing is set aside.
        let ordered = store_with("SEQ", &[(ORDER, "TRUE")]);
        assert_eq!(next_after(&ordered, 1), (2, 2));
    }

    #[test]
    fn a_new_increment_gives_up_what_was_set_aside() {
        let set = |k: &str, v: &str| BTreeMap::from([(k.to_string(), v.to_string())]);
        let change = |store: &MemoryStore, changes| {
            let mut o = store.object(&key("SEQ")).unwrap().unwrap();
            alter(&mut o, changes)?;
            store.update_object(&key("SEQ"), o)
        };
        // Recorded on 2026-12-25: after 1, 2 and 3 come 101 and 97.
        let store = store_with("SEQ", &[]);
        next_after(&store, 3);
        change(&store, set("COMMENT", "c")).unwrap();
        change(&store, set(INCREMENT, "1")).unwrap();
        assert_eq!(next_after(&store, 0), (101, 4));
        change(&store, set(INCREMENT, "-4")).unwrap();
        assert_eq!(next_after(&store, 0).1, 101);
        assert_eq!(next_after(&store, 1).1, 97);
        assert_eq!(
            change(&store, set(ORDER, "TRUE")).unwrap_err().code,
            "002008"
        );
        // With ORDER the next value stays: 3, then 13, and without it 23.
        let store = store_with("SEQ", &[(ORDER, "TRUE")]);
        next_after(&store, 2);
        change(&store, set(INCREMENT, "10")).unwrap();
        assert_eq!(next_after(&store, 1), (13, 13));
        change(&store, set(ORDER, "TRUE")).unwrap();
        change(&store, set(ORDER, "FALSE")).unwrap();
        next_after(&store, 1);
        assert_eq!(next_after(&store, 1).0, 1013);
    }

    #[test]
    fn a_default_keeps_the_full_name() {
        for (name, text) in [
            (["DB", "S", "SEQ"], "DB.S.SEQ.NEXTVAL"),
            (["DB", "my s", "a\"b.c"], r#"DB."my s"."a""b.c".NEXTVAL"#),
        ] {
            assert_eq!(default_text(name), text);
            let key = default_sequence(text).unwrap();
            assert_eq!(key.schema.as_deref(), Some(name[1]));
            assert_eq!(key.name, name[2]);
        }
        for other in [
            "ids.nextval",
            "S.IDS.NEXTVAL",
            "1",
            "'A.B.C.NEXTVAL'",
            "\"A.NEXTVAL",
        ] {
            assert_eq!(default_sequence(other), None, "{other}");
        }
    }
}
