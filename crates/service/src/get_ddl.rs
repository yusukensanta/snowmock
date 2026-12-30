//! `GET_DDL`: the statement that makes an object, in Snowflake's form as
//! recorded on 2026-12-26. What snowmock can't write in full it refuses: a
//! part left out would be a wrong answer.

use std::fmt::Write as _;

use snowmock_catalog::constraint::{Constraint, ConstraintKind, SYSTEM_NAME, is_alive};
use snowmock_catalog::model::does_not_exist;
use snowmock_catalog::object_types::{OBJECT_TYPES, Scope};
use snowmock_catalog::{CatalogObject, ColumnDef, ObjectKey, Table, TableKind, typed};
use snowmock_core::{SfError, SfResult};
use snowmock_sql::{ddl_default, quoted_comment, view_tail};

use crate::catalog_exec::CatalogExec;
use crate::get_ddl_objects::{pipe_ddl, policy_ddl, stream_ddl, tag_ddl, task_ddl};
use crate::get_ddl_routines::routine_ddl;
use crate::temporary::{is_temporary, makes_temporary};

/// The words that are quoted as names, as recorded.
const RESERVED: &[&str] = &[
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "BETWEEN",
    "BY",
    "CHECK",
    "COLUMN",
    "CONNECT",
    "CONSTRAINT",
    "CREATE",
    "CURRENT",
    "DELETE",
    "DISTINCT",
    "DROP",
    "ELSE",
    "EXISTS",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INCREMENT",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "LIKE",
    "MINUS",
    "NOT",
    "NULL",
    "OF",
    "ON",
    "OR",
    "ORDER",
    "PRIMARY",
    "QUALIFY",
    "REGEXP",
    "REVOKE",
    "RLIKE",
    "ROW",
    "ROWS",
    "SAMPLE",
    "SELECT",
    "SET",
    "SOME",
    "START",
    "TABLE",
    "TABLESAMPLE",
    "THEN",
    "TO",
    "TRIGGER",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "VALUES",
    "WHENEVER",
    "WHERE",
    "WITH",
];

/// A name as a statement writes it.
pub(crate) fn ident(name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '$');
    if plain && !RESERVED.contains(&name) {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

pub(crate) fn names(parts: &[&str]) -> String {
    let parts: Vec<String> = parts.iter().map(|p| ident(p)).collect();
    parts.join(".")
}

/// The parts of a name given as a string: unquoted ones in upper case.
fn parse_name(name: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut chars = name.chars().peekable();
    loop {
        let mut part = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next()? {
                    '"' if chars.next_if_eq(&'"').is_some() => part.push('"'),
                    '"' => break,
                    c => part.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != '.') {
                part.extend(c.to_uppercase());
            }
        }
        if part.is_empty() {
            return None;
        }
        parts.push(part);
        match chars.next() {
            None => return Some(parts),
            Some('.') => {}
            Some(_) => return None,
        }
    }
}

/// The types of object that a schema's text has, tables aside.
const WRITTEN: [&str; 11] = [
    "TAG",
    "SEQUENCE",
    "VIEW",
    "FILE FORMAT",
    "FUNCTION",
    "PROCEDURE",
    "STREAM",
    "PIPE",
    "TASK",
    typed::POLICIES[0],
    typed::POLICIES[1],
];

/// Snowflake's types of object that `GET_DDL` knows and snowmock can't write.
const UNSUPPORTED: &[&str] = &[
    "ALERT",
    "DATA_METRIC_FUNCTION",
    "DBT PROJECT",
    "DYNAMIC_TABLE",
    "EVENT_TABLE",
    "INTEGRATION",
    "SEMANTIC_VIEW",
    "STREAMLIT",
    "WAREHOUSE",
];

/// Snowflake doesn't have two policies of one name, whatever their kinds
/// (recorded 2026-12-30), and snowmock can.
fn shared_name() -> SfError {
    SfError::not_supported("GET_DDL of a policy where a policy of another kind has its name")
}

