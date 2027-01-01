//! `SHOW` and `DESCRIBE` output.
//!
//! Tools such as the Terraform provider read objects back with SHOW and
//! DESCRIBE and compare columns by name, so the column lists here must match
//! Snowflake's exactly. They are checked against the golden files in
//! `registry/schemas/` (see the tests at the bottom).

use std::collections::BTreeSet;

use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};

use crate::constraint::{ConstraintKind, TableName, is_alive};
use crate::model::{ColumnDef, Database, Schema, Table};
use crate::object::CatalogObject;
use crate::object_types::{ObjectType, Scope};
use crate::retention;
use crate::store::MetadataStore;
use crate::{information_schema, routine, typed};

/// One output column of a SHOW or DESCRIBE command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShowColumn {
    /// Column name (SHOW output columns are lower-case).
    pub name: &'static str,
    /// Column type.
    pub ty: SfType,
}

pub(crate) const fn text(name: &'static str) -> ShowColumn {
    ShowColumn {
        name,
        ty: SfType::TEXT,
    }
}

pub(crate) const fn ltz(name: &'static str) -> ShowColumn {
    ShowColumn {
        name,
        ty: SfType::TimestampLtz { scale: 3 },
    }
}

pub(crate) const fn number(name: &'static str) -> ShowColumn {
    ShowColumn {
        name,
        ty: SfType::INTEGER,
    }
}

/// `NUMBER(9,0)`, which `SHOW WAREHOUSES` uses for its counters and sizes.
pub(crate) const fn number9(name: &'static str) -> ShowColumn {
    ShowColumn {
        name,
        ty: SfType::Number {
            precision: 9,
            scale: 0,
        },
    }
}

pub(crate) const fn object(name: &'static str) -> ShowColumn {
    ShowColumn {
        name,
        ty: SfType::Object,
    }
}

/// Columns of `SHOW DATABASES`.
pub const SHOW_DATABASES: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("is_default"),
    text("is_current"),
    text("origin"),
    text("owner"),
    text("comment"),
    text("options"),
    text("retention_time"),
    text("kind"),
    text("owner_role_type"),
    object("object_visibility"),
    object("data_quality_monitoring_settings"),
    object("resharing_settings"),
];

/// Columns of `SHOW SCHEMAS`.
pub const SHOW_SCHEMAS: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("is_default"),
    text("is_current"),
    text("database_name"),
    text("owner"),
    text("comment"),
    text("options"),
    text("retention_time"),
    text("owner_role_type"),
    text("classification_profile_database"),
    text("classification_profile_schema"),
    text("classification_profile"),
    object("object_visibility"),
    text("is_nested"),
];

/// Columns of `SHOW TABLES`.
pub const SHOW_TABLES: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("database_name"),
    text("schema_name"),
    text("kind"),
    text("comment"),
    text("cluster_by"),
    number("rows"),
    number("bytes"),
    text("owner"),
    text("retention_time"),
    text("automatic_clustering"),
    text("change_tracking"),
    text("search_optimization"),
    number("search_optimization_progress"),
    number("search_optimization_bytes"),
    text("is_external"),
    text("enable_schema_evolution"),
    text("owner_role_type"),
    text("is_event"),
    text("is_hybrid"),
    text("is_iceberg"),
    text("is_dynamic"),
    text("is_immutable"),
    text("is_interactive"),
    text("row_timestamp"),
    text("error_logging"),
    text("is_cluster_by_auto"),
];

/// Where `dropped_on` stands in `SHOW TABLES HISTORY`: behind `retention_time`
/// (recorded 2027-01-01).
const DROPPED_ON: usize = 11;

/// Columns of `SHOW TABLES HISTORY`: those of `SHOW TABLES` and `dropped_on`.
pub const SHOW_TABLES_HISTORY: &[ShowColumn] = &{
    let mut columns = [ltz("dropped_on"); SHOW_TABLES.len() + 1];
    let mut at = 0;
    while at < SHOW_TABLES.len() {
        columns[if at < DROPPED_ON { at } else { at + 1 }] = SHOW_TABLES[at];
        at += 1;
    }
    columns
};

/// Columns of `DESCRIBE TABLE` (`TYPE = COLUMNS`).
pub const DESCRIBE_TABLE: &[ShowColumn] = &[
    text("name"),
    text("type"),
    text("kind"),
    text("null?"),
    text("default"),
    text("primary key"),
    text("unique key"),
    text("check"),
    text("expression"),
    text("comment"),
    text("policy name"),
    object("privacy domain"),
    text("write default"),
];

/// Columns of `DESCRIBE TABLE … TYPE = STAGE` (recorded 2026-12-28, #1194).
pub const DESCRIBE_TABLE_STAGE: &[ShowColumn] = &[
    text("parent_property"),
    text("property"),
    text("property_type"),
    text("property_value"),
    text("property_default"),
];

/// A property of a stage: its name, its type and its default.
pub type StageProperty = (&'static str, &'static str, &'static str);

/// The options of a `CSV` file format in the order `DESCRIBE STAGE` lists them
/// (recorded 2026-12-28 and 2026-12-30).
/// The stage of a table without options of its own, which is every table of
/// snowmock, has these, at their defaults.
pub const TABLE_STAGE_FORMAT: [StageProperty; 24] = [
    ("TYPE", "String", "CSV"),
    ("RECORD_DELIMITER", "String", r"\n"),
    ("FIELD_DELIMITER", "String", ","),
    ("FILE_EXTENSION", "String", ""),
    ("SKIP_HEADER", "Integer", "0"),
    ("PARSE_HEADER", "Boolean", "false"),
    ("DATE_FORMAT", "String", "AUTO"),
    ("TIME_FORMAT", "String", "AUTO"),
    ("TIMESTAMP_FORMAT", "String", "AUTO"),
    ("BINARY_FORMAT", "String", "HEX"),
    ("ESCAPE", "String", "NONE"),
    ("ESCAPE_UNENCLOSED_FIELD", "String", r"\\"),
    ("TRIM_SPACE", "Boolean", "false"),
    ("FIELD_OPTIONALLY_ENCLOSED_BY", "String", "NONE"),
    ("NULL_IF", "List", r"[\\N]"),
    ("COMPRESSION", "String", "AUTO"),
    ("ERROR_ON_COLUMN_COUNT_MISMATCH", "Boolean", "true"),
    ("VALIDATE_UTF8", "Boolean", "true"),
    ("SKIP_BLANK_LINES", "Boolean", "false"),
    ("REPLACE_INVALID_CHARACTERS", "Boolean", "false"),
    ("EMPTY_FIELD_AS_NULL", "Boolean", "true"),
    ("SKIP_BYTE_ORDER_MARK", "Boolean", "true"),
    ("ENCODING", "String", "UTF8"),
    ("MULTI_LINE", "Boolean", "true"),
];

/// The copy options of a stage that has none of its own.
pub const TABLE_STAGE_COPY: [StageProperty; 7] = [
    ("ON_ERROR", "String", "ABORT_STATEMENT"),
    ("SIZE_LIMIT", "Long", ""),
    ("PURGE", "Boolean", "false"),
    ("RETURN_FAILED_ONLY", "Boolean", "false"),
    ("ENFORCE_LENGTH", "Boolean", "true"),
    ("TRUNCATECOLUMNS", "Boolean", "false"),
    ("FORCE", "Boolean", "false"),
];

/// The properties of a stage's directory table (recorded 2026-12-30, #1317).
pub const STAGE_DIRECTORY: [StageProperty; 2] = [
    ("ENABLE", "Boolean", "false"),
    ("AUTO_REFRESH", "Boolean", "false"),
];

/// The copy option that `DESCRIBE STAGE` lists only when a stage sets it
/// (recorded 2026-12-30, #1317).
pub const STAGE_MATCH_BY_COLUMN_NAME: StageProperty = ("MATCH_BY_COLUMN_NAME", "String", "NONE");

/// What a stage whose file format has type `kind` shows for a property that it
/// doesn't set: the default, but no text for NULL in a type other than `CSV`
/// (recorded 2026-12-30, #1317).
#[must_use]
pub fn stage_unset(kind: &str, (property, _, default): StageProperty) -> &'static str {
    if property == "NULL_IF" && !kind.eq_ignore_ascii_case("CSV") {
        "[]"
    } else {
        default
    }
}

