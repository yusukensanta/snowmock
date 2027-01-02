//! What `CREATE STAGE` and `CREATE FILE FORMAT` take behind the name (#1716,
//! recorded 2027-01-01): `[WITH] KEY = value [,]`, a comma between two only, and
//! tags for a stage.

use std::collections::BTreeMap;

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::Cursor;
use crate::stage::{OptionValue, format_options, list_items};
use crate::tag_words::{at_end, is_property, value};

/// The properties of a stage.
const STAGE: [&str; 14] = [
    "AWS_ACCESS_POINT_ARN",
    "COMMENT",
    "COPY_OPTIONS",
    "CREDENTIALS",
    "DIRECTORY",
    "ENCRYPTION",
    "ENDPOINT",
    "FILE_FORMAT",
    "REGION",
    "RELATIVE_URL",
    "STAGE_UNDROP_RETENTION_TIME_IN_DAYS",
    "STORAGE_INTEGRATION",
    "URL",
    "USE_PRIVATELINK_ENDPOINT",
];

/// The format options that are `TRUE` or `FALSE`.
const FLAGS: [&str; 22] = [
    "ALLOW_DUPLICATE",
    "BINARY_AS_TEXT",
    "DISABLE_AUTO_CONVERT",
    "DISABLE_SNOWFLAKE_DATA",
    "EMPTY_FIELD_AS_NULL",
    "ENABLE_OCTAL",
    "ERROR_ON_COLUMN_COUNT_MISMATCH",
    "IGNORE_UTF8_ERRORS",
    "MULTI_LINE",
    "PARSE_HEADER",
    "PRESERVE_SPACE",
    "REPLACE_INVALID_CHARACTERS",
    "SKIP_BLANK_LINES",
    "SKIP_BYTE_ORDER_MARK",
    "SNAPPY_COMPRESSION",
    "STRIP_NULL_VALUES",
    "STRIP_OUTER_ARRAY",
    "STRIP_OUTER_ELEMENT",
    "TRIM_SPACE",
    "USE_LOGICAL_TYPE",
    "USE_VECTORIZED_SCANNER",
    "VALIDATE_UTF8",
];

/// The other format options.
const OTHERS: [&str; 14] = [
    "BINARY_FORMAT",
    "COMPRESSION",
    "DATE_FORMAT",
    "ENCODING",
    "ESCAPE",
    "ESCAPE_UNENCLOSED_FIELD",
    "FIELD_DELIMITER",
    "FIELD_OPTIONALLY_ENCLOSED_BY",
    "FILE_EXTENSION",
    "NULL_IF",
    "RECORD_DELIMITER",
    "SKIP_HEADER",
    "TIMESTAMP_FORMAT",
    "TIME_FORMAT",
];

/// The options that only a `CSV` file has.
const OF_CSV: [&str; 11] = [
    "EMPTY_FIELD_AS_NULL",
    "ENCODING",
    "ERROR_ON_COLUMN_COUNT_MISMATCH",
    "ESCAPE",
    "ESCAPE_UNENCLOSED_FIELD",
    "FIELD_DELIMITER",
    "FIELD_OPTIONALLY_ENCLOSED_BY",
    "PARSE_HEADER",
    "RECORD_DELIMITER",
    "SKIP_BLANK_LINES",
    "SKIP_HEADER",
];

/// The options that a `CSV` file doesn't have.
const NOT_OF_CSV: [&str; 12] = [
    "ALLOW_DUPLICATE",
    "BINARY_AS_TEXT",
    "DISABLE_AUTO_CONVERT",
    "DISABLE_SNOWFLAKE_DATA",
    "ENABLE_OCTAL",
    "IGNORE_UTF8_ERRORS",
    "PRESERVE_SPACE",
    "STRIP_NULL_VALUES",
    "STRIP_OUTER_ARRAY",
    "STRIP_OUTER_ELEMENT",
    "USE_LOGICAL_TYPE",
    "USE_VECTORIZED_SCANNER",
];

/// The copy options that a stage can have.
const COPY_OPTIONS: [&str; 10] = [
    "CLUSTER_AT_INGEST_TIME",
    "ENFORCE_LENGTH",
    "FORCE",
    "INCLUDE_METADATA",
    "MATCH_BY_COLUMN_NAME",
    "ON_ERROR",
    "PURGE",
    "RETURN_FAILED_ONLY",
    "SIZE_LIMIT",
    "TRUNCATECOLUMNS",
];

const COMPRESSIONS: [&str; 10] = [
    "AUTO",
    "BROTLI",
    "BZ2",
    "DEFLATE",
    "GZIP",
    "LZO",
    "NONE",
    "RAW_DEFLATE",
    "SNAPPY",
    "ZSTD",
];

