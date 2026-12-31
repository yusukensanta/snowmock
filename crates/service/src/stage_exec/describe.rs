//! `DESCRIBE STAGE` and `SHOW STAGES`: the options of a stage with their defaults. A stage keeps
//! each list of options as the text of its statement, which is read here
//! (recorded 2026-12-30, #1317).

use std::collections::BTreeSet;

use snowmock_catalog::CatalogObject;
use snowmock_catalog::show::{
    DESCRIBE_TABLE_STAGE, SHOW_STAGES, STAGE_DIRECTORY, STAGE_MATCH_BY_COLUMN_NAME, ShowResult,
    StageProperty, TABLE_STAGE_COPY, stage_format, stage_unset,
};
use snowmock_core::Value;
use snowmock_sql::stage::{OptionValue, Options, format_options};

use super::named_format;

/// The list of options that the stage keeps under `key`, empty when it has
/// none. `None` when the kept text can't be read, so that nothing is made up
/// for it. A statement keeps any text in parentheses for some of these.
pub(crate) fn options(stage: &CatalogObject, key: &str) -> Option<Options> {
    let Some(text) = stage.properties.get(key) else {
        return Some(Vec::new());
    };
    if text.starts_with('(') {
        format_options(text).ok()
    } else if key == "FILE_FORMAT" {
        // A version up to v0.14.13 kept the bare name of a file format.
        format_options(&named_format(text)).ok()
    } else {
        None
    }
}

fn found<'a>(options: &'a Options, key: &str) -> Option<&'a OptionValue> {
    options.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// A text as Snowflake lists it: escaped as in a JSON string.
fn escaped(text: &str) -> String {
    let json = serde_json::Value::from(text).to_string();
    json.get(1..json.len() - 1).unwrap_or_default().to_string()
}

/// The value of a property of type `ty` as `DESCRIBE STAGE` shows it.
fn shown(property: &str, ty: &str, value: &OptionValue) -> String {
    let text = match value {
        OptionValue::Word(text) | OptionValue::Text(text) => text,
        OptionValue::List(items) => return list(items),
        OptionValue::Options(_) | OptionValue::Bind(_) => return String::new(),
    };
    match ty {
        "Boolean" => text.to_ascii_lowercase(),
        "Integer" | "Long" if text.eq_ignore_ascii_case("NULL") => String::new(),
        "Integer" | "Long" => text
            .parse::<i128>()
            .map_or_else(|_| escaped(text), |n| n.to_string()),
        "List" => list(std::slice::from_ref(text)),
        // Where the property takes the keyword `NONE`.
        _ if text.eq_ignore_ascii_case("NONE")
            && [
                "ESCAPE",
                "ESCAPE_UNENCLOSED_FIELD",
                "FIELD_OPTIONALLY_ENCLOSED_BY",
                "MATCH_BY_COLUMN_NAME",
            ]
            .contains(&property) =>
        {
            "NONE".to_string()
        }
        _ => escaped(text),
    }
}

fn list(items: &[String]) -> String {
    let items: Vec<String> = items.iter().map(|item| escaped(item)).collect();
    format!("[{}]", items.join(", "))
}

fn row(parent: &str, property: &str, ty: &str, value: &str, default: &str) -> Vec<Value> {
    [parent, property, ty, value, default]
        .map(Value::text)
        .to_vec()
}

