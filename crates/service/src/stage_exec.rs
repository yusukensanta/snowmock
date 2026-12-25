//! Staged files: `PUT`, `GET`, `LIST`, `REMOVE` and `COPY INTO <table>` (see
//! `docs/internals/stages.md`).
//!
//! The service resolves a stage location against the session and the catalog
//! (cloud services), keeps the files in the stage store (storage), and for a
//! `COPY` has the engine read them and write the table's new partitions
//! (compute). A `PUT` and a `GET` move no bytes here: the answer tells the
//! driver where to upload to or download from, and the transfer goes over
//! HTTP through [`Service::stage_put`] and [`Service::stage_read`].

use std::collections::BTreeMap;
use std::fmt::Write;

use snowmock_catalog::object_types::{self, ObjectType};
use snowmock_catalog::parameters;
use snowmock_catalog::{CatalogObject, LoadedFile, Table};
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value, civil};
use snowmock_exec::load::{self, Compression, CsvFormat};
use snowmock_sql::stage::{
    CopyInto, CopyItem, Get, InferSchema, List, OptionValue, Options, Put, Remove, StageLocation,
    StageRef, format_options, list_items, object_name,
};
use snowmock_sql::{Compiled, ObjName};
use snowmock_storage::stage::{StageStore, StagedFile};
use snowmock_storage::stage::{parquet_schema, read_parquet};

use crate::catalog_exec::{CatalogExec, Output};
use crate::txn::Transaction;
use crate::{Bind, Column, Mode, Service};

/// What a `PUT` answers: where the driver uploads the files, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// The local file or pattern, as written after `file://`.
    pub source: String,
    /// The key that the files go under in the stage store: the uploaded file
    /// `name` becomes the staged file `<location>/<name>`.
    pub location: String,
    /// `PARALLEL`: how many threads the driver may use.
    pub parallel: u32,
    /// `AUTO_COMPRESS`: whether the driver gzips files that aren't compressed.
    pub auto_compress: bool,
    /// `SOURCE_COMPRESSION`, lower-case, as drivers expect it.
    pub source_compression: String,
    /// `OVERWRITE`: whether a file that is already staged is replaced.
    pub overwrite: bool,
}

/// What a `GET` answers: which staged files the driver downloads, and where to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// The files, as paths below `location`.
    pub files: Vec<String>,
    /// The key of the stage in the stage store: the file `path` is the staged
    /// file `<location>/<path>`.
    pub location: String,
    /// The local directory, as written after `file://`.
    pub target: String,
    /// `PARALLEL`: how many threads the driver may use.
    pub parallel: u32,
}

/// What a statement asks the driver to do instead of returning rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transfer {
    /// A `PUT`.
    Upload(Upload),
    /// A `GET`.
    Download(Download),
}

/// The values of `SOURCE_COMPRESSION`.
const SOURCE_COMPRESSIONS: [&str; 9] = [
    "AUTO_DETECT",
    "GZIP",
    "BZ2",
    "BROTLI",
    "ZSTD",
    "DEFLATE",
    "RAW_DEFLATE",
    "LZO",
    "NONE",
];

/// A stage as the stage store and `LIST` see it.
struct Stage {
    /// The key of the stage's files in the stage store.
    root: String,
    /// What `LIST` puts before a file's path: a named stage's name in lower
    /// case and a `/`; nothing for a user's or a table's stage.
    shown: String,
    /// The named stage's object, for its file format.
    object: Option<CatalogObject>,
}

/// A staged file that a statement selected.
struct Selected {
    file: StagedFile,
    /// Its name as `LIST` and `COPY` report it.
    shown: String,
}

fn not_found(kind: &str, name: &str) -> SfError {
    SfError::new(
        "002003",
        "02000",
        format!("SQL compilation error:\n{kind} '{name}' does not exist or not authorized."),
    )
}

/// One name as a segment of a key: anything but ASCII letters, digits, `_` and
/// `-` is written as `%XX`, so that no name can add a segment or be `..`.
fn segment(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The path of a location as a key prefix: without a `/` at either end.
fn clean_path(path: &str) -> SfResult<&str> {
    let trimmed = path.trim_matches('/');
    if !trimmed.is_empty()
        && trimmed
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == ".." || s.contains(['\n', '\r']))
    {
        return Err(SfError::not_supported(format!(
            "a stage path with an empty, '.' or '..' part ('{path}')"
        )));
    }
    Ok(trimmed)
}

fn text(v: impl Into<String>) -> Value {
    Value::Text(v.into())
}

fn number(n: u64) -> Value {
    Value::Number {
        unscaled: i128::from(n),
        scale: 0,
    }
}

fn column(name: &str, ty: SfType) -> Column {
    Column {
        name: name.to_string(),
        ty,
        nullable: true,
    }
}

const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A time as `LIST` shows it: `Thu, 25 Dec 2026 06:00:00 GMT`.
fn http_date(at: Timestamp) -> String {
    let seconds = at.as_micros().div_euclid(1_000_000);
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (year, month, day) = civil::civil_from_days(days);
    let weekday = DAYS[usize::try_from(days.rem_euclid(7)).unwrap_or(0)];
    let month = MONTHS[usize::try_from(month - 1).unwrap_or(0).min(11)];
    format!(
        "{weekday}, {day:02} {month} {year} {:02}:{:02}:{:02} GMT",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    )
}

/// An option's value as a word in upper case; a string constant counts too,
/// as Snowflake takes `'TRUE'` and `TRUE` alike.
fn word(key: &str, value: &OptionValue) -> SfResult<String> {
    match value {
        OptionValue::Word(w) | OptionValue::Text(w) => Ok(w.to_ascii_uppercase()),
        _ => Err(invalid(key, "a list")),
    }
}

fn invalid(key: &str, found: &str) -> SfError {
    SfError::new(
        "001008",
        "22023",
        format!("SQL compilation error:\ninvalid value [{found}] for parameter '{key}'"),
    )
}

/// `PARALLEL`: 1 to 99.
fn parallel(key: &str, value: &OptionValue) -> SfResult<u32> {
    let n = word(key, value)?;
    n.parse()
        .ok()
        .filter(|n| (1..=99).contains(n))
        .ok_or_else(|| invalid(key, &n))
}

fn boolean(key: &str, value: &OptionValue) -> SfResult<bool> {
    match word(key, value)?.as_str() {
        "TRUE" => Ok(true),
        "FALSE" => Ok(false),
        other => Err(invalid(key, other)),
    }
}

/// A value that only one setting is supported for.
fn only(key: &str, value: &OptionValue, supported: &[&str]) -> SfResult<()> {
    let found = word(key, value)?;
    if supported.contains(&found.as_str()) {
        Ok(())
    } else {
        Err(SfError::not_supported(format!("{key} = {found}")))
    }
}

/// A character option: one character, or `NONE` for none.
fn character(key: &str, value: &OptionValue) -> SfResult<Option<char>> {
    match value {
        OptionValue::Word(w) if w.eq_ignore_ascii_case("NONE") => Ok(None),
        OptionValue::Word(w) | OptionValue::Text(w) => {
            let mut chars = w.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Ok(Some(c)),
                _ => Err(SfError::not_supported(format!(
                    "{key} = '{w}' (only one character is supported)"
                ))),
            }
        }
        _ => Err(invalid(key, "a list")),
    }
}

/// How the files of a `COPY` are read.
enum FileFormat {
    Csv(CsvFormat),
    Parquet {
        /// `BINARY_AS_TEXT`: bytes without a string type are text.
        binary_as_text: bool,
    },
}

/// The format that file format options describe: by their `TYPE`, CSV when
/// there is none.
fn file_format(options: &Options) -> SfResult<FileFormat> {
    let ty = options
        .iter()
        .find(|(key, _)| key == "TYPE")
        .map(|(key, value)| word(key, value))
        .transpose()?;
    match ty.as_deref() {
        None | Some("CSV") => csv_format(options).map(FileFormat::Csv),
        Some("PARQUET") => parquet_format(options),
        Some(other) => Err(SfError::not_supported(format!(
            "COPY from files of TYPE = {other}"
        ))),
    }
}

/// The options of a Parquet file format. A Parquet file says itself how it
/// is compressed, so `COMPRESSION` changes nothing.
fn parquet_format(options: &Options) -> SfResult<FileFormat> {
    let mut binary_as_text = true;
    for (key, value) in options {
        let key = key.as_str();
        match key {
            "TYPE" => {}
            // Only how the file is read, not what comes out.
            "USE_VECTORIZED_SCANNER" => {
                boolean(key, value)?;
            }
            "COMPRESSION" => only(key, value, &["AUTO", "SNAPPY", "NONE"])?,
            "BINARY_AS_TEXT" => binary_as_text = boolean(key, value)?,
            "USE_LOGICAL_TYPE" => only(key, value, &["TRUE"])?,
            "TRIM_SPACE" | "REPLACE_INVALID_CHARACTERS" => only(key, value, &["FALSE"])?,
            other => {
                return Err(SfError::not_supported(format!(
                    "the Parquet file format option {other}"
                )));
            }
        }
    }
    Ok(FileFormat::Parquet { binary_as_text })
}

/// Where the value of a target column comes from in a record.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// The field at this index of a CSV record.
    Field(usize),
    /// The element of this name of a Parquet record.
    Element(String),
}

/// How the records of a file become rows of the target columns.
enum Plan {
    /// A CSV record's fields are the columns, in order.
    Positional,
    /// A transformation: one source for each column.
    Items(Vec<Source>),
    /// `MATCH_BY_COLUMN_NAME`: a column takes the element of its name.
    ByName { case_sensitive: bool },
}

/// The plan for a `COPY`: from its transformation, or its
/// `MATCH_BY_COLUMN_NAME`, or neither. `columns` are the target columns.
fn plan(
    copy: &CopyInto,
    options: &CopyOptions<'_>,
    format: &FileFormat,
    columns: &[(&str, SfType)],
) -> SfResult<Plan> {
    let parquet = matches!(format, FileFormat::Parquet { .. });
    let Some(items) = &copy.select else {
        return match (options.match_by, parquet) {
            (None, false) => Ok(Plan::Positional),
            (Some(case_sensitive), true) => Ok(Plan::ByName { case_sensitive }),
            (Some(_), false) => Err(SfError::not_supported(
                "MATCH_BY_COLUMN_NAME for CSV files (it needs PARSE_HEADER)",
            )),
            (None, true) => Err(SfError::not_supported(
                "COPY of Parquet files into a VARIANT column; \
                 use MATCH_BY_COLUMN_NAME or select the columns ($1:name)",
            )),
        };
    };
    if options.match_by.is_some() {
        return Err(SfError::not_supported(
            "MATCH_BY_COLUMN_NAME together with a transformation",
        ));
    }
    if items.len() != columns.len() {
        return Err(SfError::new(
            "002020",
            "21S01",
            format!(
                "SQL compilation error:\nInsert value list does not match column list expecting {} but got {}",
                columns.len(),
                items.len()
            ),
        ));
    }
    items
        .iter()
        .zip(columns)
        .map(|(item, (name, ty))| source(item, name, *ty, parquet))
        .collect::<SfResult<_>>()
        .map(Plan::Items)
}

