//! `SHOW TASKS` and `DESCRIBE TASK`, with Snowflake's columns (recorded
//! 2026-12-27), and what `CREATE TASK` and `ALTER TASK ... SET` refuse of a
//! task's predecessors and of `FINALIZE` (recorded 2026-12-30). snowmock runs
//! no task.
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
use crate::task_schedule;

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

/// `091469`: a finalizer has no task after it.
pub(crate) fn finalizer_with_children(task: &ObjectKey) -> SfError {
    SfError::new(
        "091469",
        "42601",
        format!(
            "Task {} cannot have children as a finalizer task.",
            full_name(task)
        ),
    )
}

/// `091468`: a finalizer comes after no task.
pub(crate) fn finalizer_with_predecessors(task: &ObjectKey) -> SfError {
    SfError::new(
        "091468",
        "42601",
        format!(
            "Task {} cannot have predecessors as a finalizer task.",
            full_name(task)
        ),
    )
}

/// `NULL` is no schedule.
fn check_schedule(properties: &BTreeMap<String, String>) -> SfResult<()> {
    match properties.get("SCHEDULE") {
        Some(text) if text != "NULL" => task_schedule::check(text),
        _ => Ok(()),
    }
}

fn overlaps(properties: &BTreeMap<String, String>) -> bool {
    properties
        .get("ALLOW_OVERLAPPING_EXECUTION")
        .is_some_and(|v| v.eq_ignore_ascii_case("TRUE"))
}

/// `091434`: only the root of a graph has the property (recorded 2026-12-31).
fn overlapping_non_root(task: &ObjectKey) -> SfError {
    SfError::new(
        "091434",
        "22000",
        format!(
            "Cannot set allow_overlapping_execution on non-root task {}.",
            full_name(task)
        ),
    )
}