const ENCRYPTIONS: [&str; 8] = [
    "AWS_CSE",
    "AWS_SSE_KMS",
    "AWS_SSE_S3",
    "AZURE_CSE",
    "GCS_SSE_KMS",
    "NONE",
    "SNOWFLAKE_FULL",
    "SNOWFLAKE_SSE",
];

fn error(code: &str, state: &str, detail: &str) -> SfError {
    SfError::new(code, state, format!("SQL compilation error:\n{detail}"))
}

fn invalid(key: &str, written: &str) -> SfError {
    let detail = format!("invalid value [{written}] for parameter '{key}'");
    error("001008", "22023", &detail)
}

fn unknown_parameter(key: &str) -> SfError {
    error("001006", "22023", &format!("invalid parameter '{key}'"))
}

/// The value as a word or a text, and as a message writes it.
fn text(value: &OptionValue) -> (Option<&str>, String) {
    match value {
        OptionValue::Word(word) => (Some(word), word.clone()),
        OptionValue::Text(text) => (Some(text), format!("'{text}'")),
        _ => (None, String::new()),
    }
}

fn one_of(key: &str, value: &OptionValue, known: &[&str]) -> SfResult<()> {
    match text(value) {
        (Some(word), written) if !known.iter().any(|k| k.eq_ignore_ascii_case(word)) => {
            Err(invalid(key, &written))
        }
        _ => Ok(()),
    }
}

/// Whether a file format of type `file_type` can have the option.
fn format_option(key: &str, value: &OptionValue, file_type: &str) -> SfResult<()> {
    let flag = |word: &str| word.eq_ignore_ascii_case("true") || word.eq_ignore_ascii_case("false");
    let number = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
    // The type of a named format isn't known here: the options beside it are
    // checked where the format is read.
    if OF_CSV.contains(&key) && !matches!(file_type, "CSV" | "")
        || NOT_OF_CSV.contains(&key) && file_type == "CSV"
    {
        let detail = format!("Option {key} is not valid for file format type {file_type}.");
        return Err(error("002135", "42601", &detail));
    }
    let good = match value {
        // A bound value is checked where it is known.
        OptionValue::Bind(_) => true,
        _ if FLAGS.contains(&key) => matches!(value, OptionValue::Word(w) if flag(w)),
        OptionValue::Word(w) if key == "SKIP_HEADER" => number(w),
        _ if key == "SKIP_HEADER" => false,
        OptionValue::Word(w) if key != "NULL_IF" => !flag(w) && !number(w.trim_start_matches('-')),
        _ => true,
    };
    if !good {
        return Err(invalid(key, &text(value).1));
    }
    if key == "COMPRESSION" {
        one_of(key, value, &COMPRESSIONS)?;
    }
    if key == "BINARY_FORMAT"
        && let (Some(word), _) = text(value)
        && !["BASE64", "HEX", "UTF-8", "UTF8"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(word))
    {
        let detail =
            format!("Invalid binary format string '{word}': Must be 'HEX', 'BASE64', or 'UTF-8'");
        return Err(error("002104", "42601", &detail));
    }
    Ok(())
}

fn given_twice(name: &str) -> SfError {
    SfError::new(
        "002308",
        "42601",
        format!("SQL compilation error: conflicting values file format parameter '{name}'"),
    )
}

/// Whether the option `key` given twice is given the same value: then Snowflake
/// takes it (recorded 2027-01-02). It compares the values of `TYPE`, `COMPRESSION`
/// and `BINARY_FORMAT` as they are written, and those of the others asked without
/// their case; a number is its value, and one value is a list of one.
fn same(key: &str, first: &OptionValue, second: &OptionValue) -> bool {
    let cased = matches!(key, "BINARY_FORMAT" | "COMPRESSION" | "TYPE");
    let plain = |word: &str| {
        if !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) {
            word.trim_start_matches('0').to_string()
        } else if cased {
            word.to_string()
        } else {
            word.to_uppercase()
        }
    };
    // One value is a list of one.
    let items = |value: &OptionValue| match value {
        OptionValue::Word(word) | OptionValue::Text(word) => Some(vec![plain(word)]),
        OptionValue::List(items) => Some(items.iter().map(|item| plain(item)).collect()),
        // A bound value isn't known here.
        OptionValue::Bind(_) | OptionValue::Options(_) => None,
    };
    match (items(first), items(second)) {
        (Some(first), Some(second)) => first == second,
        _ => true,
    }
}

