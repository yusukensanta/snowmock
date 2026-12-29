//! `SHOW AS RESOURCE`: each row of a `SHOW` as the object of the REST API
//! (`docs/internals/rest-api.md`), which `rest.rs` of the server answers with
//! too. The fields are Snowflake's, in its order; one that snowmock keeps
//! nothing for is left out.

use snowmock_core::civil::timestamp_text;
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_sql::Compiled;

use crate::Column;
use crate::catalog_exec::{CatalogExec, Output};

/// The one column.
const COLUMN: &str = "As Resource";

/// One object of the rows of a `SHOW`.
struct Row<'a> {
    columns: &'a [Column],
    values: &'a [Value],
}

impl Row<'_> {
    fn value(&self, column: &str) -> Option<&Value> {
        let at = self.columns.iter().position(|c| c.name == column)?;
        self.values.get(at)
    }

    fn text(&self, column: &str) -> &str {
        match self.value(column) {
            Some(Value::Text(text)) => text,
            _ => "",
        }
    }
}

/// A JSON string.
fn string(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// A name as the API writes it: in quotes when it has not the shape of an
/// identifier, with the quotes in it as they are. Lower case alone needs none
/// (recorded 2026-12-28).
fn name(text: &str) -> String {
    let mut chars = text.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if plain {
        string(text)
    } else {
        string(&format!("\"{text}\""))
    }
}

/// `2026-12-28T20:45:29.320+00:00`, from a time to the nanosecond.
fn time(value: Option<&Value>) -> String {
    let Some(Value::TimestampLtz(nanos)) = value else {
        return "null".to_string();
    };
    let text = timestamp_text(*nanos - nanos.rem_euclid(1_000_000));
    let (seconds, fraction) = text.split_once('.').unwrap_or((&text, ""));
    string(&format!(
        "{}.{fraction:0<3.3}+00:00",
        seconds.replace(' ', "T")
    ))
}

/// The object of a row of `SHOW DATABASES`, or with `of_a_schema` of
/// `SHOW SCHEMAS`: the two have most of their fields.
fn container(row: &Row<'_>, of_a_schema: bool) -> Vec<(&'static str, String)> {
    let yes = |column| (row.text(column) == "Y").to_string();
    // `kind` of the `SHOW` is another thing: what is transient has it in `options`.
    let transient = row.text("options") == "TRANSIENT";
    let comment = match row.text("comment") {
        "" => "null".to_string(),
        comment => string(comment),
    };
    let days: u64 = row.text("retention_time").parse().unwrap_or_default();
    let mut fields = vec![
        ("created_on", time(row.value("created_on"))),
        ("name", name(row.text("name"))),
        (
            "kind",
            string(if transient { "TRANSIENT" } else { "PERMANENT" }),
        ),
        ("is_default", yes("is_default")),
        ("is_current", yes("is_current")),
    ];
    // Which database a schema is in is never in quotes.
    fields.push(if of_a_schema {
        ("database_name", string(row.text("database_name")))
    } else {
        ("origin", string(row.text("origin")))
    });
    fields.extend([
        ("owner", string(row.text("owner"))),
        ("comment", comment),
        ("options", string(row.text("options"))),
    ]);
    if of_a_schema {
        // Managed access is not kept: no statement can ask for it.
        fields.push(("managed_access", "false".to_string()));
    }
    fields.extend([
        ("retention_time", days.to_string()),
        // Nothing that was dropped is listed, and there are no budgets.
        ("dropped_on", "null".to_string()),
    ]);
    let budget = ("budget", "null".to_string());
    let owner_role_type = ("owner_role_type", string(row.text("owner_role_type")));
    fields.extend(if of_a_schema {
        [owner_role_type, budget]
    } else {
        [budget, owner_role_type]
    });
    fields.extend([
        ("data_retention_time_in_days", days.to_string()),
        ("object_visibility", "null".to_string()),
    ]);
    fields
}

impl CatalogExec<'_> {
    /// `SHOW AS RESOURCE DATABASES | SCHEMAS`: the rows of `shown`, that `SHOW`.
    pub(crate) fn show_as_resource(&mut self, shown: Compiled) -> SfResult<Output> {
        let of_a_schema = match shown {
            Compiled::ShowDatabases(_) => false,
            Compiled::ShowSchemas { .. } => true,
            _ => return Err(SfError::internal("SHOW AS RESOURCE of an unknown kind")),
        };
        let listed = self.run(shown)?;
        let rows = listed
            .rows
            .iter()
            .map(|values| {
                let row = Row {
                    columns: &listed.columns,
                    values,
                };
                let fields: Vec<String> = container(&row, of_a_schema)
                    .into_iter()
                    .map(|(name, value)| format!("{}:{value}", string(name)))
                    .collect();
                vec![Value::Text(format!("{{{}}}", fields.join(",")))]
            })
            .collect();
        Ok(Output {
            columns: vec![Column {
                name: COLUMN.to_string(),
                ty: SfType::TEXT,
                nullable: true,
            }],
            rows,
            scan: None,
        })
    }
}