/// `091470`: a finalizer has no schedule.
fn scheduled_finalizer(task: &str) -> SfError {
    SfError::new(
        "091470",
        "42601",
        format!("Task {task} cannot have a schedule and be a finalizer task."),
    )
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Whether `named`, a stored `FINALIZE`, is the whole name of one task of
/// `beside` and the qualified name of another. The stored name has no quotes,
/// so which was written can't be told, and nothing is refused for it.
fn reads_two_ways(named: &str, beside: &[CatalogObject]) -> bool {
    let qualified = |task: &CatalogObject| {
        let schema = task.key.schema.as_deref().unwrap_or_default();
        let database = task.key.database.as_deref().unwrap_or_default();
        let name = &task.key.name;
        named == format!("{schema}.{name}") || named == format!("{database}.{schema}.{name}")
    };
    beside.iter().any(|task| task.key.name == named) && beside.iter().any(qualified)
}

/// The full name of a task, as it is shown.
fn full_name(key: &ObjectKey) -> String {
    shown(&[
        key.database.as_deref().unwrap_or_default(),
        key.schema.as_deref().unwrap_or_default(),
        &key.name,
    ])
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
        let taken = mode == CreateMode::Fail && self.store.object(key)?.is_some();
        // Before the predecessors are looked for (recorded 2026-12-31).
        if !taken {
            check_schedule(properties)?;
        }
        let clauses = definition.map(task_clauses).and_then(Result::ok);
        // A predecessor that isn't there is looked for before the root that is
        // finalized (recorded 2026-12-30).
        let mut found = Vec::new();
        for named in clauses.iter().flat_map(|c| &c.after) {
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
        if !taken {
            let scheduled = properties.contains_key("SCHEDULE");
            self.check_root(key, properties, scheduled, !found.is_empty(), false)?;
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
        if taken {
            return Ok(());
        }
        for (predecessor, _) in &found {
            if self.is_finalizer(predecessor)? {
                return Err(finalizer_with_children(predecessor));
            }
        }
        // The task that is replaced is a root with a finalizer, and the new
        // one is no root.
        let non_root = !found.is_empty() || properties.contains_key("FINALIZE");
        // An older version left `FINALIZE` of a dropped root: there is then
        // nothing to replace.
        let replaced = non_root && self.store.object(key)?.is_some();
        if replaced && self.finalizer_of(key, key)?.is_some() {
            return Err(SfError::new(
                "091498",
                "42601",
                format!(
                    "Cannot replace task {} with a non-root task because it has a finalizer \
                     task. Please remove the finalizer task first.",
                    full_name(key)
                ),
            ));
        }
        if non_root && overlaps(properties) {
            return Err(overlapping_non_root(key));
        }
        Ok(())
    }

    /// The tasks of the schema of `key`, or none where there is no such schema.
    fn tasks_beside(&self, key: &ObjectKey) -> SfResult<Vec<CatalogObject>> {
        let (database, schema) = (key.database.as_deref(), key.schema.as_deref());
        let Some((d, s)) = database.zip(schema) else {
            return Ok(Vec::new());
        };
        if self.store.schema(d, s)?.is_none() {
            return Ok(Vec::new());
        }
        self.store.objects(&key.kind, database, schema)
    }

    /// The finalizer that `root` has, other than `but`.
    pub(crate) fn finalizer_of(
        &self,
        root: &ObjectKey,
        but: &ObjectKey,
    ) -> SfResult<Option<ObjectKey>> {
        let beside = self.tasks_beside(root)?;
        let finalizes = |other: &&CatalogObject| {
            other.key != *but
                && other.properties.get("FINALIZE").is_some_and(|named| {
                    !reads_two_ways(named, &beside)
                        && root_named(named, &other.key, &beside)
                            .is_some_and(|found| found.key == *root)
                })
        };
        Ok(beside.iter().find(finalizes).map(|task| task.key.clone()))
    }

    /// Whether the task at `key` is the finalizer of a task beside it.
    pub(crate) fn is_finalizer(&self, key: &ObjectKey) -> SfResult<bool> {
        let beside = self.tasks_beside(key)?;
        Ok(beside.iter().any(|task| {
            task.key == *key
                && task
                    .properties
                    .get("FINALIZE")
                    .is_some_and(|named| root_named(named, key, &beside).is_some())
        }))
    }

    /// Whether a task comes after the one at `key`.
    fn has_followers(&self, key: &ObjectKey) -> SfResult<bool> {
        let name = full_name(key);
        for task in self.tasks_beside(key)? {
            if task.key != *key && self.predecessor_names(&task)?.contains(&name) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What `FINALIZE` of `key` refuses, in the order Snowflake looks (recorded
    /// 2026-12-30). `scheduled` and `after` say what the task has, and
    /// `altered` is an `ALTER`, which refuses a task that has a finalizer of
    /// its own.
    fn check_root(
        &self,
        key: &ObjectKey,
        properties: &BTreeMap<String, String>,
        scheduled: bool,
        after: bool,
        altered: bool,
    ) -> SfResult<()> {
        let Some(named) = properties.get("FINALIZE") else {
            return Ok(());
        };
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
        // The property has the name without its quotes.
        let parts: Vec<&str> = named.split('.').collect();
        // A task beside the finalizer is its root, as everywhere else.
        let root = match root_named(named, key, &beside) {
            Some(root) => Some(root.clone()),
            None => self.root_elsewhere(key, &parts)?,
        };
        let Some(root) = root else {
            return Err(SfError::new(
                "091471",
                "42601",
                format!(
                    "Invalid finalized root task {} was specified.",
                    shown(&parts)
                ),
            ));
        };
        if altered && let Some(finalizer) = self.finalizer_of(key, key)? {
            return Err(SfError::new(
                "091788",
                "55000",
                format!(
                    "Task '{}' already has finalizer task '{}' and cannot itself be made a \
                     finalizer. Remove its finalizer first.",
                    full_name(key),
                    full_name(&finalizer)
                ),
            ));
        }
        if self.is_known_non_root(&root)? {
            return Err(SfError::new(
                "091497",
                "42601",
                format!(
                    "Task {} cannot finalize a non-root task {}.",
                    full_name(key),
                    full_name(&root.key)
                ),
            ));
        }
        if root.key == *key {
            return Err(SfError::new(
                "091466",
                "22000",
                format!("Task {} cannot finalize itself.", shown(&[&key.name])),
            ));
        }
        // One of another schema whose clauses aren't read is taken, as it may
        // have predecessors.
        let definition = root.definition.as_deref().unwrap_or_default();
        if (&root.key.database, &root.key.schema) != (&key.database, &key.schema)
            && task_clauses(definition).is_ok()
        {
            return Err(SfError::new(
                "091479",
                "42601",
                format!(
                    "Cannot finalize graph {} in a different schema.",
                    shown(&parts)
                ),
            ));
        }
        if scheduled {
            return Err(scheduled_finalizer(&shown(&[&key.name])));
        }
        if after {
            return Err(finalizer_with_predecessors(key));
        }
        if self.finalizer_of(&root.key, key)?.is_some() {
            return Err(SfError::new(
                "091472",
                "42601",
                format!(
                    "Finalize target {} already have finalizer.",
                    shown(&[&root.key.name])
                ),
            ));
        }
        if self.has_followers(key)? {
            return Err(finalizer_with_children(key));
        }
        Ok(())
    }

    /// The task of another schema than that of `key` that `parts` name.
    fn root_elsewhere(&self, key: &ObjectKey, parts: &[&str]) -> SfResult<Option<CatalogObject>> {
        if parts.len() > 3 {
            return Ok(None);
        }
        let written = ObjName(parts.iter().map(|part| (*part).to_string()).collect());
        // Without a current database or schema, the name means no task.
        let Ok((database, schema, name)) = self.resolve_table(&written, "CREATE TASK") else {
            return Ok(None);
        };
        let other = ObjectKey {
            database: Some(database),
            schema: Some(schema),
            name,
            ..key.clone()
        };
        if (&other.database, &other.schema) == (&key.database, &key.schema) {
            return Ok(None);
        }
        self.store.object(&other)
    }

    /// Whether `task` is known to have a predecessor, or to be a finalizer. One
    /// whose clauses can't be read is not.
    fn is_known_non_root(&self, task: &CatalogObject) -> SfResult<bool> {
        let definition = task.definition.as_deref().unwrap_or_default();
        if task_clauses(definition).is_err() {
            return Ok(false);
        }
        if !self.predecessor_names(task)?.is_empty() {
            return Ok(true);
        }
        let (database, schema) = (task.key.database.as_deref(), task.key.schema.as_deref());
        let beside = self.store.objects(&task.key.kind, database, schema)?;
        Ok(task
            .properties
            .get("FINALIZE")
            .is_some_and(|named| root_named(named, &task.key, &beside).is_some()))
    }

    /// Refuses `ALTER TASK ... SET SCHEDULE` of a finalizer or of a task with
    /// a predecessor, and what `SET FINALIZE` refuses.
    pub(crate) fn check_task_set(
        &self,
        task: &CatalogObject,
        properties: &BTreeMap<String, String>,
    ) -> SfResult<()> {
        if task.key.kind != "TASK" {
            return Ok(());
        }
        // Before `091470` (recorded 2026-12-30).
        check_schedule(properties)?;
        let sets = properties.contains_key("SCHEDULE");
        if properties.contains_key("FINALIZE") {
            let scheduled = sets || task.properties.contains_key("SCHEDULE");
            let after = !self.predecessor_names(task)?.is_empty();
            self.check_root(&task.key, properties, scheduled, after, true)?;
        }
        if sets && self.is_finalizer(&task.key)? {
            return Err(scheduled_finalizer(&shown(&[&task.key.name])));
        }
        if sets && !self.predecessor_names(task)?.is_empty() {
            return Err(scheduled_and_after(&task.key.name));
        }
        if overlaps(properties)
            && (properties.contains_key("FINALIZE")
                || self.is_finalizer(&task.key)?
                || !self.predecessor_names(task)?.is_empty())
        {
            return Err(overlapping_non_root(&task.key));
        }
        Ok(())
    }
}