/// The options that a file format of type `kind` has, in the order
/// `DESCRIBE STAGE` lists them (recorded 2026-12-30, #1317). Empty for a type that isn't one.
#[must_use]
pub fn stage_format(kind: &str) -> &'static [StageProperty] {
    const NULL_IF: StageProperty = ("NULL_IF", "List", r"[\\N]");
    const TRIM_SPACE: StageProperty = ("TRIM_SPACE", "Boolean", "false");
    const COMPRESSION: StageProperty = ("COMPRESSION", "String", "AUTO");
    const REPLACE: StageProperty = ("REPLACE_INVALID_CHARACTERS", "Boolean", "false");
    const SKIP_MARK: StageProperty = ("SKIP_BYTE_ORDER_MARK", "Boolean", "true");
    const UTF8_ERRORS: StageProperty = ("IGNORE_UTF8_ERRORS", "Boolean", "false");
    const JSON: [StageProperty; 16] = [
        ("FILE_EXTENSION", "String", ""),
        ("DATE_FORMAT", "String", "AUTO"),
        ("TIME_FORMAT", "String", "AUTO"),
        ("TIMESTAMP_FORMAT", "String", "AUTO"),
        ("BINARY_FORMAT", "String", "HEX"),
        TRIM_SPACE,
        NULL_IF,
        COMPRESSION,
        ("ENABLE_OCTAL", "Boolean", "false"),
        ("ALLOW_DUPLICATE", "Boolean", "false"),
        ("STRIP_OUTER_ARRAY", "Boolean", "false"),
        ("STRIP_NULL_VALUES", "Boolean", "false"),
        UTF8_ERRORS,
        REPLACE,
        SKIP_MARK,
        ("MULTI_LINE", "Boolean", "true"),
    ];
    const AVRO: [StageProperty; 4] = [TRIM_SPACE, NULL_IF, COMPRESSION, REPLACE];
    const ORC: [StageProperty; 3] = [TRIM_SPACE, NULL_IF, REPLACE];
    const PARQUET: [StageProperty; 7] = [
        TRIM_SPACE,
        NULL_IF,
        COMPRESSION,
        ("BINARY_AS_TEXT", "Boolean", "true"),
        REPLACE,
        ("USE_LOGICAL_TYPE", "Boolean", "false"),
        ("USE_VECTORIZED_SCANNER", "Boolean", "false"),
    ];
    const XML: [StageProperty; 8] = [
        COMPRESSION,
        UTF8_ERRORS,
        ("PRESERVE_SPACE", "Boolean", "false"),
        ("STRIP_OUTER_ELEMENT", "Boolean", "false"),
        ("DISABLE_SNOWFLAKE_DATA", "Boolean", "false"),
        ("DISABLE_AUTO_CONVERT", "Boolean", "false"),
        REPLACE,
        SKIP_MARK,
    ];
    match kind {
        // `TYPE` is a row of its own.
        "CSV" => &TABLE_STAGE_FORMAT[1..],
        "JSON" => &JSON,
        "AVRO" => &AVRO,
        "ORC" => &ORC,
        "PARQUET" => &PARQUET,
        "XML" => &XML,
        _ => &[],
    }
}

/// `DESCRIBE TABLE … TYPE = STAGE` of a table, or else of a view, which has
/// the location alone.
#[must_use]
pub fn describe_table_stage(table: bool) -> ShowResult {
    let row = |parent: &str, (property, ty, value): (&str, &str, &str)| {
        [parent, property, ty, value, value]
            .map(Value::text)
            .to_vec()
    };
    let format = TABLE_STAGE_FORMAT.map(|p| row("STAGE_FILE_FORMAT", p));
    let copy = TABLE_STAGE_COPY.map(|p| row("STAGE_COPY_OPTIONS", p));
    let mut rows: Vec<_> = if table {
        format.into_iter().chain(copy).collect()
    } else {
        Vec::new()
    };
    rows.push(row("STAGE_LOCATION", ("URL", "String", "")));
    ShowResult {
        columns: DESCRIBE_TABLE_STAGE,
        rows,
    }
}

/// Rows produced by a SHOW or DESCRIBE command.
#[derive(Debug, Clone, PartialEq)]
pub struct ShowResult {
    /// Output columns.
    pub columns: &'static [ShowColumn],
    /// Output rows, one value per column.
    pub rows: Vec<Vec<Value>>,
}

/// `LIKE`, `STARTS WITH` and `LIMIT` options shared by SHOW commands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShowFilter {
    /// Case-insensitive SQL pattern (`%` and `_` wildcards).
    pub like: Option<String>,
    /// Case-sensitive name prefix.
    pub starts_with: Option<String>,
    /// Maximum rows returned.
    pub limit: Option<usize>,
    /// `LIMIT <n> FROM '<name>'`: only names after this one, by its characters
    /// (recorded 2026-12-25). Tools read a long list in pages with it.
    pub after: Option<String>,
}

/// The number after `LIMIT`.
///
/// # Errors
/// `090037` for 0 and `090154` for more than 10000 (recorded 2026-12-25),
/// `001003` for no whole number.
pub fn checked_limit(written: &str) -> SfResult<usize> {
    let limit: usize = written.parse().map_err(|_| {
        SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\ninvalid LIMIT {written}"),
        )
    })?;
    match limit {
        0 => Err(SfError::new(
            "090037",
            "22023",
            "page size \"0\" must be greater than 0 in limit clause",
        )),
        1..=10_000 => Ok(limit),
        _ => Err(SfError::new(
            "090154",
            "22000",
            "The LIMIT value for SHOW commands cannot exceed 10,000.",
        )),
    }
}

