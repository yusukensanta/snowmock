//! Reading staged files for `COPY INTO <table>`: decompression and CSV.
//!
//! In Snowflake a warehouse reads the staged files of a `COPY`, splits them
//! into records and fields as the file format says, and converts each field to
//! its column's type. This module does the first half: it turns a file's bytes
//! into records of optional text. The service then gives those records to the
//! engine as text rows, so that the conversion is the same cast an `INSERT` of
//! strings gets.
//!
//! Only what Snowflake's documentation states is done here. Where it leaves
//! the result open (a backslash in an unenclosed field, an enclosed field that
//! is one of the `NULL_IF` strings), the file is refused with `SNOWMOCK-0001`
//! instead of being loaded in a way that may differ. `docs/internals/stages.md`
//! lists these cases.

use std::io::Read;

use snowmock_core::{SfError, SfResult};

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
