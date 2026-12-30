//! `GET_DDL` of streams, tasks, pipes and tags, in Snowflake's form as recorded
//! on 2026-12-27, tags on 2026-12-30. What is written is what snowmock keeps of them.

use std::fmt::Write as _;

use snowmock_catalog::{CatalogObject, typed};
use snowmock_core::{SfError, SfResult};
use snowmock_sql::{pipe_body, quoted_comment, stream_source, tag_clauses, task_clauses};

use crate::get_ddl::{ident, names};

/// The parameters of a task that are written, with whether the value is a
/// string, in the order of the text: `WAREHOUSE`, `SCHEDULE`, `CONFIG`, and then
/// by name.
const TASK: &[(&str, bool)] = &[
    ("WAREHOUSE", false),
    ("SCHEDULE", true),
    ("CONFIG", true),
    ("SUSPEND_TASK_AFTER_NUM_FAILURES", false),
    ("TASK_AUTO_RETRY_ATTEMPTS", false),
    ("TIMEZONE", true),
    ("USER_TASK_MANAGED_INITIAL_WAREHOUSE_SIZE", true),
    ("USER_TASK_MINIMUM_TRIGGER_INTERVAL_IN_SECONDS", false),
    ("USER_TASK_TIMEOUT_MS", false),
];

fn left_out(object: &CatalogObject, what: &str) -> SfError {
    let kind = object.key.kind.to_ascii_lowercase();
    SfError::not_supported(format!("GET_DDL of a {kind} with {what}"))
}

/// The object's own name, with its database and schema when `full`.
fn own_name(object: &CatalogObject, full: bool) -> String {
    let key = &object.key;
    match (full, &key.database, &key.schema) {
        (true, Some(d), Some(s)) => names(&[d, s, &key.name]),
        _ => ident(&key.name),
    }
}

/// The definition, once nothing keeps the text from being complete: no
/// property besides `known`, and one that an earlier version didn't make, which
/// kept neither the text as written nor what its names meant.
fn definition<'o>(object: &'o CatalogObject, known: &[&str]) -> SfResult<&'o str> {
    let unknown = object
        .properties
        .keys()
        .find(|k| !k.starts_with("snowmock.") && !known.contains(&k.as_str()));
    if let Some(unknown) = unknown {
        return Err(left_out(object, unknown));
    }
    if !object.properties.contains_key(typed::AS_WRITTEN) {
        return Err(left_out(
            object,
            "no text kept (an older version made it, or an ALTER had no effect here)",
        ));
    }
    Ok(object.definition.as_deref().unwrap_or_default())
}

/// The full names that [`typed::REFERS`] has.
pub(crate) fn referred(object: &CatalogObject) -> SfResult<Vec<[&str; 3]>> {
    let unknown = || left_out(object, "a name that couldn't be completed");
    let refers = object.properties.get(typed::REFERS).ok_or_else(unknown)?;
    let names = refers.split('\u{1e}').filter(|n| !n.is_empty());
    names
        .map(|name| {
            let parts: Vec<&str> = name.split('\u{1f}').collect();
            parts.try_into().map_err(|_| unknown())
        })
        .collect()
}

/// A full name without what it shares with the object's own.
fn beside(object: &CatalogObject, [database, schema, name]: [&str; 3]) -> String {
    let key = &object.key;
    if key.database.as_deref() != Some(database) {
        names(&[database, schema, name])
    } else if key.schema.as_deref() != Some(schema) {
        names(&[schema, name])
    } else {
        ident(name)
    }
}

pub(crate) fn stream_ddl(stream: &CatalogObject, full: bool) -> SfResult<String> {
    let source = stream_source(definition(stream, &[])?).map_err(|c| left_out(stream, &c))?;
    let [named] = referred(stream)?[..] else {
        return Err(left_out(stream, "a name that couldn't be completed"));
    };
    let append_only = if source.append_only {
        " append_only = true"
    } else {
        ""
    };
    Ok(format!(
        "create or replace stream {} on {} {}{append_only};",
        own_name(stream, full),
        source.kind,
        beside(stream, named)
    ))
}

