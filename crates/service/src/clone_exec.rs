//! `CREATE SCHEMA … CLONE` and `CREATE DATABASE … CLONE`
//! (`docs/internals/catalog.md`). Everything is read before anything is
//! created, so that a schema can be cloned over itself, and so that what
//! can't be cloned leaves the target as it was.

use std::collections::{BTreeMap, BTreeSet};

use snowmock_catalog::constraint::{self, Constraint, ConstraintKind};
use snowmock_catalog::grant::{self, Grant, Securable};
use snowmock_catalog::object_types::{OBJECT_TYPES, Scope};
use snowmock_catalog::{
    CatalogObject, CreateMode, Created, Database, ObjectKey, PartitionMeta, Schema, Table,
    TableKind, already_exists, does_not_exist, sequence, typed,
};
use snowmock_core::{SfError, SfResult, Timestamp};
use snowmock_sql::{Compiled, ContainerClone, ObjectClone};

use crate::catalog_exec::{CatalogExec, Output};
use crate::get_ddl_objects::referred;
use crate::info_schema::no_privileges;
use crate::temporary::is_temporary;

const INFORMATION_SCHEMA: &str = "INFORMATION_SCHEMA";
const PUBLIC: &str = "PUBLIC";

/// The schema-level objects that a clone has. A clone of a schema with
/// anything else is refused, since what Snowflake does with it isn't modelled.
const CLONED: [&str; 9] = [
    "FILE FORMAT",
    "FUNCTION",
    "PROCEDURE",
    "SEQUENCE",
    "STAGE",
    "STREAM",
    "TAG",
    "TASK",
    "VIEW",
];

/// One schema of the source, as it was.
struct Contents {
    schema: Schema,
    tables: Vec<(Table, Vec<PartitionMeta>)>,
    objects: Vec<CatalogObject>,
}

/// Where the source's names go in the clone.
struct Moved<'n> {
    from: (&'n str, Option<&'n str>),
    to: (&'n str, Option<&'n str>),
}

impl Moved<'_> {
    /// The new database and schema of an object, if it is one of those cloned.
    fn to(&self, database: &str, schema: &str) -> Option<(String, String)> {
        let inside = database == self.from.0 && self.from.1.is_none_or(|s| s == schema);
        inside.then(|| {
            (
                self.to.0.to_string(),
                self.to.1.unwrap_or(schema).to_string(),
            )
        })
    }
}

/// A stream's source and a task's predecessors inside what is cloned are the
/// clone's (recorded).
fn move_references(object: &mut CatalogObject, moved: &Moved<'_>) {
    let Some(refers) = object.properties.get_mut(typed::REFERS) else {
        return;
    };
    let names = refers.split('\u{1e}').map(|name| {
        let mut parts = name.splitn(3, '\u{1f}');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(d), Some(s), Some(n)) => match moved.to(d, s) {
                Some((d, s)) => [d.as_str(), s.as_str(), n].join("\u{1f}"),
                None => name.to_string(),
            },
            _ => name.to_string(),
        }
    });
    *refers = names.collect::<Vec<_>>().join("\u{1e}");
}

/// So is the root of a finalizer that was named with its schema or database:
/// `FINALIZE` is kept as written, without quotes, and is read again beside the
/// finalizer. `tasks` are the tasks of its schema. A root outside them stays as
/// written, and so does a name that is the whole name of one of them, which can
/// have a dot in it. Where `s.name` in the clone would be such a whole name, the
/// root is written with its database. `database` and `schema` are those of the
/// source.
fn move_root(
    object: &mut CatalogObject,
    (database, schema): (&str, &str),
    tasks: &BTreeSet<String>,
    moved: &Moved<'_>,
) {
    let Some(named) = object.properties.get_mut("FINALIZE") else {
        return;
    };
    let Some((to_database, to_schema)) = moved.to(database, schema) else {
        return;
    };
    if tasks.contains(named.as_str()) {
        return;
    }
    let found = tasks.iter().find_map(|task| {
        if *named == format!("{database}.{schema}.{task}") {
            Some(format!("{to_database}.{to_schema}.{task}"))
        } else if *named == format!("{schema}.{task}") {
            let short = format!("{to_schema}.{task}");
            Some(if tasks.contains(&short) {
                format!("{to_database}.{short}")
            } else {
                short
            })
        } else {
            None
        }
    });
    if let Some(found) = found {
        *named = found;
    }
}

