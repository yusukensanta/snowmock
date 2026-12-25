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
//! The column lists follow Snowflake's reference pages for the views, in
//! their order ([`VIEWS`] links each page). A column that snowmock has no
//! value for is NULL; `docs/internals/information-schema.md` lists them.

use snowmock_core::{SfError, SfResult, SfType, Value};

use crate::{CatalogObject, MetadataStore, Table, TableKind};

/// The schema's name in every database.
pub const SCHEMA: &str = "INFORMATION_SCHEMA";

/// One column of a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewColumn {
    /// The column's name.
    pub name: &'static str,
    /// Its type. The reference pages say `VARCHAR` or `TEXT`, `NUMBER`,
    /// `BOOLEAN` and `TIMESTAMP_LTZ` without a length, precision or scale, so
    /// these are the types' defaults.
    pub ty: SfType,
}

const fn text(name: &'static str) -> ViewColumn {
    ViewColumn {
        name,
        ty: SfType::TEXT,
    }
}

const fn number(name: &'static str) -> ViewColumn {
    ViewColumn {
        name,
        ty: SfType::INTEGER,
    }
}

const fn ltz(name: &'static str) -> ViewColumn {
    ViewColumn {
        name,
        ty: SfType::TimestampLtz { scale: 9 },
    }
}

const fn boolean(name: &'static str) -> ViewColumn {
    ViewColumn {
        name,
        ty: SfType::Boolean,
    }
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
        name: "DATABASES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/databases",
        columns: DATABASES,
    },
    View {
        name: "FILE_FORMATS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/file_formats",
        columns: FILE_FORMATS,
    },
    View {
        name: "FUNCTIONS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/functions",
        columns: FUNCTIONS,
    },
    View {
        name: "SEQUENCES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/sequences",
        columns: SEQUENCES,
    },
    View {
        name: "STAGES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/stages",
        columns: STAGES,
    },
    View {
        name: "COLUMNS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/columns",
        columns: COLUMNS,
    },
    View {
        name: "SCHEMATA",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/schemata",
        columns: SCHEMATA,
    },
    View {
        name: "TABLES",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/tables",
        columns: TABLES,
    },
    View {
        name: "VIEWS",
        docs: "https://docs.snowflake.com/en/sql-reference/info-schema/views",
        columns: VIEWS_COLUMNS,
    },
];