/// The source that one item of a transformation names, for a column of type `ty`.
fn source(item: &CopyItem, column: &str, ty: SfType, parquet: bool) -> SfResult<Source> {
    // The value is converted when it is inserted into the column, so a cast
    // to the column's own type changes nothing. Any other cast would.
    if let Some(cast) = &item.cast
        && snowmock_sql::type_of(cast)? != ty
    {
        return Err(SfError::not_supported(format!(
            "a cast to {cast} in a COPY transformation for the column {column} of type {ty}"
        )));
    }
    match (&item.element, parquet) {
        (None, false) => Ok(Source::Field(item.field - 1)),
        (Some(element), true) if item.field == 1 => Ok(Source::Element(element.clone())),
        (Some(_), false) => Err(SfError::not_supported(
            "an element of a field ($1:name) of a CSV file",
        )),
        (_, true) => Err(SfError::not_supported(
            "a whole Parquet record ($1) as a value; select its columns ($1:name)",
        )),
    }
}

/// Adds the rows of one CSV file to `cells`, the values of each target
/// column, and returns how many there were.
fn csv_rows(
    file: &str,
    bytes: Vec<u8>,
    format: &CsvFormat,
    plan: &Plan,
    cells: &mut [Vec<Option<String>>],
) -> SfResult<u64> {
    let content = load::text(file, bytes, format.compression)?;
    let records = load::csv(file, &content, format)?;
    let count = u64::try_from(records.len()).unwrap_or(u64::MAX);
    for record in records {
        if let Plan::Items(sources) = plan {
            // A field the record doesn't have is NULL.
            for (column, source) in cells.iter_mut().zip(sources) {
                let Source::Field(index) = source else {
                    return Err(SfError::internal("element of a CSV record"));
                };
                column.push(record.fields.get(*index).cloned().flatten());
            }
            continue;
        }
        if format.error_on_column_count_mismatch && record.fields.len() != cells.len() {
            return Err(column_count_mismatch(file, &record, cells.len()));
        }
        // Without the check, fields that are missing are NULL and fields
        // beyond the columns are not loaded.
        let mut fields = record.fields.into_iter();
        for column in cells.iter_mut() {
            column.push(fields.next().flatten());
        }
    }
    Ok(count)
}

/// Adds the rows of one Parquet file to `cells`, the values of each target
/// column (`names`), and returns how many there were.
fn parquet_rows(
    file: &str,
    bytes: Vec<u8>,
    binary_as_text: bool,
    plan: &Plan,
    names: &[&str],
    cells: &mut [Vec<Option<String>>],
) -> SfResult<u64> {
    let batches = read_parquet(bytes).ok_or_else(|| {
        SfError::not_supported(format!(
            "COPY from a file that can't be read as Parquet ('{file}')"
        ))
    })?;
    let columns = load::parquet(file, &batches, binary_as_text)?;
    // The one file column that `matches`; two would make the choice a guess.
    let one = |matches: &dyn Fn(&str) -> bool| -> SfResult<Option<usize>> {
        let mut found = columns.names.iter().enumerate().filter(|(_, n)| matches(n));
        match (found.next(), found.next()) {
            (first, None) => Ok(first.map(|(at, _)| at)),
            (Some((_, a)), Some((_, b))) => Err(SfError::not_supported(format!(
                "COPY from a Parquet file with the columns '{a}' and '{b}', which name the same target ('{file}')"
            ))),
            (None, Some(_)) => Err(SfError::internal("column search")),
        }
    };
    for (index, column) in cells.iter_mut().enumerate() {
        let found = match plan {
            Plan::Items(sources) => match &sources[index] {
                Source::Element(element) => one(&|n| n == element)?,
                Source::Field(_) => return Err(SfError::internal("field of a Parquet record")),
            },
            Plan::ByName {
                case_sensitive: true,
            } => one(&|n| n == names[index])?,
            Plan::ByName {
                case_sensitive: false,
            } => one(&|n| n.eq_ignore_ascii_case(names[index]))?,
            Plan::Positional => return Err(SfError::internal("Parquet without a plan")),
        };
        match found {
            // A column the file doesn't have is NULL in every row.
            None => column.extend(std::iter::repeat_n(None, columns.rows)),
            Some(at) => column.extend(columns.values[at].iter().cloned()),
        }
    }
    Ok(u64::try_from(columns.rows).unwrap_or(u64::MAX))
}

/// The CSV format that file format options describe. What snowmock can't do
/// as Snowflake does is refused, option by option.
fn csv_format(options: &Options) -> SfResult<CsvFormat> {
    let mut format = CsvFormat::default();
    for (key, value) in options {
        let key = key.as_str();
        match key {
            "TYPE" => {
                let ty = word(key, value)?;
                if ty != "CSV" {
                    return Err(SfError::not_supported(format!(
                        "COPY from files of TYPE = {ty}"
                    )));
                }
            }
            "COMPRESSION" => {
                format.compression = match word(key, value)?.as_str() {
                    "AUTO" => Compression::Auto,
                    "GZIP" => Compression::Gzip,
                    "NONE" => Compression::None,
                    other => {
                        return Err(SfError::not_supported(format!("COMPRESSION = {other}")));
                    }
                };
            }
            "FIELD_DELIMITER" => {
                format.field_delimiter = character(key, value)?
                    .filter(|c| *c != '\n' && *c != '\r')
                    .ok_or_else(|| {
                        SfError::not_supported("FIELD_DELIMITER = NONE or a line end")
                    })?;
            }
            "RECORD_DELIMITER" => match value {
                // A named file format's value has lost its quotes.
                OptionValue::Text(t) | OptionValue::Word(t) if t == "\n" => {}
                other => {
                    return Err(SfError::not_supported(format!(
                        "RECORD_DELIMITER other than '\\n' ({other:?})"
                    )));
                }
            },
            "SKIP_HEADER" => {
                let n = word(key, value)?;
                format.skip_header = n.parse().map_err(|_| invalid(key, &n))?;
            }
            "FIELD_OPTIONALLY_ENCLOSED_BY" => {
                format.enclosed_by = character(key, value)?;
                if !matches!(format.enclosed_by, None | Some('"' | '\'')) {
                    return Err(invalid(key, &word(key, value)?));
                }
            }
            "NULL_IF" => {
                format.null_if = match value {
                    OptionValue::List(items) => items.clone(),
                    // A named file format keeps its list as text.
                    OptionValue::Word(w) | OptionValue::Text(w) if w.starts_with('(') => {
                        list_items(w)?
                    }
                    OptionValue::Word(w) | OptionValue::Text(w) => vec![w.clone()],
                    OptionValue::Options(_) | OptionValue::Bind(_) => {
                        return Err(invalid(key, "options"));
                    }
                };
            }
            "EMPTY_FIELD_AS_NULL" => format.empty_field_as_null = boolean(key, value)?,
            "ERROR_ON_COLUMN_COUNT_MISMATCH" => {
                format.error_on_column_count_mismatch = boolean(key, value)?;
            }
            "ESCAPE_UNENCLOSED_FIELD" => {
                format.escape_unenclosed = character(key, value)?;
                if !matches!(format.escape_unenclosed, None | Some('\\')) {
                    return Err(SfError::not_supported(
                        "ESCAPE_UNENCLOSED_FIELD other than NONE and the backslash",
                    ));
                }
            }
            // Options whose default is all that snowmock does.
            "ESCAPE" => only(key, value, &["NONE"])?,
            "TRIM_SPACE"
            | "SKIP_BLANK_LINES"
            | "PARSE_HEADER"
            | "REPLACE_INVALID_CHARACTERS"
            | "MULTI_LINE" => only(key, value, &["FALSE"])?,
            "SKIP_BYTE_ORDER_MARK" => only(key, value, &["TRUE"])?,
            "ENCODING" => only(key, value, &["UTF8", "UTF-8"])?,
            "DATE_FORMAT" | "TIME_FORMAT" | "TIMESTAMP_FORMAT" => only(key, value, &["AUTO"])?,
            "BINARY_FORMAT" => only(key, value, &["HEX"])?,
            other => {
                return Err(SfError::not_supported(format!(
                    "the file format option {other}"
                )));
            }
        }
    }
    Ok(format)
}

/// The files of `stage` whose path in it starts with `prefix`, the path of a
/// location as it was written. With a `PATTERN`, only those whose path after
/// that prefix the whole pattern matches.
fn select(
    stages: &StageStore,
    stage: &Stage,
    prefix: &str,
    pattern: Option<&str>,
) -> SfResult<Vec<Selected>> {
    let prefix = prefix.trim_start_matches('/');
    let pattern = pattern
        .map(|p| {
            regex::Regex::new(&format!("^(?:{p})$")).map_err(|e| {
                SfError::new(
                    "100048",
                    "2201B",
                    format!("Invalid regular expression: '{p}', {e}"),
                )
            })
        })
        .transpose()?;
    let skip = stage.root.len() + 1;
    Ok(stages
        .list(&stage.root)?
        .into_iter()
        .filter_map(|file| {
            let path = file.key.get(skip..)?;
            let rest = path.strip_prefix(prefix)?;
            if pattern.as_ref().is_some_and(|p| !p.is_match(rest)) {
                return None;
            }
            let shown = format!("{}{path}", stage.shown);
            Some(Selected { file, shown })
        })
        .collect())
}

/// The one string of an option such as `PATTERN`.
fn string(key: &str, value: &OptionValue) -> SfResult<String> {
    match value {
        OptionValue::Text(t) => Ok(t.clone()),
        other => Err(invalid(key, &format!("{other:?}"))),
    }
}

/// The copy options of a `COPY INTO <table>` that snowmock knows.
struct CopyOptions<'a> {
    files: Option<&'a Vec<String>>,
    pattern: Option<String>,
    format: Option<&'a OptionValue>,
    force: bool,
    purge: bool,
    /// `MATCH_BY_COLUMN_NAME`: whether the case of the names counts; `None`
    /// when columns are not matched by name.
    match_by: Option<bool>,
}