fn refused(what: &str) -> SfError {
    SfError::not_supported(format!("CREATE ... CLONE of {what}"))
}

/// `002120`, as for a table.
fn transient_source() -> SfError {
    SfError::new(
        "002120",
        "0A000",
        "SQL compilation error: Transient object cannot be cloned to a permanent object.",
    )
}

/// The retention time that a clone takes over: a transient one keeps one day
/// at most, as a table does.
fn kept_days(days: Option<u64>, transient: bool) -> Option<u64> {
    days.map(|days| if transient { days.min(1) } else { days })
}

impl CatalogExec<'_> {
    /// `CREATE FILE FORMAT | SEQUENCE | STAGE … CLONE`.
    pub(crate) fn clone_object(&self, clone: ObjectClone) -> SfResult<Output> {
        let ty = clone.ty;
        // A sequence gives no value while it is read.
        let _alone = sequence::hold();
        let key = self.object_key(ty, &clone.name, String::new(), "CREATE")?;
        if clone.mode == CreateMode::Fail && self.store.object(&key)?.is_some() {
            return Err(already_exists(&key.qualified()));
        }
        let from = self.object_key(ty, &clone.source, String::new(), "CREATE")?;
        let source = self
            .store
            .object(&from)?
            .ok_or_else(|| does_not_exist(&ty.display_name(), &from.qualified()))?;
        if ty.name == "STAGE" {
            // An external stage can be cloned on Snowflake; how isn't recorded.
            return Err(if source.properties.contains_key("URL") {
                refused("an external stage")
            } else {
                SfError::new(
                    "000002",
                    "0A000",
                    "Unsupported feature 'Cloning internal and temporary stages'.",
                )
            });
        }
        let mut properties = source.properties;
        properties.remove("MODIFIERS");
        if !clone.modifiers.is_empty() {
            properties.insert("MODIFIERS".into(), clone.modifiers.join(" "));
        }
        let mut options = clone.properties;
        let comment = options.remove("COMMENT").or(source.comment);
        properties.extend(options);
        self.create_object(Compiled::CreateObject {
            ty,
            name: clone.name,
            signature: String::new(),
            mode: clone.mode,
            comment,
            properties,
            definition: source.definition,
        })
    }

    pub(crate) fn clone_schema(&mut self, clone: ContainerClone) -> SfResult<Output> {
        let (database, name) = self.resolve_schema(&clone.name, "CREATE SCHEMA")?;
        let (from_database, from) = self.resolve_schema(&clone.source, "CREATE SCHEMA")?;
        // As for every CREATE; and no table is written while it is read.
        let _alone = sequence::hold();
        let _writes = crate::txn::Writes::hold()?;
        let target = self
            .store
            .database(&database)?
            .ok_or_else(|| does_not_exist("Database", &database))?;
        if self.is_information_schema(&database, &name)? {
            return crate::info_schema::create_refused(&database, clone.mode);
        }
        let exists = self.store.schema(&database, &name)?.is_some();
        let taken = || already_exists(&format!("{database}.{name}"));
        if exists && clone.mode == CreateMode::Fail {
            return Err(taken());
        }
        if self.is_information_schema(&from_database, &from)? {
            return Err(no_privileges("schema", INFORMATION_SCHEMA));
        }
        let source = self
            .store
            .schema(&from_database, &from)?
            .ok_or_else(|| does_not_exist("Schema", &format!("{from_database}.{from}")))?;
        if exists && clone.mode == CreateMode::IfNotExists {
            return Ok(Self::created(Created::AlreadyExisted, "Schema", &name));
        }
        let transient = clone.transient || target.transient;
        if source.transient && !transient {
            return Err(transient_source());
        }
        let contents = vec![self.contents(source)?];
        let grants = self.store.permanent_grants()?;
        let moved = Moved {
            from: (&from_database, Some(&from)),
            to: (&database, Some(&name)),
        };
        let schema = Schema {
            database: database.clone(),
            name: name.clone(),
            created_on: self.now,
            owner: self.context.role.clone(),
            comment: clone.comment.or_else(|| contents[0].schema.comment.clone()),
            transient,
            retention_days: kept_days(contents[0].schema.retention_days, transient),
        };
        let created = self.make(|| {
            let created = self.store.create_schema(schema, clone.mode)?;
            self.fill(contents, &moved, transient, &grants)?;
            Ok(created)
        })?;
        self.context.database = Some(database);
        self.context.schema = Some(name.clone());
        Ok(Self::created(created, "Schema", &name))
    }

    pub(crate) fn clone_database(&mut self, clone: ContainerClone) -> SfResult<Output> {
        let (name, from) = (clone.name.last(), clone.source.last());
        let _alone = sequence::hold();
        let _writes = crate::txn::Writes::hold()?;
        let exists = self.store.database(name)?.is_some();
        if exists && clone.mode == CreateMode::Fail {
            return Err(already_exists(name));
        }
        let source = self
            .store
            .database(from)?
            .ok_or_else(|| does_not_exist("Database", from))?;
        if exists && clone.mode == CreateMode::IfNotExists {
            return Ok(Self::created(Created::AlreadyExisted, "Database", name));
        }
        if source.transient && !clone.transient {
            return Err(transient_source());
        }
        for ty in OBJECT_TYPES.iter().filter(|t| t.scope == Scope::Database) {
            let found = self.store.objects(ty.storage_name(), Some(from), None)?;
            if found.iter().any(|o| o.key.schema.is_none()) {
                return Err(refused(&format!("a database with a {}", ty.name)));
            }
        }
        let mut contents = Vec::new();
        for schema in self.store.schemas(Some(from))? {
            contents.push(self.contents(schema)?);
        }
        let grants = self.store.permanent_grants()?;
        let moved = Moved {
            from: (from, None),
            to: (name, None),
        };
        let database = Database {
            name: name.to_string(),
            created_on: self.now,
            owner: self.context.role.clone(),
            comment: clone.comment.or(source.comment),
            transient: clone.transient,
            retention_days: kept_days(source.retention_days, clone.transient),
        };
        let public = contents.iter().any(|c| c.schema.name == PUBLIC);
        let created = self.make(|| {
            let created = self.store.create_database(database, clone.mode)?;
            for schema in contents.iter().map(|c| &c.schema) {
                let new = Schema {
                    database: name.to_string(),
                    created_on: self.now,
                    owner: self.context.role.clone(),
                    transient: clone.transient || schema.transient,
                    retention_days: kept_days(
                        schema.retention_days,
                        clone.transient || schema.transient,
                    ),
                    ..schema.clone()
                };
                self.store.create_schema(new, CreateMode::Fail)?;
                // A schema is inside what is cloned, so it keeps its grants.
                self.regrant(
                    &grants,
                    &schema.owner,
                    &grant::schema_key(from, &schema.name),
                    &grant::schema_key(name, &schema.name),
                )?;
            }
            self.fill(contents, &moved, clone.transient, &grants)?;
            Ok(created)
        })?;
        self.context.database = Some(name.to_string());
        self.context.schema = public.then(|| PUBLIC.to_string());
        Ok(Self::created(created, "Database", name))
    }

    /// Makes a clone with all that it has, or nothing when a part fails or
    /// the server ends in the middle.
    fn make(&self, work: impl FnOnce() -> SfResult<Created>) -> SfResult<Created> {
        let (mut work, mut created) = (Some(work), None);
        self.store.atomically(&mut || {
            if let Some(work) = work.take() {
                created = Some(work()?);
            }
            Ok(())
        })?;
        created.ok_or_else(|| SfError::internal("a clone was not made"))
    }

    /// What a clone of `schema` will have.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for what can't be cloned.
    fn contents(&self, schema: Schema) -> SfResult<Contents> {
        let (database, name) = (schema.database.clone(), schema.name.clone());
        // Temporary tables stay behind; the permanent tables that they hide
        // are cloned (recorded).
        let mut tables = Vec::new();
        for mut table in self.store.tables(Some(&database), Some(&name))? {
            if table.kind == TableKind::Temporary {
                continue;
            }
            table.check_types()?;
            constraint::drop_dead(self.store, &mut table)?;
            let parts = self.store.partitions((&database, &name, &table.name))?;
            tables.push((table, parts));
        }
        for (mut table, parts) in self.store.hidden_tables(&database)? {
            if table.schema == name {
                table.check_types()?;
                constraint::drop_dead(self.store, &mut table)?;
                tables.push((table, parts));
            }
        }
        let mut objects: BTreeMap<ObjectKey, CatalogObject> = BTreeMap::new();
        for ty in OBJECT_TYPES.iter().filter(|t| t.scope == Scope::Schema) {
            let found = self
                .store
                .objects(ty.storage_name(), Some(&database), Some(&name))?;
            for mut object in found {
                // A temporary view, stage or file format stays behind; what
                // it hides is cloned (recorded).
                if is_temporary(ty.storage_name(), &object.properties) {
                    match self.store.permanent_object(&object.key)? {
                        Some(permanent) => object = permanent,
                        None => continue,
                    }
                }
                if !CLONED.contains(&ty.storage_name()) {
                    return Err(refused(&format!("a schema with a {}", ty.name)));
                }
                if is_temporary(ty.storage_name(), &object.properties) {
                    return Err(refused("a schema with a temporary object"));
                }
                // An internal stage is left out, as by Snowflake.
                if ty.storage_name() != "STAGE" || object.properties.contains_key("URL") {
                    objects.insert(object.key.clone(), object);
                }
            }
        }
        // A stream's source has to be cloned with it, unless it is outside:
        // what Snowflake does otherwise isn't recorded.
        let cloned = |source: &str| {
            tables.iter().any(|(t, _)| t.name == source)
                || objects.keys().any(|k| k.kind == "VIEW" && k.name == source)
        };
        for stream in objects.values().filter(|o| o.key.kind == "STREAM") {
            let source = referred(stream).ok();
            let stays = source.is_none_or(|names| {
                names
                    .iter()
                    .any(|&[d, s, n]| d == database && s == name && !cloned(n))
            });
            if stays {
                return Err(refused(
                    "a schema with a stream on what isn't cloned with it",
                ));
            }
        }
        Ok(Contents {
            schema,
            tables,
            objects: objects.into_values().collect(),
        })
    }

    /// Puts what the source's schemas had into the clone's, which exist.
    fn fill(
        &self,
        contents: Vec<Contents>,
        moved: &Moved<'_>,
        transient: bool,
        grants: &[Grant],
    ) -> SfResult<()> {
        // A default that reads a sequence inside the clone reads the clone's.
        let sequences: BTreeMap<String, String> = contents
            .iter()
            .flat_map(|c| &c.objects)
            .filter(|o| o.key.kind == "SEQUENCE")
            .filter_map(|o| {
                let (d, s) = (o.key.database.as_deref()?, o.key.schema.as_deref()?);
                let (to_d, to_s) = moved.to(d, s)?;
                Some((
                    sequence::default_text([d, s, &o.key.name]),
                    sequence::default_text([&to_d, &to_s, &o.key.name]),
                ))
            })
            .collect();
        // A table is found again by the time it was made (`table_now`), so no
        // two of a clone share it.
        let mut made_on = self.now.as_micros();
        // A stream isn't older than its source: a table that is newer than a
        // stream has replaced the one it was made on (`stream_show.rs`).
        let tables: usize = contents.iter().map(|c| c.tables.len()).sum();
        let streams_made = made_on.saturating_add(i64::try_from(tables).unwrap_or(i64::MAX));
        for contents in contents {
            let tasks: BTreeSet<String> = contents
                .objects
                .iter()
                .filter(|o| o.key.kind == "TASK")
                .map(|o| o.key.name.clone())
                .collect();
            for object in contents.objects {
                let mut new = object.clone();
                let (Some(d), Some(s)) = (&object.key.database, &object.key.schema) else {
                    continue;
                };
                let Some((to_d, to_s)) = moved.to(d, s) else {
                    continue;
                };
                new.key.database = Some(to_d);
                new.key.schema = Some(to_s);
                new.created_on = if new.key.kind == "STREAM" {
                    Timestamp::from_micros(streams_made)
                } else {
                    self.now
                };
                new.owner.clone_from(&self.context.role);
                move_references(&mut new, moved);
                if new.key.kind == "TASK" {
                    move_root(&mut new, (d, s), &tasks, moved);
                }
                let key = new.key.clone();
                self.store.create_object(new, CreateMode::Fail)?;
                self.regrant(grants, &object.owner, &object.key, &key)?;
            }
            for (mut table, parts) in contents.tables {
                let Some((database, schema)) = moved.to(&table.database, &table.schema) else {
                    continue;
                };
                let old = grant::table_key(&table.database, &table.schema, &table.name);
                let owner = table.owner.clone();
                let new = grant::table_key(&database, &schema, &table.name);
                for column in &mut table.columns {
                    if let Some(to) = column.default.as_ref().and_then(|d| sequences.get(d)) {
                        column.default = Some(to.clone());
                    }
                }
                table.constraints = table
                    .constraints
                    .into_iter()
                    .map(|c| {
                        let mut kind = c.kind;
                        // A key inside the clone is the clone's, made now.
                        if let ConstraintKind::ForeignKey { table, made, .. } = &mut kind
                            && let Some((d, s)) = moved.to(&table[0], &table[1])
                        {
                            table[0] = d;
                            table[1] = s;
                            *made = self.now.as_micros();
                        }
                        Constraint::new(c.name, kind, c.columns, self.now).described(c.rely, None)
                    })
                    .collect();
                table.database = database;
                table.schema = schema;
                table.created_on = Timestamp::from_micros(made_on);
                made_on += 1;
                table.owner.clone_from(&self.context.role);
                table.changed = Some(self.changed());
                if transient {
                    table.kind = TableKind::Transient;
                }
                table.settings.recluster_suspended = table.settings.cluster_by.is_some();
                table.settings.schema_evolution = false;
                if table.kind != TableKind::Permanent {
                    table.settings.retention_days =
                        table.settings.retention_days.map(|days| days.min(1));
                }
                self.store
                    .create_filled_table(table, CreateMode::Fail, parts)?;
                self.regrant(grants, &owner, &old, &new)?;
            }
        }
        Ok(())
    }

    /// Gives the clone of an object the grants that the object has.
    fn regrant(
        &self,
        grants: &[Grant],
        owner: &str,
        from: &ObjectKey,
        to: &ObjectKey,
    ) -> SfResult<()> {
        let copied: Vec<Grant> = grants
            .iter()
            .filter(|g| matches!(&g.on, Securable::Object(on) if on == from))
            .map(|g| Grant {
                on: Securable::Object(to.clone()),
                created_on: self.now,
                // What the old owner granted, the new one has.
                granted_by: if g.granted_by == owner {
                    self.context.role.clone()
                } else {
                    g.granted_by.clone()
                },
                ..g.clone()
            })
            .collect();
        if copied.is_empty() {
            return Ok(());
        }
        self.store.grant_permanent(copied)
    }
}
