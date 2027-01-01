//! What Snowflake holds views to, and where their names meet those of tables
//! (recorded 2026-12-26).

use std::collections::BTreeSet;

use snowmock_catalog::{
    CatalogObject, ColumnDef, CreateMode, ObjectKey, TableKind, already_exists, typed,
};
use snowmock_core::{SfError, SfResult};
use snowmock_sql::{Compiled, ObjName, SqlQuery, ViewDefinition};

use super::CatalogExec;
use crate::streams;
use crate::temporary::is_temporary;
use crate::views::{self, Full};

pub(super) fn exists_as(name: &str, kind: &str) -> SfError {
    SfError::new(
        "001998",
        "42710",
        format!("SQL compilation error:\nObject '{name}' already exists as {kind}"),
    )
}

/// The kinds that snowmock keeps as objects and that share their names with
/// tables and views, as a permanent table does: a temporary table or view
/// can have the name of one, and the other way round (recorded 2026-12-28).
pub(super) const LIKE_TABLES: [&str; 3] = ["DYNAMIC TABLE", "EVENT TABLE", "MATERIALIZED VIEW"];

/// The codes of a query with `CONNECT BY` that `CREATE VIEW` fails with
/// (recorded 2026-12-28, `001108` 2026-12-31), beside its syntax errors.
const NO_HIERARCHY: [&str; 5] = ["000979", "001108", "001109", "001123", "002139"];

/// Whether `error` is one that a query with `CONNECT BY` fails `CREATE VIEW` with.
fn no_hierarchy(error: &SfError) -> bool {
    NO_HIERARCHY.contains(&error.code.as_str())
        || (error.code == "001003" && error.message.contains("CONNECT BY"))
        // `CONNECT_BY_ROOT * EXCLUDE` (recorded 2027-01-01).
        || (error.code == "000904" && error.message.ends_with("'CONNECT_BY_ROOT'"))
}

