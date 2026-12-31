//! The rows of `INFORMATION_SCHEMA` views.
//!
//! Every Snowflake database has a read-only schema `INFORMATION_SCHEMA` whose
//! views describe the database's objects in SQL: the same metadata the `SHOW`
//! commands list, as rows that a query can filter, join and sort. Snowflake
//! answers them from the metadata store of its cloud services layer, and so
//! does snowmock: [`rows`] computes a view's rows for one database from the
//! [`MetadataStore`] each time a statement reads it. The service hands them to
//! the engine as a table (`snowmock-exec`, `held.rs`).
//!
//! The columns are Snowflake's, in its order (`columns.rs`). A column that snowmock has no
//! value for is NULL; `docs/internals/information-schema.md` lists them.

mod columns;

use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use std::collections::BTreeMap;

use crate::constraint::{Constraint, ConstraintKind, is_alive};
use crate::{
    CatalogObject, ColumnDef, MetadataStore, PartitionMeta, Schema, Table, TableKind, retention,
    routine,
};

/// The schema's name in every database.
pub const SCHEMA: &str = "INFORMATION_SCHEMA";

/// One column of a view (`columns.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewColumn {
    /// The column's name.
    pub name: &'static str,
    /// Its type in the result of a query.
    pub ty: SfType,
    /// Whether the result of a query says that it can be NULL.
    pub nullable: bool,
    /// The type it is declared with, which `COLUMNS` and `DESCRIBE VIEW` show.
    pub declared: SfType,
    /// Whether it is declared without `NOT NULL`.
    pub declared_nullable: bool,
}

/// A view that snowmock answers.
#[derive(Debug, PartialEq, Eq)]
pub struct View {
    /// The view's name.
    pub name: &'static str,
    /// Snowflake's reference page for it.
    pub docs: &'static str,
    /// Its columns, in Snowflake's order.
    pub columns: &'static [ViewColumn],
}

/// The views that can be queried.
pub const VIEWS: &[View] = &[
    View {
        name: "INFORMATION_SCHEMA_CATALOG_NAME",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/information_schema_catalog_name",
        columns: columns::INFORMATION_SCHEMA_CATALOG_NAME,
    },
    View {
        name: "PROCEDURES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/procedures",
        columns: columns::PROCEDURES,
    },
    View {
        name: "REFERENTIAL_CONSTRAINTS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/referential_constraints",
        columns: columns::REFERENTIAL_CONSTRAINTS,
    },
    View {
        name: "TABLE_CONSTRAINTS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/table_constraints",
        columns: columns::TABLE_CONSTRAINTS,
    },
    View {
        name: "APPLICABLE_ROLES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/applicable_roles",
        columns: columns::APPLICABLE_ROLES,
    },
    View {
        name: "ENABLED_ROLES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/enabled_roles",
        columns: columns::ENABLED_ROLES,
    },
    View {
        name: "DATABASES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/databases",
        columns: columns::DATABASES,
    },
    View {
        name: "FILE_FORMATS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/file_formats",
        columns: columns::FILE_FORMATS,
    },
    View {
        name: "FUNCTIONS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/functions",
        columns: columns::FUNCTIONS,
    },
    View {
        name: "SEQUENCES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/sequences",
        columns: columns::SEQUENCES,
    },
    View {
        name: "STAGES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/stages",
        columns: columns::STAGES,
    },
    View {
        name: "COLUMNS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/columns",
        columns: columns::COLUMNS,
    },
    View {
        name: "SCHEMATA",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/schemata",
        columns: columns::SCHEMATA,
    },
    View {
        name: "TABLES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/tables",
        columns: columns::TABLES,
    },
    View {
        name: "VIEWS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/views",
        columns: columns::VIEWS,
    },
];