impl ShowFilter {
    fn keeps(&self, name: &str) -> bool {
        self.like
            .as_deref()
            .is_none_or(|p| like_matches(&p.to_uppercase(), &name.to_uppercase()))
            && self
                .starts_with
                .as_deref()
                .is_none_or(|p| name.starts_with(p))
            && self.after.as_deref().is_none_or(|after| name > after)
    }

    /// The items whose name passes `LIKE` and `STARTS WITH`, up to `LIMIT`.
    pub fn apply<T>(&self, items: Vec<T>, name: impl Fn(&T) -> &str) -> Vec<T> {
        let kept = items.into_iter().filter(|i| self.keeps(name(i)));
        match self.limit {
            Some(n) => kept.take(n).collect(),
            None => kept.collect(),
        }
    }
}

/// SQL `LIKE` with `%` (any run) and `_` (one character); no escape support yet.
#[must_use]
pub fn like_matches(pattern: &str, s: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = s.chars().collect();
    // Classic DP over pattern and string positions.
    let mut prev = vec![false; s.len() + 1];
    prev[0] = true;
    for pc in &p {
        let mut cur = vec![false; s.len() + 1];
        if *pc == '%' {
            cur[0] = prev[0];
        }
        for j in 1..=s.len() {
            cur[j] = match pc {
                '%' => cur[j - 1] || prev[j],
                '_' => prev[j - 1],
                c => prev[j - 1] && *c == s[j - 1],
            };
        }
        prev = cur;
    }
    prev[s.len()]
}

fn yn(b: bool) -> Value {
    Value::text(if b { "Y" } else { "N" })
}

/// The session context SHOW needs to fill `is_current`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Current<'a> {
    /// Current database.
    pub database: Option<&'a str>,
    /// Current schema.
    pub schema: Option<&'a str>,
}

/// Snowflake's default Time Travel retention, shown as text.
const RETENTION: &str = "1";

/// `SHOW DATABASES`.
///
/// # Errors
/// Metadata store failures.
pub fn show_databases(
    store: &dyn MetadataStore,
    current: Current<'_>,
    filter: &ShowFilter,
) -> SfResult<ShowResult> {
    let rows = filter
        .apply(store.databases()?, |d: &Database| &d.name)
        .into_iter()
        .map(|d| {
            vec![
                Value::timestamp_ltz(d.created_on),
                Value::text(&d.name),
                yn(false),
                yn(current.database == Some(d.name.as_str())),
                Value::text(""),
                Value::text(&d.owner),
                Value::text(d.comment.as_deref().unwrap_or_default()),
                Value::text(if d.transient { "TRANSIENT" } else { "" }),
                Value::text(retention::of_database(&d).to_string()),
                Value::text("STANDARD"),
                Value::text("ROLE"),
                Value::Null,
                Value::Null,
                // resharing_settings: no data sharing.
                Value::Null,
            ]
        })
        .collect();
    Ok(ShowResult {
        columns: SHOW_DATABASES,
        rows,
    })
}

/// Snowflake lists a read-only `INFORMATION_SCHEMA` in every database.
#[must_use]
pub fn schema_of_views(db: &Database) -> Schema {
    Schema {
        database: db.name.clone(),
        name: "INFORMATION_SCHEMA".to_string(),
        created_on: db.created_on,
        owner: String::new(),
        comment: Some("Views describing the contents of schemas in this database".to_string()),
        transient: false,
        retention_days: None,
    }
}

/// `SHOW SCHEMAS [IN DATABASE db]`; `database = None` means the whole account.
///
/// # Errors
/// Metadata store failures.
pub fn show_schemas(
    store: &dyn MetadataStore,
    database: Option<&str>,
    current: Current<'_>,
    filter: &ShowFilter,
) -> SfResult<ShowResult> {
    let mut schemas = Vec::new();
    for db in store.databases()? {
        if database.is_some_and(|d| d != db.name) {
            continue;
        }
        let mut in_db: Vec<(String, Schema)> = store
            .schemas(Some(&db.name))?
            .into_iter()
            .map(|s| (retention::of_schema(Some(&db), &s).to_string(), s))
            .collect();
        in_db.push((RETENTION.to_string(), schema_of_views(&db)));
        in_db.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        schemas.extend(in_db);
    }
    let rows = filter
        .apply(schemas, |(_, s): &(String, Schema)| &s.name)
        .into_iter()
        .map(|(days, s)| {
            let is_current = current.database == Some(s.database.as_str())
                && current.schema == Some(s.name.as_str());
            vec![
                Value::timestamp_ltz(s.created_on),
                Value::text(&s.name),
                yn(false),
                yn(is_current),
                Value::text(&s.database),
                Value::text(&s.owner),
                Value::text(s.comment.unwrap_or_default()),
                Value::text(if s.transient { "TRANSIENT" } else { "" }),
                Value::text(days),
                Value::text(if s.owner.is_empty() { "" } else { "ROLE" }),
                // The three classification_profile columns (no classification),
                // then object_visibility.
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                // is_nested: snowmock has no nested schemas. Snowflake renders
                // this as true/false text, not Y/N.
                Value::text("false"),
            ]
        })
        .collect();
    Ok(ShowResult {
        columns: SHOW_SCHEMAS,
        rows,
    })
}

/// `SHOW TABLES [IN ...]`; `None` scopes mean "all".
///
/// # Errors
/// Metadata store failures.
pub fn show_tables(
    store: &dyn MetadataStore,
    database: Option<&str>,
    schema: Option<&str>,
    filter: &ShowFilter,
) -> SfResult<ShowResult> {
    let rows = filter
        .apply(store.tables(database, schema)?, |t: &Table| &t.name)
        .into_iter()
        .map(|t| {
            let parts = store.partitions((&t.database, &t.schema, &t.name))?;
            table_row(store, &t, &parts)
        })
        .collect::<SfResult<Vec<_>>>()?;
    Ok(ShowResult {
        columns: SHOW_TABLES,
        rows,
    })
}

/// `SHOW TABLES HISTORY [IN ...]`: the kept versions of dropped tables too. Of
/// one name they are listed in the order in which they were dropped, and the
/// table that is there comes last (recorded 2027-01-01).
///
/// # Errors
/// Metadata store failures.
pub fn show_tables_history(
    store: &dyn MetadataStore,
    database: Option<&str>,
    schema: Option<&str>,
    filter: &ShowFilter,
) -> SfResult<ShowResult> {
    let versions = store.table_versions(database, schema)?;
    let rows = filter
        .apply(versions, |v| &v.table.name)
        .into_iter()
        .map(|v| {
            let mut row = table_row(store, &v.table, &v.partitions)?;
            let dropped_on = v.dropped_on.map_or(Value::Null, Value::timestamp_ltz);
            row.insert(DROPPED_ON, dropped_on);
            Ok(row)
        })
        .collect::<SfResult<Vec<_>>>()?;
    Ok(ShowResult {
        columns: SHOW_TABLES_HISTORY,
        rows,
    })
}