impl CatalogExec<'_> {
    /// The one of [`LIKE_TABLES`] that has the name `name`, as `001998` names
    /// it, `but` aside.
    fn like_table_named(
        &self,
        [database, schema, name]: [&str; 3],
        but: &str,
    ) -> SfResult<Option<String>> {
        for kind in LIKE_TABLES.into_iter().filter(|kind| *kind != but) {
            let key = ObjectKey {
                kind: kind.to_string(),
                database: Some(database.to_string()),
                schema: Some(schema.to_string()),
                name: name.to_string(),
                signature: String::new(),
            };
            if self.store.object(&key)?.is_some() {
                return Ok(Some(kind.replace(' ', "_")));
            }
        }
        Ok(None)
    }

    /// The dynamic or event table that `DROP TABLE` of `name` drops when no
    /// table has the name (recorded 2026-12-28). None beside a permanent view,
    /// which an older data directory can have.
    pub(super) fn dropped_as_table(
        &self,
        [database, schema, name]: [&str; 3],
    ) -> SfResult<Option<ObjectKey>> {
        let view = views::key(&[database, schema, name].map(str::to_string));
        if self.store.permanent_object(&view)?.is_some() {
            return Ok(None);
        }
        for kind in ["DYNAMIC TABLE", "EVENT TABLE"] {
            let key = ObjectKey {
                kind: kind.to_string(),
                database: Some(database.to_string()),
                schema: Some(schema.to_string()),
                name: name.to_string(),
                signature: String::new(),
            };
            if self.store.object(&key)?.is_some() {
                return Ok(Some(key));
            }
        }
        Ok(None)
    }

    /// What keeps one of [`LIKE_TABLES`], or a permanent view, from getting
    /// the name of `key`: a permanent table or view, or one of the others.
    pub(super) fn name_holder(&self, key: &ObjectKey) -> SfResult<Option<String>> {
        let (Some(database), Some(schema)) = (&key.database, &key.schema) else {
            return Ok(None);
        };
        let name = [database.as_str(), schema.as_str(), key.name.as_str()];
        if key.kind != "VIEW" {
            if self.has_table_of(TableKind::Permanent, (name[0], name[1], name[2]))? {
                return Ok(Some("TABLE".into()));
            }
            let view = views::key(&name.map(str::to_string));
            if self.store.permanent_object(&view)?.is_some() {
                return Ok(Some("VIEW".into()));
            }
        }
        self.like_table_named(name, &key.kind)
    }

    /// The columns of `source` when `LIKE` names a view: their types,
    /// nullability and comments come along (recorded 2026-12-26).
    pub(super) fn view_as_source(&self, source: &ObjName) -> SfResult<Option<Vec<ColumnDef>>> {
        if self.own_view(source, "CREATE TABLE")?.is_some() {
            return Ok(None);
        }
        let (d, s, t) = self.resolve_table(source, "CREATE TABLE")?;
        if self.store.table(&d, &s, &t)?.is_some() {
            return Ok(None);
        }
        let full = [d, s, t];
        let Some(view) = views::object(self.store, &full)? else {
            return Ok(None);
        };
        Ok(Some(match typed::view_columns(&view)? {
            Some(columns) => columns,
            None => self.view_columns(&view, &full)?,
        }))
    }

    /// A table and a view share their names, and so do [`LIKE_TABLES`]; only a temporary one hides the
    /// other (recorded 2026-12-26). So a temporary table can't be made beside a
    /// temporary view, nor a permanent table beside a permanent view.
    pub(crate) fn check_no_view(&self, kind: TableKind, name: [&str; 3]) -> SfResult<()> {
        let key = views::key(&name.map(str::to_string));
        let found = if kind == TableKind::Temporary {
            self.store
                .object(&key)?
                .filter(|view| is_temporary("VIEW", &view.properties))
        } else {
            self.store.permanent_object(&key)?
        };
        if found.is_some() {
            return Err(exists_as(name[2], "VIEW"));
        }
        if kind != TableKind::Temporary
            && let Some(other) = self.like_table_named(name, "")?
        {
            return Err(exists_as(name[2], &other));
        }
        Ok(())
    }

    /// Whether `object`, renamed, would take the name of a table, a view or
    /// one of [`LIKE_TABLES`]. A temporary view can't take that of a permanent
    /// table either, but can that of the others.
    pub(super) fn table_has_name_of(&self, object: &CatalogObject) -> SfResult<bool> {
        let key = &object.key;
        if LIKE_TABLES.contains(&key.kind.as_str()) {
            return Ok(self.name_holder(key)?.is_some());
        }
        let (true, Some(database), Some(schema)) = (key.kind == "VIEW", &key.database, &key.schema)
        else {
            return Ok(false);
        };
        let name = (database.as_str(), schema.as_str(), key.name.as_str());
        if is_temporary("VIEW", &object.properties) {
            return Ok(self.has_table_of(TableKind::Permanent, name)?
                || self.has_table_of(TableKind::Temporary, name)?);
        }
        Ok(self.has_table_of(TableKind::Permanent, name)? || self.name_holder(key)?.is_some())
    }

    /// As [`Self::check_no_view`] for a rename, which fails in other words.
    pub(super) fn check_rename_onto_view(&self, kind: TableKind, name: [&str; 3]) -> SfResult<()> {
        self.check_no_view(kind, name)
            .map_err(|_| already_exists(&name.join(".")))
    }

    /// Fails as Snowflake's `CREATE VIEW` does for a query that can't be
    /// compiled (recorded 2026-12-26). What only snowmock can't plan passes,
    /// and fails when the view is read.
    ///
    /// The caller must not hold [`sequence::hold`], as for
    /// [`Self::keep_view_columns`].
    pub(super) fn check_view(&self, create: &Compiled) -> SfResult<()> {
        let Compiled::CreateObject {
            ty,
            name,
            signature,
            mode,
            properties,
            definition: Some(definition),
            ..
        } = create
        else {
            return Ok(());
        };
        snowmock_sql::check_view_start(definition)?;
        let key = self.object_key(ty, name, signature.clone(), "CREATE")?;
        let (Some(database), Some(schema)) = (&key.database, &key.schema) else {
            return Ok(());
        };
        let full = [database.clone(), schema.clone(), key.name.clone()];
        let temporary = is_temporary("VIEW", properties);
        let exists = if temporary {
            let found = self.store.object(&key)?;
            found.is_some_and(|view| is_temporary("VIEW", &view.properties))
        } else {
            self.store.permanent_object(&key)?.is_some()
        };
        // What `create_object` refuses, or doesn't replace.
        if self.is_information_schema(database, schema)?
            || self.store.schema(database, schema)?.is_none()
            || self.has_table_of(beside(temporary), (database, schema, &key.name))?
            || (!temporary && self.name_holder(&key)?.is_some())
            || (exists && *mode != CreateMode::Replace)
        {
            return Ok(());
        }
        let parsed = match crate::views::parse(&key.name, properties, definition) {
            Ok(parsed) => parsed,
            // Two sources of one name, which no later read gets past.
            Err(e) if e.code == "002027" => return Err(e),
            // Snowflake fails the CREATE, as for a query (#761).
            Err(error) if ["000992", "001087", "001100"].contains(&error.code.as_str()) => {
                return Err(error);
            }
            // What a query with `CONNECT BY` can't have (recorded 2026-12-28).
            Err(error) if no_hierarchy(&error) => return Err(error),
            // A type that there isn't (#1303).
            Err(error) if ["001811", "001812", "000922"].contains(&error.code.as_str()) => {
                return Err(error);
            }
            // A row count over the bound (recorded 2026-12-30, #1310).
            Err(error) if ["002010", "002011"].contains(&error.code.as_str()) => {
                return Err(error);
            }
            Err(_) => return Ok(()),
        };
        if parsed.has_binds {
            return Err(SfError::new(
                "002210",
                "0A000",
                "SQL compilation error:\nBind variables not allowed in view and UDF definitions.",
            ));
        }
        let read = read_by(&parsed.query, &full);
        // A temporary table of the view's name is what such a query reads.
        if exists
            && read.contains(&full)
            && self.store.table(database, schema, &key.name)?.is_none()
        {
            return Err(SfError::new(
                "002094",
                "42601",
                format!(
                    "SQL compilation error:\nView definition refers to view being defined: {}",
                    key.name
                ),
            ));
        }
        for name in &read {
            if self.cannot_read(name)? {
                return Ok(());
            }
        }
        let candidate = CatalogObject {
            key: key.clone(),
            subtype: None,
            created_on: self.now,
            owner: self.context.role.clone(),
            comment: None,
            properties: properties.clone(),
            definition: Some(definition.clone()),
        };
        let sequences = !parsed.query.sequence_candidates().is_empty();
        match self.plan_view(&candidate, full) {
            // A view over one whose columns have changed can't be made.
            Ok((columns, starred)) => {
                self.check_starred(starred)?;
                check_names(&parsed, &columns)
            }
            Err(e) if fails_every_read(&e, sequences) => Err(e),
            Err(_) => Ok(()),
        }
    }

    /// Whether `name` is something a view can read that snowmock can't.
    fn cannot_read(&self, [database, schema, name]: &Full) -> SfResult<bool> {
        if self.is_information_schema(database, schema)?
            // What an account shares, and `DIRECTORY(@stage)`.
            || database.starts_with("SNOWFLAKE")
            || name == "DIRECTORY"
        {
            return Ok(true);
        }
        for kind in [
            "DYNAMIC TABLE",
            "EVENT TABLE",
            "EXTERNAL TABLE",
            "HYBRID TABLE",
            "ICEBERG TABLE",
            "MATERIALIZED VIEW",
        ] {
            let key = ObjectKey {
                kind: kind.to_string(),
                database: Some(database.clone()),
                schema: Some(schema.clone()),
                name: name.clone(),
                signature: String::new(),
            };
            if self.store.object(&key)?.is_some() {
                return Ok(true);
            }
        }
        // Whether a stream can be read is told by planning the query, but for one
        // whose table is gone: that is Snowflake's error too.
        let name = [database.clone(), schema.clone(), name.clone()];
        let stream = streams::find(self.store, &name)?;
        Ok(stream.is_some_and(|stream| {
            let failed = streams::given(self.store, &stream, None, None).err();
            failed.is_some_and(|e| e.code != "091901")
        }))
    }
}

