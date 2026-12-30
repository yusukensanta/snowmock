//! `SHOW TASKS` and `DESCRIBE TASK`, with Snowflake's columns (recorded
//! 2026-12-27), and what `CREATE TASK` and `ALTER TASK ... SET` refuse of a
//! task's predecessors. snowmock runs no task.
//!
//! The predecessors, the condition and the body are read from the stored
//! definition each time, so that nothing else has to be kept up with it.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use snowmock_catalog::show::{ShowColumn, ShowResult};
use snowmock_catalog::{CatalogObject, CreateMode, ObjectKey};
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_sql::{ObjName, task_clauses};

use crate::as_resource_task::{Graph, root_named};
use crate::catalog_exec::CatalogExec;
use crate::get_ddl_objects::referred;

const fn column(name: &'static str, ty: SfType) -> ShowColumn {
    ShowColumn { name, ty }
}

const fn text(name: &'static str) -> ShowColumn {
    column(name, SfType::TEXT)
}

const fn time(name: &'static str) -> ShowColumn {
    column(name, SfType::TimestampLtz { scale: 3 })
}

pub(crate) const COLUMNS: &[ShowColumn] = &[
    time("created_on"),
    text("name"),
    text("id"),
    text("database_name"),
    text("schema_name"),
    text("owner"),
    text("comment"),
    text("warehouse"),
    text("schedule"),
    column("predecessors", SfType::Array),
    text("state"),
    text("definition"),
    text("condition"),
    text("allow_overlapping_execution"),
    text("error_integration"),
    time("last_committed_on"),
    time("last_suspended_on"),
    text("owner_role_type"),
    text("config"),
    text("task_relations"),
    text("last_suspended_reason"),
    text("success_integration"),
    text("scheduling_mode"),
    text("target_completion_interval"),
    text("execute_as_user"),
    text("overlap_policy"),
    text("created_by_user"),
];

/// `091400`: a task has a schedule or predecessors, not both.
fn scheduled_and_after(task: &str) -> SfError {
    SfError::new(
        "091400",
        "42601",
        format!("Task {task} cannot have both a schedule and a predecessor."),
    )
}

/// A name as an error and the `predecessors` column show it: each part in
/// quotes where it needs them.
pub(crate) fn shown(parts: &[&str]) -> String {
    let parts = parts.iter().map(|part| {
        let plain = part.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
            && part
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, '_' | '$'));
        if plain {
            (*part).to_string()
        } else {
            format!("\"{}\"", part.replace('"', "\"\""))
        }
    });
    parts.collect::<Vec<_>>().join(".")
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// One row of `task`, whose predecessors are `after` and whose schema has
/// `graph`. A definition with a clause that isn't read is shown whole, without
/// predecessors and condition.
fn row(task: &CatalogObject, after: &[String], graph: &Graph) -> Vec<Value> {
    let key = &task.key;
    let database = key.database.as_deref().unwrap_or_default();
    let schema = key.schema.as_deref().unwrap_or_default();
    let definition = task.definition.as_deref().unwrap_or_default();
    let (when, body) = match task_clauses(definition) {
        Ok(found) => (found.when, found.body),
        Err(_) => (None, definition.to_string()),
    };
    let listed: Vec<String> = after.iter().map(|name| quoted(name)).collect();
    let predecessors = if listed.is_empty() {
        "[]".to_string()
    } else {
        format!("[\n  {}\n]", listed.join(",\n  "))
    };
    let property = |name: &str| task.properties.get(name).map(String::as_str);
    let opt = |value: Option<&str>| Value::opt_text(value.map(str::to_string));
    // A task after another has no say in this, nor has a finalizer (recorded).
    let overlaps =
        property("ALLOW_OVERLAPPING_EXECUTION").is_some_and(|v| v.eq_ignore_ascii_case("TRUE"));
    let is_root = after.is_empty() && !graph.finalizes(task);
    let (overlapping, policy) = match (is_root, overlaps) {
        (false, _) => ("null", None),
        (true, false) => ("false", Some("NO_OVERLAP")),
        (true, true) => ("true", None),
    };
    vec![
        Value::timestamp_ltz(task.created_on),
        Value::text(&key.name),
        Value::Null,
        Value::text(database),
        Value::text(schema),
        Value::text(&task.owner),
        Value::text(task.comment.clone().unwrap_or_default()),
        opt(property("WAREHOUSE")),
        opt(property("SCHEDULE")),
        Value::text(predecessors),
        Value::text("suspended"),
        Value::text(body),
        Value::opt_text(when),
        Value::text(overlapping),
        Value::text("null"),
        Value::Null,
        Value::Null,
        Value::text("ROLE"),
        opt(property("CONFIG")),
        Value::text(graph.relations(task, after)),
        Value::Null,
        Value::text("null"),
        Value::Null,
        Value::Null,
        Value::Null,
        opt(policy),
        Value::Null,
    ]
}

