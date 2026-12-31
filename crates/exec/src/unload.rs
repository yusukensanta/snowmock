//! Writing files for `COPY INTO <location>`: CSV, JSON and Parquet.
//!
//! In Snowflake a warehouse computes the rows of an unload, and each of its
//! threads writes files of up to about `MAX_FILE_SIZE` bytes. Here one thread
//! writes them, one file after another. This module turns rows into the bytes
//! of files; where the files go and what they are called is the service's
//! part. It is the counterpart of [`crate::load`], which reads the files with
//! the same file format, but for the escape characters that it doesn't know.
//!
//! The forms of the values were recorded on Snowflake
//! (`docs/internals/stages.md`).

use std::io::Write as _;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Date32Array, Decimal128Array, FixedSizeBinaryArray,
    Float32Array, RecordBatch, StringArray, Time32MillisecondArray, TimestampMillisecondArray,
};
use arrow::datatypes::{Field, Schema};
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use snowmock_core::{SfError, SfResult, SfType, Value, civil};
use snowmock_storage::unload::write_parquet_files;

use crate::as_text;
use crate::encodings::to_base64;
use crate::load::{Compression, decimal_text};
use crate::session_formats::SessionFormats;
use crate::variant::json::{self, Json};
use crate::variant::typed::{Scale, Typed};
use crate::{format_funcs, ltz, uuid_type};

/// How a CSV file is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvFormat {
    /// `FIELD_DELIMITER`: one character.
    pub field_delimiter: char,
    /// `FIELD_OPTIONALLY_ENCLOSED_BY`: the quote character, if any.
    pub enclosed_by: Option<char>,
    /// `ESCAPE`: the escape character everywhere, if any.
    pub escape: Option<char>,
    /// `ESCAPE_UNENCLOSED_FIELD`: the escape character outside quotes when
    /// there is no `ESCAPE`.
    pub escape_unenclosed: Option<char>,
    /// What NULL is written as: the first string of `NULL_IF`. Without any,
    /// a field with nothing in it.
    pub null: Option<String>,
    /// `EMPTY_FIELD_AS_NULL`: whether an empty string can't be written
    /// without quotes, as it would be read as NULL.
    pub empty_field_as_null: bool,
}

/// The type of the files, with what is particular to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileType {
    /// CSV, compressed or not.
    Csv {
        /// How values are written.
        format: CsvFormat,
        /// `COMPRESSION`; `AUTO` is gzip.
        compression: Compression,
    },
    /// JSON: one value on each line, compressed or not.
    Json {
        /// `COMPRESSION`; `AUTO` is gzip.
        compression: Compression,
    },
    /// Parquet, with Snappy or without compression.
    Parquet {
        /// Whether the pages are compressed.
        snappy: bool,
    },
}

/// A column that is written.
#[derive(Debug, Clone, Copy)]
pub struct UnloadColumn<'a> {
    /// Its name in the file.
    pub name: &'a str,
    /// Its type.
    pub ty: SfType,
    /// Whether it can be NULL; a Parquet file says that.
    pub nullable: bool,
}

/// The columns that are written, and how.
#[derive(Debug, Clone, Copy)]
pub struct Unloading<'a> {
    /// The columns, in the order of a row's values.
    pub columns: &'a [UnloadColumn<'a>],
    /// The type of the files.
    pub file_type: &'a FileType,
    /// `HEADER`: whether the column names are in the file.
    pub header: bool,
    /// `MAX_FILE_SIZE`: a file is full once it has that many bytes.
    pub max_file_size: u64,
    /// The session's `TIMEZONE`, for `TIMESTAMP_LTZ` values.
    pub time_zone: &'a str,
    /// The session's formats.
    pub formats: &'a SessionFormats,
    /// Those for the values of a CSV column that isn't semi-structured: the
    /// session's, with those of the file format in their place.
    pub column_formats: &'a SessionFormats,
    /// Whether a CSV file has its `BINARY` columns in Base64, not in
    /// hexadecimal.
    pub base64: bool,
}

/// A file that was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    /// Its content.
    pub bytes: Vec<u8>,
    /// The size before compression. For Parquet the same as after it.
    pub input_bytes: u64,
    /// The number of rows in it.
    pub rows: u64,
}

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// The semi-structured value that `text`, as a driver receives it, stands for.
fn semi_structured(text: &str) -> SfResult<Json> {
    json::read(text)
}

fn is_semi_structured(ty: SfType) -> bool {
    matches!(ty, SfType::Variant | SfType::Object | SfType::Array)
}