impl<'a> CopyOptions<'a> {
    /// Reads the options. One that snowmock doesn't know, or an `ON_ERROR`
    /// that it doesn't do, is refused.
    fn read(options: &'a Options) -> SfResult<Self> {
        let mut read = Self {
            files: None,
            pattern: None,
            format: None,
            force: false,
            purge: false,
            match_by: None,
        };
        for (key, value) in options {
            let key = key.as_str();
            match key {
                "FILES" => match value {
                    OptionValue::List(names) => read.files = Some(names),
                    other => return Err(invalid(key, &format!("{other:?}"))),
                },
                "PATTERN" => read.pattern = Some(string(key, value)?),
                "FILE_FORMAT" => read.format = Some(value),
                "FORCE" => read.force = boolean(key, value)?,
                "PURGE" => read.purge = boolean(key, value)?,
                "ON_ERROR" => only(key, value, &["ABORT_STATEMENT"])?,
                "MATCH_BY_COLUMN_NAME" => {
                    read.match_by = match word(key, value)?.as_str() {
                        "NONE" => None,
                        "CASE_SENSITIVE" => Some(true),
                        "CASE_INSENSITIVE" => Some(false),
                        other => return Err(invalid(key, other)),
                    };
                }
                other => return Err(SfError::not_supported(format!("the COPY option {other}"))),
            }
        }
        Ok(read)
    }
}

/// The error for a record that has more or fewer fields than there are columns.
fn column_count_mismatch(file: &str, record: &load::Record, columns: usize) -> SfError {
    SfError::new(
        "100080",
        "22000",
        format!(
            "Number of columns in file ({}) does not match that of the corresponding table ({columns}), \
             use file format option error_on_column_count_mismatch=false to ignore this error\n  \
             File '{file}', line {}, character 1",
            record.fields.len(),
            record.line
        ),
    )
}

/// What a `COPY` that loaded files returns: one row for each file.
fn copy_output(files: Vec<Selected>, counts: Vec<u64>) -> Output {
    Output {
        columns: vec![
            column("file", SfType::TEXT),
            column("status", SfType::TEXT),
            column("rows_parsed", SfType::INTEGER),
            column("rows_loaded", SfType::INTEGER),
            column("error_limit", SfType::INTEGER),
            column("errors_seen", SfType::INTEGER),
            column("first_error", SfType::TEXT),
            column("first_error_line", SfType::INTEGER),
            column("first_error_character", SfType::INTEGER),
            column("first_error_column_name", SfType::TEXT),
        ],
        rows: files
            .into_iter()
            .zip(counts)
            .map(|(file, rows)| {
                vec![
                    text(file.shown),
                    text("LOADED"),
                    number(rows),
                    number(rows),
                    number(1),
                    number(0),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ]
            })
            .collect(),
        scan: None,
    }
}