impl CatalogExec<'_> {
    /// The full names of the predecessors of `task`, as they are shown, in
    /// that order (recorded 2026-12-27). None for a definition with a clause
    /// that isn't read.
    pub(crate) fn predecessor_names(&self, task: &CatalogObject) -> SfResult<Vec<String>> {
        let definition = task.definition.as_deref().unwrap_or_default();
        let Ok(clauses) = task_clauses(definition) else {
            return Ok(Vec::new());
        };
        // The names as they were completed when they were written; an older
        // version completed none, and they are in the task's schema.
        let full: Vec<[String; 3]> = match referred(task) {
            Ok(names) => names.iter().map(|n| n.map(str::to_string)).collect(),
            Err(_) => clauses
                .after
                .iter()
                .filter_map(|name| name.0.last())
                .map(|name| {
                    let database = task.key.database.clone().unwrap_or_default();
                    let schema = task.key.schema.clone().unwrap_or_default();
                    [database, schema, name.clone()]
                })
                .collect(),
        };
        let mut there = Vec::new();
        for [database, schema, name] in &full {
            let key = ObjectKey {
                database: Some(database.clone()),
                schema: Some(schema.clone()),
                name: name.clone(),
                ..task.key.clone()
            };
            // One that an older version made can name a task that is gone.
            if self.store.object(&key)?.is_some() {
                there.push(shown(&[database, schema, name]));
            }
        }
        there.sort();
        Ok(there)
    }

    /// The output of `SHOW TASKS` and `DESCRIBE TASK` for `tasks`.
    pub(crate) fn task_output(&self, tasks: &[CatalogObject]) -> SfResult<ShowResult> {
        // A finalizer and its root are looked for among all tasks of the
        // schema, also those that are not listed.
        let mut graphs = BTreeMap::new();
        let mut rows = Vec::with_capacity(tasks.len());
        for task in tasks {
            let (database, schema) = (task.key.database.as_deref(), task.key.schema.as_deref());
            let graph = match graphs.entry((database, schema)) {
                Entry::Occupied(found) => found.into_mut(),
                Entry::Vacant(free) => {
                    let beside = self.store.objects(&task.key.kind, database, schema)?;
                    free.insert(Graph::of(&beside))
                }
            };
            rows.push(row(task, &self.predecessor_names(task)?, graph));
        }
        Ok(ShowResult {
            columns: COLUMNS,
            rows,
        })
    }

    /// What `CREATE TASK` refuses of the predecessors that `definition` names,
    /// in the order Snowflake looks (recorded 2026-12-27; that of another
    /// schema as for `ALTER TASK`). A definition with a clause that isn't read
    /// is taken as it is.
    pub(crate) fn check_task(
        &self,
        key: &ObjectKey,
        mode: CreateMode,
        properties: &BTreeMap<String, String>,
        definition: Option<&str>,
    ) -> SfResult<()> {
        // Then nothing is made.
        if mode == CreateMode::IfNotExists && self.store.object(key)?.is_some() {
            return Ok(());
        }
        // A name that is taken is that error, which comes later (recorded).
        if mode != CreateMode::Fail || self.store.object(key)?.is_none() {
            self.check_root(key, properties)?;
        }
        let Some(Ok(clauses)) = definition.map(task_clauses) else {
            return Ok(());
        };
        let mut found = Vec::new();
        for named in &clauses.after {
            let (database, schema, name) = self.resolve_table(named, "CREATE TASK")?;
            let predecessor = ObjectKey {
                database: Some(database),
                schema: Some(schema),
                name,
                ..key.clone()
            };
            let written: Vec<&str> = named.0.iter().map(String::as_str).collect();
            let written = shown(&written);
            if self.store.object(&predecessor)?.is_none() {
                return Err(SfError::new(
                    "091085",
                    "42601",
                    format!("Invalid predecessor {written} was specified."),
                ));
            }
            found.push((predecessor, written));
        }
        for (predecessor, written) in &found {
            if predecessor == key {
                return Err(SfError::new(
                    "091402",
                    "22000",
                    format!("Task {written} cannot use itself as its predecessor."),
                ));
            }
            if (&predecessor.database, &predecessor.schema) != (&key.database, &key.schema) {
                return Err(SfError::new(
                    "091413",
                    "42601",
                    format!(
                        "Cannot have predecessor {} from a different schema.",
                        predecessor.name
                    ),
                ));
            }
        }
        if !found.is_empty() && properties.contains_key("SCHEDULE") {
            return Err(scheduled_and_after(&key.name));
        }
        Ok(())
    }

    /// Whether `task` is known to have no predecessor.
    fn is_root(&self, task: &CatalogObject) -> SfResult<bool> {
        let definition = task.definition.as_deref().unwrap_or_default();
        Ok(task_clauses(definition).is_ok() && self.predecessor_names(task)?.is_empty())
    }

    /// `091479` where the `FINALIZE` of `key` names a root of another schema
    /// (recorded 2026-12-30). A name that is no task, one with a predecessor,
    /// or one whose clauses can't be read, is taken as it is (#1386).
    fn check_root(&self, key: &ObjectKey, properties: &BTreeMap<String, String>) -> SfResult<()> {
        let Some(named) = properties.get("FINALIZE") else {
            return Ok(());
        };
        // A task beside the finalizer is its root, as everywhere else.
        let (database, schema) = (key.database.as_deref(), key.schema.as_deref());
        // A finalizer in no schema is that error, which comes later.
        let there = |(d, s)| self.store.schema(d, s).map(|found| found.is_some());
        if !database
            .zip(schema)
            .map(there)
            .transpose()?
            .unwrap_or_default()
        {
            return Ok(());
        }
        let beside = self.store.objects(&key.kind, database, schema)?;
        if root_named(named, key, &beside).is_some() {
            return Ok(());
        }
        // The property has the name without its quotes.
        let parts: Vec<&str> = named.split('.').collect();
        let written = ObjName(parts.iter().map(|part| (*part).to_string()).collect());
        if parts.len() > 3 {
            return Ok(());
        }
        // Without a current database or schema, the name means no task.
        let Ok((database, schema, name)) = self.resolve_table(&written, "CREATE TASK") else {
            return Ok(());
        };
        let other = ObjectKey {
            database: Some(database),
            schema: Some(schema),
            name,
            ..key.clone()
        };
        if (&other.database, &other.schema) == (&key.database, &key.schema) {
            return Ok(());
        }
        match self.store.object(&other)? {
            Some(root) if self.is_root(&root)? => Err(SfError::new(
                "091479",
                "42601",
                format!(
                    "Cannot finalize graph {} in a different schema.",
                    shown(&parts)
                ),
            )),
            _ => Ok(()),
        }
    }

    /// Refuses `ALTER TASK ... SET SCHEDULE` of a task with a predecessor, and
    /// `SET FINALIZE` with a root of another schema.
    pub(crate) fn check_task_set(
        &self,
        task: &CatalogObject,
        properties: &BTreeMap<String, String>,
    ) -> SfResult<()> {
        if task.key.kind == "TASK" {
            self.check_root(&task.key, properties)?;
        }
        let sets = task.key.kind == "TASK" && properties.contains_key("SCHEDULE");
        if sets && !self.predecessor_names(task)?.is_empty() {
            return Err(scheduled_and_after(&task.key.name));
        }
        Ok(())
    }
}