/// The other views Snowflake has
/// (<https://docs.snowflake.com/en/sql-reference/info-schema>). A query over
/// one of them fails as not supported, not as a name that doesn't exist.
const NOT_YET: &[&str] = &[
    "APPLICATION_CONFIGURATIONS",
    "APPLICATION_SPECIFICATIONS",
    "CHECK_CONSTRAINTS",
    "CLASS_INSTANCE_FUNCTIONS",
    "CLASS_INSTANCE_PROCEDURES",
    "CLASS_INSTANCES",
    "CLASSES",
    "CORTEX_SEARCH_SERVICE",
    "CORTEX_SEARCH_SERVICE_SCORING_PROFILES",
    "CURRENT_PACKAGES_POLICY",
    "ELEMENT_TYPES",
    "EVENT_TABLES",
    "EXTERNAL_TABLES",
    "FIELDS",
    "FUNCTION_INVERSES",
    "HYBRID_TABLES",
    "INDEXES",
    "INDEX_COLUMNS",
    "LISTINGS",
    "LOAD_HISTORY",
    "MODEL_VERSIONS",
    "OBJECT_PRIVILEGES",
    "PACKAGES",
    "PIPES",
    "REPLICATION_DATABASES",
    "REPLICATION_GROUPS",
    "SEMANTIC_DIMENSIONS",
    "SEMANTIC_FACTS",
    "SEMANTIC_METRICS",
    "SEMANTIC_RELATIONSHIPS",
    "SEMANTIC_TABLES",
    "SEMANTIC_VIEW",
    "SEMANTIC_VIEW_IMPORTS",
    "SERVICES",
    "SHARES",
    "TABLE_PRIVILEGES",
    "TABLE_STORAGE_METRICS",
    "TYPES",
    "USAGE_PRIVILEGES",
];

/// The view named `name` (canonical), if snowmock answers it.
#[must_use]
pub fn view(name: &str) -> Option<&'static View> {
    VIEWS.iter().find(|v| v.name == name)
}

/// Whether `name` is a view of Snowflake's that snowmock doesn't answer yet.
#[must_use]
pub fn is_planned(name: &str) -> bool {
    NOT_YET.contains(&name)
}

/// A row that starts as all NULL and is filled by column name.
struct Row {
    columns: &'static [ViewColumn],
    values: Vec<Value>,
}

impl Row {
    fn new(columns: &'static [ViewColumn]) -> Self {
        Self {
            columns,
            values: vec![Value::Null; columns.len()],
        }
    }

    /// Sets column `name`. A name the view doesn't have is a bug here, which
    /// the tests of this module find: nothing is set.
    fn set(mut self, name: &str, value: Value) -> Self {
        let at = self.columns.iter().position(|c| c.name == name);
        debug_assert!(at.is_some(), "no column {name}");
        if let Some(at) = at {
            self.values[at] = value;
        }
        self
    }

    fn text(self, name: &str, value: &str) -> Self {
        self.set(name, Value::text(value))
    }

    fn optional(self, name: &str, value: Option<&str>) -> Self {
        self.set(name, value.map_or(Value::Null, Value::text))
    }

    /// A comment: NULL when there is none. An empty one stays (recorded 2026-12-26).
    fn comment(self, comment: Option<&str>) -> Self {
        self.optional("COMMENT", comment)
    }

    fn at(self, name: &str, at: Timestamp) -> Self {
        self.set(name, Value::timestamp_ltz(at))
    }

    /// `REPLICABLE_WITH_FAILOVER_GROUPS`: there are none here.
    fn not_replicated(self) -> Self {
        self.text("REPLICABLE_WITH_FAILOVER_GROUPS", "UNSET")
    }

    /// `NO` in each of the columns `names`.
    fn no(self, names: &[&str]) -> Self {
        names.iter().fold(self, |row, name| row.yes_no(name, false))
    }

    fn yes_no(self, name: &str, yes: bool) -> Self {
        self.text(name, if yes { "YES" } else { "NO" })
    }

    fn count(self, name: &str, n: impl Into<i128>) -> Self {
        self.set(
            name,
            Value::Number {
                unscaled: n.into(),
                scale: 0,
            },
        )
    }
}

/// The rows of `view` in `database`: one for each object of the database,
/// ordered by schema and name (Snowflake promises no order). The rows of
/// `APPLICABLE_ROLES` and `ENABLED_ROLES` depend on the session, which knows
/// them.
///
/// # Errors
/// Metadata store failures.
pub fn rows(store: &dyn MetadataStore, database: &str, view: &View) -> SfResult<Vec<Vec<Value>>> {
    let rows = match view.name {
        "SCHEMATA" => schemata(store, database)?,
        "TABLES" => tables(store, database)?,
        "VIEWS" => views(store, database)?,
        "COLUMNS" => columns(store, database)?,
        "DATABASES" => databases(store)?,
        "SEQUENCES" => sequences(store, database)?,
        "STAGES" => stages(store, database)?,
        "FILE_FORMATS" => file_formats(store, database)?,
        "FUNCTIONS" => functions(store, database)?,
        "PROCEDURES" => procedures(store, database)?,
        "TABLE_CONSTRAINTS" => table_constraints(store, database)?,
        "REFERENTIAL_CONSTRAINTS" => referential_constraints(store, database)?,
        "INFORMATION_SCHEMA_CATALOG_NAME" => {
            vec![Row::new(columns::INFORMATION_SCHEMA_CATALOG_NAME).text("CATALOG_NAME", database)]
        }
        other => {
            return Err(SfError::internal(format!(
                "no rows for the view {SCHEMA}.{other}"
            )));
        }
    };
    Ok(rows.into_iter().map(|row| row.values).collect())
}

