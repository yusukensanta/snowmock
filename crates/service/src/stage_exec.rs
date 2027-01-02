//! Staged files: `PUT`, `GET`, `LIST`, `REMOVE` and `COPY INTO <table>` (see
//! `docs/internals/stages.md`).
//!
//! The service resolves a stage location against the session and the catalog
//! (cloud services), keeps the files in the stage store (storage), and for a
//! `COPY` has the engine read them and write the table's new partitions
//! (compute). A `PUT` and a `GET` move no bytes here: the answer tells the
//! driver where to upload to or download from, and the transfer goes over
//! HTTP through [`Service::stage_put`] and [`Service::stage_read`].

mod binds;
mod describe;
pub(crate) use describe::{may_have_directory, merged_directory};
mod external;
mod format_name;
mod header;
mod infer;
mod on_error;
mod parquet;
mod query;
pub(crate) mod unload;

pub(crate) use query::texts_of;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write;
use std::sync::{Mutex, PoisonError};

use snowmock_catalog::object_types::{self, ObjectType, Scope};
use snowmock_catalog::{CatalogObject, CreateMode, LoadedFile, MetadataStore, ObjectKey, Table};
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value, civil};
use snowmock_exec::load::{self, Compression, CsvFormat, JsonFormat, ParquetFormat, ParquetRows};
use snowmock_exec::{ColumnSpec, HeldColumn, HeldTable, Numbers, SessionFormats, Texts};
use snowmock_sql::stage::resolve_staged_arguments;
use snowmock_sql::stage::{
    CopyField, CopyInto, CopyItem, Get, InferSchema, List, OptionValue, Options, Put, PutLocation,
    Remove, StageLocation, StageRef, format_options, is_null_if_list, list_items, object_name,
};
use snowmock_sql::{
    Compiled, Given, Named, ObjName, ObjectAlter, TableChange, resolve_identifiers,
};
use snowmock_storage::stage::{StageStore, StagedFile};
use snowmock_storage::stage::{enums_as_text, parquet_schema, read_parquet, read_parquet_values};

pub(crate) use self::describe::{describe_stage, options as kept_options, show_stages};
pub(crate) use self::external::check_stage_change;
use self::header::Header;
use self::on_error::{Failure, Job, OnError, Validation};
use self::parquet::{ParquetOptions, unread};
pub(crate) use self::query::Staging;
use crate::catalog_exec::{CatalogExec, Output};
use crate::data_exec::CHANGE_ATTEMPTS;
use crate::txn::{Transacting, Writes};
use crate::variables::Variables;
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
    /// The files, as paths below `location`. There can be none; the driver gets
    /// the answer all the same.
    pub files: Vec<String>,
    /// The key of the stage in the stage store: the file `path` is the staged
    /// file `<location>/<path>`.
    pub location: String,
    /// The local directory, as written after `file://`.
    pub target: String,
    /// `PARALLEL`: how many threads the driver may use.
    pub parallel: u32,
}

/// A column that `INFER_SCHEMA` found in one or more files.
struct Inferred<'a> {
    name: String,
    ty: String,
    nullable: bool,
    /// The files that have it, by their path in the stage.
    files: Vec<&'a str>,
    /// Its place in the first of them, counted from 0.
    order: usize,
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

/// The key prefix of the files of a named stage.
pub(crate) fn named_root(key: &ObjectKey, created_on: Timestamp) -> String {
    format!(
        "named/{}/{}/{}/{}",
        segment(key.database.as_deref().unwrap_or_default()),
        segment(key.schema.as_deref().unwrap_or_default()),
        segment(&key.name),
        created_on.as_micros()
    )
}

/// The key prefix of the files in the stage of a table.
pub(crate) fn table_root(
    (database, schema, name): (&str, &str, &str),
    created_on: Timestamp,
) -> String {
    format!(
        "table/{}/{}/{}/{}",
        segment(database),
        segment(schema),
        segment(name),
        created_on.as_micros()
    )
}

impl Stage {
    /// What tells this stage from others: the last part of its key.
    fn id(&self) -> &str {
        self.root.rsplit('/').next().unwrap_or_default()
    }

    /// What a table's load history knows a file of this stage by. Not by the
    /// stage's name, which can change, and with the time of the upload: a file
    /// that is staged again is a new one, whatever is in it (recorded).
    fn loaded_as(&self, file: &StagedFile) -> (String, String) {
        let kind = self.root.split('/').next().unwrap_or_default();
        let name = format!("{kind}/{}/{}", self.id(), self.path(file));
        let version = format!("{}@{}", file.md5, file.last_modified.as_micros());
        (name, version)
    }

    /// The key of the file at `path` in this stage, the path as it is.
    fn key(&self, path: &str) -> SfResult<String> {
        if path.contains(['\n', '\r']) {
            return Err(SfError::not_supported(format!(
                "a staged file with a line break in its path ('{path}')"
            )));
        }
        Ok(format!("{}/{path}", self.root))
    }

    /// The path in the stage of a file of it.
    fn path<'a>(&self, file: &'a StagedFile) -> &'a str {
        file.key.get(self.root.len() + 1..).unwrap_or_default()
    }

    /// The file at `path` as an error of a JSON value names it: a named
    /// stage's files are below `stages/<id>/` in Snowflake's bucket
    /// (recorded 2026-12-26).
    fn in_bucket(&self, path: &str) -> String {
        match self.object {
            Some(_) => format!("stages/{}/{path}", self.id()),
            None => path.to_string(),
        }
    }
}

/// The files that a `COPY` names.
#[derive(Default)]
struct Picked {
    /// Those to load.
    files: Vec<Selected>,
    /// Those in `FILES` that were loaded before.
    loaded: Vec<Selected>,
    /// The names in `FILES` that aren't staged.
    missing: Vec<String>,
    /// How many files there were to load before `SIZE_LIMIT`.
    candidates: usize,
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

/// The parenthesized form of a file format that is given by its name alone.
/// Nothing in a string of stored text is an escape.
fn named_format(name: &str) -> String {
    format!("(FORMAT_NAME = '{name}')")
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

/// The directory that a `PUT` writes to for the path of a location; `None`
/// for the stage's root. One slash at its end is dropped. What Snowflake does
/// with a `PUT` to a path that has a slash at its start, or an empty, `.` or
/// `..` part, isn't recorded, so it is refused.
fn put_directory(path: &str) -> SfResult<Option<&str>> {
    if path.is_empty() {
        return Ok(None);
    }
    let directory = path.strip_suffix('/').unwrap_or(path);
    if directory
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == ".." || s.contains(['\n', '\r']))
    {
        return Err(SfError::not_supported(format!(
            "PUT to a stage path with a slash at its start, or an empty, '.' or '..' part ('{path}')"
        )));
    }
    Ok(Some(directory))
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

/// `TRUE` or `FALSE` of `PUT`, which quotes a value that it refuses as it was
/// written (recorded 2026-12-30), not in upper case.
fn put_boolean(key: &str, value: &OptionValue) -> SfResult<bool> {
    boolean(key, value).map_err(|refused| match value {
        OptionValue::Word(written) | OptionValue::Text(written) => invalid(key, written),
        _ => refused,
    })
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

/// `NULL_IF` of a format that has none by default, which `GET_DDL` writes as
/// `()`: nothing is replaced.
fn no_null_if(value: &OptionValue) -> SfResult<()> {
    let empty = match value {
        OptionValue::List(items) => items.is_empty(),
        // A named file format keeps its list as text.
        OptionValue::Word(w) | OptionValue::Text(w) => {
            w.starts_with('(') && list_items(w)?.is_empty()
        }
        OptionValue::Options(_) | OptionValue::Bind(_) => false,
    };
    if empty {
        Ok(())
    } else {
        Err(SfError::not_supported("NULL_IF with strings to replace"))
    }
}

/// `SIZE_LIMIT`: a number of bytes written as a number, or `NULL` for none.
fn size_limit(key: &str, value: &OptionValue) -> SfResult<Option<u64>> {
    match value {
        OptionValue::Word(w) if w.eq_ignore_ascii_case("NULL") => Ok(None),
        OptionValue::Word(w) => w.parse().map(Some).map_err(|_| invalid(key, w)),
        OptionValue::Text(t) => Err(invalid(key, &format!("'{t}'"))),
        _ => Err(invalid(key, "a list")),
    }
}

/// Takes files until those taken have more bytes than `limit`, so at least
/// one. Which ones Snowflake takes first isn't fixed; here they are in the
/// order of `FILES` or of `LIST`.
fn up_to(files: Vec<Selected>, limit: Option<u64>) -> Vec<Selected> {
    let Some(limit) = limit else {
        return files;
    };
    let mut taken = 0_u64;
    let mut within: Vec<Selected> = Vec::new();
    for file in files {
        // A name that `FILES` has twice is loaded once, and counts once
        // (recorded).
        if !within.iter().any(|w| w.file.key == file.file.key) {
            if taken > limit {
                continue;
            }
            taken = taken.saturating_add(file.file.size);
        }
        within.push(file);
    }
    within
}

/// A character option: one character, or `NONE` for none.
fn character(key: &str, value: &OptionValue) -> SfResult<Option<char>> {
    match value {
        // Also in quotes, as `GET_DDL` writes it.
        OptionValue::Word(w) | OptionValue::Text(w) if w.eq_ignore_ascii_case("NONE") => Ok(None),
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

/// A `FIELD_DELIMITER`: up to 20 characters without a line end. One that is
/// written by its codes, such as `0x7c`, or by a name is refused: taken as it
/// stands it would split wrongly. So is one of several characters with a quote
/// in it.
fn delimiter(key: &str, value: &OptionValue) -> SfResult<String> {
    let found = match value {
        OptionValue::Word(w) | OptionValue::Text(w) => w.as_str(),
        _ => return Err(invalid(key, "a list")),
    };
    let several = found.chars().count() > 1;
    let coded = several
        && (found.starts_with("0x")
            || found.starts_with("0X")
            || found.contains(['\\', '"', '\''])
            || found.chars().all(|c| c.is_ascii_alphabetic()));
    if found.is_empty() || found.chars().count() > 20 || found.contains(['\n', '\r']) || coded {
        return Err(SfError::not_supported(format!("{key} = '{found}'")));
    }
    Ok(found.to_string())
}

/// A `RECORD_DELIMITER`: a line end, or up to 20 characters as
/// [`delimiter`] takes them.
fn record_delimiter(key: &str, value: &OptionValue) -> SfResult<String> {
    // A named file format's value has lost its quotes.
    let (OptionValue::Word(found) | OptionValue::Text(found)) = value else {
        return Err(invalid(key, "a list"));
    };
    if found.is_empty() || found.chars().count() > 20 {
        return Err(invalid(&key.to_lowercase(), &format!("'{found}'")));
    }
    if ["\n", "\r\n", "\r"].contains(&found.as_str()) {
        return Ok(found.clone());
    }
    if found.eq_ignore_ascii_case("NONE") {
        return Err(SfError::not_supported(format!("{key} = NONE")));
    }
    delimiter(key, value)
}

/// `ESCAPE`: one character, or `NONE`.
fn escape(key: &str, value: &OptionValue) -> SfResult<Option<char>> {
    match value {
        OptionValue::Word(w) | OptionValue::Text(w)
            if w.chars().count() != 1 && !w.eq_ignore_ascii_case("NONE") =>
        {
            Err(invalid(&key.to_lowercase(), &format!("'{w}'")))
        }
        _ => character(key, value),
    }
}

/// Fails for an escape character that is another option's too.
fn check_escapes(format: &CsvFormat) -> SfResult<()> {
    let conflict = |value: char, first: &str, second: &str| {
        let shown = match value {
            '"' => "\\\"".to_string(),
            c => c.to_string(),
        };
        Err(SfError::new(
            "001019",
            "22023",
            format!(
                "SQL compilation error:\nvalue [{shown}] for parameter '{first}' conflict with \
                 parameter '{second}'"
            ),
        ))
    };
    if let Some(escape) = format.escape {
        if format.enclosed_by == Some(escape) {
            return conflict(escape, "FIELD_OPTIONALLY_ENCLOSED_BY", "ESCAPE");
        }
        if format.field_delimiter.starts_with(escape) {
            return conflict(escape, "ESCAPE", "FIELD_DELIMITER");
        }
    }
    // What Snowflake does with these isn't recorded.
    if let Some(escape) = format.escape_unenclosed.filter(|&c| c != '\\')
        && (format.enclosed_by == Some(escape)
            || format.field_delimiter.contains(escape)
            || format.record_delimiter.contains(escape))
    {
        return Err(SfError::not_supported(
            "an ESCAPE_UNENCLOSED_FIELD that is part of a delimiter or the enclosing character",
        ));
    }
    Ok(())
}

/// Fails for a `FIELD_DELIMITER` and a `RECORD_DELIMITER` that can't be told
/// apart (recorded).
fn check_delimiters(format: &CsvFormat) -> SfResult<()> {
    let (field, record) = (&format.field_delimiter, &format.record_delimiter);
    let error = |code: &str, message: String| {
        let message = format!("SQL compilation error:\n{message}");
        Err(SfError::new(code, "22023", message))
    };
    let codes = |s: &str| -> String {
        let codes: Vec<String> = s.bytes().map(|b| format!("\\x{b:02x}")).collect();
        codes.concat()
    };
    if field == record {
        return error(
            "001019",
            format!(
                "value [{record}] for parameter 'RECORD_DELIMITER' conflict with parameter \
                 'FIELD_DELIMITER'"
            ),
        );
    }
    if record.contains(field.as_str()) {
        return error(
            "001118",
            format!(
                "FIELD_DELIMITER: '{}' can not be a substring of RECORD_DELIMITER: '{}'.",
                codes(field),
                codes(record)
            ),
        );
    }
    if field.contains(record.as_str()) {
        return Err(SfError::not_supported(
            "a FIELD_DELIMITER that holds the RECORD_DELIMITER",
        ));
    }
    Ok(())
}

/// How a CSV or JSON file is compressed.
fn compression(key: &str, value: &OptionValue) -> SfResult<Compression> {
    match word(key, value)?.as_str() {
        "AUTO" => Ok(Compression::Auto),
        "GZIP" => Ok(Compression::Gzip),
        "ZSTD" => Ok(Compression::Zstd),
        "BZ2" => Ok(Compression::Bz2),
        "BROTLI" => Ok(Compression::Brotli),
        "DEFLATE" => Ok(Compression::Deflate),
        "RAW_DEFLATE" => Ok(Compression::RawDeflate),
        "NONE" => Ok(Compression::None),
        other => Err(SfError::not_supported(format!("COMPRESSION = {other}"))),
    }
}

/// How the files of a `COPY` are read.
enum FileFormat {
    Csv(CsvFormat),
    Json(JsonFormat),
    Parquet(ParquetOptions),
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
        Some("JSON") => json_format(options).map(FileFormat::Json),
        Some("PARQUET") => parquet_format(options),
        Some(other) => Err(SfError::not_supported(format!(
            "COPY from files of TYPE = {other}"
        ))),
    }
}

/// The options of a JSON file format.
fn json_format(options: &Options) -> SfResult<JsonFormat> {
    let mut format = JsonFormat::default();
    for (key, value) in options {
        let key = key.as_str();
        match key {
            // The extension is for a file that COPY INTO <location> writes.
            "TYPE" | "FILE_EXTENSION" => {}
            "NULL_IF" => no_null_if(value)?,
            "COMPRESSION" => format.compression = compression(key, value)?,
            "STRIP_OUTER_ARRAY" => format.strip_outer_array = boolean(key, value)?,
            "STRIP_NULL_VALUES" => format.strip_null_values = boolean(key, value)?,
            "ALLOW_DUPLICATE" => format.allow_duplicate = boolean(key, value)?,
            "SKIP_BYTE_ORDER_MARK" | "MULTI_LINE" => only(key, value, &["TRUE"])?,
            "DATE_FORMAT" | "TIME_FORMAT" | "TIMESTAMP_FORMAT" => only(key, value, &["AUTO"])?,
            "BINARY_FORMAT" => only(key, value, &["HEX"])?,
            "TRIM_SPACE" | "ENABLE_OCTAL" | "REPLACE_INVALID_CHARACTERS" | "IGNORE_UTF8_ERRORS" => {
                only(key, value, &["FALSE"])?;
            }
            other => {
                return Err(SfError::not_supported(format!(
                    "the JSON file format option {other}"
                )));
            }
        }
    }
    Ok(format)
}

/// The options of a Parquet file format. A Parquet file says itself how it
/// is compressed, so `COMPRESSION` changes nothing.
fn parquet_format(options: &Options) -> SfResult<FileFormat> {
    let mut read = ParquetOptions {
        binary_as_text: true,
        logical_types: None,
        vectorized: false,
    };
    for (key, value) in options {
        let key = key.as_str();
        match key {
            "TYPE" => {}
            "NULL_IF" => no_null_if(value)?,
            "USE_VECTORIZED_SCANNER" => read.vectorized = boolean(key, value)?,
            "COMPRESSION" => only(key, value, &["AUTO", "SNAPPY", "NONE"])?,
            "BINARY_AS_TEXT" => read.binary_as_text = boolean(key, value)?,
            "USE_LOGICAL_TYPE" => read.logical_types = Some(boolean(key, value)?),
            "TRIM_SPACE" | "REPLACE_INVALID_CHARACTERS" => only(key, value, &["FALSE"])?,
            other => {
                return Err(SfError::not_supported(format!(
                    "the Parquet file format option {other}"
                )));
            }
        }
    }
    Ok(FileFormat::Parquet(read))
}

/// Where the value of a target column comes from in a record.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// The field at this index of a CSV record, and whether a cast to the
    /// column's type is written around it.
    Field(usize, bool),
    /// The element of this name of a Parquet record.
    Element(String),
    /// The value of this expression over the record's fields, and which of
    /// them it reads.
    Expr(String, BTreeSet<usize>),
}

/// How the records of a file become rows of the target columns.
enum Plan {
    /// A CSV record's fields are the columns, in order; a JSON record is the
    /// one column.
    Positional,
    /// A transformation: one source for each column.
    Items(Vec<Source>),
    /// `MATCH_BY_COLUMN_NAME`: a column takes the element of its name.
    ByName { case_sensitive: bool },
}

/// Whether a column of type `ty` holds semi-structured values.
fn semi_structured(ty: SfType) -> bool {
    matches!(ty, SfType::Variant | SfType::Object | SfType::Array)
}

/// The error for a file whose records are objects and that has no one column
/// to go to.
fn one_column(format: &str) -> SfError {
    SfError::new(
        "002019",
        "0A000",
        format!(
            "SQL compilation error:\n{format} file format can produce one and only one column of \
             type variant, object, or array. Load data into separate columns using the \
             MATCH_BY_COLUMN_NAME copy option or copy with transformation."
        ),
    )
}

/// Fails for `VALIDATION_MODE` over records that a delimiter other than a
/// line feed ends: the places that it would show aren't Snowflake's.
fn check_validated_delimiter(options: &CopyOptions<'_>, format: &FileFormat) -> SfResult<()> {
    let own = matches!(format, FileFormat::Csv(csv) if csv.record_delimiter != "\n");
    if own && options.validation.is_some() {
        return Err(SfError::not_supported(
            "VALIDATION_MODE with a RECORD_DELIMITER other than a line feed",
        ));
    }
    Ok(())
}

/// Fails for a `MATCH_BY_COLUMN_NAME` that Snowflake refuses: beside a
/// transformation or a column list, and for CSV files without
/// `PARSE_HEADER`. It looks at nothing else of them first, not even whether
/// the columns exist (recorded 2026-12-25).
fn check_match_by(copy: &CopyInto, options: &CopyOptions<'_>, format: &FileFormat) -> SfResult<()> {
    let refuse = |code: &str, message: &str| {
        Err(SfError::new(
            code,
            "0A000",
            format!("SQL compilation error: match_by_column_name {message}"),
        ))
    };
    if options.match_by.is_none() {
        return Ok(());
    }
    if copy.select.is_none() && matches!(format, FileFormat::Csv(csv) if !csv.parse_header) {
        return refuse(
            "002170",
            "option is not supported for file format CSV without PARSE_HEADER = TRUE",
        );
    }
    if copy.select.is_some() || !copy.columns.is_empty() {
        return refuse("002171", "is not supported with copy transform");
    }
    Ok(())
}

/// The plan for a `COPY`: from its transformation, or its
/// `MATCH_BY_COLUMN_NAME`, or neither. `columns` are the target columns.
fn plan(
    copy: &CopyInto,
    options: &CopyOptions<'_>,
    format: &FileFormat,
    (columns, formats): (&[(&str, SfType)], &SessionFormats),
) -> SfResult<Plan> {
    let Some(items) = &copy.select else {
        return match (options.match_by, format) {
            (None, FileFormat::Csv(_)) => Ok(Plan::Positional),
            (Some(case_sensitive), _) => Ok(Plan::ByName { case_sensitive }),
            (None, FileFormat::Json(_)) => match columns {
                [(_, ty)] if semi_structured(*ty) => Ok(Plan::Positional),
                _ => Err(one_column("JSON")),
            },
            (None, FileFormat::Parquet(_)) => match columns {
                [(_, SfType::Variant)] => Ok(Plan::Positional),
                // An internal error on Snowflake (recorded 2026-12-25).
                [(_, SfType::Object | SfType::Array)] => Err(SfError::not_supported(
                    "COPY of whole Parquet records into an OBJECT or ARRAY column",
                )),
                _ => Err(one_column("PARQUET")),
            },
        };
    };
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
    let objects = match format {
        FileFormat::Csv(_) => None,
        FileFormat::Json(_) => Some("JSON"),
        FileFormat::Parquet(_) => Some("PARQUET"),
    };
    if let Some(objects) = objects
        && items.iter().any(|i| i.reads.last() > Some(&1))
    {
        return Err(one_column(objects));
    }
    items
        .iter()
        .zip(columns)
        .map(|(item, (_, ty))| source(item, *ty, format, formats))
        .collect::<SfResult<_>>()
        .map(Plan::Items)
}

/// The source that one item of a transformation names, for a column of type `ty`.
fn source(
    item: &CopyItem,
    ty: SfType,
    format: &FileFormat,
    formats: &SessionFormats,
) -> SfResult<Source> {
    // The value is converted when it is inserted into the column, so a cast
    // to the column's own type changes nothing. Any other cast would, and so
    // does one that reads the text in a format that the column doesn't.
    let other_cast = |field: &CopyField| match &field.cast {
        Some(_) if matches!(ty, SfType::Binary { .. }) && formats.reads_binary() => Ok(true),
        Some(cast) => snowmock_sql::type_of(cast).map(|t| t != ty),
        None => Ok(false),
    };
    let expr = || Source::Expr(item.expr.clone(), item.reads.clone());
    // Text for a semi-structured column is read as JSON, unless a cast makes
    // it a value of that type before (recorded).
    let as_it_is = |field: &CopyField| match &field.cast {
        Some(_) if semi_structured(ty) => Ok(false),
        _ => other_cast(field).map(|other| !other),
    };
    match (format, &item.field) {
        (FileFormat::Csv(_), Some(field)) if field.element.is_none() && as_it_is(field)? => {
            Ok(Source::Field(field.field - 1, field.cast.is_some()))
        }
        (FileFormat::Parquet(_), Some(field)) if field.field == 1 && !other_cast(field)? => {
            Ok(match &field.element {
                Some(element) => Source::Element(element.clone()),
                None => expr(),
            })
        }
        _ => Ok(expr()),
    }
}

/// Adds the rows of one CSV file, whose path in the stage is `file`. Gives
/// `failed` each record that can't be read, which ends the reading or leaves
/// the record out. Returns the number of records.
fn csv_rows(
    (file, modified): (&str, Timestamp),
    content: &str,
    format: &CsvFormat,
    (plan, formats): (&Plan, &SessionFormats),
    into: &mut Loading<'_>,
    failed: &mut dyn FnMut(Failure) -> SfResult<()>,
) -> SfResult<u64> {
    // A transformation reads as many fields as the highest `$n` it names.
    let selected = match plan {
        Plan::Items(sources) => {
            let last = sources.iter().filter_map(|s| match s {
                Source::Field(index, _) => Some(index + 1),
                Source::Expr(_, reads) => reads.last().copied(),
                Source::Element(_) => None,
            });
            Some(last.max().unwrap_or(0))
        }
        _ => None,
    };
    let expected = selected.unwrap_or(into.columns.len());
    let (read, unread) = load::csv_all(content, format, expected).map_err(|e| match e {
        // In the header: any other is among the `unread`.
        load::CsvError::Problem(p) => load_error(
            (p.code, p.sqlstate, &p.message),
            (file, p.line, p.character),
            (p.row, p.record_line),
            &column_text(into.column(p.field)),
        ),
        load::CsvError::Other(e) => e,
    })?;
    // Reported before any record (recorded).
    let header = match (plan, &read.header) {
        (Plan::ByName { case_sensitive }, Some(names)) => {
            Some(Header::new(names, into.columns, *case_sensitive)?)
        }
        _ => None,
    };
    // With a transformation or a column list Snowflake names the field, `$n`,
    // and not the target column (recorded).
    let by_number = (selected.is_some() || into.listed).then_some(expected);
    for record in unread {
        failed(unreadable(into, file, by_number, record))?;
    }
    // Snowflake reports a wrong number of fields in one way until a record
    // has had the right one, and in another after it (recorded 2026-12-26).
    let mut fitted = false;
    let from = into.origins.len();
    let strict = format.error_on_column_count_mismatch;
    let name: std::rc::Rc<str> = file.into();
    for record in read.records {
        let next = after(&record);
        let mut starts = record.values.clone();
        if let Plan::Items(sources) = plan {
            // A field the record doesn't have is NULL.
            starts.clear();
            for (column, source) in into.cells.iter_mut().zip(sources) {
                let index = match source {
                    Source::Field(index, _) => index,
                    Source::Expr(_, reads) => {
                        // An error in it is shown at the first field it reads.
                        let first = reads.first().and_then(|n| record.values.get(n - 1));
                        starts.push(first.copied().unwrap_or((record.line, 1)));
                        continue;
                    }
                    Source::Element(_) => {
                        return Err(SfError::internal("element of a CSV record"));
                    }
                };
                column.push(record.fields.get(*index).cloned().flatten());
                starts.push(
                    record
                        .values
                        .get(*index)
                        .copied()
                        .unwrap_or((record.line, 1)),
                );
            }
            for (n, field) in &mut into.fields {
                let value = n.checked_sub(1).and_then(|at| record.fields.get(at));
                field.push(value.cloned().flatten());
            }
        } else if let Some(header) = &header {
            if let Some(failure) = header.wrong_count(into, file, &record, format) {
                failed(failure)?;
                continue;
            }
            starts = header.push(into, &record);
        } else {
            // With a column list nothing is wrong with another number, as with
            // a transformation (recorded 2026-12-25).
            let right = into.cells.len();
            let before = fitted;
            fitted |= record.fields.len() == right;
            if strict && !into.listed && record.fields.len() != right {
                failed(into.column_count(file, &record, (right, before), format))?;
                continue;
            }
            // Without the check, fields that are missing are NULL and fields
            // beyond the columns are not loaded.
            let mut fields = record.fields.into_iter();
            for column in &mut into.cells {
                column.push(fields.next().flatten());
            }
        }
        into.origins.push(Origin {
            file: name.clone(),
            modified,
            line: record.line,
            row: record.row,
            next,
            starts,
        });
    }
    mark_padded(into, plan, formats, from);
    if into.truncate {
        truncate(into, from);
    }
    Ok(read.parsed)
}

/// Put before a field that a `COPY` doesn't read as a date or a time, though a
/// cast of it would: no cast reads it then, and messages are told without it.
const PADDED: char = '\u{2}';

/// Marks those of the rows from `from` on whose padding Snowflake's `COPY`
/// refuses (recorded 2026-12-26): white space before a date or a timestamp,
/// and white space around a number that stands for a date or a time.
fn mark_padded(into: &mut Loading<'_>, plan: &Plan, formats: &SessionFormats, from: usize) {
    for (index, (column, values)) in into.columns.iter().zip(&mut into.cells).enumerate() {
        // A cast that is written reads the field as any cast does.
        if let Plan::Items(sources) = plan
            && matches!(sources.get(index), Some(Source::Field(_, true)))
        {
            continue;
        }
        let ty = into.table.columns.iter().find(|c| c.name == *column);
        // How a format of the session takes padding isn't recorded.
        if ty.is_some_and(|c| !formats.reads_auto(c.ty)) {
            continue;
        }
        let leading = match ty.map(|c| c.ty) {
            Some(
                SfType::Date
                | SfType::TimestampNtz { .. }
                | SfType::TimestampLtz { .. }
                | SfType::TimestampTz { .. },
            ) => true,
            Some(SfType::Time { .. }) => false,
            _ => continue,
        };
        for value in values.iter_mut().skip(from).flatten() {
            let trimmed = value.trim_matches(|c: char| c.is_ascii_whitespace());
            let number = !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit());
            let refused = number && trimmed.len() < value.len()
                || leading && value.starts_with(|c: char| c.is_ascii_whitespace());
            if refused {
                value.insert(0, PADDED);
            }
        }
    }
}

/// Cuts the strings of the rows from `from` on that are too long for their
/// columns: by characters.
fn truncate(into: &mut Loading<'_>, from: usize) {
    for (column, values) in into.columns.iter().zip(&mut into.cells) {
        let target = into.table.columns.iter().find(|c| c.name == *column);
        let Some(SfType::Varchar { length }) = target.map(|c| c.ty) else {
            continue;
        };
        let length = usize::try_from(length).unwrap_or(usize::MAX);
        for value in values.iter_mut().skip(from).flatten() {
            if let Some((end, _)) = value.char_indices().nth(length) {
                value.truncate(end);
            }
        }
    }
}

/// The failure of a record that can't be read. `fields`: how many the
/// statement reads, if it names them by their numbers.
fn unreadable(
    into: &Loading<'_>,
    file: &str,
    fields: Option<usize>,
    load::Unread { problem: p, next }: load::Unread,
) -> Failure {
    let field = format!("${}", p.field + 1);
    let column = match fields {
        Some(fields) => {
            let name = (p.field < fields).then_some(field.as_str());
            (into.table.name.as_str(), name, p.field + 1)
        }
        None => into.column(p.field),
    };
    Failure {
        error: SfError::new(p.code, p.sqlstate, p.message),
        file: file.to_string(),
        line: p.line,
        character: p.character,
        row: p.row,
        row_line: p.record_line,
        next,
        column: column_text(column),
        order: 0,
        end: None,
    }
}

/// The place that Snowflake gives when it has read a whole record: the next
/// line, unless the file ends.
fn after_line(record: &load::Record) -> (u64, usize) {
    if record.last {
        record.end
    } else {
        (record.end.0 + 1, 1)
    }
}

/// Where the record after `record` starts.
fn after(record: &load::Record) -> (u64, usize) {
    if record.last {
        on_error::FILE_END
    } else {
        (record.end.0 + 1, 1)
    }
}

/// Adds the rows of one JSON file, whose path in the stage is `file`.
fn json_rows(
    (file, modified): (&str, Timestamp),
    in_errors: &str,
    bytes: Vec<u8>,
    format: JsonFormat,
    plan: &Plan,
    into: &mut Loading<'_>,
    limit: u64,
) -> SfResult<FileLoad> {
    let content = load::text(file, bytes, format.compression, limit)?;
    let records = load::json(&content, format);
    // The first record that is wrong, whichever way, as the file has them. The
    // records before a broken one are those that its number counts.
    let unread = records.as_ref().err().map_or(u64::MAX, |e| e.row);
    if let Some(first) = misfits(&content, format, plan, (into.table, into.columns)).first()
        && first.row <= unread
    {
        return Err(load_error(
            ("100069", "22P02", first.message),
            (in_errors, 0, 0),
            // The records before it.
            (first.row - 1, first.row_line),
            broken_column(plan, into.columns),
        ));
    }
    let records = records.map_err(|e| {
        let broken = &e.broken;
        load_error(
            (
                "100069",
                "22P02",
                &format!("Error parsing JSON: {}", broken.reason),
            ),
            (in_errors, broken.line, broken.character),
            (e.row, e.start),
            broken_column(plan, into.columns),
        )
    })?;
    let count = u64::try_from(records.len()).unwrap_or(u64::MAX);
    let records = (1..).zip(&records);
    push_objects((file, modified), records, plan, into);
    Ok(FileLoad::Loaded {
        parsed: count,
        loaded: count,
    })
}

/// A JSON value that the one `OBJECT` or `ARRAY` column of a `COPY` refuses.
#[derive(Debug)]
struct Misfit {
    /// The record's number in the file, from 1.
    row: u64,
    /// The line on which the value before it ends, or 1.
    row_line: u64,
    /// [`load::json_shapes`]'s end of it.
    end: usize,
    message: &'static str,
}

/// The values of a file that have no place in the column that gets them whole:
/// an `OBJECT` column takes objects and an `ARRAY` column arrays, and either
/// takes JSON `null` as SQL NULL, if it may be NULL (recorded 2026-12-26).
/// None for any other load.
fn misfits(
    content: &str,
    format: JsonFormat,
    plan: &Plan,
    (table, columns): (&Table, &[&str]),
) -> Vec<Misfit> {
    let (Plan::Positional, [name]) = (plan, columns) else {
        return Vec::new();
    };
    let Some(column) = table.columns.iter().find(|c| c.name == *name) else {
        return Vec::new();
    };
    let (wanted, message) = match column.ty {
        SfType::Object => (load::Shape::Object, "Error parsing JSON: not an object"),
        SfType::Array => (load::Shape::Array, "Error parsing JSON: not an array"),
        _ => return Vec::new(),
    };
    let mut found = Vec::new();
    let (mut line, mut counted) = (1, 0);
    for (row, (shape, end)) in (1..).zip(load::json_shapes(content, format)) {
        let message = match shape {
            load::Shape::Null if !column.nullable => "Error parsing JSON: ''",
            load::Shape::Null | load::Shape::Broken => "",
            shape if shape == wanted => "",
            _ => message,
        };
        if !message.is_empty() {
            found.push(Misfit {
                row,
                row_line: line,
                end,
                message,
            });
        }
        // Each byte is looked at once.
        let to = end.min(content.len()).max(counted);
        let read = &content.as_bytes()[counted..to];
        line += read.iter().map(|b| u64::from(*b == b'\n')).sum::<u64>();
        counted = to;
    }
    found
}

/// What an error calls the place of a JSON value that can't be read: the
/// column that would get it, or `$1` with a transformation (recorded
/// 2026-12-25).
fn broken_column<'c>(plan: &Plan, columns: &[&'c str]) -> &'c str {
    match (plan, columns) {
        (Plan::Positional, [column]) => column,
        _ => "$1",
    }
}

