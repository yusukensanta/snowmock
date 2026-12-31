//! Reading staged files for `COPY INTO <table>`: decompression, CSV, JSON and
//! Parquet.
//!
//! In Snowflake a warehouse reads the staged files of a `COPY`, splits them
//! into records and fields as the file format says, and converts each field to
//! its column's type. This module does the first half: it turns a file's bytes
//! into records of optional text. The service then gives those records to the
//! engine as text rows, so that the conversion is the same cast an `INSERT` of
//! strings gets. A Parquet file's values become text the same way: each in
//! the form that Snowflake's cast from a string reads.
//!
//! What a field means, and the error for a file that can't be read, follow
//! what a Snowflake account answered (`docs/internals/stages.md` has the
//! recordings).

use std::io::Read;

mod cells;
pub mod infer;
mod records;

pub use cells::{CellFormat, is_refused, refused_cell};
pub use records::{ParquetFormat, ParquetRows};

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Float64Type, Int64Type, Time64NanosecondType, TimeUnit,
    UInt64Type,
};
use snowmock_core::{SfError, SfResult, civil};

use crate::detect;
use crate::instants::{self, Stamp, ltz_type, ntz_type};
use crate::stamp_cast;
use crate::typing::IsBytes as _;
use crate::variant::json::{self, Duplicates, Json};
pub use crate::variant::json::{BrokenFile, Readable, Shape};

/// How a staged file is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Decide from the file's first bytes, not its name: gzip, Zstandard,
    /// bzip2 or none. Brotli and the two deflates are not detected.
    Auto,
    /// Gzip.
    Gzip,
    /// Zstandard.
    Zstd,
    /// bzip2.
    Bz2,
    /// Brotli.
    Brotli,
    /// Deflate with zlib's header.
    Deflate,
    /// Deflate without a header.
    RawDeflate,
    /// Not compressed.
    None,
}

/// The options of a CSV file format that snowmock reads. The defaults are
/// Snowflake's.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // One for each option that is TRUE or FALSE.
pub struct CsvFormat {
    /// `COMPRESSION`.
    pub compression: Compression,
    /// `FIELD_DELIMITER`: one character or several, never a line end.
    pub field_delimiter: String,
    /// `RECORD_DELIMITER`: what ends a record. The default, a line feed, also
    /// stands for a carriage return and a line feed; any other is taken as it
    /// is, and a line feed is then a character like any other.
    pub record_delimiter: String,
    /// `SKIP_HEADER`: lines to skip at the start of the file.
    pub skip_header: u64,
    /// `FIELD_OPTIONALLY_ENCLOSED_BY`: the quote character, if any.
    pub enclosed_by: Option<char>,
    /// `NULL_IF`: field texts that mean NULL.
    pub null_if: Vec<String>,
    /// `EMPTY_FIELD_AS_NULL`: whether a field with nothing in it is NULL.
    pub empty_field_as_null: bool,
    /// `ESCAPE`: the escape character inside quotes, if any. It escapes the
    /// quote and itself; before anything else both characters stay.
    pub escape: Option<char>,
    /// `ESCAPE_UNENCLOSED_FIELD`: the escape character outside quotes, if any.
    pub escape_unenclosed: Option<char>,
    /// `ERROR_ON_COLUMN_COUNT_MISMATCH`: whether a record must have exactly
    /// one field for each column. The caller checks this.
    pub error_on_column_count_mismatch: bool,
    /// `SKIP_BLANK_LINES`: whether a line with nothing in it is no record.
    pub skip_blank_lines: bool,
    /// `TRIM_SPACE`: whether spaces and tabs around a field, outside its
    /// quotes, are left out.
    pub trim_space: bool,
    /// `PARSE_HEADER`: whether the first record names the fields.
    pub parse_header: bool,
}

impl Default for CsvFormat {
    fn default() -> Self {
        Self {
            compression: Compression::Auto,
            field_delimiter: ",".into(),
            record_delimiter: "\n".into(),
            skip_header: 0,
            enclosed_by: None,
            null_if: vec!["\\N".to_string()],
            empty_field_as_null: true,
            escape: None,
            escape_unenclosed: Some('\\'),
            error_on_column_count_mismatch: true,
            skip_blank_lines: false,
            trim_space: false,
            parse_header: false,
        }
    }
}

/// One record of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The line the record starts on, counted from 1 over the whole file.
    pub line: u64,
    /// Its number among the file's records, counted from 1 after the header.
    pub row: u64,
    /// Its fields; `None` is NULL.
    pub fields: Vec<Option<String>>,
    /// Where each field starts: the line and the position in it.
    pub starts: Vec<(u64, usize)>,
    /// Where an error in each field's value is told: as `starts`, but behind
    /// the quote of a value that has one.
    pub values: Vec<(u64, usize)>,
    /// The places right after the delimiters: before the spaces that
    /// `TRIM_SPACE` leaves out.
    pub begins: Vec<(u64, usize)>,
    /// The line and the position in it right after the record's last field.
    pub end: (u64, usize),
    /// Whether the file ends with this record.
    pub last: bool,
}

/// A place in a file that can't be read as the format says, as Snowflake
/// reports it. The caller adds the names of the table and the column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Snowflake's error code.
    pub code: &'static str,
    /// Its SQLSTATE.
    pub sqlstate: &'static str,
    /// What is wrong.
    pub message: String,
    /// The line, counted from 1.
    pub line: u64,
    /// The position in the line, counted from 1.
    pub character: usize,
    /// The record's number, counted from 1.
    pub row: u64,
    /// The line the record starts on.
    pub record_line: u64,
    /// The index of the field in the record, counted from 0.
    pub field: usize,
}

/// A record that can't be read, when the others are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    /// What is wrong with it.
    pub problem: Problem,
    /// The line and the position in it where the next record starts, or the
    /// file ends.
    pub next: (u64, usize),
}

/// Why a file was not read.
#[derive(Debug, Clone)]
pub enum CsvError {
    /// The file's content is wrong at a place.
    Problem(Problem),
    /// Any other reason, such as a case snowmock doesn't support.
    Other(SfError),
}

impl From<SfError> for CsvError {
    fn from(e: SfError) -> Self {
        Self::Other(e)
    }
}

/// The records of a CSV file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    /// The records, without the blank lines that `SKIP_BLANK_LINES` skips.
    pub records: Vec<Record>,
    /// How many records were parsed, the skipped blank lines included.
    pub parsed: u64,
    /// The names in the header, with `PARSE_HEADER`, unless the file is empty.
    pub header: Option<Vec<String>>,
}

/// The first bytes of every gzip stream.
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// The first bytes of a Zstandard frame.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// The first bytes of an lzop file, which snowmock can't read.
const LZOP_MAGIC: [u8; 4] = [0x89, b'L', b'Z', b'O'];

/// Whether `bytes` start as a bzip2 stream does: `BZh`, the block size, and
/// the mark of a first block or of the end.
fn is_bz2(bytes: &[u8]) -> bool {
    matches!(bytes, [b'B', b'Z', b'h', b'1'..=b'9', rest @ ..]
        if rest.starts_with(&[0x31, 0x41, 0x59, 0x26, 0x53, 0x59])
            || rest.starts_with(&[0x17, 0x72, 0x45, 0x38, 0x50, 0x90]))
}

/// Why a staged file can't be decompressed.
enum Undone {
    /// The name of the compression and the cause, as Snowflake writes them.
    Broken(&'static str, &'static str),
    /// It gives more bytes than the limit.
    TooLarge,
}

/// Adds what `decoder` gives to `out`, but never more than one byte over
/// `limit`, which says that there is more.
fn read_within(decoder: impl Read, limit: u64, out: &mut Vec<u8>) -> std::io::Result<()> {
    decoder.take(limit.saturating_add(1)).read_to_end(out)?;
    Ok(())
}