/// The first option of `options` that stands there again with another value.
fn conflicting<'a>(options: impl Iterator<Item = &'a (String, OptionValue)>) -> Option<&'a str> {
    let mut seen: BTreeMap<&str, &OptionValue> = BTreeMap::new();
    for (key, value) in options {
        if key == "COMMENT" {
            continue;
        }
        if let Some(first) = seen.insert(key, value)
            && !same(key, first, value)
        {
            return Some(key);
        }
    }
    None
}

/// The options of a file format: its `TYPE` and what goes with it. A message
/// names an option as `written` has it.
fn format(options: &[(String, OptionValue)], written: &BTreeMap<String, String>) -> SfResult<()> {
    // Of an option inside brackets the spelling isn't kept.
    let name = |key: &str| {
        written
            .get(key)
            .map_or_else(|| key.to_ascii_lowercase(), Clone::clone)
    };
    if let Some(key) = conflicting(options.iter()) {
        return Err(given_twice(&name(key)));
    }
    let named = options.iter().any(|(key, _)| key == "FORMAT_NAME");
    let mut file_type = if named { "" } else { "CSV" }.to_string();
    if let Some((_, value)) = options.iter().find(|(key, _)| key == "TYPE") {
        one_of(
            "TYPE",
            value,
            &["AVRO", "CSV", "CUSTOM", "JSON", "ORC", "PARQUET", "XML"],
        )?;
        if let (Some(word), _) = text(value) {
            file_type = word.to_ascii_uppercase();
        }
    }
    for (key, value) in options {
        match key.as_str() {
            "TYPE" | "FORMAT_NAME" | "COMMENT" => {}
            key if FLAGS.contains(&key) || OTHERS.contains(&key) => {
                format_option(key, value, &file_type)?;
            }
            key => return Err(unknown_parameter(&name(key))),
        }
    }
    // With a header that names the columns, no line is skipped besides.
    let on = |wanted: &str, test: fn(&str) -> bool| {
        options
            .iter()
            .any(|(key, value)| key == wanted && text(value).0.is_some_and(test))
    };
    if on("PARSE_HEADER", |v| v.eq_ignore_ascii_case("true")) && on("SKIP_HEADER", |v| v != "0") {
        return Err(error(
            "002350",
            "42601",
            "file format options SKIP_HEADER and PARSE_HEADER are not compatible to be used together.",
        ));
    }
    Ok(())
}

/// What a stage's `property` is given, read from its text in brackets.
fn nested(property: &str, written: &str) -> SfResult<()> {
    // Text that can't be read so is the next reader's error.
    let Ok(options) = format_options(written) else {
        return Ok(());
    };
    match property {
        "FILE_FORMAT" => format(&options, &BTreeMap::new()),
        "COPY_OPTIONS" => match options
            .iter()
            .find(|(k, _)| !COPY_OPTIONS.contains(&k.as_str()))
        {
            Some((key, _)) => {
                let name = key.to_ascii_lowercase();
                Err(SfError::new(
                    "002307",
                    "42601",
                    format!("SQL compilation error: invalid copy option '{name}'\n"),
                ))
            }
            None => Ok(()),
        },
        "DIRECTORY" => {
            const KNOWN: [&str; 5] = [
                "AUTO_REFRESH",
                "AWS_SNS_TOPIC",
                "ENABLE",
                "NOTIFICATION_INTEGRATION",
                "REFRESH_ON_CREATE",
            ];
            if let Some((key, _)) = options.iter().find(|(k, _)| !KNOWN.contains(&k.as_str())) {
                return Err(unknown_parameter(key));
            }
            let flags = ["AUTO_REFRESH", "ENABLE", "REFRESH_ON_CREATE"];
            let not_a_flag = options.iter().find(|(key, value)| {
                flags.contains(&key.as_str())
                    && !matches!(value, OptionValue::Word(w)
                        if w.eq_ignore_ascii_case("true") || w.eq_ignore_ascii_case("false"))
            });
            not_a_flag.map_or(Ok(()), |(key, value)| Err(invalid(key, &text(value).1)))
        }
        "ENCRYPTION" => options
            .iter()
            .filter(|(key, _)| key == "TYPE")
            .try_for_each(|(key, value)| one_of(key, value, &ENCRYPTIONS)),
        _ => Ok(()),
    }
}