/// The rows of `STAGE_FILE_FORMAT`; none when the kept text can't be read.
fn format_rows(stage: &CatalogObject) -> Vec<Vec<Value>> {
    const PARENT: &str = "STAGE_FILE_FORMAT";
    const TYPE: StageProperty = ("TYPE", "String", "CSV");
    let Some(written) = options(stage, "FILE_FORMAT") else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    let mut push = |(property, ty, default): StageProperty, unset: &str| {
        let value = found(&written, property).map(|value| shown(property, ty, value));
        let value = value.as_deref().unwrap_or(unset);
        rows.push(row(PARENT, property, ty, value, default));
    };
    // Beside a name, only what the statement wrote is listed.
    if found(&written, "FORMAT_NAME").is_some() {
        if found(&written, "TYPE").is_some() {
            push(TYPE, "");
        }
        push(("FORMAT_NAME", "String", ""), "");
        let mut listed = BTreeSet::new();
        for kind in ["CSV", "JSON", "AVRO", "ORC", "PARQUET", "XML"] {
            for &property in stage_format(kind) {
                if found(&written, property.0).is_some() && listed.insert(property.0) {
                    push(property, "");
                }
            }
        }
        return rows;
    }
    let kind = found(&written, "TYPE").map(|value| shown("TYPE", "String", value));
    let kind = kind.unwrap_or_else(|| "CSV".to_string());
    push(TYPE, "CSV");
    for &property in stage_format(&kind.to_ascii_uppercase()) {
        push(property, stage_unset(&kind, property));
    }
    rows
}

/// `DESCRIBE STAGE`. No value of a key is kept, and none is listed. A list of
/// options that can't be read has no rows.
pub(crate) fn describe_stage(stage: &CatalogObject) -> ShowResult {
    let mut rows = format_rows(stage);
    let mut push = |parent: &str, written: &Options, (property, ty, default): StageProperty| {
        let value = found(written, property).map(|value| shown(property, ty, value));
        let value = value.as_deref().unwrap_or(default);
        rows.push(row(parent, property, ty, value, default));
    };

    if let Some(copy) = options(stage, "COPY_OPTIONS") {
        // Listed only when the statement set it.
        let by_name = STAGE_MATCH_BY_COLUMN_NAME;
        let by_name = found(&copy, by_name.0).map(|_| by_name);
        for property in TABLE_STAGE_COPY.into_iter().chain(by_name) {
            push("STAGE_COPY_OPTIONS", &copy, property);
        }
    }

    let url = stage.properties.get("URL");
    // A JSON array of the one URL, and nothing for an internal stage.
    let location = url.map_or_else(String::new, |url| {
        serde_json::Value::from(vec![url.as_str()]).to_string()
    });
    rows.push(row("STAGE_LOCATION", "URL", "String", &location, ""));
    // The scheme counts in any case.
    let amazon = url.is_some_and(|url| url.to_ascii_lowercase().starts_with("s3"));
    // What Snowflake lists of given credentials, or with a storage
    // integration, isn't recorded.
    let own = ["CREDENTIALS", "STORAGE_INTEGRATION"]
        .iter()
        .any(|key| stage.properties.contains_key(*key));
    if amazon && !own {
        rows.push(row("STAGE_CREDENTIALS", "AWS_KEY_ID", "String", "", ""));
    }

    if let Some(directory) = options(stage, "DIRECTORY") {
        for (property, ty, default) in STAGE_DIRECTORY {
            let value = found(&directory, property).map(|value| shown(property, ty, value));
            let value = value.as_deref().unwrap_or(default);
            rows.push(row("DIRECTORY", property, ty, value, default));
        }
    }
    if amazon {
        let property = "USE_PRIVATELINK_ENDPOINT";
        rows.push(row("PRIVATELINK", property, "Boolean", "false", "false"));
    }
    ShowResult {
        columns: DESCRIBE_TABLE_STAGE,
        rows,
    }
}

/// The value of `key` in the kept list `list`, in upper case, empty when the
/// list doesn't have it; `None` when the list can't be read.
fn in_list(stage: &CatalogObject, list: &str, key: &str) -> Option<String> {
    let options = options(stage, list)?;
    Some(match found(&options, key) {
        Some(OptionValue::Word(value) | OptionValue::Text(value)) => value.to_ascii_uppercase(),
        _ => String::new(),
    })
}