/// Instant and offset, both in nanoseconds, as Snowflake's default output
/// format writes a timestamp with a zone.
fn zoned_text(nanos: i128, offset: i128) -> String {
    ltz::format_ltz(nanos + offset, offset)
}

/// A date, time or timestamp in the session's output format for it, if that
/// isn't the default. `FF` has the digits of the type's scale.
fn formatted(
    value: &Value,
    ty: SfType,
    time_zone: &str,
    formats: &SessionFormats,
) -> SfResult<Option<String>> {
    let scale = match ty {
        SfType::Time { scale }
        | SfType::TimestampNtz { scale }
        | SfType::TimestampLtz { scale }
        | SfType::TimestampTz { scale } => scale,
        _ => 0,
    };
    let typed = match value {
        Value::Date(days) => Typed::Date(*days),
        Value::Time(at) => Typed::Time(*at, Scale(scale)),
        Value::TimestampNtz(at) => Typed::Ntz(*at, Scale(scale)),
        Value::TimestampLtz(at) => {
            let seconds = ltz::offset_at(*at, time_zone)? / 1_000_000_000;
            Typed::Ltz(*at, i32::try_from(seconds).unwrap_or(0), Scale(scale))
        }
        Value::TimestampTz {
            nanos: at,
            offset_minutes,
        } => Typed::Tz(*at, *offset_minutes, Scale(scale)),
        _ => return Ok(None),
    };
    formats
        .output_typed(&typed)
        .map(|format| format_funcs::write_typed(&typed, format, scale))
        .transpose()
}

/// A value as text, in the session's output formats; `None` is NULL. Bytes are
/// hexadecimal whatever `BINARY_OUTPUT_FORMAT` is, and a semi-structured value
/// has its text already (recorded 2026-12-26).
///
/// # Errors
/// For a timestamp that the session's time zone has no wall clock for, and for
/// a format that can't be written.
pub fn text(
    value: &Value,
    ty: SfType,
    time_zone: &str,
    formats: &SessionFormats,
) -> SfResult<Option<String>> {
    if let Some(text) = formatted(value, ty, time_zone, formats)? {
        return Ok(Some(text));
    }
    Ok(Some(match value {
        Value::Null => return Ok(None),
        Value::Text(t) if is_semi_structured(ty) => semi_structured(t)?.compact(),
        Value::Text(t) => t.clone(),
        Value::Number { unscaled, scale } => {
            decimal_text(*unscaled, i8::try_from(*scale).unwrap_or(0))
        }
        Value::Float(v) => as_text::float(*v),
        Value::Boolean(b) => b.to_string(),
        Value::Date(days) => civil::date_text(*days),
        Value::Time(nanos) => as_text::time(i128::from(*nanos)),
        Value::TimestampNtz(nanos) => as_text::timestamp(*nanos),
        Value::TimestampLtz(nanos) => zoned_text(*nanos, ltz::offset_at(*nanos, time_zone)?),
        Value::TimestampTz {
            nanos,
            offset_minutes,
        } => zoned_text(*nanos, i128::from(*offset_minutes) * 60_000_000_000),
        Value::Binary(bytes) => civil::hex_text(bytes),
    }))
}

/// Whether values of this type are never in the enclosing character.
fn never_enclosed(ty: SfType) -> bool {
    matches!(
        ty,
        SfType::Number { .. } | SfType::Float | SfType::Boolean | SfType::Uuid
    )
}

impl CsvFormat {
    /// Adds `text` without quotes: the escape character is put before itself,
    /// a delimiter and a line feed.
    fn unenclosed(&self, text: &str, out: &mut String) {
        let escape = self.escape.or(self.escape_unenclosed);
        for c in text.chars() {
            if let Some(e) = escape
                && (c == e || c == self.field_delimiter || c == '\n')
            {
                out.push(e);
            }
            out.push(c);
        }
    }

    fn enclosed(&self, quote: char, text: &str, out: &mut String) {
        out.push(quote);
        self.escaped(quote, text, out);
        out.push(quote);
    }

    /// `text` as it stands between the quotes when values of type `ty` are
    /// enclosed, and otherwise as it is: the name of a partition (recorded).
    #[must_use]
    pub fn partition(&self, text: String, ty: SfType) -> String {
        match self.enclosed_by {
            Some(quote) if !never_enclosed(ty) => {
                let mut out = String::new();
                self.escaped(quote, &text, &mut out);
                out
            }
            _ => text,
        }
    }