/// What `001044` says for arguments of `OBJECT_AGG` with a text key. Of other
/// keys, Snowflake takes some that snowmock doesn't, such as a date.
pub(crate) const OF_OBJECT_AGG: &str = "for function 'OBJECT_AGG': (VARCHAR";

/// Whether a view whose query fails with `e` is refused, as on Snowflake.
/// `sequences`: whether the query may read one.
fn fails_every_read(e: &SfError, sequences: bool) -> bool {
    match e.code.as_str() {
        // A view can read a sequence of the schema that reads it, which isn't
        // found here.
        "000904" => !sequences,
        // `002025` is that of two columns of one name beside `CONNECT BY`, in a
        // `USING`, a `REPLACE` or an `UNPIVOT`: no read of the view gets past it,
        // nor past `002028`, a name that two columns have (recorded 2026-12-30).
        // `095212` is a `SAMPLE` of a stream (recorded 2026-12-31).
        // `000979`, `000980` and `001104` are a `GROUP BY` that the query can't
        // have (recorded 2027-01-01, #1652).
        "002003" | "002211" | "002025" | "002028" | "095212" | "000979" | "000980" | "001104" => {
            true
        }
        // A stream whose table is gone, also through a view. One that is only
        // asked about with `SYSTEM$STREAM_HAS_DATA` doesn't count (recorded
        // 2026-12-31).
        "091901" => !e.message.contains(streams::ONLY_ASKED),
        "002037" => e.message.contains(streams::GONE),
        // A text as the value of `OBJECT_AGG` (recorded 2027-01-01, #1300).
        "001044" => e.message.contains(OF_OBJECT_AGG),
        _ => false,
    }
}

