//! `COPY INTO <location>`: writing the rows of a table or a query to staged
//! files (see `docs/internals/stages.md`).
//!
//! The service reads the options, has the engine compute the rows and turn
//! them into files (`snowmock_exec::unload`), names the files and puts them
//! into the stage store, where `LIST`, `GET` and `COPY INTO <table>` find
//! them like uploaded ones. Nothing is stored before every file is written,
//! and when one can't be stored, those before it are removed again.

use std::collections::{BTreeMap, HashMap};

use snowmock_exec::load::Compression;
use snowmock_exec::unload::{self as files, CsvFormat, FileType, UnloadColumn, Unloading, Written};
use snowmock_exec::{FileOutput, SessionFormats};
use snowmock_sql::stage::Unload;

use super::{
    Bind, CatalogExec, CatalogObject, Column, Compiled, Mode, OptionValue, Options, Output,
    SfError, SfResult, SfType, Stage, StageStore, Transacting, Transfer, Value, bound, character,
    column, csv_format, invalid, json_format, number, parquet_format, refuse_bound_format, select,
    text, transaction,
};

/// `MAX_FILE_SIZE` when the statement has none.
const DEFAULT_FILE_SIZE: u64 = 16 * 1024 * 1024;
/// A smaller `MAX_FILE_SIZE` counts as this (recorded).
const SMALLEST_FILE_SIZE: u64 = 1024 * 1024;
/// A larger one fails.
const LARGEST_FILE_SIZE: u64 = 5 * 1024 * 1024 * 1024;

/// The directory of the rows whose partition is NULL or empty.
const NULL_PARTITION: &str = "__NULL__";

/// The options of a CSV file format.
const CSV_OPTIONS: [&str; 23] = [
    "TYPE",
    "COMPRESSION",
    "FILE_EXTENSION",
    "RECORD_DELIMITER",
    "FIELD_DELIMITER",
    "MULTI_LINE",
    "PARSE_HEADER",
    "SKIP_HEADER",
    "SKIP_BLANK_LINES",
    "DATE_FORMAT",
    "TIME_FORMAT",
    "TIMESTAMP_FORMAT",
    "BINARY_FORMAT",
    "ESCAPE",
    "ESCAPE_UNENCLOSED_FIELD",
    "TRIM_SPACE",
    "FIELD_OPTIONALLY_ENCLOSED_BY",
    "NULL_IF",
    "ERROR_ON_COLUMN_COUNT_MISMATCH",
    "REPLACE_INVALID_CHARACTERS",
    "EMPTY_FIELD_AS_NULL",
    "SKIP_BYTE_ORDER_MARK",
    "ENCODING",
];

/// The options of a JSON file format.
const JSON_OPTIONS: [&str; 17] = [
    "TYPE",
    "COMPRESSION",
    "FILE_EXTENSION",
    "DATE_FORMAT",
    "TIME_FORMAT",
    "TIMESTAMP_FORMAT",
    "BINARY_FORMAT",
    "TRIM_SPACE",
    "MULTI_LINE",
    "NULL_IF",
    "ENABLE_OCTAL",
    "ALLOW_DUPLICATE",
    "STRIP_OUTER_ARRAY",
    "STRIP_NULL_VALUES",
    "REPLACE_INVALID_CHARACTERS",
    "IGNORE_UTF8_ERRORS",
    "SKIP_BYTE_ORDER_MARK",
];

/// The options of a Parquet file format.
const PARQUET_OPTIONS: [&str; 9] = [
    "TYPE",
    "COMPRESSION",
    "SNAPPY_COMPRESSION",
    "BINARY_AS_TEXT",
    "USE_LOGICAL_TYPE",
    "USE_VECTORIZED_SCANNER",
    "TRIM_SPACE",
    "REPLACE_INVALID_CHARACTERS",
    "NULL_IF",
];

/// A value as the statement has it, for an error message.
fn as_written(value: &OptionValue) -> String {
    match value {
        OptionValue::Word(w) | OptionValue::Text(w) => w.clone(),
        other => format!("{other:?}"),
    }
}

fn flag(key: &str, value: &OptionValue) -> SfResult<bool> {
    let found = as_written(value);
    match found.to_ascii_uppercase().as_str() {
        "TRUE" => Ok(true),
        "FALSE" => Ok(false),
        _ => Err(invalid(key, &found)),
    }
}

fn unknown(key: &str) -> SfError {
    SfError::new(
        "001006",
        "22023",
        format!("SQL compilation error:\ninvalid parameter '{key}'"),
    )
}

/// `n` with a comma after each three digits.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn max_file_size(key: &str, value: &OptionValue) -> SfResult<u64> {
    let found = as_written(value);
    let size: u64 = found
        .parse()
        .ok()
        .filter(|size| *size > 0)
        .ok_or_else(|| invalid(key, &found))?;
    if size > LARGEST_FILE_SIZE {
        return Err(SfError::new(
            "001031",
            "42601",
            format!(
                "SQL compilation error:\nMax file size limit ({}) for unload command has been \
                 exceeded: {}.",
                grouped(LARGEST_FILE_SIZE),
                grouped(size)
            ),
        ));
    }
    Ok(size.max(SMALLEST_FILE_SIZE))
}

/// The copy options of a `COPY INTO <location>`.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // one for each option
struct CopyOptions<'a> {
    format: Option<&'a OptionValue>,
    header: bool,
    single: bool,
    overwrite: bool,
    detailed: bool,
    query_id: bool,
    max_file_size: Option<u64>,
}

impl<'a> CopyOptions<'a> {
    fn read(options: &'a Options, partitioned: bool) -> SfResult<Self> {
        let mut read = Self::default();
        for (i, (key, value)) in options.iter().enumerate() {
            let same = |(other, _): &&(String, OptionValue)| other.eq_ignore_ascii_case(key);
            if let Some((_, before)) = options[..i].iter().find(same)
                && !as_written(before).eq_ignore_ascii_case(&as_written(value))
            {
                return Err(SfError::new(
                    "002306",
                    "42601",
                    format!("SQL compilation error: conflicting values for copy option '{key}'\n"),
                ));
            }
            match key.to_ascii_uppercase().as_str() {
                "FILE_FORMAT" => read.format = Some(value),
                "HEADER" => read.header = flag(key, value)?,
                "SINGLE" => read.single = flag(key, value)?,
                "OVERWRITE" => read.overwrite = flag(key, value)?,
                "DETAILED_OUTPUT" => read.detailed = flag(key, value)?,
                "INCLUDE_QUERY_ID" => {
                    read.query_id = flag(key, value)?;
                    if partitioned && !read.query_id {
                        return Err(SfError::new(
                            "002338",
                            "22023",
                            "SQL compilation error: Invalid copy option 'INCLUDE_QUERY_ID' with \
                             value 'false' for partitioned copy unload.",
                        ));
                    }
                }
                "MAX_FILE_SIZE" => read.max_file_size = Some(max_file_size(key, value)?),
                "VALIDATION_MODE" | "STORAGE_INTEGRATION" | "CREDENTIALS" | "ENCRYPTION" => {
                    return Err(SfError::not_supported(format!(
                        "the option {key} of COPY INTO <location>"
                    )));
                }
                _ => return Err(unknown(key)),
            }
        }
        for (set, name) in [(read.single, "SINGLE"), (read.overwrite, "OVERWRITE")] {
            if set && partitioned {
                return Err(SfError::new(
                    "002328",
                    "22023",
                    format!(
                        "SQL compilation error: Invalid copy option '{name}' for partitioned \
                         copy unload."
                    ),
                ));
            }
            if set && read.query_id {
                return Err(SfError::new(
                    "001425",
                    "22023",
                    format!(
                        "SQL compilation error:\ninvalid property combination \
                         'INCLUDE_QUERY_ID'='true' and '{name}'='true'"
                    ),
                ));
            }
        }
        Ok(read)
    }
}