/// A table with these partitions, as `SHOW TABLES` has it.
fn table_row(
    store: &dyn MetadataStore,
    t: &Table,
    parts: &[crate::PartitionMeta],
) -> SfResult<Vec<Value>> {
    // rows / bytes: totals over the version's partitions.
    let total = |f: fn(&crate::PartitionMeta) -> u64| Value::Number {
        unscaled: parts.iter().map(|p| i128::from(f(p))).sum(),
        scale: 0,
    };
    Ok(vec![
        Value::timestamp_ltz(t.created_on),
        Value::text(&t.name),
        Value::text(&t.database),
        Value::text(&t.schema),
        Value::text(t.kind.as_show_kind()),
        Value::text(t.comment.as_deref().unwrap_or_default()),
        Value::text(t.settings.cluster_by.as_deref().unwrap_or_default()),
        total(|p| p.row_count),
        total(|p| p.bytes),
        Value::text(&t.owner),
        Value::text(retention::of_table(store, t)?.to_string()),
        Value::text(
            if t.settings.cluster_by.is_some() && !t.settings.recluster_suspended {
                "ON"
            } else {
                "OFF"
            },
        ),
        Value::text(if t.settings.change_tracking {
            "ON"
        } else {
            "OFF"
        }),
        Value::text("OFF"),
        Value::Null,
        Value::Null,
        yn(false),
        yn(t.settings.schema_evolution),
        Value::text("ROLE"),
        // is_event, is_hybrid, is_iceberg, is_dynamic, is_immutable, is_interactive
        yn(false),
        yn(false),
        yn(false),
        yn(false),
        yn(false),
        yn(false),
        // row_timestamp (the Terraform provider reads ON as enabled)
        Value::text("OFF"),
        // error_logging (recorded 2026-12-25: not Y or N), is_cluster_by_auto
        Value::text("OFF"),
        yn(false),
    ])
}

/// `DESCRIBE TABLE`.
///
/// # Errors
/// Metadata store failures.
pub fn describe_table(store: &dyn MetadataStore, table: &Table) -> SfResult<ShowResult> {
    let rows = table
        .columns
        .iter()
        .map(|c| {
            let default = match c.identity {
                Some(identity) => Some(identity.describe()),
                None => crate::sequence::shown_default(store, c)?,
            };
            Ok(vec![
                Value::text(&c.name),
                Value::text(c.ty.to_string()),
                Value::text("COLUMN"),
                yn(c.nullable),
                Value::opt_text(default),
                yn(c.primary_key),
                yn(c.unique),
                Value::Null,
                Value::Null,
                Value::opt_text(c.comment.clone()),
                Value::Null,
                Value::Null,
                Value::Null,
            ])
        })
        .collect::<SfResult<_>>()?;
    Ok(ShowResult {
        columns: DESCRIBE_TABLE,
        rows,
    })
}

/// `DESCRIBE` of a view with these columns.
#[must_use]
pub fn describe_columns(columns: &[ColumnDef]) -> ShowResult {
    let rows = columns
        .iter()
        .map(|c| {
            let mut row = vec![Value::Null; DESCRIBE_TABLE.len()];
            row[0] = Value::text(&c.name);
            row[1] = Value::text(c.ty.to_string());
            row[2] = Value::text("COLUMN");
            row[3] = yn(c.nullable);
            row[5] = yn(false);
            row[6] = yn(false);
            row[9] = Value::opt_text(c.comment.clone());
            row
        })
        .collect();
    ShowResult {
        columns: DESCRIBE_TABLE,
        rows,
    }
}

/// Columns of `SHOW OBJECTS` (recorded 2026-12-25).
pub const SHOW_OBJECTS: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("database_name"),
    text("schema_name"),
    text("kind"),
    text("comment"),
    text("cluster_by"),
    number("rows"),
    number("bytes"),
    text("owner"),
    text("retention_time"),
    text("owner_role_type"),
    text("is_hybrid"),
    text("is_dynamic"),
    text("is_iceberg"),
    text("is_interactive"),
];

/// Columns of `SHOW TERSE` for databases, schemas, tables, views and objects
/// (recorded 2026-12-25).
pub const SHOW_TERSE: [ShowColumn; 5] = [
    ltz("created_on"),
    text("name"),
    text("kind"),
    text("database_name"),
    text("schema_name"),
];

/// Columns of `SHOW COLUMNS` (recorded 2026-12-25).
pub const SHOW_COLUMNS: &[ShowColumn] = &[
    text("table_name"),
    text("schema_name"),
    text("column_name"),
    text("data_type"),
    text("null?"),
    text("default"),
    text("kind"),
    text("expression"),
    text("comment"),
    text("database_name"),
    text("autoincrement"),
    text("schema_evolution_record"),
    text("write_default"),
];

/// The value of the column `name` in `row`, a row of `from`.
fn value_of(from: &[ShowColumn], row: &[Value], name: &str) -> Value {
    from.iter()
        .position(|c| c.name == name)
        .and_then(|at| row.get(at).cloned())
        .unwrap_or(Value::Null)
}

/// `SHOW OBJECTS`: the rows of `SHOW TABLES` and `SHOW VIEWS` in one list. A
/// transient table is a `TABLE` here, and a view has 0 rows and bytes
/// (recorded 2026-12-25).
///
/// # Errors
/// Metadata store failures.
pub fn show_relations(
    store: &dyn MetadataStore,
    database: Option<&str>,
    schema: Option<&str>,
    filter: &ShowFilter,
) -> SfResult<ShowResult> {
    let unlimited = ShowFilter {
        limit: None,
        ..filter.clone()
    };
    let tables = show_tables(store, database, schema, &unlimited)?;
    let views = store.objects("VIEW", database, schema)?;
    // A temporary view is listed alone under its name, also where it hides a
    // table (recorded).
    let temporary: BTreeSet<[String; 3]> = views
        .iter()
        .filter(|view| crate::information_schema::is_temporary_view(view))
        .map(|view| {
            let key = &view.key;
            [
                key.database.clone().unwrap_or_default(),
                key.schema.clone().unwrap_or_default(),
                key.name.clone(),
            ]
        })
        .collect();
    let named = |columns: &[ShowColumn], row: &[Value]| {
        ["database_name", "schema_name", "name"].map(|name| match value_of(columns, row, name) {
            Value::Text(text) => text,
            _ => String::new(),
        })
    };
    let views = show_views(store, views, database, schema, &unlimited)?;
    let mut rows: Vec<Vec<Value>> = Vec::new();
    for (shown, is_view) in [(&tables, false), (&views, true)] {
        for row in &shown.rows {
            let temporary = temporary.contains(&named(shown.columns, row));
            if temporary && !is_view {
                continue;
            }
            rows.push(
                SHOW_OBJECTS
                    .iter()
                    .map(|column| match column.name {
                        "kind" if temporary => Value::text("TEMP VIEW"),
                        "kind" if is_view => Value::text("VIEW"),
                        "kind"
                            if value_of(shown.columns, row, "kind") == Value::text("TRANSIENT") =>
                        {
                            Value::text("TABLE")
                        }
                        "rows" | "bytes" if is_view => Value::Number {
                            unscaled: 0,
                            scale: 0,
                        },
                        "cluster_by" if is_view => Value::text(""),
                        "retention_time" if is_view => Value::text(RETENTION),
                        name if is_view && name.starts_with("is_") => yn(false),
                        name => value_of(shown.columns, row, name),
                    })
                    .collect(),
            );
        }
    }
    rows.sort_by_cached_key(|row| named(SHOW_OBJECTS, row));
    rows.truncate(filter.limit.unwrap_or(usize::MAX));
    Ok(ShowResult {
        columns: SHOW_OBJECTS,
        rows,
    })
}