/// `bytes` without their compression.
fn decompressed(bytes: &[u8], compression: Compression, limit: u64) -> Result<Vec<u8>, Undone> {
    let mut out = Vec::new();
    let within = |out: &Vec<u8>| u64::try_from(out.len()).is_ok_and(|n| n <= limit);
    let (name, cause, read) = match compression {
        Compression::Gzip => (
            "GZIP",
            "data error",
            read_within(flate2::read::MultiGzDecoder::new(bytes), limit, &mut out),
        ),
        Compression::Zstd => (
            "ZSTD",
            "Unknown frame descriptor",
            zstd::stream::read::Decoder::new(bytes).and_then(|d| read_within(d, limit, &mut out)),
        ),
        Compression::Bz2 => (
            "BZ2",
            "data error magic",
            read_within(bzip2::read::MultiBzDecoder::new(bytes), limit, &mut out),
        ),
        Compression::Brotli => ("BROTLI", "_NO_ERROR", brotli_all(bytes, limit, &mut out)),
        Compression::Deflate => {
            let mut decoder = flate2::read::ZlibDecoder::new(bytes);
            let read = read_within(&mut decoder, limit, &mut out);
            // One that is stopped at the limit has not read everything.
            let read = read.and_then(|()| {
                if within(&out) {
                    all_read(decoder.total_in(), bytes)
                } else {
                    Ok(())
                }
            });
            ("DEFLATE", "data error", read)
        }
        Compression::RawDeflate => {
            let mut decoder = flate2::read::DeflateDecoder::new(bytes);
            let read = read_within(&mut decoder, limit, &mut out);
            let read = read.and_then(|()| {
                if within(&out) {
                    all_read(decoder.total_in(), bytes)
                } else {
                    Ok(())
                }
            });
            ("RAW_DEFLATE", "data error", read)
        }
        Compression::Auto | Compression::None => return Ok(bytes.to_vec()),
    };
    read.map_err(|_| Undone::Broken(name, cause))?;
    if within(&out) {
        Ok(out)
    } else {
        Err(Undone::TooLarge)
    }
}

/// Fails unless a decoder that stops at the end of one stream `read` all of
/// `bytes`: what comes after it would be lost without a word.
fn all_read(read: u64, bytes: &[u8]) -> std::io::Result<()> {
    if usize::try_from(read).is_ok_and(|read| read == bytes.len()) {
        Ok(())
    } else {
        Err(std::io::ErrorKind::InvalidData.into())
    }
}

/// Reads the one Brotli stream that `bytes` have to be.
fn brotli_all(bytes: &[u8], limit: u64, out: &mut Vec<u8>) -> std::io::Result<()> {
    let mut decoder = brotli::Decompressor::new(bytes, 4096);
    read_within(&mut decoder, limit, out)?;
    if u64::try_from(out.len()).is_ok_and(|n| n > limit) {
        return Ok(());
    }
    // Input that is left in the decoder's buffer is an error of the next
    // read; what never reached the buffer is left in `bytes`.
    if decoder.read(&mut [0])? == 0 && decoder.get_ref().is_empty() {
        Ok(())
    } else {
        Err(std::io::ErrorKind::InvalidData.into())
    }
}

/// The error of a staged file that gives more than `limit` bytes. snowmock's
/// own: Snowflake has no such limit.
#[must_use]
pub fn too_large(file: &str, limit: u64) -> SfError {
    SfError::new(
        "SNOWMOCK-0002",
        "54000",
        format!(
            "Staged file '{file}' has more than {limit} bytes when decompressed, \
             which is snowmock's limit; raise it with --max-staged-file-size or \
             SNOWMOCK_MAX_STAGED_FILE_SIZE"
        ),
    )
}