/// When an object was last changed.
fn altered_on(o: &CatalogObject) -> Timestamp {
    o.properties
        .get(crate::typed::UPDATED_ON)
        .and_then(|at| at.parse().ok())
        .map_or(o.created_on, Timestamp::from_micros)
}

/// Every database of the account, whichever database's view is read.
fn databases(store: &dyn MetadataStore) -> SfResult<Vec<Row>> {
    Ok(store
        .databases()?
        .iter()
        .map(|d| {
            Row::new(columns::DATABASES)
                .text("DATABASE_NAME", &d.name)
                .text("DATABASE_OWNER", &d.owner)
                .yes_no("IS_TRANSIENT", d.transient)
                .comment(d.comment.as_deref())
                .at("CREATED", d.created_on)
                // When it was made: a change of it is not kept.
                .at("LAST_ALTERED", d.created_on)
                .count("RETENTION_TIME", i128::from(retention::of_database(d)))
                // The only kind of database here, owned by a role.
                .text("TYPE", "STANDARD")
                .not_replicated()
                .text("OWNER_ROLE_TYPE", "ROLE")
        })
        .collect())
}

/// A row for the schema-level object `o` with its database, schema, name,
/// owner, times and comment in the columns that start with `prefix`.
fn object_row(columns: &'static [ViewColumn], prefix: &str, o: &CatalogObject) -> Row {
    Row::new(columns)
        .optional(&format!("{prefix}_CATALOG"), o.key.database.as_deref())
        .optional(&format!("{prefix}_SCHEMA"), o.key.schema.as_deref())
        .text(&format!("{prefix}_NAME"), &o.key.name)
        .text(&format!("{prefix}_OWNER"), &o.owner)
        .at("CREATED", o.created_on)
        .at("LAST_ALTERED", altered_on(o))
        .comment(o.comment.as_deref())
}

fn sequences(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    store
        .objects(crate::sequence::KIND, Some(database), None)?
        .iter()
        .map(|o| {
            let state = crate::sequence::state(o)?;
            Ok(object_row(columns::SEQUENCES, "SEQUENCE", o)
                // Not the type of `NEXTVAL`, which is NUMBER(19,0).
                .text("DATA_TYPE", "NUMBER")
                .count("NUMERIC_PRECISION", 38)
                .count("NUMERIC_PRECISION_RADIX", 10)
                .count("NUMERIC_SCALE", 0)
                .text("START_VALUE", &state.start.to_string())
                .text("MINIMUM_VALUE", &i64::MIN.to_string())
                .text("MAXIMUM_VALUE", &i64::MAX.to_string())
                .text("NEXT_VALUE", &state.next.to_string())
                .text("INCREMENT", &state.increment.to_string())
                .yes_no("CYCLE_OPTION", false)
                .yes_no("ORDERED", state.ordered))
        })
        .collect()
}

fn stages(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    Ok(store
        .objects("STAGE", Some(database), None)?
        .iter()
        .map(|o| {
            let url = o.properties.get("URL");
            let kind = if url.is_some() {
                "External Named"
            } else {
                "Internal Named"
            };
            let row = object_row(columns::STAGES, "STAGE", o)
                .optional("STAGE_URL", url.map(String::as_str))
                .text("STAGE_TYPE", kind);
            // NULL for a stage that was created without the option.
            match o.properties.get("DIRECTORY") {
                Some(option) => {
                    // `ENABLE = TRUE`: `AUTO_REFRESH` can be `TRUE` beside
                    // `ENABLE = FALSE`.
                    let option = without_comments(option).to_ascii_uppercase();
                    let words: Vec<&str> = option
                        .split(|c: char| c.is_whitespace() || "()=,'".contains(c))
                        .filter(|word| !word.is_empty())
                        .collect();
                    let enabled = words.windows(2).any(|pair| pair == ["ENABLE", "TRUE"]);
                    row.set("DIRECTORY_ENABLED", Value::Boolean(enabled))
                }
                None => row,
            }
        })
        .collect())
}