/// `data_type` in `SHOW COLUMNS`: the type as the drivers know it, in JSON.
fn type_json(ty: SfType, nullable: bool) -> String {
    let sized = |name: &str, length: u32, bytes: u32, fixed: bool| {
        format!(
            r#"{{"type":"{name}","length":{length},"byteLength":{bytes},"nullable":{nullable},"fixed":{fixed}}}"#
        )
    };
    let timed = |name: &str, scale: u8| {
        format!(r#"{{"type":"{name}","precision":0,"scale":{scale},"nullable":{nullable}}}"#)
    };
    let plain = |name: &str| format!(r#"{{"type":"{name}","nullable":{nullable}}}"#);
    match ty {
        SfType::Number { precision, scale } => format!(
            r#"{{"type":"FIXED","precision":{precision},"scale":{scale},"nullable":{nullable}}}"#
        ),
        SfType::Float => plain("REAL"),
        SfType::Varchar { length } => sized(
            "TEXT",
            length,
            length.saturating_mul(4).min(134_217_728),
            false,
        ),
        SfType::Binary { length } => sized("BINARY", length, length, true),
        SfType::Boolean => plain("BOOLEAN"),
        SfType::Date => plain("DATE"),
        SfType::Time { scale } => timed("TIME", scale),
        SfType::TimestampNtz { scale } => timed("TIMESTAMP_NTZ", scale),
        SfType::TimestampLtz { scale } => timed("TIMESTAMP_LTZ", scale),
        SfType::TimestampTz { scale } => timed("TIMESTAMP_TZ", scale),
        SfType::Variant => plain("VARIANT"),
        SfType::Object => plain("OBJECT"),
        SfType::Array => plain("ARRAY"),
        SfType::Uuid => plain("UUID"),
        SfType::Unknown(text) => plain(&text.replace('\\', "\\\\").replace('"', "\\\"")),
    }
}

/// A row of `SHOW COLUMNS` for a column of `[database, schema, table]`.
fn column_row(
    [database, schema, table]: [&str; 3],
    (name, ty, nullable): (&str, SfType, bool),
    (default, autoincrement): (&str, &str),
    (kind, comment): (&str, &str),
) -> Vec<Value> {
    vec![
        Value::text(table),
        Value::text(schema),
        Value::text(name),
        Value::text(type_json(ty, nullable)),
        Value::text(if nullable { "true" } else { "NOT_NULL" }),
        Value::text(default),
        Value::text(kind),
        Value::text(""),
        Value::text(comment),
        Value::text(database),
        Value::text(autoincrement),
        Value::Null,
        Value::Null,
    ]
}

/// `SHOW COLUMNS` for `tables`. The sequence of an identity column or of a
/// default is in `autoincrement`, any other default in `default` (recorded
/// 2026-12-25).
///
/// # Errors
/// Metadata store failures.
pub fn show_columns(
    store: &dyn MetadataStore,
    tables: &[Table],
    filter: &ShowFilter,
) -> SfResult<ShowResult> {
    let mut rows = Vec::new();
    for t in tables {
        for c in &t.columns {
            let sequence = c
                .default
                .as_deref()
                .is_some_and(|d| crate::sequence::default_sequence(d).is_some());
            let default = crate::sequence::shown_default(store, c)?.unwrap_or_default();
            let (default, autoincrement) = match c.identity {
                Some(identity) => (String::new(), identity.describe()),
                None if sequence => (String::new(), default),
                None => (default, String::new()),
            };
            rows.push(column_row(
                [&t.database, &t.schema, &t.name],
                (&c.name, c.ty, c.nullable),
                (&default, &autoincrement),
                ("COLUMN", c.comment.as_deref().unwrap_or("")),
            ));
        }
    }
    Ok(kept_columns(rows, filter))
}

/// `SHOW COLUMNS` for views of the `INFORMATION_SCHEMA` of `database`.
/// Snowflake has a comment for each column.
#[must_use]
pub fn show_own_columns(
    database: &str,
    views: &[&information_schema::View],
    filter: &ShowFilter,
) -> ShowResult {
    let rows = views
        .iter()
        .flat_map(|view| {
            view.columns.iter().map(|c| {
                column_row(
                    [database, information_schema::SCHEMA, view.name],
                    (c.name, c.declared, c.declared_nullable),
                    ("", ""),
                    ("VIEW_COLUMN", ""),
                )
            })
        })
        .collect();
    kept_columns(rows, filter)
}

/// The rows of `SHOW COLUMNS` that pass `filter`, which is about the columns'
/// names. Snowflake accepts `LIMIT` here and ignores it (recorded 2026-12-25).
fn kept_columns(rows: Vec<Vec<Value>>, filter: &ShowFilter) -> ShowResult {
    let filter = ShowFilter {
        limit: None,
        after: None,
        ..filter.clone()
    };
    let rows = filter.apply(rows, |row| match &row[2] {
        Value::Text(name) => name,
        _ => "",
    });
    ShowResult {
        columns: SHOW_COLUMNS,
        rows,
    }
}

/// Columns of `SHOW PRIMARY KEYS` and `SHOW UNIQUE KEYS` (recorded
/// 2026-12-25).
pub const SHOW_KEYS: &[ShowColumn] = &[
    ltz("created_on"),
    text("database_name"),
    text("schema_name"),
    text("table_name"),
    text("column_name"),
    number9("key_sequence"),
    text("constraint_name"),
    text("rely"),
    text("comment"),
];

/// Columns of `SHOW IMPORTED KEYS` and `SHOW EXPORTED KEYS` (recorded
/// 2026-12-25).
pub const SHOW_FOREIGN_KEYS: &[ShowColumn] = &[
    ltz("created_on"),
    text("pk_database_name"),
    text("pk_schema_name"),
    text("pk_table_name"),
    text("pk_column_name"),
    text("fk_database_name"),
    text("fk_schema_name"),
    text("fk_table_name"),
    text("fk_column_name"),
    number9("key_sequence"),
    text("update_rule"),
    text("delete_rule"),
    text("fk_name"),
    text("pk_name"),
    text("deferrability"),
    text("rely"),
    text("comment"),
];

fn key_sequence(at: usize) -> Value {
    Value::Number {
        unscaled: i128::try_from(at + 1).unwrap_or(i128::MAX),
        scale: 0,
    }
}

/// `SHOW PRIMARY KEYS` or `SHOW UNIQUE KEYS` (`kind`) of `tables`: a row for
/// each column of a key, in the key's order.
#[must_use]
pub fn show_keys(tables: &[Table], kind: &ConstraintKind) -> ShowResult {
    let mut rows = Vec::new();
    for t in tables {
        for key in t.constraints.iter().filter(|c| c.kind == *kind) {
            for (at, column) in key.columns.iter().enumerate() {
                rows.push(vec![
                    Value::timestamp_ltz(key.created_on()),
                    Value::text(&t.database),
                    Value::text(&t.schema),
                    Value::text(&t.name),
                    Value::text(column),
                    key_sequence(at),
                    Value::text(&key.name),
                    Value::text(if key.rely { "true" } else { "false" }),
                    Value::opt_text(key.comment.clone()),
                ]);
            }
        }
    }
    ShowResult {
        columns: SHOW_KEYS,
        rows,
    }
}

/// The foreign keys of `tables` that `wanted` picks by the table they refer
/// to, as `SHOW IMPORTED KEYS` and `SHOW EXPORTED KEYS` show them.
///
/// # Errors
/// Metadata store failures.
pub fn show_foreign_keys(
    store: &dyn MetadataStore,
    tables: &[Table],
    wanted: impl Fn(&TableName, i64) -> bool,
) -> SfResult<ShowResult> {
    let mut rows = Vec::new();
    for t in tables {
        for c in &t.constraints {
            let ConstraintKind::ForeignKey {
                table,
                key,
                columns,
                made,
            } = &c.kind
            else {
                continue;
            };
            let [database, schema, name] = table;
            if !wanted(table, *made) || !is_alive(store, c)? {
                continue;
            }
            for (at, (own, theirs)) in c.columns.iter().zip(columns).enumerate() {
                rows.push(vec![
                    Value::timestamp_ltz(c.created_on()),
                    Value::text(database),
                    Value::text(schema),
                    Value::text(name),
                    Value::text(theirs),
                    Value::text(&t.database),
                    Value::text(&t.schema),
                    Value::text(&t.name),
                    Value::text(own),
                    key_sequence(at),
                    Value::text("NO ACTION"),
                    Value::text("NO ACTION"),
                    Value::text(&c.name),
                    Value::text(key),
                    Value::text("NOT DEFERRABLE"),
                    Value::text(if c.rely { "true" } else { "false" }),
                    Value::opt_text(c.comment.clone()),
                ]);
            }
        }
    }
    Ok(ShowResult {
        columns: SHOW_FOREIGN_KEYS,
        rows,
    })
}

/// Columns of `SHOW VIEWS` (recorded 2026-12-25).
pub const SHOW_VIEWS: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("reserved"),
    text("database_name"),
    text("schema_name"),
    text("owner"),
    text("comment"),
    text("text"),
    text("is_secure"),
    text("is_materialized"),
    text("owner_role_type"),
    text("change_tracking"),
];

/// `SHOW VIEWS`: `objects`, the stored views, and the views of each
/// `INFORMATION_SCHEMA` in the scope, which Snowflake lists too, without an
/// owner and as created in 1970.
fn show_views(
    store: &dyn MetadataStore,
    objects: Vec<CatalogObject>,
    database: Option<&str>,
    schema: Option<&str>,
    filter: &ShowFilter,
) -> SfResult<ShowResult> {
    let mut views: Vec<((String, String, String), Option<CatalogObject>)> = objects
        .into_iter()
        .map(|o| {
            let part = |p: &Option<String>| p.clone().unwrap_or_default();
            let name = (
                part(&o.key.database),
                part(&o.key.schema),
                o.key.name.clone(),
            );
            (name, Some(o))
        })
        .collect();
    if schema.is_none_or(|s| s == information_schema::SCHEMA) {
        for db in store.databases()? {
            if database.is_none_or(|d| d == db.name) {
                views.extend(information_schema::VIEWS.iter().map(|view| {
                    let schema = information_schema::SCHEMA.to_string();
                    ((db.name.clone(), schema, view.name.to_string()), None)
                }));
            }
        }
    }
    views.sort_by(|a, b| a.0.cmp(&b.0));
    let rows = filter
        .apply(views, |((_, _, name), _)| name)
        .into_iter()
        .map(|((database, schema, name), view)| {
            let view = view.as_ref();
            let created = view.map_or(Timestamp::from_micros(0), |v| v.created_on);
            let text = view.and_then(|v| typed::view_text(v, false));
            let secure = view.is_some_and(information_schema::is_secure);
            vec![
                Value::timestamp_ltz(created),
                Value::text(name),
                Value::text(""),
                Value::text(database),
                Value::text(schema),
                Value::text(view.map_or("", |v| &v.owner)),
                Value::text(view.and_then(|v| v.comment.as_deref()).unwrap_or("")),
                Value::text(text.unwrap_or_default()),
                Value::text(if secure { "true" } else { "false" }),
                Value::text("false"),
                Value::text(if view.is_some() { "ROLE" } else { "" }),
                Value::text("OFF"),
            ]
        })
        .collect();
    Ok(ShowResult {
        columns: SHOW_VIEWS,
        rows,
    })
}

/// `DESCRIBE VIEW` of a view of `INFORMATION_SCHEMA`: the columns as they are
/// declared. Snowflake has a comment for each.
#[must_use]
pub fn describe_own_view(view: &information_schema::View) -> ShowResult {
    let rows = view
        .columns
        .iter()
        .map(|c| {
            let mut row = vec![Value::Null; DESCRIBE_TABLE.len()];
            row[0] = Value::text(c.name);
            row[1] = Value::text(c.declared.to_string());
            row[2] = Value::text("COLUMN");
            row[3] = yn(c.declared_nullable);
            row[5] = yn(false);
            row[6] = yn(false);
            row
        })
        .collect();
    ShowResult {
        columns: DESCRIBE_TABLE,
        rows,
    }
}

/// Generic `SHOW <objects>` columns for account-level objects (L1: the
/// type-specific columns come with each type's L2 work).
pub const SHOW_ACCOUNT_OBJECTS: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("owner"),
    text("comment"),
    text("owner_role_type"),
];

