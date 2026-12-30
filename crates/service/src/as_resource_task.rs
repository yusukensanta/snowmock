//! The object of one task for `SHOW AS RESOURCE TASKS` (`as_resource.rs`):
//! what its statement said, and how it stands to the other tasks of its schema.
//! Fields in Snowflake's order. Tasks don't run, so each is suspended.

use std::collections::BTreeMap;

use snowmock_catalog::{CatalogObject, ObjectKey, parameters};
use snowmock_sql::task_clauses;

use crate::as_resource::{Row, list, name, object, optional, string, time};
use crate::task_rows::shown;

/// The properties that are fields of their own, not session parameters.
const OWN: [&str; 6] = [
    "SUSPEND_TASK_AFTER_NUM_FAILURES",
    "TASK_AUTO_RETRY_ATTEMPTS",
    "USER_TASK_MANAGED_INITIAL_WAREHOUSE_SIZE",
    "USER_TASK_MINIMUM_TRIGGER_INTERVAL_IN_SECONDS",
    "USER_TASK_TIMEOUT_MS",
    "SERVERLESS_TASK_MIN_STATEMENT_SIZE",
];

fn property<'a>(task: &'a CatalogObject, key: &str) -> Option<&'a str> {
    task.properties.get(key).map(String::as_str)
}

/// The task of the schema that `FINALIZE` of `task` names.
fn root<'a>(task: &CatalogObject, schema: &'a [CatalogObject]) -> Option<&'a CatalogObject> {
    root_named(property(task, "FINALIZE")?, &task.key, schema)
}

/// The task of `schema`, that of `key`, that the `FINALIZE` of `key` means
/// with `named`.
pub(crate) fn root_named<'a>(
    named: &str,
    key: &ObjectKey,
    schema: &'a [CatalogObject],
) -> Option<&'a CatalogObject> {
    // The name as written, without quotes, alone or after its schema.
    let within = key.schema.as_deref().unwrap_or_default();
    let database = key.database.as_deref().unwrap_or_default();
    let alone = schema.iter().find(|other| other.key.name == named);
    alone.or_else(|| {
        schema.iter().find(|other| {
            let name = &other.key.name;
            named == format!("{within}.{name}") || named == format!("{database}.{within}.{name}")
        })
    })
}

fn full_name(task: &CatalogObject) -> String {
    let key = &task.key;
    shown(&[
        key.database.as_deref().unwrap_or_default(),
        key.schema.as_deref().unwrap_or_default(),
        &key.name,
    ])
}

/// `{"schedule_type":…}` from `<n> MINUTES` and the like, or `USING CRON
/// <expression> <time zone>`; `null` for none, and for another form.
fn schedule(text: Option<&str>) -> String {
    let null = || "null".to_string();
    let Some(text) = text else { return null() };
    let cron = text
        .split_at_checked(11)
        .filter(|(start, _)| start.eq_ignore_ascii_case("USING CRON "));
    if let Some((_, rest)) = cron {
        let Some((expression, zone)) = rest.rsplit_once(' ') else {
            return null();
        };
        return object(vec![
            ("schedule_type", string("CRON_TYPE")),
            ("cron_expr", string(expression)),
            ("timezone", string(zone)),
        ]);
    }
    let mut words = text.split_whitespace();
    let count: Option<u64> = words.next().and_then(|n| n.parse().ok());
    let unit = words.next().map(str::to_ascii_uppercase);
    let each = match unit.as_deref() {
        Some("H" | "HOUR" | "HOURS") => 3600,
        Some("M" | "MINUTE" | "MINUTES") => 60,
        Some("S" | "SECOND" | "SECONDS") => 1,
        _ => return null(),
    };
    match count.and_then(|n| n.checked_mul(each)) {
        Some(seconds) if words.next().is_none() => object(vec![
            ("schedule_type", string("MINUTES_TYPE")),
            ("minutes", (seconds / 60).to_string()),
            ("seconds", (seconds % 60).to_string()),
        ]),
        _ => null(),
    }
}

/// The parameters of the session that the statement set, each as its type.
fn session_parameters(task: &CatalogObject) -> String {
    let set = task.properties.iter().filter_map(|(key, value)| {
        let parameter = parameters::find(key).filter(|p| !OWN.contains(&p.name))?;
        // A statement may have given what is not of the type: that stays a text.
        let value = match parameter.ty {
            parameters::ParamType::Boolean => value
                .to_ascii_lowercase()
                .parse::<bool>()
                .map_or_else(|_| string(value), |flag| flag.to_string()),
            parameters::ParamType::Number => value
                .parse::<i64>()
                .map_or_else(|_| string(value), |number| number.to_string()),
            parameters::ParamType::String => string(value),
        };
        Some((parameter.name, value))
    });
    object(set.collect())
}

/// A task as another names it.
struct Named {
    name: String,
    full: String,
}

impl Named {
    fn of(task: &CatalogObject) -> Self {
        Named {
            name: task.key.name.clone(),
            full: full_name(task),
        }
    }
}

/// The finalizers among the tasks of one schema, and their roots. Read once for
/// all the rows of the schema.
pub(crate) struct Graph {
    /// The root of each finalizer, by the finalizer's name.
    roots: BTreeMap<String, Named>,
    /// The first finalizer of each root, by the root's name.
    finalizers: BTreeMap<String, Named>,
}

