//! The source of a new stream has to exist, and be one that can have a stream
//! (recorded on Snowflake 2026-12-31, #1560 and #1570).

use snowmock_catalog::{CatalogObject, CreateMode, Created, ObjectKey, TableKind, does_not_exist};
use snowmock_core::{SfError, SfResult};

use super::{CatalogExec, found_type};
use crate::stage_exec::may_have_directory;
use crate::txn::Writes;

/// What is stored beside the tables and could be named as one. Whether Snowflake
/// takes each as `ON TABLE` isn't recorded, so none is refused.
pub(crate) const AS_TABLE: [&str; 6] = [
    "DYNAMIC TABLE",
    "EVENT TABLE",
    "EXTERNAL TABLE",
    "HYBRID TABLE",
    "ICEBERG TABLE",
    "INTERACTIVE TABLE",
];

impl CatalogExec<'_> {
    /// Stores a stream with its offset, or neither.
    pub(super) fn create_stream(
        &self,
        object: CatalogObject,
        mode: CreateMode,
    ) -> SfResult<Created> {
        // Before the store is taken: a writer takes them in this order.
        let _writes = Writes::hold()?;
        let key = object.key.clone();
        let (mut object, mut created) = (Some(object), Created::AlreadyExisted);
        self.store.atomically(&mut || {
            if let Some(object) = object.take() {
                created = self.store.create_object(object, mode)?;
            }
            if created == Created::AlreadyExisted {
                return Ok(());
            }
            self.start_stream(&key)
        })?;
        Ok(created)
    }

    /// Gives a stream that was just made its offset (ADR 0020), if it is an
    /// append-only one on a table. The others can't be read, and neither can
    /// one on a temporary table, one with `AT` or `BEFORE`, or one that shows
    /// the initial rows.
    fn start_stream(&self, stream: &ObjectKey) -> SfResult<()> {
        let Some(object) = self.store.object(stream)? else {
            return Ok(());
        };
        let source = object
            .definition
            .as_deref()
            .map(snowmock_sql::stream_source);
        let Some(Ok(source)) = source else {
            return Ok(());
        };
        if source.kind != "table" || !source.append_only || source.initial_rows {
            return Ok(());
        }
        let (database, schema, name) = self.resolve_table(&source.name, "CREATE STREAM")?;
        match self.store.table(&database, &schema, &name)? {
            Some(table) if table.kind != TableKind::Temporary => {
                self.store
                    .start_stream(stream, (&database, &schema, &name), self.now)
            }
            _ => Ok(()),
        }
    }

    /// Fails for a `CREATE STREAM` whose source isn't there or is of another type.
    /// Only a stream that is created is looked at: one that is stored stays when its
    /// source goes.
    pub(super) fn check_stream_source(
        &self,
        stream: &ObjectKey,
        mode: CreateMode,
        definition: Option<&str>,
    ) -> SfResult<()> {
        let Some((kind, source)) = definition.and_then(snowmock_sql::stream_target) else {
            return Ok(());
        };
        // The stream's own place comes first, then its name, which only a plain
        // `CREATE` fails for before the source is read.
        if let (Some(database), Some(schema)) = (&stream.database, &stream.schema) {
            self.require_database(database)?;
            self.require_stored_schema(database, schema)?;
        }
        if mode == CreateMode::Fail && self.store.object(stream)?.is_some() {
            return Ok(());
        }
        let (database, schema, name) = self.resolve_table(&source, "CREATE STREAM")?;
        self.require_database(&database)?;
        self.require_schema(&database, &schema)?;
        let stored = |kind: &str| {
            let key = ObjectKey {
                kind: kind.to_string(),
                database: Some(database.clone()),
                schema: Some(schema.clone()),
                name: name.clone(),
                signature: String::new(),
            };
            self.store.object(&key)
        };
        let is = |kind: &str| Ok::<_, SfError>(stored(kind)?.is_some());
        let table = || Ok::<_, SfError>(self.store.table(&database, &schema, &name)?.is_some());
        let found = match kind {
            "TABLE" => {
                let mut found = table()?;
                for other in AS_TABLE {
                    found = found || is(other)?;
                }
                found
            }
            "VIEW" => is("VIEW")?,
            "STAGE" => match stored("STAGE")? {
                Some(stage) if !may_have_directory(&stage) => {
                    return Err(SfError::new(
                        "393901",
                        "55000",
                        format!("DIRECTORY not enabled for the stage {name}"),
                    ));
                }
                stage => stage.is_some(),
            },
            "DIRECTORY TABLE" => stored("STAGE")?.is_some_and(|stage| may_have_directory(&stage)),
            other => is(other)?,
        };
        if found {
            return Ok(());
        }
        if matches!(kind, "TABLE" | "VIEW") {
            if is("STREAM")? {
                return Err(snowmock_sql::unsupported_stream_target("STREAM"));
            }
            if is("MATERIALIZED VIEW")? {
                return Err(found_type("MATERIALIZED_VIEW", kind));
            }
            if kind == "TABLE" && is("VIEW")? {
                return Err(found_type("VIEW", kind));
            }
            if kind == "VIEW" && table()? {
                return Err(found_type("TABLE", kind));
            }
        }
        let mut shown = kind.to_ascii_lowercase();
        shown[..1].make_ascii_uppercase();
        let error = does_not_exist(&shown, &format!("{database}.{schema}.{name}"));
        Err(if kind == "TABLE" {
            SfError::new(error.code, "42S02", error.message)
        } else {
            error
        })
    }
}