/// Fails for what Snowflake's grammar has no place for, then for a property that
/// the object doesn't have, then for a value.
///
/// # Errors
/// `001003`; `001420`; `001008`; `001006`; `002135`; `002029`; `002104`; `002307`;
/// `002308`; `002350`.
pub(crate) fn check(mut c: Cursor<'_>, stage: bool) -> SfResult<()> {
    // A copy is described by what it is a copy of.
    if c.word_at(0).as_deref() == Some("CLONE") {
        return Ok(());
    }
    let mut written: Vec<Written> = Vec::new();
    let mut groups = Vec::new();
    let mut first = true;
    while !at_end(&c) {
        if !first && c.peek() == Some(&Token::Comma) {
            c.next();
            if at_end(&c) {
                return Err(c.unexpected_or_end());
            }
        }
        first = false;
        let _ = c.eat(&["WITH"]);
        if stage && c.eat(&["TAG"]) {
            c.group_text()?;
            continue;
        }
        // A sequence's words are a syntax error here too.
        if !is_property(&c) || matches!(c.word_at(0).as_deref(), Some("START" | "INCREMENT")) {
            if c.word_at(0).is_some() {
                c.next();
            }
            return Err(c.unexpected_or_end());
        }
        let spelled = c.peek().map(ToString::to_string).unwrap_or_default();
        let key = spelled.to_ascii_uppercase();
        c.pos += 2;
        let found = match c.peek() {
            Some(Token::SingleQuotedString(text)) => OptionValue::Text(text.clone()),
            Some(Token::DollarQuotedString(text)) => OptionValue::Text(text.value.clone()),
            // Its position doesn't matter here: a bound value isn't checked.
            Some(Token::Placeholder(_)) => OptionValue::Bind(0),
            Some(Token::Word(w)) => OptionValue::Word(w.value.clone()),
            Some(Token::Number(n, _)) => OptionValue::Word(n.clone()),
            Some(Token::Minus) => OptionValue::Word("-".to_string()),
            _ => OptionValue::List(Vec::new()),
        };
        let found = match (found, c.peek_at(1)) {
            (OptionValue::Word(sign), Some(Token::Number(n, _))) if sign == "-" => {
                OptionValue::Word(format!("-{n}"))
            }
            (found, _) => found,
        };
        let mut found = found;
        if c.peek() == Some(&Token::LParen) {
            let mut probe = c.clone();
            let group = probe.group_text()?;
            if let Ok(items) = list_items(&group) {
                found = OptionValue::List(items);
            }
            groups.push((key.clone(), group));
        }
        value(&mut c)?;
        written.push((key, spelled, found));
    }
    judge(stage, written, &groups)
}

/// A property as read: its key, as it is spelled, and its value.
type Written = (String, String, OptionValue);

/// The errors of what [`check`] has read.
fn judge(stage: bool, written: Vec<Written>, groups: &[(String, String)]) -> SfResult<()> {
    let known = |key: &str| {
        if stage {
            STAGE.contains(&key)
        } else {
            matches!(key, "TYPE" | "COMMENT") || FLAGS.contains(&key) || OTHERS.contains(&key)
        }
    };
    // Of several, Snowflake names the first by the alphabet.
    let unknown = written
        .iter()
        .filter(|(key, ..)| !known(key))
        .min_by_key(|(key, ..)| key);
    // Beside a `TYPE`, Snowflake takes it for an unknown option of that type.
    if let Some((_, spelled, _)) = unknown
        && !stage
        && written.iter().any(|(key, ..)| key == "TYPE")
    {
        return Err(unknown_parameter(spelled));
    }
    if let Some((_, spelled, _)) = unknown {
        let ty = if stage { "STAGE" } else { "FILE_FORMAT" };
        let detail = format!("invalid property '{spelled}' for '{ty}'");
        return Err(error("001420", "22023", &detail));
    }
    for (key, _, value) in &written {
        if let OptionValue::Word(word) = value
            && key == "COMMENT"
            && word.bytes().next().is_some_and(|b| b.is_ascii_digit())
        {
            return Err(invalid("COMMENT", word));
        }
    }
    // A comment alone asks for a type; no option at all doesn't.
    if !stage && !written.is_empty() && written.iter().all(|(key, ..)| key == "COMMENT") {
        return Err(error("002029", "42601", "Missing option(s): type"));
    }
    if stage {
        // Two formats conflict where they give one option two values.
        let formats: Vec<_> = groups
            .iter()
            .filter(|(key, _)| key == "FILE_FORMAT")
            .filter_map(|(_, text)| format_options(text).ok())
            .collect();
        if let Some(key) = conflicting(formats.iter().flatten()) {
            return Err(given_twice(&key.to_ascii_lowercase()));
        }
        groups.iter().try_for_each(|(key, text)| nested(key, text))
    } else {
        let spelled = written
            .iter()
            .map(|(key, spelled, _)| (key.clone(), spelled.clone()))
            .collect();
        let options: Vec<(String, OptionValue)> = written
            .into_iter()
            .map(|(key, _, value)| (key, value))
            .collect();
        format(&options, &spelled)
    }
}