/// `text` with a blank in the place of each comment.
fn without_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let skipped = if let Some(body) = rest.strip_prefix("/*") {
            Some(body.find("*/").map_or("", |end| &body[end + 2..]))
        } else if rest.starts_with("--") || rest.starts_with("//") {
            Some(rest.find('\n').map_or("", |end| &rest[end..]))
        } else {
            None
        };
        if let Some(after) = skipped {
            out.push(' ');
            rest = after;
        } else {
            out.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }
    out
}

/// The options of a file format that have a column of their name, with what
/// Snowflake shows for one of type `kind` that was created without them;
/// NULL for an option that the type doesn't have (recorded 2026-12-25).
fn format_defaults(kind: &str) -> [(&'static str, Option<&'static str>); 14] {
    let csv = kind == "CSV";
    let times = csv || kind == "JSON";
    let when = |has: bool, value| has.then_some(value);
    [
        ("RECORD_DELIMITER", when(csv, "\n")),
        ("FIELD_DELIMITER", when(csv, ",")),
        ("SKIP_HEADER", when(csv, "0")),
        ("DATE_FORMAT", when(times, "AUTO")),
        ("TIME_FORMAT", when(times, "AUTO")),
        ("TIMESTAMP_FORMAT", when(times, "AUTO")),
        ("BINARY_FORMAT", when(times, "HEX")),
        ("ESCAPE", when(csv, "NONE")),
        ("ESCAPE_UNENCLOSED_FIELD", when(csv, "\\")),
        ("TRIM_SPACE", when(kind != "XML", "false")),
        ("FIELD_OPTIONALLY_ENCLOSED_BY", when(csv, "NONE")),
        // The text `\N` in a JSON array.
        (
            "NULL_IF",
            when(kind != "XML", if csv { r#"["\\N"]"# } else { "[]" }),
        ),
        ("COMPRESSION", when(kind != "ORC", "AUTO")),
        ("ERROR_ON_COLUMN_COUNT_MISMATCH", when(csv, "true")),
    ]
}

/// `('a', 'b')`, a list as it is stored, as the JSON array that Snowflake
/// shows. A text that is no such list stays as it is.
///
/// A quote inside a string is stored as it is, so one ends the string only
/// before a space, a comma or the end, as where `COPY` reads the options.
fn json_list(stored: &str) -> String {
    let items = || {
        let mut rest = stored.trim().strip_prefix('(')?.strip_suffix(')')?.trim();
        let mut items = Vec::new();
        while !rest.is_empty() {
            let text = rest.strip_prefix('\'')?;
            let end = text.match_indices('\'').map(|(at, _)| at).find(|at| {
                text[at + 1..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || c == ',')
            })?;
            items.push(&text[..end]);
            rest = text[end + 1..].trim_start();
            rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
        }
        serde_json::to_string(&items).ok()
    };
    items().unwrap_or_else(|| stored.to_string())
}

fn file_formats(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    Ok(store
        .objects("FILE FORMAT", Some(database), None)?
        .iter()
        .map(|o| {
            let option = |key: &str| o.properties.get(key).map(String::as_str);
            // A file format without a type is CSV.
            let kind = option("TYPE").unwrap_or("CSV").to_ascii_uppercase();
            let row =
                object_row(columns::FILE_FORMATS, "FILE_FORMAT", o).text("FILE_FORMAT_TYPE", &kind);
            format_defaults(&kind)
                .into_iter()
                .fold(row, |row, (key, default)| {
                    let value = option(key).or(default);
                    match (key, value) {
                        ("SKIP_HEADER", Some(lines)) => match lines.parse::<i128>() {
                            Ok(lines) => row.count(key, lines),
                            Err(_) => row,
                        },
                        ("NULL_IF", Some(list)) => row.text(key, &json_list(list)),
                        ("TRIM_SPACE" | "ERROR_ON_COLUMN_COUNT_MISMATCH", Some(flag)) => {
                            row.text(key, &flag.to_ascii_lowercase())
                        }
                        _ => row.optional(key, value),
                    }
                })
        })
        .collect())
}

/// What a function and a procedure have in common, in the columns that start
/// with `prefix`.
fn routine_row(columns: &'static [ViewColumn], prefix: &str, o: &CatalogObject) -> Row {
    let fact = |key: &str| o.properties.get(key).map(String::as_str);
    let signature = fact(routine::ARGUMENTS).unwrap_or(&o.key.signature);
    let returns = fact(routine::RETURNS);
    let row = object_row(columns, prefix, o)
        .text("ARGUMENT_SIGNATURE", signature)
        .optional("DATA_TYPE", returns)
        .text(
            &format!("{prefix}_LANGUAGE"),
            fact(routine::LANGUAGE).unwrap_or("SQL"),
        )
        .optional(&format!("{prefix}_DEFINITION"), fact(routine::BODY))
        .optional("RUNTIME_VERSION", fact(routine::RUNTIME_VERSION))
        .optional(
            "PACKAGES",
            fact(routine::PACKAGES).map(json_list).as_deref(),
        );
    match returns.and_then(|ty| ty.parse().ok()) {
        Some(ty) => size_columns(row, ty),
        None => row,
    }
}

fn functions(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    Ok(store
        .objects("FUNCTION", Some(database), None)?
        .iter()
        .map(|o| {
            let fact = |key: &str| o.properties.get(key).map(String::as_str);
            routine_row(columns::FUNCTIONS, "FUNCTION", o)
                .text(
                    "VOLATILITY",
                    fact(routine::VOLATILITY).unwrap_or("VOLATILE"),
                )
                .yes_no("IS_NULL_CALL", fact(routine::NULL_CALL) != Some("FALSE"))
                .yes_no("IS_SECURE", is_secure(o))
                .yes_no(
                    "IS_EXTERNAL",
                    o.subtype.as_deref() == Some("EXTERNAL FUNCTION"),
                )
                .optional("HANDLER", fact(routine::HANDLER))
                .yes_no("IS_MEMOIZABLE", fact(routine::MEMOIZABLE) == Some("TRUE"))
                .no(&["IS_DATA_METRIC", "IS_AGGREGATE"])
        })
        .collect())
}

fn procedures(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    Ok(store
        .objects("PROCEDURE", Some(database), None)?
        .iter()
        .map(|o| routine_row(columns::PROCEDURES, "PROCEDURE", o))
        .collect())
}

/// A row about the constraint `c` of `t`, with what both views have.
fn constraint_row(columns: &'static [ViewColumn], t: &Table, c: &Constraint) -> Row {
    Row::new(columns)
        .text("CONSTRAINT_CATALOG", &t.database)
        .text("CONSTRAINT_SCHEMA", &t.schema)
        .text("CONSTRAINT_NAME", &c.name)
        .at("CREATED", c.created_on())
        .at("LAST_ALTERED", c.created_on())
        .comment(c.comment.as_deref())
}

/// The tables of a database, also those that temporary ones hide, ordered by
/// schema and name.
fn all_tables(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Table>> {
    let mut tables = store.tables(Some(database), None)?;
    tables.extend(store.hidden_tables(database)?.into_iter().map(|(t, _)| t));
    tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    Ok(tables)
}

fn table_constraints(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    let mut rows = Vec::new();
    for t in all_tables(store, database)? {
        for c in &t.constraints {
            if !is_alive(store, c)? {
                continue;
            }
            let kind = match c.kind {
                ConstraintKind::PrimaryKey => "PRIMARY KEY",
                ConstraintKind::Unique => "UNIQUE",
                ConstraintKind::ForeignKey { .. } => "FOREIGN KEY",
            };
            rows.push(
                constraint_row(columns::TABLE_CONSTRAINTS, &t, c)
                    .text("TABLE_CATALOG", &t.database)
                    .text("TABLE_SCHEMA", &t.schema)
                    .text("TABLE_NAME", &t.name)
                    .text("CONSTRAINT_TYPE", kind)
                    .yes_no("INITIALLY_DEFERRED", true)
                    .yes_no("RELY", c.rely)
                    .no(&["IS_DEFERRABLE", "ENFORCED"]),
            );
        }
    }
    Ok(rows)
}

fn referential_constraints(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    let mut rows = Vec::new();
    for t in all_tables(store, database)? {
        for c in &t.constraints {
            let ConstraintKind::ForeignKey { table, key, .. } = &c.kind else {
                continue;
            };
            let [parent_database, parent_schema, _] = table;
            if !is_alive(store, c)? {
                continue;
            }
            rows.push(
                constraint_row(columns::REFERENTIAL_CONSTRAINTS, &t, c)
                    .text("UNIQUE_CONSTRAINT_CATALOG", parent_database)
                    .text("UNIQUE_CONSTRAINT_SCHEMA", parent_schema)
                    .text("UNIQUE_CONSTRAINT_NAME", key)
                    .text("MATCH_OPTION", "FULL")
                    .text("UPDATE_RULE", "NO ACTION")
                    .text("DELETE_RULE", "NO ACTION"),
            );
        }
    }
    Ok(rows)
}

fn schemata(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    let mut schemas = store.schemas(Some(database))?;
    let db = store.database(database)?;
    if let Some(db) = &db {
        schemas.push(crate::show::schema_of_views(db));
    }
    // The schema of the views has the default, whatever its database says.
    let retention_of = |s: &Schema| {
        if s.name == SCHEMA {
            retention::DEFAULT_DAYS
        } else {
            retention::of_schema(db.as_ref(), s)
        }
    };
    schemas.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(schemas
        .iter()
        .map(|s| {
            let row = Row::new(columns::SCHEMATA)
                .text("CATALOG_NAME", &s.database)
                .text("SCHEMA_NAME", &s.name)
                .yes_no("IS_TRANSIENT", s.transient)
                .yes_no("IS_MANAGED_ACCESS", false)
                .count("RETENTION_TIME", i128::from(retention_of(s)))
                .comment(s.comment.as_deref())
                .not_replicated();
            if s.name == SCHEMA {
                return row;
            }
            row.text("SCHEMA_OWNER", &s.owner)
                .at("CREATED", s.created_on)
                // No statement changes a schema here.
                .at("LAST_ALTERED", s.created_on)
                .text("OWNER_ROLE_TYPE", "ROLE")
        })
        .collect())
}

/// A row of `TABLES` with what every table and view has.
fn relation_row(database: &str, schema: &str, name: &str) -> Row {
    Row::new(columns::TABLES)
        .text("TABLE_CATALOG", database)
        .text("TABLE_SCHEMA", schema)
        .text("TABLE_NAME", name)
        .text("TABLE_TYPE", "VIEW")
        .yes_no("IS_INSERTABLE_INTO", true)
        .yes_no("IS_TYPED", true)
        .no(&[
            "AUTO_CLUSTERING_ON",
            "IS_TEMPORARY",
            // Iceberg, dynamic and hybrid tables are other object types here.
            "IS_ICEBERG",
            "IS_DYNAMIC",
            "IS_IMMUTABLE",
            "IS_HYBRID",
            "ROW_TIMESTAMP_ON",
            "ERROR_LOGGING",
            "IS_INTERACTIVE",
            "IS_CLUSTER_BY_AUTO",
        ])
}

fn table_row(t: &Table, days: u64, parts: &[PartitionMeta]) -> Row {
    let sum = |of: fn(&PartitionMeta) -> u64| parts.iter().map(|p| i128::from(of(p))).sum::<i128>();
    let temporary = t.kind == TableKind::Temporary;
    let changed = t.changed.as_ref();
    let row = relation_row(&t.database, &t.schema, &t.name)
        .text("TABLE_OWNER", &t.owner)
        .text(
            "TABLE_TYPE",
            if temporary {
                "LOCAL TEMPORARY"
            } else {
                "BASE TABLE"
            },
        )
        .count("ROW_COUNT", sum(|p| p.row_count))
        .count("BYTES", sum(|p| p.bytes))
        // Recorded: 0 for a temporary table, whatever SHOW TABLES says.
        .count(
            "RETENTION_TIME",
            if temporary { 0 } else { i128::from(days) },
        )
        .optional("CLUSTERING_KEY", t.settings.cluster_by.as_deref())
        .yes_no(
            "AUTO_CLUSTERING_ON",
            t.settings.cluster_by.is_some() && !t.settings.recluster_suspended,
        )
        .at("CREATED", t.created_on)
        .at(
            "LAST_ALTERED",
            changed.map_or(t.created_on, |c| c.altered_on),
        )
        .at("LAST_DDL", changed.map_or(t.created_on, |c| c.ddl_on))
        .optional("LAST_DDL_BY", changed.and_then(|c| c.ddl_by.as_deref()))
        .comment(t.comment.as_deref())
        .yes_no("IS_TEMPORARY", temporary);
    if temporary {
        row
    } else {
        row.yes_no("IS_TRANSIENT", t.kind == TableKind::Transient)
    }
}

/// The owner, times and comment of a view, for `TABLES` and `VIEWS`.
fn view_row(row: Row, v: &CatalogObject) -> Row {
    let changed_by = v.properties.get(crate::typed::CHANGED_BY);
    row.text("TABLE_OWNER", &v.owner)
        .at("CREATED", v.created_on)
        .at("LAST_ALTERED", altered_on(v))
        .at("LAST_DDL", altered_on(v))
        .optional("LAST_DDL_BY", changed_by.map(String::as_str))
        .comment(v.comment.as_deref())
}

/// Rows with the schema and name they are ordered by.
type Named = Vec<((String, String), Row)>;

fn in_order(mut rows: Named) -> Vec<Row> {
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows.into_iter().map(|(_, row)| row).collect()
}

fn tables(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    let mut rows: Named = Vec::new();
    for t in store.tables(Some(database), None)? {
        let parts = store.partitions((&t.database, &t.schema, &t.name))?;
        let row = table_row(&t, retention::of_table(store, &t)?, &parts);
        rows.push(((t.schema, t.name), row));
    }
    for (t, parts) in store.hidden_tables(database)? {
        let row = table_row(&t, retention::of_table(store, &t)?, &parts);
        rows.push(((t.schema, t.name), row));
    }
    for v in all_views(store, database)? {
        let schema = v.key.schema.clone().unwrap_or_default();
        let row = view_row(relation_row(database, &schema, &v.key.name), &v)
            .yes_no("IS_TEMPORARY", is_temporary_view(&v));
        rows.push(((schema, v.key.name), row));
    }
    rows.extend(stored_tables(store, database)?);
    for view in VIEWS {
        let row = relation_row(database, SCHEMA, view.name);
        rows.push(((SCHEMA.into(), view.name.into()), row));
    }
    Ok(in_order(rows))
}

/// The relations that are only stored here, so they have no row count and no
/// size (recorded 2026-12-27).
fn stored_tables(store: &dyn MetadataStore, database: &str) -> SfResult<Named> {
    let db = store.database(database)?;
    let mut schemas = BTreeMap::new();
    for schema in store.schemas(Some(database))? {
        let days = retention::of_schema(db.as_ref(), &schema);
        schemas.insert(schema.name, days);
    }
    let mut rows = Vec::new();
    for (kind, table_type) in [
        ("DYNAMIC TABLE", "BASE TABLE"),
        ("EVENT TABLE", "EVENT TABLE"),
        ("MATERIALIZED VIEW", "MATERIALIZED VIEW"),
    ] {
        for object in store.objects(kind, Some(database), None)? {
            let schema = object.key.schema.clone().unwrap_or_default();
            let words = object.properties.get("MODIFIERS");
            let transient = words.is_some_and(|m| m.split(' ').any(|w| w == "TRANSIENT"));
            // Its own, or the schema's; one day at most when transient.
            let own = object.properties.get("DATA_RETENTION_TIME_IN_DAYS");
            let days = own
                .and_then(|days| days.parse().ok())
                .or_else(|| schemas.get(&schema).copied())
                .unwrap_or_default();
            let days = if transient { days.min(1) } else { days };
            let row = view_row(relation_row(database, &schema, &object.key.name), &object)
                .text("TABLE_TYPE", table_type)
                .yes_no("IS_INSERTABLE_INTO", kind == "EVENT TABLE")
                .yes_no("IS_DYNAMIC", kind == "DYNAMIC TABLE")
                .count("RETENTION_TIME", i128::from(days));
            let row = if kind == "DYNAMIC TABLE" {
                row.yes_no("IS_TRANSIENT", transient)
            } else {
                row
            };
            rows.push(((schema, object.key.name), row));
        }
    }
    Ok(rows)
}

/// The views of a database, also those that temporary ones hide.
fn all_views(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<CatalogObject>> {
    let mut views = store.objects("VIEW", Some(database), None)?;
    views.extend(store.hidden_objects("VIEW", database)?);
    Ok(views)
}

/// Whether a view belongs to a session.
pub(crate) fn is_temporary_view(view: &CatalogObject) -> bool {
    let words = view.properties.get("MODIFIERS");
    let mut words = words.into_iter().flat_map(|words| words.split(' '));
    words.any(|word| ["TEMPORARY", "TEMP", "VOLATILE"].contains(&word))
}

/// Whether a view or a function is `SECURE`.
#[must_use]
pub fn is_secure(object: &CatalogObject) -> bool {
    object
        .properties
        .get("MODIFIERS")
        .is_some_and(|m| m.split(' ').any(|word| word == "SECURE"))
}

fn views(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    let row = |schema: &str, name: &str| {
        Row::new(columns::VIEWS)
            .text("TABLE_CATALOG", database)
            .text("TABLE_SCHEMA", schema)
            .text("TABLE_NAME", name)
            .text("CHECK_OPTION", "NONE")
            .no(&["IS_UPDATABLE", "INSERTABLE_INTO", "IS_SECURE"])
    };
    let mut rows: Named = Vec::new();
    for v in all_views(store, database)? {
        let schema = v.key.schema.clone().unwrap_or_default();
        let text = crate::typed::view_text(&v, true);
        let row = view_row(row(&schema, &v.key.name), &v)
            .optional("VIEW_DEFINITION", text.as_deref())
            .yes_no("IS_SECURE", is_secure(&v));
        rows.push(((schema, v.key.name), row));
    }
    for view in VIEWS {
        rows.push(((SCHEMA.into(), view.name.into()), row(SCHEMA, view.name)));
    }
    Ok(in_order(rows))
}

/// The most bytes that a text can have.
const LONGEST_TEXT: i128 = 134_217_728;

/// What `DATA_TYPE` and the length and precision columns say about a type.
fn type_columns(row: Row, ty: SfType) -> Row {
    let name = match ty {
        SfType::Varchar { .. } => "TEXT".to_string(),
        // Without the length, precision or scale.
        other => other
            .to_string()
            .split('(')
            .next()
            .unwrap_or_default()
            .to_string(),
    };
    let row = size_columns(row.text("DATA_TYPE", &name), ty);
    match ty {
        SfType::Time { scale }
        | SfType::TimestampNtz { scale }
        | SfType::TimestampLtz { scale }
        | SfType::TimestampTz { scale } => row.count("DATETIME_PRECISION", scale),
        _ => row,
    }
}

/// The length of a text and the precision and scale of a number.
fn size_columns(row: Row, ty: SfType) -> Row {
    match ty {
        SfType::Number { precision, scale } => row
            .count("NUMERIC_PRECISION", precision)
            .count("NUMERIC_PRECISION_RADIX", 10)
            .count("NUMERIC_SCALE", scale),
        SfType::Varchar { length } => row.count("CHARACTER_MAXIMUM_LENGTH", length).count(
            "CHARACTER_OCTET_LENGTH",
            (i128::from(length) * 4).min(LONGEST_TEXT),
        ),
        _ => row,
    }
}

/// A row of `COLUMNS` with what every column has.
fn column_row(
    [database, schema, table]: [&str; 3],
    (name, ty, nullable): (&str, SfType, bool),
    position: i128,
) -> Row {
    let row = Row::new(columns::COLUMNS)
        .text("TABLE_CATALOG", database)
        .text("TABLE_SCHEMA", schema)
        .text("TABLE_NAME", table)
        .text("COLUMN_NAME", name)
        .count("ORDINAL_POSITION", position)
        .yes_no("IS_NULLABLE", nullable)
        .no(&["IS_SELF_REFERENCING", "IS_IDENTITY"]);
    type_columns(row, ty)
}

fn table_columns(store: &dyn MetadataStore, t: &Table) -> SfResult<Vec<Row>> {
    let row = |(c, position): (&ColumnDef, i128)| {
        let default = crate::sequence::shown_default(store, c)?;
        let table = [&*t.database, &*t.schema, &*t.name];
        let row = column_row(table, (&c.name, c.ty, c.nullable), position)
            .optional("COLUMN_DEFAULT", default.as_deref())
            .optional("DATA_TYPE_ALIAS", c.declared.as_deref())
            .comment(c.comment.as_deref())
            // Tables have no virtual or partition columns here.
            .text("KIND", "COLUMN");
        Ok(match c.identity {
            Some(identity) => row
                .yes_no("IS_IDENTITY", true)
                // The only kind Snowflake has: a value that is given wins.
                .text("IDENTITY_GENERATION", "BY DEFAULT")
                .count("IDENTITY_START", identity.start)
                .count("IDENTITY_INCREMENT", identity.increment)
                .yes_no("IDENTITY_CYCLE", false)
                .yes_no("IDENTITY_ORDERED", identity.order == Some(true)),
            None => row,
        })
    };
    t.columns.iter().zip(1_i128..).map(row).collect()
}

fn columns(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    // Tables come ordered by schema and name; the schema's own views are put
    // where they belong.
    let mut tables = all_tables(store, database)?;
    let views = all_views(store, database)?;
    let views = crate::typed::views_as_tables(views, &tables)?;
    tables.extend(views);
    tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    let after = tables.split_off(tables.partition_point(|t| t.schema.as_str() < SCHEMA));
    let mut rows = Vec::new();
    for table in tables {
        rows.extend(table_columns(store, &table)?);
    }
    let mut views: Vec<&View> = VIEWS.iter().collect();
    views.sort_by_key(|view| view.name);
    for view in views {
        rows.extend(view.columns.iter().zip(1_i128..).map(|(c, position)| {
            let column = (c.name, c.declared, c.declared_nullable);
            column_row([database, SCHEMA, view.name], column, position)
        }));
    }
    for table in after {
        rows.extend(table_columns(store, &table)?);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests;