impl CatalogExec<'_> {
    /// `GET_DDL('<kind>', '<name>' [, <full names>])`.
    pub(crate) fn get_ddl(&mut self, kind: &str, name: &str, full: bool) -> SfResult<String> {
        let kind = kind.to_ascii_uppercase();
        if UNSUPPORTED.contains(&kind.as_str()) {
            return Err(SfError::not_supported(format!("GET_DDL of a {kind}")));
        }
        // A stage that is there is refused like a type that there isn't
        // (recorded 2026-12-27).
        let invalid = || {
            SfError::new(
                "002030",
                "42601",
                format!("SQL compilation error:\nInvalid object type: '{kind}'"),
            )
        };
        if kind == "STAGE" {
            let parts = parse_name(name).unwrap_or_default();
            if parts.is_empty() || parts.len() > 3 {
                return Err(does_not_exist("Stage", name));
            }
            let (d, s, n) = self.resolve_table(&snowmock_sql::ObjName(parts), "GET_DDL")?;
            return Err(match self.object_of("STAGE", (&d, &s, &n))? {
                Some(_) => invalid(),
                None => does_not_exist("Stage", &format!("{d}.{s}.{n}")),
            });
        }
        if !matches!(
            kind.as_str(),
            "TABLE"
                | "VIEW"
                | "SCHEMA"
                | "DATABASE"
                | "SEQUENCE"
                | "FILE_FORMAT"
                | "FUNCTION"
                | "PROCEDURE"
                | "STREAM"
                | "PIPE"
                | "TASK"
                | "TAG"
                | "POLICY"
        ) {
            return Err(invalid());
        }
        if matches!(kind.as_str(), "FUNCTION" | "PROCEDURE") {
            return self.routine_ddl_of(&kind, name, full);
        }
        let parts = parse_name(name).unwrap_or_default();
        let missing = |what: &str| does_not_exist(what, name);
        match kind.as_str() {
            "DATABASE" => match parts.as_slice() {
                [database] => self.database_ddl(database, full),
                _ => Err(missing("Database")),
            },
            "SCHEMA" => {
                let (database, schema) = match parts.as_slice() {
                    [s] => (self.current_database("GET_DDL")?, s.clone()),
                    [d, s] => (d.clone(), s.clone()),
                    _ => return Err(missing("Schema")),
                };
                self.schema_ddl(&database, &schema, full)
            }
            _ => {
                if parts.is_empty() || parts.len() > 3 {
                    return Err(missing("Object"));
                }
                let (d, s, n) =
                    self.resolve_table(&snowmock_sql::ObjName(parts.clone()), "GET_DDL")?;
                let at = (d.as_str(), s.as_str(), n.as_str());
                let shown = format!("{d}.{s}.{n}");
                if let Some(text) = self.object_ddl(&kind, at, full)? {
                    return Ok(text);
                }
                // Either word finds a table or a view.
                if let Some(table) = self.store.table(&d, &s, &n)? {
                    self.table_ddl(&table, full)
                } else if let Some(view) = self.object_of("VIEW", at)? {
                    self.view_ddl(&view, full)
                } else if kind == "VIEW" {
                    Err(does_not_exist("View", &shown))
                } else {
                    Err(does_not_exist("Table", &shown))
                }
            }
        }
    }

    /// The kind of the policy at a name. On Snowflake a masking policy and a row
    /// access policy can't have the same one (recorded 2026-12-30).
    fn policy_kind(&self, at: (&str, &str, &str)) -> SfResult<&'static str> {
        let mut found = Vec::new();
        for ty in OBJECT_TYPES {
            let policy = ty.scope == Scope::Schema && ty.name.ends_with(" POLICY");
            if policy && self.object_of(ty.storage_name(), at)?.is_some() {
                found.push(ty.name);
            }
        }
        match found[..] {
            [] => Ok(typed::POLICIES[0]),
            [kind] if typed::POLICIES.contains(&kind) => Ok(kind),
            [kind] => Err(SfError::not_supported(format!("GET_DDL of a {kind}"))),
            _ => Err(shared_name()),
        }
    }

    /// The text of an object that is kept as such; `None` for a `kind` that is
    /// not one of those.
    fn object_ddl(
        &self,
        kind: &str,
        at: (&str, &str, &str),
        full: bool,
    ) -> SfResult<Option<String>> {
        type Write = fn(&CatalogObject, bool) -> SfResult<String>;
        let (stored, called, write): (_, _, Write) = match kind {
            "SEQUENCE" => ("SEQUENCE", "Sequence", |o, full| Ok(sequence_ddl(o, full))),
            "FILE_FORMAT" => ("FILE FORMAT", "File format", file_format_ddl),
            "STREAM" => ("STREAM", "Stream", stream_ddl),
            "TASK" => ("TASK", "Task", task_ddl),
            "PIPE" => ("PIPE", "Pipe", pipe_ddl),
            "TAG" => ("TAG", "Tag", tag_ddl),
            "POLICY" => (self.policy_kind(at)?, "Policy", policy_ddl),
            _ => return Ok(None),
        };
        let (database, schema, name) = at;
        let missing = || does_not_exist(called, &format!("{database}.{schema}.{name}"));
        let object = self.object_of(stored, at)?.ok_or_else(missing)?;
        write(&object, full).map(Some)
    }

    fn object_of(
        &self,
        kind: &str,
        (database, schema, name): (&str, &str, &str),
    ) -> SfResult<Option<CatalogObject>> {
        self.store.object(&ObjectKey {
            kind: kind.to_string(),
            database: Some(database.to_string()),
            schema: Some(schema.to_string()),
            name: name.to_string(),
            signature: String::new(),
        })
    }

    fn database_ddl(&mut self, name: &str, full: bool) -> SfResult<String> {
        let Some(database) = self.store.database(name)? else {
            return Err(does_not_exist("Database", name));
        };
        for ty in OBJECT_TYPES.iter().filter(|t| t.scope == Scope::Database) {
            if !self
                .store
                .objects(ty.storage_name(), Some(name), None)?
                .is_empty()
            {
                return Err(SfError::not_supported(format!(
                    "GET_DDL of a database with a {}",
                    ty.name
                )));
            }
        }
        let transient = if database.transient { "transient " } else { "" };
        let comment = comment_after(database.comment.as_deref(), " ");
        let header = format!(
            "create or replace {transient}database {}{comment};\n\n",
            ident(name)
        );
        let mut schemas = Vec::new();
        for schema in self.store.schemas(Some(name))? {
            schemas.push(self.schema_ddl(name, &schema.name, full)?);
        }
        Ok(header + &schemas.join("\n"))
    }

    /// Its tags, sequences, tables, views, file formats, functions, procedures,
    /// streams, pipes, tasks and policies, each by name, the temporary tables before
    /// the others and the policies of both kinds together. A stage is no part of it.
    fn schema_ddl(&mut self, database: &str, name: &str, full: bool) -> SfResult<String> {
        let shown = format!("{database}.{name}");
        let Some(schema) = self.store.schema(database, name)? else {
            return Err(does_not_exist("Schema", &shown));
        };
        for ty in OBJECT_TYPES.iter().filter(|t| t.scope == Scope::Schema) {
            let stored = ty.storage_name();
            if WRITTEN.contains(&stored) || stored == "STAGE" {
                continue;
            }
            let found = self.store.objects(stored, Some(database), Some(name))?;
            if !found.is_empty() {
                return Err(SfError::not_supported(format!(
                    "GET_DDL of a schema with a {}",
                    ty.name
                )));
            }
        }
        let transient = if schema.transient { "transient " } else { "" };
        let comment = comment_after(schema.comment.as_deref(), " ");
        let written = if full {
            names(&[database, name])
        } else {
            ident(name)
        };
        let mut out = format!("create or replace {transient}schema {written}{comment};\n");
        let mut tags = self.store.objects("TAG", Some(database), Some(name))?;
        tags.sort_by(|a, b| a.key.name.cmp(&b.key.name));
        for tag in &tags {
            out.push('\n');
            out.push_str(&tag_ddl(tag, full)?);
        }
        let mut sequences = self.store.objects("SEQUENCE", Some(database), Some(name))?;
        sequences.sort_by(|a, b| a.key.name.cmp(&b.key.name));
        for sequence in &sequences {
            out.push('\n');
            out.push_str(&sequence_ddl(sequence, full));
        }
        let mut tables = self.store.tables(Some(database), Some(name))?;
        tables.sort_by(|a, b| {
            let key = |t: &Table| (t.kind != TableKind::Temporary, t.name.clone());
            key(a).cmp(&key(b))
        });
        for table in &tables {
            out.push('\n');
            out.push_str(&self.table_ddl(table, full)?);
        }
        let mut views = self.store.objects("VIEW", Some(database), Some(name))?;
        // What temporary views hide comes after them, as on Snowflake: run
        // again, the text leaves the permanent view.
        let hidden = self.store.hidden_objects("VIEW", database)?.into_iter();
        views.extend(hidden.filter(|view| view.key.schema.as_deref() == Some(name)));
        views.sort_by(|a, b| a.key.name.cmp(&b.key.name));
        for view in &views {
            out.push('\n');
            out.push_str(&self.view_ddl(view, full)?);
        }
        let mut formats = self
            .store
            .objects("FILE FORMAT", Some(database), Some(name))?;
        formats.sort_by(|a, b| a.key.name.cmp(&b.key.name));
        for format in &formats {
            // Where a temporary one goes isn't recorded.
            if is_temporary("FILE FORMAT", &format.properties) {
                return Err(SfError::not_supported(
                    "GET_DDL of a schema with a TEMPORARY file format",
                ));
            }
            out.push('\n');
            out.push_str(&file_format_ddl(format, full)?);
        }
        // Those that are written by name; overloads by their argument types.
        for kind in ["FUNCTION", "PROCEDURE", "STREAM", "PIPE", "TASK"] {
            let mut objects = self.store.objects(kind, Some(database), Some(name))?;
            objects.sort_by(|a, b| {
                let key = |o: &CatalogObject| (o.key.name.clone(), o.key.signature.clone());
                key(a).cmp(&key(b))
            });
            for object in &objects {
                let ddl = match kind {
                    "STREAM" => stream_ddl(object, full)?,
                    "PIPE" => pipe_ddl(object, full)?,
                    "TASK" => task_ddl(object, full)?,
                    _ => routine_ddl(object, full)?,
                };
                out.push('\n');
                out.push_str(&ddl);
            }
        }
        let mut policies = Vec::new();
        for kind in typed::POLICIES {
            policies.extend(self.store.objects(kind, Some(database), Some(name))?);
        }
        policies.sort_by(|a, b| a.key.name.cmp(&b.key.name));
        if policies.windows(2).any(|p| p[0].key.name == p[1].key.name) {
            return Err(shared_name());
        }
        for policy in &policies {
            out.push('\n');
            out.push_str(&policy_ddl(policy, full)?);
        }
        Ok(out)
    }

    fn table_ddl(&self, table: &Table, full: bool) -> SfResult<String> {
        // A permanent table of a transient schema is transient on Snowflake.
        let transient = table.kind == TableKind::Permanent
            && self
                .store
                .schema(&table.database, &table.schema)?
                .is_some_and(|s| s.transient);
        let kind = match table.kind {
            _ if transient => "TRANSIENT ",
            TableKind::Permanent => "",
            TableKind::Transient => "TRANSIENT ",
            TableKind::Temporary => "TEMPORARY ",
        };
        let name = if full {
            names(&[&table.database, &table.schema, &table.name])
        } else {
            ident(&table.name)
        };
        let cluster = table.settings.cluster_by.as_deref().map(|key| {
            // The word that snowmock added itself isn't written.
            let added = !table.settings.linear_written;
            let listed = key
                .get(..6)
                .filter(|w| added && w.eq_ignore_ascii_case("LINEAR"));
            format!(" cluster by {}", &key[listed.map_or(0, str::len)..])
        });
        let mut lines: Vec<String> = table.columns.iter().map(column_ddl).collect();
        // A foreign key goes with what it referred to (recorded). The catalog
        // keeps it, so that `UNDROP` can bring it back.
        let mut keys = Vec::with_capacity(table.constraints.len());
        for key in &table.constraints {
            if is_alive(self.store, key)? {
                keys.push(key);
            }
        }
        for kind in [0, 1, 2] {
            for &key in &keys {
                if rank(key) == kind {
                    lines.push(key_ddl(key));
                }
            }
        }
        let comment = table
            .comment
            .as_deref()
            .filter(|c| !c.is_empty())
            .map(|c| format!("COMMENT={}\n", quoted_comment(c)));
        let cluster = cluster.unwrap_or_else(|| " ".to_string());
        Ok(format!(
            "create or replace {kind}TABLE {name}{cluster}(\n\t{}\n){};",
            lines.join(",\n\t"),
            comment.unwrap_or_default()
        ))
    }

    fn view_ddl(&mut self, view: &CatalogObject, full: bool) -> SfResult<String> {
        let (Some(database), Some(schema)) = (&view.key.database, &view.key.schema) else {
            return Err(SfError::internal("view without a schema"));
        };
        // Recorded: that a view is temporary isn't written.
        let modifiers = view.properties.get("MODIFIERS").map_or("", String::as_str);
        let modifiers: Vec<&str> = modifiers
            .split(' ')
            .filter(|word| !makes_temporary("VIEW", word) && !["LOCAL", "GLOBAL"].contains(word))
            .collect();
        let secure = match modifiers.join(" ").as_str() {
            "" => "",
            "SECURE" => "secure ",
            other => {
                return Err(SfError::not_supported(format!("GET_DDL of a {other} view")));
            }
        };
        let tail = view
            .properties
            .get(typed::TEXT)
            .and_then(|text| view_tail(text))
            .ok_or_else(|| SfError::not_supported("GET_DDL of this view"))?;
        let definition = view.definition.as_deref().unwrap_or_default();
        // `ALTER VIEW` keeps the columns' comments apart from the definition.
        let comments = match typed::view_columns(view)? {
            Some(kept) => kept.into_iter().map(|c| c.comment).collect(),
            None => snowmock_sql::view_comments(definition)?,
        };
        let mut columns = snowmock_sql::view_definition(definition)?.columns;
        if columns.is_empty() {
            let query = format!(
                "select * from {}",
                quoted(&[database, schema, &view.key.name])
            );
            let described = self.describe(snowmock_sql::compile(&query)?)?;
            columns = described.columns.into_iter().map(|c| c.name).collect();
        }
        let columns: Vec<String> = columns
            .iter()
            .enumerate()
            .map(|(i, column)| {
                let comment = comments.get(i).and_then(Option::as_deref);
                match comment.filter(|c| !c.is_empty()) {
                    Some(c) => format!("{} COMMENT {}", ident(column), quoted_comment(c)),
                    None => ident(column),
                }
            })
            .collect();
        let name = if full {
            names(&[database, schema, &view.key.name])
        } else {
            ident(&view.key.name)
        };
        let comment = view
            .comment
            .clone()
            .or_else(|| snowmock_sql::view_head_comment(definition));
        let comment = comment
            .filter(|c| !c.is_empty())
            .map(|c| format!(" COMMENT={}\n", quoted_comment(&c)))
            .unwrap_or_default();
        Ok(format!(
            "create or replace {secure}view {name}(\n\t{}\n){comment} as{tail}",
            columns.join(",\n\t")
        ))
    }
}