/// The row of `SHOW STAGES` for a stage. A column is NULL where the kept text
/// that it comes from can't be read.
fn show_row(stage: &CatalogObject) -> Vec<Value> {
    let property = |key: &str| stage.properties.get(key).map(String::as_str);
    let yes = |yes: bool| Value::text(if yes { "Y" } else { "N" });
    let url = property("URL");
    let scheme = url.and_then(|url| url.split_once("://"));
    let scheme = scheme.map(|(scheme, _)| scheme.to_ascii_lowercase());
    // Recorded for `s3` and `azure`.
    let (cloud, region) = match scheme.as_deref() {
        Some("s3") => (Some("AWS"), None),
        Some("azure") => (Some("AZURE"), Some("unknown")),
        _ => (None, None),
    };
    let temporary = property("MODIFIERS")
        .unwrap_or_default()
        .split(' ')
        .any(|word| ["TEMPORARY", "TEMP"].contains(&word));
    let kind = if url.is_some() {
        Some("EXTERNAL".to_string())
    } else {
        in_list(stage, "ENCRYPTION", "TYPE").map(|encryption| {
            let mut kind = "INTERNAL".to_string();
            if encryption == "SNOWFLAKE_SSE" {
                kind.push_str(" NO CSE");
            }
            if temporary {
                kind.push_str(" TEMPORARY");
            }
            kind
        })
    };
    let enabled = in_list(stage, "DIRECTORY", "ENABLE").map(|enabled| yes(enabled == "TRUE"));
    let keyed = in_list(stage, "ENCRYPTION", "MASTER_KEY").map(|key| !key.is_empty());
    vec![
        Value::timestamp_ltz(stage.created_on),
        Value::text(&stage.key.name),
        Value::opt_text(stage.key.database.clone()),
        Value::opt_text(stage.key.schema.clone()),
        Value::text(url.unwrap_or_default()),
        yes(property("CREDENTIALS").is_some()),
        keyed.map_or(Value::Null, yes),
        Value::text(&stage.owner),
        Value::text(stage.comment.clone().unwrap_or_default()),
        Value::opt_text(region.map(str::to_string)),
        Value::opt_text(kind),
        Value::opt_text(cloud.map(str::to_string)),
        Value::Null,
        Value::opt_text(property("STORAGE_INTEGRATION").map(str::to_string)),
        Value::Null,
        Value::text("ROLE"),
        enabled.unwrap_or(Value::Null),
    ]
}

/// The `DIRECTORY` option of a stage after an `ALTER` that sets `new`: the
/// properties that it doesn't name stay, and a stage without the option has
/// `ENABLE = FALSE` (recorded 2026-12-31, #1574). `None` where `new` is to be
/// kept as it is: it names nothing, or one of the two can't be read.
pub(crate) fn merged_directory(old: Option<&str>, new: &str) -> Option<String> {
    let words = |text: &str| -> Option<Vec<(String, String)>> {
        let options = format_options(text).ok()?;
        options
            .into_iter()
            .map(|(key, value)| match value {
                OptionValue::Word(word) => Some((key, word)),
                // Stored text is read back as it is, so it needs no escapes.
                OptionValue::Text(text) => Some((key, format!("'{text}'"))),
                _ => None,
            })
            .collect()
    };
    let new = words(new).filter(|new| !new.is_empty())?;
    let mut merged = match old {
        Some(old) => words(old)?,
        None => vec![("ENABLE".to_string(), "FALSE".to_string())],
    };
    for (key, value) in new {
        match merged.iter_mut().find(|(kept, _)| *kept == key) {
            Some(kept) => kept.1 = value,
            None => merged.push((key, value)),
        }
    }
    let written: Vec<String> = merged
        .iter()
        .map(|(key, value)| format!("{key} = {value}"))
        .collect();
    Some(format!("({})", written.join(" ")))
}