    fn escaped(&self, quote: char, text: &str, out: &mut String) {
        for c in text.chars() {
            match self.escape {
                Some(e) if c == quote || c == e => out.push(e),
                None if c == quote => out.push(quote),
                _ => {}
            }
            out.push(c);
        }
    }

    /// An empty string without quotes: nothing, or an error when that would
    /// be read as NULL.
    fn empty_string(&self) -> SfResult<()> {
        if self.empty_field_as_null {
            return Err(SfError::new(
                "100093",
                "22000",
                "Cannot unload empty string without file format option \
                 field_optionally_enclosed_by being specified.",
            ));
        }
        Ok(())
    }

    fn field(&self, value: Option<String>, ty: SfType, out: &mut String) -> SfResult<()> {
        let Some(value) = value else {
            return self.null_field(ty, out);
        };
        match self.enclosed_by {
            Some(quote) if !never_enclosed(ty) => self.enclosed(quote, &value, out),
            _ if value.is_empty() => self.empty_string()?,
            _ => self.unenclosed(&value, out),
        }
        Ok(())
    }

    /// NULL, as its `NULL_IF` string (recorded 2026-12-26).
    fn null_field(&self, ty: SfType, out: &mut String) -> SfResult<()> {
        // An untyped NULL is a string of no length.
        let untyped = matches!(ty, SfType::Varchar { length: 0 });
        match (self.enclosed_by, self.null.as_deref()) {
            // An empty one is told from a value in the enclosing character,
            // for every type.
            (Some(quote), Some("")) => self.enclosed(quote, "", out),
            // Otherwise it is enclosed where the column's values are.
            (Some(quote), Some(null)) if !never_enclosed(ty) && !untyped => {
                self.enclosed(quote, null, out);
            }
            // An empty string is refused here too, `NULL_IF = ()` isn't.
            (None, Some("")) => self.empty_string()?,
            (_, null) => self.unenclosed(null.unwrap_or_default(), out),
        }
        Ok(())
    }

    /// The line of the column names. Nothing in a name is escaped (recorded).
    fn header(&self, columns: &[UnloadColumn<'_>]) -> String {
        let quote = self.enclosed_by.map(String::from).unwrap_or_default();
        let names: Vec<_> = columns
            .iter()
            .map(|c| format!("{quote}{}{quote}", c.name))
            .collect();
        format!("{}\n", names.join(&self.field_delimiter.to_string()))
    }
}

/// A text file while it is written.
enum Output {
    Plain(Vec<u8>),
    Gzip(Box<GzEncoder<Vec<u8>>>),
    Zstd(Box<zstd::stream::write::Encoder<'static, Vec<u8>>>),
    Bz2(Box<bzip2::write::BzEncoder<Vec<u8>>>),
    Brotli(Box<brotli::CompressorWriter<Vec<u8>>>),
    Deflate(Box<ZlibEncoder<Vec<u8>>>),
    RawDeflate(Box<DeflateEncoder<Vec<u8>>>),
}

fn write_error(e: impl std::fmt::Display) -> SfError {
    SfError::internal(format!("unload: {e}"))
}

impl Output {
    /// A file in `compression`; `AUTO` is gzip.
    fn new(compression: Compression) -> SfResult<Self> {
        let level = flate2::Compression::default();
        Ok(match compression {
            Compression::None => Self::Plain(Vec::new()),
            Compression::Auto | Compression::Gzip => {
                Self::Gzip(Box::new(GzEncoder::new(Vec::new(), level)))
            }
            Compression::Zstd => Self::Zstd(Box::new(
                zstd::stream::write::Encoder::new(Vec::new(), 0).map_err(write_error)?,
            )),
            Compression::Bz2 => Self::Bz2(Box::new(bzip2::write::BzEncoder::new(
                Vec::new(),
                bzip2::Compression::default(),
            ))),
            // The quality and window that the `brotli` command has by itself
            // would take seconds for a large file.
            Compression::Brotli => Self::Brotli(Box::new(brotli::CompressorWriter::new(
                Vec::new(),
                4096,
                5,
                22,
            ))),
            Compression::Deflate => Self::Deflate(Box::new(ZlibEncoder::new(Vec::new(), level))),
            Compression::RawDeflate => {
                Self::RawDeflate(Box::new(DeflateEncoder::new(Vec::new(), level)))
            }
        })
    }

    fn write(&mut self, text: &str) -> SfResult<()> {
        let bytes = text.as_bytes();
        match self {
            Self::Plain(plain) => {
                plain.extend_from_slice(bytes);
                Ok(())
            }
            Self::Gzip(out) => out.write_all(bytes),
            Self::Zstd(out) => out.write_all(bytes),
            Self::Bz2(out) => out.write_all(bytes),
            Self::Brotli(out) => out.write_all(bytes),
            Self::Deflate(out) => out.write_all(bytes),
            Self::RawDeflate(out) => out.write_all(bytes),
        }
        .map_err(write_error)
    }