impl CatalogExec<'_> {
    fn object_type(name: &[&str]) -> SfResult<&'static ObjectType> {
        object_types::by_name(name)
            .map(|(ty, _)| ty)
            .ok_or_else(|| SfError::internal("object type missing"))
    }

    /// Finds the stage of a location. A named stage and a table must exist.
    fn stage(&self, location: &StageLocation, user: &str, action: &str) -> SfResult<Stage> {
        match &location.stage {
            StageRef::User => Ok(Stage {
                root: format!("user/{}", segment(user)),
                shown: String::new(),
                object: None,
            }),
            StageRef::Table(name) => {
                let (table, [d, s, t]) = self.staged_table(name, action)?;
                Ok(Stage {
                    root: format!(
                        "table/{}/{}/{}/{}",
                        segment(&d),
                        segment(&s),
                        segment(&t),
                        table.created_on.as_micros()
                    ),
                    shown: String::new(),
                    object: None,
                })
            }
            StageRef::Named(name) => {
                let ty = Self::object_type(&["STAGE"])?;
                let key = self.object_key(ty, name, String::new(), action)?;
                let object = self
                    .store
                    .object(&key)?
                    .ok_or_else(|| not_found("Stage", &key.qualified()))?;
                if object.properties.contains_key("URL") {
                    return Err(SfError::not_supported(format!(
                        "{action} with an external stage ('{}' has a URL)",
                        key.qualified()
                    )));
                }
                Ok(Stage {
                    root: format!(
                        "named/{}/{}/{}/{}",
                        segment(key.database.as_deref().unwrap_or_default()),
                        segment(key.schema.as_deref().unwrap_or_default()),
                        segment(&key.name),
                        object.created_on.as_micros()
                    ),
                    shown: format!("{}/", key.name.to_lowercase()),
                    object: Some(object),
                })
            }
        }
    }

    fn staged_table(&self, name: &ObjName, action: &str) -> SfResult<(Table, [String; 3])> {
        let (d, s, t) = self.resolve_table(name, action)?;
        let table = self.store.table(&d, &s, &t)?.ok_or_else(|| {
            SfError::new(
                "002003",
                "42S02",
                format!("SQL compilation error:\nTable '{name}' does not exist or not authorized."),
            )
        })?;
        Ok((table, [d, s, t]))
    }

    fn put(&self, put: &Put, user: &str) -> SfResult<Upload> {
        let stage = self.stage(&put.location, user, "PUT")?;
        let path = clean_path(&put.location.path)?;
        let mut upload = Upload {
            source: put
                .source
                .strip_prefix("file://")
                .unwrap_or(&put.source)
                .to_string(),
            location: if path.is_empty() {
                stage.root
            } else {
                format!("{}/{path}", stage.root)
            },
            parallel: 4,
            auto_compress: true,
            source_compression: "auto_detect".to_string(),
            overwrite: false,
        };
        for (key, value) in &put.options {
            let key = key.as_str();
            match key {
                "PARALLEL" => upload.parallel = parallel(key, value)?,
                "AUTO_COMPRESS" => upload.auto_compress = boolean(key, value)?,
                "OVERWRITE" => upload.overwrite = boolean(key, value)?,
                "SOURCE_COMPRESSION" => {
                    let found = word(key, value)?;
                    if !SOURCE_COMPRESSIONS.contains(&found.as_str()) {
                        return Err(invalid(key, &found));
                    }
                    upload.source_compression = found.to_lowercase();
                }
                other => return Err(SfError::not_supported(format!("the PUT option {other}"))),
            }
        }
        Ok(upload)
    }

    fn list(&self, list: &List, user: &str, stages: &StageStore) -> SfResult<Output> {
        let columns = vec![
            column("name", SfType::TEXT),
            column("size", SfType::INTEGER),
            column("md5", SfType::TEXT),
            column("last_modified", SfType::TEXT),
        ];
        let stage = self.stage(&list.location, user, "LIST")?;
        let mut pattern = None;
        for (key, value) in &list.options {
            match key.as_str() {
                "PATTERN" => pattern = Some(string(key, value)?),
                other => return Err(SfError::not_supported(format!("the LIST option {other}"))),
            }
        }
        let rows = select(stages, &stage, &list.location.path, pattern.as_deref())?
            .into_iter()
            .map(|s| {
                vec![
                    text(s.shown),
                    number(s.file.size),
                    text(s.file.md5),
                    text(http_date(s.file.last_modified)),
                ]
            })
            .collect();
        Ok(Output {
            columns,
            rows,
            scan: None,
        })
    }

    /// A `GET`: the files that the location and `PATTERN` select. Without
    /// any, the statement has a result of its own, with no rows.
    fn get(
        &self,
        get: &Get,
        user: &str,
        stages: &StageStore,
    ) -> SfResult<(Output, Option<Transfer>)> {
        let stage = self.stage(&get.location, user, "GET")?;
        let (mut pattern, mut threads) = (None, 10);
        for (key, value) in &get.options {
            let key = key.as_str();
            match key {
                "PATTERN" => pattern = Some(string(key, value)?),
                "PARALLEL" => threads = parallel(key, value)?,
                other => return Err(SfError::not_supported(format!("the GET option {other}"))),
            }
        }
        let skip = stage.root.len() + 1;
        let files: Vec<String> = select(stages, &stage, &get.location.path, pattern.as_deref())?
            .into_iter()
            .filter_map(|s| s.file.key.get(skip..).map(str::to_string))
            .collect();
        if files.is_empty() {
            let columns = vec![
                column("file", SfType::TEXT),
                column("size", SfType::INTEGER),
                column("status", SfType::TEXT),
                column("message", SfType::TEXT),
            ];
            return Ok((
                Output {
                    columns,
                    rows: Vec::new(),
                    scan: None,
                },
                None,
            ));
        }
        let download = Download {
            files,
            location: stage.root,
            target: get
                .target
                .strip_prefix("file://")
                .unwrap_or(&get.target)
                .to_string(),
            parallel: threads,
        };
        Ok((nothing(), Some(Transfer::Download(download))))
    }

    /// A `REMOVE`: deletes the files that the location and `PATTERN` select,
    /// and returns one row for each.
    fn remove(
        &self,
        remove: &Remove,
        user: &str,
        stages: &StageStore,
        mode: Mode,
    ) -> SfResult<Output> {
        let stage = self.stage(&remove.location, user, "REMOVE")?;
        let mut pattern = None;
        for (key, value) in &remove.options {
            match key.as_str() {
                "PATTERN" => pattern = Some(string(key, value)?),
                other => {
                    return Err(SfError::not_supported(format!("the REMOVE option {other}")));
                }
            }
        }
        let mut rows = Vec::new();
        if mode == Mode::Execute {
            for s in select(stages, &stage, &remove.location.path, pattern.as_deref())? {
                stages.remove(&s.file.key)?;
                rows.push(vec![text(s.shown), text("removed")]);
            }
        }
        Ok(Output {
            columns: vec![column("name", SfType::TEXT), column("result", SfType::TEXT)],
            rows,
            scan: None,
        })
    }

    /// `INFER_SCHEMA`: the columns of the Parquet files at a location, with
    /// the type each is read as. The files must have the same columns.
    fn infer_schema(
        &self,
        infer: &InferSchema,
        user: &str,
        stages: &StageStore,
    ) -> SfResult<Output> {
        let argument = |name: &str, value: &OptionValue| match value {
            OptionValue::Text(text) => Ok(text.clone()),
            _ => Err(invalid(name, "a value that is not a string")),
        };
        let location = snowmock_sql::stage::location(&argument("LOCATION", &infer.location)?)?;
        let format = vec![(
            "FORMAT_NAME".to_string(),
            OptionValue::Text(argument("FILE_FORMAT", &infer.format)?),
        )];
        let stage = self.stage(&location, user, "INFER_SCHEMA")?;
        let format = self.format_of(Some(&OptionValue::Options(format)), &stage)?;
        let FileFormat::Parquet { binary_as_text } = file_format(&format)? else {
            return Err(SfError::not_supported(
                "INFER_SCHEMA for files that are not Parquet",
            ));
        };
        let mut found: Option<Vec<(String, String, bool)>> = None;
        let mut files = Vec::new();
        for file in select(stages, &stage, &location.path, None)? {
            let schema = parquet_schema(stages.read(&file.file.key)?).ok_or_else(|| {
                SfError::not_supported(format!(
                    "INFER_SCHEMA from a file that can't be read as Parquet ('{}')",
                    file.shown
                ))
            })?;
            let columns = schema
                .fields()
                .iter()
                .map(|field| {
                    let ty =
                        load::parquet_type(field.data_type(), binary_as_text).ok_or_else(|| {
                            SfError::not_supported(format!(
                                "INFER_SCHEMA of the Parquet column '{}' of type {} ('{}')",
                                field.name(),
                                field.data_type(),
                                file.shown
                            ))
                        })?;
                    Ok((field.name().clone(), ty, field.is_nullable()))
                })
                .collect::<SfResult<Vec<_>>>()?;
            if found.as_ref().is_some_and(|first| *first != columns) {
                return Err(SfError::not_supported(
                    "INFER_SCHEMA over files whose columns differ",
                ));
            }
            found = Some(columns);
            files.push(file.shown);
        }
        let files = files.join(", ");
        let rows = found
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(order, (name, ty, nullable))| {
                let quoted = name.replace('"', "\"\"");
                vec![
                    text(name),
                    text(ty.clone()),
                    Value::Boolean(nullable),
                    text(format!("$1:\"{quoted}\"::{ty}")),
                    text(files.clone()),
                    number(u64::try_from(order).unwrap_or(u64::MAX)),
                ]
            })
            .collect();
        Ok(Output {
            columns: vec![
                column("COLUMN_NAME", SfType::TEXT),
                column("TYPE", SfType::TEXT),
                column("NULLABLE", SfType::Boolean),
                column("EXPRESSION", SfType::TEXT),
                column("FILENAMES", SfType::TEXT),
                column("ORDER_ID", SfType::INTEGER),
            ],
            rows,
            scan: None,
        })
    }

    /// The options of the file format a `COPY` reads with: the statement's
    /// `FILE_FORMAT`, or else the stage's, or else none (a CSV with the
    /// defaults). A `FORMAT_NAME` among them stands for that file format's.
    fn format_of(&self, copy: Option<&OptionValue>, stage: &Stage) -> SfResult<Options> {
        let options = match copy {
            Some(OptionValue::Options(options)) => options.clone(),
            Some(other) => return Err(invalid("FILE_FORMAT", &format!("{other:?}"))),
            None => match stage
                .object
                .as_ref()
                .and_then(|o| o.properties.get("FILE_FORMAT"))
            {
                Some(text) => format_options(text)?,
                None => Vec::new(),
            },
        };
        let Some((_, name)) = options.iter().find(|(k, _)| k == "FORMAT_NAME") else {
            return Ok(options);
        };
        if options.len() > 1 {
            return Err(SfError::not_supported(
                "FORMAT_NAME together with other file format options",
            ));
        }
        let (OptionValue::Word(name) | OptionValue::Text(name)) = name else {
            return Err(invalid("FORMAT_NAME", "a list"));
        };
        let ty = Self::object_type(&["FILE", "FORMAT"])?;
        let key = self.object_key(ty, &object_name(name)?, String::new(), "COPY INTO")?;
        let object = self
            .store
            .object(&key)?
            .ok_or_else(|| not_found("File format", &key.qualified()))?;
        // A stored value has lost its quotes; `csv_format` reads both kinds alike.
        Ok(object
            .properties
            .into_iter()
            // `TEMPORARY` and the like are kept as a property of the object.
            .filter(|(k, _)| k != "MODIFIERS")
            .map(|(k, v)| (k, OptionValue::Word(v)))
            .collect())
    }

    /// The files a `COPY` is to load: those its location, `FILES` or `PATTERN`
    /// select, without the ones the table's load history has, unless forced.
    fn copy_files(
        &self,
        copy: &CopyInto,
        options: &CopyOptions<'_>,
        stage: &Stage,
        table: (&str, &str, &str),
        stages: &StageStore,
    ) -> SfResult<Vec<Selected>> {
        let pattern = options.pattern.as_deref();
        let mut selected = match options.files {
            None => select(stages, stage, &copy.location.path, pattern)?,
            Some(_) if pattern.is_some() => {
                return Err(SfError::not_supported("COPY with FILES and PATTERN"));
            }
            Some(names) => {
                let prefix = clean_path(&copy.location.path)?;
                let dir = if prefix.is_empty() {
                    String::new()
                } else {
                    format!("{prefix}/")
                };
                let mut found = Vec::new();
                for name in names {
                    let name = clean_path(name)?;
                    if name.is_empty() {
                        return Err(invalid("FILES", "an empty file name"));
                    }
                    let path = format!("{dir}{name}");
                    let shown = format!("{}{path}", stage.shown);
                    let file =
                        stages
                            .head(&format!("{}/{path}", stage.root))?
                            .ok_or_else(|| {
                                SfError::new(
                                    "091016",
                                    "22000",
                                    format!("Remote file '{shown}' was not found."),
                                )
                            })?;
                    // A file that is named twice is loaded once.
                    if !found.iter().any(|f: &Selected| f.file.key == file.key) {
                        found.push(Selected { file, shown });
                    }
                }
                found
            }
        };
        if !options.force {
            let loaded = self.store.loads(table)?;
            selected.retain(|s| {
                !loaded
                    .iter()
                    .any(|l| l.file == s.file.key && l.md5 == s.file.md5)
            });
        }
        Ok(selected)
    }

    fn copy(&mut self, copy: &CopyInto, user: &str, stages: &StageStore) -> SfResult<Output> {
        let (table, [d, s, t]) = self.staged_table(&copy.table, "COPY INTO")?;
        let stage = self.stage(&copy.location, user, "COPY INTO")?;
        let options = CopyOptions::read(&copy.options)?;
        let has_copy_options = |o: &CatalogObject| o.properties.contains_key("COPY_OPTIONS");
        if stage.object.as_ref().is_some_and(has_copy_options) {
            return Err(SfError::not_supported(
                "COPY from a stage that has COPY_OPTIONS",
            ));
        }
        let format = file_format(&self.format_of(options.format, &stage)?)?;
        let columns: Vec<&str> = if copy.columns.is_empty() {
            table.columns.iter().map(|c| c.name.as_str()).collect()
        } else {
            copy.columns.iter().map(String::as_str).collect()
        };
        let typed = columns
            .iter()
            .map(|name| {
                let column = table.columns.iter().find(|c| c.name == *name);
                column.map(|c| (*name, c.ty)).ok_or_else(|| {
                    SfError::new(
                        "000904",
                        "42000",
                        format!("SQL compilation error: error line 0 at position 0\ninvalid identifier '{name}'"),
                    )
                })
            })
            .collect::<SfResult<Vec<_>>>()?;
        let plan = plan(copy, &options, &format, &typed)?;
        let selected = self.copy_files(copy, &options, &stage, (&d, &s, &t), stages)?;
        if selected.is_empty() {
            return Ok(Output::status("Copy executed with 0 files processed."));
        }

        // Every file is read before anything is written: with ON_ERROR =
        // ABORT_STATEMENT one bad record means that nothing is loaded.
        let mut cells: Vec<Vec<Option<String>>> = vec![Vec::new(); columns.len()];
        let mut counts = Vec::with_capacity(selected.len());
        for file in &selected {
            let bytes = stages.read(&file.file.key)?;
            counts.push(match &format {
                FileFormat::Csv(csv) => csv_rows(&file.shown, bytes, csv, &plan, &mut cells)?,
                FileFormat::Parquet { binary_as_text } => parquet_rows(
                    &file.shown,
                    bytes,
                    *binary_as_text,
                    &plan,
                    &columns,
                    &mut cells,
                )?,
            });
        }

        if counts.iter().any(|rows| *rows > 0) {
            self.insert_text(&[&d, &s, &t], &columns, cells)?;
        }
        self.store.record_loads(
            (&d, &s, &t),
            selected
                .iter()
                .zip(&counts)
                .map(|(s, rows)| LoadedFile {
                    file: s.file.key.clone(),
                    md5: s.file.md5.clone(),
                    rows: *rows,
                    loaded_on: self.now,
                })
                .collect(),
        )?;
        if options.purge {
            for s in &selected {
                stages.remove(&s.file.key)?;
            }
        }
        Ok(copy_output(selected, counts))
    }

    /// Inserts rows of text, given by column, into `columns` of a table: the
    /// bulk `INSERT` a driver sends with array binds of type `TEXT`. So a
    /// field becomes a value by the cast that an inserted string gets, and a
    /// column that is not named gets its default.
    fn insert_text(
        &mut self,
        table: &[&str; 3],
        columns: &[&str],
        cells: Vec<Vec<Option<String>>>,
    ) -> SfResult<()> {
        let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            table.map(quoted).join("."),
            columns
                .iter()
                .map(|c| quoted(c))
                .collect::<Vec<_>>()
                .join(", "),
            vec!["?"; columns.len()].join(", ")
        );
        let Compiled::Insert {
            table,
            columns,
            source,
        } = snowmock_sql::compile(&sql)?
        else {
            return Err(SfError::internal("COPY did not compile to an INSERT"));
        };
        let binds: BTreeMap<usize, Bind> = cells
            .into_iter()
            .enumerate()
            .map(|(i, values)| (i + 1, Bind::array("TEXT", values)))
            .collect();
        let insert = CatalogExec {
            store: self.store,
            engine: self.engine,
            binds: &binds,
            context: &mut *self.context,
            session_parameters: self.session_parameters,
            variables: self.variables,
            now: self.now,
            large: self.large,
            // The INSERT takes a turn of its own if it is large, so this
            // statement must not keep one meanwhile.
            turn: {
                drop(self.turn.take());
                std::cell::Cell::new(None)
            },
            held: std::cell::RefCell::default(),
        };
        insert.run_insert(&table, &columns, source).map(drop)
    }
}

/// The statement with its `IDENTIFIER(...)` calls replaced by the names, and
/// the binds that are left, numbered anew; `None` when it has no such call.
pub(crate) fn named(
    sql: &str,
    binds: &BTreeMap<usize, Bind>,
) -> SfResult<Option<(String, BTreeMap<usize, Bind>)>> {
    // Cheap for the statements that have none, which are nearly all.
    if !sql
        .as_bytes()
        .windows(10)
        .any(|w| w.eq_ignore_ascii_case(b"IDENTIFIER"))
    {
        return Ok(None);
    }
    let text = |position: usize| match binds.get(&position) {
        Some(bind) if bind.array.is_none() && bind.bind_type == "TEXT" => Ok(bind.value.clone()),
        Some(_) => Err(SfError::not_supported(
            "IDENTIFIER(?) with a bind that is not one string",
        )),
        None => Ok(None),
    };
    let Some(named) = snowmock_sql::resolve_identifiers(sql, &text)? else {
        return Ok(None);
    };
    let left = binds
        .iter()
        .filter(|(position, _)| !named.binds.contains(position))
        .enumerate()
        .map(|(index, (_, bind))| (index + 1, bind.clone()))
        .collect();
    Ok(Some((named.sql, left)))
}