/// How a CSV or JSON file is compressed, `AUTO` being gzip.
fn text_compression(key: &str, value: &OptionValue) -> SfResult<Compression> {
    let found = as_written(value);
    Ok(match found.to_ascii_uppercase().as_str() {
        "AUTO" | "GZIP" => Compression::Gzip,
        "ZSTD" => Compression::Zstd,
        "BZ2" => Compression::Bz2,
        "BROTLI" => Compression::Brotli,
        "DEFLATE" => Compression::Deflate,
        "RAW_DEFLATE" => Compression::RawDeflate,
        "NONE" => Compression::None,
        // Recorded.
        "SNAPPY" | "LZO" => {
            return Err(SfError::new(
                "002006",
                "42601",
                format!(
                    "SQL compilation error:\nInvalid compression format {}",
                    found.to_ascii_uppercase()
                ),
            ));
        }
        _ => return Err(invalid(key, &found)),
    })
}

/// The end that a compression gives a file's name (recorded).
fn compressed_ending(compression: Compression) -> &'static str {
    match compression {
        Compression::Auto | Compression::Gzip => ".gz",
        Compression::Zstd => ".zst",
        Compression::Bz2 => ".bz2",
        Compression::Brotli => ".br",
        Compression::Deflate => ".deflate",
        Compression::RawDeflate => ".raw_deflate",
        Compression::None => "",
    }
}

/// Whether a Parquet file is compressed with Snappy.
fn snappy(value: &OptionValue) -> SfResult<bool> {
    let found = as_written(value).to_ascii_uppercase();
    match found.as_str() {
        "AUTO" | "SNAPPY" => Ok(true),
        "NONE" => Ok(false),
        "LZO" => Err(SfError::not_supported("Parquet with COMPRESSION = LZO")),
        _ => Err(SfError::new(
            "002006",
            "42601",
            format!("SQL compilation error:\nInvalid compression format {found}"),
        )),
    }
}

/// The error for an option that files of the type `ty` don't have.
fn not_of_type(option: &str, ty: &str) -> SfError {
    let key = option.to_ascii_uppercase();
    let any = [&CSV_OPTIONS[..], &JSON_OPTIONS, &PARQUET_OPTIONS].concat();
    if any.contains(&key.as_str()) {
        SfError::new(
            "002135",
            "42601",
            format!("SQL compilation error:\nOption {key} is not valid for file format type {ty}."),
        )
    } else {
        unknown(option)
    }
}

/// How files are written, and the end of their names.
#[allow(clippy::too_many_lines)] // One arm for each file type.
fn file_type(options: &Options) -> SfResult<(FileType, String, FileOutput)> {
    let written = options
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("TYPE"))
        .map(|(key, value)| (key.as_str(), as_written(value)));
    let (type_key, ty) = written.unwrap_or(("TYPE", "CSV".to_string()));
    let (known, extension): (&[&str], _) = match ty.to_ascii_uppercase().as_str() {
        "CSV" => (&CSV_OPTIONS, "csv"),
        "JSON" => (&JSON_OPTIONS, "json"),
        "PARQUET" => (&PARQUET_OPTIONS, "parquet"),
        "AVRO" | "ORC" | "XML" => {
            return Err(SfError::new(
                "002330",
                "22023",
                format!("SQL compilation error: Unload not yet implemented for file format '{ty}'"),
            ));
        }
        _ => return Err(invalid(type_key, &ty)),
    };
    let mut extension = extension.to_string();
    // Snappy for Parquet, and for the text formats which compression.
    let mut compressed = true;
    let mut text_compressed = Compression::Gzip;
    let (mut escape, mut escape_unenclosed) = (None, Some('\\'));
    let mut output = FileOutput::default();
    let csv = ty.eq_ignore_ascii_case("CSV");
    // A JSON file's values are in a VARIANT, which the formats of the file
    // format don't change (recorded).
    let json = ty.eq_ignore_ascii_case("JSON");
    let named = |key: &str, value: &OptionValue| match value {
        // Not recorded; it would write nothing for every value.
        OptionValue::Word(found) | OptionValue::Text(found) if found.is_empty() => Err(
            SfError::not_supported(format!("COPY INTO <location> with {key} = ''")),
        ),
        OptionValue::Word(found) | OptionValue::Text(found) => {
            Ok(Some(found.clone()).filter(|f| !f.eq_ignore_ascii_case("AUTO")))
        }
        _ => Err(invalid(key, &as_written(value))),
    };
    // The options that mean the same as for reading.
    let mut shared = Options::new();
    for (i, (written, value)) in options.iter().enumerate() {
        let key = written.to_ascii_uppercase();
        if !known.contains(&key.as_str()) {
            return Err(not_of_type(written, &ty));
        }
        let same = |a: &OptionValue, b: &OptionValue| {
            let (a, b) = (as_written(a), as_written(b));
            a == b || key == "TYPE" && a.eq_ignore_ascii_case(&b)
        };
        let repeated = |(other, before): &(String, OptionValue)| {
            other.eq_ignore_ascii_case(&key) && !same(before, value)
                || key == "SNAPPY_COMPRESSION" && other.eq_ignore_ascii_case("COMPRESSION")
                || key == "COMPRESSION" && other.eq_ignore_ascii_case("SNAPPY_COMPRESSION")
        };
        if options[..i].iter().any(repeated) {
            return Err(SfError::not_supported(format!(
                "a file format with several values for {key}"
            )));
        }
        match key.as_str() {
            "COMPRESSION" if ty.eq_ignore_ascii_case("PARQUET") => {
                compressed = snappy(value)?;
            }
            "COMPRESSION" => text_compressed = text_compression(written, value)?,
            "SNAPPY_COMPRESSION" => compressed = flag(written, value)?,
            "DATE_FORMAT" if csv => output.date = named(written, value)?,
            "TIME_FORMAT" if csv => output.time = named(written, value)?,
            "TIMESTAMP_FORMAT" if csv => output.timestamp = named(written, value)?,
            "DATE_FORMAT" | "TIME_FORMAT" | "TIMESTAMP_FORMAT" if json => {
                named(written, value)?;
            }
            "BINARY_FORMAT" if csv => match as_written(value).to_ascii_uppercase().as_str() {
                "HEX" => output.base64 = false,
                "BASE64" => output.base64 = true,
                other => {
                    return Err(SfError::not_supported(format!(
                        "COPY INTO <location> with BINARY_FORMAT = {other}"
                    )));
                }
            },
            "ESCAPE" => escape = character(written, value)?,
            "ESCAPE_UNENCLOSED_FIELD" => escape_unenclosed = character(written, value)?,
            "FILE_EXTENSION" => {
                // Always in lower case, and `NONE` is one like any other (recorded).
                let found = as_written(value);
                extension = found.strip_prefix('.').unwrap_or(&found).to_lowercase();
                if extension.contains(['/', '\n', '\r']) {
                    return Err(SfError::not_supported(format!(
                        "FILE_EXTENSION = '{found}'"
                    )));
                }
            }
            _ => shared.push((key, value.clone())),
        }
    }
    let mut ending = String::new();
    if !extension.is_empty() {
        ending = format!(".{extension}");
    }
    let file_type = match ty.to_ascii_uppercase().as_str() {
        "JSON" => {
            json_format(&shared)?;
            FileType::Json {
                compression: text_compressed,
            }
        }
        "PARQUET" => {
            parquet_format(&shared)?;
            if compressed {
                ending = format!(".snappy{ending}");
            }
            return Ok((FileType::Parquet { snappy: compressed }, ending, output));
        }
        _ => {
            let read = csv_format(&shared)?;
            if read.record_delimiter != "\n" {
                return Err(SfError::not_supported(
                    "COPY INTO <location> with a RECORD_DELIMITER other than a line feed",
                ));
            }
            let mut delimiter = read.field_delimiter.chars();
            let (Some(field_delimiter), None) = (delimiter.next(), delimiter.next()) else {
                return Err(SfError::not_supported(
                    "COPY INTO <location> with a FIELD_DELIMITER of several characters",
                ));
            };
            FileType::Csv {
                format: CsvFormat {
                    field_delimiter,
                    enclosed_by: read.enclosed_by,
                    escape,
                    escape_unenclosed,
                    null: read.null_if.into_iter().next(),
                    empty_field_as_null: read.empty_field_as_null,
                },
                compression: text_compressed,
            }
        }
    };
    ending.push_str(compressed_ending(text_compressed));
    Ok((file_type, ending, output))
}

/// Where the files go: all in the stage below `directory`, which is empty or
/// ends with `/`.
struct Target {
    directory: String,
    /// How a file's name starts.
    stem: String,
}