/// A full name with every part in quotes.
pub(crate) fn quoted(parts: &[&str]) -> String {
    let parts: Vec<String> = parts
        .iter()
        .map(|p| format!("\"{}\"", p.replace('"', "\"\"")))
        .collect();
    parts.join(".")
}

fn comment_after(comment: Option<&str>, before: &str) -> String {
    comment
        .filter(|c| !c.is_empty())
        .map(|c| format!("{before}COMMENT={}", quoted_comment(c)))
        .unwrap_or_default()
}

fn column_ddl(column: &ColumnDef) -> String {
    let mut out = format!("{} {}", ident(&column.name), column.ty);
    if !column.nullable {
        out.push_str(" NOT NULL");
    }
    if let Some(identity) = &column.identity {
        let order = if identity.order == Some(true) {
            "order"
        } else {
            "noorder"
        };
        let _ = write!(
            out,
            " autoincrement start {} increment {} {order}",
            identity.start, identity.increment
        );
    } else if let Some(default) = &column.default {
        let default = ddl_default(default);
        if !default.eq_ignore_ascii_case("NULL") {
            let _ = write!(out, " DEFAULT {default}");
        }
    }
    if let Some(comment) = column.comment.as_deref().filter(|c| !c.is_empty()) {
        let _ = write!(out, " COMMENT {}", quoted_comment(comment));
    }
    out
}

