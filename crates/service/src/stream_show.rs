//! `SHOW STREAMS` and `DESCRIBE STREAM`, with Snowflake's columns (recorded
//! 2027-01-01, #1562).

use std::collections::BTreeSet;

use snowmock_catalog::show::{ShowColumn, ShowFilter, ShowResult};
use snowmock_catalog::{CatalogObject, ObjectKey, Table, retention, typed};
use snowmock_core::{SfResult, SfType, Timestamp, Value};
use snowmock_sql::{ObjName, ShowScope, stream_mode, stream_target};

use crate::catalog_exec::CatalogExec;
use crate::get_ddl::names;
use crate::get_ddl_objects::referred;
use crate::views::{self, Full, within};

/// What stands for a source that is gone.
const GONE: &str = "No privilege or table dropped";

/// `MAX_DATA_EXTENSION_TIME_IN_DAYS`, which can't be set here.
const EXTENSION_DAYS: u64 = 14;

/// v0.25.0 and earlier cloned a schema's streams at one moment and its tables
/// one microsecond apart from then on.
const CLONE_SPREAD_MICROS: i64 = 1_000;

/// Whether what was made at `made_on` can be the source of a stream made at
/// `stream`, and hasn't replaced it since.
fn was_there(made_on: Timestamp, stream: Timestamp) -> bool {
    made_on.as_micros() <= stream.as_micros().saturating_add(CLONE_SPREAD_MICROS)
}

const fn text(name: &'static str) -> ShowColumn {
    ShowColumn {
        name,
        ty: SfType::TEXT,
    }
}

const fn time(name: &'static str) -> ShowColumn {
    ShowColumn {
        name,
        ty: SfType::TimestampLtz { scale: 3 },
    }
}

const COLUMNS: &[ShowColumn] = &[
    time("created_on"),
    text("name"),
    text("database_name"),
    text("schema_name"),
    text("owner"),
    text("comment"),
    text("table_name"),
    text("source_type"),
    text("base_tables"),
    text("type"),
    text("stale"),
    text("mode"),
    time("stale_after"),
    text("invalid_reason"),
    text("owner_role_type"),
];

const TERSE: &[ShowColumn] = &[
    time("created_on"),
    text("name"),
    text("kind"),
    text("database_name"),
    text("schema_name"),
    text("tableOn"),
];

/// What a stream reads, as it is now.
struct Source {
    /// `source_type`.
    kind: &'static str,
    /// The table, view or stage, if it is still there.
    name: Option<Full>,
    /// `base_tables`; `None` when that isn't known.
    base: Option<String>,
    /// The stream can't be read any more.
    stale: bool,
    /// The longest `DATA_RETENTION_TIME_IN_DAYS` of the tables.
    retention: u64,
    /// When the offset was set.
    offset_on: Timestamp,
}

impl Source {
    /// `name` as `shown`, or what stands for it when it is gone or not known.
    fn shown(&self, shown: impl FnOnce(&Full) -> String) -> Option<String> {
        let gone = || self.base.as_ref().map(|_| GONE.to_string());
        self.name.as_ref().map(shown).or_else(gone)
    }
}

fn full_name(parts: &Full) -> String {
    names(&[&parts[0], &parts[1], &parts[2]])
}

/// The word of `source_type` for a kind of `CREATE STREAM ... ON`. Only
/// `Table`, `View` and `Stage` are recorded.
fn source_type(kind: &str) -> &'static str {
    match kind {
        "TABLE" => "Table",
        "VIEW" => "View",
        "STAGE" | "DIRECTORY TABLE" => "Stage",
        "EXTERNAL TABLE" => "External Table",
        "DYNAMIC TABLE" => "Dynamic Table",
        _ => "Event Table",
    }
}

/// The full name of the source of `stream`, which stands as `written` in its
/// statement. An older version didn't keep it for a stage, `AT` or `BEFORE`:
/// there it is known only when the statement has all of it.
fn source_name(stream: &CatalogObject, written: &ObjName) -> Option<Full> {
    if let Ok([name]) = referred(stream).as_deref() {
        return Some(name.map(str::to_string));
    }
    let kept = stream.properties.get(typed::SOURCE);
    let parts: Vec<String> = match kept {
        Some(kept) => kept.split('\u{1f}').map(str::to_string).collect(),
        None => written.0.clone(),
    };
    parts.try_into().ok()
}

