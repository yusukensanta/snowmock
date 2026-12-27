//! `ALTER TASK` on a task's predecessors, condition and body. Tasks don't run:
//! these change what is stored, which `DESCRIBE TASK` and `GET_DDL` show (error
//! codes recorded on Snowflake 2026-12-27).

use snowmock_catalog::{CatalogObject, ObjectKey, typed};
use snowmock_core::{SfError, SfResult};
use snowmock_sql::{ObjName, TaskAlter, TaskClauses, task_clauses};

use crate::catalog_exec::CatalogExec;
use crate::get_ddl::ident;
use crate::get_ddl_objects::referred;

fn error(code: &str, sqlstate: &str, message: String) -> SfError {
    SfError::new(code, sqlstate, message)
}

/// The full name of a task: database, schema and name.
type FullName = [String; 3];

impl CatalogExec<'_> {
    pub(crate) fn alter_task(&self, task: &mut CatalogObject, change: TaskAlter) -> SfResult<()> {
        // An older version wrote the definition out from its tokens, which
        // lose a string's escapes, and kept no full names.
        if !task.properties.contains_key(typed::AS_WRITTEN) {
            return Err(SfError::not_supported(
                "ALTER TASK of a task that an older version made",
            ));
        }
        let mut clauses = task_clauses(task.definition.as_deref().unwrap_or_default())
            .map_err(|c| SfError::not_supported(format!("ALTER TASK of a task with {c}")))?;
        match change {
            TaskAlter::ModifyBody(body) => clauses.body = body,
            TaskAlter::ModifyWhen(when) => clauses.when = Some(when),
            TaskAlter::RemoveWhen => clauses.when = None,
            TaskAlter::AddAfter(named) => {
                let mut after = after_of(task)?;
                for key in self.predecessors(&task.key, &named)? {
                    addable(task, &key)?;
                    let name = full_name(&key);
                    if !after.contains(&name) {
                        after.push(name);
                    }
                }
                set_after(task, &mut clauses, after);
            }
            TaskAlter::RemoveAfter(named) => {
                let found = self.predecessors(&task.key, &named)?;
                let mut after = after_of(task)?;
                if let Some(key) = found.iter().find(|k| !after.contains(&full_name(k))) {
                    let message = format!(
                        "Task {} does not have predecessor {}.",
                        task.key.name, key.name
                    );
                    return Err(error("091417", "22000", message));
                }
                after.retain(|name| !found.iter().any(|key| full_name(key) == *name));
                set_after(task, &mut clauses, after);
            }
        }
        task.definition = Some(clauses.text());
        Ok(())
    }

    /// The tasks that `named` names. All of them have to exist, before anything
    /// else is checked.
    fn predecessors(&self, task: &ObjectKey, named: &[ObjName]) -> SfResult<Vec<ObjectKey>> {
        named
            .iter()
            .map(|p| {
                let (database, schema, name) = self.resolve_table(p, "ALTER TASK")?;
                let key = ObjectKey {
                    kind: task.kind.clone(),
                    database: Some(database),
                    schema: Some(schema),
                    name,
                    signature: String::new(),
                };
                if self.store.object(&key)?.is_none() {
                    let shown: Vec<String> = p.0.iter().map(|part| ident(part)).collect();
                    let message = format!("Invalid predecessor {} was specified.", shown.join("."));
                    return Err(error("091085", "42601", message));
                }
                Ok(key)
            })
            .collect()
    }
}

/// Whether `task` can have `key` as a predecessor.
fn addable(task: &CatalogObject, key: &ObjectKey) -> SfResult<()> {
    let name = &task.key.name;
    if *key == task.key {
        let message = format!("Task {name} cannot use itself as its predecessor.");
        return Err(error("091402", "22000", message));
    }
    if (&key.database, &key.schema) != (&task.key.database, &task.key.schema) {
        let message = format!(
            "Cannot have predecessor {} from a different schema.",
            key.name
        );
        return Err(error("091413", "42601", message));
    }
    if task.properties.contains_key("SCHEDULE") {
        let message = format!("Task {name} cannot have both a schedule and a predecessor.");
        return Err(error("091400", "42601", message));
    }
    Ok(())
}

fn full_name(key: &ObjectKey) -> FullName {
    [
        key.database.clone().unwrap_or_default(),
        key.schema.clone().unwrap_or_default(),
        key.name.clone(),
    ]
}

/// The task's predecessors, by the full names kept when they were named.
fn after_of(task: &CatalogObject) -> SfResult<Vec<FullName>> {
    let names = referred(task)?;
    Ok(names.into_iter().map(|n| n.map(str::to_string)).collect())
}

fn set_after(task: &mut CatalogObject, clauses: &mut TaskClauses, after: Vec<FullName>) {
    let refers: Vec<String> = after.iter().map(|n| n.join("\u{1f}")).collect();
    task.properties
        .insert(typed::REFERS.into(), refers.join("\u{1e}"));
    clauses.after = after.into_iter().map(|n| ObjName(n.into())).collect();
}