/// Unique keys come first, then the primary key, then foreign keys.
fn rank(key: &Constraint) -> u8 {
    match key.kind {
        ConstraintKind::Unique => 0,
        ConstraintKind::PrimaryKey => 1,
        ConstraintKind::ForeignKey { .. } => 2,
    }
}

fn key_ddl(key: &Constraint) -> String {
    let list = |columns: &[String], between: &str| {
        let columns: Vec<String> = columns.iter().map(|c| ident(c)).collect();
        columns.join(between)
    };
    let mut out = String::new();
    if !key.name.starts_with(SYSTEM_NAME) {
        let _ = write!(out, "constraint {} ", ident(&key.name));
    }
    let own = list(&key.columns, ", ");
    match &key.kind {
        ConstraintKind::Unique => {
            let _ = write!(out, "unique ({own})");
        }
        ConstraintKind::PrimaryKey => {
            let _ = write!(out, "primary key ({own})");
        }
        ConstraintKind::ForeignKey { table, columns, .. } => {
            let [d, s, t] = table;
            let _ = write!(
                out,
                "foreign key ({own}) references {}({})",
                names(&[d, s, t]),
                list(columns, ",")
            );
        }
    }
    if key.rely {
        out.push_str(" rely ");
    }
    out
}

fn sequence_ddl(sequence: &CatalogObject, full: bool) -> String {
    let key = &sequence.key;
    let name = match (full, &key.database, &key.schema) {
        (true, Some(d), Some(s)) => names(&[d, s, &key.name]),
        _ => ident(&key.name),
    };
    let property = |name: &str, unset: &str| {
        sequence
            .properties
            .get(name)
            .map_or_else(|| unset.to_string(), Clone::clone)
    };
    let order = if property("ORDER", "FALSE") == "TRUE" {
        "order"
    } else {
        "noorder"
    };
    format!(
        "create or replace sequence {name} start with {} increment by {} {order};",
        property("START", "1"),
        property("INCREMENT", "1")
    )
}

