//! `FILE_FORMAT = (FORMAT_NAME = f SKIP_HEADER = 1)`: a named file format
//! together with options of the statement (recorded 2026-12-26).

use snowmock_core::{SfError, SfResult};
use snowmock_sql::stage::{OptionValue, Options};

const CSV: [&str; 22] = [
    "COMPRESSION",
    "RECORD_DELIMITER",
    "FIELD_DELIMITER",
    "MULTI_LINE",
    "FILE_EXTENSION",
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

const JSON: [&str; 16] = [
    "COMPRESSION",
    "DATE_FORMAT",
    "TIME_FORMAT",
    "TIMESTAMP_FORMAT",
    "BINARY_FORMAT",
    "TRIM_SPACE",
    "MULTI_LINE",
    "NULL_IF",
    "FILE_EXTENSION",
    "ENABLE_OCTAL",
    "ALLOW_DUPLICATE",
    "STRIP_OUTER_ARRAY",
    "STRIP_NULL_VALUES",
    "REPLACE_INVALID_CHARACTERS",
    "IGNORE_UTF8_ERRORS",
    "SKIP_BYTE_ORDER_MARK",
];

const PARQUET: [&str; 8] = [
    "COMPRESSION",
    "SNAPPY_COMPRESSION",
    "BINARY_AS_TEXT",
    "USE_LOGICAL_TYPE",
    "TRIM_SPACE",
    "USE_VECTORIZED_SCANNER",
    "REPLACE_INVALID_CHARACTERS",
    "NULL_IF",
];

/// The options that a file of the type can have; `None` for a type that
/// snowmock doesn't read, which is refused later.
fn options_of(file_type: &str) -> Option<&'static [&'static str]> {
    match file_type {
        "CSV" => Some(&CSV),
        "JSON" => Some(&JSON),
        "PARQUET" => Some(&PARQUET),
        _ => None,
    }
}

fn file_type(options: &Options) -> Option<String> {
    let (_, value) = options.iter().find(|(key, _)| key == "TYPE")?;
    match value {
        OptionValue::Word(t) | OptionValue::Text(t) => Some(t.to_ascii_uppercase()),
        _ => None,
    }
}

fn not_of_type(option: &str, file_type: &str) -> SfError {
    SfError::new(
        "002135",
        "42601",
        format!(
            "SQL compilation error:\nOption {option} is not valid for file format type {file_type}."
        ),
    )
}

/// The options of a `named` file format with those that the statement has
/// `written` beside its `FORMAT_NAME`, which win wherever they stand.
///
/// # Errors
/// `002308` for two names, `002135` for an option of another file type and
/// `001006` for one of none.
pub(super) fn with_written(named: Options, written: &Options) -> SfResult<Options> {
    let is_name = |key: &str| key == "FORMAT_NAME";
    if written.iter().filter(|(key, _)| is_name(key)).count() > 1 {
        return Err(SfError::new(
            "002308",
            "42601",
            "SQL compilation error: conflicting values file format parameter 'FORMAT_NAME'",
        ));
    }
    let own = file_type(&named).unwrap_or_else(|| "CSV".to_string());
    let file_type = file_type(written).unwrap_or_else(|| own.clone());
    if let Some(known) = options_of(&file_type) {
        for (key, _) in written {
            let key = key.as_str();
            if is_name(key) || key == "TYPE" || known.contains(&key) {
                continue;
            }
            let other = [&CSV[..], &JSON, &PARQUET].iter().any(|o| o.contains(&key));
            return Err(if other {
                not_of_type(key, &file_type)
            } else {
                SfError::new(
                    "001006",
                    "22023",
                    format!("SQL compilation error:\ninvalid parameter '{key}'"),
                )
            });
        }
    }
    if file_type != own {
        // The format has all options of its type, also those left at their
        // defaults; the first one is named.
        return Err(if own == "CSV" {
            not_of_type("RECORD_DELIMITER", &file_type)
        } else {
            SfError::not_supported("a TYPE beside the FORMAT_NAME of a format of another type")
        });
    }
    let replaced = |key: &str| written.iter().any(|(k, _)| k == key);
    let mut options: Options = named.into_iter().filter(|(k, _)| !replaced(k)).collect();
    options.extend(written.iter().filter(|(k, _)| !is_name(k)).cloned());
    Ok(options)
}