/// The other views Snowflake has
/// (<https://docs.snowflake.com/en/sql-reference/info-schema>). A query over
/// one of them fails as not supported, not as a name that doesn't exist.
const NOT_YET: &[&str] = &[
    "APPLICABLE_ROLES",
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
    "ENABLED_ROLES",
    "EVENT_TABLES",
    "EXTERNAL_TABLES",
    "FIELDS",
    "FUNCTION_INVERSES",
    "HYBRID_TABLES",
    "INDEXES",
    "INDEX_COLUMNS",
    "INFORMATION_SCHEMA_CATALOG_NAME",
    "LISTINGS",
    "LOAD_HISTORY",
    "MODEL_VERSIONS",
    "OBJECT_PRIVILEGES",
    "PACKAGES",
    "PIPES",
    "PROCEDURES",
    "REFERENTIAL_CONSTRAINTS",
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
    "TABLE_CONSTRAINTS",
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

const DATABASES: &[ViewColumn] = &[
    text("DATABASE_NAME"),
    text("DATABASE_OWNER"),
    text("IS_TRANSIENT"),
    text("COMMENT"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    number("RETENTION_TIME"),
    text("TYPE"),
    text("OWNER_ROLE_TYPE"),
];

const SEQUENCES: &[ViewColumn] = &[
    text("SEQUENCE_CATALOG"),
    text("SEQUENCE_SCHEMA"),
    text("SEQUENCE_NAME"),
    text("SEQUENCE_OWNER"),
    text("DATA_TYPE"),
    number("NUMERIC_PRECISION"),
    number("NUMERIC_PRECISION_RADIX"),
    number("NUMERIC_SCALE"),
    text("START_VALUE"),
    text("MINIMUM_VALUE"),
    text("MAXIMUM_VALUE"),
    text("NEXT_VALUE"),
    text("INCREMENT"),
    text("CYCLE_OPTION"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("ORDERED"),
    text("COMMENT"),
];

const STAGES: &[ViewColumn] = &[
    text("STAGE_CATALOG"),
    text("STAGE_SCHEMA"),
    text("STAGE_NAME"),
    text("STAGE_URL"),
    text("STAGE_REGION"),
    text("STAGE_TYPE"),
    text("STAGE_OWNER"),
    text("COMMENT"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
];

const FILE_FORMATS: &[ViewColumn] = &[
    text("FILE_FORMAT_CATALOG"),
    text("FILE_FORMAT_SCHEMA"),
    text("FILE_FORMAT_NAME"),
    text("FILE_FORMAT_OWNER"),
    text("FILE_FORMAT_TYPE"),
    text("RECORD_DELIMITER"),
    text("FIELD_DELIMITER"),
    number("SKIP_HEADER"),
    text("DATE_FORMAT"),
    text("TIME_FORMAT"),
    text("TIMESTAMP_FORMAT"),
    text("BINARY_FORMAT"),
    text("ESCAPE"),
    text("ESCAPE_UNENCLOSED_FIELD"),
    text("TRIM_SPACE"),
    text("FIELD_OPTIONALLY_ENCLOSED_BY"),
    text("NULL_IF"),
    text("COMPRESSION"),
    text("ERROR_ON_COLUMN_COUNT_MISMATCH"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("COMMENT"),
];

/// `NUMBER(9,0)`, as the reference page of `FUNCTIONS` writes it.
const fn number9(name: &'static str) -> ViewColumn {
    ViewColumn {
        name,
        ty: SfType::Number {
            precision: 9,
            scale: 0,
        },
    }
}

/// `VARCHAR(3)`, for the `YES` and `NO` of `FUNCTIONS`.
const fn flag(name: &'static str) -> ViewColumn {
    ViewColumn {
        name,
        ty: SfType::Varchar { length: 3 },
    }
}

const FUNCTIONS: &[ViewColumn] = &[
    text("FUNCTION_CATALOG"),
    text("FUNCTION_SCHEMA"),
    text("FUNCTION_NAME"),
    text("FUNCTION_OWNER"),
    text("ARGUMENT_SIGNATURE"),
    text("DATA_TYPE"),
    number9("CHARACTER_MAXIMUM_LENGTH"),
    number9("CHARACTER_OCTET_LENGTH"),
    number9("NUMERIC_PRECISION"),
    number9("NUMERIC_PRECISION_RADIX"),
    number9("NUMERIC_SCALE"),
    text("FUNCTION_LANGUAGE"),
    text("FUNCTION_DEFINITION"),
    text("VOLATILITY"),
    flag("IS_NULL_CALL"),
    flag("IS_SECURE"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("COMMENT"),
    flag("IS_EXTERNAL"),
    text("API_INTEGRATION"),
    text("CONTEXT_HEADERS"),
    number9("MAX_BATCH_ROWS"),
    text("REQUEST_TRANSLATOR"),
    text("RESPONSE_TRANSLATOR"),
    text("COMPRESSION"),
    text("IMPORTS"),
    text("HANDLER"),
    text("TARGET_PATH"),
    text("RUNTIME_VERSION"),
    text("PACKAGES"),
    text("INSTALLED_PACKAGES"),
    flag("IS_MEMOIZABLE"),
    text("EXTERNAL_ACCESS_INTEGRATIONS"),
    text("SECRETS"),
    flag("IS_DATA_METRIC"),
    flag("IS_AGGREGATE"),
    text("ARTIFACT_REPOSITORY"),
];

const SCHEMATA: &[ViewColumn] = &[
    text("CATALOG_NAME"),
    text("SCHEMA_NAME"),
    text("SCHEMA_OWNER"),
    text("IS_TRANSIENT"),
    text("IS_MANAGED_ACCESS"),
    number("RETENTION_TIME"),
    text("DEFAULT_CHARACTER_SET_CATALOG"),
    text("DEFAULT_CHARACTER_SET_SCHEMA"),
    text("DEFAULT_CHARACTER_SET_NAME"),
    text("SQL_PATH"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    text("COMMENT"),
];

const TABLES: &[ViewColumn] = &[
    text("TABLE_CATALOG"),
    text("TABLE_SCHEMA"),
    text("TABLE_NAME"),
    text("TABLE_OWNER"),
    text("TABLE_TYPE"),
    text("IS_TRANSIENT"),
    text("CLUSTERING_KEY"),
    number("ROW_COUNT"),
    number("BYTES"),
    number("RETENTION_TIME"),
    text("SELF_REFERENCING_COLUMN_NAME"),
    text("REFERENCE_GENERATION"),
    text("USER_DEFINED_TYPE_CATALOG"),
    text("USER_DEFINED_TYPE_SCHEMA"),
    text("USER_DEFINED_TYPE_NAME"),
    text("IS_INSERTABLE_INTO"),
    text("IS_TYPED"),
    text("COMMIT_ACTION"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    ltz("LAST_DDL"),
    text("LAST_DDL_BY"),
    boolean("AUTO_CLUSTERING_ON"),
    text("COMMENT"),
    text("IS_TEMPORARY"),
    text("IS_ICEBERG"),
    text("IS_DYNAMIC"),
    text("IS_IMMUTABLE"),
    text("IS_HYBRID"),
    text("ERROR_LOGGING"),
    text("IS_CLUSTER_BY_AUTO"),
];

const VIEWS_COLUMNS: &[ViewColumn] = &[
    text("TABLE_CATALOG"),
    text("TABLE_SCHEMA"),
    text("TABLE_NAME"),
    text("TABLE_OWNER"),
    text("VIEW_DEFINITION"),
    text("CHECK_OPTION"),
    text("IS_UPDATABLE"),
    text("INSERTABLE_INTO"),
    text("IS_SECURE"),
    ltz("CREATED"),
    ltz("LAST_ALTERED"),
    ltz("LAST_DDL"),
    text("LAST_DDL_BY"),
    text("COMMENT"),
];

const COLUMNS: &[ViewColumn] = &[
    text("TABLE_CATALOG"),
    text("TABLE_SCHEMA"),
    text("TABLE_NAME"),
    text("COLUMN_NAME"),
    number("ORDINAL_POSITION"),
    text("COLUMN_DEFAULT"),
    text("IS_NULLABLE"),
    text("DATA_TYPE"),
    number("CHARACTER_MAXIMUM_LENGTH"),
    number("CHARACTER_OCTET_LENGTH"),
    number("NUMERIC_PRECISION"),
    number("NUMERIC_PRECISION_RADIX"),
    number("NUMERIC_SCALE"),
    number("DATETIME_PRECISION"),
    text("INTERVAL_TYPE"),
    number("INTERVAL_PRECISION"),
    text("CHARACTER_SET_CATALOG"),
    text("CHARACTER_SET_SCHEMA"),
    text("CHARACTER_SET_NAME"),
    text("COLLATION_CATALOG"),
    text("COLLATION_SCHEMA"),
    text("COLLATION_NAME"),
    text("DOMAIN_CATALOG"),
    text("DOMAIN_SCHEMA"),
    text("DOMAIN_NAME"),
    text("UDT_CATALOG"),
    text("UDT_SCHEMA"),
    text("UDT_NAME"),
    text("SCOPE_CATALOG"),
    text("SCOPE_SCHEMA"),
    text("SCOPE_NAME"),
    number("MAXIMUM_CARDINALITY"),
    text("DTD_IDENTIFIER"),
    text("IS_SELF_REFERENCING"),
    text("IS_IDENTITY"),
    text("IDENTITY_GENERATION"),
    text("IDENTITY_START"),
    text("IDENTITY_INCREMENT"),
    text("IDENTITY_MAXIMUM"),
    text("IDENTITY_MINIMUM"),
    text("IDENTITY_CYCLE"),
    text("IDENTITY_ORDERED"),
    text("SCHEMA_EVOLUTION_RECORD"),
    text("COMMENT"),
    text("DATA_TYPE_ALIAS"),
    text("EXPRESSION"),
    text("KIND"),
];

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
/// ordered by schema and name (Snowflake promises no order).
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
        other => {
            return Err(SfError::internal(format!(
                "no rows for the view {SCHEMA}.{other}"
            )));
        }
    };
    Ok(rows.into_iter().map(|row| row.values).collect())
}

/// Every database of the account, whichever database's view is read.
fn databases(store: &dyn MetadataStore) -> SfResult<Vec<Row>> {
    Ok(store
        .databases()?
        .iter()
        .map(|d| {
            Row::new(DATABASES)
                .text("DATABASE_NAME", &d.name)
                .text("DATABASE_OWNER", &d.owner)
                .yes_no("IS_TRANSIENT", d.transient)
                .optional("COMMENT", d.comment.as_deref())
                .set("CREATED", Value::timestamp_ltz(d.created_on))
                // The only kind of database here, owned by a role.
                .text("TYPE", "STANDARD")
                .text("OWNER_ROLE_TYPE", "ROLE")
        })
        .collect())
}

/// A row for the schema-level object `o` with its database, schema, name,
/// owner, creation time and comment in the columns that start with `prefix`.
fn object_row(columns: &'static [ViewColumn], prefix: &str, o: &CatalogObject) -> Row {
    Row::new(columns)
        .optional(&format!("{prefix}_CATALOG"), o.key.database.as_deref())
        .optional(&format!("{prefix}_SCHEMA"), o.key.schema.as_deref())
        .text(&format!("{prefix}_NAME"), &o.key.name)
        .text(&format!("{prefix}_OWNER"), &o.owner)
        .set("CREATED", Value::timestamp_ltz(o.created_on))
        .optional("COMMENT", o.comment.as_deref())
}

fn sequences(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    store
        .objects(crate::sequence::KIND, Some(database), None)?
        .iter()
        .map(|o| {
            let state = crate::sequence::state(o)?;
            Ok(object_row(SEQUENCES, "SEQUENCE", o)
                // The type of `NEXTVAL` here.
                .text("DATA_TYPE", "NUMBER")
                .count("NUMERIC_PRECISION", 19)
                .count("NUMERIC_PRECISION_RADIX", 10)
                .count("NUMERIC_SCALE", 0)
                .text("START_VALUE", &state.start.to_string())
                .text("NEXT_VALUE", &state.next.to_string())
                .text("INCREMENT", &state.increment.to_string())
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
            object_row(STAGES, "STAGE", o)
                .optional("STAGE_URL", url.map(String::as_str))
                .text("STAGE_TYPE", kind)
        })
        .collect())
}

/// The options of a file format that have a column of their name and are
/// shown as they were written.
const FORMAT_OPTIONS: &[&str] = &[
    "RECORD_DELIMITER",
    "FIELD_DELIMITER",
    "DATE_FORMAT",
    "TIME_FORMAT",
    "TIMESTAMP_FORMAT",
    "BINARY_FORMAT",
    "ESCAPE",
    "ESCAPE_UNENCLOSED_FIELD",
    "TRIM_SPACE",
    "FIELD_OPTIONALLY_ENCLOSED_BY",
    "NULL_IF",
    "COMPRESSION",
    "ERROR_ON_COLUMN_COUNT_MISMATCH",
];

fn file_formats(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    Ok(store
        .objects("FILE FORMAT", Some(database), None)?
        .iter()
        .map(|o| {
            let option = |key: &str| o.properties.get(key).map(String::as_str);
            // A file format without a type is CSV.
            let kind = option("TYPE").unwrap_or("CSV").to_ascii_uppercase();
            let mut row =
                object_row(FILE_FORMATS, "FILE_FORMAT", o).text("FILE_FORMAT_TYPE", &kind);
            for key in FORMAT_OPTIONS {
                row = row.optional(key, option(key));
            }
            match option("SKIP_HEADER").and_then(|n| n.parse::<i128>().ok()) {
                Some(lines) => row.count("SKIP_HEADER", lines),
                None => row,
            }
        })
        .collect())
}

fn functions(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    Ok(store
        .objects("FUNCTION", Some(database), None)?
        .iter()
        .map(|o| {
            object_row(FUNCTIONS, "FUNCTION", o)
                .text("ARGUMENT_SIGNATURE", &o.key.signature)
                .yes_no("IS_SECURE", is_secure(o))
                .yes_no(
                    "IS_EXTERNAL",
                    o.subtype.as_deref() == Some("EXTERNAL FUNCTION"),
                )
        })
        .collect())
}

fn schemata(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    let mut schemas = store.schemas(Some(database))?;
    if let Some(db) = store.database(database)? {
        schemas.push(crate::show::information_schema(&db));
    }
    schemas.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(schemas
        .iter()
        .map(|s| {
            Row::new(SCHEMATA)
                .text("CATALOG_NAME", &s.database)
                .text("SCHEMA_NAME", &s.name)
                // INFORMATION_SCHEMA has no owner.
                .optional(
                    "SCHEMA_OWNER",
                    Some(&s.owner).filter(|o| !o.is_empty()).map(String::as_str),
                )
                .yes_no("IS_TRANSIENT", s.transient)
                .set("CREATED", Value::timestamp_ltz(s.created_on))
                .optional("COMMENT", s.comment.as_deref())
        })
        .collect())
}

/// `TABLE_TYPE` of a table.
fn table_type(kind: TableKind) -> &'static str {
    match kind {
        TableKind::Permanent | TableKind::Transient => "BASE TABLE",
        TableKind::Temporary => "TEMPORARY TABLE",
    }
}

fn tables(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    let mut rows: Vec<(String, String, Row)> = Vec::new();
    for t in store.tables(Some(database), None)? {
        let parts = store.partitions((&t.database, &t.schema, &t.name))?;
        let row = Row::new(TABLES)
            .text("TABLE_CATALOG", &t.database)
            .text("TABLE_SCHEMA", &t.schema)
            .text("TABLE_NAME", &t.name)
            .text("TABLE_OWNER", &t.owner)
            .text("TABLE_TYPE", table_type(t.kind))
            .yes_no("IS_TRANSIENT", t.kind == TableKind::Transient)
            .count(
                "ROW_COUNT",
                parts.iter().map(|p| i128::from(p.row_count)).sum::<i128>(),
            )
            .count(
                "BYTES",
                parts.iter().map(|p| i128::from(p.bytes)).sum::<i128>(),
            )
            .set("CREATED", Value::timestamp_ltz(t.created_on))
            .optional("COMMENT", t.comment.as_deref())
            .yes_no("IS_TEMPORARY", t.kind == TableKind::Temporary)
            // Iceberg, dynamic and hybrid tables are other object types here.
            .yes_no("IS_ICEBERG", false)
            .yes_no("IS_DYNAMIC", false)
            .yes_no("IS_HYBRID", false);
        rows.push((t.schema, t.name, row));
    }
    for v in store.objects("VIEW", Some(database), None)? {
        let row = Row::new(TABLES)
            .text("TABLE_CATALOG", database)
            .optional("TABLE_SCHEMA", v.key.schema.as_deref())
            .text("TABLE_NAME", &v.key.name)
            .text("TABLE_OWNER", &v.owner)
            .text("TABLE_TYPE", "VIEW")
            .yes_no("IS_TRANSIENT", false)
            .set("CREATED", Value::timestamp_ltz(v.created_on))
            .optional("COMMENT", v.comment.as_deref())
            .yes_no("IS_TEMPORARY", false)
            .yes_no("IS_ICEBERG", false)
            .yes_no("IS_DYNAMIC", false)
            .yes_no("IS_HYBRID", false);
        rows.push((v.key.schema.clone().unwrap_or_default(), v.key.name, row));
    }
    rows.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    Ok(rows.into_iter().map(|(_, _, row)| row).collect())
}

/// Whether a view was created with `SECURE`.
fn is_secure(view: &CatalogObject) -> bool {
    view.properties
        .get("MODIFIERS")
        .is_some_and(|m| m.split(' ').any(|word| word == "SECURE"))
}

fn views(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    Ok(store
        .objects("VIEW", Some(database), None)?
        .iter()
        .map(|v| {
            Row::new(VIEWS_COLUMNS)
                .text("TABLE_CATALOG", database)
                .optional("TABLE_SCHEMA", v.key.schema.as_deref())
                .text("TABLE_NAME", &v.key.name)
                .text("TABLE_OWNER", &v.owner)
                .yes_no("IS_SECURE", is_secure(v))
                .set("CREATED", Value::timestamp_ltz(v.created_on))
                .optional("COMMENT", v.comment.as_deref())
        })
        .collect())
}

/// What `DATA_TYPE` and the length and precision columns say about a type.
fn type_columns(row: Row, ty: SfType) -> Row {
    match ty {
        SfType::Number { precision, scale } => row
            .text("DATA_TYPE", "NUMBER")
            .count("NUMERIC_PRECISION", precision)
            .count("NUMERIC_PRECISION_RADIX", 10)
            .count("NUMERIC_SCALE", scale),
        SfType::Float => row.text("DATA_TYPE", "FLOAT"),
        SfType::Varchar { length } => row
            .text("DATA_TYPE", "TEXT")
            .count("CHARACTER_MAXIMUM_LENGTH", length),
        SfType::Binary { .. } => row.text("DATA_TYPE", "BINARY"),
        SfType::Boolean => row.text("DATA_TYPE", "BOOLEAN"),
        SfType::Date => row.text("DATA_TYPE", "DATE"),
        SfType::Time { .. } => row.text("DATA_TYPE", "TIME"),
        SfType::TimestampNtz { .. } => row.text("DATA_TYPE", "TIMESTAMP_NTZ"),
        SfType::TimestampLtz { .. } => row.text("DATA_TYPE", "TIMESTAMP_LTZ"),
        SfType::TimestampTz { .. } => row.text("DATA_TYPE", "TIMESTAMP_TZ"),
        SfType::Variant => row.text("DATA_TYPE", "VARIANT"),
        SfType::Object => row.text("DATA_TYPE", "OBJECT"),
        SfType::Array => row.text("DATA_TYPE", "ARRAY"),
    }
}

fn table_columns(t: &Table) -> impl Iterator<Item = Row> + '_ {
    t.columns.iter().zip(1_i128..).map(move |(c, position)| {
        let row = Row::new(COLUMNS)
            .text("TABLE_CATALOG", &t.database)
            .text("TABLE_SCHEMA", &t.schema)
            .text("TABLE_NAME", &t.name)
            .text("COLUMN_NAME", &c.name)
            .count("ORDINAL_POSITION", position)
            .optional("COLUMN_DEFAULT", c.default.as_deref())
            .yes_no("IS_NULLABLE", c.nullable)
            .optional("COMMENT", c.comment.as_deref())
            // Tables have no virtual or partition columns here.
            .text("KIND", "COLUMN");
        let row = match c.identity {
            Some(identity) => row
                .yes_no("IS_IDENTITY", true)
                // The only kind Snowflake has: a value that is given wins.
                .text("IDENTITY_GENERATION", "BY DEFAULT")
                .text("IDENTITY_START", &identity.start.to_string())
                .text("IDENTITY_INCREMENT", &identity.increment.to_string())
                .yes_no("IDENTITY_CYCLE", false)
                .yes_no("IDENTITY_ORDERED", identity.order == Some(true)),
            None => row.yes_no("IS_IDENTITY", false),
        };
        type_columns(row, c.ty)
    })
}

fn columns(store: &dyn MetadataStore, database: &str) -> SfResult<Vec<Row>> {
    Ok(store
        .tables(Some(database), None)?
        .iter()
        .flat_map(table_columns)
        .collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use snowmock_core::Timestamp;

    use super::*;
    use crate::{ColumnDef, CreateMode, Database, MemoryStore, ObjectKey, PartitionMeta, Schema};

    fn store() -> MemoryStore {
        let store = MemoryStore::default();
        let at = Timestamp::from_micros(1_000_000);
        let db = Database {
            name: "DB".into(),
            created_on: at,
            owner: "SYSADMIN".into(),
            comment: None,
            transient: false,
        };
        store.create_database(db, CreateMode::Fail).unwrap();
        let schema = Schema {
            database: "DB".into(),
            name: "S".into(),
            created_on: at,
            owner: "SYSADMIN".into(),
            comment: Some("a schema".into()),
            transient: true,
        };
        store.create_schema(schema, CreateMode::Fail).unwrap();
        let mut id = ColumnDef::new(
            "ID",
            SfType::Number {
                precision: 10,
                scale: 2,
            },
        );
        id.nullable = false;
        id.default = Some("0".into());
        id.identity = Some(crate::Identity {
            start: 5,
            increment: -2,
            order: Some(true),
            next: 5,
        });
        let mut name = ColumnDef::new("NAME", SfType::Varchar { length: 20 });
        name.comment = Some("who".into());
        let table = Table {
            database: "DB".into(),
            schema: "S".into(),
            name: "T".into(),
            kind: TableKind::Temporary,
            created_on: at,
            owner: "SYSADMIN".into(),
            comment: Some("a table".into()),
            columns: vec![
                id,
                name,
                ColumnDef::new("AT", SfType::TimestampNtz { scale: 9 }),
            ],
        };
        store.create_table(table, CreateMode::Fail).unwrap();
        let part = PartitionMeta {
            path: "p".into(),
            row_count: 3,
            bytes: 100,
            created_on: at,
            columns: Vec::new(),
        };
        store
            .add_partitions(("DB", "S", "T"), vec![part.clone(), part])
            .unwrap();
        let view = CatalogObject {
            key: ObjectKey {
                kind: "VIEW".into(),
                database: Some("DB".into()),
                schema: Some("S".into()),
                name: "A_VIEW".into(),
                signature: String::new(),
            },
            subtype: None,
            created_on: at,
            owner: "SYSADMIN".into(),
            comment: None,
            properties: [("MODIFIERS".to_string(), "SECURE".to_string())].into(),
            definition: Some("AS SELECT 1".into()),
        };
        store.create_object(view, CreateMode::Fail).unwrap();
        store
    }

    /// The row's values of the named columns.
    fn pick(view: &View, row: &[Value], names: &[&str]) -> Vec<Value> {
        names
            .iter()
            .map(|n| row[view.columns.iter().position(|c| c.name == *n).unwrap()].clone())
            .collect()
    }

    fn n(v: i128) -> Value {
        Value::Number {
            unscaled: v,
            scale: 0,
        }
    }

    #[test]
    fn every_view_has_distinct_columns_and_is_not_also_planned() {
        for v in VIEWS {
            assert!(!is_planned(v.name), "{}", v.name);
            assert_eq!(view(v.name), Some(v));
            for (i, c) in v.columns.iter().enumerate() {
                assert!(
                    v.columns[..i].iter().all(|o| o.name != c.name),
                    "{}.{}",
                    v.name,
                    c.name
                );
            }
        }
        // As many columns as the reference pages list.
        let count = |name| view(name).unwrap().columns.len();
        assert_eq!(
            (
                count("SCHEMATA"),
                count("TABLES"),
                count("VIEWS"),
                count("COLUMNS")
            ),
            (13, 31, 14, 47)
        );
        assert!(is_planned("PIPES") && !is_planned("NO_SUCH_VIEW"));
    }

    #[test]
    fn schemata_lists_the_schemas_and_information_schema() {
        let view = view("SCHEMATA").unwrap();
        let rows = rows(&store(), "DB", view).unwrap();
        let names = [
            "CATALOG_NAME",
            "SCHEMA_NAME",
            "SCHEMA_OWNER",
            "IS_TRANSIENT",
            "COMMENT",
        ];
        assert_eq!(
            pick(view, &rows[0], &names),
            vec![
                Value::text("DB"),
                Value::text("INFORMATION_SCHEMA"),
                Value::Null,
                Value::text("NO"),
                Value::text("Views describing the contents of schemas in this database"),
            ]
        );
        assert_eq!(
            pick(view, &rows[1], &names),
            vec![
                Value::text("DB"),
                Value::text("S"),
                Value::text("SYSADMIN"),
                Value::text("YES"),
                Value::text("a schema"),
            ]
        );
        assert_eq!(rows.len(), 2);
        let created = pick(
            view,
            &rows[1],
            &["CREATED", "LAST_ALTERED", "RETENTION_TIME"],
        );
        assert_eq!(
            created,
            vec![
                Value::timestamp_ltz(Timestamp::from_micros(1_000_000)),
                Value::Null,
                Value::Null
            ]
        );
    }

    #[test]
    fn tables_lists_tables_and_views() {
        let view = view("TABLES").unwrap();
        let rows = rows(&store(), "DB", view).unwrap();
        let names = [
            "TABLE_SCHEMA",
            "TABLE_NAME",
            "TABLE_OWNER",
            "TABLE_TYPE",
            "IS_TRANSIENT",
            "ROW_COUNT",
            "BYTES",
            "COMMENT",
            "IS_TEMPORARY",
            "IS_DYNAMIC",
        ];
        assert_eq!(
            pick(view, &rows[0], &names),
            vec![
                Value::text("S"),
                Value::text("A_VIEW"),
                Value::text("SYSADMIN"),
                Value::text("VIEW"),
                Value::text("NO"),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::text("NO"),
                Value::text("NO"),
            ]
        );
        assert_eq!(
            pick(view, &rows[1], &names),
            vec![
                Value::text("S"),
                Value::text("T"),
                Value::text("SYSADMIN"),
                Value::text("TEMPORARY TABLE"),
                Value::text("NO"),
                n(6),
                n(200),
                Value::text("a table"),
                Value::text("YES"),
                Value::text("NO"),
            ]
        );
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.len() == view.columns.len()));
    }

    #[test]
    fn views_lists_views() {
        let view = view("VIEWS").unwrap();
        let rows = rows(&store(), "DB", view).unwrap();
        let names = [
            "TABLE_CATALOG",
            "TABLE_SCHEMA",
            "TABLE_NAME",
            "VIEW_DEFINITION",
            "IS_SECURE",
        ];
        assert_eq!(
            rows.iter()
                .map(|r| pick(view, r, &names))
                .collect::<Vec<_>>(),
            vec![vec![
                Value::text("DB"),
                Value::text("S"),
                Value::text("A_VIEW"),
                Value::Null,
                Value::text("YES"),
            ]]
        );
    }

    #[test]
    fn columns_lists_each_tables_columns_in_order() {
        let view = view("COLUMNS").unwrap();
        let rows = rows(&store(), "DB", view).unwrap();
        let names = [
            "TABLE_NAME",
            "COLUMN_NAME",
            "ORDINAL_POSITION",
            "COLUMN_DEFAULT",
            "IS_NULLABLE",
            "DATA_TYPE",
            "CHARACTER_MAXIMUM_LENGTH",
            "NUMERIC_PRECISION",
            "NUMERIC_PRECISION_RADIX",
            "NUMERIC_SCALE",
            "COMMENT",
            "KIND",
        ];
        let t = |s: &str| Value::text(s);
        assert_eq!(
            rows.iter()
                .map(|r| pick(view, r, &names))
                .collect::<Vec<_>>(),
            vec![
                vec![
                    t("T"),
                    t("ID"),
                    n(1),
                    t("0"),
                    t("NO"),
                    t("NUMBER"),
                    Value::Null,
                    n(10),
                    n(10),
                    n(2),
                    Value::Null,
                    t("COLUMN"),
                ],
                vec![
                    t("T"),
                    t("NAME"),
                    n(2),
                    Value::Null,
                    t("YES"),
                    t("TEXT"),
                    n(20),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    t("who"),
                    t("COLUMN"),
                ],
                vec![
                    t("T"),
                    t("AT"),
                    n(3),
                    Value::Null,
                    t("YES"),
                    t("TIMESTAMP_NTZ"),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    t("COLUMN"),
                ],
            ]
        );
    }

    #[test]
    fn columns_says_which_columns_are_identity_columns() {
        let view = view("COLUMNS").unwrap();
        let rows = rows(&store(), "DB", view).unwrap();
        let names = [
            "COLUMN_NAME",
            "IS_IDENTITY",
            "IDENTITY_GENERATION",
            "IDENTITY_START",
            "IDENTITY_INCREMENT",
            "IDENTITY_CYCLE",
            "IDENTITY_ORDERED",
        ];
        let t = |s: &str| Value::text(s);
        assert_eq!(
            pick(view, &rows[0], &names),
            vec![
                t("ID"),
                t("YES"),
                t("BY DEFAULT"),
                t("5"),
                t("-2"),
                t("NO"),
                t("YES")
            ]
        );
        assert_eq!(
            pick(view, &rows[1], &names),
            vec![
                t("NAME"),
                t("NO"),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null
            ]
        );
    }

    #[test]
    fn a_database_without_objects_has_only_information_schema() {
        let store = store();
        store.drop_schema("DB", "S").unwrap();
        assert_eq!(
            rows(&store, "DB", view("SCHEMATA").unwrap()).unwrap().len(),
            1
        );
        for name in ["TABLES", "VIEWS", "COLUMNS"] {
            assert!(
                rows(&store, "DB", view(name).unwrap()).unwrap().is_empty(),
                "{name}"
            );
        }
    }

    /// An object of `kind` in `DB.S`, added to `store`.
    fn add(store: &MemoryStore, kind: &str, name: &str, signature: &str, props: &[(&str, &str)]) {
        let object = CatalogObject {
            key: ObjectKey {
                kind: kind.into(),
                database: Some("DB".into()),
                schema: Some("S".into()),
                name: name.into(),
                signature: signature.into(),
            },
            subtype: None,
            created_on: Timestamp::from_micros(1_000_000),
            owner: "SYSADMIN".into(),
            comment: Some("a comment".into()),
            properties: props
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            definition: None,
        };
        store.create_object(object, CreateMode::Fail).unwrap();
    }

    fn one_row(store: &MemoryStore, name: &str, columns: &[&str]) -> Vec<Value> {
        let view = view(name).unwrap();
        let rows = rows(store, "DB", view).unwrap();
        assert_eq!(rows.len(), 1, "{name}");
        assert_eq!(rows[0].len(), view.columns.len());
        pick(view, &rows[0], columns)
    }

    #[test]
    fn the_other_views_have_as_many_columns_as_their_pages() {
        let count = |name| view(name).unwrap().columns.len();
        assert_eq!(
            [
                count("DATABASES"),
                count("SEQUENCES"),
                count("STAGES"),
                count("FILE_FORMATS"),
                count("FUNCTIONS")
            ],
            [9, 18, 10, 22, 38]
        );
    }

    #[test]
    fn databases_and_sequences() {
        let store = store();
        let t = |s: &str| Value::text(s);
        assert_eq!(
            one_row(
                &store,
                "DATABASES",
                &[
                    "DATABASE_NAME",
                    "DATABASE_OWNER",
                    "IS_TRANSIENT",
                    "TYPE",
                    "RETENTION_TIME"
                ]
            ),
            vec![t("DB"), t("SYSADMIN"), t("NO"), t("STANDARD"), Value::Null]
        );

        add(
            &store,
            "SEQUENCE",
            "SEQ",
            "",
            &[("START", "5"), ("INCREMENT", "-2"), ("ORDER", "TRUE")],
        );
        assert_eq!(
            one_row(
                &store,
                "SEQUENCES",
                &[
                    "SEQUENCE_CATALOG",
                    "SEQUENCE_SCHEMA",
                    "SEQUENCE_NAME",
                    "SEQUENCE_OWNER",
                    "DATA_TYPE",
                    "START_VALUE",
                    "NEXT_VALUE",
                    "INCREMENT",
                    "ORDERED",
                    "COMMENT",
                    "MAXIMUM_VALUE",
                ]
            ),
            vec![
                t("DB"),
                t("S"),
                t("SEQ"),
                t("SYSADMIN"),
                t("NUMBER"),
                t("5"),
                t("5"),
                t("-2"),
                t("YES"),
                t("a comment"),
                Value::Null,
            ]
        );
    }

    #[test]
    fn stages_file_formats_and_functions() {
        let store = store();
        let t = |s: &str| Value::text(s);
        add(&store, "STAGE", "LANDING", "", &[]);
        assert_eq!(
            one_row(
                &store,
                "STAGES",
                &[
                    "STAGE_NAME",
                    "STAGE_URL",
                    "STAGE_TYPE",
                    "STAGE_OWNER",
                    "STAGE_REGION"
                ]
            ),
            vec![
                t("LANDING"),
                Value::Null,
                t("Internal Named"),
                t("SYSADMIN"),
                Value::Null
            ]
        );

        add(
            &store,
            "FILE FORMAT",
            "PIPES",
            "",
            &[
                ("TYPE", "csv"),
                ("FIELD_DELIMITER", "|"),
                ("SKIP_HEADER", "1"),
            ],
        );
        assert_eq!(
            one_row(
                &store,
                "FILE_FORMATS",
                &[
                    "FILE_FORMAT_NAME",
                    "FILE_FORMAT_TYPE",
                    "FIELD_DELIMITER",
                    "SKIP_HEADER",
                    "COMPRESSION"
                ]
            ),
            vec![t("PIPES"), t("CSV"), t("|"), n(1), Value::Null]
        );

        add(
            &store,
            "FUNCTION",
            "ADD_ONE",
            "(NUMBER)",
            &[("MODIFIERS", "SECURE")],
        );
        assert_eq!(
            one_row(
                &store,
                "FUNCTIONS",
                &[
                    "FUNCTION_NAME",
                    "ARGUMENT_SIGNATURE",
                    "IS_SECURE",
                    "IS_EXTERNAL",
                    "DATA_TYPE",
                    "COMMENT"
                ]
            ),
            vec![
                t("ADD_ONE"),
                t("(NUMBER)"),
                t("YES"),
                t("NO"),
                Value::Null,
                t("a comment")
            ]
        );
    }
}
