//! Reading staged files for `COPY INTO <table>`: decompression, CSV and Parquet.
//!
//! In Snowflake a warehouse reads the staged files of a `COPY`, splits them
//! into records and fields as the file format says, and converts each field to
//! its column's type. This module does the first half: it turns a file's bytes
//! into records of optional text. The service then gives those records to the
//! engine as text rows, so that the conversion is the same cast an `INSERT` of
//! strings gets. A Parquet file's values become text the same way: each in
//! the form that Snowflake's cast from a string reads.
//!
//! Only what Snowflake's documentation states is done here. Where it leaves
//! the result open (a backslash in an unenclosed field, an enclosed field that
//! is one of the `NULL_IF` strings), the file is refused with `SNOWMOCK-0001`
//! instead of being loaded in a way that may differ. `docs/internals/stages.md`
//! lists these cases.

use std::io::Read;

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Float64Type, Int64Type, Time64NanosecondType, TimeUnit,
    TimestampNanosecondType, UInt64Type,
};
use snowmock_core::{SfError, SfResult, civil};

/// How a staged file is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Decide from the file: gzip if it starts with gzip's magic bytes.
    Auto,
    /// Gzip.
    Gzip,
    /// Not compressed.
    None,
}

/// The options of a CSV file format that snowmock reads. The defaults are
/// Snowflake's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvFormat {
    /// `COMPRESSION`.
    pub compression: Compression,
    /// `FIELD_DELIMITER`: one character.
    pub field_delimiter: char,
    /// `SKIP_HEADER`: lines to skip at the start of the file.
    pub skip_header: u64,
    /// `FIELD_OPTIONALLY_ENCLOSED_BY`: the quote character, if any.
    pub enclosed_by: Option<char>,
    /// `NULL_IF`: field texts that mean NULL.
    pub null_if: Vec<String>,
    /// `EMPTY_FIELD_AS_NULL`: whether a field with nothing in it is NULL.
    pub empty_field_as_null: bool,
    /// `ESCAPE_UNENCLOSED_FIELD`: the escape character outside quotes, if any.
    pub escape_unenclosed: Option<char>,
    /// `ERROR_ON_COLUMN_COUNT_MISMATCH`: whether a record must have exactly
    /// one field for each column. The caller checks this.
    pub error_on_column_count_mismatch: bool,
}

impl Default for CsvFormat {
    fn default() -> Self {
        Self {
            compression: Compression::Auto,
            field_delimiter: ',',
            skip_header: 0,
            enclosed_by: None,
            null_if: vec!["\\N".to_string()],
            empty_field_as_null: true,
            escape_unenclosed: Some('\\'),
            error_on_column_count_mismatch: true,
        }
    }
}

/// One record of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The line the record starts on, counted from 1 over the whole file.
    pub line: u64,
    /// Its fields; `None` is NULL.
    pub fields: Vec<Option<String>>,
}

/// The first bytes of every gzip stream.
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// File name endings of the compressions Snowflake detects and snowmock can't read.
const OTHER_COMPRESSIONS: [&str; 6] = [".bz2", ".zst", ".br", ".deflate", ".raw_deflate", ".lzo"];

/// The text of a staged file: decompressed, without a byte order mark.
///
/// # Errors
/// `SNOWMOCK-0001` for a compression other than gzip and for text that is not
/// UTF-8; an error that names the file when it is not the gzip it should be.
pub fn text(file: &str, bytes: Vec<u8>, compression: Compression) -> SfResult<String> {
    let lower = file.to_ascii_lowercase();
    let gzip = match compression {
        Compression::Gzip => true,
        Compression::None => false,
        Compression::Auto => {
            if let Some(ending) = OTHER_COMPRESSIONS.iter().find(|e| lower.ends_with(*e)) {
                return Err(SfError::not_supported(format!(
                    "COPY from a file compressed as '{ending}' ('{file}')"
                )));
            }
            bytes.starts_with(&GZIP_MAGIC)
        }
    };
    let plain = if gzip {
        let mut out = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes.as_slice())
            .read_to_end(&mut out)
            .map_err(|e| {
                SfError::new(
                    "100134",
                    "22000",
                    format!("Error reading compressed file '{file}': {e}"),
                )
            })?;
        out
    } else {
        bytes
    };
    let text = String::from_utf8(plain).map_err(|_| {
        SfError::not_supported(format!("COPY from a file that is not UTF-8 ('{file}')"))
    })?;
    // SKIP_BYTE_ORDER_MARK is TRUE by default.
    Ok(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    })
}