impl CatalogExec<'_> {
    /// The streams that `SHOW STREAMS` lists.
    pub(crate) fn listed_streams(
        &self,
        scope: ShowScope,
        filter: &ShowFilter,
    ) -> SfResult<Vec<CatalogObject>> {
        let (database, schema) = self.show_location(scope, "SHOW")?;
        let mut streams = self
            .store
            .objects("STREAM", database.as_deref(), schema.as_deref())?;
        // Unlike for a table or a view, `FROM` takes the name it gives too
        // (recorded 2027-01-01).
        let mut filter = filter.clone();
        if let Some(from) = filter.after.take() {
            streams.retain(|o| o.key.name >= from);
        }
        Ok(filter.apply(streams, |o| &o.key.name))
    }

    pub(crate) fn stream_output(&self, streams: &[CatalogObject]) -> SfResult<ShowResult> {
        let rows = streams.iter().map(|stream| self.stream_row(stream));
        Ok(ShowResult {
            columns: COLUMNS,
            rows: rows.collect::<SfResult<_>>()?,
        })
    }

    pub(crate) fn terse_streams(&self, streams: &[CatalogObject]) -> SfResult<ShowResult> {
        let rows = streams.iter().map(|stream| {
            let source = self.stream_reads(stream)?;
            let table = source.and_then(|s| s.shown(|[_, _, name]| name.clone()));
            Ok(vec![
                Value::timestamp_ltz(stream.created_on),
                Value::text(stream.key.name.as_str()),
                Value::text("DELTA"),
                Value::opt_text(stream.key.database.clone()),
                Value::opt_text(stream.key.schema.clone()),
                Value::opt_text(table),
            ])
        });
        Ok(ShowResult {
            columns: TERSE,
            rows: rows.collect::<SfResult<_>>()?,
        })
    }

    fn stream_row(&self, stream: &CatalogObject) -> SfResult<Vec<Value>> {
        let source = self.stream_reads(stream)?;
        let source = source.as_ref();
        let stale = source.is_some_and(|s| s.stale);
        let stale_after = source.filter(|s| !s.stale).map(|s| {
            let days = s.retention.max(EXTENSION_DAYS);
            let micros = i64::try_from(days.saturating_mul(86_400_000_000)).unwrap_or(i64::MAX);
            Timestamp::from_micros(s.offset_on.as_micros().saturating_add(micros))
        });
        let definition = stream.definition.as_deref().unwrap_or_default();
        Ok(vec![
            Value::timestamp_ltz(stream.created_on),
            Value::text(stream.key.name.as_str()),
            Value::opt_text(stream.key.database.clone()),
            Value::opt_text(stream.key.schema.clone()),
            Value::text(stream.owner.as_str()),
            Value::text(stream.comment.as_deref().unwrap_or_default()),
            Value::opt_text(source.and_then(|s| s.shown(full_name))),
            Value::opt_text(source.map(|s| s.kind.to_string())),
            Value::opt_text(source.and_then(|s| s.base.clone())),
            Value::text("DELTA"),
            Value::text(if stale { "true" } else { "false" }),
            Value::text(stream_mode(definition)),
            stale_after.map_or(Value::Null, Value::timestamp_ltz),
            Value::text("N/A"),
            Value::text("ROLE"),
        ])
    }

    /// `None` when the definition doesn't say what the stream is on.
    fn stream_reads(&self, stream: &CatalogObject) -> SfResult<Option<Source>> {
        let definition = stream.definition.as_deref().unwrap_or_default();
        let Some((kind, written)) = stream_target(definition) else {
            return Ok(None);
        };
        let named = source_name(stream, &written);
        let mut source = Source {
            kind: source_type(kind),
            name: None,
            base: Some(GONE.to_string()),
            stale: false,
            retention: 0,
            offset_on: stream.created_on,
        };
        match kind {
            "TABLE" => {
                // An append-only stream follows its table by more than the name.
                let table = if let Some(offset) = self.store.stream_offset(&stream.key)? {
                    source.offset_on = offset.moved_on;
                    if let Some(table) = &offset.table {
                        source.retention = self.retention(table)?;
                    }
                    offset.table
                } else {
                    let Some(named) = named else {
                        source.base = None;
                        return Ok(Some(source));
                    };
                    self.source_table(&named, stream.created_on)?.map(|days| {
                        source.retention = days;
                        named
                    })
                };
                match table {
                    Some(table) => {
                        source.base = Some(full_name(&table));
                        source.name = Some(table);
                    }
                    None => source.stale = true,
                }
            }
            "VIEW" => {
                let Some(named) = named else {
                    source.base = None;
                    return Ok(Some(source));
                };
                if self.source_view(&named, stream.created_on)?.is_some() {
                    self.base_tables(&named, stream.created_on, &mut source)?;
                    source.name = Some(named);
                }
            }
            _ => {
                let Some(named) = named else {
                    source.base = None;
                    return Ok(Some(source));
                };
                let [database, schema, name] = &named;
                let stored = if kind == "DIRECTORY TABLE" {
                    "STAGE"
                } else {
                    kind
                };
                let object = self.store.object(&ObjectKey {
                    kind: stored.to_string(),
                    database: Some(database.clone()),
                    schema: Some(schema.clone()),
                    name: name.clone(),
                    signature: String::new(),
                })?;
                if object.is_some_and(|o| was_there(o.created_on, stream.created_on)) {
                    source.base = Some(full_name(&named));
                    source.name = Some(named);
                } else {
                    source.stale = true;
                }
            }
        }
        Ok(Some(source))
    }

    /// The permanent table of a name, also behind a temporary one.
    fn table_behind(&self, [d, s, t]: &Full) -> SfResult<Option<Table>> {
        match self.store.hidden_table(d, s, t)? {
            // `table` refuses a column type of a newer version, and one such
            // table would take the whole list with it.
            None => self.store.listed_table(d, s, t),
            hidden => Ok(hidden),
        }
    }

    fn retention(&self, name: &Full) -> SfResult<u64> {
        match self.table_behind(name)? {
            Some(table) => retention::of_table(self.store, &table),
            None => Ok(0),
        }
    }

    /// The retention of the table that a stream without an offset was made on:
    /// one of its name that isn't newer than the stream. `None` when there is
    /// none. Another kind of table is a generic object.
    fn source_table(&self, name: &Full, made: Timestamp) -> SfResult<Option<u64>> {
        if let Some(table) = self.table_behind(name)? {
            let days = retention::of_table(self.store, &table)?;
            return Ok((was_there(table.created_on, made)).then_some(days));
        }
        let [database, schema, table] = name;
        for kind in crate::catalog_exec::stream_source::AS_TABLE {
            let object = self.store.object(&ObjectKey {
                kind: kind.to_string(),
                database: Some(database.clone()),
                schema: Some(schema.clone()),
                name: table.clone(),
                signature: String::new(),
            })?;
            if object.is_some_and(|o| was_there(o.created_on, made)) {
                return Ok(Some(0));
            }
        }
        Ok(None)
    }

    fn source_view(&self, name: &Full, made: Timestamp) -> SfResult<Option<CatalogObject>> {
        Ok(views::object(self.store, name)?.filter(|v| was_there(v.created_on, made)))
    }

    /// `base_tables` of a stream on a view: the tables under it, by their names
    /// (recorded).
    fn base_tables(&self, view: &Full, made: Timestamp, source: &mut Source) -> SfResult<()> {
        let (mut found, mut missing) = (BTreeSet::new(), BTreeSet::new());
        let (mut seen, mut names) = (BTreeSet::new(), vec![view.clone()]);
        // A view whose query can't be read hides what is under it.
        let mut unread = false;
        while let Some(full) = names.pop() {
            // What is read of `INFORMATION_SCHEMA` is no table of the catalog.
            if !seen.insert(full.clone()) || self.is_information_schema(&full[0], &full[1])? {
                continue;
            }
            match self.source_table(&full, made)? {
                Some(days) => {
                    source.retention = source.retention.max(days);
                    found.insert(full);
                }
                // A view under the stream's own is found by its name, also
                // when it was replaced.
                None => match views::object(self.store, &full)? {
                    Some(view) => {
                        let definition = view.definition.as_deref().unwrap_or_default();
                        if let Ok(view) = snowmock_sql::view_definition(definition) {
                            let [database, schema, _] = &full;
                            let tables = view.query.tables();
                            names.extend(tables.iter().map(|t| within([database, schema], t)));
                        } else {
                            unread = true;
                        }
                    }
                    None if crate::streams::find(self.store, &full)?.is_some() => {}
                    None => {
                        missing.insert(full);
                    }
                },
            }
        }
        let mut base: Vec<String> = found.iter().map(full_name).collect();
        source.stale = !missing.is_empty();
        if !missing.is_empty() {
            let and = if base.is_empty() { "" } else { "and " };
            base.push(format!("{and}{} inaccessible table(s)", missing.len()));
        }
        source.base = (!unread).then(|| base.join(", "));
        Ok(())
    }
}