impl Target {
    /// For the path of a location. With the query id in the names, and with
    /// partitions, the whole path is a directory.
    fn new(path: &str, query_id: Option<&str>) -> Self {
        if let Some(id) = query_id {
            let slash = if path.is_empty() || path.ends_with('/') {
                ""
            } else {
                "/"
            };
            return Self {
                directory: format!("{path}{slash}"),
                stem: format!("data_{id}"),
            };
        }
        let (directory, stem) = path.split_at(path.rfind('/').map_or(0, |at| at + 1));
        Self {
            directory: directory.to_string(),
            stem: if stem.is_empty() { "data" } else { stem }.to_string(),
        }
    }

    /// Whether a file is in the way: the very one that `SINGLE` writes, or
    /// else any whose path starts like the new ones' (recorded).
    fn exists(&self, stage: &Stage, stages: &StageStore, single: bool) -> SfResult<bool> {
        let start = format!("{}{}", self.directory, self.stem);
        let file = stage.key(&start)?;
        Ok(if single {
            stages.head(&file)?.is_some()
        } else {
            !select(stages, stage, &start, None)?.is_empty()
        })
    }
}

fn already_there(location: &str) -> SfError {
    SfError::new(
        "001030",
        "22000",
        format!(
            "Files already existing at the unload destination: {location}. Use overwrite option \
             to force unloading."
        ),
    )
}

fn too_large_for_one(limit: u64) -> SfError {
    SfError::new(
        "100083",
        "22000",
        format!(
            "Max file size ({limit}) exceeded for unload single file mode. We recommend that you \
             increase the max file size parameter, or disable single-file mode in the unload \
             command and combine the unloaded files into a single file after you download them."
        ),
    )
}

/// The directory for a partition's value: its text, as in a CSV file. NULL is
/// what a CSV file has for NULL (recorded).
fn partition_name(
    value: &Value,
    ty: SfType,
    file_type: &FileType,
    (time_zone, formats): (&str, &SessionFormats),
) -> SfResult<String> {
    let name = match (files::text(value, ty, time_zone, formats)?, file_type) {
        (Some(text), FileType::Csv { format, .. }) => format.partition(text, ty),
        (Some(text), _) => text,
        (None, FileType::Csv { format, .. }) => format.null.clone().unwrap_or_default(),
        (None, _) => String::new(),
    };
    Ok(if name.is_empty() {
        NULL_PARTITION.to_string()
    } else {
        name
    })
}

/// A file with its place.
struct Named {
    partition: Option<String>,
    /// Its path below the location's directory.
    name: String,
    key: String,
    written: Written,
}

/// A partition with its rows.
type Partition<'a> = (String, Vec<&'a [Value]>);

/// The rows of each partition, in the order in which these are first met.
/// The partition is the value after the `width` columns that are written.
fn partitions(
    rows: &[Vec<Value>],
    width: usize,
    name: impl Fn(&Value) -> SfResult<String>,
) -> SfResult<Vec<Partition<'_>>> {
    let mut found: Vec<Partition<'_>> = Vec::new();
    let mut places: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let partition = name(row.get(width).unwrap_or(&Value::Null))?;
        let at = *places.entry(partition).or_insert_with_key(|partition| {
            found.push((partition.clone(), Vec::new()));
            found.len() - 1
        });
        found[at].1.push(&row[..width]);
    }
    Ok(found)
}

/// The columns of the result.
fn result_columns(detailed: bool, partitioned: bool) -> Vec<Column> {
    let name = SfType::Varchar {
        length: 134_217_728,
    };
    let count = |precision| SfType::Number {
        precision,
        scale: 0,
    };
    if !detailed {
        return ["rows_unloaded", "input_bytes", "output_bytes"]
            .map(|name| column(name, count(31)))
            .into();
    }
    let mut columns = Vec::new();
    if partitioned {
        columns.push(column("PARTITION_NAME", name));
    }
    columns.push(column("FILE_NAME", name));
    columns.extend(["FILE_SIZE", "ROW_COUNT"].map(|name| Column {
        nullable: false,
        ..column(name, count(18))
    }));
    columns
}

fn result_rows(files: &[Named], detailed: bool) -> Vec<Vec<Value>> {
    let size = |file: &Named| u64::try_from(file.written.bytes.len()).unwrap_or(u64::MAX);
    if !detailed {
        return vec![vec![
            number(files.iter().map(|f| f.written.rows).sum()),
            number(files.iter().map(|f| f.written.input_bytes).sum()),
            number(files.iter().map(size).sum()),
        ]];
    }
    files
        .iter()
        .map(|file| {
            let mut row: Vec<_> = file.partition.iter().map(text).collect();
            row.extend([
                text(&file.name),
                number(size(file)),
                number(file.written.rows),
            ]);
            row
        })
        .collect()
}

impl CatalogExec<'_> {
    /// The options of the file format of an unload, as written: the
    /// statement's, or else those of the named format or the stage.
    fn unload_format(&self, written: Option<&OptionValue>, stage: &Stage) -> SfResult<Options> {
        let Some(OptionValue::Options(options)) = written else {
            return self.format_of(written, stage);
        };
        if !options
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("FORMAT_NAME"))
        {
            return Ok(options.clone());
        }
        let upper = options
            .iter()
            .map(|(key, value)| (key.to_ascii_uppercase(), value.clone()))
            .collect();
        self.format_of(Some(&OptionValue::Options(upper)), stage)
    }

    /// The rows of `result` as files, in memory. The last column of a
    /// partitioned unload is the partition. `key` gives the key of a file for
    /// its name, which starts with `stem`.
    fn write_files(
        &self,
        result: &Output,
        partitioned: bool,
        options: &CopyOptions<'_>,
        (file_type, ending, output): (&FileType, &str, &FileOutput),
        key: impl Fn(&str) -> SfResult<String>,
        stem: &str,
    ) -> SfResult<Vec<Named>> {
        let time_zone = crate::time_zone(self.session_parameters);
        let formats = crate::formats(self.session_parameters);
        let column_formats = formats.for_file(output);
        let width = result.columns.len() - usize::from(partitioned);
        let (columns, partition) = result.columns.split_at(width);
        let columns: Vec<_> = columns
            .iter()
            .map(|c| UnloadColumn {
                name: &c.name,
                ty: c.ty,
                nullable: c.nullable,
            })
            .collect();
        let limit = options.max_file_size.unwrap_or(DEFAULT_FILE_SIZE);
        let unloading = Unloading {
            columns: &columns,
            file_type,
            header: options.header,
            max_file_size: limit,
            time_zone: &time_zone,
            formats: &formats,
            column_formats: &column_formats,
            base64: output.base64,
        };
        let groups = match partition {
            [column] => partitions(&result.rows, width, |value| {
                partition_name(value, column.ty, file_type, (&time_zone, &formats))
            })?,
            _ => Vec::new(),
        };
        let mut named = Vec::new();
        if groups.is_empty() {
            // Without rows too: the columns may not fit the type of file.
            let rows: Vec<&[Value]> = result.rows.iter().map(Vec::as_slice).collect();
            let files = unloading.files(&rows)?;
            if options.single && files.len() > 1 {
                return Err(too_large_for_one(limit));
            }
            for (i, written) in files.into_iter().enumerate() {
                let name = if options.single {
                    stem.to_string()
                } else {
                    format!("{stem}_0_0_{i}{ending}")
                };
                named.push(Named {
                    partition: None,
                    key: key(&name)?,
                    name,
                    written,
                });
            }
        }
        for (at, (partition, rows)) in groups.into_iter().enumerate() {
            for (i, written) in unloading.files(&rows)?.into_iter().enumerate() {
                // Where Snowflake has a thread's number, the partition's: a GET
                // puts the files of all directories into one.
                let name = format!("{partition}/{stem}_0_{at}_{i}{ending}");
                named.push(Named {
                    partition: Some(partition.clone()),
                    key: key(&name)?,
                    name,
                    written,
                });
            }
        }
        Ok(named)
    }

    fn unload(
        &self,
        unload: Unload,
        (user, stages): (&str, &StageStore),
        mode: Mode,
        query_id: &str,
    ) -> SfResult<Output> {
        let stage = self.stage(&unload.location, user, "COPY INTO")?;
        let has_copy_options = |o: &CatalogObject| o.properties.contains_key("COPY_OPTIONS");
        if stage.object.as_ref().is_some_and(has_copy_options) {
            return Err(SfError::not_supported(
                "COPY to a stage that has COPY_OPTIONS",
            ));
        }
        let partitioned = unload.partitioned;
        let options = CopyOptions::read(&unload.options, partitioned)?;
        let (file_type, ending, output) = file_type(&self.unload_format(options.format, &stage)?)?;
        let columns = result_columns(options.detailed, partitioned);
        if mode == Mode::Describe {
            self.describe_query(&unload.query)?;
            return Ok(Output {
                columns,
                rows: Vec::new(),
                scan: None,
            });
        }

        let id = (options.query_id || partitioned).then_some(query_id);
        let target = Target::new(&unload.location.path, id);
        // Names with a query id are new ones.
        if !options.overwrite && id.is_none() && target.exists(&stage, stages, options.single)? {
            return Err(already_there(&unload.written));
        }

        let result = self.run_query(unload.query)?;
        let named = self.write_files(
            &result,
            partitioned,
            &options,
            (&file_type, &ending, &output),
            |name| stage.key(&format!("{}{name}", target.directory)),
            &target.stem,
        )?;
        let rows = result_rows(&named, options.detailed);
        let mut stored: Vec<String> = Vec::with_capacity(named.len());
        // Files of a stage are not undone, so from here on it is too late to cancel.
        snowmock_core::cancel::commit()?;
        let mut done = Ok(());
        for file in named {
            // The key that fails is left alone: a file that it was to replace
            // can still be there.
            done = stages
                .put(&file.key, file.written.bytes, None, self.now)
                .map(drop);
            if done.is_err() {
                break;
            }
            stored.push(file.key);
        }
        // The files are not in the store of the offsets. A server that stops
        // here gives the rows again.
        let done = done.and_then(|()| self.consuming(&[], false, || Ok(true)));
        if let Err(e) = done {
            for key in &stored {
                // The first error is the one to report.
                let _ = stages.remove(key);
            }
            return Err(e);
        }
        Ok(Output {
            columns,
            rows,
            scan: result.scan,
        })
    }
}