/// Adds the records of a JSON file with their numbers in it.
fn push_objects<'r>(
    (file, modified): (&str, Timestamp),
    records: impl Iterator<Item = (u64, &'r load::JsonRecord)>,
    plan: &Plan,
    into: &mut Loading<'_>,
) {
    let name: std::rc::Rc<str> = file.into();
    for (row, record) in records {
        if let Plan::ByName { case_sensitive } = plan {
            for (column, name) in into.cells.iter_mut().zip(into.columns) {
                column.push(record.attribute(name, *case_sensitive));
            }
        } else {
            for (_, field) in &mut into.fields {
                field.push(record.stored());
            }
        }
        into.origins.push(Origin::of_object(&name, modified, row));
    }
}

/// Adds the rows of one Parquet file as text to those target columns whose
/// index is one of `texts`, and returns how many there were. A list, struct or
/// map that goes to a `VARCHAR` column is read as `nested` says.
fn parquet_rows(
    file: &str,
    bytes: Vec<u8>,
    (binary_as_text, logical_types, nested): (bool, bool, ParquetFormat),
    (plan, targets, formats): (&Plan, &[(&str, SfType)], &SessionFormats),
    into: &mut Loading<'_>,
    texts: &dyn Fn(usize) -> bool,
) -> SfResult<u64> {
    let names = into.columns;
    let mut batches = read_parquet(bytes.clone(), logical_types, into.limit)
        .map_err(|why| unread(file, into.limit, why))?;
    // Only the vectorized scanner reads nothing nested.
    if !nested.nested {
        batches = enums_as_text(batches);
    }
    // Whether the target column at `index` takes the file's column `n`.
    let takes = |index: usize, n: &str| match plan {
        Plan::Items(sources) => matches!(&sources[index], Source::Element(e) if e == n),
        Plan::ByName {
            case_sensitive: true,
        } => n == names[index],
        Plan::ByName {
            case_sensitive: false,
        } => n.eq_ignore_ascii_case(names[index]),
        Plan::Positional => false,
    };
    let is_nested = |n: &str| {
        batches.first().is_some_and(|batch| {
            let schema = batch.schema();
            let field = schema.column_with_name(n);
            field.is_some_and(|(_, f)| f.data_type().is_nested())
        })
    };
    let into_text = |i: usize| matches!(targets[i].1, SfType::Varchar { .. });
    // Such a column is JSON in a VARCHAR column, not the text of its values.
    let as_json =
        |n: &str| is_nested(n) && (0..names.len()).any(|i| texts(i) && takes(i, n) && into_text(i));
    let elsewhere = |n: &str| (0..names.len()).any(|i| texts(i) && takes(i, n) && !into_text(i));
    let wanted = |n: &str| {
        (0..names.len()).any(|i| texts(i) && takes(i, n)) && (!as_json(n) || elsewhere(n))
    };
    let columns = load::parquet(file, &batches, binary_as_text, &wanted)?;
    let json = if columns.names.iter().any(|n| as_json(n)) {
        let (batches, numbers) =
            read_parquet_values(bytes, into.limit).map_err(|why| unread(file, into.limit, why))?;
        let rows = ParquetRows {
            file,
            batches: &batches,
            numbers: &numbers,
            zone: into.zone,
        };
        rows.compact_columns((nested, formats), &as_json)?
    } else {
        Vec::new()
    };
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
    let cells = into.cells.iter_mut().enumerate();
    for (index, column) in cells.filter(|(index, _)| texts(*index)) {
        let found = one(&|n| takes(index, n))?;
        match found {
            // A column the file doesn't have is NULL in every row.
            None => column.extend(std::iter::repeat_n(None, columns.rows)),
            Some(at) if into_text(index) && as_json(&columns.names[at]) => {
                let found = json.iter().find(|(n, _)| *n == columns.names[at]);
                let Some((_, values)) = found else {
                    return Err(SfError::internal("a nested Parquet column"));
                };
                column.extend(values.iter().cloned());
            }
            Some(at) => {
                let format = load::CellFormat {
                    formats,
                    zone: into.zone,
                    logical_types,
                };
                column.extend(columns.cells(at, targets[index].1, format)?);
            }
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
            "COMPRESSION" => format.compression = compression(key, value)?,
            "FIELD_DELIMITER" => format.field_delimiter = delimiter(key, value)?,
            "RECORD_DELIMITER" => format.record_delimiter = record_delimiter(key, value)?,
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
                    // A named file format keeps its list as text. A string
                    // in quotes is one string, whatever it looks like.
                    OptionValue::Word(w) if is_null_if_list(w) => list_items(w)?,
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
            "ESCAPE_UNENCLOSED_FIELD" => format.escape_unenclosed = character(key, value)?,
            "ESCAPE" => format.escape = escape(key, value)?,
            "SKIP_BLANK_LINES" => format.skip_blank_lines = boolean(key, value)?,
            "TRIM_SPACE" => format.trim_space = boolean(key, value)?,
            "PARSE_HEADER" => format.parse_header = boolean(key, value)?,
            "REPLACE_INVALID_CHARACTERS" | "MULTI_LINE" => {
                only(key, value, &["FALSE"])?;
            }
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
    check_delimiters(&format)?;
    check_escapes(&format)?;
    Ok(format)
}

/// `INFER_SCHEMA` of Parquet files.
fn infer_parquet(
    ordered: bool,
    ignore_case: bool,
    options: ParquetOptions,
    stage: &Stage,
    mut files: Vec<(Selected, Vec<u8>)>,
) -> SfResult<Output> {
    let mut found: Vec<Inferred> = Vec::new();
    let count = files.len();
    let mut names_of_first: Option<Vec<String>> = None;
    for (file, bytes) in &mut files {
        let name = stage.path(&file.file);
        let logical = options.logical();
        let schema = parquet_schema(std::mem::take(bytes), logical).ok_or_else(|| {
            SfError::not_supported(format!(
                "INFER_SCHEMA from a file that can't be read as Parquet ('{name}')"
            ))
        })?;
        // With files that differ, Snowpark's order is not the order found,
        // and it asks again without its `PATTERN` when it gets an error.
        // Refused, it reads each record as one `VARIANT`.
        if ordered {
            let names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
            if *names_of_first.get_or_insert_with(|| names.clone()) != names {
                return Err(SfError::not_supported(format!(
                    "INFER_SCHEMA ... ORDER BY over files with different columns ('{name}')"
                )));
            }
        }
        let mut of_file = HashSet::new();
        for (order, field) in schema.fields().iter().enumerate() {
            let column_name = column_name(field.name(), ignore_case, &mut of_file, name)?;
            let ty = load::parquet_type(field.data_type()).ok_or_else(|| {
                SfError::not_supported(format!(
                    "INFER_SCHEMA of the Parquet column '{}' of type {} ('{name}')",
                    field.name(),
                    field.data_type(),
                ))
            })?;
            match found.iter_mut().find(|c| c.name == column_name) {
                Some(column) if column.ty != ty => {
                    return Err(SfError::not_supported(format!(
                        "INFER_SCHEMA over files whose column '{}' has the types {} and {ty}",
                        column.name, column.ty
                    )));
                }
                Some(column) => {
                    column.nullable |= field.is_nullable();
                    column.files.push(name);
                }
                None => found.push(Inferred {
                    name: column_name,
                    ty,
                    nullable: field.is_nullable(),
                    files: vec![name],
                    order,
                }),
            }
        }
    }
    Ok(inferred(found, count, |c| field_expression(c, ignore_case)))
}

/// The expression that reads the column `c` of a record that is one value.
fn field_expression(c: &Inferred<'_>, ignore_case: bool) -> String {
    if ignore_case {
        let name = c.name.replace('\\', "\\\\").replace('\'', "''");
        format!("GET_IGNORE_CASE($1, '{name}')::{}", c.ty)
    } else {
        // As recorded, the name is not quoted, whatever is in it.
        format!("$1:{}::{}", c.name, c.ty)
    }
}

/// A column's name in `INFER_SCHEMA`: with `IGNORE_CASE` in upper case
/// (recorded 2026-12-30). `of_file` holds those that the file has had.
fn column_name(
    written: &str,
    ignore_case: bool,
    of_file: &mut HashSet<String>,
    path: &str,
) -> SfResult<String> {
    if !ignore_case {
        return Ok(written.to_string());
    }
    let name = written.to_uppercase();
    // `GET_IGNORE_CASE` compares in lower case, which wouldn't find `straße`
    // by `STRASSE`.
    if name.to_lowercase() != written.to_lowercase() {
        return Err(SfError::not_supported(format!(
            "INFER_SCHEMA with IGNORE_CASE over the column '{written}' ('{path}')"
        )));
    }
    if !of_file.insert(name.clone()) {
        return Err(SfError::not_supported(format!(
            "INFER_SCHEMA with IGNORE_CASE over columns that differ in case only ('{path}')"
        )));
    }
    Ok(name)
}

/// `MAX_FILE_COUNT` or `MAX_RECORDS_PER_FILE`: a number above zero.
fn count(key: &str, value: Option<&OptionValue>) -> SfResult<Option<u64>> {
    let refused = |value: &str| {
        // Recorded 2026-12-30.
        Err(SfError::new(
            "001422",
            "22023",
            format!("SQL compilation error:\ninvalid value '{value}' for property '{key}'"),
        ))
    };
    match value {
        None => Ok(None),
        Some(OptionValue::Word(w)) => match w.parse::<u64>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => refused(w),
        },
        Some(OptionValue::Text(t)) => refused(t),
        Some(_) => refused("?"),
    }
}

/// The files that the `FILES` of an `INFER_SCHEMA` names, each once. A `/`
/// stands between the location and a name (recorded 2026-12-30), unlike in a
/// `COPY`.
fn named_files(
    stages: &StageStore,
    stage: &Stage,
    location: &str,
    files: &OptionValue,
) -> SfResult<Vec<Selected>> {
    let names = match files {
        OptionValue::Text(name) => std::slice::from_ref(name),
        OptionValue::List(names) => names.as_slice(),
        _ => return Err(invalid("FILES", "a value that is not a string or a list")),
    };
    let base = location.trim_end_matches('/');
    let mut found: Vec<Selected> = Vec::new();
    for name in names {
        let name = name.trim_start_matches('/');
        let path = if base.is_empty() {
            name.to_string()
        } else {
            format!("{base}/{name}")
        };
        let shown = format!("{}{path}", stage.shown);
        let Some(file) = stages.head(&stage.key(&path)?)? else {
            // The code is recorded; Snowflake's message names its own storage.
            return Err(SfError::new(
                "100112",
                "22000",
                format!("Remote file '@{shown}' was not found."),
            ));
        };
        if !found.iter().any(|f| f.file.key == file.key) {
            found.push(Selected { file, shown });
        }
    }
    Ok(found)
}

/// The result of an `INFER_SCHEMA` over `count` files.
fn inferred(
    found: Vec<Inferred<'_>>,
    count: usize,
    expression: impl Fn(&Inferred<'_>) -> String,
) -> Output {
    let rows = found
        .into_iter()
        .map(|c| {
            let expression = expression(&c);
            vec![
                text(c.name),
                text(c.ty),
                // A column that some file lacks can be NULL (recorded).
                Value::Boolean(c.nullable || c.files.len() < count),
                text(expression),
                text(c.files.join(", ")),
                number(u64::try_from(c.order).unwrap_or(u64::MAX)),
            ]
        })
        .collect();
    Output {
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
    }
}

/// The files of `stage` whose path in it starts with `prefix`, the path of a
/// location as it was written. With a `PATTERN`, only those whose whole path
/// the pattern matches, the part that the location gives included.
fn select(
    stages: &StageStore,
    stage: &Stage,
    prefix: &str,
    pattern: Option<&str>,
) -> SfResult<Vec<Selected>> {
    let pattern = pattern
        .map(|p| {
            regex::Regex::new(&format!("^(?:{p})$")).map_err(|_| {
                SfError::new(
                    "002042",
                    "42601",
                    format!("Invalid regular expression pattern '{p}'."),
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
            if !path.starts_with(prefix) {
                return None;
            }
            // A named stage's files are below `stages/<id>/` in Snowflake's
            // bucket, and a pattern sees that part too (recorded).
            let whole = match stage.object {
                Some(_) => format!("stages/{}/{path}", stage.id()),
                None => path.to_string(),
            };
            if pattern.as_ref().is_some_and(|p| !p.is_match(&whole)) {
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
#[allow(clippy::struct_excessive_bools)] // One for each option that is TRUE or FALSE.
struct CopyOptions<'a> {
    files: Option<&'a Vec<String>>,
    pattern: Option<String>,
    format: Option<&'a OptionValue>,
    force: bool,
    purge: bool,
    on_error: OnError,
    validation: Option<Validation>,
    /// `TRUNCATECOLUMNS`, or `ENFORCE_LENGTH = FALSE`: a string that is too
    /// long for its column is cut to its length.
    truncate: bool,
    /// `MATCH_BY_COLUMN_NAME`: whether the case of the names counts; `None`
    /// when columns are not matched by name.
    match_by: Option<bool>,
    /// `RETURN_FAILED_ONLY`: the result has one row for all files that
    /// loaded, and one for each of the others.
    failed_only: bool,
    /// `SIZE_LIMIT`: no more files once those taken have more bytes.
    size_limit: Option<u64>,
}

impl<'a> CopyOptions<'a> {
    /// Reads the options. One that snowmock doesn't know is refused.
    fn read(options: &'a Options) -> SfResult<Self> {
        let mut read = Self {
            files: None,
            pattern: None,
            format: None,
            force: false,
            purge: false,
            on_error: OnError::Abort,
            validation: None,
            truncate: false,
            match_by: None,
            failed_only: false,
            size_limit: None,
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
                "TRUNCATECOLUMNS" => read.truncate |= boolean(key, value)?,
                "ENFORCE_LENGTH" => read.truncate |= !boolean(key, value)?,
                "RETURN_FAILED_ONLY" => read.failed_only = boolean(key, value)?,
                "SIZE_LIMIT" => read.size_limit = size_limit(key, value)?,
                // It is about files whose load history has expired; here
                // none expires.
                "LOAD_UNCERTAIN_FILES" => {
                    boolean(key, value)?;
                }
                "ON_ERROR" => read.on_error = OnError::read(key, value)?,
                "VALIDATION_MODE" => read.validation = Some(Validation::read(key, value)?),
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
        // What Snowflake validates then isn't recorded.
        if read.validation.is_some() && (read.failed_only || read.size_limit.is_some()) {
            return Err(SfError::not_supported(
                "VALIDATION_MODE with RETURN_FAILED_ONLY or SIZE_LIMIT",
            ));
        }
        Ok(read)
    }
}

/// The error for a name in `FILES` that is not staged.
fn remote_file_not_found(shown: &str) -> SfError {
    SfError::new(
        "091016",
        "22000",
        format!(
            "Remote file '@{shown}' was not found. If you are running a copy command, please make \
             sure files are not deleted when they are being loaded or files are not being loaded \
             into two different tables concurrently with auto purge option."
        ),
    )
}

/// The formats for dates and times that the file format of a `COPY` from CSV
/// or JSON files names, taken out of `options`, as the session parameters that
/// say the same. `AUTO` stays, and counts as no format.
fn take_date_formats(options: &mut Options) -> Vec<(String, String)> {
    let parquet = options
        .iter()
        .any(|(key, value)| key == "TYPE" && word("TYPE", value).is_ok_and(|ty| ty == "PARQUET"));
    let mut taken = Vec::new();
    options.retain(|(key, value)| {
        let parameter = match key.as_str() {
            "DATE_FORMAT" => "DATE_INPUT_FORMAT",
            "TIME_FORMAT" => "TIME_INPUT_FORMAT",
            "TIMESTAMP_FORMAT" => "TIMESTAMP_INPUT_FORMAT",
            _ => return true,
        };
        match value {
            OptionValue::Text(format) | OptionValue::Word(format)
                if !parquet && !format.eq_ignore_ascii_case("AUTO") =>
            {
                taken.push((parameter.to_string(), format.clone()));
                false
            }
            _ => true,
        }
    });
    taken
}

/// Refuses a `COPY` with formats of its file format that has to compute a
/// DEFAULT which reads a text as a date or a time: Snowflake reads that one by
/// the session's format.
fn check_defaults(table: &Table, columns: &[&str]) -> SfResult<()> {
    let reads = table.columns.iter().find(|c| {
        !columns.contains(&c.name.as_str())
            && c.default.as_ref().is_some_and(|default| {
                let default = default.to_ascii_uppercase();
                let temporal = matches!(
                    c.ty,
                    SfType::Date
                        | SfType::Time { .. }
                        | SfType::TimestampNtz { .. }
                        | SfType::TimestampLtz { .. }
                        | SfType::TimestampTz { .. }
                );
                default.contains('\'')
                    && (temporal || default.contains("DATE") || default.contains("TIME"))
            })
    });
    match reads {
        Some(column) => Err(SfError::not_supported(format!(
            "the DEFAULT of column {} beside a DATE_FORMAT, TIME_FORMAT or TIMESTAMP_FORMAT of \
             the file format",
            column.name
        ))),
        None => Ok(()),
    }
}

/// Whether a transformation computes a value or writes a cast.
fn computes(plan: &Plan) -> bool {
    matches!(plan, Plan::Items(sources) if sources
        .iter()
        .any(|s| matches!(s, Source::Expr(..) | Source::Field(_, true))))
}

/// The listed `files` with their bytes, for a statement that reads them without
/// keeping others out. One that is gone is an error and never fewer rows.
/// Listing once more wouldn't do: a stage that is renamed meanwhile lists
/// nothing under its old place.
fn read_listed(stages: &StageStore, files: Vec<Selected>) -> SfResult<Vec<(Selected, Vec<u8>)>> {
    files
        .into_iter()
        .map(|file| match stages.read_if_there(&file.file.key)? {
            Some(bytes) => Ok((file, bytes)),
            None => Err(remote_file_not_found(&file.shown)),
        })
        .collect()
}

/// The target columns of a `COPY` with their types.
fn typed_columns<'a>(table: &Table, columns: &[&'a str]) -> SfResult<Vec<(&'a str, SfType)>> {
    columns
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
        .collect()
}

/// Whether the conversion error `code` can come from a column of type `ty`.
fn converts_to(code: &str, ty: SfType) -> bool {
    match code {
        "100038" => matches!(ty, SfType::Number { .. } | SfType::Float),
        "100039" | "100046" => matches!(ty, SfType::Number { .. }),
        "100037" => ty == SfType::Boolean,
        "100040" => ty == SfType::Date,
        "100108" => matches!(ty, SfType::Time { .. }),
        "100115" | "100145" => matches!(ty, SfType::Binary { .. }),
        // One that the engine can't hold.
        code if code == "100035" || code.starts_with("SNOWMOCK") => matches!(
            ty,
            SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } | SfType::TimestampTz { .. }
        ),
        _ => true,
    }
}

/// Where the rows that a `COPY` inserts come from, for its error messages.
struct Origin {
    /// The file's path in its stage.
    file: std::rc::Rc<str>,
    /// When the file was staged.
    modified: Timestamp,
    /// The line the record starts on; 0 for a record that is an object.
    line: u64,
    /// The record's number in the file.
    row: u64,
    /// Where the next record starts.
    next: (u64, usize),
    /// Where each value starts: the line and the position in it.
    starts: Vec<(u64, usize)>,
}

impl Origin {
    /// A record that is an object: its place in the file isn't known.
    fn of_object(file: &std::rc::Rc<str>, modified: Timestamp, row: u64) -> Self {
        Self {
            file: file.clone(),
            modified,
            line: 0,
            row,
            next: on_error::FILE_END,
            starts: Vec::new(),
        }
    }
}

/// The files that a `COPY` reads because the table's load history didn't
/// have them. Another `COPY` can load one while this one reads (#558).
#[derive(Debug)]
pub(crate) struct Unseen {
    /// Each by the name and version that the history knows it by.
    files: Vec<(String, String)>,
    found: Cell<bool>,
}

impl Unseen {
    /// Whether the history of `table` has one of them by now; then the
    /// statement starts again. Call it while no other session can write.
    pub(crate) fn look(
        &self,
        store: &dyn MetadataStore,
        table: (&str, &str, &str),
    ) -> SfResult<bool> {
        if self.files.is_empty() {
            return Ok(false);
        }
        let loaded = store.loads(table)?;
        let loaded: BTreeSet<(&str, &str)> = loaded
            .iter()
            .map(|l| (l.file.as_str(), l.md5.as_str()))
            .collect();
        let has = |(file, md5): &(String, String)| loaded.contains(&(file.as_str(), md5.as_str()));
        if self.files.iter().any(has) {
            self.found.set(true);
        }
        Ok(self.found.get())
    }
}

/// The rows that a `COPY` has read so far, for the target columns.
struct Loading<'a> {
    table: &'a Table,
    /// The target columns, in the order of the values.
    columns: &'a [&'a str],
    /// Whether the statement names them.
    listed: bool,
    /// The values of each target column; none for one that gets an
    /// expression's.
    cells: Vec<Vec<Option<String>>>,
    /// The values of each field `$<n>` that expressions read.
    fields: Vec<(usize, Vec<Option<String>>)>,
    /// Where each row comes from; empty for Parquet files that are read as text.
    origins: Vec<Origin>,
    /// Whether the files are Parquet files.
    parquet: bool,
    /// The files that the table has to remember with the rows.
    loads: Vec<LoadedFile>,
    /// For a `COPY` that writes: what must still be new when it does.
    unseen: Option<&'a Unseen>,
    /// The time zone of the session.
    zone: &'a str,
    /// Whether strings that are too long are cut to their column's length.
    truncate: bool,
    /// The bytes that one file may give when it is read.
    limit: u64,
}

/// How an error names a target column: by the table, the column's name, unless
/// there is none for the field, and its number in the table.
fn column_text((table, column, ordinal): (&str, Option<&str>, usize)) -> String {
    column.map_or_else(
        || format!("\"{table}\"[{ordinal}]"),
        |name| format!("\"{table}\"[\"{name}\":{ordinal}]"),
    )
}

/// Snowflake's message for something wrong at a place in a file.
fn load_error(
    (code, sqlstate, message): (&str, &str, &str),
    (file, line, character): (&str, u64, usize),
    (row, row_line): (u64, u64),
    column: &str,
) -> SfError {
    Failure {
        error: SfError::new(code, sqlstate, message.replace(PADDED, "")),
        file: file.to_string(),
        line,
        character,
        row,
        row_line,
        next: on_error::FILE_END,
        column: column.to_string(),
        order: 0,
        end: None,
    }
    .into_error(true)
}

impl Loading<'_> {
    /// The name and the number in the table of the target column at `index`,
    /// or no name and the next number for a field beyond them.
    fn column(&self, index: usize) -> (&str, Option<&str>, usize) {
        let found = self.columns.get(index).and_then(|name| {
            let ordinal = self.table.columns.iter().position(|c| c.name == *name)?;
            Some((*name, ordinal + 1))
        });
        match found {
            Some((name, ordinal)) => (&self.table.name, Some(name), ordinal),
            None => (&self.table.name, None, index + 1),
        }
    }

    /// What the values are that are text.
    fn texts(&self) -> Texts {
        if self.parquet || self.objects() {
            Texts::Session
        } else {
            Texts::Csv
        }
    }

    /// Whether the records are objects, as in a JSON file.
    fn objects(&self) -> bool {
        self.origins.first().is_some_and(|o| o.line == 0)
    }

    /// The same loading without any rows.
    fn empty(&self) -> Self {
        Self {
            table: self.table,
            columns: self.columns,
            listed: self.listed,
            cells: vec![Vec::new(); self.cells.len()],
            fields: self.fields.iter().map(|(n, _)| (*n, Vec::new())).collect(),
            origins: Vec::new(),
            parquet: self.parquet,
            loads: Vec::new(),
            unseen: self.unseen,
            zone: self.zone,
            truncate: self.truncate,
            limit: self.limit,
        }
    }

    /// The error for a record with more or fewer fields than target columns.
    /// `columns`: the right number, and whether an earlier record had it.
    fn column_count(
        &self,
        file: &str,
        record: &load::Record,
        (columns, fitted): (usize, bool),
        format: &CsvFormat,
    ) -> Failure {
        let fields = record.fields.len();
        let failure = |code: &str, message: String, (line, character), column| Failure {
            error: SfError::new(code, "22000", message),
            file: file.to_string(),
            line,
            character,
            row: record.row,
            row_line: record.line,
            next: after(record),
            column: column_text(column),
            order: 0,
            end: None,
        };
        if fitted && fields < columns {
            let column = self.column(fields);
            let message = format!(
                "End of record reached while expected to parse column '{}'",
                column_text(column)
            );
            return failure("100068", message, record.end, column);
        }
        if fitted {
            // At the delimiter before the first field that is too many.
            let (line, character) = record.begins[columns];
            let message = format!(
                "Field delimiter '{}' found while expecting record delimiter '{}'",
                load::written_delimiter(&format.field_delimiter),
                load::written_delimiter(&format.record_delimiter)
            );
            let length = format.field_delimiter.chars().count();
            let place = (line, character.saturating_sub(length));
            let column = self.column(columns.saturating_sub(1));
            return failure("100016", message, place, column);
        }
        let message = format!(
            "Number of columns in file ({fields}) does not match that of the corresponding table \
             ({columns}), use file format option error_on_column_count_mismatch=false to ignore \
             this error"
        );
        let place = after_line(record);
        let column = if fields < columns {
            self.column(fields.saturating_sub(1))
        } else {
            (self.table.name.as_str(), None, fields)
        };
        failure("100080", message, place, column)
    }

    /// The error `e` of the `INSERT` of these rows, with the place of the
    /// value that caused it: the first one, by rows, that can have.
    fn located(&self, cells: &[&[Option<String>]], e: SfError) -> SfError {
        let types: Vec<_> = self
            .columns
            .iter()
            .map(|name| self.table.columns.iter().find(|c| c.name == *name))
            .collect();
        for (at, origin) in self.origins.iter().enumerate() {
            for (index, column) in types.iter().enumerate() {
                let Some(column) = column else { continue };
                // An expression's values aren't known here.
                let Some(value) = cells.get(index).and_then(|values| values.get(at)) else {
                    continue;
                };
                let value = value.as_deref();
                let start = origin.starts.get(index).copied();
                let start = start.unwrap_or((origin.line, 1));
                let (code, sqlstate, message, place) = match (e.code.as_str(), value, column.ty) {
                    ("100072", None, _) if !column.nullable => {
                        let message = "NULL result in a non-nullable column".to_string();
                        ("100072", "22000", message, (origin.line, 1))
                    }
                    ("100074" | "100078", Some(v), SfType::Varchar { length })
                        if v.chars().count() > usize::try_from(length).unwrap_or(usize::MAX) =>
                    {
                        let message = format!(
                            "User character length limit ({length}) exceeded by string '{v}'"
                        );
                        ("100074", "54000", message, start)
                    }
                    ("100069", Some(v), ty) if semi_structured(ty) && !load::is_json(v) => {
                        let message = format!("Error parsing JSON: {v}");
                        ("100069", "22P02", message, start)
                    }
                    ("100069" | "100072" | "100074" | "100078", _, _)
                    | (_, _, SfType::Varchar { .. }) => {
                        continue;
                    }
                    (code, Some(v), ty)
                        if converts_to(code, ty)
                            && (e.message.contains(&format!("'{v}'"))
                                // Bytes are shown in upper case.
                                || code == "100145"
                                    && e.message.contains(&format!("'{}'", v.to_uppercase()))) =>
                    {
                        (code, e.sqlstate.as_str(), e.message.clone(), start)
                    }
                    _ => continue,
                };
                return load_error(
                    (code, sqlstate, &message),
                    (&origin.file, place.0, place.1),
                    (origin.row, origin.line),
                    &column_text(self.column(index)),
                );
            }
        }
        e
    }
}

/// The name under which the `INSERT` of a `COPY` reads the staged records.
pub(crate) const RECORDS: [&str; 3] = ["SNOWMOCK", "STAGED", "RECORDS"];

/// The column of these records with their numbers.
const ROW: &str = "$row";

/// How a query over these records names them.
pub(crate) fn records_from(alias: Option<&str>) -> String {
    format!(
        "{}{}",
        RECORDS.map(quoted).join("."),
        alias.map_or_else(String::new, |a| format!(" AS {}", quoted(a)))
    )
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The type that a value is cast to for a column of type `ty`: without the
/// length of a string or of bytes, which the `INSERT` checks with an error of its own.
fn cast_name(ty: SfType) -> String {
    match ty {
        SfType::Varchar { .. } => "VARCHAR".to_string(),
        SfType::Binary { .. } => "BINARY".to_string(),
        ty => ty.to_string(),
    }
}

/// What the `INSERT` of a `COPY` selects for each column. `objects`: the
/// records are objects; `parquet`: of a Parquet file. `texts`: the items that are text to read as JSON.
fn inserted_items(
    plan: &Plan,
    columns: &[(&str, SfType)],
    (objects, parquet): (bool, bool),
    texts: &[usize],
) -> Vec<String> {
    columns
        .iter()
        .enumerate()
        .map(|(i, (_, ty))| {
            let to = cast_name(*ty);
            match plan {
                Plan::Items(sources) => match &sources[i] {
                    // Text becomes JSON here as well: also a constant.
                    Source::Expr(expr, _) if texts.contains(&i) => {
                        format!("PARSE_JSON({expr})::{to}")
                    }
                    // Text of a CSV file is read as bytes by the column, and
                    // any other as in a cast (recorded 2026-12-26).
                    Source::Expr(expr, reads)
                        if matches!(ty, SfType::Binary { .. }) && !objects && !reads.is_empty() =>
                    {
                        format!("({expr})")
                    }
                    Source::Expr(expr, _) => format!("({expr})::{to}"),
                    Source::Element(_) if semi_structured(*ty) => format!("\"$c{i}\"::{to}"),
                    _ if semi_structured(*ty) => format!("PARSE_JSON(\"$c{i}\")::{to}"),
                    _ => format!("\"$c{i}\""),
                },
                // Text, which the column converts.
                Plan::ByName { .. } if parquet && !semi_structured(*ty) => format!("\"$c{i}\""),
                Plan::ByName { .. } if objects => format!("\"$c{i}\"::{to}"),
                Plan::Positional if objects => format!("\"$1\"::{to}"),
                Plan::Positional | Plan::ByName { .. } if semi_structured(*ty) => {
                    format!("PARSE_JSON(\"$c{i}\")::{to}")
                }
                Plan::Positional | Plan::ByName { .. } => format!("\"$c{i}\""),
            }
        })
        .collect()
}

/// The `n` of the fields `$<n>` of a record that the expressions of the plan read.
fn expression_fields(plan: &Plan, format: &FileFormat) -> BTreeSet<usize> {
    match (plan, format) {
        (Plan::Positional, FileFormat::Json(_) | FileFormat::Parquet(_)) => BTreeSet::from([1]),
        (Plan::Items(sources), _) => sources
            .iter()
            .filter_map(|source| match source {
                Source::Expr(_, reads) => Some(reads),
                _ => None,
            })
            .flatten()
            .copied()
            .collect(),
        _ => BTreeSet::new(),
    }
}

/// Whether the values are texts that go to their columns as they are.
fn as_text(plan: &Plan, format: &FileFormat, columns: &[(&str, SfType)]) -> bool {
    match format {
        FileFormat::Json(_) => false,
        FileFormat::Csv(_) | FileFormat::Parquet(_) => {
            let computed = |s: &Source| matches!(s, Source::Expr(..));
            !columns.iter().any(|(_, ty)| semi_structured(*ty))
                && !matches!(plan, Plan::Items(sources) if sources.iter().any(computed))
        }
    }
}

/// The error for a string that is too long for its column in the words of a
/// `COPY`.
fn too_long(columns: &[(&str, SfType)], e: SfError) -> SfError {
    let found = matches!(e.code.as_str(), "100074" | "100078")
        .then(|| {
            let rest = e.message.strip_prefix("String '")?;
            rest.strip_suffix("' is too long and would be truncated")
        })
        .flatten();
    // Which column it was isn't known: the first one that is too short for it.
    let limit = found.and_then(|value| {
        let length = value.chars().count();
        columns.iter().find_map(|(_, ty)| match ty {
            SfType::Varchar { length: limit } => {
                (usize::try_from(*limit).unwrap_or(usize::MAX) < length).then_some(*limit)
            }
            _ => None,
        })
    });
    match (found, limit) {
        (Some(value), Some(limit)) => SfError::new(
            "100074",
            "54000",
            format!("User character length limit ({limit}) exceeded by string '{value}'"),
        ),
        _ => e,
    }
}

/// Whether one of the files `keys`, which a `COPY` has listed, is no longer
/// there.
fn any_gone(stages: &StageStore, keys: &[String]) -> SfResult<bool> {
    for key in keys {
        if stages.head(key)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reads the files of a `COPY` that ends with the first error into `into`,
/// and says what was in each.
fn read_files(
    job: &Job<'_>,
    files: Vec<Selected>,
    stages: &StageStore,
    into: &mut Loading<'_>,
) -> SfResult<Vec<(Selected, FileLoad)>> {
    let mut done: Vec<(Selected, FileLoad)> = Vec::with_capacity(files.len());
    for file in files {
        if done
            .iter()
            .any(|(before, _)| before.file.key == file.file.key)
        {
            done.push((file, FileLoad::Repeated));
            continue;
        }
        let bytes = stages.read(&file.file.key)?;
        let origin = (job.stage.path(&file.file), file.file.last_modified);
        let load = match job.format {
            FileFormat::Csv(csv) => {
                let content =
                    load::text(origin.0, bytes, csv.compression, stages.max_decompressed())?;
                let before = into.origins.len();
                let parsed = csv_rows(
                    origin,
                    &content,
                    csv,
                    (job.plan, &job.formats),
                    into,
                    &mut |failure| Err(failure.into_error(true)),
                )?;
                let loaded = u64::try_from(into.origins.len() - before).unwrap_or(u64::MAX);
                FileLoad::Loaded { parsed, loaded }
            }
            FileFormat::Json(json) => {
                let in_errors = job.stage.in_bucket(origin.0);
                json_rows(
                    origin,
                    &in_errors,
                    bytes,
                    *json,
                    job.plan,
                    into,
                    stages.max_decompressed(),
                )?
            }
            FileFormat::Parquet(options) => {
                let rows = parquet::copy_rows(
                    origin,
                    bytes,
                    *options,
                    (job.plan, job.typed),
                    &job.formats,
                    into,
                )?;
                FileLoad::Loaded {
                    parsed: rows,
                    loaded: rows,
                }
            }
        };
        done.push((file, load));
    }
    Ok(done)
}

/// What a `COPY` did with one file.
enum FileLoad {
    /// It read `parsed` records and loaded `loaded` of them.
    Loaded { parsed: u64, loaded: u64 },
    /// A `COPY` that goes on after errors looked at it.
    Checked(on_error::Summary),
    /// It was loaded before, by this statement or another one.
    Repeated,
}

/// What a `COPY` that loaded files returns: one row for each file, or with
/// `failed_only` what [`failed_only`] makes of them.
fn copy_output(files: Vec<(String, FileLoad)>, only_failed: bool) -> Output {
    let out = Output {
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
            .map(|(file, load)| {
                let mut row = vec![text(file)];
                row.extend(match load {
                    FileLoad::Checked(summary) => {
                        row.extend(summary.row());
                        return row;
                    }
                    FileLoad::Loaded { parsed, loaded } => vec![
                        text("LOADED"),
                        number(parsed),
                        number(loaded),
                        number(1),
                        number(0),
                        Value::Null,
                    ],
                    // A file that is named twice, or was loaded before (recorded).
                    FileLoad::Repeated => vec![
                        text("LOAD_SKIPPED"),
                        number(0),
                        number(0),
                        Value::Null,
                        number(1),
                        text("File was loaded before."),
                    ],
                });
                row.extend([Value::Null, Value::Null, Value::Null]);
                row
            })
            .collect(),
        scan: None,
    };
    if only_failed { failed_only(out) } else { out }
}

/// The result with `RETURN_FAILED_ONLY` (recorded): the files that loaded in
/// full become one first row named `-`, and every row says in `file_count`
/// how many files it stands for.
fn failed_only(mut out: Output) -> Output {
    let count_column = Column {
        name: "file_count".to_string(),
        ty: SfType::Number {
            precision: 9,
            scale: 0,
        },
        nullable: true,
    };
    out.columns.insert(1, count_column);
    let integer = |v: &Value| match v {
        Value::Number { unscaled, .. } => u64::try_from(*unscaled).unwrap_or_default(),
        _ => 0,
    };
    let (mut files, mut parsed, mut loaded) = (0, 0, 0);
    let mut others = Vec::new();
    for mut row in out.rows {
        if matches!(&row[1], Value::Text(status) if status == "LOADED") {
            files += 1;
            parsed += integer(&row[2]);
            loaded += integer(&row[3]);
        } else {
            row.insert(1, number(1));
            others.push(row);
        }
    }
    out.rows = Vec::new();
    if files > 0 {
        let mut sum = vec![
            text("-"),
            number(files),
            text("LOADED"),
            number(parsed),
            number(loaded),
            Value::Null,
            number(0),
        ];
        sum.resize(out.columns.len(), Value::Null);
        out.rows.push(sum);
    }
    out.rows.append(&mut others);
    out
}

impl CatalogExec<'_> {
    fn object_type(name: &[&str]) -> SfResult<&'static ObjectType> {
        object_types::by_name(name)
            .map(|(ty, _)| ty)
            .ok_or_else(|| SfError::internal("object type missing"))
    }

    /// When a statement renames a stage or a table: the stage it has now, and
    /// where that will be. `None` for any other statement, and when there is
    /// no such stage, which the statement itself reports.
    fn renamed_stage(&self, compiled: &Compiled, user: &str) -> Option<(Stage, StageLocation)> {
        let (old, new, named) = match compiled {
            Compiled::AlterObject {
                ty,
                name,
                action: ObjectAlter::RenameTo(new),
                ..
            } if ty.name == "STAGE" => (name, new, true),
            Compiled::AlterTable { name, changes, .. } => {
                let new = changes.iter().rev().find_map(|change| match change {
                    TableChange::RenameTo(new) => Some(new),
                    _ => None,
                })?;
                (name, new, false)
            }
            _ => return None,
        };
        let at = |name: ObjName| StageLocation {
            stage: if named {
                StageRef::Named(name)
            } else {
                StageRef::Table(name)
            },
            path: String::new(),
        };
        let before = self.stage(&at(old.clone()), user, "ALTER").ok()?;
        // An unqualified new name stays in the object's own schema.
        let new = if let [name] = new.0.as_slice() {
            let (d, s, _) = self.resolve_table(old, "ALTER").ok()?;
            ObjName(vec![d, s, name.clone()])
        } else {
            new.clone()
        };
        Some((before, at(new)))
    }

    /// When a statement drops or replaces a permanent stage, whose files then
    /// can't come back: the stage. A temporary one can be restored with its
    /// files, and so can one that goes with its schema or database
    /// (recorded).
    fn lost_stage(&self, compiled: &Compiled, user: &str) -> Option<Stage> {
        let temporary = |properties: &BTreeMap<String, String>| {
            properties
                .get("MODIFIERS")
                .is_some_and(|words| words.to_ascii_uppercase().contains("TEMP"))
        };
        let name = match compiled {
            Compiled::DropObject { ty, name, .. } if ty.name == "STAGE" => name,
            Compiled::CreateObject {
                ty,
                name,
                mode: CreateMode::Replace,
                properties,
                ..
            } if ty.name == "STAGE" && !temporary(properties) => name,
            _ => return None,
        };
        let location = StageLocation {
            stage: StageRef::Named(name.clone()),
            path: String::new(),
        };
        let stage = self.stage(&location, user, "DROP").ok()?;
        let object = stage.object.as_ref()?;
        (!temporary(&object.properties)).then_some(stage)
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
                    root: table_root((&d, &s, &t), table.created_on),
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
                        "{action} with the external stage {} (snowmock doesn't reach cloud \
                         storage)",
                        key.qualified()
                    )));
                }
                Ok(Stage {
                    root: named_root(&key, object.created_on),
                    shown: format!("{}/", key.name.to_lowercase()),
                    object: Some(object),
                })
            }
        }
    }

    /// The staged file that an `EXECUTE IMMEDIATE FROM` names: what its errors
    /// call it, and its bytes.
    pub(crate) fn script_bytes(
        &self,
        stages: &StageStore,
        location: &StageLocation,
        user: &str,
    ) -> SfResult<(String, Vec<u8>)> {
        let stage = self.stage(location, user, "EXECUTE IMMEDIATE")?;
        let path = &location.path;
        let key = stage.key(path)?;
        let stage_name = match &location.stage {
            StageRef::Named(name) => name.last().to_string(),
            StageRef::User | StageRef::Table(_) => {
                return Err(SfError::not_supported(
                    "EXECUTE IMMEDIATE FROM a user or a table stage",
                ));
            }
        };
        let found = match stages.head(&key)? {
            Some(_) => stages.read_if_there(&key)?,
            None => None,
        };
        let Some(bytes) = found else {
            let full = stage.object.as_ref().map(|o| o.key.qualified());
            return Err(SfError::new(
                "001501",
                "02000",
                format!(
                    "File '/{path}' not found in stage '{}'.",
                    full.unwrap_or_default()
                ),
            ));
        };
        Ok((format!("@{stage_name}/{path}"), bytes))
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
        let location = match &put.location {
            PutLocation::Written(location) => location.clone(),
            PutLocation::Bind(position) => {
                let bind = ("LOCATION".to_string(), OptionValue::Bind(*position));
                match bound(vec![bind], self.binds)?.pop() {
                    Some((_, OptionValue::Text(text))) => snowmock_sql::stage::location(&text)?,
                    _ => return Err(SfError::internal("the bind of a PUT")),
                }
            }
        };
        let stage = self.stage(&location, user, "PUT")?;
        let directory = put_directory(&location.path)?;
        let mut upload = Upload {
            source: put
                .source
                .strip_prefix("file://")
                .unwrap_or(&put.source)
                .to_string(),
            location: match directory {
                Some(directory) => format!("{}/{directory}", stage.root),
                None => stage.root,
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
                "AUTO_COMPRESS" => upload.auto_compress = put_boolean(key, value)?,
                "OVERWRITE" => upload.overwrite = put_boolean(key, value)?,
                "SOURCE_COMPRESSION" => {
                    let found = word(key, value)?;
                    if !SOURCE_COMPRESSIONS.contains(&found.as_str()) {
                        return Err(invalid(key, &found));
                    }
                    upload.source_compression = found.to_lowercase();
                }
                // These four are all that `PUT` has (recorded 2026-12-30).
                other => {
                    return Err(SfError::new(
                        "001006",
                        "22023",
                        format!("SQL compilation error:\ninvalid parameter '{other}'"),
                    ));
                }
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

    /// A `GET`: the files that the location and `PATTERN` select, which can be
    /// none. The driver makes the result.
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
        // A driver fetches a file by a URL, and takes `.` and `..` out of it: it
        // would ask for another file.
        if let Some(path) = files
            .iter()
            .find(|path| path.split('/').any(|s| s == "." || s == ".."))
        {
            return Err(SfError::not_supported(format!(
                "GET of a staged file with a '.' or '..' part in its path ('{path}')"
            )));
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
        // Also with no file: the driver makes the result, or the error.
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
            snowmock_core::cancel::commit()?;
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

    /// `INFER_SCHEMA`: the columns of the files at a location, with the type
    /// each is read as.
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
        let ignore_case = match &infer.ignore_case {
            None => false,
            Some(OptionValue::Word(w)) if w.eq_ignore_ascii_case("TRUE") => true,
            Some(OptionValue::Word(w)) if w.eq_ignore_ascii_case("FALSE") => false,
            // Recorded 2026-12-30.
            Some(OptionValue::Text(text)) => {
                return Err(SfError::new(
                    "001007",
                    "22023",
                    format!(
                        "SQL compilation error:\ninvalid type [VARCHAR({})] for parameter \
                         'IGNORE_CASE'",
                        text.chars().count()
                    ),
                ));
            }
            Some(_) => return Err(invalid("IGNORE_CASE", "a value that is not a boolean")),
        };
        let max_files = count("MAX_FILE_COUNT", infer.max_file_count.as_ref())?;
        let max_records = count("MAX_RECORDS_PER_FILE", infer.max_records_per_file.as_ref())?;
        let stage = self.stage(&location, user, "INFER_SCHEMA")?;
        let format = self.format_of(Some(&OptionValue::Options(format)), &stage)?;
        let mut listed = match &infer.files {
            None => select(stages, &stage, &location.path, None)?,
            Some(files) => named_files(stages, &stage, &location.path, files)?,
        };
        if let Some(most) = max_files {
            listed.truncate(usize::try_from(most).unwrap_or(usize::MAX));
        }
        match file_format(&format)? {
            // It doesn't count the records of a Parquet file (recorded).
            FileFormat::Parquet(options) => {
                let files = read_listed(stages, listed)?;
                infer_parquet(infer.ordered, ignore_case, options, &stage, files)
            }
            format => {
                if max_records.is_some() {
                    return Err(SfError::not_supported(
                        "INFER_SCHEMA with MAX_RECORDS_PER_FILE over CSV or JSON files",
                    ));
                }
                let files = read_listed(stages, listed)?;
                let how = infer::How {
                    ordered: infer.ordered,
                    ignore_case,
                    limit: stages.max_decompressed(),
                };
                infer::text_columns(&how, &format, &stage, files)
            }
        }
    }

    /// Looks for the file format that a stage's `FILE_FORMAT` names, and turns
    /// a name without parentheses into `(FORMAT_NAME = '...')`. Snowflake
    /// looks for it before anything else, also in a statement that would write
    /// nothing (recorded).
    pub(crate) fn name_stage_format(
        &self,
        properties: &mut BTreeMap<String, String>,
    ) -> SfResult<()> {
        let Some(text) = properties.get_mut("FILE_FORMAT") else {
            return Ok(());
        };
        let bare = !text.starts_with('(');
        let name = if bare {
            Some(text.clone())
        } else {
            format_options(text)?
                .into_iter()
                .find_map(|option| match option {
                    (key, OptionValue::Word(name) | OptionValue::Text(name))
                        if key == "FORMAT_NAME" =>
                    {
                        Some(name)
                    }
                    _ => None,
                })
        };
        let Some(name) = name else {
            return Ok(());
        };
        let name = object_name(&name)?;
        let ty = Self::object_type(&["FILE", "FORMAT"])?;
        let key = self.object_key(ty, &name, String::new(), "CREATE")?;
        if self.store.object(&key)?.is_none() {
            return Err(not_found("File format", &name.to_string()));
        }
        if bare {
            *text = named_format(text);
        }
        Ok(())
    }

    /// What a statement gives a stage: its location is checked, and a file format
    /// given by name is kept in full.
    pub(crate) fn check_and_name_stage(
        &self,
        key: &ObjectKey,
        properties: &mut BTreeMap<String, String>,
    ) -> SfResult<()> {
        if key.kind != Self::object_type(&["STAGE"])?.storage_name() {
            return Ok(());
        }
        self.check_stage_location(properties)?;
        self.name_stage_format(properties)
    }

    /// The options of the file format a `COPY` reads with: the statement's
    /// `FILE_FORMAT`, or else the stage's, or else none (a CSV with the
    /// defaults). A `FORMAT_NAME` among them stands for that file format's.
    fn format_of(&self, copy: Option<&OptionValue>, stage: &Stage) -> SfResult<Options> {
        let options = match copy {
            Some(OptionValue::Options(options)) => options.clone(),
            // A name alone is that of a file format (recorded).
            Some(OptionValue::Word(name) | OptionValue::Text(name)) => {
                vec![("FORMAT_NAME".to_string(), OptionValue::Text(name.clone()))]
            }
            Some(other) => return Err(invalid("FILE_FORMAT", &format!("{other:?}"))),
            None => match stage
                .object
                .as_ref()
                .and_then(|o| o.properties.get("FILE_FORMAT"))
            {
                Some(text) if text.starts_with('(') => format_options(text)?,
                // A version up to v0.14.13 kept a bare name itself.
                Some(name) => format_options(&named_format(name))?,
                None => Vec::new(),
            },
        };
        let Some((_, name)) = options.iter().find(|(k, _)| k == "FORMAT_NAME") else {
            return Ok(options);
        };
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
        let named = object
            .properties
            .into_iter()
            // `TEMPORARY` and the like are kept as a property of the object.
            .filter(|(k, _)| k != "MODIFIERS")
            .map(|(k, v)| (k, OptionValue::Word(v)))
            .collect();
        format_name::with_written(named, &options)
    }

    /// The files a `COPY` is to load: those its location, `FILES` or `PATTERN`
    /// select, without the ones the table's load history has, unless forced.
    fn copy_files(
        &self,
        copy: &CopyInto,
        options: &CopyOptions<'_>,
        stage: &Stage,
        table: &Table,
        stages: &StageStore,
    ) -> SfResult<Picked> {
        let mut picked = Picked::default();
        let pattern = options.pattern.as_deref();
        let selected = match options.files {
            None => select(stages, stage, &copy.location.path, pattern)?,
            // With FILES, a PATTERN is ignored (recorded).
            Some(names) => {
                let mut found = Vec::new();
                for name in names {
                    if name.is_empty() {
                        return Err(invalid("FILES", "an empty file name"));
                    }
                    // The name is put right behind the location, which gives
                    // no `/` of its own (recorded).
                    let path = format!("{}{name}", copy.location.path);
                    let shown = format!("{}{path}", stage.shown);
                    let file = stages.head(&stage.key(&path)?)?;
                    match file {
                        Some(file) => found.push(Selected { file, shown }),
                        None if options.on_error == OnError::Abort
                            && options.validation.is_none() =>
                        {
                            return Err(remote_file_not_found(&shown));
                        }
                        None => picked.missing.push(shown),
                    }
                }
                found
            }
        };
        // These look at files that were loaded before too (recorded).
        let again = matches!(
            options.validation,
            Some(Validation::Rows(_) | Validation::Errors { all: true })
        );
        if options.force || again {
            picked.candidates = selected.len();
            picked.files = up_to(selected, options.size_limit);
            return Ok(picked);
        }
        // The history of the table that is written, which can have been renamed
        // since an attempt before. A table that is gone has none.
        let loaded = {
            let _writes = Writes::hold()?;
            match self.name_now(table)? {
                Some([d, s, t]) => self.store.loads((&d, &s, &t))?,
                None => Vec::new(),
            }
        };
        for file in selected {
            let (name, version) = stage.loaded_as(&file.file);
            if !loaded.iter().any(|l| l.file == name && l.md5 == version) {
                picked.files.push(file);
            } else if options.files.is_some() {
                picked.loaded.push(file);
            }
        }
        // A file that was loaded before doesn't count.
        picked.candidates = picked.files.len();
        picked.files = up_to(picked.files, options.size_limit);
        Ok(picked)
    }

    /// [`Self::copy`], which takes no numbers of sequences if it fails.
    fn copy_taking_nothing_if_it_fails(
        &mut self,
        copy: &CopyInto,
        user: &str,
        stages: &StageStore,
    ) -> SfResult<Output> {
        let numbers = Numbers::default();
        self.numbers = Some(numbers.clone());
        let copied = self.copy(copy, user, stages, false);
        self.numbers = None;
        if copied.is_err()
            && let Err(error) = self.engine.give_back(&numbers)
        {
            // The COPY's own error is what the client gets.
            tracing::warn!(%error, "sequence values of a failed COPY stay taken");
        }
        copied
    }

    /// `COPY INTO <table>`. `in_formats`: the session's formats are already
    /// those of the file format.
    fn copy(
        &mut self,
        copy: &CopyInto,
        user: &str,
        stages: &StageStore,
        in_formats: bool,
    ) -> SfResult<Output> {
        let (d, s, t) = self.resolve_table(&copy.table, "COPY INTO")?;
        let table = self.store.table(&d, &s, &t)?.ok_or_else(|| {
            SfError::new(
                "001757",
                "42601",
                format!("SQL compilation error:\nTable '{d}.{s}.{t}' does not exist"),
            )
        })?;
        let stage = self.stage(&copy.location, user, "COPY INTO")?;
        let options = CopyOptions::read(&copy.options)?;
        let has_copy_options = |o: &CatalogObject| o.properties.contains_key("COPY_OPTIONS");
        if stage.object.as_ref().is_some_and(has_copy_options) {
            return Err(SfError::not_supported(
                "COPY from a stage that has COPY_OPTIONS",
            ));
        }
        let mut format_options = self.format_of(options.format, &stage)?;
        let date_formats = take_date_formats(&mut format_options);
        if !in_formats && !date_formats.is_empty() {
            // Values are read as in a session that has these formats.
            let mut parameters = self.session_parameters.clone();
            parameters.extend(date_formats);
            let mut exec = self.with_held(self.binds, Vec::new(), self.texts);
            exec.session_parameters = &parameters;
            return exec.copy(copy, user, stages, true);
        }
        let format = file_format(&format_options)?;
        check_match_by(copy, &options, &format)?;
        check_validated_delimiter(&options, &format)?;
        header::check(&format, options.match_by.is_some() && copy.select.is_none())?;
        let columns: Vec<&str> = if copy.columns.is_empty() {
            table.columns.iter().map(|c| c.name.as_str()).collect()
        } else {
            copy.columns.iter().map(String::as_str).collect()
        };
        let typed = typed_columns(&table, &columns)?;
        if in_formats {
            check_defaults(&table, &columns)?;
        }
        let formats = crate::formats(self.session_parameters);
        let plan = plan(copy, &options, &format, (&typed, &formats))?;
        // Snowflake reads what a transformation casts by the session's formats,
        // not the file format's, which one statement can't do here.
        if in_formats && computes(&plan) {
            return Err(SfError::not_supported(
                "a transformation with expressions or casts beside a DATE_FORMAT, TIME_FORMAT or \
                 TIMESTAMP_FORMAT of the file format",
            ));
        }
        if options.truncate && (!matches!(format, FileFormat::Csv(_)) || computes(&plan)) {
            return Err(SfError::not_supported(
                "TRUNCATECOLUMNS for files other than CSV, or with expressions in the \
                 transformation",
            ));
        }
        let job = Job {
            copy,
            format: &format,
            plan: &plan,
            stage: &stage,
            typed: &typed,
            formats,
            purge: options.purge,
        };
        let tolerant = options.on_error != OnError::Abort || options.validation.is_some();
        if tolerant {
            Self::check_tolerant(&job, options.validation)?;
        }
        // Each attempt leaves out what the one before found loaded, so there are
        // no more of them than files, unless the history is emptied meanwhile.
        let mut attempts = None;
        let mut made = 0;
        while attempts.is_none_or(|most| made < most) {
            made += 1;
            let picked = self.copy_files(copy, &options, &stage, &table, stages)?;
            attempts.get_or_insert(picked.candidates + CHANGE_ATTEMPTS);
            // `FORCE` loads a file whatever the history has, and a
            // validation writes nothing.
            let writes = !options.force && options.validation.is_none();
            let new = picked.files.iter().filter(|_| writes);
            let unseen = Unseen {
                files: new.map(|f| stage.loaded_as(&f.file)).collect(),
                found: Cell::new(false),
            };
            let keys: Vec<String> = picked.files.iter().map(|f| f.file.key.clone()).collect();
            match self.copy_picked(&job, &options, (&table, &columns), picked, &unseen, stages) {
                Ok(Some((output, purge))) => {
                    for key in purge {
                        stages.remove(&key)?;
                    }
                    return Ok(output);
                }
                Ok(None) => {}
                // The other statement can have purged a file before this one
                // read it.
                // `FORCE` looks at no history: there the file itself says it.
                Err(e) => {
                    let look = |name: (&str, &str, &str)| unseen.look(self.store, name);
                    if self.if_still_there(&table, look)? != Some(true) && !any_gone(stages, &keys)?
                    {
                        return Err(e);
                    }
                }
            }
        }
        Err(SfError::internal(format!(
            "COPY: the load history of table '{d}.{s}.{t}' kept changing"
        )))
    }

    /// One attempt of [`Self::copy`] to load the files in `picked`. Gives the
    /// result and the keys of the files to purge; `None`, with nothing
    /// written, when another statement loaded one of `unseen` meanwhile.
    fn copy_picked(
        &mut self,
        job: &Job<'_>,
        options: &CopyOptions<'_>,
        (table, columns): (&Table, &[&str]),
        picked: Picked,
        unseen: &Unseen,
        stages: &StageStore,
    ) -> SfResult<Option<(Output, Vec<String>)>> {
        let (copy, format, plan, typed) = (job.copy, job.format, job.plan, job.typed);
        let stage = job.stage;
        let tolerant = options.on_error != OnError::Abort || options.validation.is_some();
        let found = picked.files.len() + picked.loaded.len() + picked.missing.len();
        if found == 0 && options.validation.is_none() {
            let done = Output::status("Copy executed with 0 files processed.");
            return Ok(Some((done, Vec::new())));
        }

        #[cfg(test)]
        crate::data_exec::replaced_tests::meanwhile(&format!("{}:picked", table.name));

        // Every file is read before anything is written: with ON_ERROR =
        // ABORT_STATEMENT one bad record means that nothing is loaded.
        let zone = crate::time_zone(self.session_parameters);
        let mut into = Loading {
            table,
            columns,
            listed: !copy.columns.is_empty(),
            cells: vec![Vec::new(); columns.len()],
            fields: expression_fields(plan, format)
                .into_iter()
                .map(|n| (n, Vec::new()))
                .collect(),
            origins: Vec::new(),
            parquet: matches!(format, FileFormat::Parquet(_)),
            loads: Vec::new(),
            unseen: Some(unseen),
            zone: &zone,
            truncate: options.truncate,
            limit: stages.max_decompressed(),
        };
        if let Some(validation) = options.validation {
            let rows = self.validate(job, validation, &picked, stages, into)?;
            return Ok(Some((rows, Vec::new())));
        }
        if tolerant {
            return self.copy_tolerant(job, options, picked, stages, into);
        }
        let done = read_files(job, picked.files, stages, &mut into)?;

        let loaded = done.iter().filter_map(|(file, load)| match load {
            FileLoad::Loaded { loaded, .. } => {
                let (name, version) = stage.loaded_as(&file.file);
                Some(LoadedFile {
                    file: name,
                    md5: version,
                    rows: *loaded,
                    loaded_on: self.now,
                })
            }
            FileLoad::Checked(_) | FileLoad::Repeated => None,
        });
        into.loads = loaded.collect();
        let rows = into.loads.iter().any(|file| file.rows > 0);
        if !self.insert_loaded(rows, copy, (plan, format, typed), into)? {
            return Ok(None);
        }
        let purge = done.iter().filter(|_| options.purge);
        let purge = purge.map(|(file, _)| file.file.key.clone()).collect();
        let mut rows: Vec<_> = done.into_iter().map(|(f, load)| (f.shown, load)).collect();
        let loaded = picked.loaded.into_iter();
        rows.extend(loaded.map(|file| (file.shown, FileLoad::Repeated)));
        Ok(Some((copy_output(rows, options.failed_only), purge)))
    }

    /// Inserts what a `COPY` has read into its table, if it has `rows`, and has
    /// the table remember the files. False, and nothing is written, when
    /// another statement loaded one of them meanwhile.
    fn insert_loaded(
        &mut self,
        rows: bool,
        copy: &CopyInto,
        (plan, format, typed): (&Plan, &FileFormat, &[(&str, SfType)]),
        mut into: Loading<'_>,
    ) -> SfResult<bool> {
        let table = into.table;
        let unseen = into.unseen;
        let new = || !unseen.is_some_and(|u| u.found.get());
        if !rows {
            self.if_still_there(table, |name| {
                if let Some(unseen) = unseen
                    && unseen.look(self.store, name)?
                {
                    return Ok(());
                }
                self.store.record_loads(name, into.loads)
            })?;
            return Ok(new());
        }
        let cells = std::mem::take(&mut into.cells);
        // An error in the value of a record that is an object has no place
        // (recorded), unless its columns are loaded as text.
        let placed = as_text(plan, format, typed) || matches!(format, FileFormat::Csv(_));
        self.insert_records(table, copy.alias.as_deref(), plan, typed, &cells, &into)
            .map_err(|e| {
                if !placed {
                    return load::refused_cell(too_long(typed, e));
                }
                let cells: Vec<_> = cells.iter().map(Vec::as_slice).collect();
                let e = too_long(typed, into.located(&cells, e));
                if as_text(plan, format, typed) {
                    load::refused_cell(e)
                } else {
                    e
                }
            })?;
        Ok(new())
    }

    /// Inserts the records that a `COPY` has read by a query over them, as an
    /// `INSERT … SELECT` does it: the engine computes the expressions of a
    /// transformation and converts semi-structured values. For the query the
    /// records are a table that lives as long as the statement. It has a
    /// column `$<n>` for each field that an expression reads and `$c<i>` for
    /// the value of target column `i`, where that is known already.
    fn insert_records(
        &mut self,
        table: &Table,
        alias: Option<&str>,
        plan: &Plan,
        columns: &[(&str, SfType)],
        cells: &[Vec<Option<String>>],
        read: &Loading<'_>,
    ) -> SfResult<()> {
        let held = self.held_records((plan, columns), cells, read, false)?;
        let from = records_from(alias);
        let binds = self.binds;
        let insert = self.with_held(binds, vec![held], read.texts());
        let texts = insert.text_items(plan, columns, &from)?;
        let items = inserted_items(plan, columns, (read.objects(), read.parquet), &texts);
        let sql = format!(
            "INSERT INTO {} ({}) SELECT {} FROM {}",
            full_name(table),
            columns
                .iter()
                .map(|(c, _)| quoted(c))
                .collect::<Vec<_>>()
                .join(", "),
            items.join(", "),
            from
        );
        insert.run_insert_text(table, &sql, (read.loads.clone(), read.unseen))
    }

    /// The records that were read as a table for the engine. `numbered`: with
    /// a column [`ROW`] that counts them from 0.
    fn held_records(
        &self,
        (plan, columns): (&Plan, &[(&str, SfType)]),
        cells: &[Vec<Option<String>>],
        read: &Loading<'_>,
        numbered: bool,
    ) -> SfResult<HeldTable> {
        let spec = |name: String, ty: SfType| ColumnSpec {
            id: 0,
            name,
            ty,
            nullable: true,
            fill: None,
        };
        // JSON gives values that are semi-structured, CSV gives text.
        let given = if read.objects() {
            SfType::Variant
        } else {
            SfType::TEXT
        };
        // A Parquet file's column is text for a column that isn't semi-structured.
        let into_texts = read.parquet;
        let mut held: Vec<(ColumnSpec, HeldColumn<'_>)> = Vec::new();
        for (i, values) in cells.iter().enumerate().filter(|(_, v)| !v.is_empty()) {
            let ty = if into_texts && !semi_structured(columns[i].1) {
                SfType::TEXT
            } else {
                given
            };
            held.push((spec(format!("$c{i}"), ty), HeldColumn::Texts(values)));
        }
        for (i, values) in &read.fields {
            held.push((spec(format!("${i}"), given), HeldColumn::Texts(values)));
        }
        let origins = &read.origins;
        let nanos = |at: Timestamp| i128::from(at.as_micros()) * 1000;
        let metadata = |s: &Source| match s {
            Source::Expr(expr, _) => expr.to_ascii_uppercase().contains("METADATA$"),
            _ => false,
        };
        if matches!(plan, Plan::Items(sources) if sources.iter().any(metadata)) {
            let each = |value: &dyn Fn(&Origin) -> Value| {
                HeldColumn::Values(origins.iter().map(value).collect())
            };
            let numbers = SfType::Number {
                precision: 18,
                scale: 0,
            };
            held.extend([
                (
                    spec("METADATA$FILENAME".into(), SfType::TEXT),
                    each(&|o| text(&*o.file)),
                ),
                (
                    spec("METADATA$FILE_ROW_NUMBER".into(), numbers),
                    each(&|o| number(o.row)),
                ),
                (
                    spec(
                        "METADATA$FILE_LAST_MODIFIED".into(),
                        SfType::TimestampNtz { scale: 3 },
                    ),
                    each(&|o| Value::TimestampNtz(nanos(o.modified))),
                ),
                (
                    spec(
                        "METADATA$START_SCAN_TIME".into(),
                        SfType::TimestampLtz { scale: 9 },
                    ),
                    each(&|_| Value::TimestampLtz(nanos(self.now))),
                ),
            ]);
        }
        // Columns of a Parquet file that are read as text have no origins.
        let rows = cells
            .iter()
            .chain(read.fields.iter().map(|(_, values)| values))
            .map(Vec::len)
            .fold(origins.len(), usize::max);
        let nothing = vec![None; rows];
        if held.is_empty() {
            // Only constants: the rows still count.
            held.push((spec("$".into(), SfType::TEXT), HeldColumn::Texts(&nothing)));
        }
        if numbered {
            let numbers = SfType::Number {
                precision: 18,
                scale: 0,
            };
            let numbered = (0..rows).map(|at| number(u64::try_from(at).unwrap_or(0)));
            held.push((
                spec(ROW.into(), numbers),
                HeldColumn::Values(numbered.collect()),
            ));
        }
        let name = RECORDS.map(str::to_string);
        self.engine.hold_columns(name, held, rows, self.now)
    }

    /// Which items of a transformation are text for a semi-structured column.
    fn text_items(
        &self,
        plan: &Plan,
        columns: &[(&str, SfType)],
        from: &str,
    ) -> SfResult<Vec<usize>> {
        let Plan::Items(sources) = plan else {
            return Ok(Vec::new());
        };
        // All of them, so that each `?` keeps its number.
        let asked: Vec<(usize, &str, bool)> = sources
            .iter()
            .zip(columns)
            .enumerate()
            .filter_map(|(i, (source, (_, ty)))| match source {
                Source::Expr(expr, _) => Some((i, expr.as_str(), semi_structured(*ty))),
                _ => None,
            })
            .collect();
        if !asked.iter().any(|(_, _, semi)| *semi) {
            return Ok(Vec::new());
        }
        let list: Vec<&str> = asked.iter().map(|(_, expr, _)| *expr).collect();
        let sql = format!("SELECT {} FROM {from}", list.join(", "));
        let Compiled::Query(query) = snowmock_sql::compile(&sql)? else {
            return Err(SfError::internal("the items of a COPY are no query"));
        };
        let types = self.describe_query(&query)?.columns;
        Ok(asked
            .iter()
            .zip(types)
            .filter(|((_, _, semi), column)| *semi && matches!(column.ty, SfType::Varchar { .. }))
            .map(|((i, _, _), _)| *i)
            .collect())
    }

    /// This statement's context with other binds and the tables `held`.
    /// `texts`: what it stores.
    fn with_held<'b>(
        &'b mut self,
        binds: &'b BTreeMap<usize, Bind>,
        held: Vec<HeldTable>,
        texts: Texts,
    ) -> CatalogExec<'b> {
        CatalogExec {
            store: self.store,
            temporary: self.temporary,
            engine: self.engine,
            numbers: self.numbers.clone(),
            binds,
            context: &mut *self.context,
            facts: self.facts,
            session_parameters: self.session_parameters,
            texts,
            variables: self.variables,
            history: self.history,
            now: self.now,
            large: self.large,
            // The INSERT takes a turn of its own if it is large, so this
            // statement must not keep one meanwhile.
            turn: {
                drop(self.turn.take());
                std::cell::Cell::new(None)
            },
            held: std::cell::RefCell::new(held),
            versions: std::cell::RefCell::default(),
            staging: self.staging,
            copy_grants: self.copy_grants,
            table_options: self.table_options.clone(),
            streams: crate::streams::Reads::No.into(),
        }
    }

    /// Runs the `INSERT` into `table` that a `COPY` consists of.
    fn run_insert_text(
        self,
        table: &Table,
        sql: &str,
        loads: (Vec<LoadedFile>, Option<&Unseen>),
    ) -> SfResult<()> {
        let Compiled::Insert {
            columns, source, ..
        } = snowmock_sql::compile(sql)?
        else {
            return Err(SfError::internal("COPY did not compile to an INSERT"));
        };
        self.insert_copied(table, &columns, source, loads)
            .map_err(|mut e| {
                // A COPY names the file and the column at the end instead (recorded).
                if e.message.starts_with("DML operation to table ")
                    && let Some((_, reason)) = e.message.split_once(" with error: ")
                {
                    e.message = reason.to_string();
                }
                e
            })
    }
}

/// The full name of `table`, as a statement writes it.
fn full_name(table: &Table) -> String {
    [&table.database, &table.schema, &table.name]
        .map(|n| quoted(n))
        .join(".")
}

/// The statement with its `IDENTIFIER(...)` calls replaced by the names, and
/// the binds and session variables in the arguments of staged locations by
/// their values, and the binds that are left, numbered anew; `None` when it has
/// neither.
pub(crate) fn named(
    sql: &str,
    binds: &BTreeMap<usize, Bind>,
    variables: &Variables,
) -> SfResult<Option<(String, BTreeMap<usize, Bind>)>> {
    // Cheap for the statements that have none, which are nearly all.
    let has = |word: &[u8]| {
        let mut windows = sql.as_bytes().windows(word.len());
        windows.any(|w| w.eq_ignore_ascii_case(word))
    };
    let mut named = None;
    if has(b"IDENTIFIER") || has(b"TABLE") {
        named = replaced(sql, binds, variables, &resolve_identifiers)?;
    }
    if has(b"@") && has(b"=>") {
        let (sql, binds) = match &named {
            Some((sql, binds)) => (sql.as_str(), binds),
            None => (sql, binds),
        };
        let next = replaced(sql, binds, variables, &resolve_staged_arguments)?;
        named = next.or(named);
    }
    Ok(named)
}

/// What `resolve` makes of the statement, and the binds that it leaves.
fn replaced(
    sql: &str,
    binds: &BTreeMap<usize, Bind>,
    variables: &Variables,
    resolve: &dyn Fn(&str, Given<'_>) -> SfResult<Option<Named>>,
) -> SfResult<Option<(String, BTreeMap<usize, Bind>)>> {
    let bind = |position: usize| match binds.get(&position) {
        Some(Bind {
            value: Some(text),
            array: None,
            bind_type,
            ..
        }) if bind_type == "TEXT" => Ok(Some(text.clone())),
        Some(_) => Err(SfError::not_supported(
            "IDENTIFIER(?) or TABLE(?) with a bind that is not one string",
        )),
        None => Ok(None),
    };
    let variable = |name: &str| {
        variables.get(name).map(|v| match &v.value {
            Value::Text(text) => Some(text.clone()),
            _ => None,
        })
    };
    let given = Given {
        bind: &bind,
        variable: &variable,
    };
    let Some(named) = resolve(sql, given)? else {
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

/// A `?` as the whole `FILE_FORMAT` of a `COPY` is not bound: it is taken for
/// the name of a file format (recorded with `EXECUTE IMMEDIATE … USING`).
fn refuse_bound_format(options: &Options) -> SfResult<()> {
    let bound = options.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("FILE_FORMAT") && matches!(value, OptionValue::Bind(_))
    });
    if bound {
        return Err(not_found("File format", "\"?\""));
    }
    Ok(())
}

/// What a statement means for the session's transaction, before it runs:
/// `BEGIN`, `COMMIT` and `ROLLBACK` are done here, and their result returned.
/// A statement that changes the catalog first commits an open transaction,
/// as on Snowflake; one that is sure to change nothing may not (`unchanged.rs`). With `AUTOCOMMIT` off, any other statement opens one.
pub(crate) fn transaction(
    exec: &CatalogExec<'_>,
    compiled: &Compiled,
    (txn, clock): Transacting<'_>,
) -> SfResult<Option<Output>> {
    let done = || Ok(Some(Output::status("Statement executed successfully.")));
    match compiled {
        Compiled::Begin => {
            txn.begin(exec.now, exec.store)?;
            done()
        }
        Compiled::EndTransaction { commit: true } => {
            txn.commit(exec.store, clock.as_ref())?;
            done()
        }
        Compiled::EndTransaction { commit: false } => {
            txn.rollback(exec.store, clock)?;
            done()
        }
        // Unlike other DDL these don't end a transaction (recorded
        // 2026-12-26). Drivers create a stage for large array binds, which may
        // be in the middle of one.
        Compiled::CreateObject { ty, .. } if matches!(ty.name, "STAGE" | "FILE FORMAT") => Ok(None),
        Compiled::CloneObject(clone) if matches!(clone.ty.name, "STAGE" | "FILE FORMAT") => {
            Ok(None)
        }
        // Nor does a column's new name, also when the statement fails.
        Compiled::AlterTable { changes, .. }
            if matches!(changes.as_slice(), [TableChange::RenameColumn { .. }]) =>
        {
            Ok(None)
        }
        // Nor does a new name of an object in a schema, a table or a view included
        // (recorded 2027-01-01, #1635). With `AUTOCOMMIT` off it isn't recorded.
        Compiled::AlterTable { changes, .. }
            if matches!(changes.as_slice(), [TableChange::RenameTo(_)])
                && crate::autocommit(exec.session_parameters) =>
        {
            Ok(None)
        }
        Compiled::AlterObject {
            ty,
            action: ObjectAlter::RenameTo(_),
            ..
        } if ty.scope == Scope::Schema && crate::autocommit(exec.session_parameters) => Ok(None),
        Compiled::CreateDatabase { .. }
        | Compiled::CreateSchema { .. }
        | Compiled::CreateTable { .. }
        | Compiled::CreateTableAs { .. }
        | Compiled::CreateTableLike { .. }
        | Compiled::CreateTableClone { .. }
        | Compiled::CloneSchema(_)
        | Compiled::CloneDatabase(_)
        | Compiled::CloneObject(_)
        | Compiled::CreateObject { .. }
        | Compiled::AlterTable { .. }
        | Compiled::AlterObject { .. }
        | Compiled::Drop { .. }
        | Compiled::DropObject { .. }
        | Compiled::UndropObject { .. }
        | Compiled::UndropTable(_)
        | Compiled::UndropSchema(_)
        | Compiled::UndropDatabase(_)
        | Compiled::Truncate { .. }
        | Compiled::CommentContainer { .. }
        | Compiled::SetRetention { .. } => {
            // With `AUTOCOMMIT` off it isn't recorded, so there it commits.
            let kept = txn.is_open()
                && crate::autocommit(exec.session_parameters)
                && exec.changes_nothing(compiled);
            if !kept {
                // What the open transaction changed can't be undone once it is committed,
                // so from here on the statement can't be cancelled.
                if txn.is_open() {
                    snowmock_core::cancel::commit()?;
                }
                let (end, consumed) = (txn.log_end()?, txn.streams(exec.store)?);
                txn.commit(exec.store, clock.as_ref())?;
                // The statement itself can ask for what it has just committed.
                if let Some((mark, versions)) = txn.take_committed() {
                    exec.history.results.statements.ended(mark, versions);
                    exec.streams.transaction.set(Some(mark));
                }
                exec.streams.after_commit_of(end, consumed);
            }
            Ok(None)
        }
        // The session's own state.
        Compiled::Use(_) | Compiled::ShowParameters { .. } => Ok(None),
        _ => {
            if !crate::autocommit(exec.session_parameters) {
                txn.begin(exec.now, exec.store)?;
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

/// Runs an `INFER_SCHEMA` with its binds filled in.
fn infer_statement(
    exec: &mut CatalogExec<'_>,
    mut infer: InferSchema,
    user: &str,
    stages: &StageStore,
    mode: Mode,
) -> SfResult<Output> {
    let names_and_types = infer.names_and_types;
    for (name, value) in [
        ("LOCATION", &mut infer.location),
        ("FILE_FORMAT", &mut infer.format),
    ] {
        let one = vec![(name.to_string(), value.clone())];
        if let Some((_, filled)) = bound(one, exec.binds)?.pop() {
            *value = filled;
        }
    }
    // A bind would be read as a string, whatever its type is.
    let others = [
        &infer.files,
        &infer.ignore_case,
        &infer.max_file_count,
        &infer.max_records_per_file,
    ];
    if others
        .into_iter()
        .any(|v| matches!(v, Some(OptionValue::Bind(_))))
    {
        return Err(SfError::not_supported(
            "a bind for an INFER_SCHEMA argument other than LOCATION and FILE_FORMAT",
        ));
    }
    let mut out = exec.infer_schema(&infer, user, stages)?;
    if names_and_types {
        out.columns.truncate(2);
        out.rows.iter_mut().for_each(|row| row.truncate(2));
    }
    Ok(match mode {
        Mode::Execute => out,
        Mode::Describe => Output {
            rows: Vec::new(),
            ..out
        },
    })
}

/// Runs or describes a statement for the catalog executor: a statement about
/// staged files here, any other by `exec` itself. A `PUT` and a `GET`
/// give the transfer they ask the driver for, and no rows.
pub(crate) fn run(
    exec: &mut CatalogExec<'_>,
    compiled: Compiled,
    (user, stages, txn): (&str, &StageStore, Transacting<'_>),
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
        (Compiled::InferSchema(infer), mode) => infer_statement(exec, infer, user, stages, mode)?,
        (Compiled::CopyInto(mut copy), Mode::Execute) => {
            refuse_bound_format(&copy.options)?;
            copy.options = bound(std::mem::take(&mut copy.options), exec.binds)?;
            exec.copy_taking_nothing_if_it_fails(&copy, user, stages)?
        }
        // Describing a COPY must not load anything, and its columns depend
        // on whether it finds files.
        (Compiled::CopyInto(_), Mode::Describe) => Output {
            rows: Vec::new(),
            ..Output::status(String::new())
        },
        (other, Mode::Execute) => {
            // A stage's files are moved and deleted after the statement has
            // changed the catalog. No other such statement comes between.
            let _files = moves_stage_files(&other)
                .then(|| STAGE_FILES.lock().unwrap_or_else(PoisonError::into_inner));
            match exec.renamed_stage(&other, user) {
                None => {
                    let lost = exec.lost_stage(&other, user);
                    let out = exec.run(other)?;
                    if let Some(stage) = lost {
                        for file in stages.list(&stage.root)? {
                            stages.remove(&file.key)?;
                        }
                    }
                    out
                }
                // The files go with the stage, or with the table whose stage it is.
                Some((before, new)) => {
                    let out = exec.run(other)?;
                    // Not found by its name, which a temporary one can hide.
                    let id = before.id().parse().unwrap_or_default();
                    let created_on = Timestamp::from_micros(id);
                    let after = match &new.stage {
                        StageRef::Named(name) => {
                            let ty = CatalogExec::object_type(&["STAGE"])?;
                            let key = exec.object_key(ty, name, String::new(), "ALTER")?;
                            named_root(&key, created_on)
                        }
                        StageRef::Table(name) => {
                            let (d, s, t) = exec.resolve_table(name, "ALTER")?;
                            table_root((&d, &s, &t), created_on)
                        }
                        StageRef::User => return Err(SfError::internal("a renamed user stage")),
                    };
                    stages.rename(&before.root, &after)?;
                    out
                }
            }
        }
        (other, Mode::Describe) => exec.describe(other)?,
    };
    Ok((output, None))
}

/// Held while a statement changes which files a stage has.
static STAGE_FILES: Mutex<()> = Mutex::new(());

/// Whether a statement can rename, drop or replace a stage, or the table
/// that has one.
fn moves_stage_files(compiled: &Compiled) -> bool {
    match compiled {
        Compiled::DropObject { ty, .. }
        | Compiled::CreateObject { ty, .. }
        | Compiled::AlterObject { ty, .. } => ty.name == "STAGE",
        Compiled::AlterTable { .. } => true,
        _ => false,
    }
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
        // No `PUT` asks for such a key, whoever sends it.
        if key
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
        {
            return Err(SfError::not_supported(format!(
                "an upload to an invalid file key, with an empty, '.' or '..' part ('{key}')"
            )));
        }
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
        let Some(file) = self.stages.head(key)? else {
            return Ok(None);
        };
        match self.stages.read_if_there(key)? {
            Some(bytes) => Ok(Some((file, bytes))),
            // Removed just now, or listed without its bytes.
            None if self.stages.head(key)?.is_none() => Ok(None),
            None => Err(remote_file_not_found(key)),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    mod binds;
    mod bound_arrays;
    mod copy_options;
    mod external;
    mod format_by_name;
    mod hard_stop;
    mod parquet;
    mod query;
    mod size_limit;
    mod timestamp_tz;
    mod typed_load;

    use std::sync::Arc;

    use snowmock_core::VirtualClock;

    use super::*;
    use crate::{Credentials, QueryOutcome, RequestedContext};

    /// 2026-12-25 06:00:00 UTC, a Friday.
    const START: i64 = 1_798_178_400_000_000;

    pub(crate) struct Fixture {
        svc: Arc<Service>,
        clock: Arc<VirtualClock>,
        token: String,
    }

    impl Fixture {
        /// A session in `DB.PUBLIC` with the table `T (ID NUMBER, NAME VARCHAR)`
        /// and the stage `S`.
        pub(crate) fn new() -> Self {
            Self::over(Arc::new(snowmock_catalog::MemoryStore::new()))
        }

        /// As [`Self::new`], where a compressed file may give `bytes`.
        pub(crate) fn limited(bytes: u64) -> Self {
            let mut f = Self::new();
            let svc = Arc::get_mut(&mut f.svc).unwrap();
            svc.stages = svc.stages.clone().with_max_decompressed(bytes);
            f
        }

        /// As [`Self::new`], with the metadata in `catalog`.
        pub(crate) fn over(catalog: Arc<dyn snowmock_catalog::MetadataStore>) -> Self {
            let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(START)));
            let svc = Arc::new(Service::with_catalog(clock.clone(), catalog));
            let token = Self::login(&svc);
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

        fn login(svc: &Service) -> String {
            let user = Credentials {
                account: None,
                user: Some("tester".into()),
            };
            let login = svc.login(&user, &RequestedContext::default());
            login.unwrap().session_token
        }

        /// Keeps the table `DB.PUBLIC.<name>` busy, as a statement that
        /// changes it does.
        pub(crate) fn busy(&self, name: &str) -> crate::table_writes::TableWrites {
            let table = self.svc.catalog.table("DB", "PUBLIC", name);
            let created_on = table.unwrap().unwrap().created_on;
            crate::table_writes::TableWrites::hold(&self.svc.large, created_on)
                .unwrap()
                .0
        }

        /// Keeps the stream `DB.PUBLIC.<name>` busy, as a statement that
        /// consumes it does.
        pub(crate) fn busy_stream(&self, name: &str) -> crate::stream_turns::StreamTurn {
            let stream = self.stream(name);
            let key = crate::stream_turns::Key::new(&self.svc.large, &stream);
            crate::stream_turns::StreamTurn::try_take(&key).unwrap()
        }

        /// The stream `DB.PUBLIC.<name>`.
        pub(crate) fn stream(&self, name: &str) -> snowmock_catalog::StreamId {
            let key = snowmock_catalog::ObjectKey {
                kind: "STREAM".into(),
                database: Some("DB".into()),
                schema: Some("PUBLIC".into()),
                name: name.into(),
                signature: String::new(),
            };
            let made = self.svc.catalog.object(&key).unwrap().unwrap().created_on;
            snowmock_catalog::StreamId { key, made }
        }

        /// Gives the stream `DB.PUBLIC.<name>` the name `to`, in the store: no
        /// statement renames one (#1654).
        pub(crate) fn rename_stream(&self, name: &str, to: &str) {
            let key = self.stream(name).key;
            let mut object = self.svc.catalog.object(&key).unwrap().unwrap();
            object.key.name = to.into();
            self.svc.catalog.update_object(&key, object).unwrap();
        }

        /// Another session, in `DB.PUBLIC`.
        pub(crate) fn other_session(&self) -> Self {
            let other = Self {
                svc: Arc::clone(&self.svc),
                clock: Arc::clone(&self.clock),
                token: Self::login(&self.svc),
            };
            other.run("use schema db.public");
            other
        }

        pub(crate) fn close(&self) {
            self.svc.close(&self.token).unwrap();
        }

        /// [`Self::run`] a microsecond later than what ran before.
        pub(crate) fn then(&self, sql: &str) -> QueryOutcome {
            self.clock.advance_micros(1);
            self.run(sql)
        }

        /// How many files are staged in named stages (`named`) or those of
        /// tables (`table`).
        pub(crate) fn stage_files(&self, kind: &str) -> usize {
            self.svc.stages.list(kind).unwrap().len()
        }

        pub(crate) fn run(&self, sql: &str) -> QueryOutcome {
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

        pub(crate) fn error(&self, sql: &str) -> SfError {
            self.svc.execute(&self.token, sql).unwrap_err().error
        }

        pub(crate) fn try_run(&self, sql: &str) -> Result<QueryOutcome, SfError> {
            self.svc.execute(&self.token, sql).map_err(|e| e.error)
        }

        /// What a driver does with a `PUT`: asks where to upload, then uploads.
        pub(crate) fn put(&self, sql: &str, name: &str, content: &str) -> Stored {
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

        pub(crate) fn texts(&self, sql: &str) -> Vec<Vec<String>> {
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
    fn put_takes_its_location_from_a_bind() {
        // What the Python connector 4.x sends for `write_pandas`.
        let f = Fixture::new();
        let sql = "PUT 'file:///tmp/file0.txt' ? parallel=4";
        let out = f.run_bound(sql, &["@\"S\"/in"]).unwrap();
        let written = f.upload("PUT 'file:///tmp/file0.txt' @s/in parallel=4");
        assert_eq!(out.transfer, Some(Transfer::Upload(written)));
        // Without the `@` it is read as the URL of an external location, as
        // a string in the statement is.
        let no_stage = f.run_bound(sql, &["s"]).unwrap_err();
        assert_eq!(no_stage, f.error("PUT 'file:///tmp/file0.txt' 's'"));
        assert_eq!(no_stage.code, "SNOWMOCK-0001");
        assert_eq!(f.run_bound(sql, &["@nope"]).unwrap_err().code, "002003");
        assert_eq!(f.run_bound(sql, &[]).unwrap_err().code, "002049");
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
            f.error("PUT file:///a.csv @s color = red").message,
            "SQL compilation error:\ninvalid parameter 'COLOR'"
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

        // Without files: a transfer of none, as with files.
        let none = f.run("GET @s/nope file:///tmp/out");
        assert!(none.columns.is_empty() && none.rows.is_empty());
        let nothing = download("GET @s/nope file:///tmp/out");
        assert_eq!(nothing.files, Vec::<String>::new());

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

        // A removed file that is staged again is a new file, whatever is in it.
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        f.run("COPY INTO t FROM @s");
        f.run("REMOVE @s");
        f.clock.advance_micros(1);
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        assert_eq!(f.texts("COPY INTO t FROM @s")[0][1], "LOADED");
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
        // Recorded on Snowflake: a pattern has to match the whole path of the
        // file, which for a named stage begins with `stages/<id>/`.
        let none = Vec::<String>::new();
        assert_eq!(names("LIST @s/dir/ PATTERN = 'b[.]csv'"), none);
        assert_eq!(names("LIST @s PATTERN = 'dir/b[.]csv'"), none);
        assert_eq!(names("LIST @s PATTERN = 's/dir/b[.]csv'"), none);
        let whole = "LIST @s PATTERN = '[^/]*/[^/]*/dir/b[.]csv'";
        assert_eq!(names(whole), ["s/dir/b.csv"]);
        assert_eq!(names("LIST @s PATTERN = 'stages/.*'").len(), 3);
        let bad = f.error("LIST @s PATTERN = '('");
        assert_eq!(
            (
                bad.code.as_str(),
                bad.sqlstate.as_str(),
                bad.message.as_str()
            ),
            ("002042", "42601", "Invalid regular expression pattern '('.")
        );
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

    /// Recorded on Snowflake 10.44 on 2026-12-25.
    #[test]
    fn files_go_with_a_renamed_stage_or_table() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s/in", "a.csv", "1,a\n");
        f.run("COPY INTO t FROM @s");
        f.run("ALTER STAGE s RENAME TO s2");
        assert_eq!(f.texts("LIST @s2")[0][0], "s2/in/a.csv");
        assert_eq!(f.error("LIST @s").code, "002003");
        // The table still knows the file.
        let nothing = [["Copy executed with 0 files processed."]];
        assert_eq!(f.texts("COPY INTO t FROM @s2"), nothing);

        f.put("PUT file:///x.csv @%t", "x.csv", "2,x\n");
        f.run("ALTER TABLE t RENAME TO t9");
        assert_eq!(f.texts("LIST @%t9")[0][0], "x.csv");
        // So does the renamed table.
        assert_eq!(f.texts("COPY INTO t9 FROM @s2"), nothing);
        assert_eq!(f.texts("COPY INTO t9 FROM @%t9")[0][1], "LOADED");
    }

    #[test]
    fn renames_across_schemas_and_to_the_same_name() {
        let f = Fixture::new();
        f.run("create schema other");
        f.run("create stage db.other.s");
        f.run("use schema db.public");
        f.put("PUT file:///a.csv @db.other.s", "a.csv", "1,a\n");
        f.put("PUT file:///keep.csv @s", "keep.csv", "9,k\n");
        // An unqualified new name stays in the stage's own schema.
        f.run("ALTER STAGE db.other.s RENAME TO s2");
        assert_eq!(f.texts("LIST @db.other.s2")[0][0], "s2/a.csv");
        // Its own name is taken (recorded), and nothing is lost.
        for sql in [
            "ALTER STAGE s RENAME TO s",
            "ALTER TABLE t RENAME TO db.public.t",
        ] {
            let e = f.error(sql);
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                ("002002", "42710"),
                "{sql}"
            );
        }
        assert_eq!(f.texts("LIST @s")[0][0], "s/keep.csv");
        // One statement renames once and does nothing else (recorded).
        for sql in [
            "ALTER TABLE t RENAME TO x, RENAME TO t",
            "ALTER TABLE t RENAME TO x, ADD COLUMN z number",
        ] {
            let e = f.error(sql);
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                ("001003", "42000"),
                "{sql}"
            );
        }
    }

    #[test]
    fn errors_after_a_field_of_several_lines_name_its_own_line() {
        let f = Fixture::new();
        f.run("create table w (a number, b varchar, c number, ok boolean)");
        let quoted = "FILE_FORMAT = (FIELD_OPTIONALLY_ENCLOSED_BY = '\"')";
        f.put("PUT file:///f.csv @s", "f.csv", "2,\"a\nb\",x,true\n");
        let e = f.error(&format!("COPY INTO w FROM @s {quoted}"));
        assert!(
            e.message
                .contains("line 2, character 4\n  Row 1 starts at line 1, column \"W\"[\"C\":3]"),
            "{}",
            e.message
        );
        // The value `2` is a fine number and no boolean.
        f.put(
            "PUT file:///f.csv @s OVERWRITE = TRUE",
            "f.csv",
            "2,a,3,2\n",
        );
        let e = f.error("COPY INTO w FROM @s");
        assert!(
            e.message.contains("column \"W\"[\"OK\":4]"),
            "{}",
            e.message
        );
        // The TIME fails, not the DATE with the same text.
        f.run("create table dt (d date, t time)");
        let content = "2026-12-25,2026-12-25\n";
        f.put("PUT file:///f.csv @s OVERWRITE = TRUE", "f.csv", content);
        let e = f.error("COPY INTO dt FROM @s");
        assert!(
            e.message.contains("column \"DT\"[\"T\":2]"),
            "{}",
            e.message
        );
    }

    /// Recorded on Snowflake 10.44 on 2026-12-25: the column is the field, and
    /// the last field is the highest that the transformation names.
    #[test]
    fn enclosure_errors_in_a_transformation_name_the_field() {
        let f = Fixture::new();
        for (content, copy, code, place) in [
            (
                "1,\"a\nb\"x",
                "t",
                "100066",
                "line 2, character 3\n  Row 1 starts at line 1, column \"T\"[\"NAME\":2]",
            ),
            (
                "\"1\"x,5",
                "t (id) SELECT $2",
                "100065",
                "line 1, character 4\n  Row 1, column \"T\"[\"$1\":1]",
            ),
            (
                "5,\"1\"x",
                "t (id) SELECT $1",
                "100065",
                "line 1, character 6\n  Row 1, column \"T\"[2]",
            ),
            (
                "5,\"1\"x",
                "t (id) SELECT $2",
                "100066",
                "line 1, character 6\n  Row 1, column \"T\"[\"$2\":2]",
            ),
            (
                "5,6,\"1\"x,7",
                "t (id, name) SELECT $3, $1",
                "100066",
                "line 1, character 8\n  Row 1, column \"T\"[\"$3\":3]",
            ),
        ] {
            f.put("PUT file:///f.csv @s OVERWRITE = TRUE", "f.csv", content);
            let from = match copy.split_once(" SELECT ") {
                Some((target, items)) => format!("{target} FROM (SELECT {items} FROM @s)"),
                None => format!("{copy} FROM @s"),
            };
            let e = f.error(&format!(
                "COPY INTO {from} FILE_FORMAT = (FIELD_OPTIONALLY_ENCLOSED_BY = '\"')"
            ));
            assert_eq!(e.code, code, "{copy}: {}", e.message);
            assert!(e.message.contains(place), "{copy}: {}", e.message);
        }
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
        // The rest is recorded on Snowflake. A name in FILES is put right
        // behind the location, without a `/`.
        let joined = f.error("COPY INTO t FROM @s/in FILES = ('a.csv') FORCE = TRUE");
        assert!(
            joined
                .message
                .starts_with("Remote file '@s/ina.csv' was not found."),
            "{}",
            joined.message
        );
        // A file that is named twice is loaded once, and reported twice.
        let twice = f.texts("COPY INTO t FROM @s/in/ FILES = ('a.csv', 'a.csv') FORCE = TRUE");
        assert_eq!(twice[0][..4], ["s/in/a.csv", "LOADED", "1", "1"]);
        let skipped = [
            "s/in/a.csv",
            "LOAD_SKIPPED",
            "0",
            "0",
            "NULL",
            "1",
            "File was loaded before.",
        ];
        assert_eq!(twice[1][..7], skipped);
        assert_eq!(f.texts("select count(*) from t where id = 1"), [["2"]]);
        // With FILES, a PATTERN is ignored.
        assert_eq!(
            files("COPY INTO t FROM @s/in/ FILES = ('a.csv') PATTERN = '.*no.*' FORCE = TRUE"),
            ["s/in/a.csv"]
        );
        let missing = f.error("COPY INTO nope FROM @s");
        assert_eq!(
            (
                missing.code.as_str(),
                missing.sqlstate.as_str(),
                missing.message.as_str()
            ),
            (
                "001757",
                "42601",
                "SQL compilation error:\nTable 'DB.PUBLIC.NOPE' does not exist"
            )
        );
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

    /// Recorded 2026-12-30: a string is one string to replace, also one in
    /// parentheses.
    #[test]
    fn a_null_if_string_in_parentheses_is_not_a_list() {
        let f = Fixture::new();
        f.run("create stage st file_format = (type = csv null_if = '(x)')");
        f.run("create file format one type = csv null_if = '(x)'");
        f.run("create file format many type = csv null_if = ('x', 'y')");
        // Lists that Snowflake refuses, and that replace their items here.
        f.run("create file format numbers type = csv null_if = (2, NULL)");
        f.put("PUT file:///a.csv @st", "a.csv", "1,(x)\n2,x\n");
        for format in [
            "",
            "file_format = (type = csv null_if = '(x)')",
            "file_format = (format_name = 'one')",
        ] {
            f.run("create or replace table t (id number, name varchar)");
            f.run(&format!("copy into t from @st {format} force = true"));
            assert_eq!(
                f.texts("select id, name from t order by id"),
                [["1", "NULL"], ["2", "x"]],
                "{format}"
            );
        }
        f.run("create or replace table t (id number, name varchar)");
        f.run("copy into t from @st file_format = (format_name = 'many') force = true");
        assert_eq!(
            f.texts("select id, name from t order by id"),
            [["1", "(x)"], ["2", "NULL"]]
        );
        f.put("PUT file:///n.csv @st/n", "n.csv", "1,2\n2,NULL\n3,(x)\n");
        f.run("create or replace table t (id number, name varchar)");
        f.run("copy into t from @st/n file_format = (format_name = 'numbers')");
        assert_eq!(
            f.texts("select id, name from t order by id"),
            [["1", "NULL"], ["3", "(x)"], ["NULL", "NULL"]]
        );
    }

    /// Recorded 2026-12-30: a quote inside a quoted name of a file format.
    #[test]
    fn a_format_name_can_hold_a_quote() {
        let f = Fixture::new();
        f.run(r#"create file format "a""b" type = csv field_delimiter = '|'"#);
        f.run(r#"create stage st file_format = (format_name = "a""b")"#);
        f.put("PUT file:///a.csv @st", "a.csv", "1|x\n");
        for format in ["", r#"file_format = (format_name = db.public."a""b")"#] {
            f.run("create or replace table t (id number, name varchar)");
            f.run(&format!("copy into t from @st {format} force = true"));
            assert_eq!(f.texts("select id, name from t"), [["1", "x"]], "{format}");
        }
    }

    /// Recorded 2026-12-30.
    #[test]
    fn infer_schema_takes_files_case_and_counts() {
        let f = Fixture::new();
        f.run("create file format h type = csv parse_header = true");
        f.run("create file format j type = json");
        f.put("PUT file:///a.csv @s/d", "a.csv", "id,Name\n1,ab\n22,c\n");
        f.put("PUT file:///b.csv @s/d", "b.csv", "id,Name\n3.5,d\n");
        f.put("PUT file:///a.json @s/j", "a.json", "{\"id\": 1}\n");
        let infer = |location: &str, format: &str, more: &str| {
            format!(
                "select * from table(infer_schema(location => '{location}', \
                 file_format => '{format}'{more}))"
            )
        };
        let first = |more: &str| f.texts(&infer("@s/d", "h", more))[0].clone();
        assert_eq!(first("")[..2], ["id", "NUMBER(3, 1)"]);
        for files in ["'a.csv'", "('a.csv', '/a.csv')", "'/a.csv'"] {
            let row = first(&format!(", files => {files}"));
            assert_eq!(row[1], "NUMBER(2, 0)", "{files}");
            assert_eq!(row[4], "d/a.csv", "{files}");
        }
        assert_eq!(first(", max_file_count => 1")[4], "d/a.csv");
        let rows = f.texts(&infer("@s/d", "h", ", ignore_case => true"));
        assert_eq!(rows[1][..2], ["NAME", "TEXT"]);
        assert_eq!(rows[1][3], "$2::TEXT");
        let rows = f.texts(&infer("@s/j", "j", ", ignore_case => true"));
        assert_eq!(rows[0][3], "GET_IGNORE_CASE($1, 'ID')::NUMBER(1, 0)");
        for (more, code) in [
            (", files => 'nope.csv'", "100112"),
            (", files => ('a.csv', 'nope.csv')", "100112"),
            (", files => 'd/a.csv'", "100112"),
            (", max_file_count => 0", "001422"),
            (", max_file_count => -1", "001422"),
            (", max_records_per_file => 0", "001422"),
            (", ignore_case => 'TRUE'", "001007"),
            (", max_records_per_file => 1", "SNOWMOCK-0001"),
            (", max_file_count => ?", "SNOWMOCK-0001"),
        ] {
            assert_eq!(f.error(&infer("@s/d", "h", more)).code, code, "{more}");
        }
        // A backslash in a name is one in the expression's string too.
        f.put("PUT file:///b.json @s/b", "b.json", "{\"a\\\\b\": 1}\n");
        let row = f.texts(&infer("@s/b", "j", ", ignore_case => true"))[0].clone();
        assert_eq!(row[0], "A\\B");
        assert_eq!(row[3], "GET_IGNORE_CASE($1, 'A\\\\B')::NUMBER(1, 0)");
        f.put("PUT file:///c.json @s/c", "c.json", "{\"straße\": 1}\n");
        let sharp = infer("@s/c", "j", ", ignore_case => true");
        assert_eq!(f.error(&sharp).code, "SNOWMOCK-0001");
    }

    #[test]
    fn a_stage_takes_its_file_format_as_a_bare_name_too() {
        let f = Fixture::new();
        f.run("create file format ff type = csv field_delimiter = '|'");
        f.run("create file format \"my f\" type = csv field_delimiter = '|'");
        // Recorded for a qualified name and a string; the others by analogy.
        for (i, written) in ["ff", "db.public.ff", "'db.public.ff'", "'ff'", "\"my f\""]
            .iter()
            .enumerate()
        {
            f.run(&format!("create stage b{i} file_format = {written}"));
            f.put(&format!("PUT file:///a.csv @b{i}"), "a.csv", "1|a\n");
            // One file name in every stage, which the load history knows.
            f.run(&format!("COPY INTO t FROM @b{i} FORCE = TRUE"));
        }
        assert_eq!(f.texts("select count(*) from t"), [["5"]]);
        f.run("alter stage s set file_format = ff");
        f.put("PUT file:///a.csv @s", "a.csv", "1|a\n");
        f.run("COPY INTO t FROM @s");

        // The format is looked for first, also by a statement that would
        // write nothing, in both forms (recorded).
        for sql in [
            "create stage bad file_format = no_such_format",
            "create stage bad file_format = 'no_such_format'",
            "create stage bad file_format = (format_name = no_such_format)",
            "create stage bad file_format = (format_name = 'no_such_format' skip_header = 1)",
            "alter stage s set file_format = no_such_format",
            "alter stage s set file_format = (format_name = 'no_such_format')",
            "create stage if not exists s file_format = no_such_format",
            "create stage if not exists s file_format = (format_name = no_such_format)",
            "create stage s file_format = (format_name = no_such_format)",
            "alter stage nope set file_format = no_such_format",
            "alter stage if exists nope set file_format = (format_name = no_such_format)",
        ] {
            let e = f.error(sql);
            assert_eq!(
                (e.code.as_str(), e.message.as_str()),
                (
                    "002003",
                    "SQL compilation error:\nFile format 'NO_SUCH_FORMAT' does not exist or \
                     not authorized."
                ),
                "{sql}"
            );
        }
        assert_eq!(f.error("list @bad").code, "002003");

        // Quotes and backslashes in a name are not escaped.
        for name in ["o'neil", "a\\b"] {
            f.run(&format!("create file format \"{name}\" type = csv"));
            f.run(&format!(
                "create or replace stage odd file_format = \"{name}\""
            ));
            f.put("PUT file:///a.csv @odd", "a.csv", "1,a\n");
            f.run("COPY INTO t FROM @odd FORCE = TRUE");
        }

        // A version up to v0.14.13 kept the bare name itself.
        let ty = object_types::by_name(&["STAGE"]).unwrap().0;
        let key = ObjectKey {
            kind: ty.storage_name().to_string(),
            database: Some("DB".into()),
            schema: Some("PUBLIC".into()),
            name: "S".into(),
            signature: String::new(),
        };
        let mut stage = f.svc.catalog.object(&key).unwrap().unwrap();
        stage.properties.insert("FILE_FORMAT".into(), "FF".into());
        f.svc.catalog.update_object(&key, stage).unwrap();
        f.run("COPY INTO t FROM @s FORCE = TRUE");
    }

    #[test]
    fn copy_loads_nothing_when_a_record_is_bad() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
        f.put("PUT file:///b.csv @s", "b.csv", "2,b\n3\n");
        let e = f.error("COPY INTO t FROM @s");
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100068", "22000"));
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
        // A value that doesn't convert fails as it does in an INSERT.
        f.put("PUT file:///b.csv @s overwrite = true", "b.csv", "x,b\n");
        assert_eq!(f.error("COPY INTO t FROM @s").code, "100038");
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
        // The same text in a column that isn't a number is not what fails.
        f.run("create table v (v variant, n number(3,0))");
        f.put("PUT file:///r.csv @s/range", "r.csv", "1234,1\n1,1234\n");
        let e = f.error("COPY INTO v FROM @s/range");
        assert_eq!(e.code, "100039");
        assert!(
            e.message.contains("line 2, character 3") && e.message.contains("[\"N\":2]"),
            "{}",
            e.message
        );
        f.run("remove @s/range");
        // Nothing was recorded as loaded, so a good file loads later.
        f.put("PUT file:///b.csv @s overwrite = true", "b.csv", "2,b\n");
        assert_eq!(f.texts("COPY INTO t FROM @s").len(), 2);
        assert_eq!(f.texts("select count(*) from t"), [["2"]]);
    }

    /// What Snowflake 10.44 answered on 2026-12-25 for these files, but for
    /// the last sentence of each error, which is always the same.
    #[test]
    fn copy_errors_are_the_recorded_ones() {
        let f = Fixture::new();
        f.run("create table t3 (id number, name varchar(5) not null)");
        let quoted = "FILE_FORMAT = (FIELD_OPTIONALLY_ENCLOSED_BY = '\"')";
        let cases = [
            (
                "t",
                "1,a\n2\n",
                "",
                "100068",
                "22000",
                "End of record reached while expected to parse column '\"T\"[\"NAME\":2]'\n  \
                 File 'in/f.csv', line 2, character 2\n  Row 2, column \"T\"[\"NAME\":2]",
            ),
            (
                "t",
                "1,a\n\n2,b\n",
                "",
                "100068",
                "22000",
                "End of record reached while expected to parse column '\"T\"[\"NAME\":2]'\n  \
                 File 'in/f.csv', line 2, character 1\n  Row 2, column \"T\"[\"NAME\":2]",
            ),
            (
                "t",
                "1,a,extra\n",
                "",
                "100080",
                "22000",
                "Number of columns in file (3) does not match that of the corresponding table (2), \
                 use file format option error_on_column_count_mismatch=false to ignore this error\n  \
                 File 'in/f.csv', line 1, character 10\n  Row 1, column \"T\"[3]",
            ),
            (
                "t",
                "1,a,b\n2,c\n",
                "",
                "100080",
                "22000",
                "Number of columns in file (3) does not match that of the corresponding table (2), \
                 use file format option error_on_column_count_mismatch=false to ignore this error\n  \
                 File 'in/f.csv', line 2, character 1\n  Row 1 starts at line 1, column \"T\"[3]",
            ),
            (
                "t",
                "1,a\nx,b\n",
                "",
                "100038",
                "22018",
                "Numeric value 'x' is not recognized\n  \
                 File 'in/f.csv', line 2, character 1\n  Row 2, column \"T\"[\"ID\":1]",
            ),
            (
                "t",
                "1,\"a\"b\n",
                quoted,
                "100066",
                "22000",
                "Found character 'b' instead of record delimiter '\\n'\n  \
                 File 'in/f.csv', line 1, character 6\n  Row 1, column \"T\"[\"NAME\":2]",
            ),
            (
                "t",
                "1,\"open\n",
                quoted,
                "100014",
                "22000",
                "matching enclosing character '\"' not found before end of file\n  \
                 File 'in/f.csv', line 1, character 3\n  Row 1, column \"T\"[\"NAME\":2]",
            ),
            (
                "t3",
                "1,\n",
                "",
                "100072",
                "22000",
                "NULL result in a non-nullable column\n  \
                 File 'in/f.csv', line 1, character 1\n  Row 1, column \"T3\"[\"NAME\":2]",
            ),
            (
                "t3",
                "1,abcdef\n",
                "",
                "100074",
                "54000",
                "User character length limit (5) exceeded by string 'abcdef'\n  \
                 File 'in/f.csv', line 1, character 3\n  Row 1, column \"T3\"[\"NAME\":2]",
            ),
        ];
        for (table, content, options, code, sqlstate, message) in cases {
            f.put("PUT file:///f.csv @s/in OVERWRITE = TRUE", "f.csv", content);
            let e = f.error(&format!("COPY INTO {table} FROM @s/in/ {options}"));
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                (code, sqlstate),
                "{content:?}"
            );
            let shown = e.message.split("\n  If you would").next().unwrap();
            assert_eq!(shown, message, "{content:?}");
        }
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
    }

    #[test]
    fn copy_errors_of_a_transformation_name_the_target_column() {
        let f = Fixture::new();
        f.put("PUT file:///f.csv @s/in OVERWRITE = TRUE", "f.csv", "7,g\n");
        let e = f.error("COPY INTO t (name, id) FROM (SELECT $1, $2 FROM @s/in/)");
        assert!(
            e.message
                .contains("line 1, character 3\n  Row 1, column \"T\"[\"ID\":1]"),
            "{}",
            e.message
        );
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
    }

    /// Recorded on Snowflake 10.44 on 2026-12-25.
    #[test]
    fn copy_loads_the_recorded_values() {
        let f = Fixture::new();
        f.run("create or replace stage s4 file_format = (type = csv skip_header = 1)");
        let content = "0,hdr\n1,a\\,b\n2,a\\nb\n3,C:\\tm\n4,\\N\n5,x\\\\y\n6,q\\zq\n";
        f.put("PUT file:///bs.csv @s4", "bs.csv", content);
        assert_eq!(
            f.texts("COPY INTO t FROM @s4")[0][1..4],
            ["LOADED", "6", "6"]
        );
        assert_eq!(
            f.texts("select name from t order by id"),
            [
                ["a,b"],
                ["a\\nb"],
                ["C:\\tm"],
                ["NULL"],
                ["x\\y"],
                ["q\\zq"]
            ]
        );
        // The statement's file format replaces the stage's: no header is skipped.
        f.put("PUT file:///p.csv @s4/pipe", "p.csv", "h|h\n7|g\n");
        let e = f.error("COPY INTO t FROM @s4/pipe/ FILE_FORMAT = (FIELD_DELIMITER = '|')");
        assert!(
            e.message.starts_with("Numeric value 'h' is not recognized"),
            "{}",
            e.message
        );

        f.run("create or replace table t (id number, name varchar)");
        f.put(
            "PUT file:///q.csv @s",
            "q.csv",
            "1,\"\"\n2,\"NULL\"\n3,NULL\n4,\n5,\"a\"\"b\"\n",
        );
        f.run("COPY INTO t FROM @s FILE_FORMAT = (FIELD_OPTIONALLY_ENCLOSED_BY = '\"' NULL_IF = ('NULL'))");
        assert_eq!(
            f.texts("select name from t order by id"),
            [[""], ["NULL"], ["NULL"], ["NULL"], ["a\"b"]]
        );
        assert_eq!(
            f.texts("select count(*) from t where name is null"),
            [["3"]]
        );

        // A skipped blank line counts as parsed and not as loaded.
        f.put("PUT file:///blank.csv @s/b", "blank.csv", "1,a\n\n2,b\n");
        let blank = f.texts("COPY INTO t FROM @s/b FILE_FORMAT = (SKIP_BLANK_LINES = TRUE)");
        assert_eq!(blank[0][1..4], ["LOADED", "3", "2"]);
    }

    #[test]
    fn copy_reads_binary_as_hexadecimal() {
        // Recorded 2026-12-25.
        let f = Fixture::new();
        f.run("create table b (x binary(2))");
        f.put("PUT file:///a.csv @s/ok", "a.csv", "4142\naB\n\\N\n");
        f.run("COPY INTO b FROM @s/ok");
        assert_eq!(
            f.run("select x from b").rows,
            [
                [Value::Binary(vec![0x41, 0x42])],
                [Value::Binary(vec![0xab])],
                [Value::Null]
            ]
        );
        for (name, content, code, message) in [
            (
                "zz",
                "41\nzz\n",
                "100115",
                "The following string is not a legal hex-encoded value: 'zz'",
            ),
            (
                "long",
                "41\nabcdef\n",
                "100145",
                "Binary value 'ABCDEF' is too long and would be truncated",
            ),
        ] {
            f.put(&format!("PUT file:///a.csv @s/{name}"), "a.csv", content);
            let e = f.error(&format!("COPY INTO b FROM @s/{name}"));
            assert_eq!((&*e.code, &*e.sqlstate), (code, "22000"));
            let place = "line 2, character 1\n  Row 2, column \"B\"[\"X\":1]\n";
            assert!(
                e.message.starts_with(&format!("{message}\n  File ")),
                "{e:?}"
            );
            assert!(e.message.contains(place), "{e:?}");
        }
    }

    /// Recorded 2026-12-26 (query 01c951d7-c805-aa50-0006-11ba000f24b6): the
    /// file format says how a field of a CSV file is read as bytes, and the
    /// session how any other text is.
    #[test]
    fn copy_reads_only_csv_fields_as_hexadecimal() {
        let f = Fixture::new();
        f.run("create table b (b binary)");
        f.put("PUT file:///hex @s", "hex", "4142\n");
        f.put("PUT file:///b64 @s", "b64", "QUJD\n");
        f.put("PUT file:///jhex @s", "jhex", "{\"b\":\"4142\"}");
        f.put("PUT file:///jb64 @s", "jb64", "{\"b\":\"QUJD\"}");
        for (name, text) in [("phex", "4142"), ("pb64", "QUJD")] {
            use arrow::array::{ArrayRef, RecordBatch, StringArray};
            let column = Arc::new(StringArray::from(vec![text])) as ArrayRef;
            let batch = RecordBatch::try_from_iter([("b", column)]).unwrap();
            let bytes = snowmock_storage::stage::write_parquet(&batch).unwrap();
            f.put_bytes(&format!("PUT file:///{name} @s"), name, bytes);
        }
        f.run("alter session set binary_input_format = 'BASE64'");
        let check = |sql: &str, want: &str| {
            f.run("delete from b");
            let got = match f.run_bound(sql, &[]) {
                Ok(_) => f.texts("select b::varchar from b").concat().concat(),
                Err(e) => e.code,
            };
            assert_eq!(got, want, "{sql}");
        };
        let csv = "FILE_FORMAT = (TYPE = CSV) FORCE = TRUE";
        for (item, hex, base64) in [
            ("$1", "4142", "100115"),
            ("$1::varchar", "4142", "100115"),
            ("$1 || ''", "4142", "100115"),
            ("nullif($1, '')", "4142", "100115"),
            ("coalesce($2, '41')", "41", "41"),
            ("'4142'", "E35E36", "E35E36"),
            ("'QUJD'", "414243", "414243"),
            ("$1::binary", "E35E36", "414243"),
            ("x'4142'", "4142", "4142"),
        ] {
            for (file, want) in [("hex", hex), ("b64", base64)] {
                let copy = format!("COPY INTO b FROM (SELECT {item} FROM @s/{file}) {csv}");
                check(&copy, want);
                let skipped = if want == "100115" { "" } else { want };
                check(&format!("{copy} ON_ERROR = CONTINUE"), skipped);
            }
        }
        check(&format!("COPY INTO b FROM @s/b64 {csv}"), "100115");
        check("INSERT INTO b SELECT $1 FROM @s/b64", "100115");
        check("INSERT INTO b SELECT $1::varchar FROM @s/hex", "4142");
        for (kind, from) in [("JSON", "j"), ("PARQUET", "p")] {
            let format = format!("FILE_FORMAT = (TYPE = {kind}) FORCE = TRUE");
            for (file, want) in [("hex", "E35E36"), ("b64", "414243")] {
                for source in [
                    format!("@s/{from}{file} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"),
                    format!("(SELECT $1:b::varchar FROM @s/{from}{file})"),
                    format!("(SELECT $1:b::binary FROM @s/{from}{file})"),
                ] {
                    check(&format!("COPY INTO b FROM {source} {format}"), want);
                }
            }
        }
        // A column that isn't text sends the others through a query.
        f.run("create table w (b binary, v variant)");
        let by_name = "MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE FORCE = TRUE \
                       FILE_FORMAT = (TYPE = PARQUET BINARY_AS_TEXT = FALSE)";
        let wide = |file: &str| {
            f.run("delete from w");
            for on_error in ["", "ON_ERROR = CONTINUE"] {
                f.run(&format!("COPY INTO w FROM @s/{file} {by_name} {on_error}"));
            }
            f.texts("select b::varchar from w").concat()
        };
        assert_eq!(wide("phex"), ["E35E36", "E35E36"]);
        // It isn't known which table a text comes from.
        f.run("create table texts (s varchar)");
        f.run("insert into texts values ('QUJD')");
        for sql in [
            "INSERT INTO b SELECT s FROM texts WHERE s IN (SELECT $1 FROM @s/b64)",
            "INSERT INTO b SELECT x.$1 FROM @s/hex x, texts",
        ] {
            check(sql, "SNOWMOCK-0001");
        }
        for (sql, want) in [
            ("INSERT INTO b SELECT s FROM texts", "414243"),
            (
                "INSERT INTO b SELECT x.$1::binary FROM @s/b64 x, texts",
                "414243",
            ),
            ("INSERT INTO b SELECT y.$1 FROM @s/b64 x, @s/hex y", "4142"),
        ] {
            check(sql, want);
        }
        // Bytes of a file are no text.
        let bytes = Arc::new(arrow::array::BinaryArray::from(vec![&b"AB"[..]]));
        let bytes = bytes as arrow::array::ArrayRef;
        let batch = arrow::array::RecordBatch::try_from_iter([("b", bytes)]).unwrap();
        let bytes = snowmock_storage::stage::write_parquet(&batch).unwrap();
        f.put_bytes("PUT file:///bytes @s", "bytes", bytes);
        check(
            "COPY INTO b FROM @s/bytes MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE \
             FILE_FORMAT = (TYPE = PARQUET BINARY_AS_TEXT = FALSE)",
            "4142",
        );
        assert_eq!(wide("bytes"), ["4142", "4142"]);
    }

    /// The conversions Snowflake 10.44 made of these texts on 2026-12-25.
    #[test]
    fn copy_converts_texts_as_recorded() {
        let f = Fixture::new();
        f.run("create table t5 (d date, b boolean, n number(10,2), ts timestamp_ntz)");
        let content = "2026-12-25,true,1.5,2026-12-25 06:07:08\n\
                       2026-12-25,1,1e3,2026-12-25T06:07:08\n\
                       2026-12-25,yes, 7 ,2026-12-25 06:00:00\n";
        f.put("PUT file:///t.csv @%t5/in", "t.csv", content);
        assert_eq!(
            f.texts("COPY INTO t5 FROM @%t5")[0][..2],
            ["in/t.csv", "LOADED"]
        );
        // Without a named stage a pattern sees the path in the stage alone.
        assert_eq!(f.texts("LIST @%t5 PATTERN = 'in/t[.]csv'").len(), 1);
        assert_eq!(
            f.texts(
                "select d::varchar, b::varchar, n::varchar, ts::varchar from t5 order by ts, n"
            ),
            [
                ["2026-12-25", "true", "7.00", "2026-12-25 06:00:00.000"],
                ["2026-12-25", "true", "1.50", "2026-12-25 06:07:08.000"],
                ["2026-12-25", "true", "1000.00", "2026-12-25 06:07:08.000"],
            ]
        );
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
            "FILE_FORMAT = (TYPE = JSON TRIM_SPACE = TRUE)",
            "FILE_FORMAT = (TYPE = AVRO)",
            "FILE_FORMAT = (COMPRESSION = LZO)",
            "FILE_FORMAT = (RECORD_DELIMITER = NONE)",
            "FILE_FORMAT = (ENCODING = 'SJIS')",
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

    #[test]
    fn copy_takes_escape_characters_of_its_own() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,\"a^\"b\"\n2,c^,d\n");
        let rows = f.texts(
            "COPY INTO t FROM @s FILE_FORMAT = (FIELD_OPTIONALLY_ENCLOSED_BY = '\"' \
             ESCAPE = '^' ESCAPE_UNENCLOSED_FIELD = '^')",
        );
        assert_eq!(rows[0][1..4], ["LOADED", "2", "2"]);
        assert_eq!(
            f.texts("select name from t order by id"),
            [["a\"b"], ["c,d"]]
        );
        for (options, code) in [
            (
                "FIELD_OPTIONALLY_ENCLOSED_BY = '\"' ESCAPE = '\"'",
                "001019",
            ),
            ("ESCAPE = ','", "001019"),
            ("ESCAPE = 'ab'", "001008"),
            ("ESCAPE_UNENCLOSED_FIELD = ','", "SNOWMOCK-0001"),
        ] {
            let sql = format!("COPY INTO t FROM @s FILE_FORMAT = ({options})");
            assert_eq!(f.error(&sql).code, code, "{options}");
        }
        // NONE in quotes is NONE.
        let rows = f.texts(
            "COPY INTO t FROM @s FORCE = TRUE FILE_FORMAT = (ESCAPE = 'none' \
             ESCAPE_UNENCLOSED_FIELD = 'NONE' FIELD_OPTIONALLY_ENCLOSED_BY = 'NONE' \
             ERROR_ON_COLUMN_COUNT_MISMATCH = FALSE)",
        );
        assert_eq!(rows[0][1], "LOADED");
    }

    /// Recorded 2026-12-27.
    #[test]
    fn a_dropped_stage_and_its_files_do_not_come_back() {
        let f = Fixture::new();
        for stage in ["s", "other"] {
            f.run(&format!("CREATE STAGE IF NOT EXISTS {stage}"));
            f.put(&format!("PUT file:///a.csv @{stage}"), "a.csv", "1,a\n");
        }
        f.run("CREATE OR REPLACE TEMPORARY STAGE s");
        f.run("DROP STAGE s");
        // Only the temporary one went: the permanent one has its file still.
        assert_eq!(f.texts("LIST @s").len(), 1);
        assert_eq!(f.stage_files("named"), 2);
        f.run("DROP STAGE s");
        assert_eq!(f.stage_files("named"), 1);
        f.run("CREATE OR REPLACE STAGE other");
        assert_eq!(f.stage_files("named"), 0);
        f.run("DROP STAGE other");
        let e = f.error("UNDROP STAGE other");
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("090025", "Stage OTHER did not exist or was purged.")
        );
        // A schema's stages come back with it, files and all.
        f.run("CREATE SCHEMA sc");
        f.run("CREATE STAGE sc.kept");
        f.put("PUT file:///a.csv @sc.kept", "a.csv", "1,a\n");
        f.run("DROP SCHEMA sc");
        f.run("UNDROP SCHEMA sc");
        assert_eq!(f.texts("LIST @sc.kept").len(), 1);
    }

    #[test]
    fn copy_takes_a_record_delimiter_of_its_own() {
        let f = Fixture::new();
        f.put("PUT file:///a.csv @s", "a.csv", "1,a;2,b;3,c,d;");
        let copy = |options: &str| format!("COPY INTO t FROM @s FILE_FORMAT = ({options})");
        let rows = f.texts(&format!(
            "{} ON_ERROR = CONTINUE",
            copy("RECORD_DELIMITER = ';'")
        ));
        assert_eq!(rows[0][2..4], ["3", "2"]);
        assert_eq!(
            rows[0][6],
            "Field delimiter ',' found while expecting record delimiter ';'"
        );
        for (options, code) in [
            ("RECORD_DELIMITER = ','", "001019"),
            ("FIELD_DELIMITER = '#' RECORD_DELIMITER = '#$'", "001118"),
            ("RECORD_DELIMITER = ''", "001008"),
            ("RECORD_DELIMITER = '123456789012345678901'", "001008"),
        ] {
            assert_eq!(f.error(&copy(options)).code, code, "{options}");
        }
        for sql in [
            "COPY INTO t FROM @s FILE_FORMAT = (RECORD_DELIMITER = ';') \
             VALIDATION_MODE = RETURN_ERRORS",
            "COPY INTO @s/x/ FROM t FILE_FORMAT = (RECORD_DELIMITER = ';')",
        ] {
            assert_eq!(f.error(sql).code, "SNOWMOCK-0001", "{sql}");
        }
        // Also from a named file format.
        f.run("CREATE FILE FORMAT semi TYPE = CSV RECORD_DELIMITER = ';'");
        let rows =
            f.texts("COPY INTO t FROM @s FILE_FORMAT = semi FORCE = TRUE ON_ERROR = CONTINUE");
        assert_eq!(rows[0][2..4], ["3", "2"]);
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
            ("$1, $1:\"Name\"", "100071"),
            ("$2:id, $1:\"Name\"", "002019"),
        ] {
            let sql = format!("COPY INTO t FROM (SELECT {select} FROM @s) {parquet} FORCE = TRUE");
            assert_eq!(f.error(&sql).code, code, "{select}");
        }
        let bound = |sql: &str, binds: &[&str]| f.run_bound(sql, binds).unwrap_err().code;
        assert_eq!(
            bound(&format!("COPY INTO t FROM @s {parquet} ON_ERROR=?"), &[]),
            "002049"
        );
        let sql = format!(
            "COPY INTO t FROM (SELECT $1:id, $1:\"Name\" FROM @s) {parquet} FORCE = TRUE \
             ON_ERROR=?"
        );
        let out = f.run_bound(&sql, &["continue"]).unwrap();
        assert_eq!(out.rows[0][1], Value::text("LOADED"));
        assert_eq!(f.texts("select count(*) from t"), [["6"]]);
    }

    /// Recorded on Snowflake, 2026-12-25.
    #[test]
    fn match_by_column_name_stands_alone() {
        let f = Fixture::new();
        f.run("create table k (n number(3,0))");
        f.put("PUT file:///a.csv @s/c", "a.csv", "12345\n");
        f.put("PUT file:///a.json @s/j", "a.json", "{\"n\":5}");
        let transform =
            "SQL compilation error: match_by_column_name is not supported with copy transform";
        let header = "SQL compilation error: match_by_column_name option is not supported for \
                      file format CSV without PARSE_HEADER = TRUE";
        let json = "FILE_FORMAT = (TYPE = JSON)";
        for (what, code, message) in [
            (format!("k (n) FROM @s/j {json}"), "002171", transform),
            (format!("k (nope) FROM @s/j {json}"), "002171", transform),
            (format!("k (n) FROM @s/nothing {json}"), "002171", transform),
            (
                format!("k FROM (SELECT $1:n FROM @s/j) {json}"),
                "002171",
                transform,
            ),
            (
                format!("k (n) FROM (SELECT $1:n FROM @s/j) {json}"),
                "002171",
                transform,
            ),
            (
                format!("k FROM (SELECT $1, $2 FROM @s/j) {json}"),
                "002171",
                transform,
            ),
            (
                "k FROM (SELECT $1 FROM @s/c)".to_string(),
                "002171",
                transform,
            ),
            ("k FROM @s/c".to_string(), "002170", header),
            ("k (n) FROM @s/c".to_string(), "002170", header),
        ] {
            let sql = format!("COPY INTO {what} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE");
            let e = f.error(&sql);
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str(), e.message.as_str()),
                (code, "0A000", message),
                "{sql}"
            );
        }
        // The value NONE is no mapping.
        f.run(&format!(
            "COPY INTO k FROM (SELECT $1:n FROM @s/j) {json} MATCH_BY_COLUMN_NAME = NONE"
        ));
        assert_eq!(f.texts("select n from k"), [["5"]]);
        // A number, unlike a text, that is out of range in a transformation.
        f.put("PUT file:///b.json @s/big", "b.json", "{\"n\":12345}");
        for from in [
            "(SELECT $1::NUMBER(10,0) FROM @s/c)".to_string(),
            format!("(SELECT $1:n::INT FROM @s/big) {json}"),
        ] {
            let e = f.error(&format!("COPY INTO k FROM {from}"));
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str(), e.message.as_str()),
                (
                    "100046",
                    "22003",
                    "Number out of representable range: \
                     type FIXED[SB2](3,0){nullable}, value 12345"
                ),
                "{from}"
            );
        }
    }

    #[test]
    fn copy_loads_parquet_by_column_name() {
        let f = Fixture::new();
        f.put_bytes("PUT file:///p.parquet @s", "p.parquet", people_parquet());
        let parquet = "FILE_FORMAT = (TYPE = PARQUET)";
        // Without a way to map the file's columns, only a VARIANT could take a record.
        let whole = f.error(&format!("COPY INTO t FROM @s {parquet}"));
        assert_eq!(
            (whole.code.as_str(), whole.sqlstate.as_str()),
            ("002019", "0A000")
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
        f.run("create table short (id number, name varchar(2))");
        let long = f.error(&format!(
            "COPY INTO short FROM @s {parquet} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
        ));
        assert_eq!(
            (
                long.code.as_str(),
                long.sqlstate.as_str(),
                long.message.as_str()
            ),
            (
                "100074",
                "54000",
                "User character length limit (2) exceeded by string 'Ada'"
            )
        );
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
            "FILE_FORMAT = (TYPE = PARQUET COMPRESSION = LZO) MATCH_BY_COLUMN_NAME = CASE_SENSITIVE",
            "FILE_FORMAT = (TYPE = PARQUET SKIP_HEADER = 1) MATCH_BY_COLUMN_NAME = CASE_SENSITIVE",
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
        assert_eq!(f.error(&bad).code, "100152");
    }

    /// Snowpark's `ORDER BY` is taken where the order found is that order.
    #[test]
    fn infer_schema_in_snowparks_order_refuses_files_that_differ() {
        let f = Fixture::new();
        f.run("create file format pq type = parquet");
        let infer = "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s/in/', FILE_FORMAT => 'pq')) \
                     ORDER BY ORDER_ID, COLUMN_NAME";
        let unload = |to: &str, select: &str| {
            f.run(&format!(
                "copy into @s/{to} from ({select}) file_format = (type = parquet) header = true"
            ));
        };
        let none: [Vec<String>; 0] = [];
        unload("in/a", "select 1 as a, 'x' as b");
        unload("in/b", "select 2 as a, 'y' as b");
        assert_ne!(f.texts(infer), none);
        // Other columns, the same ones in another order, and another type.
        for (other, listed) in [
            ("select 3 as zzz", true),
            ("select 'z' as b, 3 as a", true),
            ("select 'three' as a, 'z' as b", false),
        ] {
            f.run("remove @s/in/c");
            unload("in/c", other);
            let error = f.svc.execute(&f.token, infer).unwrap_err().error;
            assert_eq!(error.code, "SNOWMOCK-0001", "{other}: {error}");
            // Without the order every column is listed, but for two types.
            let unordered = infer.split(" ORDER").next().unwrap();
            assert_eq!(
                f.svc.execute(&f.token, unordered).is_ok(),
                listed,
                "{other}"
            );
        }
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
        let two = infer("@db.public.s/in/", "db.public.pq").replace('*', "COLUMN_NAME, TYPE");
        assert_eq!(f.run(&two).columns, out.columns[..2]);
        assert!(f.run(&two).rows.iter().all(|row| row.len() == 2));
        let files = "in/p.parquet, in/q.parquet";
        assert_eq!(
            f.texts(&infer("@db.public.s/in/", "db.public.pq")),
            [
                [
                    "id",
                    "NUMBER(38, 0)",
                    "Boolean(false)",
                    "$1:id::NUMBER(38, 0)",
                    files,
                    "0"
                ],
                ["Name", "TEXT", "Boolean(true)", "$1:Name::TEXT", files, "1"],
                [
                    "extra",
                    "TEXT",
                    "Boolean(false)",
                    "$1:extra::TEXT",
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

    /// Snowflake takes a path as it is written: nothing is dropped or
    /// resolved (recorded 2026-12-27, #969).
    #[test]
    fn a_stage_path_is_taken_as_it_is_written() {
        let f = Fixture::new();
        f.run("create or replace stage s");
        for (n, path) in ["a/b", "a//b", "/a/b", "f/./g/../h"].iter().enumerate() {
            f.run(&format!(
                "copy into @s/{path} from (select '{n}') single = true \
                 file_format = (type = csv compression = none)"
            ));
        }
        let listed = |location: &str| -> Vec<String> {
            let rows = f.texts(&format!("list {location}"));
            rows.into_iter().map(|mut row| row.swap_remove(0)).collect()
        };
        assert_eq!(listed("@s"), ["s//a/b", "s/a//b", "s/a/b", "s/f/./g/../h"]);
        assert_eq!(listed("@s/a/"), ["s/a//b", "s/a/b"]);
        assert_eq!(listed("@s//"), ["s//a/b"]);
        assert_eq!(listed("@s pattern = '.*/a/b'"), ["s//a/b", "s/a/b"]);
        assert_eq!(
            f.texts("select metadata$filename, $1 from @s//a"),
            [["/a/b", "2"]]
        );
        // The name in `FILES` is put right behind the path.
        f.run("create or replace table v (v varchar)");
        f.run("copy into v from @s files = ('a//b', '/a/b', 'a/b')");
        f.run("copy into v from @s/a/ files = ('/b') force = true");
        assert_eq!(
            f.texts("select v from v order by v"),
            [["0"], ["1"], ["1"], ["2"]]
        );
        assert_eq!(
            f.error("copy into v from @s/a files = ('b')").code,
            "091016"
        );
        let out = f.run("get @s/a// file:///tmp/out");
        assert!(out.transfer.is_some());
        let dots = f.error("get @s/f file:///tmp/out");
        assert_eq!(dots.code, "SNOWMOCK-0001");
        assert_eq!(f.texts("remove @s/a//"), [["s/a//b", "removed"]]);
        assert_eq!(listed("@s"), ["s//a/b", "s/a/b", "s/f/./g/../h"]);
    }

    /// What Snowflake does with a `PUT` to such a path isn't recorded; a slash
    /// at the end is the usual way to name a directory.
    #[test]
    fn put_refuses_a_path_that_would_need_a_guess() {
        let f = Fixture::new();
        for path in ["/", "/x", "a//b", "a//", "./a", "a/.."] {
            let sql = format!("PUT file:///a.csv @s/{path}");
            assert_eq!(f.error(&sql).code, "SNOWMOCK-0001", "{sql}");
        }
        f.put("PUT file:///a.csv @s/d/", "a.csv", "1,a\n");
        assert_eq!(f.texts("list @s/d/a.csv").len(), 1);
    }

    #[test]
    fn infer_schema_lists_the_columns_of_csv_and_json_files() {
        let f = Fixture::new();
        f.run("create file format head type = csv parse_header = true");
        f.run("create file format bare type = csv");
        f.run("create file format js type = json");
        let infer = |location: &str, format: &str| {
            f.texts(&format!(
                "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '{location}', FILE_FORMAT => '{format}')) \
                 ORDER BY ORDER_ID, COLUMN_NAME"
            ))
        };
        let row = |name: &str, ty: &str, expression: &str, files: &str, order: &str| {
            [name, ty, "Boolean(true)", expression, files, order].map(str::to_string)
        };
        f.put("PUT file:///a.csv @s/c", "a.csv", "id,day\n1,2026-01-02\n");
        f.put(
            "PUT file:///b.csv @s/c",
            "b.csv",
            "id,day\n2.5,2026-01-02 00:00:00\n",
        );
        // Numbers of two files widen; other types that differ make text.
        let files = "c/a.csv, c/b.csv";
        assert_eq!(
            infer("@s/c/", "head"),
            [
                row("id", "NUMBER(2, 1)", "$1::NUMBER(2, 1)", files, "0"),
                row("day", "TEXT", "$2::TEXT", files, "1"),
            ]
        );
        let one = "c/a.csv";
        assert_eq!(
            infer("@s/c/a", "bare"),
            [
                row("c1", "TEXT", "$1::TEXT", one, "0"),
                row("c2", "TEXT", "$2::TEXT", one, "1"),
            ]
        );
        f.put(
            "PUT file:///a.json @s/j",
            "a.json",
            "{\"x\":1,\"y z\":\"a\"}\n",
        );
        f.put(
            "PUT file:///b.json @s/j",
            "b.json",
            "{\"x\":2.50,\"b\":true}\n",
        );
        let (a, b) = ("j/a.json", "j/b.json");
        let both = "j/a.json, j/b.json";
        // A name that a file lacks can be NULL, as every column can.
        assert_eq!(
            infer("@s/j/", "js"),
            [
                row("b", "BOOLEAN", "$1:b::BOOLEAN", b, "0"),
                row("x", "NUMBER(3, 2)", "$1:x::NUMBER(3, 2)", both, "0"),
                row("y z", "TEXT", "$1:y z::TEXT", a, "1"),
            ]
        );
    }

    /// CSV files whose columns differ, as recorded on 2026-12-27.
    #[test]
    fn infer_schema_unites_the_columns_of_csv_files_that_differ() {
        let f = Fixture::new();
        f.run("create file format head type = csv parse_header = true");
        f.run("create file format bare type = csv");
        let put = |to: &str, name: &str, content: &str| {
            f.put(
                &format!("PUT file:///{name} @s/{to} auto_compress = false"),
                name,
                content,
            );
        };
        let query = |to: &str, format: &str, order: &str| {
            format!(
                "SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s/{to}/', \
                 FILE_FORMAT => '{format}')){order}"
            )
        };
        // The name, the type, the place and the files.
        let listed = |to: &str, format: &str, order: &str| {
            let rows = f.texts(&query(to, format, order));
            rows.iter()
                .map(|row| [0, 1, 5, 4].map(|at| row[at].as_str()).join(" "))
                .collect::<Vec<_>>()
        };
        let snowpark = " ORDER BY ORDER_ID, COLUMN_NAME";
        // Another column at the end.
        put("more", "a.csv", "A,B\n1,x\n");
        put("more", "b.csv", "A,B,C\nz,y,1.25\n");
        assert_eq!(
            listed("more", "head", ""),
            [
                "A TEXT 0 more/a.csv, more/b.csv",
                "B TEXT 1 more/a.csv, more/b.csv",
                "C NUMBER(3, 2) 2 more/b.csv",
            ]
        );
        // Another order: a column has the place of the first file that has it.
        put("turned", "a.csv", "A,B\n1,x\n");
        put("turned", "b.csv", "B,A\ny,2\n");
        assert_eq!(
            listed("turned", "head", ""),
            [
                "A NUMBER(1, 0) 0 turned/a.csv, turned/b.csv",
                "B TEXT 1 turned/a.csv, turned/b.csv",
            ]
        );
        // Snowpark's form is refused over files that differ.
        for to in ["more", "turned"] {
            let refused = f.error(&query(to, "head", snowpark));
            assert_eq!(refused.code, "SNOWMOCK-0001", "{to}");
        }
        // A header alone and an empty file add nothing.
        put("bare", "a.csv", "A,B\n1,x\n");
        put("bare", "b.csv", "A,C\n");
        put("bare", "c.csv", "");
        for order in ["", snowpark] {
            assert_eq!(
                listed("bare", "head", order),
                ["A NUMBER(1, 0) 0 bare/a.csv", "B TEXT 1 bare/a.csv"]
            );
        }
        put("none", "a.csv", "A,B\n");
        assert_eq!(listed("none", "head", ""), Vec::<String>::new());
        // Without a header the columns are those of the places.
        assert_eq!(
            listed("more", "bare", ""),
            [
                "c1 TEXT 0 more/a.csv, more/b.csv",
                "c2 TEXT 1 more/a.csv, more/b.csv",
                "c3 TEXT 2 more/b.csv",
            ]
        );
    }

    /// Each form that `INFER_SCHEMA` gives a type has to be read by a cast to
    /// that type: the reader casts to what it was told.
    #[test]
    fn values_that_infer_schema_types_are_read_by_the_cast() {
        let f = Fixture::new();
        f.run("create file format bare type = csv");
        let values = [
            "1.50",
            "+5",
            ".5",
            "5.",
            "007",
            "1e3",
            "-1E+2",
            "NaN",
            "-inf",
            "infinity",
            "TRUE",
            "yes",
            "n",
            "off",
            "2026-01-02",
            "2026-1-2",
            "1/2/2026",
            "01/02/26",
            "2-JAN-2026",
            "2-Jan-26",
            "12:34",
            "1:2:3",
            "12:34:56.123456789",
            "1:02:03 PM",
            "12:00 PM",
            "12:00:00.123+09:00",
            "2026-01-02 12",
            "2026-01-02 12:34",
            "2026-01-02T12:34",
            "2026-01-02 12:34:56.1234567891",
            "2026-01-02 12:34:56Z",
            "2026-01-02T12:34:56 Z",
            "2026-01-02T12:34:56+09:00",
            "2026-01-02 12:34:56 +09:00",
            "2026-01-02 12:34:56 +0900",
            "01/02/2026 12:34:56",
        ];
        let mut failed = Vec::new();
        for (n, value) in values.iter().enumerate() {
            f.put(
                &format!("PUT file:///v.csv @s/v{n}"),
                "v.csv",
                &format!("{value}\n"),
            );
            let location = format!("@s/v{n}/");
            let found = f.texts(&format!(
                "SELECT COLUMN_NAME, TYPE FROM TABLE(INFER_SCHEMA(LOCATION => '{location}', \
                 FILE_FORMAT => 'bare'))"
            ));
            let ty = &found[0][1];
            assert_ne!(ty, "TEXT", "{value}");
            let read = format!("select $1::{ty} from {location} (file_format => 'bare')");
            match f.svc.execute(&f.token, &read) {
                Ok(out) => println!("{value} | {ty} | {:?}", out.rows),
                Err(e) => failed.push(format!("{value} as {ty}: {}", e.error)),
            }
        }
        assert_eq!(failed, Vec::<String>::new());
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
            f.error("COPY INTO t (nope) FROM (SELECT $1 FROM @s)").code,
            "000904"
        );
    }

    /// Recorded from Snowflake 2026-12-25, except for the file's path in the
    /// error, which has the stage's id before it there.
    #[test]
    fn copy_loads_json_records() {
        let f = Fixture::new();
        f.run("create file format js type = json");
        f.run("create table v (v variant)");
        let put = |name: &str, content: &str| {
            let sql = format!("PUT file:///{name} @s OVERWRITE = TRUE");
            f.put(&sql, name, content);
        };
        put(
            "lines.json",
            "{\"id\": 1, \"n\": null}\n{\"id\":2.50} 3 \"s\" null [1,2]",
        );
        let out = f.run("COPY INTO v FROM @s/lines.json FILE_FORMAT = (FORMAT_NAME = js)");
        assert_eq!(out.rows[0][1..4], [text("LOADED"), number(6), number(6)]);
        assert_eq!(
            f.texts("select to_json(v) from v"),
            [
                ["{\"id\":1,\"n\":null}"],
                ["{\"id\":2.5}"],
                ["3"],
                ["\"s\""],
                ["null"],
                ["[1,2]"]
            ]
        );
        // Not again.
        let out = f.run("COPY INTO v FROM @s/lines.json FILE_FORMAT = (TYPE = JSON)");
        assert_eq!(
            out.rows[0][0],
            text("Copy executed with 0 files processed.")
        );

        put("array.json", "[{\"a\":1,\"b\":null},{\"a\":2,\"a\":3}]");
        f.run("truncate table v");
        f.run(
            "COPY INTO v FROM @s/array.json FILE_FORMAT = (TYPE = JSON STRIP_OUTER_ARRAY = TRUE \
             STRIP_NULL_VALUES = TRUE ALLOW_DUPLICATE = TRUE)",
        );
        assert_eq!(
            f.texts("select to_json(v) from v"),
            [["{\"a\":1}"], ["{\"a\":3}"]]
        );

        put("bad.json", "{\"id\":1}\n{\"id\": }\n");
        let bad = f.error("COPY INTO v FROM @s/bad.json FILE_FORMAT = (TYPE = JSON)");
        assert_eq!(
            (bad.code.as_str(), bad.sqlstate.as_str()),
            ("100069", "22P02")
        );
        // A named stage's file is named as it is in Snowflake's bucket
        // (recorded 2026-12-26).
        let place = "/bad.json', line 2, character 8\n  \
                     Row 1 starts at line 1, column V\n  If you would like to continue";
        let start = "Error parsing JSON: misplaced }\n  File 'stages/";
        assert!(
            bad.message.starts_with(start) && bad.message.contains(place),
            "{}",
            bad.message
        );
        let whole = f.error("COPY INTO t FROM @s/lines.json FILE_FORMAT = (TYPE = JSON)");
        assert_eq!(
            (whole.code.as_str(), whole.sqlstate.as_str()),
            ("002019", "0A000")
        );
        assert_eq!(f.texts("select count(*) from v"), [["2"]]);
    }

    /// Recorded from Snowflake 2026-12-25.
    #[test]
    fn copy_loads_json_by_column_name() {
        let f = Fixture::new();
        f.run("create table m (id number(5,1), s varchar(3), d date, o object, a array, v variant, n int default 9)");
        let load = |name: &str, content: &str, case: &str| {
            f.put(
                &format!("PUT file:///{name} @s OVERWRITE = TRUE"),
                name,
                content,
            );
            format!(
                "COPY INTO m FROM @s/{name} MATCH_BY_COLUMN_NAME = {case} \
                 FILE_FORMAT = (TYPE = JSON) FORCE = TRUE"
            )
        };
        let one = "{\"id\":1.26,\"ID\":2,\"s\":\"abc\",\"d\":\"2024-01-02\",\"o\":{\"k\":1},\"a\":[1],\"v\":\"x\"}";
        f.run(&load("m1.json", one, "CASE_INSENSITIVE"));
        // Without the attribute it is NULL, not the DEFAULT; a record that is no object is all NULL.
        f.run(&load(
            "m2.json",
            "{\"v\":null,\"id\":\"2.5\"} 5",
            "CASE_INSENSITIVE",
        ));
        f.run(&load("m3.json", "{\"S\":7,\"id\":1}", "CASE_SENSITIVE"));
        assert_eq!(
            f.texts(
                "select id::varchar, s, d::varchar, to_json(o), to_json(a), to_json(v), n from m"
            ),
            [
                [
                    "2.0",
                    "abc",
                    "2024-01-02",
                    "{\"k\":1}",
                    "[1]",
                    "\"x\"",
                    "NULL"
                ],
                ["2.5", "NULL", "NULL", "NULL", "NULL", "null", "NULL"],
                ["NULL", "NULL", "NULL", "NULL", "NULL", "NULL", "NULL"],
                ["NULL", "7", "NULL", "NULL", "NULL", "NULL", "NULL"],
            ]
        );
        for (content, code, sqlstate, message) in [
            (
                "{\"s\":\"abcd\"}",
                "100074",
                "54000",
                "User character length limit (3) exceeded by string 'abcd'",
            ),
            (
                "{\"s\":{\"k\":1.50}}",
                "100074",
                "54000",
                "User character length limit (3) exceeded by string '{\"k\":1.5}'",
            ),
            (
                "{\"o\":[1]}",
                "100071",
                "22000",
                "Failed to cast variant value [1] to OBJECT",
            ),
        ] {
            let e = f.error(&load("m4.json", content, "CASE_INSENSITIVE"));
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str(), e.message.as_str()),
                (code, sqlstate, message)
            );
        }
        f.run("create table q (q int not null)");
        let e = f.error(
            "COPY INTO q FROM @s/m1.json MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE FILE_FORMAT = (TYPE = JSON)",
        );
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100072", "22000"));
    }

    /// Recorded from Snowflake 2026-12-25, except for the constant and the place of its error.
    #[test]
    fn text_of_a_transformation_becomes_json() {
        let f = Fixture::new();
        f.run("create table j (v variant)");
        f.put("PUT file:///r1.csv @s", "r1.csv", "[1]\n2\n\"x\"\n");
        f.put(
            "PUT file:///r2.json @s",
            "r2.json",
            "{\"a\":\"[1]\",\"from\":7,\"$2\":8,\"x\":{\"from\":\"9\"}}",
        );
        let texts = ["\"[1]\"", "\"2\"", "\"\\\"x\\\"\""];
        let parsed = ["[1]", "2", "\"x\""];
        for (item, csv, expected) in [
            ("$1", true, &parsed[..]),
            ("$1 || ''", true, &parsed),
            ("$1::varchar", true, &parsed),
            ("$1::varchar(10)", true, &parsed),
            ("$1::variant", true, &texts),
            ("$1::varchar::variant", true, &texts),
            ("to_variant($1)", true, &texts),
            ("1", true, &["1", "1", "1"]),
            ("'[3]'", true, &["[3]", "[3]", "[3]"]),
            ("$1 is distinct from $2", true, &["true", "true", "true"]),
            ("max($1)", true, &["[1]"]),
            ("all $1", true, &parsed),
            ("$1 is distinct from $4096", true, &["true", "true", "true"]),
            ("$1:a::varchar", false, &["[1]"]),
            ("$1:a", false, &["\"[1]\""]),
            ("$1:from", false, &["7"]),
            ("$1:\"$2\"", false, &["8"]),
            ("t.$1:x.from::varchar", false, &["9"]),
        ] {
            f.run("truncate table j");
            let (file, ty) = if csv {
                ("r1.csv", "CSV")
            } else {
                ("r2.json", "JSON")
            };
            f.run(&format!(
                "COPY INTO j FROM (SELECT {item} FROM @s/{file} t) FILE_FORMAT = (TYPE = {ty})"
            ));
            let rows: Vec<String> = f.texts("select to_json(v) from j").concat();
            assert_eq!(rows, expected, "{item}");
        }
        // A bind of an item before keeps its number, and so its type.
        f.run("create table tv (a varchar, v variant)");
        let binds = BTreeMap::from([
            (1, Bind::new("FIXED", Some("7"))),
            (2, Bind::new("TEXT", Some("[1]"))),
        ]);
        f.svc
            .execute_with_binds(
                &f.token,
                "COPY INTO tv FROM (SELECT $1 || ?, ? FROM @s/r1.csv)",
                &binds,
            )
            .map_err(|e| e.error)
            .unwrap();
        assert_eq!(
            f.texts("select a, to_json(v) from tv where a = '27'"),
            [["27", "[1]"]]
        );
        for (item, code, state) in [
            ("top 1 $1", "002355", "0A000"),
            ("$1 limit 1", "001003", "42000"),
            ("$1 where false", "001003", "42000"),
            ("$0", "001431", "42601"),
            ("$4097", "001431", "42601"),
            ("$1 || $9999999", "001431", "42601"),
            ("$18446744073709551616", "001431", "42601"),
        ] {
            let e = f.error(&format!(
                "COPY INTO j FROM (SELECT {item} FROM @s/r1.csv) FORCE = TRUE"
            ));
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                (code, state),
                "{item}"
            );
        }
    }

    #[test]
    fn copy_computes_the_expressions_of_a_transformation() {
        let f = Fixture::new();
        f.run("create table x (id number, s varchar, file varchar, row_no int, at timestamp_ntz, scanned timestamp_ltz)");
        f.put(
            "PUT file:///x.json @s/dir",
            "x.json",
            "{\"id\":1,\"a\":{\"b\":[\"p\",{\"c\":\"q\"}]}} {\"id\":2}",
        );
        f.run(
            "COPY INTO x FROM (SELECT t.$1:id::int * 10, coalesce(upper($1:a.b[1].c::varchar), 'none') as s, \
             metadata$filename, METADATA$FILE_ROW_NUMBER, metadata$file_last_modified, metadata$start_scan_time \
             FROM @s/dir/ t) FILE_FORMAT = (TYPE = JSON)",
        );
        assert_eq!(
            f.texts("select id, s, file, row_no, at::varchar, scanned is null from x order by id"),
            [
                [
                    "10",
                    "Q",
                    "dir/x.json",
                    "1",
                    "2026-12-25 06:00:00.000",
                    "Boolean(false)"
                ],
                [
                    "20",
                    "none",
                    "dir/x.json",
                    "2",
                    "2026-12-25 06:00:00.000",
                    "Boolean(false)"
                ],
            ]
        );
        let e =
            f.error("COPY INTO x (id) FROM (SELECT $2 FROM @s/dir/) FILE_FORMAT = (TYPE = JSON)");
        assert_eq!(e.code, "002019");

        // A CSV record's fields are text; they become JSON for a column that holds it.
        f.run("create table c (id number, s varchar, o object, a array, v variant)");
        f.put(
            "PUT file:///c.csv @s",
            "c.csv",
            "1|a|{\"k\":1.50}|[1,2]|{\"z\":null}\n2|b||5|null\n",
        );
        let format = "FILE_FORMAT = (TYPE = CSV FIELD_DELIMITER = '|') FORCE = TRUE";
        f.run(&format!("COPY INTO c FROM @s/c.csv {format}"));
        f.run(&format!(
            "COPY INTO c (id, s, v) FROM (SELECT $1 + 2, substr($2, 1, 1) || $4, $3 FROM @s/c.csv) {format}"
        ));
        assert_eq!(
            f.texts("select id, s, to_json(o), to_json(a), to_json(v) from c order by id"),
            [
                ["1", "a", "{\"k\":1.5}", "[1,2]", "{\"z\":null}"],
                ["2", "b", "NULL", "[5]", "null"],
                ["3", "a[1,2]", "NULL", "NULL", "{\"k\":1.5}"],
                ["4", "b5", "NULL", "NULL", "NULL"],
            ]
        );
        f.put("PUT file:///d.csv @s", "d.csv", "1|a|{\"a\": }|[1,2]|1\n");
        let e = f.error(&format!("COPY INTO c FROM @s/d.csv {format}"));
        assert!(
            e.message.starts_with(
                "Error parsing JSON: {\"a\": }\n  File 'd.csv', line 1, character 5\n  \
                 Row 1, column \"C\"[\"O\":3]\n"
            ),
            "{}",
            e.message
        );
        // A bad number is still placed when another column is computed.
        f.put("PUT file:///e.csv @s", "e.csv", "1|a\nx|b\n");
        let e = f.error(&format!(
            "COPY INTO c (id, s) FROM (SELECT $1, $2 || '!' FROM @s/e.csv) {format}"
        ));
        assert!(
            e.message.starts_with(
                "Numeric value 'x' is not recognized\n  File 'e.csv', line 2, character 1\n"
            ),
            "{}",
            e.message
        );
    }

    #[test]
    fn copy_detects_the_format_of_dates() {
        let f = Fixture::new();
        f.run("create table x (id number, d date, at timestamp_ntz)");
        let csv = "FILE_FORMAT = (TYPE = CSV) FORCE = TRUE";
        f.put(
            "PUT file:///d.csv @s",
            "d.csv",
            "1,12/25/2026,1798178400\n2,25-Dec-2026,12/25/2026 06:00:00\n",
        );
        f.put(
            "PUT file:///d.json @s",
            "d.json",
            "{\"id\":5,\"d\":\"12/25/2026\",\"at\":\"1798178400\"} \
             {\"id\":6,\"d\":\"25-Dec-2026\",\"at\":\"12/25/2026 06:00:00\"}",
        );
        f.run(&format!("COPY INTO x FROM @s/d.csv {csv}"));
        f.run(&format!(
            "COPY INTO x FROM (SELECT $1 + 2, $2, $3::timestamp_ntz FROM @s/d.csv) {csv}"
        ));
        f.run(
            "COPY INTO x FROM (SELECT $1:id, $1:d, $1:at::timestamp_ntz FROM @s/d.json) \
             FILE_FORMAT = (TYPE = JSON)",
        );
        let rows = f.texts("select id, d::varchar, at::varchar from x order by id");
        let ids: Vec<_> = rows.iter().map(|row| row[0].as_str()).collect();
        assert_eq!(ids, ["1", "2", "3", "4", "5", "6"]);
        for row in &rows {
            assert_eq!(row[1..], ["2026-12-25", "2026-12-25 06:00:00.000"]);
        }

        f.put("PUT file:///bad.csv @s", "bad.csv", "1,25/12/2026,\n");
        let e = f.error(&format!(
            "COPY INTO x (id, d) FROM (SELECT $1, $2 FROM @s/bad.csv) {csv}"
        ));
        assert!(
            e.message.contains("Date '25/12/2026' is not recognized"),
            "{}",
            e.message
        );
    }

    /// Recorded on Snowflake 10.44 on 2026-12-25 (#355).
    /// A Parquet file with 2026-04-03 06:07:08 in columns of each kind, and a row
    /// of NULLs.
    fn moments_parquet() -> Vec<u8> {
        use arrow::array::{
            ArrayRef, Date32Array, RecordBatch, StringArray, Time64MicrosecondArray,
            TimestampMicrosecondArray,
        };
        let time = (6 * 3600 + 7 * 60 + 8) * 1_000_000;
        let columns: Vec<(&str, ArrayRef)> = vec![
            ("D", Arc::new(Date32Array::from(vec![Some(20_546), None]))),
            (
                "T",
                Arc::new(Time64MicrosecondArray::from(vec![Some(time), None])),
            ),
            (
                "N",
                Arc::new(TimestampMicrosecondArray::from(vec![
                    Some(20_546 * 86_400_000_000 + time),
                    None,
                ])),
            ),
            (
                "S",
                Arc::new(StringArray::from(vec![Some("2026-04-03"), None])),
            ),
            (
                "U",
                Arc::new(
                    TimestampMicrosecondArray::from(vec![
                        Some(20_546 * 86_400_000_000 + time),
                        None,
                    ])
                    .with_timezone("UTC"),
                ),
            ),
        ];
        let batch = RecordBatch::try_from_iter(columns).unwrap();
        snowmock_storage::stage::write_parquet(&batch).unwrap()
    }

    /// Recorded 2026-12-26 (query 01c9513e-c805-afd5-0006-11ba000e8dda).
    #[test]
    fn copy_keeps_the_dates_of_a_parquet_file_in_any_format() {
        let f = Fixture::new();
        f.put_bytes("PUT file:///d.parquet @s", "d.parquet", moments_parquet());
        f.run("create table x (d date, t time, n timestamp_ntz, s date)");
        f.run("create table y (d varchar, t varchar, n varchar, s varchar)");
        f.run(
            "alter session set date_input_format = 'YYYY-DD-MM' time_input_format = 'HH24.MI.SS' \
             timestamp_input_format = 'DD.MM.YYYY HH24:MI:SS'",
        );
        let parquet = "FILE_FORMAT = (TYPE = PARQUET USE_LOGICAL_TYPE = TRUE) FORCE = TRUE";
        let sources = [
            format!("@s/d.parquet {parquet} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"),
            format!("(SELECT $1:D, $1:T, $1:N, $1:S FROM @s/d.parquet) {parquet}"),
        ];
        for source in &sources {
            f.run(&format!("COPY INTO x FROM {source}"));
            f.run(&format!("COPY INTO x FROM {source} ON_ERROR = CONTINUE"));
        }
        let staged = "from @s/d.parquet (file_format => pq) where $1:D is not null";
        f.run("create file format pq type = parquet use_logical_type = true");
        assert_eq!(
            f.texts(&format!(
                "select typeof($1:D), ($1:D)::date::varchar, ($1:T)::time::varchar, \
                 ($1:N)::timestamp_ntz::varchar, ($1:S)::date::varchar {staged}"
            )),
            [[
                "DATE",
                "2026-04-03",
                "06:07:08",
                "2026-04-03 06:07:08.000",
                "2026-03-04"
            ]]
        );
        // The text of an error is the value's own.
        f.run("create table z (d date)");
        for end in ["", "ON_ERROR = SKIP_FILE"] {
            let sql = format!("COPY INTO z FROM (SELECT $1:T FROM @s/d.parquet) {parquet} {end}");
            let seen = f
                .run_bound(&sql, &[])
                .map_or_else(|e| e.message, |out| format!("{out:?}"));
            assert!(seen.contains("06:07:08"), "{seen}");
            assert!(!seen.contains('\u{1}') && !seen.contains("u{1}"), "{seen}");
        }
        let typed =
            "select d::varchar, t::varchar, n::varchar, s::varchar from x where d is not null";
        let rows = f.texts(typed);
        assert_eq!(rows.len(), 4);
        // Only the text is read in the session's format.
        for row in rows {
            let want = [
                "2026-04-03",
                "06:07:08",
                "2026-04-03 06:07:08.000",
                "2026-03-04",
            ];
            assert_eq!(row, want);
        }
        f.run(
            "alter session set date_output_format = 'DD/MM/YY' time_output_format = 'HH24-MI' \
             timestamp_ntz_output_format = 'YY' timestamp_ltz_output_format = 'MM TZH'",
        );
        // With the logical types a timestamp in UTC is a TIMESTAMP_LTZ.
        f.run("alter session set timezone = 'America/Los_Angeles'");
        assert_eq!(
            f.texts(&format!(
                "select typeof($1:U), ($1:U)::varchar, to_json($1:U) {staged}"
            )),
            [["TIMESTAMP_LTZ", "04 -07", "\"04 -07\""]]
        );
        // Which format such a one has as text for a column isn't recorded.
        let utc = format!("COPY INTO y (s) FROM (SELECT $1:U FROM @s/d.parquet) {parquet}");
        assert_eq!(f.error(&utc).code, "SNOWMOCK-0001");
        f.run("alter session unset timestamp_ltz_output_format");
        assert_eq!(f.error(&utc).code, "SNOWMOCK-0001");
        for source in &sources {
            f.run(&format!("COPY INTO y FROM {source}"));
        }
        assert_eq!(
            f.texts(&format!(
                "select ($1:D)::varchar, ($1:N)::varchar, ($1:T)::varchar {staged}"
            )),
            [["03/04/26", "26", "06-07"]]
        );
        let rows = f.texts("select * from y where d is not null");
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row, ["03/04/26", "06-07", "26", "2026-04-03"]);
        }
        assert_eq!(f.texts("select count(*) from y where d is null"), [["2"]]);
    }

    #[test]
    fn copy_reads_dates_in_the_file_formats_formats() {
        // Recorded on Snowflake 2026-12-26.
        let f = Fixture::new();
        f.run("create table x (d date, t time, n timestamp_ntz)");
        f.put(
            "PUT file:///g.csv @s/c",
            "g.csv",
            "25/12/2026,06.07,25/12/2026 06:07\n2026-12-25,06:07,2026-12-25 06:07\n \
             25/12/2026,06.07 ,1767323045\n",
        );
        let formats = "DATE_FORMAT = 'DD/MM/YYYY' TIME_FORMAT = 'HH24.MI' \
                       TIMESTAMP_FORMAT = 'DD/MM/YYYY HH24:MI'";
        let csv = format!("FILE_FORMAT = (TYPE = CSV {formats}) FORCE = TRUE");
        let errors: Vec<String> = f
            .texts(&format!(
                "COPY INTO x FROM @s/c/ {csv} VALIDATION_MODE = RETURN_ERRORS"
            ))
            .iter()
            .map(|row| format!("{}|{}", row[0], row[2]))
            .collect();
        assert_eq!(
            errors,
            [
                "Date '2026-12-25' is not recognized|2",
                "Time '06:07' is not recognized|2",
                "Timestamp '2026-12-25 06:07' is not recognized|2",
                "Timestamp '1767323045' is not recognized|3",
            ]
        );
        for source in ["@s/c/", "(SELECT $1, $2, $3 FROM @s/c/)"] {
            f.run(&format!(
                "COPY INTO x FROM {source} {csv} ON_ERROR = CONTINUE"
            ));
        }
        f.put(
            "PUT file:///g.json @s/j",
            "g.json",
            "{\"d\":\"25/12/2026\",\"t\":\"06.07\",\"n\":\"25/12/2026 06:07\"}",
        );
        f.run(&format!(
            "COPY INTO x FROM @s/j/ FILE_FORMAT = (TYPE = JSON {formats}) \
             MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
        ));
        let rows = f.texts("select d::varchar, t::varchar, n::varchar from x");
        assert_eq!(rows.len(), 3);
        for row in rows {
            assert_eq!(row, ["2026-12-25", "06:07:00", "2026-12-25 06:07:00.000"]);
        }
        // A DEFAULT is read by the session's format on Snowflake (recorded),
        // which one statement can't do beside the file format's.
        f.run("create table dd (a date, e date default to_date('01/02/2026'), c timestamp default current_timestamp())");
        let sql = format!("COPY INTO dd (a) FROM (SELECT $1 FROM @s/c/) {csv} ON_ERROR = CONTINUE");
        assert_eq!(f.error(&sql).code, "SNOWMOCK-0001");
        f.run(&format!(
            "COPY INTO dd (a, e) FROM (SELECT $1, $1 FROM @s/c/) {csv} ON_ERROR = CONTINUE"
        ));
        // The session's own formats are as before.
        assert_eq!(f.error("select '25/12/2026'::date").code, "100040");
        // A cast that a transformation writes reads by the session's format on
        // Snowflake, which snowmock can't do beside the file format's.
        for items in ["$1::DATE, $2, $3", "TRIM($1), $2, $3"] {
            let sql = format!("COPY INTO x FROM (SELECT {items} FROM @s/c/) {csv}");
            assert_eq!(f.error(&sql).code, "SNOWMOCK-0001", "{sql}");
        }
    }

    #[test]
    fn copy_splits_at_delimiters_of_several_characters() {
        let f = Fixture::new();
        f.run("create table nn (a number, b number)");
        f.put(
            "PUT file:///m.csv @s/m",
            "m.csv",
            "1|~|2\n3|~|4|~|5\n6|~|7\n",
        );
        let csv = "FILE_FORMAT = (TYPE = CSV FIELD_DELIMITER = '|~|')";
        let errors = f.texts(&format!(
            "COPY INTO nn FROM @s/m/ {csv} VALIDATION_MODE = RETURN_ERRORS"
        ));
        // At the delimiter that is one too many (recorded).
        assert_eq!([&errors[0][3], &errors[0][6]], ["6", "100016"]);
        f.run(&format!(
            "COPY INTO nn FROM @s/m/ {csv} ON_ERROR = CONTINUE"
        ));
        assert_eq!(
            f.texts("select a || '/' || b from nn order by a").concat(),
            ["1/2", "6/7"]
        );
        for refused in [
            "'0x7c'",
            "'0X7C'",
            "'NONE'",
            "NONE",
            "'|\"|'",
            "'123456789012345678901'",
            "''",
        ] {
            let sql = format!(
                "COPY INTO nn FROM @s/m/ FILE_FORMAT = (FIELD_DELIMITER = {refused}) FORCE = TRUE"
            );
            assert_eq!(f.error(&sql).code, "SNOWMOCK-0001", "{sql}");
        }
    }

    #[test]
    fn copy_truncates_strings_that_are_too_long() {
        // Recorded on Snowflake 2026-12-26.
        let f = Fixture::new();
        f.run("create table tr (s varchar(3), bi binary(2), v variant)");
        f.put(
            "PUT file:///t.csv @s/t",
            "t.csv",
            "é€😀x,41,[1]\nabcd,414243,\"x\"\nab   ,41,1\n",
        );
        for (n, option) in ["TRUNCATECOLUMNS = TRUE", "ENFORCE_LENGTH = FALSE"]
            .iter()
            .enumerate()
        {
            let row = &f.texts(&format!(
                "COPY INTO tr FROM @s/t/ {option} ON_ERROR = CONTINUE FORCE = TRUE"
            ))[0];
            assert_eq!(
                [&row[1], &row[3], &row[5], &row[6]],
                [
                    "PARTIALLY_LOADED",
                    "2",
                    "1",
                    "Binary value '414243' is too long and would be truncated"
                ],
                "{n}"
            );
        }
        assert_eq!(
            f.texts("select s from tr order by s").concat(),
            ["ab ", "ab ", "é€😀", "é€😀"]
        );
        // Without an error to go on after, too.
        f.put("PUT file:///u.csv @s/u", "u.csv", "abcdef,41,1\n");
        f.run("COPY INTO tr FROM @s/u/ TRUNCATECOLUMNS = TRUE");
        assert_eq!(f.texts("select s from tr where s = 'abc'").len(), 1);
    }

    #[test]
    fn copy_reads_dates_in_the_sessions_formats() {
        let f = Fixture::new();
        f.run("create table x (d date, t time, n timestamp_ntz)");
        f.run(
            "alter session set date_input_format = 'DD.MM.YYYY' time_input_format = 'HH24.MI' \
             timestamp_input_format = 'DD.MM.YYYY HH24:MI'",
        );
        f.put(
            "PUT file:///a.csv @s",
            "a.csv",
            "25.12.2026,06.07,25.12.2026 06:07\n",
        );
        f.put(
            "PUT file:///c.json @s",
            "c.json",
            "{\"d\":\"25.12.2026\",\"t\":\"06.07\",\"n\":\"25.12.2026 06:07\"}",
        );
        let csv = "FILE_FORMAT = (TYPE = CSV) FORCE = TRUE";
        let json = "FILE_FORMAT = (TYPE = JSON) FORCE = TRUE";
        for copy in [
            format!("COPY INTO x FROM @s/a.csv {csv}"),
            format!("COPY INTO x FROM (SELECT $1, $2, $3 FROM @s/a.csv) {csv}"),
            format!(
                "COPY INTO x FROM (SELECT $1::date, $2::time, $3::timestamp_ntz FROM @s/a.csv) {csv}"
            ),
            format!("COPY INTO x FROM (SELECT $1:d, $1:t, $1:n FROM @s/c.json) {json}"),
            format!(
                "COPY INTO x FROM (SELECT $1:d::date, $1:t::time, $1:n::timestamp_ntz FROM @s/c.json) {json}"
            ),
        ] {
            f.run(&copy);
        }
        let rows = f.texts("select d::varchar, t::varchar, n::varchar from x");
        assert_eq!(rows.len(), 5);
        for row in rows {
            assert_eq!(row, ["2026-12-25", "06:07:00", "2026-12-25 06:07:00.000"]);
        }
        // A `COPY` that goes on after an error takes the good rows alone.
        f.put(
            "PUT file:///m.csv @s",
            "m.csv",
            "25.12.2026,06.07,25.12.2026 06:07\n2026-12-25,06.07,25.12.2026 06:07\n",
        );
        f.run("delete from x");
        f.run(&format!(
            "COPY INTO x FROM @s/m.csv {csv} ON_ERROR = CONTINUE"
        ));
        assert_eq!(f.texts("select count(*) from x"), [["1"]]);
        f.run(&format!(
            "COPY INTO x FROM (SELECT TRIM($1), $2, $3 FROM @s/m.csv) {csv} ON_ERROR = CONTINUE"
        ));
        assert_eq!(f.texts("select count(*) from x"), [["2"]]);
        f.put(
            "PUT file:///b.csv @s",
            "b.csv",
            "2026-12-25,06.07,25.12.2026 06:07\n",
        );
        let e = f.error(&format!("COPY INTO x FROM @s/b.csv {csv}"));
        assert!(
            e.message.starts_with(
                "Date '2026-12-25' is not recognized\n  File 'b.csv', line 1, character 1\n"
            ),
            "{}",
            e.message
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
