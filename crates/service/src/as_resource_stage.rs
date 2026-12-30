//! The object of one stage for `SHOW AS RESOURCE STAGES` (`as_resource.rs`).
//! The file format, copy options and directory table come from the text that
//! the stage keeps, with Snowflake's defaults. One that can't be read, or that
//! has a value of another type than its property, is left out rather than made
//! up. Fields in Snowflake's order (recorded 2026-12-30, #1317).

use snowmock_catalog::CatalogObject;
use snowmock_catalog::show::{
    STAGE_DIRECTORY, StageProperty, TABLE_STAGE_COPY, TABLE_STAGE_FORMAT, stage_format, stage_unset,
};
use snowmock_sql::stage::{OptionValue, Options};

use crate::as_resource::{Row, list, name, object, optional, string, time};
use crate::stage_exec::kept_options;

/// The properties of each type of file format, in the order of the object.
const FORMATS: [(&str, &str); 6] = [
    (
        "CSV",
        "compression record_delimiter field_delimiter file_extension parse_header skip_header \
         skip_blank_lines date_format time_format timestamp_format binary_format escape \
         escape_unenclosed_field trim_space field_optionally_enclosed_by null_if \
         error_on_column_count_mismatch replace_invalid_characters empty_field_as_null \
         skip_byte_order_mark encoding multi_line",
    ),
    (
        "JSON",
        "compression date_format time_format timestamp_format binary_format trim_space null_if \
         file_extension enable_octal allow_duplicate strip_outer_array strip_null_values \
         replace_invalid_characters ignore_utf8_errors skip_byte_order_mark multi_line",
    ),
    (
        "AVRO",
        "compression trim_space replace_invalid_characters null_if",
    ),
    ("ORC", "trim_space replace_invalid_characters null_if"),
    (
        "PARQUET",
        "compression binary_as_text use_logical_type use_vectorized_scanner trim_space \
         replace_invalid_characters null_if",
    ),
    (
        "XML",
        "compression ignore_utf8_errors preserve_space strip_outer_element disable_auto_convert \
         replace_invalid_characters skip_byte_order_mark",
    ),
];

fn found<'a>(options: &'a Options, key: &str) -> Option<&'a OptionValue> {
    options.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// The JSON of a property that the list `written` has or leaves at `unset`,
/// which is a default as `DESCRIBE STAGE` shows it. `None` for a value of
/// another type.
fn json(written: &Options, (property, ty, _): StageProperty, unset: &str) -> Option<String> {
    let value = found(written, property);
    if ty == "List" {
        let items = match value {
            Some(OptionValue::List(items)) => items.clone(),
            Some(OptionValue::Word(one) | OptionValue::Text(one)) => vec![one.clone()],
            Some(_) => return None,
            // The only default that isn't empty is the text `\N`.
            None if unset == "[]" => Vec::new(),
            None => vec!["\\N".to_string()],
        };
        return Some(list(items.iter().map(|item| string(item))));
    }
    let text = match value {
        Some(OptionValue::Word(text) | OptionValue::Text(text)) => text.clone(),
        Some(_) => return None,
        // Defaults are kept escaped as in a JSON string.
        None => serde_json::from_str(&format!("\"{unset}\"")).ok()?,
    };
    match ty {
        "Boolean" if text.eq_ignore_ascii_case("TRUE") => Some("true".to_string()),
        "Boolean" if text.eq_ignore_ascii_case("FALSE") => Some("false".to_string()),
        "Boolean" => None,
        "Integer" | "Long" if text.is_empty() || text.eq_ignore_ascii_case("NULL") => {
            Some("null".to_string())
        }
        "Integer" | "Long" => text.parse::<i64>().ok().map(|n| n.to_string()),
        _ if property == "FILE_EXTENSION" && text.is_empty() => Some("null".to_string()),
        // The keyword, however it was written.
        _ if text.eq_ignore_ascii_case("NONE")
            && [
                "ESCAPE",
                "ESCAPE_UNENCLOSED_FIELD",
                "FIELD_OPTIONALLY_ENCLOSED_BY",
            ]
            .contains(&property) =>
        {
            Some(string("NONE"))
        }
        _ => Some(string(&text)),
    }
}