impl Graph {
    pub(crate) fn of(schema: &[CatalogObject]) -> Self {
        let mut graph = Graph {
            roots: BTreeMap::new(),
            finalizers: BTreeMap::new(),
        };
        for task in schema {
            if let Some(root) = root(task, schema) {
                graph.roots.insert(task.key.name.clone(), Named::of(root));
                let finalizers = graph.finalizers.entry(root.key.name.clone());
                finalizers.or_insert_with(|| Named::of(task));
            }
        }
        graph
    }

    /// Whether `task` is the finalizer of a task of its schema.
    pub(crate) fn finalizes(&self, task: &CatalogObject) -> bool {
        self.roots.contains_key(&task.key.name)
    }

    /// `task_relations` of `task`, whose predecessors are `after`, full names.
    pub(crate) fn relations(&self, task: &CatalogObject, after: &[String]) -> String {
        let mut fields = Vec::new();
        if let Some(root) = self.roots.get(&task.key.name) {
            fields.push(("FinalizedRootTask", string(&root.full)));
        }
        fields.push(("Predecessors", list(after.iter().map(|a| string(a)))));
        if let Some(finalizer) = self.finalizers.get(&task.key.name) {
            fields.push(("FinalizerTask", string(&finalizer.full)));
        }
        object(fields)
    }
}

/// A property that is a whole number, or `null`.
fn number(task: &CatalogObject, key: &str) -> String {
    let number = property(task, key).and_then(|v| v.parse::<i64>().ok());
    number.map_or_else(|| "null".to_string(), |n| n.to_string())
}

/// `CONFIG` as JSON: an empty object without one.
fn config(task: &CatalogObject) -> String {
    let Some(text) = property(task, "CONFIG") else {
        return "{}".to_string();
    };
    serde_json::from_str::<serde_json::Value>(text)
        .map_or_else(|_| "null".to_string(), |json| json.to_string())
}

/// The object of `task`, whose row of `SHOW TASKS` is `row` and whose
/// predecessors are `after`, full names; `graph` is that of its schema.
pub(crate) fn task(row: &Row<'_>, task: &CatalogObject, after: &[String], graph: &Graph) -> String {
    let definition = task.definition.as_deref().unwrap_or_default();
    let (when, body) = match task_clauses(definition) {
        Ok(found) => (found.when, found.body),
        Err(_) => (None, definition.to_string()),
    };
    let root_of_it = graph.roots.get(&task.key.name);
    let database = task.key.database.as_deref().unwrap_or_default();
    let within = shown(&[database, task.key.schema.as_deref().unwrap_or_default()]) + ".";
    let short = after
        .iter()
        .map(|full| string(full.strip_prefix(&within).unwrap_or(full)));
    // Only a root task says whether its runs may overlap.
    let is_root = after.is_empty() && root_of_it.is_none();
    let overlapping = is_root
        && property(task, "ALLOW_OVERLAPPING_EXECUTION")
            .is_some_and(|v| v.eq_ignore_ascii_case("TRUE"));
    let by_flag = if overlapping {
        "ALLOW_CHILD_OVERLAP"
    } else {
        "NO_OVERLAP"
    };
    let policy = property(task, "OVERLAP_POLICY").unwrap_or(by_flag);
    let text = |key| optional(property(task, key));
    let number = |key| number(task, key);
    let null = || "null".to_string();
    object(vec![
        ("name", name(row.text("name"))),
        (
            "warehouse",
            property(task, "WAREHOUSE").map_or_else(null, name),
        ),
        ("schedule", schedule(property(task, "SCHEDULE"))),
        (
            "comment",
            string(task.comment.as_deref().unwrap_or_default()),
        ),
        (
            "finalize",
            root_of_it.map_or_else(null, |root| string(&shown(&[&root.name]))),
        ),
        (
            "task_auto_retry_attempts",
            number("TASK_AUTO_RETRY_ATTEMPTS"),
        ),
        ("config", config(task)),
        ("session_parameters", session_parameters(task)),
        ("definition", string(&body)),
        ("predecessors", list(short)),
        ("task_relations", string(&graph.relations(task, after))),
        (
            "user_task_managed_initial_warehouse_size",
            text("USER_TASK_MANAGED_INITIAL_WAREHOUSE_SIZE"),
        ),
        (
            "target_completion_interval",
            schedule(property(task, "TARGET_COMPLETION_INTERVAL")),
        ),
        (
            "serverless_task_min_statement_size",
            text("SERVERLESS_TASK_MIN_STATEMENT_SIZE"),
        ),
        (
            "serverless_task_max_statement_size",
            text("SERVERLESS_TASK_MAX_STATEMENT_SIZE"),
        ),
        ("user_task_timeout_ms", number("USER_TASK_TIMEOUT_MS")),
        (
            "suspend_task_after_num_failures",
            number("SUSPEND_TASK_AFTER_NUM_FAILURES"),
        ),
        (
            "user_task_minimum_trigger_interval_in_seconds",
            number("USER_TASK_MINIMUM_TRIGGER_INTERVAL_IN_SECONDS"),
        ),
        ("condition", optional(when.as_deref())),
        ("allow_overlapping_execution", overlapping.to_string()),
        ("error_integration", text("ERROR_INTEGRATION")),
        ("success_integration", text("SUCCESS_INTEGRATION")),
        (
            "overlap_policy",
            if is_root { string(policy) } else { null() },
        ),
        ("created_on", time(row.value("created_on"))),
        ("owner", string(row.text("owner"))),
        // Snowflake gives none for a task.
        ("owner_role_type", null()),
        ("state", string("suspended")),
        // No task has run.
        ("last_committed_on", null()),
        ("last_suspended_on", null()),
        ("database_name", string(row.text("database_name"))),
        ("schema_name", string(row.text("schema_name"))),
    ])
}