/// How the value of an option of a file format is written, and when it is
/// left out.
#[derive(Clone, Copy)]
enum Written {
    /// A string, left out when it is exactly the default: `'auto'` is written
    /// where `AUTO` is the default, as recorded.
    Text(&'static str),
    /// A string that is always written.
    Given,
    /// A string whose `NONE` is a keyword, in any case.
    Keyword,
    /// A word or a number, left out when it is the default.
    Word(&'static str),
    /// `TRUE` or `FALSE`, left out when it is the default.
    Bool(&'static str),
    /// A list of strings, left out when it is the default.
    List(&'static str),
    /// A list of strings that is written also when there is none, `()`.
    NullIf,
}

/// The options of a `CSV` file format in the order Snowflake writes them.
const CSV: &[(&str, Written)] = &[
    ("RECORD_DELIMITER", Written::Text("\n")),
    ("FIELD_DELIMITER", Written::Text(",")),
    ("FILE_EXTENSION", Written::Given),
    ("SKIP_HEADER", Written::Word("0")),
    ("PARSE_HEADER", Written::Bool("FALSE")),
    ("DATE_FORMAT", Written::Text("AUTO")),
    ("TIME_FORMAT", Written::Text("AUTO")),
    ("TIMESTAMP_FORMAT", Written::Text("AUTO")),
    ("BINARY_FORMAT", Written::Text("HEX")),
    ("ESCAPE", Written::Keyword),
    ("ESCAPE_UNENCLOSED_FIELD", Written::Text("\\")),
    ("TRIM_SPACE", Written::Bool("FALSE")),
    ("FIELD_OPTIONALLY_ENCLOSED_BY", Written::Keyword),
    ("NULL_IF", Written::List("('\\\\N')")),
    ("COMPRESSION", Written::Word("AUTO")),
    ("ERROR_ON_COLUMN_COUNT_MISMATCH", Written::Bool("TRUE")),
    ("SKIP_BLANK_LINES", Written::Bool("FALSE")),
    ("REPLACE_INVALID_CHARACTERS", Written::Bool("FALSE")),
    ("EMPTY_FIELD_AS_NULL", Written::Bool("TRUE")),
    ("SKIP_BYTE_ORDER_MARK", Written::Bool("TRUE")),
    ("ENCODING", Written::Text("UTF8")),
    ("MULTI_LINE", Written::Bool("TRUE")),
];

const JSON: &[(&str, Written)] = &[
    ("FILE_EXTENSION", Written::Given),
    ("DATE_FORMAT", Written::Text("AUTO")),
    ("TIME_FORMAT", Written::Text("AUTO")),
    ("TIMESTAMP_FORMAT", Written::Text("AUTO")),
    ("BINARY_FORMAT", Written::Text("HEX")),
    ("TRIM_SPACE", Written::Bool("FALSE")),
    ("NULL_IF", Written::NullIf),
    ("COMPRESSION", Written::Word("AUTO")),
    ("ENABLE_OCTAL", Written::Bool("FALSE")),
    ("ALLOW_DUPLICATE", Written::Bool("FALSE")),
    ("STRIP_OUTER_ARRAY", Written::Bool("FALSE")),
    ("STRIP_NULL_VALUES", Written::Bool("FALSE")),
    ("REPLACE_INVALID_CHARACTERS", Written::Bool("FALSE")),
    ("IGNORE_UTF8_ERRORS", Written::Bool("FALSE")),
    ("SKIP_BYTE_ORDER_MARK", Written::Bool("TRUE")),
    ("MULTI_LINE", Written::Bool("TRUE")),
];

const AVRO: &[(&str, Written)] = &[
    ("TRIM_SPACE", Written::Bool("FALSE")),
    ("NULL_IF", Written::NullIf),
    ("COMPRESSION", Written::Word("AUTO")),
    ("REPLACE_INVALID_CHARACTERS", Written::Bool("FALSE")),
];

const ORC: &[(&str, Written)] = &[
    ("TRIM_SPACE", Written::Bool("FALSE")),
    ("NULL_IF", Written::NullIf),
    ("REPLACE_INVALID_CHARACTERS", Written::Bool("FALSE")),
];

const PARQUET: &[(&str, Written)] = &[
    ("TRIM_SPACE", Written::Bool("FALSE")),
    ("NULL_IF", Written::NullIf),
    ("COMPRESSION", Written::Word("AUTO")),
    ("BINARY_AS_TEXT", Written::Bool("TRUE")),
    ("REPLACE_INVALID_CHARACTERS", Written::Bool("FALSE")),
    ("USE_LOGICAL_TYPE", Written::Bool("FALSE")),
    ("USE_VECTORIZED_SCANNER", Written::Bool("FALSE")),
];

const XML: &[(&str, Written)] = &[
    ("COMPRESSION", Written::Word("AUTO")),
    ("IGNORE_UTF8_ERRORS", Written::Bool("FALSE")),
    ("PRESERVE_SPACE", Written::Bool("FALSE")),
    ("STRIP_OUTER_ELEMENT", Written::Bool("FALSE")),
    ("DISABLE_SNOWFLAKE_DATA", Written::Bool("FALSE")),
    ("DISABLE_AUTO_CONVERT", Written::Bool("FALSE")),
    ("REPLACE_INVALID_CHARACTERS", Written::Bool("FALSE")),
    ("SKIP_BYTE_ORDER_MARK", Written::Bool("TRUE")),
];

/// A list of strings as the catalog keeps it, `('a', 'b')`, with the strings
/// as `GET_DDL` writes them. `None` when a quote inside one makes it unclear.
pub(crate) fn list(stored: &str) -> Option<String> {
    let mut rest = stored.trim().strip_prefix('(')?.trim_start();
    let mut items = Vec::new();
    while rest != ")" {
        let (item, after) = rest.strip_prefix('\'')?.split_once('\'')?;
        items.push(quoted_comment(item));
        rest = after.trim_start();
        match rest.strip_prefix(',') {
            Some(next) => rest = next.trim_start(),
            None if rest == ")" => {}
            None => return None,
        }
    }
    Some(format!("({})", items.join(", ")))
}

fn file_format_ddl(format: &CatalogObject, full: bool) -> SfResult<String> {
    let key = &format.key;
    let name = match (full, &key.database, &key.schema) {
        (true, Some(d), Some(s)) => names(&[d, s, &key.name]),
        _ => ident(&key.name),
    };
    let refused = |what: &str| {
        Err(SfError::not_supported(format!(
            "GET_DDL of a file format with {what}"
        )))
    };
    let temporary = match format.properties.get("MODIFIERS").map(String::as_str) {
        None => "",
        Some("TEMPORARY" | "TEMP") => "TEMPORARY ",
        Some(other) => return refused(other),
    };
    let stored = format.properties.get("TYPE");
    let kind = stored.map_or_else(|| "CSV".to_string(), |t| t.to_ascii_uppercase());
    let mut out = format!("CREATE OR REPLACE {temporary}FILE FORMAT {name}\n");
    let options = match kind.as_str() {
        "CSV" => CSV,
        "JSON" => JSON,
        "AVRO" => AVRO,
        "ORC" => ORC,
        "PARQUET" => PARQUET,
        "XML" => XML,
        other => return refused(&format!("TYPE = {other}")),
    };
    // `CSV` is the default, left out when it is written so.
    if let Some(stored) = stored.filter(|t| *t != "CSV") {
        let _ = writeln!(out, "\tTYPE = {stored}");
    }
    let unknown = format.properties.keys().find(|k| {
        *k != "TYPE"
            && *k != "MODIFIERS"
            && !k.starts_with("snowmock.")
            && !options.iter().any(|(n, _)| n == k)
    });
    if let Some(unknown) = unknown {
        return refused(unknown);
    }
    for (option, written) in options {
        let value = match (format.properties.get(*option), written) {
            (Some(value), _) => value.as_str(),
            (None, Written::NullIf) => "()",
            (None, _) => continue,
        };
        let value = match *written {
            Written::Text(unset) if value == unset => continue,
            Written::Keyword if value.eq_ignore_ascii_case("NONE") => continue,
            Written::Text(_) | Written::Given | Written::Keyword => {
                quoted_comment(value).replace('"', "\\\"")
            }
            Written::Word(unset) if value == unset => continue,
            Written::Word(_) => value.to_string(),
            Written::Bool(unset) if value.eq_ignore_ascii_case(unset) => continue,
            Written::Bool(_) => value.to_ascii_uppercase(),
            Written::List(unset) if list(value).as_deref() == Some(unset) => continue,
            Written::List(_) | Written::NullIf => match list(value) {
                Some(items) => items,
                None => return refused(&format!("a quote in {option}")),
            },
        };
        let _ = writeln!(out, "\t{option} = {value}");
    }
    if let Some(comment) = format.comment.as_deref().filter(|c| !c.is_empty()) {
        let _ = writeln!(out, "COMMENT={}", quoted_comment(comment));
    }
    out.push(';');
    Ok(out)
}