/// The text of a staged file: decompressed, without a byte order mark.
///
/// # Errors
/// `SNOWMOCK-0001` for an lzop file and for text that is not UTF-8; `100079`
/// when the file is not compressed as it should be.
pub fn text(file: &str, bytes: Vec<u8>, compression: Compression, limit: u64) -> SfResult<String> {
    let compression = match compression {
        Compression::Auto if bytes.starts_with(&GZIP_MAGIC) => Compression::Gzip,
        Compression::Auto if bytes.starts_with(&ZSTD_MAGIC) => Compression::Zstd,
        Compression::Auto if is_bz2(&bytes) => Compression::Bz2,
        Compression::Auto if bytes.starts_with(&LZOP_MAGIC) => {
            return Err(SfError::not_supported(format!(
                "COPY from a file compressed with LZO ('{file}')"
            )));
        }
        named => named,
    };
    let plain = match compression {
        Compression::Auto | Compression::None => bytes,
        // A file of no bytes is an empty one, whatever it is said to be.
        _ if bytes.is_empty() => bytes,
        _ => decompressed(&bytes, compression, limit).map_err(|undone| match undone {
            Undone::Broken(name, cause) => SfError::new(
                "100079",
                "22000",
                format!(
                    "Invalid data encountered during decompression for file: '{file}',\
                     compression type used: '{name}', cause: '{cause}'"
                ),
            ),
            Undone::TooLarge => too_large(file, limit),
        })?,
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

struct Reader<'a> {
    format: &'a CsvFormat,
    /// How many fields a record is expected to have.
    columns: usize,
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    line: u64,
    /// Position in the line, counted from 1.
    character: usize,
    /// The number of the record being read.
    row: u64,
    /// The line that record starts on.
    record_line: u64,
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

    /// Whether the field delimiter is at the cursor.
    fn at_delimiter(&self) -> bool {
        self.delimiter_at(self.chars.clone())
    }

    /// Whether the field delimiter comes next in `ahead`.
    fn delimiter_at(&self, mut ahead: std::iter::Peekable<std::str::Chars<'_>>) -> bool {
        self.format
            .field_delimiter
            .chars()
            .all(|c| ahead.next() == Some(c))
    }

    /// Consumes the field delimiter at the cursor.
    fn take_delimiter(&mut self) {
        for _ in self.format.field_delimiter.chars() {
            self.next();
        }
    }

    /// Whether a space or a tab that is no delimiter is at the cursor.
    fn at_space(&mut self) -> bool {
        matches!(self.chars.peek(), Some(' ' | '\t'))
            && !self.at_delimiter()
            && !self.at_record_end()
    }

    /// Whether a record end (`\n` or `\r\n`) is at the cursor.
    fn at_record_end(&mut self) -> bool {
        self.record_end(self.chars.clone())
    }

    /// Whether a record ends where `ahead` is.
    fn record_end(&self, mut ahead: std::iter::Peekable<std::str::Chars<'_>>) -> bool {
        if self.default_record_end() {
            match ahead.next() {
                Some('\n') => true,
                Some('\r') => ahead.next() == Some('\n'),
                _ => false,
            }
        } else {
            let mut delimiter = self.format.record_delimiter.chars();
            delimiter.all(|c| ahead.next() == Some(c))
        }
    }

    /// Consumes the record end at the cursor.
    fn take_record_end(&mut self) {
        if !self.default_record_end() {
            if self.at_record_end() {
                for _ in self.format.record_delimiter.chars() {
                    self.next();
                }
            }
            return;
        }
        if self.chars.peek() == Some(&'\r') {
            self.next();
        }
        self.next();
    }

    fn default_record_end(&self) -> bool {
        self.format.record_delimiter == "\n"
    }

    fn problem(
        &self,
        code: &'static str,
        message: String,
        at: (u64, usize),
        field: usize,
    ) -> CsvError {
        CsvError::Problem(Problem {
            code,
            sqlstate: "22000",
            message,
            line: at.0,
            character: at.1,
            row: self.row,
            record_line: self.record_line,
            field,
        })
    }

    /// A field in the enclosing character: it runs to the next one that
    /// isn't doubled, over delimiters and line ends.
    fn enclosed(&mut self, quote: char, field: usize) -> Result<Option<String>, CsvError> {
        let start = (self.line, self.character);
        self.next();
        let mut text = String::new();
        loop {
            match self.next() {
                None => {
                    let message = format!(
                        "matching enclosing character '{quote}' not found before end of file"
                    );
                    return Err(self.problem("100014", message, start, field));
                }
                Some(c)
                    if Some(c) == self.format.escape
                        && self.chars.peek().is_some_and(|&n| n == quote || n == c) =>
                {
                    text.extend(self.next());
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
        // Spaces and tabs behind the enclosure don't count, whatever
        // `TRIM_SPACE` is (recorded 2026-12-26).
        while self.at_space() {
            self.next();
        }
        match self.chars.peek().copied() {
            None => {}
            Some(_) if self.at_delimiter() => {}
            Some(_) if self.at_record_end() => {}
            // In the last column only a record can end.
            Some(found) if field + 1 == self.columns => {
                let message = format!(
                    "Found character '{}' instead of record delimiter '{}'",
                    written(found),
                    written_delimiter(&self.format.record_delimiter)
                );
                return Err(self.problem("100066", message, (self.line, self.character), field));
            }
            Some(found) => {
                let message = format!(
                    "Found character '{}' instead of field delimiter '{}'",
                    written(found),
                    written_delimiter(&self.format.field_delimiter)
                );
                return Err(self.problem("100065", message, (self.line, self.character), field));
            }
        }
        // NULL_IF holds for a field in the enclosing character too.
        Ok((!self.format.null_if.contains(&text)).then_some(text))
    }

    /// A field outside the enclosing character: it runs to the next
    /// delimiter or record end. The escape character takes that meaning from
    /// a delimiter, a line feed and from itself, and stands for itself before
    /// anything else.
    fn unenclosed(&mut self) -> Option<String> {
        let mut text = String::new();
        // An escaped space isn't trimmed.
        let mut kept = 0;
        while let Some(&c) = self.chars.peek() {
            if self.at_delimiter() || self.at_record_end() {
                break;
            }
            self.next();
            // A carriage return that ends the file is a line end of its own.
            if c == '\r' && self.chars.peek().is_none() && self.default_record_end() {
                break;
            }
            if Some(c) == self.format.escape_unenclosed
                && self.default_record_end()
                && self.chars.peek() == Some(&'\r')
                && self.at_record_end()
            {
                // Both characters of the line end belong to the value.
                self.next();
                self.next();
                text.push_str("\r\n");
                kept = text.len();
            } else if Some(c) == self.format.escape_unenclosed && self.at_delimiter() {
                // The escape takes the whole delimiter (recorded).
                self.take_delimiter();
                text.push_str(&self.format.field_delimiter);
                kept = text.len();
            } else if Some(c) == self.format.escape_unenclosed
                && !self.default_record_end()
                && self.at_record_end()
            {
                // As it takes a field delimiter (recorded).
                self.take_record_end();
                text.push_str(&self.format.record_delimiter);
                kept = text.len();
            } else if Some(c) == self.format.escape_unenclosed
                && let Some(&escaped) = self.chars.peek()
                && (escaped == c || escaped == '\n')
            {
                self.next();
                text.push(escaped);
                kept = text.len();
            } else {
                text.push(c);
            }
        }
        if self.format.trim_space {
            text.truncate(text.trim_end_matches([' ', '\t']).len().max(kept));
        }
        // NULL_IF is compared with the text that the escapes stand for: an
        // unload writes NULL as `\\N`, which is NULL again (recorded).
        if self.format.null_if.contains(&text) {
            return None;
        }
        if text.is_empty() && self.format.empty_field_as_null {
            return None;
        }
        Some(text)
    }

    /// Goes over spaces and tabs, if they don't count.
    fn skip_space(&mut self) {
        while self.format.trim_space && self.at_space() {
            self.next();
        }
    }

    /// Whether nothing is left of the line, but for spaces that don't count.
    fn at_blank_line(&mut self) -> bool {
        let mut chars = self.chars.clone();
        if self.format.trim_space {
            while matches!(chars.peek(), Some(' ' | '\t'))
                && !self.delimiter_at(chars.clone())
                && !self.record_end(chars.clone())
            {
                chars.next();
            }
        }
        let blank = chars.peek().is_none() || self.record_end(chars);
        if blank {
            self.skip_space();
        }
        blank
    }

    /// Goes on to the next line, after a record that can't be read.
    fn skip_line(&mut self) {
        while let Some(c) = self.next() {
            if c == '\n' {
                break;
            }
        }
    }

    /// Goes behind the next end of a record, after one that can't be read.
    fn skip_record(&mut self) {
        if self.default_record_end() {
            self.skip_line();
            return;
        }
        while self.chars.peek().is_some() && !self.at_record_end() {
            self.next();
        }
        self.take_record_end();
    }

    fn record(&mut self) -> Result<Record, CsvError> {
        let line = self.line;
        self.record_line = line;
        let (mut fields, mut starts, mut begins) = (Vec::new(), Vec::new(), Vec::new());
        let mut values = Vec::new();
        loop {
            begins.push((self.line, self.character));
            self.skip_space();
            let mut place = (self.line, self.character);
            starts.push(place);
            let field = match self.format.enclosed_by {
                Some(quote) if self.chars.peek() == Some(&quote) => {
                    let value = self.enclosed(quote, fields.len())?;
                    // Snowflake places a value behind its quote, and one that
                    // had a doubled quote nowhere (recorded 2026-12-26).
                    if let Some(text) = value.as_ref().filter(|t| !t.is_empty()) {
                        place.1 = if text.contains(quote) { 0 } else { place.1 + 1 };
                    }
                    value
                }
                _ => self.unenclosed(),
            };
            fields.push(field);
            values.push(place);
            if self.at_delimiter() {
                self.take_delimiter();
                continue;
            }
            let end = (self.line, self.character);
            if self.at_record_end() {
                self.take_record_end();
            }
            return Ok(Record {
                line,
                row: self.row,
                fields,
                starts,
                values,
                begins,
                end,
                last: self.chars.peek().is_none(),
            });
        }
    }
}

/// A delimiter as Snowflake writes it in a message.
#[must_use]
pub fn written_delimiter(delimiter: &str) -> String {
    delimiter.chars().map(written).collect()
}

/// A character as Snowflake writes it in a message.
#[must_use]
pub fn written(c: char) -> String {
    match c {
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        c => c.to_string(),
    }
}

/// Splits the text of a CSV file into records. `columns` is how many fields a
/// record is expected to have, which only an error message depends on.
///
/// A record ends at a line feed, with or without a carriage return before it,
/// and the last one may end with the file.
///
/// # Errors
/// A [`Problem`] for a field whose enclosure doesn't end where a field can end.
pub fn csv(text: &str, format: &CsvFormat, columns: usize) -> Result<Parsed, CsvError> {
    records(text, format, columns, &mut |unread| {
        Err(CsvError::Problem(unread.problem))
    })
}

/// [`csv`] for a `COPY` that goes on after an error: the records that can be
/// read, and those that can't. After one that can't, the next line starts a
/// record (recorded 2026-12-25).
///
/// # Errors
/// As [`csv`], but for a [`Problem`].
pub fn csv_all(
    text: &str,
    format: &CsvFormat,
    columns: usize,
) -> Result<(Parsed, Vec<Unread>), CsvError> {
    let mut unread = Vec::new();
    let parsed = records(text, format, columns, &mut |found| {
        unread.push(found);
        Ok(())
    })?;
    Ok((parsed, unread))
}

fn records(
    text: &str,
    format: &CsvFormat,
    columns: usize,
    failed: &mut dyn FnMut(Unread) -> Result<(), CsvError>,
) -> Result<Parsed, CsvError> {
    // A header has names, not values: nothing in it is NULL.
    let plain = CsvFormat {
        null_if: Vec::new(),
        empty_field_as_null: false,
        ..format.clone()
    };
    // A file that is one line feed has no record and no header. One that is
    // `\r\n`, or that has more, has (recorded 2026-12-26).
    let empty = text == "\n" && format.record_delimiter == "\n";
    let text = if empty { "" } else { text };
    let mut reader = Reader {
        format,
        columns,
        chars: text.chars().peekable(),
        line: 1,
        character: 1,
        row: 0,
        record_line: 1,
    };
    // A header is lines, whatever they hold: enclosures don't count.
    while reader.line <= format.skip_header {
        if reader.next().is_none() {
            break;
        }
    }
    let mut header = None;
    if format.parse_header && reader.chars.peek().is_some() {
        reader.format = &plain;
        let names = reader.record()?.fields;
        reader.format = format;
        reader.columns = names.len();
        header = Some(names.into_iter().map(Option::unwrap_or_default).collect());
    }
    let mut records = Vec::new();
    while reader.chars.peek().is_some() {
        reader.row += 1;
        if format.skip_blank_lines && reader.at_blank_line() {
            reader.take_record_end();
            continue;
        }
        match reader.record() {
            Ok(record) => records.push(record),
            Err(CsvError::Problem(problem)) => {
                reader.skip_record();
                let next = (reader.line, reader.character);
                failed(Unread { problem, next })?;
            }
            Err(other) => return Err(other),
        }
    }
    Ok(Parsed {
        records,
        parsed: reader.row,
        header,
    })
}

/// The options of a JSON file format that snowmock reads. The defaults are
/// Snowflake's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonFormat {
    /// `COMPRESSION`.
    pub compression: Compression,
    /// `STRIP_OUTER_ARRAY`: whether each element of an array is a record.
    pub strip_outer_array: bool,
    /// `STRIP_NULL_VALUES`: whether attributes that are null are left out.
    pub strip_null_values: bool,
    /// `ALLOW_DUPLICATE`: whether an attribute's last value counts, instead
    /// of an error for the second.
    pub allow_duplicate: bool,
}

impl Default for JsonFormat {
    fn default() -> Self {
        Self {
            compression: Compression::Auto,
            strip_outer_array: false,
            strip_null_values: false,
            allow_duplicate: false,
        }
    }
}

/// A record of a JSON file.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonRecord(Json);

impl JsonRecord {
    /// The record as a VARIANT column stores it.
    #[must_use]
    pub fn stored(&self) -> Option<String> {
        stored(&self.0)
    }

    /// The attribute `name`, stored the same way: the one of that very name,
    /// or else the first one that differs in case only, unless that counts.
    #[must_use]
    pub fn attribute(&self, name: &str, case_sensitive: bool) -> Option<String> {
        let Json::Object(pairs) = &self.0 else {
            return None;
        };
        let find = |same: &dyn Fn(&str) -> bool| pairs.iter().find(|(key, _)| same(key));
        find(&|key| key == name)
            .or_else(|| {
                let same = |key: &str| !case_sensitive && key.eq_ignore_ascii_case(name);
                find(&same)
            })
            .and_then(|(_, value)| stored(value))
    }
}

/// `None` for no value at all.
fn stored(value: &Json) -> Option<String> {
    (*value != Json::Undefined).then(|| value.stored())
}

fn without_nulls(value: Json) -> Json {
    match value {
        Json::Object(pairs) => Json::Object(
            pairs
                .into_iter()
                .filter(|(_, v)| *v != Json::Null)
                .map(|(k, v)| (k, without_nulls(v)))
                .collect(),
        ),
        // In an array it keeps its place, as a SQL NULL (recorded).
        Json::Array(items) => Json::Array(
            items
                .into_iter()
                .map(|item| match item {
                    Json::Null => Json::Undefined,
                    item => without_nulls(item),
                })
                .collect(),
        ),
        other => other,
    }
}

/// Whether `text` is JSON as `PARSE_JSON` reads it.
#[must_use]
pub fn is_json(text: &str) -> bool {
    json::parse(text, Duplicates::Reject).is_ok()
}

/// Whether a column gets NULL for `text`, read as JSON: for no value in it,
/// and in an ARRAY or OBJECT column (`nested`) for the JSON `null` too.
#[must_use]
pub fn is_json_null(text: &str, nested: bool) -> bool {
    match json::parse(text, Duplicates::Reject) {
        Ok(None | Some(Json::Undefined)) => true,
        Ok(Some(Json::Null)) => nested,
        _ => false,
    }
}

impl JsonFormat {
    fn duplicates(self) -> Duplicates {
        if self.allow_duplicate {
            Duplicates::KeepLast
        } else {
            Duplicates::Reject
        }
    }

    fn record(self, value: Json) -> JsonRecord {
        JsonRecord(if self.strip_null_values {
            without_nulls(value)
        } else {
            value
        })
    }
}

/// Splits the text of a JSON file into records: the values in it, one after
/// another.
///
/// # Errors
/// [`BrokenFile`] for the first value that is not JSON.
pub fn json(text: &str, format: JsonFormat) -> Result<Vec<JsonRecord>, BrokenFile> {
    let values = json::records(text, format.duplicates(), format.strip_outer_array)?;
    Ok(values.into_iter().map(|v| format.record(v)).collect())
}

/// [`json::shapes`] of a file.
#[must_use]
pub fn json_shapes(text: &str, format: JsonFormat) -> Vec<(Shape, usize)> {
    json::shapes(text, format.duplicates(), format.strip_outer_array)
}

/// Every broken value of a file, in its order.
#[must_use]
pub fn json_errors(text: &str, format: JsonFormat) -> Vec<BrokenFile> {
    json::every_broken(text, format.duplicates(), format.strip_outer_array)
}

/// [`json`] for a `COPY` that goes on after an error.
#[must_use]
pub fn json_all(text: &str, format: JsonFormat) -> Readable<JsonRecord> {
    let Readable {
        values,
        first,
        broken,
    } = json::records_all(text, format.duplicates(), format.strip_outer_array);
    let values = values.into_iter().map(|(row, v)| (row, format.record(v)));
    Readable {
        values: values.collect(),
        first,
        broken,
    }
}

/// The rows of a file whose records are objects (Parquet), by column.
#[derive(Debug, Clone, PartialEq)]
pub struct Columns {
    /// The file's column names, as written in it.
    pub names: Vec<String>,
    /// For each name, its value in every row; `None` is NULL. Empty for a
    /// column that wasn't asked for.
    pub values: Vec<Vec<Option<String>>>,
    /// The number of rows.
    pub rows: usize,
    /// For each name, the arrays with its values, if they are dates, times or
    /// timestamps.
    moments: Vec<Vec<ArrayRef>>,
    /// For each name, whether its values are bytes, written as hexadecimal.
    bytes: Vec<bool>,
    /// For each name, whether it is as a `UUID` is unloaded ([`is_plain_uuid`]).
    plain_uuids: Vec<bool>,
    /// For each name, its type in the file.
    types: Vec<DataType>,
}

/// A decimal's unscaled value with its point put in.
pub(crate) fn decimal_text(unscaled: i128, scale: i8) -> String {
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
    let failed = |why: &str| {
        SfError::not_supported(format!(
            "COPY of a value of the Parquet column '{name}' of type {} ('{file}'): {why}",
            column.data_type()
        ))
    };
    let cast = |to: &DataType| {
        arrow::compute::cast_with_options(column, to, &strict).map_err(|e| failed(&e.to_string()))
    };
    // No other thing fails a timestamp.
    let stamp = |to: &DataType| {
        stamp_cast::cast(column, to, false)
            .map_err(|_| failed(&format!("a timestamp {},", detect::YEARS)))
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
        DataType::Timestamp(_, None) => (stamp(&ntz_type())?, false),
        DataType::Timestamp(_, Some(_)) => (stamp(&ltz_type())?, true),
        other => return Err(unsupported(other)),
    })
}

/// Whether a file's column of the type `ty` is of the bytes that a `UUID` is unloaded as.
fn is_plain_uuid(ty: &DataType) -> bool {
    *ty == DataType::FixedSizeBinary(16)
}

/// Whether bytes of the type `ty` are text for a file format with this `BINARY_AS_TEXT`. Those
/// of a `UUID` never are (recorded 2026-12-31).
fn reads_text(ty: &DataType, binary_as_text: bool) -> bool {
    binary_as_text && !is_plain_uuid(ty)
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
    let binary_as_text = reads_text(column.data_type(), binary_as_text);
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
        ty if matches!(Stamp::of(ty), Some(Stamp::Ntz | Stamp::Ltz)) => {
            let values = instants::values(&column).map_err(|e| crate::engine_error(&e))?;
            let text = |at| {
                let text = civil::timestamp_text(at);
                // A timestamp with a zone is an instant, kept in UTC.
                if tz { format!("{text} +00:00") } else { text }
            };
            Ok(values.map(|at| at.map(text)).collect())
        }
        other => Err(unsupported(other)),
    }
}

/// The Snowflake type that a Parquet column of the Arrow type `ty` is read
/// as, in the text form that `INFER_SCHEMA` shows; `None` for a type that
/// can't be loaded. Bytes are `BINARY` whatever the file format's
/// `BINARY_AS_TEXT` is, and a column of only NULLs is a number (recorded
/// 2026-12-25).
#[must_use]
pub fn parquet_type(ty: &DataType) -> Option<String> {
    Some(match ty {
        DataType::Boolean => "BOOLEAN".to_string(),
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64
        // A column of only NULLs.
        | DataType::Null => "NUMBER(38, 0)".to_string(),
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
        | DataType::BinaryView => "BINARY".to_string(),
        DataType::Date32 | DataType::Date64 => "DATE".to_string(),
        DataType::Time32(_) | DataType::Time64(_) => "TIME".to_string(),
        DataType::Timestamp(_, None) => "TIMESTAMP_NTZ".to_string(),
        DataType::Timestamp(_, Some(_)) => "TIMESTAMP_LTZ".to_string(),
        // Recorded 2026-12-25.
        DataType::List(_) | DataType::LargeList(_) | DataType::Struct(_) | DataType::Map(_, _) => {
            "VARIANT".to_string()
        }
        _ => return None,
    })
}

/// The columns of a Parquet file whose name is `wanted`, as text.
///
/// # Errors
/// `SNOWMOCK-0001` for such a column of a nested or otherwise unsupported type.
pub fn parquet(
    file: &str,
    batches: &[RecordBatch],
    binary_as_text: bool,
    wanted: &dyn Fn(&str) -> bool,
) -> SfResult<Columns> {
    let Some(first) = batches.first() else {
        return Ok(Columns {
            names: Vec::new(),
            values: Vec::new(),
            rows: 0,
            moments: Vec::new(),
            bytes: Vec::new(),
            plain_uuids: Vec::new(),
            types: Vec::new(),
        });
    };
    let schema = first.schema();
    let names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    let mut values = vec![Vec::new(); names.len()];
    let mut moments = vec![Vec::new(); names.len()];
    let fields = schema.fields().iter();
    let bytes = fields
        .map(|f| {
            // In a file, bytes of a fixed size are no timestamp.
            let fixed = matches!(f.data_type(), DataType::FixedSizeBinary(_));
            (fixed || f.data_type().is_bytes()) && !reads_text(f.data_type(), binary_as_text)
        })
        .collect();
    let fields = schema.fields().iter();
    let plain_uuids = fields.map(|f| is_plain_uuid(f.data_type())).collect();
    let types = schema
        .fields()
        .iter()
        .map(|f| match f.data_type() {
            // Such as a UUID: 16 bytes are a timestamp to the engine only.
            DataType::FixedSizeBinary(_) => DataType::Binary,
            ty => ty.clone(),
        })
        .collect::<Vec<_>>();
    let mut rows = 0;
    for batch in batches {
        rows += batch.num_rows();
        for (at, (name, column)) in names.iter().zip(batch.columns()).enumerate() {
            if wanted(name) {
                values[at].extend(column_text(file, name, column, binary_as_text)?);
                if instants::is_temporal(&types[at]) {
                    moments[at].push(column.clone());
                }
            }
        }
    }
    Ok(Columns {
        names,
        values,
        rows,
        moments,
        bytes,
        plain_uuids,
        types,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;

    fn parsed(text: &str, format: &CsvFormat) -> Parsed {
        match csv(text, format, 2) {
            Ok(parsed) => parsed,
            Err(e) => panic!("{e:?}"),
        }
    }

    fn fields(text: &str, format: &CsvFormat) -> Vec<Vec<Option<String>>> {
        parsed(text, format)
            .records
            .into_iter()
            .map(|r| r.fields)
            .collect()
    }

    fn problem(text: &str, format: &CsvFormat, columns: usize) -> Problem {
        match csv(text, format, columns) {
            Err(CsvError::Problem(problem)) => problem,
            other => panic!("{other:?}"),
        }
    }

    fn row(cells: &[Option<&str>]) -> Vec<Option<String>> {
        cells.iter().map(|c| c.map(str::to_string)).collect()
    }

    #[test]
    fn stripped_nulls_of_an_array_are_undefined() {
        // Recorded on Snowflake 2026-12-26.
        let format = JsonFormat {
            strip_null_values: true,
            ..JsonFormat::default()
        };
        let records = json(r#"{"a":1,"b":null,"c":[null,1,{"d":null},[null]]}"#, format);
        assert_eq!(
            records.ok().and_then(|r| r[0].stored()).as_deref(),
            Some(r#"{"a":1,"c":[undefined,1,{},[undefined]]}"#)
        );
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
    fn records_know_where_they_and_their_fields_are() {
        let records = parsed("1,ab\n\n22,c", &CsvFormat::default()).records;
        let places: Vec<_> = records
            .iter()
            .map(|r| (r.line, r.row, r.starts.clone(), r.end, r.last))
            .collect();
        assert_eq!(
            places,
            [
                (1, 1, vec![(1, 1), (1, 3)], (1, 5), false),
                // An empty line is a record of one empty field.
                (2, 2, vec![(2, 1)], (2, 1), false),
                (3, 3, vec![(3, 1), (3, 4)], (3, 5), true),
            ]
        );
        assert_eq!(records[1].fields, row(&[None]));
    }

    #[test]
    fn blank_lines_are_skipped_only_when_asked() {
        let skipping = CsvFormat {
            skip_blank_lines: true,
            ..CsvFormat::default()
        };
        // Recorded: rows_parsed counts the blank line, rows_loaded doesn't.
        let read = parsed("1,a\n\n2,b\n", &skipping);
        assert_eq!(read.parsed, 3);
        assert_eq!(
            read.records.iter().map(|r| r.row).collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(
            parsed("1,a\n\n2,b\n", &CsvFormat::default()).records.len(),
            3
        );
    }

    #[test]
    fn empty_fields_and_null_if() {
        let mut f = CsvFormat::default();
        assert_eq!(
            fields("1,,\\N,x\n", &f),
            vec![row(&[Some("1"), None, None, Some("x")])]
        );
        f.empty_field_as_null = false;
        f.null_if = vec!["NULL".into(), "n/a".into()];
        f.escape_unenclosed = None;
        assert_eq!(
            fields("1,,\\N,NULL,n/a\n", &f),
            vec![row(&[Some("1"), Some(""), Some("\\N"), None, None])]
        );
    }

    #[test]
    fn the_escape_character_outside_an_enclosure() {
        // Recorded on Snowflake with the default format: only a delimiter,
        // a line feed and the escape character itself are escaped.
        let f = CsvFormat::default();
        let name = |line: &str| fields(line, &f)[0][1].clone();
        assert_eq!(name("1,a\\,b\n").as_deref(), Some("a,b"));
        assert_eq!(name("2,a\\nb\n").as_deref(), Some("a\\nb"));
        assert_eq!(name("3,C:\\tm\n").as_deref(), Some("C:\\tm"));
        assert_eq!(name("4,\\N\n"), None);
        // What an unload writes for NULL and for a line feed.
        assert_eq!(name("4,\\\\N\n"), None);
        assert_eq!(name("4,a\\\nb\n").as_deref(), Some("a\nb"));
        assert_eq!(name("5,x\\\\y\n").as_deref(), Some("x\\y"));
        assert_eq!(name("6,q\\zq\n").as_deref(), Some("q\\zq"));
        // Without an escape character every backslash is data.
        let plain = CsvFormat {
            escape_unenclosed: None,
            ..CsvFormat::default()
        };
        assert_eq!(
            fields("1,a\\,b\n", &plain),
            vec![row(&[Some("1"), Some("a\\"), Some("b")])]
        );
    }

    #[test]
    fn enclosed_fields_hold_delimiters_line_ends_and_doubled_quotes() {
        let f = CsvFormat {
            enclosed_by: Some('"'),
            null_if: vec!["NULL".into()],
            ..CsvFormat::default()
        };
        let text = "1,\"a,b\"\n2,\"x\ny\"\n3,\"say \"\"hi\"\"\"\n4,\"\"\n5,\"NULL\"\n6,z\n";
        let records = parsed(text, &f).records;
        assert_eq!(
            records.iter().map(|r| r.fields.clone()).collect::<Vec<_>>(),
            vec![
                row(&[Some("1"), Some("a,b")]),
                row(&[Some("2"), Some("x\ny")]),
                row(&[Some("3"), Some("say \"hi\"")]),
                // Recorded: an enclosed field with nothing in it is an empty
                // string, and an enclosed NULL_IF string is NULL.
                row(&[Some("4"), Some("")]),
                row(&[Some("5"), None]),
                row(&[Some("6"), Some("z")]),
            ]
        );
        assert_eq!(
            records.iter().map(|r| r.line).collect::<Vec<_>>(),
            [1, 2, 4, 5, 6, 7],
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
    fn enclosures_that_do_not_end_at_a_field_end_are_problems() {
        // The codes, messages and places are recorded from Snowflake.
        let f = CsvFormat {
            enclosed_by: Some('"'),
            ..CsvFormat::default()
        };
        let last = problem("1,\"a\"b\n", &f, 2);
        assert_eq!(
            (
                last.code,
                last.message.as_str(),
                last.line,
                last.character,
                last.row,
                last.field
            ),
            (
                "100066",
                "Found character 'b' instead of record delimiter '\\n'",
                1,
                6,
                1,
                1
            )
        );
        let inner = problem("\"1\"x,a\n", &f, 2);
        assert_eq!(
            (
                inner.code,
                inner.message.as_str(),
                inner.line,
                inner.character,
                inner.field
            ),
            (
                "100065",
                "Found character 'x' instead of field delimiter ','",
                1,
                4,
                0
            )
        );
        let open = problem("1,\"open\n", &f, 2);
        assert_eq!(
            (
                open.code,
                open.message.as_str(),
                open.line,
                open.character,
                open.field
            ),
            (
                "100014",
                "matching enclosing character '\"' not found before end of file",
                1,
                3,
                1
            )
        );
    }

    #[test]
    fn spaces_after_an_enclosure_are_ignored() {
        // Recorded on Snowflake, also without TRIM_SPACE.
        let f = CsvFormat {
            enclosed_by: Some('"'),
            ..CsvFormat::default()
        };
        assert_eq!(
            fields("\"g\" ,h, \"i\" ,\"j\"  ,\"k\"\t\n", &f),
            vec![row(&[
                Some("g"),
                Some("h"),
                Some(" \"i\" "),
                Some("j"),
                Some("k")
            ])]
        );
        let tabs = CsvFormat {
            field_delimiter: "\t".into(),
            ..f
        };
        assert_eq!(
            fields("\"a\" \t\"b\" \r\n", &tabs),
            vec![row(&[Some("a"), Some("b")])]
        );
        let bad = problem("\"c\"  x\t\"d\"\n", &tabs, 2);
        assert_eq!(
            (bad.message.as_str(), bad.character),
            ("Found character 'x' instead of field delimiter '\\t'", 6)
        );
    }

    #[test]
    fn delimiters_of_several_characters() {
        // Recorded on Snowflake.
        let f = CsvFormat {
            field_delimiter: "||".into(),
            enclosed_by: Some('"'),
            ..CsvFormat::default()
        };
        assert_eq!(
            fields("a||b|c||\"d||e\"||\"f\"  \n", &f),
            vec![row(&[Some("a"), Some("b|c"), Some("d||e"), Some("f")])]
        );
        assert_eq!(
            fields("g\\||h||i|||j||\n", &f),
            vec![row(&[Some("g||h"), Some("i"), Some("|j"), None])]
        );
        let tilde = CsvFormat {
            field_delimiter: "|~|".into(),
            ..f
        };
        let bad = problem("\"6\"x|~|7\n", &tilde, 2);
        assert_eq!(
            (bad.message.as_str(), bad.character),
            ("Found character 'x' instead of field delimiter '|~|'", 4)
        );
        assert_eq!(fields("10|~11\n", &tilde), vec![row(&[Some("10|~11")])]);
    }

    #[test]
    fn a_blank_line_beside_a_delimiter_that_starts_with_a_space() {
        let f = CsvFormat {
            field_delimiter: " |".into(),
            trim_space: true,
            skip_blank_lines: true,
            ..CsvFormat::default()
        };
        assert_eq!(
            fields("a\n   \nb\n", &f),
            vec![row(&[Some("a")]), row(&[Some("b")])]
        );
    }

    #[test]
    fn carriage_returns_outside_a_line_end() {
        // Recorded on Snowflake: the escape takes `\r\n` whole, and one `\r`
        // that ends the file is dropped.
        let f = CsvFormat::default();
        assert_eq!(
            fields("a,b\\\r\nc\ne,f\r", &f),
            vec![
                row(&[Some("a"), Some("b\r\nc")]),
                row(&[Some("e"), Some("f")])
            ]
        );
        assert_eq!(
            fields("c,d\r\r\n", &f),
            vec![row(&[Some("c"), Some("d\r")])]
        );
    }

    #[test]
    fn other_delimiters_and_headers() {
        let f = CsvFormat {
            field_delimiter: "|".into(),
            skip_header: 2,
            ..CsvFormat::default()
        };
        let records = parsed("id|\"name\nx|y\n1|a,b\n", &f).records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].fields, row(&[Some("1"), Some("a,b")]));
        assert_eq!((records[0].line, records[0].row), (3, 1));
        // More header lines than the file has: no records.
        assert_eq!(fields("a\n", &f), Vec::<Vec<_>>::new());
        let tab = CsvFormat {
            field_delimiter: "\t".into(),
            ..CsvFormat::default()
        };
        assert_eq!(
            fields("1\ta b\n", &tab),
            vec![row(&[Some("1"), Some("a b")])]
        );
    }

    #[test]
    fn parquet_values_become_the_text_a_cast_reads() {
        use arrow::array::{
            BinaryArray, BooleanArray, Date32Array, Decimal128Array, FixedSizeBinaryArray,
            Float64Array, Int32Array, ListArray, StringArray, TimestampMicrosecondArray,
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
        let read = parquet("f.parquet", std::slice::from_ref(&batch), false, &|_| true).unwrap();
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
        let as_text = parquet("f.parquet", &[batch], true, &|_| true).unwrap();
        assert_eq!(as_text.values[8][0].as_deref(), Some("ab"));

        // Bytes of a fixed size in a file are bytes as well.
        let fixed: ArrayRef =
            Arc::new(FixedSizeBinaryArray::try_from_iter([b"ab", b"cd"].into_iter()).unwrap());
        let fixed = [RecordBatch::try_from_iter(vec![("x", fixed)]).unwrap()];
        for (as_text, first) in [(false, "6162"), (true, "ab")] {
            let read = parquet("f.parquet", &fixed, as_text, &|_| true).unwrap();
            assert_eq!(read.values[0][0].as_deref(), Some(first));
            assert_eq!(read.bytes, [!as_text]);
        }

        // A timestamp of microseconds can be one that nanoseconds of 64 bits can't hold.
        let far: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![
            253_402_214_400_000_000,
        ]));
        let far = RecordBatch::try_from_iter(vec![("t", far)]).unwrap();
        let far = parquet("f.parquet", &[far], false, &|_| true).unwrap();
        assert_eq!(
            far.values[0][0].as_deref(),
            Some("9999-12-31 00:00:00.000000000")
        );

        // A nested value has no text form; it is read as a value (`records.rs`).
        let list: ArrayRef = Arc::new(ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
            Some(vec![Some(1)]),
        ]));
        let nested = RecordBatch::try_from_iter(vec![("l", list)]).unwrap();
        assert_eq!(
            parquet("f.parquet", &[nested], false, &|_| true)
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
        assert_eq!(parquet("f.parquet", &[], false, &|_| true).unwrap().rows, 0);
    }

    #[test]
    fn parquet_types_as_infer_schema_shows_them() {
        let ty = |ty: DataType| parquet_type(&ty);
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
        assert_eq!(ty(DataType::Null).as_deref(), Some("NUMBER(38, 0)"));
        let items = DataType::new_list(DataType::Int64, true);
        assert_eq!(ty(items).as_deref(), Some("VARIANT"));
        assert_eq!(ty(DataType::Binary).as_deref(), Some("BINARY"));
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(bytes).unwrap();
        enc.finish().unwrap()
    }

    /// `1,2` and a line feed in each compression.
    fn compressed() -> [(Compression, Vec<u8>, &'static str); 6] {
        let plain: &[u8] = b"1,2\n";
        let mut bz2 = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        bz2.write_all(plain).unwrap();
        let mut br = Vec::new();
        brotli::BrotliCompress(
            &mut &plain[..],
            &mut br,
            &brotli::enc::BrotliEncoderParams::default(),
        )
        .unwrap();
        let level = flate2::Compression::default();
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), level);
        zlib.write_all(plain).unwrap();
        let mut raw = flate2::write::DeflateEncoder::new(Vec::new(), level);
        raw.write_all(plain).unwrap();
        [
            (Compression::Gzip, gzip(plain), "GZIP"),
            (
                Compression::Zstd,
                zstd::encode_all(plain, 0).unwrap(),
                "ZSTD",
            ),
            (Compression::Bz2, bz2.finish().unwrap(), "BZ2"),
            (Compression::Brotli, br, "BROTLI"),
            (Compression::Deflate, zlib.finish().unwrap(), "DEFLATE"),
            (
                Compression::RawDeflate,
                raw.finish().unwrap(),
                "RAW_DEFLATE",
            ),
        ]
    }

    #[test]
    fn every_compression_is_read_when_it_is_named() {
        for (compression, bytes, name) in compressed() {
            assert_eq!(
                text("a", bytes.clone(), compression, u64::MAX).unwrap(),
                "1,2\n"
            );
            let cut = text(
                "a",
                bytes[..bytes.len() - 3].to_vec(),
                compression,
                u64::MAX,
            );
            assert_eq!(cut.unwrap_err().code, "100079", "{name}");
            let wrong = text("a.csv", b"1,plain\n".to_vec(), compression, u64::MAX).unwrap_err();
            assert_eq!(wrong.code, "100079", "{name}");
            let told = format!("compression type used: '{name}', cause: ");
            assert!(wrong.message.contains(&told), "{}", wrong.message);
        }
    }

    #[test]
    fn a_truncated_or_damaged_file_is_an_error_and_no_panic() {
        // Long enough that a compressor writes more than a header.
        let lines: Vec<String> = (0..500).map(|i| format!("{i},name {i}\n")).collect();
        let plain = lines.concat();
        let mut bz2 = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        bz2.write_all(plain.as_bytes()).unwrap();
        let mut zstd = zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap();
        zstd.include_checksum(true).unwrap();
        zstd.write_all(plain.as_bytes()).unwrap();
        for (compression, bytes) in [
            (Compression::Bz2, bz2.finish().unwrap()),
            (Compression::Zstd, zstd.finish().unwrap()),
        ] {
            for named in [compression, Compression::Auto] {
                // Cut anywhere behind the bytes that `AUTO` knows it by.
                for length in 10..bytes.len() {
                    let got = text("a", bytes[..length].to_vec(), named, u64::MAX);
                    assert_eq!(got.map_err(|e| e.code), Err("100079".into()), "{length}");
                }
            }
            for at in 0..bytes.len() {
                let mut damaged = bytes.clone();
                damaged[at] ^= 0x55;
                // A few bytes of a header say nothing about the content.
                if let Ok(read) = text("a", damaged, compression, u64::MAX) {
                    assert_eq!(read, plain, "{compression:?}, byte {at}");
                }
            }
        }
    }

    #[test]
    fn nothing_after_a_compressed_stream_is_dropped() {
        for (compression, bytes, name) in compressed() {
            // A second stream: read as a part of the file, or refused.
            let twice = [bytes.clone(), bytes.clone()].concat();
            match text("a", twice, compression, u64::MAX) {
                Ok(read) => assert_eq!(read, "1,2\n1,2\n", "{name}"),
                Err(e) => assert_eq!(e.code, "100079", "{name}"),
            }
            for tail in [1, 10_000] {
                let more = [bytes.clone(), vec![b'x'; tail]].concat();
                let got = text("a", more, compression, u64::MAX);
                assert_eq!(got.map_err(|e| e.code), Err("100079".into()), "{name}");
            }
            // Text that isn't compressed, whatever its first byte: some are
            // a whole empty Brotli stream.
            for first in ['3', '5', '7', '9', ';', '=', '?'] {
                let plain = format!("{first},plain\n").into_bytes();
                let got = text("a", plain, compression, u64::MAX);
                assert_eq!(
                    got.map_err(|e| e.code),
                    Err("100079".into()),
                    "{name} {first}"
                );
            }
        }
    }

    #[test]
    fn auto_detects_a_compression_by_the_bytes_and_not_the_name() {
        for (compression, bytes, name) in compressed() {
            let got = text("a", bytes.clone(), Compression::Auto, u64::MAX);
            match compression {
                Compression::Gzip | Compression::Zstd | Compression::Bz2 => {
                    assert_eq!(got.unwrap(), "1,2\n", "{name}");
                }
                // Not detected: the bytes are taken as they are.
                _ => assert_ne!(got.ok().as_deref(), Some("1,2\n"), "{name}"),
            }
        }
        for file in [
            "a.csv.gz",
            "a.csv.zst",
            "a.csv.bz2",
            "a.csv.br",
            "a.csv.deflate",
        ] {
            let got = text(file, b"BZh1,2\n".to_vec(), Compression::Auto, u64::MAX);
            assert_eq!(got.unwrap(), "BZh1,2\n", "{file}");
        }
    }

    fn delimited(record_delimiter: &str) -> CsvFormat {
        CsvFormat {
            record_delimiter: record_delimiter.into(),
            enclosed_by: Some('"'),
            ..CsvFormat::default()
        }
    }

    fn values(text: &str, format: &CsvFormat) -> Vec<Vec<String>> {
        let parsed = csv(text, format, 2).unwrap();
        let records = parsed.records.into_iter();
        records
            .map(|r| {
                r.fields
                    .into_iter()
                    .map(Option::unwrap_or_default)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_record_delimiter_of_its_own_leaves_line_ends_in_the_values() {
        // Recorded 2026-12-27.
        assert_eq!(
            values("h,0#$a,1#$\nb,2#$\"c#$d\",3#$\r\ne,4", &delimited("#$")),
            [
                ["h", "0"],
                ["a", "1"],
                ["\nb", "2"],
                ["c#$d", "3"],
                ["\r\ne", "4"]
            ]
        );
        assert_eq!(
            values("a\\;b,1;c,2;", &delimited(";")),
            [["a;b", "1"], ["c", "2"]]
        );
        // The header is lines still.
        let skipping = CsvFormat {
            skip_header: 1,
            ..delimited("#$")
        };
        assert_eq!(values("h,0#$a,1#$\nb,2", &skipping), [["b", "2"]]);
        // A record that can't be read is left out up to the next delimiter.
        let (parsed, unread) = csv_all("\"a\"x,1;c,2;", &delimited(";"), 2).unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(parsed.records.len(), 1);
        let wrong = csv("a,\"1\"x;", &delimited(";"), 2).unwrap_err();
        let CsvError::Problem(problem) = wrong else {
            panic!("{wrong:?}");
        };
        assert_eq!(
            problem.message,
            "Found character 'x' instead of record delimiter ';'"
        );
    }

    #[test]
    fn a_record_delimiter_of_white_space_is_no_padding() {
        let rows = [["a", "b"], ["c", "d"]];
        for delimiter in ["\t", " |"] {
            let format = delimited(delimiter);
            let text = format!("\"a\",\"b\"{delimiter}\"c\",\"d\"");
            assert_eq!(values(&text, &format), rows, "{delimiter:?}");
            let trimmed = CsvFormat {
                trim_space: true,
                skip_blank_lines: true,
                ..format
            };
            let text = format!("a,{delimiter}c,d");
            assert_eq!(
                values(&text, &trimmed),
                [["a", ""], ["c", "d"]],
                "{delimiter:?}"
            );
        }
    }

    #[test]
    fn an_escape_counts_inside_quotes_before_a_quote_or_itself() {
        // Recorded 2026-12-27.
        let format = CsvFormat {
            escape: Some('^'),
            ..delimited("\n")
        };
        assert_eq!(
            values(
                "\"a^\"b\",1\n\"c^,d\",2\n\"e^^f\",3\n\"g^xh\",4\n\"k^\nl\",6",
                &format
            ),
            [
                ["a\"b", "1"],
                ["c^,d", "2"],
                ["e^f", "3"],
                ["g^xh", "4"],
                ["k^\nl", "6"]
            ]
        );
        // A doubled quote is one still, and nothing changes outside quotes.
        assert_eq!(
            values("\"a\"\"b\",1\no^,p\nq^^r,9", &format),
            [["a\"b", "1"], ["o^", "p"], ["q^^r", "9"]]
        );
        // The quote is taken, so this one never ends.
        assert!(csv("\"y^\",13", &format, 2).is_err());
    }

    #[test]
    fn text_is_decompressed_and_loses_its_byte_order_mark() {
        assert_eq!(
            text("a.csv.gz", gzip(b"1,2\n"), Compression::Auto, u64::MAX).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text("a.csv", gzip(b"1,2\n"), Compression::Auto, u64::MAX).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text("a.csv", gzip(b"1,2\n"), Compression::Gzip, u64::MAX).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text("a.csv", b"1,2\n".to_vec(), Compression::Auto, u64::MAX).unwrap(),
            "1,2\n"
        );
        assert_eq!(
            text(
                "a.csv",
                b"\xef\xbb\xbf1,2\n".to_vec(),
                Compression::None,
                u64::MAX
            )
            .unwrap(),
            "1,2\n"
        );
        let not_gzip = text("a.csv", b"1,2\n".to_vec(), Compression::Gzip, u64::MAX).unwrap_err();
        assert_eq!(
            (not_gzip.code.as_str(), not_gzip.message.as_str()),
            (
                "100079",
                "Invalid data encountered during decompression for file: 'a.csv',compression type used: 'GZIP', cause: 'data error'"
            )
        );
        assert_eq!(
            text("a.csv", vec![0xff, 0xfe, 0x00], Compression::None, u64::MAX)
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
    }

    type Make<'a> = &'a dyn Fn(&[u8]) -> Vec<u8>;

    #[test]
    fn a_file_stops_at_the_limit_whatever_compresses_it() {
        use std::io::Write as _;
        let limit = 10_000u64;
        // Made here: zeros, which are a few bytes when compressed.
        let zeros = |n: usize| vec![b'0'; n];
        let gzip = |data: &[u8]| {
            let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            w.write_all(data).unwrap();
            w.finish().unwrap()
        };
        let zlib = |data: &[u8]| {
            let mut w = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
            w.write_all(data).unwrap();
            w.finish().unwrap()
        };
        let raw = |data: &[u8]| {
            let mut w = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
            w.write_all(data).unwrap();
            w.finish().unwrap()
        };
        let zstd = |data: &[u8]| zstd::stream::encode_all(data, 3).unwrap();
        let bz2 = |data: &[u8]| {
            let mut w = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
            w.write_all(data).unwrap();
            w.finish().unwrap()
        };
        let brotli = |data: &[u8]| {
            let mut out = Vec::new();
            brotli::CompressorWriter::new(&mut out, 4096, 5, 22)
                .write_all(data)
                .unwrap();
            out
        };
        let made: [(Compression, Make<'_>, bool); 6] = [
            (Compression::Gzip, &gzip, true),
            (Compression::Zstd, &zstd, true),
            (Compression::Bz2, &bz2, true),
            (Compression::Brotli, &brotli, false),
            (Compression::Deflate, &zlib, false),
            (Compression::RawDeflate, &raw, false),
        ];
        for (compression, make, several) in made {
            let at = text("f", make(&zeros(10_000)), compression, limit).unwrap();
            assert_eq!(at.len(), 10_000, "{compression:?}");
            let mut too_large = vec![make(&zeros(10_001)), make(&zeros(2_000_000))];
            // Streams one after the other count as the one file they are.
            if several {
                too_large.push([make(&zeros(6_000)), make(&zeros(6_000))].concat());
            }
            for bytes in too_large {
                let error = text("f", bytes, compression, limit).unwrap_err();
                assert_eq!(error.code, "SNOWMOCK-0002", "{compression:?}: {error:?}");
            }
        }
    }
}