/// `options` with each `?` replaced by the string its bind holds.
fn bound(options: Options, binds: &BTreeMap<usize, Bind>) -> SfResult<Options> {
    options
        .into_iter()
        .map(|(key, value)| {
            let value = match value {
                OptionValue::Bind(position) => match binds.get(&position) {
                    Some(Bind {
                        value: Some(text),
                        array: None,
                        ..
                    }) => OptionValue::Text(text.clone()),
                    Some(_) => return Err(invalid(&key, "a bind that is not one value")),
                    None => {
                        return Err(SfError::new(
                            "002049",
                            "42601",
                            "SQL compilation error:\nBind variable ? not set.",
                        ));
                    }
                },
                OptionValue::Options(inner) => OptionValue::Options(bound(inner, binds)?),
                other => other,
            };
            Ok((key, value))
        })
        .collect()
}

/// What a statement means for the session's transaction, before it runs:
/// `BEGIN`, `COMMIT` and `ROLLBACK` are done here, and their result returned.
/// A statement that changes the catalog first commits an open transaction,
/// as on Snowflake. With `AUTOCOMMIT` off, any other statement opens one.
fn transaction(
    exec: &CatalogExec<'_>,
    compiled: &Compiled,
    txn: &Transaction,
) -> SfResult<Option<Output>> {
    let done = || Ok(Some(Output::status("Statement executed successfully.")));
    match compiled {
        Compiled::Begin => {
            txn.begin()?;
            done()
        }
        Compiled::EndTransaction { commit: true } => {
            txn.commit()?;
            done()
        }
        Compiled::EndTransaction { commit: false } => {
            txn.rollback(exec.store)?;
            done()
        }
        Compiled::CreateDatabase { .. }
        | Compiled::CreateSchema { .. }
        | Compiled::CreateTable { .. }
        | Compiled::CreateObject { .. }
        | Compiled::AlterTable { .. }
        | Compiled::AlterObject { .. }
        | Compiled::Drop { .. }
        | Compiled::DropObject { .. }
        | Compiled::UndropObject { .. }
        | Compiled::Truncate { .. } => {
            txn.commit()?;
            Ok(None)
        }
        // The session's own state.
        Compiled::Use(_) | Compiled::ShowParameters { .. } => Ok(None),
        _ => {
            let autocommit = parameters::effective(exec.session_parameters, "AUTOCOMMIT");
            if autocommit.as_deref() == Some("false") {
                txn.begin()?;
            }
            Ok(None)
        }
    }
}

/// The result of a statement that has no rows and no columns of its own.
fn nothing() -> Output {
    Output {
        columns: Vec::new(),
        rows: Vec::new(),
        scan: None,
    }
}

/// Runs or describes a statement for the catalog executor: a statement about
/// staged files here, any other by `exec` itself. A `PUT`, and a `GET` that
/// finds files, give the transfer they ask the driver for, and no rows.
pub(crate) fn run(
    exec: &mut CatalogExec<'_>,
    compiled: Compiled,
    (user, stages, txn): (&str, &StageStore, &Transaction),
    mode: Mode,
) -> SfResult<(Output, Option<Transfer>)> {
    if mode == Mode::Execute
        && let Some(done) = transaction(exec, &compiled, txn)?
    {
        return Ok((done, None));
    }
    let output = match (compiled, mode) {
        (Compiled::Put(put), _) => {
            let upload = exec.put(&put, user)?;
            return Ok((nothing(), Some(Transfer::Upload(upload))));
        }
        (Compiled::Get(get), _) => return exec.get(&get, user, stages),
        (Compiled::Remove(remove), mode) => exec.remove(&remove, user, stages, mode)?,
        (Compiled::List(list), Mode::Execute) => exec.list(&list, user, stages)?,
        (Compiled::List(list), Mode::Describe) => Output {
            rows: Vec::new(),
            ..exec.list(&list, user, stages)?
        },
        (Compiled::InferSchema(infer), mode) => {
            let both = vec![
                ("LOCATION".to_string(), infer.location),
                ("FILE_FORMAT".to_string(), infer.format),
            ];
            let mut both = bound(both, exec.binds)?.into_iter().map(|(_, value)| value);
            let (Some(location), Some(format)) = (both.next(), both.next()) else {
                return Err(SfError::internal("INFER_SCHEMA arguments"));
            };
            let infer = InferSchema { location, format };
            let out = exec.infer_schema(&infer, user, stages)?;
            match mode {
                Mode::Execute => out,
                Mode::Describe => Output {
                    rows: Vec::new(),
                    ..out
                },
            }
        }
        (Compiled::CopyInto(mut copy), Mode::Execute) => {
            copy.options = bound(std::mem::take(&mut copy.options), exec.binds)?;
            exec.copy(&copy, user, stages)?
        }
        // Describing a COPY must not load anything, and its columns depend
        // on whether it finds files.
        (Compiled::CopyInto(_), Mode::Describe) => Output {
            rows: Vec::new(),
            ..Output::status(String::new())
        },
        (other, Mode::Execute) => exec.run(other)?,
        (other, Mode::Describe) => exec.describe(other)?,
    };
    Ok((output, None))
}

/// How an upload ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// The file is staged.
    Created,
    /// A file with that key was there, and the upload asked not to replace one.
    Exists,
}

impl Service {
    /// The staged file `key`, if there is one: its size, MD5 and the digest
    /// the uploader sent. `key` is an [`Upload::location`], a `/` and a name.
    ///
    /// # Errors
    /// For a key that is not a file key.
    pub fn stage_head(&self, key: &str) -> SfResult<Option<StagedFile>> {
        self.stages.head(key)
    }