    /// How many bytes the file has so far; what the compression still holds
    /// back is not in it.
    fn len(&self) -> usize {
        match self {
            Self::Plain(bytes) => bytes.len(),
            Self::Gzip(out) => out.get_ref().len(),
            Self::Zstd(out) => out.get_ref().len(),
            Self::Bz2(out) => out.get_ref().len(),
            Self::Brotli(out) => out.get_ref().len(),
            Self::Deflate(out) => out.get_ref().len(),
            Self::RawDeflate(out) => out.get_ref().len(),
        }
    }

    fn finish(self) -> SfResult<Vec<u8>> {
        match self {
            Self::Plain(bytes) => Ok(bytes),
            Self::Gzip(out) => out.finish(),
            Self::Zstd(out) => out.finish(),
            Self::Bz2(out) => out.finish(),
            // Ends the stream; what it can't write, a `Vec` never refuses.
            Self::Brotli(out) => Ok(out.into_inner()),
            Self::Deflate(out) => out.finish(),
            Self::RawDeflate(out) => out.finish(),
        }
        .map_err(write_error)
    }
}

impl Unloading<'_> {
    /// The files for `rows`: none when there are no rows, and a new one
    /// whenever the one before has reached the maximum size.
    ///
    /// # Errors
    /// `000002` for JSON files of anything but one semi-structured column,
    /// also without rows; `100093` for an empty string that a CSV file can't
    /// hold; `100171` for a timestamp with a zone in a Parquet file.
    pub fn files(&self, rows: &[&[Value]]) -> SfResult<Vec<Written>> {
        match self.file_type {
            FileType::Csv {
                format,
                compression,
            } => self.text_files(
                rows,
                *compression,
                &format.header(self.columns),
                |row, line| {
                    for (i, (value, column)) in row.iter().zip(self.columns).enumerate() {
                        if i > 0 {
                            line.push(format.field_delimiter);
                        }
                        // A value in a VARIANT follows the session alone
                        // (recorded).
                        let formats = if is_semi_structured(column.ty) {
                            self.formats
                        } else {
                            self.column_formats
                        };
                        let value = match value {
                            Value::Binary(bytes) if self.base64 => Some(to_base64(bytes)),
                            value => text(value, column.ty, self.time_zone, formats)?,
                        };
                        format.field(value, column.ty, line)?;
                    }
                    Ok(())
                },
            ),
            FileType::Json { compression } => {
                let [UnloadColumn { name, ty, .. }] = self.columns else {
                    return Err(not_json());
                };
                if !is_semi_structured(*ty) {
                    return Err(not_json());
                }
                let header = format!("{}\n", Json::String((*name).to_string()).compact());
                self.text_files(rows, *compression, &header, |row, line| {
                    // SQL NULL is an empty line.
                    let value = row.first().unwrap_or(&Value::Null);
                    line.push_str(
                        &text(value, *ty, self.time_zone, self.formats)?.unwrap_or_default(),
                    );
                    Ok(())
                })
            }
            FileType::Parquet { snappy } => {
                if rows.is_empty() {
                    return Ok(Vec::new());
                }
                let batch = self.batch(rows)?;
                Ok(write_parquet_files(&batch, *snappy, self.max_file_size)?
                    .into_iter()
                    .map(|(bytes, rows)| Written {
                        input_bytes: count(bytes.len()),
                        bytes,
                        rows: count(rows),
                    })
                    .collect())
            }
        }
    }

    fn text_files(
        &self,
        rows: &[&[Value]],
        compression: Compression,
        header: &str,
        line: impl Fn(&[Value], &mut String) -> SfResult<()>,
    ) -> SfResult<Vec<Written>> {
        let mut files = Vec::new();
        let mut rows = rows.iter().peekable();
        while rows.peek().is_some() {
            let mut out = Output::new(compression)?;
            let (mut input_bytes, mut written) = (0, 0);
            if self.header {
                out.write(header)?;
                input_bytes += count(header.len());
            }
            let mut buffer = String::new();
            for row in rows.by_ref() {
                buffer.clear();
                line(row, &mut buffer)?;
                buffer.push('\n');
                out.write(&buffer)?;
                input_bytes += count(buffer.len());
                written += 1;
                if count(out.len()) >= self.max_file_size {
                    break;
                }
            }
            files.push(Written {
                bytes: out.finish()?,
                input_bytes,
                rows: written,
            });
        }
        Ok(files)
    }