/// Generic `SHOW <objects>` columns for database-level objects.
pub const SHOW_DATABASE_OBJECTS: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("database_name"),
    text("owner"),
    text("comment"),
    text("owner_role_type"),
];

/// Generic `SHOW <objects>` columns for schema-level objects.
pub const SHOW_SCHEMA_OBJECTS: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("database_name"),
    text("schema_name"),
    text("owner"),
    text("comment"),
    text("owner_role_type"),
];

/// Columns of `SHOW STAGES` (recorded 2026-12-30, #1317).
pub const SHOW_STAGES: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("database_name"),
    text("schema_name"),
    text("url"),
    text("has_credentials"),
    text("has_encryption_key"),
    text("owner"),
    text("comment"),
    text("region"),
    text("type"),
    text("cloud"),
    text("notification_channel"),
    text("storage_integration"),
    text("endpoint"),
    text("owner_role_type"),
    text("directory_enabled"),
];

/// Columns of `SHOW SCHEMA VARIABLES` (recorded in #241).
pub const SHOW_SCHEMA_VARIABLES: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("database_name"),
    text("schema_name"),
    text("data_type"),
    text("value"),
    text("default"),
    text("is_constant"),
    text("owner"),
    text("comment"),
    text("owner_role_type"),
];

/// Generic `DESCRIBE <object>` columns: one row per property.
pub const DESCRIBE_OBJECT: &[ShowColumn] = &[text("property"), text("value")];