/// Whether the stage can have a directory table: not without the option, or with
/// `ENABLE = FALSE`. One without `ENABLE` is what an `ALTER` of v0.24.0 or earlier
/// left, which replaced the option (#1574).
pub(crate) fn may_have_directory(stage: &CatalogObject) -> bool {
    stage.properties.contains_key("DIRECTORY")
        && in_list(stage, "DIRECTORY", "ENABLE").is_none_or(|enabled| enabled != "FALSE")
}

/// `SHOW STAGES` of these stages.
pub(crate) fn show_stages(stages: &[CatalogObject]) -> ShowResult {
    ShowResult {
        columns: SHOW_STAGES,
        rows: stages.iter().map(show_row).collect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;

    use snowmock_catalog::ObjectKey;
    use snowmock_core::Timestamp;

    use super::*;

    fn stage(properties: &[(&str, &str)]) -> CatalogObject {
        CatalogObject {
            key: ObjectKey {
                kind: "STAGE".to_string(),
                database: Some("D".to_string()),
                schema: Some("S".to_string()),
                name: "ST".to_string(),
                signature: String::new(),
            },
            subtype: None,
            created_on: Timestamp::from_micros(0),
            owner: "PUBLIC".to_string(),
            comment: None,
            properties: properties
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect::<BTreeMap<_, _>>(),
            definition: None,
        }
    }

    /// `property=value` of the rows of `parent`.
    fn listed(stage: &CatalogObject, parent: &str) -> Vec<String> {
        describe_stage(stage)
            .rows
            .iter()
            .filter(|row| row[0] == Value::text(parent))
            .map(|row| match (&row[1], &row[3]) {
                (Value::Text(property), Value::Text(value)) => format!("{property}={value}"),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_bare_format_name_of_an_old_version_is_read() {
        let old = stage(&[("FILE_FORMAT", "FF")]);
        assert_eq!(listed(&old, "STAGE_FILE_FORMAT"), ["FORMAT_NAME=FF"]);
    }

    #[test]
    fn text_that_cannot_be_read_has_no_rows() {
        let deep = "(a=".repeat(100_000) + "1" + &")".repeat(100_000);
        for text in ["(SIZE_LIMIT=-1)", "('a')", "5", deep.as_str()] {
            let odd = stage(&[("COPY_OPTIONS", text), ("DIRECTORY", text)]);
            assert!(listed(&odd, "STAGE_COPY_OPTIONS").is_empty(), "{text:.20}");
            assert!(listed(&odd, "DIRECTORY").is_empty(), "{text:.20}");
            assert_eq!(listed(&odd, "STAGE_FILE_FORMAT").len(), 24);
            assert_eq!(listed(&odd, "STAGE_LOCATION"), ["URL="]);
        }
        let odd = stage(&[("FILE_FORMAT", "(FORMAT_NAME = '\"a' b\"')")]);
        assert_eq!(listed(&odd, "STAGE_FILE_FORMAT"), Vec::<String>::new());
        assert_eq!(listed(&odd, "STAGE_COPY_OPTIONS").len(), 7);
    }

    #[test]
    fn a_value_that_starts_with_a_parenthesis_is_a_value() {
        let odd = stage(&[("FILE_FORMAT", "(NULL_IF='(a)')")]);
        let rows = listed(&odd, "STAGE_FILE_FORMAT");
        assert!(rows.contains(&"NULL_IF=[(a)]".to_string()), "{rows:?}");
    }

    #[test]
    fn a_type_beside_a_name_comes_first_and_the_scheme_has_any_case() {
        let both = stage(&[
            ("FILE_FORMAT", "(FORMAT_NAME='ff' TYPE=CSV SKIP_HEADER=1)"),
            ("URL", "S3://b/"),
        ]);
        assert_eq!(
            listed(&both, "STAGE_FILE_FORMAT"),
            ["TYPE=CSV", "FORMAT_NAME=ff", "SKIP_HEADER=1"]
        );
        assert_eq!(listed(&both, "STAGE_CREDENTIALS"), ["AWS_KEY_ID="]);
    }
}