/// Whether every bind in `value` was sent.
fn is_given(value: &OptionValue, binds: &BTreeMap<usize, Bind>) -> bool {
    match value {
        OptionValue::Bind(position) => binds.contains_key(position),
        OptionValue::Options(inner) => inner.iter().all(|(_, value)| is_given(value, binds)),
        _ => true,
    }
}

/// Runs or describes a `COPY INTO <location>`. Apart from [`super::run`],
/// because the names of its files can have the statement's query id.
pub(crate) fn run(
    exec: &mut CatalogExec<'_>,
    compiled: Compiled,
    around: (&str, &StageStore, Transacting<'_>),
    mode: Mode,
    query_id: &str,
) -> SfResult<(Output, Option<Transfer>)> {
    let (user, stages, txn) = around;
    if mode == Mode::Execute && matches!(compiled, Compiled::Unload(_)) {
        transaction(exec, &compiled, txn)?;
    }
    let Compiled::Unload(mut unload) = compiled else {
        return Err(SfError::internal("not a COPY INTO <location>"));
    };
    if mode == Mode::Describe {
        // A describe-only request may lack binds. Their options are left out,
        // and a file format with one, which may be its type, counts as given
        // but isn't looked into.
        for (key, value) in &mut unload.options {
            if key.eq_ignore_ascii_case("FILE_FORMAT") && !is_given(value, exec.binds) {
                *value = OptionValue::Options(Vec::new());
            }
        }
        unload
            .options
            .retain(|(_, value)| is_given(value, exec.binds));
    }
    refuse_bound_format(&unload.options)?;
    unload.options = bound(std::mem::take(&mut unload.options), exec.binds)?;
    let output = exec.unload(*unload, (user, stages), mode, query_id)?;
    Ok((output, None))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_core::{Timestamp, VirtualClock};

    use super::*;
    use crate::{Credentials, QueryOutcome, RequestedContext, Service, StatementKind};

    struct Fixture {
        svc: Service,
        token: String,
    }

    impl Fixture {
        /// A session in `DB.PUBLIC` with the stage `S`, whose format is CSV
        /// without compression, and the table `T`.
        fn new() -> Self {
            let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_178_400_000_000));
            Self::of(Service::new(Arc::new(clock)))
        }

        fn of(svc: Service) -> Self {
            let credentials = Credentials {
                account: None,
                user: Some("tester".into()),
            };
            let token = svc
                .login(&credentials, &RequestedContext::default())
                .unwrap()
                .session_token;
            let fixture = Self { svc, token };
            for sql in [
                "create database db",
                "create table t (id number, name varchar)",
                "insert into t values (1, 'a'), (2, null)",
                "create stage s file_format = (type = csv compression = none)",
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

        fn error(&self, sql: &str) -> (String, String, String) {
            let e = self.svc.execute(&self.token, sql).unwrap_err().error;
            (e.code, e.sqlstate, e.message)
        }

        /// The rows as texts.
        fn texts(&self, sql: &str) -> Vec<Vec<String>> {
            let shown = |v| match v {
                Value::Text(t) => t,
                Value::Null => "NULL".to_string(),
                Value::Number { unscaled, .. } => unscaled.to_string(),
                other => format!("{other:?}"),
            };
            let rows = self.run(sql).rows.into_iter();
            rows.map(|row| row.into_iter().map(shown).collect())
                .collect()
        }

        /// The names that `LIST` has below `location`.
        fn list(&self, location: &str) -> Vec<String> {
            let rows = self.texts(&format!("LIST {location}")).into_iter();
            rows.map(|mut row| row.swap_remove(0)).collect()
        }

        /// The content of the one file below `location`.
        fn content(&self, location: &str) -> Vec<u8> {
            let out = self.run(&format!("GET {location} file:///tmp"));
            let Some(Transfer::Download(files)) = out.transfer else {
                panic!("{location}: no files");
            };
            assert_eq!(files.files.len(), 1, "{:?}", files.files);
            let key = format!("{}/{}", files.location, files.files[0]);
            self.svc.stage_read(&key).unwrap().unwrap().1
        }

        fn text(&self, location: &str) -> String {
            String::from_utf8(self.content(location)).unwrap()
        }
    }

    #[test]
    fn an_unload_writes_its_columns_in_the_formats_of_the_file_format() {
        let f = Fixture::new();
        f.run("create table d (d date, tm time, ntz timestamp_ntz, b binary, v variant)");
        f.run(
            "insert into d select '2026-03-04', '05:06:07', '2026-03-04 05:06:07', \
             to_binary('414243', 'HEX'), to_variant('2026-03-04'::date)",
        );
        // Recorded 2026-12-27: a VARIANT keeps its own.
        f.run(
            "COPY INTO @s/x FROM d SINGLE = TRUE FILE_FORMAT = (TYPE = CSV COMPRESSION = NONE \
             DATE_FORMAT = 'DD/MM/YYYY' TIME_FORMAT = 'HH24-MI' \
             TIMESTAMP_FORMAT = 'YYYY.MM.DD HH24:MI TZH' BINARY_FORMAT = BASE64)",
        );
        let read = f.run("SELECT $1, $2, $3, $4, $5 FROM @s/x");
        let read = format!("{read:?}");
        for value in [
            "04/03/2026",
            "05-06",
            "2026.03.04 05:06 Z",
            "QUJD",
            "2026-03-04",
        ] {
            assert!(read.contains(value), "{value}: {read}");
        }
        // The session's format for bytes doesn't count for a column.
        f.run("alter session set binary_output_format = 'BASE64'");
        f.run("COPY INTO @s/y FROM (SELECT b FROM d) SINGLE = TRUE FILE_FORMAT = (COMPRESSION = NONE)");
        let read = format!("{:?}", f.run("SELECT $1 FROM @s/y"));
        assert!(read.contains("414243"), "{read}");
        let e = f.error("COPY INTO @s/z FROM d FILE_FORMAT = (DATE_FORMAT = '')");
        assert_eq!(e.0, "SNOWMOCK-0001");
    }

    #[test]
    fn an_unload_compresses_as_it_is_told_and_names_the_file_after_it() {
        let f = Fixture::new();
        for (compression, ending) in [
            ("ZSTD", ".csv.zst"),
            ("BZ2", ".csv.bz2"),
            ("BROTLI", ".csv.br"),
            ("DEFLATE", ".csv.deflate"),
            ("RAW_DEFLATE", ".csv.raw_deflate"),
        ] {
            f.run(&format!(
                "COPY INTO @s/{compression}/ FROM (SELECT 1, 'a') \
                 FILE_FORMAT = (COMPRESSION = {compression})"
            ));
            // Read back, with the compression named.
            let rows = f.run(&format!("LIST @s/{compression}/"));
            assert!(
                format!("{rows:?}").contains(ending),
                "{compression}: {rows:?}"
            );
            f.run(&format!(
                "CREATE OR REPLACE FILE FORMAT ff TYPE = CSV COMPRESSION = {compression}"
            ));
            let read = f.run(&format!(
                "SELECT $2 FROM @s/{compression}/ (FILE_FORMAT => ff)"
            ));
            assert!(
                format!("{read:?}").contains("\"a\""),
                "{compression}: {read:?}"
            );
        }
        for compression in ["LZO", "SNAPPY"] {
            let e = f.error(&format!(
                "COPY INTO @s/x/ FROM (SELECT 1) FILE_FORMAT = (COMPRESSION = {compression})"
            ));
            assert_eq!(e.0, "002006", "{compression}");
        }
    }

    #[test]
    fn a_table_goes_to_a_file_and_back() {
        let f = Fixture::new();
        let out = f.run("COPY INTO @s/u4/p FROM t FILE_FORMAT = (TYPE = CSV)");
        assert_eq!(out.kind, StatementKind::Unload);
        let columns: Vec<_> = out.columns.iter().map(|c| (&*c.name, c.ty)).collect();
        let count = SfType::Number {
            precision: 31,
            scale: 0,
        };
        assert_eq!(
            columns,
            [
                ("rows_unloaded", count),
                ("input_bytes", count),
                ("output_bytes", count)
            ]
        );
        // `1,a` and `2,\\N`, each with a line feed.
        assert_eq!(out.rows[0][..2], [number(2), number(10)]);
        assert_eq!(f.list("@s"), ["s/u4/p_0_0_0.csv.gz"]);
        f.run("create table back (id number, name varchar)");
        let loaded = f.texts("COPY INTO back FROM @s FILE_FORMAT = (TYPE = CSV)");
        assert_eq!(loaded[0][..4], ["s/u4/p_0_0_0.csv.gz", "LOADED", "2", "2"]);
        assert_eq!(
            f.texts("select id, name from back order by id"),
            [["1", "a"], ["2", "NULL"]]
        );
    }

    #[test]
    fn values_come_back_as_they_were() {
        let f = Fixture::new();
        f.run("create table a (x varchar, y varchar, z varchar)");
        f.run(
            "insert into a values ('a,b\\nc\\\\d', '\\\\,', 'x\\\\'), ('\"q\"', null, 'r\\\\\\ns')",
        );
        let rows = f.texts("select x, y, z from a order by x");
        for (i, format) in [
            "TYPE = CSV",
            "TYPE = CSV FIELD_OPTIONALLY_ENCLOSED_BY = '\"'",
            "TYPE = CSV FIELD_DELIMITER = '|' COMPRESSION = NONE",
        ]
        .iter()
        .enumerate()
        {
            f.run(&format!(
                "COPY INTO @s/{i}/ FROM a FILE_FORMAT = ({format})"
            ));
            f.run("truncate table a");
            f.run(&format!(
                "COPY INTO a FROM @s/{i}/ FILE_FORMAT = ({format})"
            ));
            assert_eq!(
                f.texts("select x, y, z from a order by x"),
                rows,
                "{format}"
            );
        }
    }

    #[test]
    fn names_of_files() {
        // Recorded 2026-12-25.
        let f = Fixture::new();
        for (to, options, name) in [
            ("@s", "", "s/data_0_0_0.csv"),
            ("@s/u9", "", "s/u9_0_0_0.csv"),
            ("@s/d/", "", "s/d/data_0_0_0.csv"),
            ("@s/d1/", "SINGLE = TRUE", "s/d1/data"),
            (
                "@s/w7.csv.gz",
                "FILE_FORMAT = (TYPE = CSV)",
                "s/w7.csv.gz_0_0_0.csv.gz",
            ),
            ("@s/w8.csv", "SINGLE = TRUE", "s/w8.csv"),
            (
                "@s/x3",
                "FILE_FORMAT = (FILE_EXTENSION = '.txt')",
                "s/x3_0_0_0.txt.gz",
            ),
            (
                "@s/x6",
                "FILE_FORMAT = (FILE_EXTENSION = '')",
                "s/x6_0_0_0.gz",
            ),
            (
                "@s/q",
                "FILE_FORMAT = (TYPE = PARQUET)",
                "s/q_0_0_0.snappy.parquet",
            ),
            (
                "@s/qn",
                "FILE_FORMAT = (TYPE = PARQUET COMPRESSION = NONE)",
                "s/qn_0_0_0.parquet",
            ),
            ("@~/m", "", "m_0_0_0.csv.gz"),
            (
                "@%t",
                "FILE_FORMAT = (COMPRESSION = NONE)",
                "data_0_0_0.csv",
            ),
            ("'@%t/a b'", "", "a b_0_0_0.csv.gz"),
        ] {
            f.run(&format!("COPY INTO {to} FROM t {options}"));
            let stage = to.trim_matches('\'').split('/').next().unwrap();
            assert!(f.list(stage).contains(&name.to_string()), "{to} {options}");
        }
        let out = f.run("COPY INTO @s/w6 FROM t INCLUDE_QUERY_ID = TRUE DETAILED_OUTPUT = TRUE");
        let name = format!("data_{}_0_0_0.csv", out.query_id);
        assert_eq!(out.rows[0], [text(&name), number(10), number(2)]);
        assert_eq!(f.list("@s/w6"), [format!("s/w6/{name}")]);
    }

    #[test]
    fn files_that_exist() {
        // Recorded 2026-12-25.
        let f = Fixture::new();
        f.run("COPY INTO @s/abx.csv FROM (SELECT 1) SINGLE = TRUE");
        let exists = |at: &str| {
            (
                "001030".to_string(),
                "22000".to_string(),
                format!(
                    "Files already existing at the unload destination: {at}. Use overwrite \
                     option to force unloading."
                ),
            )
        };
        assert_eq!(f.error("COPY INTO @s/ab FROM t"), exists("@s/ab"));
        assert_eq!(
            f.error("COPY INTO @db.public.s/abx.csv FROM t SINGLE = TRUE"),
            exists("@db.public.s/abx.csv")
        );
        // Also when there would be nothing to write.
        assert_eq!(
            f.error("COPY INTO @s/ab FROM (SELECT 1 a WHERE false)"),
            exists("@s/ab")
        );
        f.run("COPY INTO @s/abx FROM (SELECT 1) SINGLE = TRUE");
        f.run("COPY INTO @s/abx.csv FROM (SELECT 2) INCLUDE_QUERY_ID = TRUE");
        f.run("COPY INTO @s/abx FROM (SELECT 3) SINGLE = TRUE OVERWRITE = TRUE");
        assert_eq!(f.list("@s").len(), 3);
        // Other files stay as they are.
        f.run("COPY INTO @s/ab FROM (SELECT 4) OVERWRITE = TRUE");
        assert_eq!(f.list("@s").len(), 4);
        assert_eq!(f.text("@s/ab_"), "4\n");
    }

    #[test]
    fn partitions_are_directories() {
        // Recorded 2026-12-25, but for the numbers of the files.
        let f = Fixture::new();
        let rows = "(SELECT 1 a, 'x' p UNION ALL SELECT 2, 'y' UNION ALL SELECT 3, NULL \
                     UNION ALL SELECT 4, 'x' ORDER BY 1)";
        let out = f.run(&format!(
            "COPY INTO @s/part FROM {rows} PARTITION BY ('k=' || p) HEADER = TRUE \
             DETAILED_OUTPUT = TRUE"
        ));
        let id = &out.query_id;
        let names: Vec<_> = out.columns.iter().map(|c| &*c.name).collect();
        assert_eq!(
            names,
            ["PARTITION_NAME", "FILE_NAME", "FILE_SIZE", "ROW_COUNT"]
        );
        assert_eq!(out.rows.len(), 3);
        // Each partition has a number of its own, in no order to rely on.
        let mut numbers = Vec::new();
        for (name, p) in f.list("@s").iter().zip(["\\N", "k=x", "k=y"]) {
            let rest = name.strip_prefix(&format!("s/part/{p}/data_{id}_0_"));
            numbers.push(rest.unwrap().strip_suffix("_0.csv").unwrap().to_string());
        }
        numbers.sort();
        assert_eq!(numbers, ["0", "1", "2"]);
        let mut lines: Vec<_> = f.text("@s/part/k=x/").lines().map(String::from).collect();
        // The order of rows is not kept.
        lines[1..].sort();
        assert_eq!(lines, ["A,P", "1,x", "4,x"]);
        assert_eq!(f.text("@s/part/\\N/"), "A,P\n3,\\\\N\n");

        for (i, (value, format, name)) in [
            ("1.50::number(5,2)", "TYPE = CSV", "1.50"),
            ("0.1::float", "TYPE = CSV", "0.1"),
            ("'2020-01-02'::date", "TYPE = CSV", "2020-01-02"),
            ("true", "TYPE = CSV", "true"),
            ("null::varchar", "TYPE = CSV NULL_IF = ()", "__NULL__"),
            ("null::varchar", "TYPE = CSV NULL_IF = ('q,r', 's')", "q,r"),
            ("null::varchar", "TYPE = PARQUET", "__NULL__"),
            ("'a\"b,c'", "TYPE = CSV", "a\"b,c"),
            (
                "'a\"b,c'",
                "TYPE = CSV FIELD_OPTIONALLY_ENCLOSED_BY = '\"'",
                "a\"\"b,c",
            ),
            (
                "'a\"b\\\\c'",
                "TYPE = CSV FIELD_OPTIONALLY_ENCLOSED_BY = '\"' ESCAPE = '\\\\'",
                "a\\\"b\\\\c",
            ),
            // The text of a VARIANT is JSON.
            ("parse_json('\"US\"')", "TYPE = JSON", "\"US\""),
            ("parse_json('null')", "TYPE = JSON", "null"),
            (
                "''",
                "TYPE = CSV FIELD_OPTIONALLY_ENCLOSED_BY = '\"'",
                "__NULL__",
            ),
        ]
        .iter()
        .enumerate()
        {
            f.run(&format!(
                "COPY INTO @s/p{i}/ FROM (SELECT {value} p) PARTITION BY p \
                 FILE_FORMAT = ({format})"
            ));
            let listed = f.list(&format!("@s/p{i}/"));
            assert!(
                listed[0].starts_with(&format!("s/p{i}/{name}/data_")),
                "{listed:?}"
            );
        }
        // A directory is the value as it is (recorded).
        for p in ["../z", "a/", "a//b"] {
            let sql = format!("COPY INTO @s/odd/ FROM (SELECT '{p}' p) PARTITION BY (p)");
            f.run(&sql);
            let listed = f.list(&format!("@s/odd/{p}/data_"));
            assert_eq!(listed.len(), 1, "{p}: {listed:?}");
        }
    }

    #[test]
    fn nothing_to_write() {
        let f = Fixture::new();
        for options in [
            "",
            "HEADER = TRUE",
            "SINGLE = TRUE",
            "FILE_FORMAT = (TYPE = PARQUET)",
        ] {
            let sql = format!("COPY INTO @s/n FROM (SELECT 1 a WHERE false) {options}");
            assert_eq!(f.texts(&sql), [["0", "0", "0"]], "{options}");
        }
        let sql = "COPY INTO @s FROM (SELECT 1 a WHERE false) PARTITION BY (a) \
                   DETAILED_OUTPUT = TRUE";
        assert_eq!(f.texts(sql), Vec::<Vec<String>>::new());
        assert_eq!(f.list("@s"), Vec::<String>::new());
    }

    #[test]
    fn headers_and_json() {
        // Recorded 2026-12-25.
        let f = Fixture::new();
        let names = "(SELECT 1 \"a,b\", 2 \"c\"\"d\", 3 \"low\", 4)";
        f.run(&format!("COPY INTO @s/1 FROM {names} HEADER = TRUE"));
        assert_eq!(f.text("@s/1"), "a,b,c\"d,low,4\n1,2,3,4\n");
        f.run(&format!(
            "COPY INTO @s/2 FROM {names} HEADER = TRUE FILE_FORMAT = (COMPRESSION = NONE \
             FIELD_OPTIONALLY_ENCLOSED_BY = '\"')"
        ));
        assert_eq!(f.text("@s/2"), "\"a,b\",\"c\"d\",\"low\",\"4\"\n1,2,3,4\n");
        f.run(
            "COPY INTO @s/3 FROM (SELECT PARSE_JSON('{\"b\":1,\"a\":[1,null]}') x) \
             HEADER = TRUE FILE_FORMAT = (TYPE = JSON COMPRESSION = NONE)",
        );
        assert_eq!(f.text("@s/3"), "\"X\"\n{\"a\":[1,null],\"b\":1}\n");
        f.run("COPY INTO @s/4 FROM (SELECT ARRAY_CONSTRUCT(1, NULL)) FILE_FORMAT = (TYPE = JSON COMPRESSION = NONE)");
        assert_eq!(f.text("@s/4"), "[1,undefined]\n");
        let json = f.error("COPY INTO @s/5 FROM t FILE_FORMAT = (TYPE = JSON)");
        assert_eq!((&*json.0, &*json.1), ("000002", "0A000"));
        assert_eq!(
            json.2,
            "Unsupported feature 'unloading of more than one column or non-json values'."
        );
    }

    #[test]
    fn parquet_comes_back_with_its_types() {
        let f = Fixture::new();
        let ty = "(n number(9,0) not null, d number(10,2), f float, v varchar, b boolean, \
                  dt date, t time, ts timestamp_ntz, bi binary)";
        f.run(&format!("create table ty {ty}"));
        f.run(
            "insert into ty select 1, 3.45, 0.1, 'a', true, '2020-01-02', '03:04:05.678901234', \
             '2020-01-02 03:04:05.123456789', 'AB'::binary",
        );
        f.run("COPY INTO @s/pt/ FROM ty FILE_FORMAT = (TYPE = PARQUET) HEADER = TRUE");
        f.run("create file format pq type = parquet binary_as_text = false");
        // Names, types and NULLs as recorded 2026-12-25.
        let columns =
            f.run("SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s/pt/', FILE_FORMAT => 'pq'))");
        let found: Vec<_> = columns.rows.iter().map(|r| r[..3].to_vec()).collect();
        let expected = [
            ("N", "NUMBER(9, 0)", false),
            ("D", "NUMBER(10, 2)", true),
            ("F", "REAL", true),
            ("V", "TEXT", true),
            ("B", "BOOLEAN", true),
            ("DT", "DATE", true),
            ("T", "TIME", true),
            ("TS", "TIMESTAMP_NTZ", true),
            ("BI", "BINARY", true),
        ]
        .map(|(name, ty, nullable)| vec![text(name), text(ty), Value::Boolean(nullable)]);
        assert_eq!(found, expected);
        f.run(&format!("create table back {ty}"));
        f.run(
            "COPY INTO back FROM @s/pt/ FILE_FORMAT = (FORMAT_NAME = pq) \
             MATCH_BY_COLUMN_NAME = CASE_SENSITIVE",
        );
        let back = f.run("select * from back").rows;
        let before = f.run("select * from ty").rows;
        // A `FLOAT` comes back with 32 bits (recorded 2026-12-26).
        assert_eq!(back[0][2], Value::Float(f64::from(0.1_f32)));
        assert_eq!(back[0][..2], before[0][..2]);
        assert_eq!(back[0][3..6], before[0][3..6]);
        assert_eq!(back[0][8], before[0][8]);
        // Times keep milliseconds.
        assert_eq!(back[0][6], Value::Time(11_045_678_000_000));
        assert_eq!(back[0][7], Value::TimestampNtz(1_577_934_245_123_000_000));
        f.run("COPY INTO @s/c FROM (SELECT 1 a, PARSE_JSON('{\"a\": 1}') v) FILE_FORMAT = (TYPE = PARQUET)");
        f.run("create table c (a number, v varchar)");
        f.run("COPY INTO c FROM (SELECT $1:\"_COL_0\", $1:\"_COL_1\" FROM @s/c) FILE_FORMAT = (TYPE = PARQUET)");
        assert_eq!(f.texts("select a, v from c"), [["1", "{\"a\":1}"]]);
    }

    /// Snowflake writes a time and a timestamp with the older annotation only,
    /// and reads them back without `USE_LOGICAL_TYPE` (recorded 2026-12-26).
    #[test]
    fn an_unloaded_time_and_timestamp_are_read_back() {
        let f = Fixture::new();
        f.run("create file format pq type = parquet");
        f.run("create file format logical type = parquet use_logical_type = true");
        f.run(
            "COPY INTO @s/t FROM (SELECT '2026-01-02 03:04:05.123'::TIMESTAMP_NTZ h, \
             '03:04:05.123'::TIME i) FILE_FORMAT = (TYPE = PARQUET) HEADER = TRUE",
        );
        let values = "select typeof($1:H), $1:H::varchar, typeof($1:I), $1:I::varchar \
                      from @s/t (file_format => 'pq')";
        assert_eq!(
            f.texts(values),
            [[
                "TIMESTAMP_NTZ",
                "2026-01-02 03:04:05.123",
                "TIME",
                "03:04:05"
            ]]
        );
        let load = |ty: &str, options: &str| {
            f.run(&format!("create or replace table back (h {ty})"));
            f.run(&format!(
                "copy into back from @s/t file_format = (type = parquet {options}) \
                 match_by_column_name = case_insensitive force = true"
            ));
            f.texts("select h::varchar from back").concat().concat()
        };
        assert_eq!(load("timestamp_ntz", ""), "2026-01-02 03:04:05.123");
        // The wall clock, not the instant.
        assert_eq!(load("timestamp_ltz", ""), "2026-01-02 03:04:05.123 -0800");
        assert_eq!(load("varchar", ""), "2026-01-02 03:04:05.123");
        let logical = load("timestamp_ntz", "use_logical_type = true");
        assert_eq!(logical, "2026-01-01 19:04:05.123");
        let infer = |format: &str| {
            let sql = format!(
                "SELECT COLUMN_NAME, TYPE FROM TABLE(INFER_SCHEMA(LOCATION => '@s/t', \
                 FILE_FORMAT => '{format}'))"
            );
            f.texts(&sql)
        };
        assert_eq!(infer("pq"), [["H", "TIMESTAMP_NTZ"], ["I", "TIME"]]);
        assert_eq!(infer("logical"), [["H", "TIMESTAMP_LTZ"], ["I", "TIME"]]);
    }

    #[test]
    fn sizes() {
        let f = Fixture::new();
        f.run("create table big (v varchar)");
        let rows = vec![format!("('{}')", "x".repeat(999)); 2000].join(",");
        f.run(&format!("insert into big values {rows}"));
        let out = f.texts("COPY INTO @s/a FROM big MAX_FILE_SIZE = 10 DETAILED_OUTPUT = TRUE");
        // Not less than 1 MiB; full with the row that passes it.
        assert_eq!(
            out,
            [
                ["a_0_0_0.csv", "1049000", "1049"],
                ["a_0_0_1.csv", "951000", "951"]
            ]
        );
        let id = f.run("COPY INTO @s/p/ FROM big PARTITION BY ('q') MAX_FILE_SIZE = 10");
        let id = id.query_id;
        assert_eq!(
            f.list("@s/p/"),
            [0, 1].map(|i| format!("s/p/q/data_{id}_0_0_{i}.csv"))
        );
        let e = f.error("COPY INTO @s/b FROM big MAX_FILE_SIZE = 10 SINGLE = TRUE");
        assert_eq!((&*e.0, &*e.1), ("100083", "22000"));
        assert!(
            e.2.starts_with("Max file size (1048576) exceeded"),
            "{}",
            e.2
        );
        assert_eq!(f.list("@s/b"), Vec::<String>::new());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn options_that_are_wrong() {
        // Recorded 2026-12-25.
        let f = Fixture::new();
        let sql = "SQL compilation error:";
        for (options, code, state, message) in [
            (
                "MAX_FILE_SIZE=0",
                "001008",
                "22023",
                format!("{sql}\ninvalid value [0] for parameter 'MAX_FILE_SIZE'"),
            ),
            (
                "MAX_FILE_SIZE=abc",
                "001008",
                "22023",
                format!("{sql}\ninvalid value [abc] for parameter 'MAX_FILE_SIZE'"),
            ),
            (
                "MAX_FILE_SIZE=6000000000",
                "001031",
                "42601",
                format!(
                    "{sql}\nMax file size limit (5,368,709,120) for unload command has been exceeded: 6,000,000,000."
                ),
            ),
            (
                "HEADER=maybe",
                "001008",
                "22023",
                format!("{sql}\ninvalid value [maybe] for parameter 'HEADER'"),
            ),
            (
                "force=true",
                "001006",
                "22023",
                format!("{sql}\ninvalid parameter 'force'"),
            ),
            (
                "header=true header=false",
                "002306",
                "42601",
                format!("{sql} conflicting values for copy option 'header'\n"),
            ),
            (
                "include_query_id=true single=true",
                "001425",
                "22023",
                format!(
                    "{sql}\ninvalid property combination 'INCLUDE_QUERY_ID'='true' and 'SINGLE'='true'"
                ),
            ),
            (
                "include_query_id=true overwrite=true",
                "001425",
                "22023",
                format!(
                    "{sql}\ninvalid property combination 'INCLUDE_QUERY_ID'='true' and 'OVERWRITE'='true'"
                ),
            ),
            (
                "partition by (id) single=true",
                "002328",
                "22023",
                format!("{sql} Invalid copy option 'SINGLE' for partitioned copy unload."),
            ),
            (
                "partition by (id) overwrite=true",
                "002328",
                "22023",
                format!("{sql} Invalid copy option 'OVERWRITE' for partitioned copy unload."),
            ),
            (
                "partition by (id) include_query_id=false",
                "002338",
                "22023",
                format!(
                    "{sql} Invalid copy option 'INCLUDE_QUERY_ID' with value 'false' for partitioned copy unload."
                ),
            ),
            (
                "file_format=(type=XML)",
                "002330",
                "22023",
                format!("{sql} Unload not yet implemented for file format 'XML'"),
            ),
            (
                "file_format=(type=foo)",
                "001008",
                "22023",
                format!("{sql}\ninvalid value [foo] for parameter 'type'"),
            ),
            (
                "file_format=(compression=foo)",
                "001008",
                "22023",
                format!("{sql}\ninvalid value [foo] for parameter 'compression'"),
            ),
            (
                "file_format=(foo=true)",
                "001006",
                "22023",
                format!("{sql}\ninvalid parameter 'foo'"),
            ),
            (
                "file_format=(type=json field_delimiter='|')",
                "002135",
                "42601",
                format!("{sql}\nOption FIELD_DELIMITER is not valid for file format type json."),
            ),
            (
                "file_format=(type=csv compression=none snappy_compression=true)",
                "002135",
                "42601",
                format!("{sql}\nOption SNAPPY_COMPRESSION is not valid for file format type csv."),
            ),
            (
                "file_format=(type=parquet file_extension='pq')",
                "002135",
                "42601",
                format!("{sql}\nOption FILE_EXTENSION is not valid for file format type parquet."),
            ),
            (
                "file_format=(type=parquet compression=gzip)",
                "002006",
                "42601",
                format!("{sql}\nInvalid compression format GZIP"),
            ),
        ] {
            let expected = (code.to_string(), state.to_string(), message);
            assert_eq!(f.error(&format!("copy into @s from t {options}")), expected);
        }
        for options in [
            "VALIDATION_MODE = RETURN_ROWS",
            "FILE_FORMAT = (BINARY_FORMAT = 'UTF8')",
            "FILE_FORMAT = (RECORD_DELIMITER = ';')",
            "FILE_FORMAT = (FIELD_DELIMITER = '||')",
            "FILE_FORMAT = (TYPE = PARQUET TYPE = CSV)",
            "FILE_FORMAT = (TYPE = PARQUET COMPRESSION = NONE SNAPPY_COMPRESSION = TRUE)",
        ] {
            let e = f.error(&format!("COPY INTO @s FROM t {options}"));
            assert_eq!(e.0, "SNOWMOCK-0001", "{options}");
        }
        f.run("create stage ext url = 's3://bucket/path/'");
        assert_eq!(f.error("COPY INTO @ext FROM t").0, "SNOWMOCK-0001");
        assert_eq!(f.error("COPY INTO @nope FROM t").0, "002003");
        assert_eq!(f.error("COPY INTO @s FROM nope").0, "002003");
        // An option that only loading uses changes nothing.
        f.run("COPY INTO @s/x FROM t FILE_FORMAT = (TYPE = CSV SKIP_HEADER = 1 TYPE = 'csv')");
        assert_eq!(f.list("@s"), ["s/x_0_0_0.csv.gz"]);
    }

    #[test]
    fn output_formats_of_the_session() {
        let f = Fixture::new();
        // Recorded 2026-12-26 (query 01c95172-c805-afd5-0006-11ba000ed6a6).
        f.run(
            "alter session set timezone = 'America/Los_Angeles' date_output_format = 'DD/MM/YY' \
             time_output_format = 'HH24-MI SS.FF' timestamp_ntz_output_format = 'YY, SS.FF' \
             timestamp_ltz_output_format = 'MM SS.FF TZHTZM' \
             timestamp_tz_output_format = 'HH TZH' binary_output_format = 'BASE64'",
        );
        f.run(
            "create table u (d date, t time(3), n timestamp_ntz(6), l timestamp_ltz(3), b binary, \
             v variant, a array)",
        );
        f.run(
            "insert into u select '2026-04-03'::date d, '06:07:08.5'::time(3) t, \
             '2026-04-03 06:07:08.123456'::timestamp_ntz(6) n, \
             '2026-04-03 06:07:08.123'::timestamp_ltz(3) l, x'00ff' b, \
             '2026-04-03'::date::variant v, array_construct('2026-04-03'::date, x'00ff') a",
        );
        let csv = "SINGLE = TRUE FILE_FORMAT = (TYPE = CSV COMPRESSION = NONE";
        f.run(&format!("COPY INTO @s/csv FROM u {csv})"));
        assert_eq!(
            f.text("@s/csv"),
            "03/04/26,06-07 08.500,26\\, 08.123456,04 08.123 -0700,00FF,\"03/04/26\",\
             [\"03/04/26\"\\,\"AP8=\"]\n"
        );
        f.run(&format!(
            "COPY INTO @s/enc FROM (SELECT d, n, b, v FROM u) {csv} \
             FIELD_OPTIONALLY_ENCLOSED_BY = '\"')"
        ));
        assert_eq!(
            f.text("@s/enc"),
            "\"03/04/26\",\"26, 08.123456\",\"00FF\",\"\"\"03/04/26\"\"\"\n"
        );
        f.run(
            "COPY INTO @s/part/ FROM (SELECT d, b FROM u) PARTITION BY (d) \
             FILE_FORMAT = (TYPE = CSV COMPRESSION = NONE)",
        );
        assert_eq!(f.text("@s/part/03/04/26/"), "03/04/26,00FF\n");
        // A type that has one is kept in a Parquet file.
        f.run("COPY INTO @s/b FROM (SELECT d FROM u) FILE_FORMAT = (TYPE = PARQUET)");
        f.run(
            "alter session unset date_output_format, time_output_format, \
             timestamp_ntz_output_format, timestamp_ltz_output_format, timestamp_tz_output_format",
        );
        f.run("alter session set timezone = 'Asia/Tokyo'");
        f.run("COPY INTO @s/d FROM (SELECT '2020-01-02 00:00:00 +0000'::timestamp_ltz)");
        assert_eq!(f.text("@s/d"), "2020-01-02 09:00:00.000 +0900\n");
    }

    #[test]
    fn queries_with_binds_and_without_tables() {
        let f = Fixture::new();
        let binds = [(1, "z"), (2, "TRUE")]
            .map(|(i, v)| (i, Bind::new("TEXT", Some(v))))
            .into();
        f.svc
            .execute_with_binds(
                &f.token,
                "COPY INTO @s/a FROM (SELECT ? v) HEADER = ?",
                &binds,
            )
            .unwrap();
        assert_eq!(f.text("@s/a"), "V\nz\n");
        f.run(
            "COPY INTO @s/b FROM (WITH x AS (SELECT 7 a) SELECT * FROM x UNION ALL SELECT 8 \
             ORDER BY a DESC)",
        );
        assert_eq!(f.text("@s/b"), "8\n7\n");
        f.run(
            "COPY INTO @s/c FROM (WITH x AS (SELECT 7 a) SELECT * FROM x) PARTITION BY (a || 'x')",
        );
        assert_eq!(f.text("@s/c/7x/"), "7\n");
        let binds = [(1, "z"), (2, "k=")]
            .map(|(i, v)| (i, Bind::new("TEXT", Some(v))))
            .into();
        f.svc
            .execute_with_binds(
                &f.token,
                "COPY INTO @s/p FROM (SELECT ? v) PARTITION BY (? || v)",
                &binds,
            )
            .unwrap();
        assert_eq!(f.text("@s/p/k=z/"), "z\n");
        f.run("COPY INTO @s/d FROM (SELECT 1 a, 2 a) HEADER = TRUE");
        assert_eq!(f.text("@s/d"), "A,A\n1,2\n");
    }

    #[test]
    fn a_file_that_cannot_be_stored_takes_the_others_with_it() {
        let dir = std::env::temp_dir().join(format!("snowmock-unload-{}", uuid::Uuid::new_v4()));
        let svc = Service::with_storage(
            Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0))),
            Arc::new(snowmock_catalog::MemoryStore::default()),
            snowmock_storage::PartitionStore::local(&dir).unwrap(),
        );
        let f = Fixture::of(svc);
        f.run("COPY INTO @s/ok FROM t");
        // A file system's names have at most 255 bytes.
        // The rows of one INSERT are read in their order, so `a` is first.
        let long = "x".repeat(300);
        f.run("create table names (p varchar)");
        f.run(&format!("insert into names values ('a'), ('{long}')"));
        let e = f.error("COPY INTO @s/p FROM names PARTITION BY (p)");
        assert!(e.2.contains("stage storage"), "{e:?}");
        assert_eq!(f.list("@s"), ["s/ok_0_0_0.csv"]);
        // A file and a directory of one name are both there (#455).
        f.run("COPY INTO @s/x FROM t SINGLE = TRUE");
        f.run("COPY INTO @s/x/ FROM t");
        let files = ["s/ok_0_0_0.csv", "s/x", "s/x/data_0_0_0.csv"];
        assert_eq!(f.list("@s"), files);

        // A file whose replacement can't be stored stays: there is a file where
        // the store writes new ones first.
        let before = f.text("@s/ok");
        std::fs::remove_dir_all(dir.join("stage-new")).unwrap();
        std::fs::write(dir.join("stage-new"), "").unwrap();
        f.error("COPY INTO @s/ok_0_0_0.csv FROM (SELECT 9) SINGLE = TRUE OVERWRITE = TRUE");
        assert_eq!(f.text("@s/ok"), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn describing_writes_nothing() {
        let f = Fixture::new();
        let described = f
            .svc
            .describe(&f.token, "COPY INTO @s FROM t", &BTreeMap::new())
            .unwrap();
        assert_eq!(described.columns.len(), 3);
        let sql = "COPY INTO @s FROM t PARTITION BY (id) DETAILED_OUTPUT = ? \
                   FILE_FORMAT = (COMPRESSION = ?)";
        for (binds, columns) in [
            (BTreeMap::new(), 3),
            ([(1, Bind::new("TEXT", Some("TRUE")))].into(), 4),
        ] {
            let out = f.svc.describe(&f.token, sql, &binds).unwrap();
            assert_eq!(out.columns.len(), columns);
        }
        // The missing bind may be the type that the other options belong to.
        let sql = "COPY INTO @s FROM t FILE_FORMAT = (TYPE = ? STRIP_OUTER_ARRAY = TRUE)";
        f.svc.describe(&f.token, sql, &BTreeMap::new()).unwrap();
        // Nor does the stage's format count then.
        f.run("create stage a file_format = (type = avro)");
        let sql = "COPY INTO @a FROM t FILE_FORMAT = (TYPE = ?)";
        f.svc.describe(&f.token, sql, &BTreeMap::new()).unwrap();
        assert_eq!(described.rows, Vec::<Vec<Value>>::new());
        assert_eq!(f.list("@s"), Vec::<String>::new());
    }
}