/// Columns of `DESCRIBE { MASKING | ROW ACCESS } POLICY` (recorded 2026-12-30).
pub const DESCRIBE_POLICY: &[ShowColumn] = &[
    text("name"),
    text("signature"),
    text("return_type"),
    text("body"),
];

/// `SHOW <objects>` for a generic type. When `ty` shares storage with a broader
/// type (`SHOW STORAGE INTEGRATIONS`), only objects created as `ty` are listed.
///
/// # Errors
/// When the store fails.
pub fn show_objects(
    store: &dyn MetadataStore,
    ty: &ObjectType,
    database: Option<&str>,
    schema: Option<&str>,
    filter: &ShowFilter,
    session: typed::Session<'_>,
) -> SfResult<ShowResult> {
    let objects: Vec<CatalogObject> = store
        .objects(ty.storage_name(), database, schema)?
        .into_iter()
        .filter(|o| ty.stored_as.is_none() || o.subtype.as_deref() == Some(ty.name))
        .collect();
    if ty.storage_name() == crate::sequence::KIND {
        return crate::sequence::show(&filter.apply(objects, |o| &o.key.name));
    }
    if ty.name == "VIEW" {
        return show_views(store, objects, database, schema, filter);
    }
    if typed::is_typed(ty.storage_name()) {
        let kept = filter.apply(objects, |o| &o.key.name);
        if let Some(mut result) = typed::show(ty.storage_name(), &kept, session) {
            if ty.storage_name() == crate::grant::ROLE {
                typed::count_role_grants(&mut result.rows, &store.grants()?);
            }
            return Ok(result);
        }
        return Err(snowmock_core::SfError::internal(
            "typed SHOW without output",
        ));
    }
    if ty.name == "FUNCTION" || ty.name == "PROCEDURE" {
        return Ok(show_routines(
            ty.name,
            &filter.apply(objects, |o| &o.key.name),
        ));
    }
    if ty.name == "VARIABLE" {
        return Ok(show_schema_variables(
            filter.apply(objects, |o| &o.key.name),
        ));
    }
    let columns = match ty.scope {
        Scope::Account => SHOW_ACCOUNT_OBJECTS,
        Scope::Database => SHOW_DATABASE_OBJECTS,
        Scope::Schema => SHOW_SCHEMA_OBJECTS,
    };
    let rows = filter
        .apply(objects, |o| &o.key.name)
        .into_iter()
        .map(|o| {
            let name = format!("{}{}", o.key.name, o.key.signature);
            let mut row = vec![Value::timestamp_ltz(o.created_on), Value::text(name)];
            if ty.scope != Scope::Account {
                row.push(Value::opt_text(o.key.database.clone()));
            }
            if ty.scope == Scope::Schema {
                row.push(Value::opt_text(o.key.schema.clone()));
            }
            row.extend([
                Value::text(o.owner),
                Value::text(o.comment.unwrap_or_default()),
                Value::text("ROLE"),
            ]);
            row
        })
        .collect();
    Ok(ShowResult { columns, rows })
}

/// The columns of `SHOW FUNCTIONS` (recorded 2026-12-26). `SHOW PROCEDURES`
/// has those up to `external_access_integrations`.
pub const SHOW_FUNCTIONS: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("schema_name"),
    text("is_builtin"),
    text("is_aggregate"),
    text("is_ansi"),
    number9("min_num_arguments"),
    number9("max_num_arguments"),
    text("arguments"),
    text("description"),
    text("catalog_name"),
    text("is_table_function"),
    text("valid_for_clustering"),
    text("is_secure"),
    text("secrets"),
    text("external_access_integrations"),
    text("is_external_function"),
    text("language"),
    text("is_memoizable"),
    text("is_data_metric"),
    text("is_ai_function"),
];

/// How many columns of [`SHOW_FUNCTIONS`] `SHOW PROCEDURES` has.
const PROCEDURE_COLUMNS: usize = 16;

/// How many types `(NUMBER, VECTOR(FLOAT, 3))` lists.
fn argument_count(types: &str) -> i128 {
    let (mut depth, mut commas) = (0_i32, 0);
    for c in types.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 1 => commas += 1,
            _ => {}
        }
    }
    if types.len() <= 2 { 0 } else { commas + 1 }
}

/// `SHOW FUNCTIONS` and `SHOW PROCEDURES`, with `USER` or without: Snowflake's
/// own are not listed.
fn show_routines(kind: &str, routines: &[CatalogObject]) -> ShowResult {
    let columns = if kind == "PROCEDURE" {
        &SHOW_FUNCTIONS[..PROCEDURE_COLUMNS]
    } else {
        SHOW_FUNCTIONS
    };
    let rows = routines
        .iter()
        .map(|o| {
            let fact = |key: &str| o.properties.get(key).map(String::as_str);
            let types = fact(routine::TYPES).unwrap_or(&o.key.signature);
            let count = argument_count(types);
            let returns = fact(routine::RETURNS).unwrap_or_default();
            let is_table = returns.starts_with("TABLE ");
            // A type is shown without its length or precision, but
            // `VECTOR(FLOAT, 3)` and `ARRAY(NUMBER)` as they are.
            let returned = if returns.parse::<SfType>().is_ok() {
                returns.split('(').next().unwrap_or_default()
            } else {
                returns
            };
            let of_kind = |subtype: &str| yn(o.subtype.as_deref() == Some(subtype));
            let count = || Value::Number {
                unscaled: count,
                scale: 0,
            };
            let mut row = vec![
                Value::timestamp_ltz(o.created_on),
                Value::text(&o.key.name),
                Value::opt_text(o.key.schema.clone()),
                yn(false),
                yn(false),
                yn(false),
                count(),
                // The same number, also when some have defaults.
                count(),
                Value::text(format!("{}{types} RETURN {returned}", o.key.name)),
                Value::text(
                    o.comment
                        .clone()
                        .unwrap_or_else(|| format!("user-defined {}", kind.to_ascii_lowercase())),
                ),
                Value::opt_text(o.key.database.clone()),
                yn(is_table),
                yn(false),
                yn(information_schema::is_secure(o)),
                Value::text(""),
                Value::text(""),
                of_kind("EXTERNAL FUNCTION"),
                Value::text(fact(routine::LANGUAGE).unwrap_or("SQL")),
                yn(fact(routine::MEMOIZABLE) == Some("TRUE")),
                of_kind("DATA METRIC FUNCTION"),
                yn(false),
            ];
            row.truncate(columns.len());
            row
        })
        .collect();
    ShowResult { columns, rows }
}