pub(crate) fn task_ddl(task: &CatalogObject, full: bool) -> SfResult<String> {
    let mut known: Vec<&str> = TASK.iter().map(|(name, _)| *name).collect();
    known.push("ALLOW_OVERLAPPING_EXECUTION");
    let clauses = task_clauses(definition(task, &known)?).map_err(|c| left_out(task, &c))?;
    let mut out = format!("create or replace task {}", own_name(task, full));
    for (name, text) in TASK {
        let Some(value) = task.properties.get(*name) else {
            continue;
        };
        let value = if *text {
            quoted_comment(value)
        } else if *name == "WAREHOUSE" {
            ident(value)
        } else {
            value.clone()
        };
        // The first three are written in lower case.
        let written = match *name {
            "WAREHOUSE" | "SCHEDULE" | "CONFIG" => name.to_ascii_lowercase(),
            _ => (*name).to_string(),
        };
        let _ = write!(out, "\n\t{written}={value}");
    }
    if let Some(comment) = task.comment.as_deref().filter(|c| !c.is_empty()) {
        let _ = write!(out, "\n\tCOMMENT={}", quoted_comment(comment));
    }
    let overlaps = task.properties.get("ALLOW_OVERLAPPING_EXECUTION");
    if overlaps.is_some_and(|v| v.eq_ignore_ascii_case("TRUE")) {
        out.push_str("\n\tallow_overlapping_execution=true");
    }
    if !clauses.after.is_empty() {
        let mut after: Vec<String> = referred(task)?.iter().map(|n| names(n)).collect();
        after.sort();
        let _ = write!(out, "\n\tafter {}", after.join(", "));
    }
    if let Some(when) = &clauses.when {
        let _ = write!(out, "\n\twhen {when}");
    }
    let _ = write!(out, "\n\tas {};", clauses.body);
    Ok(out)
}

pub(crate) fn pipe_ddl(pipe: &CatalogObject, full: bool) -> SfResult<String> {
    // Whether it is paused is not written (recorded 2026-12-27).
    let known = ["AUTO_INGEST", "PIPE_EXECUTION_PAUSED"];
    let body = pipe_body(definition(pipe, &known)?).map_err(|c| left_out(pipe, &c))?;
    // Not to hand out what `CREATE PIPE` was given.
    let upper = body.to_ascii_uppercase();
    if upper.contains("CREDENTIALS") || upper.contains("MASTER_KEY") {
        return Err(left_out(pipe, "credentials"));
    }
    let ingest = pipe.properties.get("AUTO_INGEST");
    let ingest = ingest.is_some_and(|v| v.eq_ignore_ascii_case("TRUE"));
    let comment = pipe
        .comment
        .as_deref()
        .filter(|c| !c.is_empty())
        .map(|c| format!(" comment={}", quoted_comment(c)))
        .unwrap_or_default();
    Ok(format!(
        "create or replace pipe {} auto_ingest={ingest}{comment} as {body};",
        own_name(pipe, full)
    ))
}

/// A string of a tag, in which a carriage return is escaped too (recorded).
fn quoted_value(text: &str) -> String {
    quoted_comment(text).replace('\r', "\\r")
}

pub(crate) fn tag_ddl(tag: &CatalogObject, full: bool) -> SfResult<String> {
    let clauses = tag_clauses(definition(tag, &[])?).map_err(|c| left_out(tag, &c))?;
    let mut out = format!("create or replace tag {} ", own_name(tag, full));
    if !clauses.allowed.is_empty() {
        let allowed: Vec<String> = clauses.allowed.iter().map(|v| quoted_value(v)).collect();
        let _ = write!(out, " allowed_values  {} ", allowed.join(" , "));
    }
    // The comment that it has now, not the one of its text.
    if let Some(comment) = tag.comment.as_deref().filter(|c| !c.is_empty()) {
        let _ = writeln!(out, "COMMENT={}", quoted_value(comment));
    }
    out.push(';');
    Ok(out)
}
