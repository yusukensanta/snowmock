//! The object of one table for `SHOW AS RESOURCE TABLES` (`as_resource.rs`):
//! what `SHOW TABLES` says of it, and its columns and constraints from the
//! catalog. Fields in Snowflake's order; one that snowmock keeps nothing for is
//! left out.

use snowmock_catalog::constraint::{Constraint, ConstraintKind};
use snowmock_catalog::{ColumnDef, Table, sequence};

use crate::as_resource::{Row, object, string, time};

/// A string, or `null` for none.
fn optional(text: Option<&str>) -> String {
    text.map_or_else(|| "null".to_string(), string)
}

fn list(values: impl Iterator<Item = String>) -> String {
    format!("[{}]", values.collect::<Vec<_>>().join(","))
}

fn column(column: &ColumnDef) -> String {
    let identity = column.identity;
    // A default from a sequence is shown as no default, and as a column that
    // counts by itself in no way (recorded 2026-12-29).
    let of_a_sequence = column
        .default
        .as_deref()
        .is_some_and(|d| sequence::default_sequence(d).is_some());
    let default = match (identity, of_a_sequence) {
        (None, false) => column.default.as_deref(),
        _ => None,
    };
    // One that counts is shown with its start and step.
    let autoincrement = match identity {
        Some(_) => "true",
        None if of_a_sequence => "false",
        None => "null",
    };
    let number = |n: Option<i64>| n.map_or_else(|| "null".to_string(), |n| n.to_string());
    let order = identity.map(|i| {
        if i.order == Some(true) {
            "ORDER"
        } else {
            "NOORDER"
        }
    });
    object(vec![
        ("name", string(&column.name)),
        ("datatype", string(&column.ty.to_string())),
        ("nullable", column.nullable.to_string()),
        ("collate", "null".to_string()),
        ("default", optional(default)),
        ("autoincrement", autoincrement.to_string()),
        ("autoincrement_start", number(identity.map(|i| i.start))),
        (
            "autoincrement_increment",
            number(identity.map(|i| i.increment)),
        ),
        ("autoincrement_order", optional(order)),
        ("constraints", "null".to_string()),
        ("comment", optional(column.comment.as_deref())),
    ])
}

fn constraint(constraint: &Constraint) -> String {
    let names = |columns: &[String]| list(columns.iter().map(|c| string(c)));
    let mut fields = Vec::new();
    match &constraint.kind {
        ConstraintKind::Unique => fields.push(("constraint_type", string("UNIQUE"))),
        ConstraintKind::PrimaryKey => fields.push(("constraint_type", string("PRIMARY KEY"))),
        ConstraintKind::ForeignKey { table, columns, .. } => fields.extend([
            ("constraint_type", string("FOREIGN KEY")),
            ("referenced_table_name", string(&table[2])),
            ("referenced_column_names", names(columns)),
            ("match", string("MATCH FULL")),
            ("on_delete", string("NO ACTION")),
            ("on_update", string("NO ACTION")),
        ]),
    }
    fields.extend([
        ("name", string(&constraint.name)),
        ("column_names", names(&constraint.columns)),
        // Keys are not enforced, and none is kept as deferrable.
        ("deferrability", string("NOT DEFERRABLE")),
        ("enforced", "false".to_string()),
        ("enable", "null".to_string()),
        ("validate", "false".to_string()),
        ("rely", constraint.rely.to_string()),
        ("comment", optional(constraint.comment.as_deref())),
    ]);
    object(fields)
}

/// The clustering key of `SHOW TABLES` (`LINEAR(a, b)`) as the list of its
/// parts, a column's name as the column has it, and as its text in brackets.
fn clustering(shown: &str, columns: &[ColumnDef]) -> (String, String) {
    if shown.is_empty() {
        return ("null".to_string(), "null".to_string());
    }
    // The word is as the statement wrote it, when it did, and blanks may follow.
    let raw = match shown.get(..6) {
        Some(word) if word.eq_ignore_ascii_case("LINEAR") => shown[6..].trim_start(),
        _ => shown,
    };
    let inner = raw
        .strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
        .unwrap_or(raw);
    let (mut parts, mut depth, mut quote, mut from) = (Vec::new(), 0i32, None, 0);
    for (at, c) in inner.char_indices() {
        match (quote, c) {
            (None, '\'' | '"') => quote = Some(c),
            (Some(open), _) if open == c => quote = None,
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, ',') if depth == 0 => {
                parts.push(&inner[from..at]);
                from = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&inner[from..]);
    let named = parts.into_iter().map(|part| {
        let part = part.trim();
        // A name without quotes is the column in upper case, if there is one.
        let upper = part.to_ascii_uppercase();
        let column = columns
            .iter()
            .find(|c| c.name == upper)
            .or_else(|| columns.iter().find(|c| c.name.eq_ignore_ascii_case(part)));
        string(column.map_or(part, |c| &c.name))
    });
    (list(named), string(raw))
}

/// The object of `table`, whose row of `SHOW TABLES` is `row`.
pub(crate) fn table(row: &Row<'_>, table: &Table) -> String {
    let on = |column| (row.text(column) == "ON" || row.text(column) == "Y").to_string();
    let kind = match row.text("kind") {
        kind @ ("TRANSIENT" | "TEMPORARY") => kind,
        _ => "PERMANENT",
    };
    let comment = Some(row.text("comment")).filter(|c| !c.is_empty());
    let (cluster_by, raw) = clustering(row.text("cluster_by"), &table.columns);
    let columns = table.columns.iter().map(column);
    // `UNIQUE` comes before the primary key (recorded 2026-12-29).
    let mut keys: Vec<&Constraint> = table.constraints.iter().collect();
    keys.sort_by_key(|k| match k.kind {
        ConstraintKind::Unique => 0,
        ConstraintKind::PrimaryKey => 1,
        ConstraintKind::ForeignKey { .. } => 2,
    });
    let constraints = if keys.is_empty() {
        "null".to_string()
    } else {
        list(keys.into_iter().map(constraint))
    };
    let null = || "null".to_string();
    let no = || "false".to_string();
    object(vec![
        // Not in quotes, as a database's or a schema's name would be.
        ("name", string(row.text("name"))),
        ("kind", string(kind)),
        ("cluster_by", cluster_by),
        ("cluster_by_raw", raw),
        ("enable_schema_evolution", on("enable_schema_evolution")),
        ("change_tracking", on("change_tracking")),
        ("data_retention_time_in_days", row.number("retention_time")),
        ("columns", list(columns)),
        ("constraints", constraints),
        ("comment", optional(comment)),
        ("row_timestamp", no()),
        ("error_logging", no()),
        ("created_on", time(row.value("created_on"))),
        ("database_name", string(row.text("database_name"))),
        ("schema_name", string(row.text("schema_name"))),
        ("rows", row.number("rows")),
        ("bytes", row.number("bytes")),
        ("owner", string(row.text("owner"))),
        ("dropped_on", null()),
        ("automatic_clustering", on("automatic_clustering")),
        ("search_optimization", no()),
        ("search_optimization_progress", null()),
        ("search_optimization_bytes", null()),
        ("search_optimization_configuration", null()),
        ("owner_role_type", string(row.text("owner_role_type"))),
        ("budget", null()),
        ("table_type", string("NORMAL")),
    ])
}