/// `SHOW SCHEMA VARIABLES`. snowmock stores no data type, value or default
/// for these objects, so those columns are NULL.
fn show_schema_variables(objects: Vec<CatalogObject>) -> ShowResult {
    let rows = objects
        .into_iter()
        .map(|o| {
            vec![
                Value::timestamp_ltz(o.created_on),
                Value::text(&o.key.name),
                Value::opt_text(o.key.database.clone()),
                Value::opt_text(o.key.schema.clone()),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::text(o.owner),
                Value::text(o.comment.unwrap_or_default()),
                Value::text("ROLE"),
            ]
        })
        .collect();
    ShowResult {
        columns: SHOW_SCHEMA_VARIABLES,
        rows,
    }
}

/// `DESCRIBE <object>`: the type-specific output for typed objects (see
/// [`crate::typed`]), otherwise identity, owner, comment, every property
/// (except snowmock's own `snowmock.*` state), and the definition if any.
#[must_use]
pub fn describe_object(o: &CatalogObject) -> ShowResult {
    if let Some(typed) = typed::describe(o) {
        return typed;
    }
    let mut rows = vec![vec![Value::text("name"), Value::text(&o.key.name)]];
    let mut push = |k: &str, v: Option<String>| {
        rows.push(vec![Value::text(k), Value::opt_text(v)]);
    };
    if let Some(db) = &o.key.database {
        push("database_name", Some(db.clone()));
    }
    if let Some(sc) = &o.key.schema {
        push("schema_name", Some(sc.clone()));
    }
    if !o.key.signature.is_empty() {
        push("signature", Some(o.key.signature.clone()));
    }
    if let Some(t) = &o.subtype {
        push("type", Some(t.clone()));
    }
    push("owner", Some(o.owner.clone()));
    push("comment", o.comment.clone());
    for (k, v) in o
        .properties
        .iter()
        .filter(|(k, _)| !k.starts_with("snowmock."))
    {
        push(&k.to_ascii_lowercase(), Some(v.clone()));
    }
    if let Some(d) = &o.definition {
        push("definition", Some(d.clone()));
    }
    ShowResult {
        columns: DESCRIBE_OBJECT,
        rows,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Golden {
        command: String,
        verified: bool,
        columns: Vec<GoldenColumn>,
    }

    #[derive(Deserialize)]
    struct GoldenColumn {
        name: String,
        #[serde(rename = "type")]
        ty: String,
        nullable: bool,
    }

    /// Compares names, types and nullability in order. snowmock reports every
    /// SHOW / DESCRIBE column as nullable (see `snowmock-service`), as Snowflake does.
    fn assert_matches_golden(columns: &[ShowColumn], yaml: &str) {
        let golden: Golden = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(golden.verified, "{}: not verified", golden.command);
        let ours: Vec<(String, String, bool)> = columns
            .iter()
            .map(|c| (c.name.to_string(), c.ty.to_string(), true))
            .collect();
        let theirs: Vec<(String, String, bool)> = golden
            .columns
            .into_iter()
            .map(|c| (c.name, c.ty, c.nullable))
            .collect();
        assert_eq!(ours, theirs, "{}", golden.command);
    }

    #[test]
    fn typed_outputs_match_golden() {
        for (columns, yaml) in [
            (
                typed::SHOW_WAREHOUSES,
                include_str!("../../../registry/schemas/show_warehouses.yaml"),
            ),
            (
                typed::SHOW_ROLES,
                include_str!("../../../registry/schemas/show_roles.yaml"),
            ),
            (
                typed::SHOW_USERS,
                include_str!("../../../registry/schemas/show_users.yaml"),
            ),
            (
                typed::DESCRIBE_USER,
                include_str!("../../../registry/schemas/describe_user.yaml"),
            ),
            (
                typed::DESCRIBE_WAREHOUSE,
                include_str!("../../../registry/schemas/describe_warehouse.yaml"),
            ),
            (
                crate::parameters::SHOW_PARAMETERS,
                include_str!("../../../registry/schemas/show_parameters.yaml"),
            ),
        ] {
            assert_matches_golden(columns, yaml);
        }
    }

    #[test]
    fn show_schema_variables_matches_golden() {
        assert_matches_golden(
            SHOW_SCHEMA_VARIABLES,
            include_str!("../../../registry/schemas/show_schema_variables.yaml"),
        );
    }

    #[test]
    fn shows_of_what_schemas_hold_match_golden() {
        assert_matches_golden(
            crate::sequence::SHOW_SEQUENCES,
            include_str!("../../../registry/schemas/show_sequences.yaml"),
        );
        assert_matches_golden(
            SHOW_VIEWS,
            include_str!("../../../registry/schemas/show_views.yaml"),
        );
        assert_matches_golden(
            SHOW_STAGES,
            include_str!("../../../registry/schemas/show_stages.yaml"),
        );
        assert_matches_golden(
            SHOW_OBJECTS,
            include_str!("../../../registry/schemas/show_objects.yaml"),
        );
        assert_matches_golden(
            SHOW_COLUMNS,
            include_str!("../../../registry/schemas/show_columns.yaml"),
        );
        assert_matches_golden(
            SHOW_KEYS,
            include_str!("../../../registry/schemas/show_primary_keys.yaml"),
        );
        assert_matches_golden(
            SHOW_FOREIGN_KEYS,
            include_str!("../../../registry/schemas/show_imported_keys.yaml"),
        );
    }

    #[test]
    fn show_databases_matches_golden() {
        assert_matches_golden(
            SHOW_DATABASES,
            include_str!("../../../registry/schemas/show_databases.yaml"),
        );
    }

    #[test]
    fn show_schemas_matches_golden() {
        assert_matches_golden(
            SHOW_SCHEMAS,
            include_str!("../../../registry/schemas/show_schemas.yaml"),
        );
    }

    #[test]
    fn show_tables_matches_golden() {
        assert_matches_golden(
            SHOW_TABLES,
            include_str!("../../../registry/schemas/show_tables.yaml"),
        );
    }

    #[test]
    fn describe_table_matches_golden() {
        assert_matches_golden(
            DESCRIBE_TABLE,
            include_str!("../../../registry/schemas/describe_table.yaml"),
        );
    }

    #[test]
    fn like_patterns() {
        assert!(like_matches("%", ""));
        assert!(like_matches("A%", "ANALYTICS"));
        assert!(like_matches("%LY%", "ANALYTICS"));
        assert!(like_matches("A_ALYTICS", "ANALYTICS"));
        assert!(!like_matches("B%", "ANALYTICS"));
        assert!(!like_matches("A_", "ABC"));
    }

    #[test]
    fn filter_is_case_insensitive_for_like_only() {
        let f = ShowFilter {
            like: Some("%test%".into()),
            ..ShowFilter::default()
        };
        assert!(f.keeps("MY_TEST_DB"));
        let f = ShowFilter {
            starts_with: Some("my".into()),
            ..ShowFilter::default()
        };
        assert!(!f.keeps("MY_DB"));
    }
}