/// The kind of table that a view of this sort can't share its name with.
pub(super) fn beside(temporary: bool) -> TableKind {
    if temporary {
        TableKind::Temporary
    } else {
        TableKind::Permanent
    }
}

/// The full names that `query` reads, as written in a view of the name `view`.
fn read_by(query: &SqlQuery, [database, schema, _]: &Full) -> Vec<Full> {
    query
        .tables()
        .into_iter()
        .map(|written| match written.0.as_slice() {
            [d, s, t] => [d.clone(), s.clone(), t.clone()],
            [s, t] => [database.clone(), s.clone(), t.clone()],
            other => [
                database.clone(),
                schema.clone(),
                other.last().cloned().unwrap_or_default(),
            ],
        })
        .collect()
}

/// What the names of a view's columns have to be, `columns` being those of its
/// query.
fn check_names(view: &ViewDefinition, columns: &[String]) -> SfResult<()> {
    let listed = &view.columns;
    if !listed.is_empty() && listed.len() != columns.len() {
        return Err(SfError::new(
            "002026",
            "42601",
            "SQL compilation error:\nInvalid column definition list",
        ));
    }
    if listed.is_empty() && view.has_unnamed {
        return Err(SfError::new(
            "002022",
            "42601",
            "SQL compilation error:\nMissing column specification",
        ));
    }
    let names = if listed.is_empty() { columns } else { listed };
    let mut seen = BTreeSet::new();
    match names.iter().find(|name| !seen.insert(name.as_str())) {
        Some(name) => Err(snowmock_sql::duplicate_column(name)),
        None => Ok(()),
    }
}