    /// The rows as Arrow columns of the types that Snowflake writes.
    fn batch(&self, rows: &[&[Value]]) -> SfResult<RecordBatch> {
        let (mut fields, mut arrays) = (Vec::new(), Vec::new());
        for (i, column) in self.columns.iter().enumerate() {
            let values = rows.iter().map(|row| row.get(i).unwrap_or(&Value::Null));
            let array = parquet_column(values, column.ty, self.time_zone)?;
            // Snowflake fails for JSON `null` in a column that is `NOT NULL`
            // (recorded 2026-12-28).
            if column.ty == SfType::Variant && !column.nullable && array.null_count() > 0 {
                return Err(SfError::new(
                    "100071",
                    "22000",
                    "Failed to cast variant value null to TEXT",
                ));
            }
            let name = if self.header {
                column.name.to_string()
            } else {
                format!("_COL_{i}")
            };
            let nullable = column.nullable || array.null_count() > 0;
            fields.push(Field::new(name, array.data_type().clone(), nullable));
            arrays.push(array);
        }
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).map_err(write_error)
    }
}

fn not_json() -> SfError {
    SfError::new(
        "000002",
        "0A000",
        "Unsupported feature 'unloading of more than one column or non-json values'.",
    )
}

/// `unscaled` with `to` instead of `from` digits after the point, which are
/// at least as many.
fn rescaled(unscaled: i128, from: u8, to: u8) -> SfResult<i128> {
    to.checked_sub(from)
        .and_then(|digits| 10_i128.checked_pow(u32::from(digits)))
        .and_then(|factor| unscaled.checked_mul(factor))
        .ok_or_else(|| write_error(format!("NUMBER of scale {from} in a column of scale {to}")))
}