    /// Stores an uploaded file as `key`. With `only_new`, a file that is
    /// already there stays as it is.
    ///
    /// # Errors
    /// For a key that is not a file key, or when storage fails.
    pub fn stage_put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        digest: Option<String>,
        only_new: bool,
    ) -> SfResult<Stored> {
        if only_new && self.stages.head(key)?.is_some() {
            return Ok(Stored::Exists);
        }
        self.stages.put(key, bytes, digest, self.clock.now())?;
        Ok(Stored::Created)
    }

    /// The staged file `key` and its bytes, if there is one.
    ///
    /// # Errors
    /// For a key that is not a file key, or when storage fails.
    pub fn stage_read(&self, key: &str) -> SfResult<Option<(StagedFile, Vec<u8>)>> {
        match self.stages.head(key)? {
            Some(file) => Ok(Some((file, self.stages.read(key)?))),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_core::VirtualClock;

    use super::*;
    use crate::{Credentials, QueryOutcome, RequestedContext};

    /// 2026-12-25 06:00:00 UTC, a Friday.
    const START: i64 = 1_798_178_400_000_000;

    struct Fixture {
        svc: Service,
        clock: Arc<VirtualClock>,
        token: String,
    }

    impl Fixture {
        /// A session in `DB.PUBLIC` with the table `T (ID NUMBER, NAME VARCHAR)`
        /// and the stage `S`.
        fn new() -> Self {
            let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(START)));
            let svc = Service::new(clock.clone());
            let token = svc
                .login(
                    &Credentials {
                        account: None,
                        user: Some("tester".into()),
                    },
                    &RequestedContext::default(),
                )
                .unwrap()
                .session_token;
            let fixture = Self { svc, clock, token };
            for sql in [
                "create database db",
                "create table t (id number, name varchar)",
                "create stage s",
            ] {
                fixture.run(sql);
            }
            fixture
        }

        fn run(&self, sql: &str) -> QueryOutcome {
            self.svc
                .execute(&self.token, sql)
                .unwrap_or_else(|e| panic!("{sql}: {:?}", e.error))
        }

        fn upload(&self, sql: &str) -> Upload {
            match self.run(sql).transfer {
                Some(Transfer::Upload(upload)) => upload,
                other => panic!("{sql}: {other:?}"),
            }
        }

        fn error(&self, sql: &str) -> SfError {
            self.svc.execute(&self.token, sql).unwrap_err().error
        }

        /// What a driver does with a `PUT`: asks where to upload, then uploads.
        fn put(&self, sql: &str, name: &str, content: &str) -> Stored {
            self.put_bytes(sql, name, content.as_bytes().to_vec())
        }

        fn put_bytes(&self, sql: &str, name: &str, content: Vec<u8>) -> Stored {
            let upload = self.upload(sql);
            let key = format!("{}/{name}", upload.location);
            self.svc
                .stage_put(&key, content, None, !upload.overwrite)
                .unwrap()
        }

        fn run_bound(&self, sql: &str, binds: &[&str]) -> Result<QueryOutcome, SfError> {
            let binds = binds
                .iter()
                .enumerate()
                .map(|(i, text)| (i + 1, Bind::new("TEXT", Some(text))))
                .collect();
            self.svc
                .execute_with_binds(&self.token, sql, &binds)
                .map_err(|e| e.error)
        }

        fn texts(&self, sql: &str) -> Vec<Vec<String>> {
            self.run(sql)
                .rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|v| match v {
                            Value::Text(t) => t,
                            Value::Null => "NULL".to_string(),
                            Value::Number { unscaled, .. } => unscaled.to_string(),
                            other => format!("{other:?}"),
                        })
                        .collect()
                })
                .collect()
        }
    }

    #[test]
    fn put_answers_with_where_to_upload() {
        let f = Fixture::new();
        let out = f.run("PUT file:///tmp/data/a.csv @s");
        assert_eq!(out.kind, crate::StatementKind::Put);
        assert!(out.rows.is_empty() && out.columns.is_empty());
        assert_eq!(
            f.upload("PUT file:///tmp/data/a.csv @s"),
            Upload {
                source: "/tmp/data/a.csv".into(),
                location: format!("named/DB/PUBLIC/S/{START}"),
                parallel: 4,
                auto_compress: true,
                source_compression: "auto_detect".into(),
                overwrite: false,
            }
        );
        let upload = f.upload("put 'file:///tmp/my data/*.csv' @db.public.s/in/2026/ parallel = 8 auto_compress = false source_compression = gzip overwrite = true");
        assert_eq!(
            upload,
            Upload {
                source: "/tmp/my data/*.csv".into(),
                location: format!("named/DB/PUBLIC/S/{START}/in/2026"),
                parallel: 8,
                auto_compress: false,
                source_compression: "gzip".into(),
                overwrite: true,
            }
        );
        assert_eq!(
            f.upload("PUT file:///a.csv @~/staged").location,
            "user/TESTER/staged"
        );
        assert_eq!(
            f.upload("PUT file:///a.csv @%t").location,
            format!("table/DB/PUBLIC/T/{START}")
        );
    }

    #[test]
    fn put_errors() {
        let f = Fixture::new();
        let missing = f.error("PUT file:///a.csv @nope");
        assert_eq!(
            (missing.code.as_str(), missing.sqlstate.as_str()),
            ("002003", "02000")
        );
        assert_eq!(
            missing.message,
            "SQL compilation error:\nStage 'DB.PUBLIC.NOPE' does not exist or not authorized."
        );
        assert_eq!(f.error("PUT file:///a.csv @%nope").code, "002003");
        assert_eq!(f.error("PUT file:///a.csv @s/../x").code, "SNOWMOCK-0001");
        assert_eq!(f.error("PUT file:///a.csv @s parallel = 0").code, "001008");
        assert_eq!(
            f.error("PUT file:///a.csv @s overwrite = maybe").code,
            "001008"
        );
        assert_eq!(
            f.error("PUT file:///a.csv @s source_compression = rar")
                .code,
            "001008"
        );
        assert_eq!(
            f.error("PUT file:///a.csv @s color = red").code,
            "SNOWMOCK-0001"
        );
        f.run("create stage ext url = 's3://bucket/path/'");
        assert_eq!(f.error("PUT file:///a.csv @ext").code, "SNOWMOCK-0001");
    }

    #[test]
    fn an_upload_replaces_a_file_only_when_asked_to() {
        let f = Fixture::new();
        assert_eq!(
            f.put("PUT file:///a.csv @s", "a.csv", "1,a\n"),
            Stored::Created
        );
        assert_eq!(
            f.put("PUT file:///a.csv @s", "a.csv", "2,b\n"),
            Stored::Exists
        );
        f.run("COPY INTO t FROM @s");
        assert_eq!(f.texts("select id, name from t"), [["1", "a"]]);
        assert_eq!(
            f.put("PUT file:///a.csv @s overwrite = true", "a.csv", "2,b\n"),
            Stored::Created
        );
        // Other content under the same name is a new file for COPY.
        f.run("COPY INTO t FROM @s");
        assert_eq!(
            f.texts("select id, name from t order by id"),
            [["1", "a"], ["2", "b"]]
        );
    }

    #[test]
    fn get_answers_with_the_files_to_download() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        f.put("PUT file:///b.csv @s/dir", "b.csv", "2,b\n");
        f.put("PUT file:///c.txt @s/dir", "c.txt", "c");
        let download = |sql: &str| match f.run(sql).transfer {
            Some(Transfer::Download(download)) => download,
            other => panic!("{sql}: {other:?}"),
        };
        let out = f.run("GET @s file:///tmp/out");
        assert_eq!(out.kind, crate::StatementKind::Get);
        assert_eq!((out.rows.len(), out.columns.len()), (0, 0));
        assert_eq!(
            download("GET @s file:///tmp/out"),
            Download {
                files: vec!["a.csv".into(), "dir/b.csv".into(), "dir/c.txt".into()],
                location: format!("named/DB/PUBLIC/S/{START}"),
                target: "/tmp/out".into(),
                parallel: 10,
            }
        );
        let one = download("get @s/dir/ 'file:///tmp/my out/' pattern = '.*[.]csv' parallel = 3");
        assert_eq!(one.files, ["dir/b.csv"]);
        assert_eq!((one.target.as_str(), one.parallel), ("/tmp/my out/", 3));
        // What a driver downloads is what was uploaded.
        let key = format!("{}/{}", one.location, one.files[0]);
        let (file, bytes) = f.svc.stage_read(&key).unwrap().unwrap();
        assert_eq!((bytes.as_slice(), file.size), (b"2,b\n".as_slice(), 4));
        assert_eq!(
            f.svc.stage_read(&format!("{}/nope", one.location)).unwrap(),
            None
        );

        // Without files there is nothing to transfer: an empty result.
        let none = f.run("GET @s/nope file:///tmp/out");
        assert_eq!(none.transfer, None);
        assert_eq!(
            none.columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["file", "size", "status", "message"]
        );
        assert_eq!(none.rows.len(), 0);

        assert_eq!(f.error("GET @nope file:///tmp/out").code, "002003");
        assert_eq!(
            f.error("GET @s file:///tmp/out parallel = 100").code,
            "001008"
        );
        assert_eq!(
            f.error("GET @s file:///tmp/out overwrite = true").code,
            "SNOWMOCK-0001"
        );
    }

    #[test]
    fn remove_deletes_the_selected_files() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        f.put("PUT file:///b.csv @s/dir", "b.csv", "2,b\n");
        f.put("PUT file:///c.txt @s/dir", "c.txt", "c");
        f.put("PUT file:///d.csv @%t", "d.csv", "4,d\n");
        let out = f.run("REMOVE @s/dir/ PATTERN = '.*[.]txt'");
        assert_eq!(out.kind, crate::StatementKind::Remove);
        assert_eq!(
            out.columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["name", "result"]
        );
        assert_eq!(f.texts("LIST @s").len(), 2);
        // Describing removes nothing.
        let described = f
            .svc
            .describe(&f.token, "REMOVE @s", &BTreeMap::new())
            .unwrap();
        assert_eq!((described.rows.len(), described.columns.len()), (0, 2));
        assert_eq!(f.texts("LIST @s").len(), 2);
        assert_eq!(
            f.texts("rm @s"),
            [["s/a.csv", "removed"], ["s/dir/b.csv", "removed"]]
        );
        assert_eq!(f.texts("LIST @s"), Vec::<Vec<String>>::new());
        // Nothing left: no rows, and no error.
        assert_eq!(f.texts("REMOVE @s"), Vec::<Vec<String>>::new());
        assert_eq!(f.texts("REMOVE @%t"), [["d.csv", "removed"]]);
        assert_eq!(f.error("REMOVE @nope").code, "002003");
        assert_eq!(f.error("REMOVE @s FORCE = TRUE").code, "SNOWMOCK-0001");

        // A removed file that is staged again is loaded again only if it changed.
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        f.run("COPY INTO t FROM @s");
        f.run("REMOVE @s");
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        assert_eq!(
            f.texts("COPY INTO t FROM @s"),
            [["Copy executed with 0 files processed."]]
        );
    }

    #[test]
    fn list_shows_name_size_md5_and_time() {
        let f = Fixture::new();
        assert_eq!(f.texts("LIST @s"), Vec::<Vec<String>>::new());
        f.put("PUT file:///a.csv @s", "a.csv", "hello");
        f.clock.advance_micros(61_000_000);
        f.put("PUT file:///b.csv @s/dir", "b.csv", "1,2\n");
        f.put("PUT file:///b.csv @s/dir2/", "c.txt", "");
        let out = f.run("LIST @s");
        assert_eq!(out.kind, crate::StatementKind::List);
        assert_eq!(
            out.columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["name", "size", "md5", "last_modified"]
        );
        assert_eq!(
            f.texts("LIST @s"),
            [
                [
                    "s/a.csv",
                    "5",
                    "5d41402abc4b2a76b9719d911017c592",
                    "Fri, 25 Dec 2026 06:00:00 GMT"
                ],
                [
                    "s/dir/b.csv",
                    "4",
                    "3ecfad755fa825f7a17c5526ec44e651",
                    "Fri, 25 Dec 2026 06:01:01 GMT"
                ],
                [
                    "s/dir2/c.txt",
                    "0",
                    "d41d8cd98f00b204e9800998ecf8427e",
                    "Fri, 25 Dec 2026 06:01:01 GMT"
                ],
            ]
        );
        let names =
            |sql: &str| -> Vec<String> { f.texts(sql).into_iter().map(|r| r[0].clone()).collect() };
        // The path is a prefix of the file's path, not a directory.
        assert_eq!(names("LIST @s/dir"), ["s/dir/b.csv", "s/dir2/c.txt"]);
        assert_eq!(names("LIST @s/dir/"), ["s/dir/b.csv"]);
        assert_eq!(names("LIST @s/a.csv"), ["s/a.csv"]);
        assert_eq!(names("LIST @s/x"), Vec::<String>::new());
        // A pattern has to match all that follows the path.
        assert_eq!(
            names("LIST @s PATTERN = '.*[.]csv'"),
            ["s/a.csv", "s/dir/b.csv"]
        );
        assert_eq!(names("LIST @s PATTERN = 'csv'"), Vec::<String>::new());
        assert_eq!(names("LIST @s/dir/ PATTERN = 'b[.]csv'"), ["s/dir/b.csv"]);
        assert_eq!(f.error("LIST @s PATTERN = '('").code, "100048");
        assert_eq!(f.error("LIST @nope").code, "002003");

        // A user's and a table's stage list paths without a stage name.
        f.put("PUT file:///a.csv @~/mine", "a.csv", "x");
        f.put("PUT file:///a.csv @%t", "a.csv", "x");
        assert_eq!(names("LIST @~"), ["mine/a.csv"]);
        assert_eq!(names("LIST @%t"), ["a.csv"]);
    }

    #[test]
    fn copy_loads_staged_csv_once() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,one\n2,two\n");
        f.put("PUT file:///b.csv @s", "b.csv", "3,\n");
        let out = f.run("COPY INTO t FROM @s");
        assert_eq!(out.kind, crate::StatementKind::CopyInto);
        assert_eq!(
            out.columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            [
                "file",
                "status",
                "rows_parsed",
                "rows_loaded",
                "error_limit",
                "errors_seen",
                "first_error",
                "first_error_line",
                "first_error_character",
                "first_error_column_name"
            ]
        );
        assert_eq!(
            f.texts("select id, name from t order by id"),
            [["1", "one"], ["2", "two"], ["3", "NULL"]]
        );
        // The same files again: nothing to do.
        let again = f.run("COPY INTO t FROM @s");
        assert_eq!(again.columns.len(), 1);
        assert_eq!(
            f.texts("COPY INTO t FROM @s"),
            [["Copy executed with 0 files processed."]]
        );
        assert_eq!(f.texts("select count(*) from t"), [["3"]]);
        // FORCE loads them again.
        assert_eq!(
            f.texts("COPY INTO t FROM @s FORCE = TRUE"),
            [
                [
                    "s/a.csv", "LOADED", "2", "2", "1", "0", "NULL", "NULL", "NULL", "NULL"
                ],
                [
                    "s/b.csv", "LOADED", "1", "1", "1", "0", "NULL", "NULL", "NULL", "NULL"
                ],
            ]
        );
        assert_eq!(f.texts("select count(*) from t"), [["6"]]);
        // A new table of the same name has no history.
        f.run("create or replace table t (id number, name varchar)");
        assert_eq!(f.texts("COPY INTO t FROM @s").len(), 2);
    }

    #[test]
    fn truncate_empties_the_load_history_and_delete_does_not() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,one\n2,two\n");
        f.run("COPY INTO t FROM @s");
        // A DELETE of every row leaves the history: the file stays loaded.
        f.run("DELETE FROM t");
        assert_eq!(
            f.texts("COPY INTO t FROM @s"),
            [["Copy executed with 0 files processed."]]
        );
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
        // After a TRUNCATE the same file loads again.
        f.run("COPY INTO t FROM @s FORCE = TRUE");
        f.run("TRUNCATE TABLE t");
        assert_eq!(
            f.texts("COPY INTO t FROM @s")[0][..4],
            ["s/a.csv", "LOADED", "2", "2"]
        );
        assert_eq!(f.texts("select count(*) from t"), [["2"]]);
        // And only once.
        assert_eq!(
            f.texts("COPY INTO t FROM @s"),
            [["Copy executed with 0 files processed."]]
        );
    }

    #[test]
    fn copy_selects_files_by_path_files_and_pattern() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s/in", "a.csv", "1,a\n");
        f.put("PUT file:///b.csv @s/in", "b.csv", "2,b\n");
        f.put("PUT file:///c.csv @s/other", "c.csv", "3,c\n");
        let files =
            |sql: &str| -> Vec<String> { f.texts(sql).into_iter().map(|r| r[0].clone()).collect() };
        assert_eq!(
            files("COPY INTO t FROM @s/in/ FILES = ('b.csv')"),
            ["s/in/b.csv"]
        );
        assert_eq!(
            files("COPY INTO t FROM @s PATTERN = '.*/a[.]csv'"),
            ["s/in/a.csv"]
        );
        assert_eq!(
            files("COPY INTO db.public.t FROM @db.public.s/other"),
            ["s/other/c.csv"]
        );
        assert_eq!(
            f.texts("select id from t order by id"),
            [["1"], ["2"], ["3"]]
        );
        assert_eq!(
            f.error("COPY INTO t FROM @s FILES = ('nope.csv')").code,
            "091016"
        );
        assert_eq!(f.error("COPY INTO t FROM @s FILES = ('')").code, "001008");
        assert_eq!(
            files("COPY INTO t FROM @s/in FILES = ('a.csv', 'a.csv') FORCE = TRUE"),
            ["s/in/a.csv"]
        );
        assert_eq!(f.texts("select count(*) from t where id = 1"), [["2"]]);
        assert_eq!(
            f.error("COPY INTO t FROM @s FILES = ('a.csv') PATTERN = '.*'")
                .code,
            "SNOWMOCK-0001"
        );
        assert_eq!(f.error("COPY INTO nope FROM @s").code, "002003");
        assert_eq!(f.error("COPY INTO t FROM @nope").code, "002003");
    }

    #[test]
    fn copy_reads_the_file_format_of_the_statement_the_stage_or_a_name() {
        let f = Fixture::new();
        let content = "id|name\n1|\"a|b\"\n2|NULL\n";
        f.put("PUT file:///a.csv @s", "a.csv", content);
        let inline = "FILE_FORMAT = (TYPE = CSV FIELD_DELIMITER = '|' SKIP_HEADER = 1 \
                      FIELD_OPTIONALLY_ENCLOSED_BY = '\"' NULL_IF = ('NULL'))";
        f.run(&format!("COPY INTO t FROM @s {inline}"));
        let expected = [["1", "a|b"], ["2", "NULL"]];
        assert_eq!(f.texts("select id, name from t order by id"), expected);

        f.run("create or replace table t (id number, name varchar)");
        f.run(
            "create file format ff type = csv field_delimiter = '|' skip_header = 1 \
             field_optionally_enclosed_by = '\"' null_if = ('NULL')",
        );
        f.run("COPY INTO t FROM @s FILE_FORMAT = (FORMAT_NAME = 'ff')");
        assert_eq!(f.texts("select id, name from t order by id"), expected);

        f.run("create or replace table t (id number, name varchar)");
        f.run(&format!("create stage s2 {inline}"));
        f.put("PUT file:///a.csv @s2", "a.csv", content);
        f.run("COPY INTO t FROM @s2");
        assert_eq!(f.texts("select id, name from t order by id"), expected);

        f.run("create stage s3 file_format = (format_name = ff)");
        f.put("PUT file:///a.csv @s3", "a.csv", content);
        f.run("create or replace table t (id number, name varchar)");
        f.run("COPY INTO t FROM @s3");
        assert_eq!(f.texts("select id, name from t order by id"), expected);

        assert_eq!(
            f.error("COPY INTO t FROM @s FILE_FORMAT = (FORMAT_NAME = nope) FORCE = TRUE")
                .code,
            "002003"
        );

        // What a stage or a named format keeps is read back as it was written:
        // backslashes, quotes and a line end among the values.
        f.run("create or replace table t (name varchar, id number)");
        let options = "field_delimiter = ';' field_optionally_enclosed_by = '''' \
                       null_if = ('\\\\N') escape_unenclosed_field = '\\\\' record_delimiter = '\\n'";
        f.run(&format!(
            "create stage s4 file_format = (type = csv {options})"
        ));
        f.put("PUT file:///q.csv @s4", "q.csv", "'it''s';\\N\n");
        f.run("COPY INTO t FROM @s4");
        f.run(&format!(
            "create temporary file format quoted type = csv {options}"
        ));
        f.run("COPY INTO t FROM @s4 FILE_FORMAT = (FORMAT_NAME = quoted) FORCE = TRUE");
        assert_eq!(
            f.texts("select name, id from t"),
            [["it's", "NULL"], ["it's", "NULL"]]
        );

        // A stage's own copy options would change what a COPY does.
        f.run("create stage s5 copy_options = (purge = true)");
        f.put("PUT file:///a.csv @s5", "a.csv", "x,1\n");
        assert_eq!(f.error("COPY INTO t FROM @s5").code, "SNOWMOCK-0001");
    }

    #[test]
    fn copy_loads_nothing_when_a_record_is_bad() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        f.put("PUT file:///b.csv @s", "b.csv", "2,b\n3\n");
        let e = f.error("COPY INTO t FROM @s");
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100080", "22000"));
        assert!(
            e.message.starts_with(
                "Number of columns in file (1) does not match that of the corresponding table (2)"
            ) && e.message.ends_with("File 's/b.csv', line 2, character 1"),
            "{}",
            e.message
        );
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
        // A value that doesn't convert fails as it does in an INSERT.
        f.put("PUT file:///b.csv @s overwrite = true", "b.csv", "x,b\n");
        assert_eq!(f.error("COPY INTO t FROM @s").code, "100038");
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
        // Nothing was recorded as loaded, so a good file loads later.
        f.put("PUT file:///b.csv @s overwrite = true", "b.csv", "2,b\n");
        assert_eq!(f.texts("COPY INTO t FROM @s").len(), 2);
        assert_eq!(f.texts("select count(*) from t"), [["2"]]);
    }

    #[test]
    fn copy_with_columns_counts_and_purge() {
        let f = Fixture::new();
        f.run("create or replace table t (id number, name varchar default 'none', n number)");
        f.put("PUT file:///a.csv @s", "a.csv", "7,1\n8,2,extra\n9\n");
        f.run(
            "COPY INTO t (n, id) FROM @s \
             FILE_FORMAT = (ERROR_ON_COLUMN_COUNT_MISMATCH = FALSE) PURGE = TRUE",
        );
        assert_eq!(
            f.texts("select id, name, n from t order by n"),
            [
                ["1", "none", "7"],
                ["2", "none", "8"],
                ["NULL", "none", "9"]
            ]
        );
        assert_eq!(f.texts("LIST @s"), Vec::<Vec<String>>::new(), "purged");
        // A file without records is loaded, with no rows.
        f.put("PUT file:///e.csv @s", "e.csv", "");
        assert_eq!(
            f.texts("COPY INTO t FROM @s")[0][..4],
            ["s/e.csv", "LOADED", "0", "0"]
        );
    }

    #[test]
    fn copy_refuses_what_it_does_not_do_as_snowflake_does() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        for options in [
            "ON_ERROR = CONTINUE",
            "ON_ERROR = SKIP_FILE",
            "VALIDATION_MODE = RETURN_ERRORS",
            "MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE",
            "FILE_FORMAT = (TYPE = JSON)",
            "FILE_FORMAT = (TYPE = PARQUET)",
            "FILE_FORMAT = (COMPRESSION = BZ2)",
            "FILE_FORMAT = (FIELD_DELIMITER = '||')",
            "FILE_FORMAT = (RECORD_DELIMITER = ';')",
            "FILE_FORMAT = (TRIM_SPACE = TRUE)",
            "FILE_FORMAT = (ESCAPE = '\\\\')",
            "FILE_FORMAT = (DATE_FORMAT = 'DD/MM/YYYY')",
            "FILE_FORMAT = (ENCODING = 'SJIS')",
            "FILE_FORMAT = (FORMAT_NAME = ff SKIP_HEADER = 1)",
        ] {
            assert_eq!(
                f.error(&format!("COPY INTO t FROM @s {options}")).code,
                "SNOWMOCK-0001",
                "{options}"
            );
        }
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
        // The defaults, written out, are accepted.
        f.run(
            "COPY INTO t FROM @s ON_ERROR = ABORT_STATEMENT FILE_FORMAT = (TYPE = 'CSV' \
             COMPRESSION = AUTO RECORD_DELIMITER = '\\n' FIELD_DELIMITER = ',' ESCAPE = NONE \
             ESCAPE_UNENCLOSED_FIELD = '\\\\' TRIM_SPACE = FALSE ENCODING = 'UTF8' \
             DATE_FORMAT = AUTO EMPTY_FIELD_AS_NULL = TRUE SKIP_BYTE_ORDER_MARK = TRUE)",
        );
        assert_eq!(f.texts("select count(*) from t"), [["1"]]);
    }

    /// A Parquet file with the columns `id`, `Name` and `extra`.
    fn people_parquet() -> Vec<u8> {
        use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
        let columns: Vec<(&str, ArrayRef)> = vec![
            ("id", Arc::new(Int64Array::from(vec![1, 2]))),
            ("Name", Arc::new(StringArray::from(vec![Some("Ada"), None]))),
            ("extra", Arc::new(StringArray::from(vec!["x", "y"]))),
        ];
        let batch = RecordBatch::try_from_iter(columns).unwrap();
        snowmock_storage::stage::write_parquet(&batch).unwrap()
    }

    #[test]
    fn copy_loads_parquet_by_a_transformation() {
        let f = Fixture::new();
        f.put_bytes("PUT file:///p.parquet @s", "p.parquet", people_parquet());
        let parquet = "FILE_FORMAT = (TYPE = PARQUET COMPRESSION = auto)";
        // What write_pandas sends, binds included.
        let out = f
            .run_bound(
                &format!(
                    "COPY INTO IDENTIFIER(?) (name, id) \
                     FROM (SELECT $1:\"Name\" AS name, $1:\"id\"::NUMBER(38, 0) AS id FROM '@\"DB\".\"PUBLIC\".\"S\"') \
                     {parquet} ON_ERROR=?"
                ),
                &["db.public.t", "abort_statement"],
            )
            .unwrap();
        assert_eq!(out.rows.len(), 1);
        assert_eq!(
            f.texts("select id, name from t order by id"),
            [["1", "Ada"], ["2", "NULL"]]
        );
        // An element the file doesn't have is NULL; its name keeps its case.
        f.run(&format!(
            "COPY INTO t FROM (SELECT $1:id, $1:name FROM @s) {parquet} FORCE = TRUE"
        ));
        assert_eq!(
            f.texts("select id, name from t order by id, name"),
            [["1", "Ada"], ["1", "NULL"], ["2", "NULL"], ["2", "NULL"]]
        );

        for (select, code) in [
            ("$1:id", "002020"),
            ("$1:id, $1:\"Name\", $1:extra", "002020"),
            ("$1, $1:\"Name\"", "SNOWMOCK-0001"),
            ("$2:id, $1:\"Name\"", "SNOWMOCK-0001"),
            ("$1:id::VARCHAR, $1:\"Name\"", "SNOWMOCK-0001"),
            ("$1:id::NUMBER(10, 2), $1:\"Name\"", "SNOWMOCK-0001"),
        ] {
            let sql = format!("COPY INTO t FROM (SELECT {select} FROM @s) {parquet} FORCE = TRUE");
            assert_eq!(f.error(&sql).code, code, "{select}");
        }
        let bound = |sql: &str, binds: &[&str]| f.run_bound(sql, binds).unwrap_err().code;
        assert_eq!(
            bound(&format!("COPY INTO t FROM @s {parquet} ON_ERROR=?"), &[]),
            "002049"
        );
        assert_eq!(
            bound(
                &format!("COPY INTO t FROM @s {parquet} ON_ERROR=?"),
                &["continue"]
            ),
            "SNOWMOCK-0001"
        );
        assert_eq!(f.texts("select count(*) from t"), [["4"]]);
    }

    #[test]
    fn copy_loads_parquet_by_column_name() {
        let f = Fixture::new();
        f.put_bytes("PUT file:///p.parquet @s", "p.parquet", people_parquet());
        let parquet = "FILE_FORMAT = (TYPE = PARQUET)";
        // Without a way to map the file's columns, only a VARIANT could take a record.
        assert_eq!(
            f.error(&format!("COPY INTO t FROM @s {parquet}")).code,
            "SNOWMOCK-0001"
        );
        f.run(&format!(
            "COPY INTO t FROM @s {parquet} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
        ));
        assert_eq!(
            f.texts("select id, name from t order by id"),
            [["1", "Ada"], ["2", "NULL"]]
        );
        // With the case counted, the file's `id` and `Name` are not `ID` and `NAME`.
        f.run(&format!(
            "COPY INTO t FROM @s {parquet} MATCH_BY_COLUMN_NAME = CASE_SENSITIVE FORCE = TRUE"
        ));
        assert_eq!(f.texts("select count(*) from t where id is null"), [["2"]]);
        f.run("create or replace table t (\"id\" number, \"Name\" varchar)");
        f.run(&format!(
            "COPY INTO t FROM @s {parquet} MATCH_BY_COLUMN_NAME = CASE_SENSITIVE"
        ));
        assert_eq!(
            f.texts("select \"id\", \"Name\" from t order by 1"),
            [["1", "Ada"], ["2", "NULL"]]
        );

        for options in [
            "MATCH_BY_COLUMN_NAME = SOMETIMES",
            "FILE_FORMAT = (TYPE = PARQUET USE_LOGICAL_TYPE = FALSE) MATCH_BY_COLUMN_NAME = CASE_SENSITIVE",
            "FILE_FORMAT = (TYPE = PARQUET COMPRESSION = LZO) MATCH_BY_COLUMN_NAME = CASE_SENSITIVE",
            "FILE_FORMAT = (TYPE = PARQUET SKIP_HEADER = 1) MATCH_BY_COLUMN_NAME = CASE_SENSITIVE",
            "FILE_FORMAT = (TYPE = CSV) MATCH_BY_COLUMN_NAME = CASE_SENSITIVE",
            "FILE_FORMAT = (TYPE = ORC) MATCH_BY_COLUMN_NAME = CASE_SENSITIVE",
        ] {
            let code = f
                .error(&format!("COPY INTO t FROM @s {options} FORCE = TRUE"))
                .code;
            assert!(
                code == "SNOWMOCK-0001" || code == "001008",
                "{options}: {code}"
            );
        }
        // Two file columns for one target: no choice is made.
        {
            use arrow::array::{ArrayRef, Int64Array, RecordBatch};
            let columns: Vec<(&str, ArrayRef)> = vec![
                ("id", Arc::new(Int64Array::from(vec![1]))),
                ("ID", Arc::new(Int64Array::from(vec![2]))),
            ];
            let batch = RecordBatch::try_from_iter(columns).unwrap();
            let bytes = snowmock_storage::stage::write_parquet(&batch).unwrap();
            f.put_bytes("PUT file:///two.parquet @s/two", "two.parquet", bytes);
            let sql = format!(
                "COPY INTO t FROM @s/two {parquet} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
            );
            assert_eq!(f.error(&sql).code, "SNOWMOCK-0001");
        }
        // A file that isn't Parquet.
        f.put("PUT file:///a.csv @s/other", "a.csv", "1,a\n");
        let bad =
            format!("COPY INTO t FROM @s/other {parquet} MATCH_BY_COLUMN_NAME = CASE_SENSITIVE");
        assert_eq!(f.error(&bad).code, "SNOWMOCK-0001");
    }

    #[test]
    fn infer_schema_lists_the_columns_of_parquet_files() {
        let f = Fixture::new();
        f.run("create file format pq type = parquet");
        f.run("create file format plain type = csv");
        let infer = |location: &str, format: &str| {
            format!(
                "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '{location}', FILE_FORMAT => '{format}'))"
            )
        };
        // No files: no columns.
        assert_eq!(f.texts(&infer("@s", "pq")), Vec::<Vec<String>>::new());
        f.put_bytes("PUT file:///p.parquet @s/in", "p.parquet", people_parquet());
        f.put_bytes("PUT file:///q.parquet @s/in", "q.parquet", people_parquet());
        let out = f.run(&infer("@s/in/", "pq"));
        assert_eq!(out.kind, crate::StatementKind::Select);
        assert_eq!(
            out.columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            [
                "COLUMN_NAME",
                "TYPE",
                "NULLABLE",
                "EXPRESSION",
                "FILENAMES",
                "ORDER_ID"
            ]
        );
        let files = "s/in/p.parquet, s/in/q.parquet";
        assert_eq!(
            f.texts(&infer("@db.public.s/in/", "db.public.pq")),
            [
                [
                    "id",
                    "NUMBER(38, 0)",
                    "Boolean(false)",
                    "$1:\"id\"::NUMBER(38, 0)",
                    files,
                    "0"
                ],
                [
                    "Name",
                    "TEXT",
                    "Boolean(true)",
                    "$1:\"Name\"::TEXT",
                    files,
                    "1"
                ],
                [
                    "extra",
                    "TEXT",
                    "Boolean(false)",
                    "$1:\"extra\"::TEXT",
                    files,
                    "2"
                ],
            ]
        );
        // With binds, as write_pandas sends it.
        let bound = f
            .run_bound(
                "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => ?, FILE_FORMAT => ?))",
                &["@\"DB\".\"PUBLIC\".\"S\"", "pq"],
            )
            .unwrap();
        assert_eq!(bound.rows.len(), 3);
        // The inferred types are types a table and a COPY cast can have.
        f.run("create or replace table t (\"id\" NUMBER(38, 0), \"Name\" TEXT)");
        f.run(
            "COPY INTO t FROM (SELECT $1:\"id\"::NUMBER(38, 0), $1:\"Name\"::TEXT FROM @s/in/p) \
             FILE_FORMAT = (TYPE = PARQUET)",
        );
        assert_eq!(f.texts("select count(*) from t"), [["2"]]);

        assert_eq!(f.error(&infer("@s", "plain")).code, "SNOWMOCK-0001");
        assert_eq!(f.error(&infer("@s", "nope")).code, "002003");
        assert_eq!(f.error(&infer("@nope", "pq")).code, "002003");
        f.put("PUT file:///a.csv @s/csv", "a.csv", "1,a\n");
        assert_eq!(f.error(&infer("@s/csv", "pq")).code, "SNOWMOCK-0001");
    }

    #[test]
    fn copy_selects_fields_of_csv_records() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "one,1,x\ntwo,2\n");
        f.run("COPY INTO t FROM (SELECT t.$2, $1 FROM @s t)");
        assert_eq!(
            f.texts("select id, name from t order by id"),
            [["1", "one"], ["2", "two"]]
        );
        // A field a record doesn't have is NULL.
        f.run(
            "COPY INTO t (name, id) FROM (SELECT $3 AS n, $2::NUMBER(38,0) FROM @s) FORCE = TRUE",
        );
        assert_eq!(
            f.texts("select id, name from t where name is null or name = 'x' order by id"),
            [["1", "x"], ["2", "NULL"]]
        );
        assert_eq!(
            f.error("COPY INTO t FROM (SELECT $1:a, $2 FROM @s) FORCE = TRUE")
                .code,
            "SNOWMOCK-0001"
        );
        assert_eq!(
            f.error("COPY INTO t (nope) FROM (SELECT $1 FROM @s)").code,
            "000904"
        );
    }

    #[test]
    fn identifier_names_an_object_by_a_string_or_a_bind() {
        let f = Fixture::new();
        f.run_bound(
            "CREATE TEMPORARY STAGE IDENTIFIER(?) FILE_FORMAT=(TYPE=PARQUET)",
            &["\"st\""],
        )
        .unwrap();
        assert_eq!(
            f.upload("PUT file:///a.csv @\"st\"").location,
            format!("named/DB/PUBLIC/st/{START}")
        );
        f.run("insert into identifier('db.public.t') values (1, 'a')");
        let rows = f
            .run_bound("select name from identifier(?) where id = ?", &["T", "1"])
            .unwrap()
            .rows;
        assert_eq!(rows, [[Value::text("a")]]);
        f.run_bound("DROP STAGE IF EXISTS IDENTIFIER(?)", &["\"st\""])
            .unwrap();
        assert_eq!(f.error("LIST @\"st\"").code, "002003");
        assert!(
            f.run_bound("select * from identifier(?)", &["t; drop table t"])
                .is_err()
        );
        assert_eq!(f.texts("select count(*) from t"), [["1"]]);
    }

    #[test]
    fn describing_changes_nothing() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        let described = f
            .svc
            .describe(&f.token, "COPY INTO t FROM @s", &BTreeMap::new())
            .unwrap();
        assert_eq!(described.rows.len(), 0);
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
        assert_eq!(f.texts("COPY INTO t FROM @s").len(), 1);
    }

    #[test]
    fn http_dates() {
        assert_eq!(
            http_date(Timestamp::from_micros(0)),
            "Thu, 01 Jan 1970 00:00:00 GMT"
        );
        assert_eq!(
            http_date(Timestamp::from_micros(START + 3_723_000_000)),
            "Fri, 25 Dec 2026 07:02:03 GMT"
        );
    }
}