fn file_format(stored: &CatalogObject) -> Option<String> {
    let written = kept_options(stored, "FILE_FORMAT")?;
    if let Some(format) = found(&written, "FORMAT_NAME") {
        let (OptionValue::Word(format) | OptionValue::Text(format)) = format else {
            return None;
        };
        let kind = ("type", string("FORMAT_REF"));
        return Some(object(vec![kind, ("format_name", string(format))]));
    }
    let kind = match found(&written, "TYPE") {
        Some(OptionValue::Word(kind) | OptionValue::Text(kind)) => kind.to_ascii_uppercase(),
        Some(_) => return None,
        None => "CSV".to_string(),
    };
    let (_, properties) = FORMATS.iter().find(|(name, _)| *name == kind)?;
    let mut fields = vec![("type", string(&kind))];
    let known = if kind == "CSV" {
        &TABLE_STAGE_FORMAT[..]
    } else {
        stage_format(&kind)
    };
    for field in properties.split_whitespace() {
        let property = known
            .iter()
            .find(|property| property.0.eq_ignore_ascii_case(field))?;
        let unset = stage_unset(&kind, *property);
        fields.push((field, json(&written, *property, unset)?));
    }
    Some(object(fields))
}

/// The object of the properties of the kept list `key`.
fn typed(
    stored: &CatalogObject,
    key: &str,
    properties: &[StageProperty],
) -> Option<Vec<(String, String)>> {
    let written = kept_options(stored, key)?;
    properties
        .iter()
        .map(|&property| {
            let value = json(&written, property, property.2)?;
            Some((property.0.to_ascii_lowercase(), value))
        })
        .collect()
}

fn named(fields: &[(String, String)]) -> Vec<(&str, String)> {
    fields
        .iter()
        .map(|(name, value)| (name.as_str(), value.clone()))
        .collect()
}

fn directory_table(stored: &CatalogObject) -> Option<String> {
    let fields = typed(stored, "DIRECTORY", &STAGE_DIRECTORY)?;
    let [enable, auto_refresh] = <[_; 2]>::try_from(named(&fields)).ok()?;
    // The API has this one and `DESCRIBE STAGE` doesn't.
    let written = kept_options(stored, "DIRECTORY")?;
    let property = ("REFRESH_ON_CREATE", "Boolean", "true");
    let refresh_on_create = json(&written, property, property.2)?;
    Some(object(vec![
        enable,
        ("refresh_on_create", refresh_on_create),
        auto_refresh,
        ("notification_integration", "null".to_string()),
        ("aws_sns_topic", "null".to_string()),
    ]))
}

/// The object of the stage whose row of `SHOW STAGES` is `row`.
pub(crate) fn stage(row: &Row<'_>, stored: &CatalogObject) -> String {
    let property = |key: &str| stored.properties.get(key).map(String::as_str);
    let modifiers = property("MODIFIERS").unwrap_or_default();
    let temporary = modifiers
        .split(' ')
        .any(|w| ["TEMPORARY", "TEMP"].contains(&w));
    let present = |column: &str| Some(row.text(column)).filter(|c| !c.is_empty());
    // `Y` or `N`, or NULL where the kept text can't be read.
    let yes = |column: &str| match row.text(column) {
        "Y" => "true".to_string(),
        "N" => "false".to_string(),
        _ => "null".to_string(),
    };
    let copy = typed(stored, "COPY_OPTIONS", &TABLE_STAGE_COPY);
    let options = [
        ("directory_table", directory_table(stored)),
        ("file_format", file_format(stored)),
        ("copy_options", copy.map(|fields| object(named(&fields)))),
    ];
    let mut fields = vec![
        // In quotes where a database's name would be, unlike a table's.
        ("name", name(row.text("name"))),
        (
            "kind",
            string(if temporary { "TEMPORARY" } else { "PERMANENT" }),
        ),
        // Empty for an internal stage.
        ("url", string(property("URL").unwrap_or_default())),
        ("endpoint", optional(present("endpoint"))),
        (
            "storage_integration",
            optional(property("STORAGE_INTEGRATION")),
        ),
        ("comment", optional(present("comment"))),
        // No value of a key is kept.
        ("credentials", "null".to_string()),
        ("encryption", "null".to_string()),
    ];
    fields.extend(
        options
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?))),
    );
    fields.extend([
        ("created_on", time(row.value("created_on"))),
        ("has_credentials", yes("has_credentials")),
        ("has_encryption_key", yes("has_encryption_key")),
        ("owner", string(row.text("owner"))),
        ("owner_role_type", string(row.text("owner_role_type"))),
        ("region", optional(present("region"))),
        ("cloud", optional(present("cloud"))),
    ]);
    object(fields)
}