/// One column of a Parquet file. Snowflake writes a `FLOAT` as a 32-bit one,
/// and times and timestamps with milliseconds whatever their scale is, cut
/// towards 1970 (recorded 2026-12-26). Semi-structured values are text.
fn parquet_column<'a>(
    values: impl Iterator<Item = &'a Value>,
    ty: SfType,
    time_zone: &str,
) -> SfResult<ArrayRef> {
    let wrong = |v: &Value| write_error(format!("{v:?} in a column of type {ty}"));
    let millis = |nanos: i128| i64::try_from(nanos / 1_000_000).map_err(write_error);
    // The nearest one; out of range is infinite.
    #[allow(clippy::cast_possible_truncation)]
    let single = |f: f64| f as f32;
    // One arm for each kind of column; NULL is the same in all of them.
    macro_rules! array {
        ($array:ty, $($pattern:pat => $value:expr),+ $(,)?) => {
            values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    $($pattern => $value.map(Some),)+
                    other => Err(wrong(other)),
                })
                .collect::<SfResult<$array>>()?
        };
    }
    Ok(match ty {
        SfType::Number { precision, scale } => Arc::new(
            array!(Decimal128Array, Value::Number { unscaled, scale: s } => rescaled(*unscaled, *s, scale))
                .with_precision_and_scale(precision, i8::try_from(scale).map_err(write_error)?)
                .map_err(write_error)?,
        ),
        SfType::Float => Arc::new(array!(Float32Array, Value::Float(f) => Ok(single(*f)))),
        SfType::Boolean => Arc::new(array!(BooleanArray, Value::Boolean(b) => Ok(*b))),
        SfType::Date => Arc::new(array!(Date32Array, Value::Date(days) => Ok(*days))),
        SfType::Time { .. } => Arc::new(array!(
            Time32MillisecondArray,
            Value::Time(nanos) => i32::try_from(nanos / 1_000_000).map_err(write_error)
        )),
        SfType::TimestampNtz { .. } => Arc::new(array!(
            TimestampMillisecondArray,
            Value::TimestampNtz(nanos) => millis(*nanos)
        )),
        SfType::Binary { .. } => {
            let bytes: Vec<Option<&[u8]>> = values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    Value::Binary(bytes) => Ok(Some(bytes.as_slice())),
                    other => Err(wrong(other)),
                })
                .collect::<SfResult<_>>()?;
            Arc::new(BinaryArray::from(bytes))
        }
        // What a cast to `VARCHAR` gives: a string without its quotes, and JSON
        // `null` is NULL (recorded 2026-12-28, #1176). CSV and JSON files have
        // the JSON text.
        SfType::Variant => Arc::new(
            values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    Value::Text(t) => Ok(semi_structured(t)?.varchar()),
                    other => Err(wrong(other)),
                })
                .collect::<SfResult<StringArray>>()?,
        ),
        SfType::Varchar { .. } | SfType::Object | SfType::Array => Arc::new(
            values
                .map(|v| match v {
                    Value::Null | Value::Text(_) => {
                        // These have their text already.
                        text(v, ty, time_zone, &SessionFormats::default())
                    }
                    other => Err(wrong(other)),
                })
                .collect::<SfResult<StringArray>>()?,
        ),
        // Bytes of a fixed size, with nothing that says they are a `UUID` (recorded 2026-12-31).
        SfType::Uuid => {
            let bytes: Vec<Option<[u8; 16]>> = values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    Value::Text(t) => uuid_type::parse(t).map(Some).ok_or_else(|| wrong(v)),
                    other => Err(wrong(other)),
                })
                .collect::<SfResult<_>>()?;
            Arc::new(
                FixedSizeBinaryArray::try_from_sparse_iter_with_size(bytes.into_iter(), 16)
                    .map_err(write_error)?,
            )
        }
        SfType::Unknown(_) => {
            return Err(SfError::not_supported(format!("the type {ty} in a Parquet file")));
        }
        SfType::TimestampLtz { .. } | SfType::TimestampTz { .. } => {
            let name = if matches!(ty, SfType::TimestampLtz { .. }) {
                "TIMESTAMP_LTZ"
            } else {
                "TIMESTAMP_TZ"
            };
            return Err(SfError::new(
                "100171",
                "22000",
                format!(
                    "Error encountered when unloading to PARQUET: TIMESTAMP_TZ and LTZ types are \
                     not supported for unloading to Parquet. value get: {name}"
                ),
            ));
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const UTC: &str = "UTC";

    use arrow::array::AsArray;
    use arrow::datatypes::{Float32Type, TimestampMillisecondType};

    fn csv() -> CsvFormat {
        CsvFormat {
            field_delimiter: ',',
            enclosed_by: None,
            escape: None,
            escape_unenclosed: Some('\\'),
            null: Some("\\N".into()),
            empty_field_as_null: true,
        }
    }

    fn files(
        columns: &[(&str, SfType)],
        rows: &[Vec<Value>],
        file_type: &FileType,
        header: bool,
        max_file_size: u64,
    ) -> SfResult<Vec<Written>> {
        let rows: Vec<&[Value]> = rows.iter().map(Vec::as_slice).collect();
        let columns: Vec<_> = columns
            .iter()
            .map(|(name, ty)| UnloadColumn {
                name,
                ty: *ty,
                nullable: true,
            })
            .collect();
        Unloading {
            columns: &columns,
            file_type,
            header,
            max_file_size,
            time_zone: UTC,
            formats: &SessionFormats::default(),
            column_formats: &SessionFormats::default(),
            base64: false,
        }
        .files(&rows)
    }

    fn line(format: &CsvFormat, values: &[&str]) -> String {
        let columns = vec![("C", SfType::TEXT); values.len()];
        let row = values
            .iter()
            .map(|v| match *v {
                "NULL" => Value::Null,
                v => Value::text(v),
            })
            .collect();
        let file_type = FileType::Csv {
            format: format.clone(),
            compression: Compression::None,
        };
        let files = files(&columns, &[row], &file_type, false, 1000).unwrap();
        String::from_utf8(files[0].bytes.clone()).unwrap()
    }

    #[test]
    fn a_text_file_in_each_compression_is_read_back() {
        for compression in [
            Compression::Gzip,
            Compression::Zstd,
            Compression::Bz2,
            Compression::Brotli,
            Compression::Deflate,
            Compression::RawDeflate,
        ] {
            let mut out = Output::new(compression).unwrap();
            out.write("1,a\n").unwrap();
            out.write("2,b\n").unwrap();
            let bytes = out.finish().unwrap();
            let read = crate::load::text("a", bytes, compression, u64::MAX).unwrap();
            assert_eq!(read, "1,a\n2,b\n", "{compression:?}");
        }
    }

    #[test]
    fn values_have_the_default_output_formats() {
        // Recorded 2026-12-25.
        let instant = 1_577_934_245_123_456_000;
        let time = 11_045_678_900_000;
        for (value, ty, expected) in [
            (
                Value::Number {
                    unscaled: 150,
                    scale: 2,
                },
                SfType::Number {
                    precision: 5,
                    scale: 2,
                },
                "1.50",
            ),
            (Value::Time(time), SfType::Time { scale: 9 }, "03:04:05"),
            (
                Value::TimestampNtz(instant),
                SfType::TimestampNtz { scale: 9 },
                "2020-01-02 03:04:05.123",
            ),
            (
                Value::TimestampTz {
                    nanos: instant,
                    offset_minutes: -510,
                },
                SfType::TimestampTz { scale: 9 },
                "2020-01-01 18:34:05.123 -0830",
            ),
            (
                Value::TimestampLtz(instant),
                SfType::TimestampLtz { scale: 9 },
                "2020-01-01 19:04:05.123 -0800",
            ),
            (
                Value::Binary(vec![0xab]),
                SfType::Binary { length: 1 },
                "AB",
            ),
            // As a task writes it. A session of the SQL API has 17 digits.
            (Value::Float(0.1), SfType::Float, "0.1"),
            (Value::Float(1e15), SfType::Float, "1e+15"),
            (Value::Date(18_263), SfType::Date, "2020-01-02"),
            (Value::Boolean(true), SfType::Boolean, "true"),
            (
                Value::text("[\n  1,\n  undefined\n]"),
                SfType::Array,
                "[1,undefined]",
            ),
        ] {
            let text = text(
                &value,
                ty,
                "America/Los_Angeles",
                &SessionFormats::default(),
            )
            .unwrap();
            assert_eq!(text.as_deref(), Some(expected));
        }
    }

    #[test]
    fn csv_fields_are_escaped_or_enclosed() {
        // Recorded 2026-12-25.
        let mut f = csv();
        assert_eq!(
            line(&f, &["a\\b", "x\ny", "q\"q", "a,b", "NULL", "\\N"]),
            "a\\\\b,x\\\ny,q\"q,a\\,b,\\\\N,\\\\N\n"
        );
        f.null = Some("N,A".into());
        assert_eq!(line(&f, &["NULL", "x"]), "N\\,A,x\n");
        f = csv();
        f.escape_unenclosed = None;
        assert_eq!(line(&f, &["a\\b", "x,y", "NULL"]), "a\\b,x,y,\\N\n");
        f.escape_unenclosed = Some('^');
        assert_eq!(line(&f, &["a^,b", "NULL", "x\ny"]), "a^^^,b,\\N,x^\ny\n");
        f = csv();
        f.enclosed_by = Some('"');
        assert_eq!(
            line(&f, &["a\\b", "x,y", "q\"q", "x\ny", "", "NULL"]),
            "\"a\\b\",\"x,y\",\"q\"\"q\",\"x\ny\",\"\",\"\\N\"\n"
        );
        f.escape = Some('\\');
        assert_eq!(line(&f, &["a\\b", "q\"q"]), "\"a\\\\b\",\"q\\\"q\"\n");
        f = csv();
        f.escape = Some('\\');
        f.escape_unenclosed = None;
        f.field_delimiter = '|';
        assert_eq!(line(&f, &["a|b", "c,d", "\\"]), "a\\|b|c,d|\\\\\n");
        f = csv();
        f.empty_field_as_null = false;
        f.null = None;
        assert_eq!(line(&f, &["", "NULL", "x"]), ",,x\n");
    }

    #[test]
    fn null_is_enclosed_where_the_values_are() {
        // Recorded on Snowflake 2026-12-26.
        let number = SfType::Number {
            precision: 38,
            scale: 0,
        };
        let untyped = SfType::Varchar { length: 0 };
        let columns = [
            ("S", SfType::TEXT),
            ("D", SfType::Date),
            ("N", number),
            ("F", SfType::Float),
            ("B", SfType::Boolean),
            ("X", untyped),
        ];
        let written = |null: Option<&str>, escape: Option<char>| {
            let format = CsvFormat {
                enclosed_by: Some('\''),
                null: null.map(str::to_string),
                escape,
                ..csv()
            };
            let file_type = FileType::Csv {
                format,
                compression: Compression::None,
            };
            let row = vec![Value::Null; columns.len()];
            let files = files(&columns, &[row], &file_type, false, 1000).unwrap();
            String::from_utf8(files[0].bytes.clone()).unwrap()
        };
        assert_eq!(
            written(Some("n'x"), None),
            "'n''x','n''x',n'x,n'x,n'x,n'x\n"
        );
        assert_eq!(
            written(Some("\\N"), Some('\\')),
            "'\\\\N','\\\\N',\\\\N,\\\\N,\\\\N,\\\\N\n"
        );
        assert_eq!(written(Some(""), None), "'','','','','',''\n");
        assert_eq!(written(None, None), ",,,,,\n");
    }

    #[test]
    fn an_empty_string_needs_an_enclosure() {
        let file_type = FileType::Csv {
            format: csv(),
            compression: Compression::None,
        };
        let columns = [("A", SfType::TEXT)];
        let rows = [vec![Value::text("")]];
        let e = files(&columns, &rows, &file_type, false, 1000).unwrap_err();
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100093", "22000"));
        // NULL that is written as an empty string, too; but not as nothing.
        for (null, code) in [(Some(String::new()), Some("100093")), (None, None)] {
            let file_type = FileType::Csv {
                format: CsvFormat { null, ..csv() },
                compression: Compression::None,
            };
            let written = files(&columns, &[vec![Value::Null]], &file_type, false, 1000);
            assert_eq!(written.err().map(|e| e.code).as_deref(), code);
        }
    }

    #[test]
    fn a_full_file_is_followed_by_another_one() {
        let file_type = FileType::Csv {
            format: csv(),
            compression: Compression::None,
        };
        let rows: Vec<_> = (0..5).map(|i| vec![Value::text(format!("r{i}"))]).collect();
        let columns = [("A", SfType::TEXT)];
        // A header of 2 bytes and rows of 3: full after the second row.
        let written = files(&columns, &rows, &file_type, true, 7).unwrap();
        let texts: Vec<_> = written
            .iter()
            .map(|f| (String::from_utf8(f.bytes.clone()).unwrap(), f.rows))
            .collect();
        assert_eq!(
            texts,
            [
                ("A\nr0\nr1\n".into(), 2),
                ("A\nr2\nr3\n".into(), 2),
                ("A\nr4\n".into(), 1)
            ]
        );
        assert_eq!(files(&columns, &[], &file_type, true, 7).unwrap(), []);
    }

    #[test]
    fn json_is_one_value_on_each_line() {
        let json = FileType::Json {
            compression: Compression::None,
        };
        let rows = [
            vec![Value::text("{\n  \"a\": 1\n}")],
            vec![Value::Null],
            vec![Value::text("null")],
        ];
        let columns = [("low q", SfType::Variant)];
        let written = files(&columns, &rows, &json, true, 1000).unwrap();
        assert_eq!(written[0].bytes, b"\"low q\"\n{\"a\":1}\n\nnull\n");
        assert_eq!(written[0].rows, 3);
        for columns in [
            vec![("A", SfType::TEXT)],
            vec![("A", SfType::Variant), ("B", SfType::Variant)],
        ] {
            let e = files(&columns, &[], &json, false, 1000).unwrap_err();
            assert_eq!(e.code, "000002");
        }
    }

    /// Recorded on Snowflake on 2026-12-26: a `FLOAT` is a 32-bit one in a
    /// Parquet file, and a timestamp is cut to milliseconds towards 1970.
    #[test]
    fn parquet_loses_what_snowflake_loses() {
        let parquet = FileType::Parquet { snappy: true };
        let columns = [
            ("F", SfType::Float),
            ("BIG", SfType::Float),
            ("TS", SfType::TimestampNtz { scale: 9 }),
        ];
        let rows = [
            vec![
                Value::Float(0.1),
                Value::Float(1e300),
                Value::TimestampNtz(-1),
            ],
            vec![
                Value::Float(123_456_789.123_456_79),
                Value::Float(-1e39),
                Value::TimestampNtz(1_999_999),
            ],
        ];
        let written = files(&columns, &rows, &parquet, true, u64::MAX).unwrap();
        let batches =
            snowmock_storage::stage::read_parquet(written[0].bytes.clone(), false, u64::MAX)
                .unwrap();
        let floats = |at: usize| batches[0].column(at).as_primitive::<Float32Type>().values();
        assert_eq!(floats(0), &[0.1_f32, 123_456_792.0]);
        assert_eq!(floats(1), &[f32::INFINITY, f32::NEG_INFINITY]);
        let ts = batches[0].column(2);
        let ts = ts.as_primitive::<TimestampMillisecondType>();
        assert_eq!(ts.values(), &[0, 1]);
    }

    #[test]
    fn parquet_has_no_zoned_timestamps() {
        let parquet = FileType::Parquet { snappy: true };
        let columns = [("A", SfType::TimestampLtz { scale: 9 })];
        // Without rows nothing is written, so nothing fails (recorded).
        assert_eq!(files(&columns, &[], &parquet, true, 1).unwrap(), []);
        let e = files(&columns, &[vec![Value::Null]], &parquet, true, 1).unwrap_err();
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100171", "22000"));
    }
}