/// Where a file can't be read as CSV.
fn parse_error(code: &str, message: &str, file: &str, line: u64, character: usize) -> SfError {
    SfError::new(
        code,
        "22000",
        format!("{message}\n  File '{file}', line {line}, character {character}"),
    )
}

struct Reader<'a> {
    file: &'a str,
    format: &'a CsvFormat,
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    line: u64,
    /// Position in the line, counted from 1.
    character: usize,
}

/// How a field ended.
#[derive(PartialEq)]
enum End {
    Field,
    Record,
    File,
}

impl Reader<'_> {
    fn next(&mut self) -> Option<char> {
        let c = self.chars.next()?;
        if c == '\n' {
            self.line += 1;
            self.character = 1;
        } else {
            self.character += 1;
        }
        Some(c)
    }

    /// Consumes a record end at the cursor (`\n` or `\r\n`), if there is one.
    fn record_end(&mut self) -> bool {
        match self.chars.peek() {
            Some('\n') => {
                self.next();
                true
            }
            Some('\r') => {
                let mut ahead = self.chars.clone();
                ahead.next();
                if ahead.next() == Some('\n') {
                    self.next();
                    self.next();
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// What follows a field: a delimiter, a record end or the end of the file.
    fn end(&mut self) -> Option<End> {
        if self.chars.peek().is_none() {
            return Some(End::File);
        }
        if self.record_end() {
            return Some(End::Record);
        }
        if self.chars.peek() == Some(&self.format.field_delimiter) {
            self.next();
            return Some(End::Field);
        }
        None
    }

    fn enclosed(&mut self, quote: char) -> SfResult<(Option<String>, End)> {
        let (line, character) = (self.line, self.character);
        self.next();
        let mut text = String::new();
        loop {
            match self.next() {
                None => {
                    return Err(parse_error(
                        "100066",
                        &format!(
                            "End of file reached while still inside a field enclosed by '{quote}'"
                        ),
                        self.file,
                        line,
                        character,
                    ));
                }
                Some(c) if c == quote => {
                    if self.chars.peek() == Some(&quote) {
                        self.next();
                        text.push(quote);
                    } else {
                        break;
                    }
                }
                Some(c) => text.push(c),
            }
        }
        let Some(end) = self.end() else {
            let found = self.chars.peek().copied().unwrap_or_default();
            return Err(parse_error(
                "100065",
                &format!(
                    "Found character '{found}' instead of field delimiter '{}'",
                    self.format.field_delimiter
                ),
                self.file,
                self.line,
                self.character,
            ));
        };
        if self.format.null_if.contains(&text) {
            return Err(SfError::not_supported(format!(
                "COPY of an enclosed field that is one of the NULL_IF strings ('{}', line {line} of '{}')",
                text, self.file
            )));
        }
        Ok((Some(text), end))
    }

    fn unenclosed(&mut self) -> SfResult<(Option<String>, End)> {
        let line = self.line;
        let mut text = String::new();
        let end = loop {
            if let Some(end) = self.end() {
                break end;
            }
            text.extend(self.next());
        };
        if self.format.null_if.contains(&text) {
            return Ok((None, end));
        }
        if let Some(escape) = self.format.escape_unenclosed
            && text.contains(escape)
        {
            return Err(SfError::not_supported(format!(
                "COPY of an unenclosed field with the escape character '{escape}' (line {line} of '{}'); \
                 ESCAPE_UNENCLOSED_FIELD = NONE loads it as it is",
                self.file
            )));
        }
        if text.is_empty() && self.format.empty_field_as_null {
            return Ok((None, end));
        }
        Ok((Some(text), end))
    }

    fn record(&mut self) -> SfResult<Record> {
        let line = self.line;
        let mut fields = Vec::new();
        loop {
            let (field, end) = match self.format.enclosed_by {
                Some(quote) if self.chars.peek() == Some(&quote) => self.enclosed(quote)?,
                _ => self.unenclosed()?,
            };
            fields.push(field);
            if end != End::Field {
                return Ok(Record { line, fields });
            }
        }
    }
}

/// Splits the text of a CSV file into records.
///
/// A record ends at a line feed, with or without a carriage return before it,
/// and the last one may end with the file. A field that starts with the
/// enclosing character runs to the next one that isn't doubled, over
/// delimiters and line ends.
///
/// # Errors
/// `100065` and `100066` for a field whose enclosure doesn't end where a field
/// can end; `SNOWMOCK-0001` for the cases named in the module's description.
pub fn csv(file: &str, text: &str, format: &CsvFormat) -> SfResult<Vec<Record>> {
    let mut reader = Reader {
        file,
        format,
        chars: text.chars().peekable(),
        line: 1,
        character: 1,
    };
    // A header is lines, whatever they hold: enclosures don't count.
    while reader.line <= format.skip_header {
        if reader.next().is_none() {
            break;
        }
    }
    let mut records = Vec::new();
    while reader.chars.peek().is_some() {
        records.push(reader.record()?);
    }
    Ok(records)
}

/// The rows of a file whose records are objects (Parquet), by column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Columns {
    /// The file's column names, as written in it.
    pub names: Vec<String>,
    /// For each name, its value in every row; `None` is NULL.
    pub values: Vec<Vec<Option<String>>>,
    /// The number of rows.
    pub rows: usize,
}

/// A decimal's unscaled value with its point put in.
fn decimal_text(unscaled: i128, scale: i8) -> String {
    let scale = usize::try_from(scale).unwrap_or(0);
    let digits = unscaled.unsigned_abs().to_string();
    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (int, frac) = padded.split_at(padded.len() - scale);
    let sign = if unscaled < 0 { "-" } else { "" };
    if frac.is_empty() {
        format!("{sign}{int}")
    } else {
        format!("{sign}{int}.{frac}")
    }
}

/// `column` in the one Arrow type of its family that [`column_text`] writes
/// out, and whether it is a timestamp with a zone.
fn one_type(file: &str, name: &str, column: &ArrayRef) -> SfResult<(ArrayRef, bool)> {
    let unsupported = |ty: &DataType| {
        SfError::not_supported(format!(
            "COPY of the Parquet column '{name}' of type {ty} ('{file}')"
        ))
    };
    // Not a "safe" cast: that one turns a value out of range into NULL.
    let strict = arrow::compute::CastOptions {
        safe: false,
        ..Default::default()
    };
    let cast = |to: &DataType| {
        arrow::compute::cast_with_options(column, to, &strict).map_err(|e| {
            SfError::not_supported(format!(
                "COPY of a value of the Parquet column '{name}' of type {} ('{file}'): {e}",
                column.data_type()
            ))
        })
    };
    // One text form for each family of types.
    Ok(match column.data_type() {
        DataType::Boolean | DataType::Utf8 | DataType::Null | DataType::Decimal128(_, _) => {
            (column.clone(), false)
        }
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
            (cast(&DataType::Int64)?, false)
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            (cast(&DataType::UInt64)?, false)
        }
        DataType::Float16 | DataType::Float32 | DataType::Float64 => {
            (cast(&DataType::Float64)?, false)
        }
        DataType::LargeUtf8 | DataType::Utf8View => (cast(&DataType::Utf8)?, false),
        DataType::Dictionary(_, value)
            if matches!(**value, DataType::Utf8 | DataType::LargeUtf8) =>
        {
            (cast(&DataType::Utf8)?, false)
        }
        DataType::Binary
        | DataType::LargeBinary
        | DataType::FixedSizeBinary(_)
        | DataType::BinaryView => (cast(&DataType::Binary)?, false),
        DataType::Date32 | DataType::Date64 => (cast(&DataType::Date32)?, false),
        DataType::Time32(_) | DataType::Time64(_) => {
            (cast(&DataType::Time64(TimeUnit::Nanosecond))?, false)
        }
        DataType::Timestamp(_, zone) => (
            cast(&DataType::Timestamp(TimeUnit::Nanosecond, zone.clone()))?,
            zone.is_some(),
        ),
        other => return Err(unsupported(other)),
    })
}

/// One Arrow column as text values. `binary_as_text` reads bytes without a
/// string type as UTF-8 text; otherwise they become hexadecimal.
fn column_text(
    file: &str,
    name: &str,
    column: &ArrayRef,
    binary_as_text: bool,
) -> SfResult<Vec<Option<String>>> {
    let unsupported = |ty: &DataType| {
        SfError::not_supported(format!(
            "COPY of the Parquet column '{name}' of type {ty} ('{file}')"
        ))
    };
    let (column, tz) = one_type(file, name, column)?;
    let rows = 0..column.len();
    let each = |text: &dyn Fn(usize) -> SfResult<String>| -> SfResult<Vec<Option<String>>> {
        rows.clone()
            .map(|i| column.is_valid(i).then(|| text(i)).transpose())
            .collect()
    };
    match column.data_type() {
        DataType::Null => Ok(vec![None; column.len()]),
        DataType::Boolean => each(&|i| Ok(column.as_boolean().value(i).to_string())),
        DataType::Int64 => each(&|i| Ok(column.as_primitive::<Int64Type>().value(i).to_string())),
        DataType::UInt64 => each(&|i| Ok(column.as_primitive::<UInt64Type>().value(i).to_string())),
        DataType::Float64 => each(&|i| {
            let value = column.as_primitive::<Float64Type>().value(i);
            Ok(if value.is_nan() {
                "NaN".to_string()
            } else if value.is_infinite() {
                if value > 0.0 { "inf" } else { "-inf" }.to_string()
            } else {
                format!("{value:?}")
            })
        }),
        DataType::Decimal128(_, scale) => each(&|i| {
            Ok(decimal_text(
                column.as_primitive::<Decimal128Type>().value(i),
                *scale,
            ))
        }),
        DataType::Utf8 => each(&|i| Ok(column.as_string::<i32>().value(i).to_string())),
        DataType::Binary => each(&|i| {
            let bytes = column.as_binary::<i32>().value(i);
            if binary_as_text {
                String::from_utf8(bytes.to_vec()).map_err(|_| {
                    SfError::not_supported(format!(
                        "COPY of bytes that are not UTF-8 text in the Parquet column '{name}' \
                         with BINARY_AS_TEXT = TRUE ('{file}')"
                    ))
                })
            } else {
                Ok(civil::hex_text(bytes))
            }
        }),
        DataType::Date32 => each(&|i| {
            Ok(civil::date_text(
                column.as_primitive::<Date32Type>().value(i),
            ))
        }),
        DataType::Time64(_) => each(&|i| {
            Ok(civil::time_text(
                column.as_primitive::<Time64NanosecondType>().value(i),
            ))
        }),
        DataType::Timestamp(_, _) => each(&|i| {
            let nanos = column.as_primitive::<TimestampNanosecondType>().value(i);
            let text = civil::timestamp_text(i128::from(nanos));
            // A timestamp with a zone is an instant, kept in UTC.
            Ok(if tz { format!("{text} +00:00") } else { text })
        }),
        other => Err(unsupported(other)),
    }
}

/// The Snowflake type that a Parquet column of the Arrow type `ty` is read
/// as, in the text form that `INFER_SCHEMA` shows; `None` for a type that
/// can't be loaded or that has no type of its own (a column of only NULLs).
/// With `binary_as_text`, bytes without a string type are text, as a `COPY`
/// with that file format loads them.
#[must_use]
pub fn parquet_type(ty: &DataType, binary_as_text: bool) -> Option<String> {
    Some(match ty {
        DataType::Boolean => "BOOLEAN".to_string(),
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => "NUMBER(38, 0)".to_string(),
        DataType::Float16 | DataType::Float32 | DataType::Float64 => "REAL".to_string(),
        DataType::Decimal128(precision, scale) if *scale >= 0 => {
            format!("NUMBER({precision}, {scale})")
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "TEXT".to_string(),
        DataType::Dictionary(_, value)
            if matches!(**value, DataType::Utf8 | DataType::LargeUtf8) =>
        {
            "TEXT".to_string()
        }
        DataType::Binary
        | DataType::LargeBinary
        | DataType::FixedSizeBinary(_)
        | DataType::BinaryView => if binary_as_text { "TEXT" } else { "BINARY" }.to_string(),
        DataType::Date32 | DataType::Date64 => "DATE".to_string(),
        DataType::Time32(_) | DataType::Time64(_) => "TIME".to_string(),
        DataType::Timestamp(_, None) => "TIMESTAMP_NTZ".to_string(),
        DataType::Timestamp(_, Some(_)) => "TIMESTAMP_LTZ".to_string(),
        _ => return None,
    })
}

/// The columns of a Parquet file as text.
///
/// # Errors
/// `SNOWMOCK-0001` for a column of a nested or otherwise unsupported type.
pub fn parquet(file: &str, batches: &[RecordBatch], binary_as_text: bool) -> SfResult<Columns> {
    let Some(first) = batches.first() else {
        return Ok(Columns {
            names: Vec::new(),
            values: Vec::new(),
            rows: 0,
        });
    };
    let schema = first.schema();
    let names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    let mut values = vec![Vec::new(); names.len()];
    let mut rows = 0;
    for batch in batches {
        rows += batch.num_rows();
        for ((name, column), out) in names.iter().zip(batch.columns()).zip(&mut values) {
            out.extend(column_text(file, name, column, binary_as_text)?);
        }
    }
    Ok(Columns {
        names,
        values,
        rows,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fields(text: &str, format: &CsvFormat) -> Vec<Vec<Option<String>>> {
        csv("f.csv", text, format)
            .unwrap()
            .into_iter()
            .map(|r| r.fields)
            .collect()
    }

    fn row(cells: &[Option<&str>]) -> Vec<Option<String>> {
        cells.iter().map(|c| c.map(str::to_string)).collect()
    }

    #[test]
    fn records_end_at_line_feeds_and_the_last_may_end_with_the_file() {
        let f = CsvFormat::default();
        let expected = vec![row(&[Some("1"), Some("a")]), row(&[Some("2"), Some("b")])];
        assert_eq!(fields("1,a\n2,b\n", &f), expected);
        assert_eq!(fields("1,a\n2,b", &f), expected);
        assert_eq!(fields("1,a\r\n2,b\r\n", &f), expected);
        assert_eq!(fields("", &f), Vec::<Vec<_>>::new());
        // A carriage return alone is data.
        assert_eq!(fields("a\rb\n", &f), vec![row(&[Some("a\rb")])]);
    }

    #[test]
    fn empty_fields_and_null_if() {
        let mut f = CsvFormat::default();
        assert_eq!(
            fields("1,,\\N,x\n", &f),
            vec![row(&[Some("1"), None, None, Some("x")])]
        );
        // An empty line is a record of one empty field.
        assert_eq!(fields("\n", &f), vec![row(&[None])]);
        f.empty_field_as_null = false;
        f.null_if = vec!["NULL".into(), "n/a".into()];
        f.escape_unenclosed = None;
        assert_eq!(
            fields("1,,\\N,NULL,n/a\n", &f),
            vec![row(&[Some("1"), Some(""), Some("\\N"), None, None])]
        );
    }

    #[test]
    fn enclosed_fields_hold_delimiters_line_ends_and_doubled_quotes() {
        let f = CsvFormat {
            enclosed_by: Some('"'),
            ..CsvFormat::default()
        };
        let records = csv(
            "f.csv",
            "1,\"a,b\"\n2,\"x\ny\"\n3,\"say \"\"hi\"\"\",\"\"\n4,z\n",
            &f,
        )
        .unwrap();
        assert_eq!(
            records.iter().map(|r| r.fields.clone()).collect::<Vec<_>>(),
            vec![
                row(&[Some("1"), Some("a,b")]),
                row(&[Some("2"), Some("x\ny")]),
                // An enclosed field with nothing in it is an empty string, not NULL.
                row(&[Some("3"), Some("say \"hi\""), Some("")]),
                row(&[Some("4"), Some("z")]),
            ]
        );
        assert_eq!(
            records.iter().map(|r| r.line).collect::<Vec<_>>(),
            [1, 2, 4, 5],
            "a record's line is where it starts"
        );
        // Without the option, quotes are data.
        assert_eq!(
            fields("\"a\",b\n", &CsvFormat::default()),
            vec![row(&[Some("\"a\""), Some("b")])]
        );
        // A quote inside an unenclosed field is data too.
        assert_eq!(
            fields("a\"b,c\n", &f),
            vec![row(&[Some("a\"b"), Some("c")])]
        );
    }

    #[test]
    fn enclosures_that_do_not_end_at_a_field_end_are_errors() {
        let f = CsvFormat {
            enclosed_by: Some('"'),
            ..CsvFormat::default()
        };
        let e = csv("f.csv", "1,\"a\"b\n", &f).unwrap_err();
        assert_eq!(e.code, "100065");
        assert!(
            e.message.contains("File 'f.csv', line 1, character 6"),
            "{}",
            e.message
        );
        let e = csv("f.csv", "1,ok\n2,\"open\n", &f).unwrap_err();
        assert_eq!(e.code, "100066");
        assert!(e.message.contains("line 2, character 3"), "{}", e.message);
    }

    #[test]
    fn other_delimiters_and_headers() {
        let f = CsvFormat {
            field_delimiter: '|',
            skip_header: 2,
            ..CsvFormat::default()
        };
        let records = csv("f.csv", "id|\"name\nx|y\n1|a,b\n", &f).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].fields, row(&[Some("1"), Some("a,b")]));
        assert_eq!(records[0].line, 3);
        // More header lines than the file has: no records.
        assert_eq!(fields("a\n", &f), Vec::<Vec<_>>::new());
        let tab = CsvFormat {
            field_delimiter: '\t',
            ..CsvFormat::default()
        };
        assert_eq!(
            fields("1\ta b\n", &tab),
            vec![row(&[Some("1"), Some("a b")])]
        );
    }

    #[test]
    fn what_the_documentation_leaves_open_is_refused() {
        let quoted = CsvFormat {
            enclosed_by: Some('"'),
            null_if: vec!["NULL".into()],
            ..CsvFormat::default()
        };
        assert_eq!(
            csv("f.csv", "\"NULL\"\n", &quoted).unwrap_err().code,
            "SNOWMOCK-0001"
        );
        let e = csv("f.csv", "1,a\\,b\n", &CsvFormat::default()).unwrap_err();
        assert_eq!(e.code, "SNOWMOCK-0001");
        // Without an escape character the backslash is data.
        let plain = CsvFormat {
            escape_unenclosed: None,
            ..CsvFormat::default()
        };
        assert_eq!(fields("C:\\tmp\n", &plain), vec![row(&[Some("C:\\tmp")])]);
        // Inside an enclosure it is data in any case (ESCAPE is NONE).
        let f = CsvFormat {
            enclosed_by: Some('"'),
            ..CsvFormat::default()
        };
        assert_eq!(fields("\"C:\\tmp\"\n", &f), vec![row(&[Some("C:\\tmp")])]);
    }

    #[test]
    fn parquet_values_become_the_text_a_cast_reads() {
        use arrow::array::{
            BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float64Array, Int32Array,
            ListArray, StringArray, TimestampMicrosecondArray,
        };
        use arrow::datatypes::Int32Type;
        use std::sync::Arc;

        let columns: Vec<(&str, ArrayRef)> = vec![
            (
                "i",
                Arc::new(Int32Array::from(vec![Some(1), None, Some(-7)])),
            ),
            ("f", Arc::new(Float64Array::from(vec![1.5, f64::NAN, 1e21]))),
            (
                "s",
                Arc::new(StringArray::from(vec![Some("a'b"), Some(""), None])),
            ),
            ("b", Arc::new(BooleanArray::from(vec![true, false, true]))),
            ("d", Arc::new(Date32Array::from(vec![0, 19_000, -1]))),
            (
                "n",
                Arc::new(
                    Decimal128Array::from(vec![12_345, -5, 0])
                        .with_precision_and_scale(10, 2)
                        .unwrap(),
                ),
            ),
            (
                "t",
                Arc::new(TimestampMicrosecondArray::from(vec![
                    0,
                    1_700_000_000_123_456,
                    -1,
                ])),
            ),
            (
                "z",
                Arc::new(TimestampMicrosecondArray::from(vec![0, 1, 2]).with_timezone("UTC")),
            ),
            (
                "x",
                Arc::new(BinaryArray::from(vec![b"ab".as_slice(), b"", b"z"])),
            ),
        ];
        let batch = RecordBatch::try_from_iter(columns).unwrap();
        let read = parquet("f.parquet", std::slice::from_ref(&batch), false).unwrap();
        assert_eq!(read.rows, 3);
        assert_eq!(read.names, ["i", "f", "s", "b", "d", "n", "t", "z", "x"]);
        let texts = |i: usize| -> Vec<Option<&str>> {
            read.values[i].iter().map(Option::as_deref).collect()
        };
        assert_eq!(texts(0), [Some("1"), None, Some("-7")]);
        assert_eq!(texts(1), [Some("1.5"), Some("NaN"), Some("1e21")]);
        assert_eq!(texts(2), [Some("a'b"), Some(""), None]);
        assert_eq!(texts(3), [Some("true"), Some("false"), Some("true")]);
        assert_eq!(
            texts(4),
            [Some("1970-01-01"), Some("2022-01-08"), Some("1969-12-31")]
        );
        assert_eq!(texts(5), [Some("123.45"), Some("-0.05"), Some("0.00")]);
        assert_eq!(
            texts(6),
            [
                Some("1970-01-01 00:00:00.000000000"),
                Some("2023-11-14 22:13:20.123456000"),
                Some("1969-12-31 23:59:59.999999000")
            ]
        );
        assert_eq!(texts(7)[1], Some("1970-01-01 00:00:00.000001000 +00:00"));
        assert_eq!(texts(8), [Some("6162"), Some(""), Some("7A")]);
        // Bytes read as text.
        let as_text = parquet("f.parquet", &[batch], true).unwrap();
        assert_eq!(as_text.values[8][0].as_deref(), Some("ab"));

        // A timestamp that nanoseconds can't hold is an error, not NULL.
        let far: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![
            253_402_214_400_000_000,
        ]));
        let far = RecordBatch::try_from_iter(vec![("t", far)]).unwrap();
        assert_eq!(
            parquet("f.parquet", &[far], false).unwrap_err().code,
            "SNOWMOCK-0001"
        );

        // Nested values need a VARIANT, which is refused for now.
        let list: ArrayRef = Arc::new(ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
            Some(vec![Some(1)]),
        ]));
        let nested = RecordBatch::try_from_iter(vec![("l", list)]).unwrap();
        assert_eq!(
            parquet("f.parquet", &[nested], false).unwrap_err().code,
            "SNOWMOCK-0001"
        );
        assert_eq!(parquet("f.parquet", &[], false).unwrap().rows, 0);
    }

    #[test]
    fn parquet_types_as_infer_schema_shows_them() {
        let ty = |ty: DataType| parquet_type(&ty, true);
        assert_eq!(ty(DataType::Int32).as_deref(), Some("NUMBER(38, 0)"));
        assert_eq!(ty(DataType::Float64).as_deref(), Some("REAL"));
        assert_eq!(
            ty(DataType::Decimal128(10, 2)).as_deref(),
            Some("NUMBER(10, 2)")
        );
        assert_eq!(ty(DataType::Utf8).as_deref(), Some("TEXT"));
        assert_eq!(ty(DataType::Date32).as_deref(), Some("DATE"));
        assert_eq!(
            ty(DataType::Timestamp(TimeUnit::Microsecond, None)).as_deref(),
            Some("TIMESTAMP_NTZ")
        );
        assert_eq!(
            ty(DataType::Timestamp(
                TimeUnit::Microsecond,
                Some("UTC".into())
            ))
            .as_deref(),
            Some("TIMESTAMP_LTZ")
        );
        assert_eq!(ty(DataType::Duration(TimeUnit::Second)), None);
        assert_eq!(ty(DataType::Null), None);
        // Bytes are what the file format's BINARY_AS_TEXT makes of them.
        assert_eq!(ty(DataType::Binary).as_deref(), Some("TEXT"));
        assert_eq!(
            parquet_type(&DataType::Binary, false).as_deref(),
            Some("BINARY")
        );
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(bytes).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn text_is_decompressed_and_loses_its_byte_order_mark() {
        assert_eq!(
            text("a.csv.gz", gzip(b"1,2\n"), Compression::Auto).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text("a.csv", gzip(b"1,2\n"), Compression::Auto).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text("a.csv", gzip(b"1,2\n"), Compression::Gzip).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text("a.csv", b"1,2\n".to_vec(), Compression::Auto).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text("a.csv", b"\xef\xbb\xbf1,2\n".to_vec(), Compression::None).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text("a.csv", b"1,2\n".to_vec(), Compression::Gzip)
                .unwrap_err()
                .code,
            "100134"
        );
        assert_eq!(
            text("a.csv.bz2", b"BZh".to_vec(), Compression::Auto)
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
        assert_eq!(
            text("a.csv", vec![0xff, 0xfe, 0x00], Compression::None)
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
    }
}
