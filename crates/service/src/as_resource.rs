//! `SHOW AS RESOURCE`: each row of a `SHOW` as the object of the REST API
//! (`docs/internals/rest-api.md`), which `rest.rs` of the server answers with
//! too. The fields are Snowflake's, in its order; one that snowmock keeps
//! nothing for is left out.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use snowmock_catalog::constraint::is_alive;
use snowmock_catalog::{CatalogObject, Table, information_schema};
use snowmock_core::civil::timestamp_text;
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_sql::Compiled;

use crate::Column;
use crate::as_resource_routine;
use crate::as_resource_stage;
use crate::as_resource_table;
use crate::as_resource_task;
use crate::as_resource_view;
use crate::as_resource_warehouse;
use crate::catalog_exec::{CatalogExec, Output};

/// The one column.
const COLUMN: &str = "As Resource";

/// What the rows of a `SHOW` are of.
#[derive(Clone, Copy)]
enum Of {
    Database,
    Schema,
    Table,
    View,
    Stage,
    Task,
    Warehouse,
    /// A function or a procedure.
    Routine(&'static str),
}

/// One object of the rows of a `SHOW`.
pub(crate) struct Row<'a> {
    columns: &'a [Column],
    values: &'a [Value],
}

impl Row<'_> {
    pub(crate) fn value(&self, column: &str) -> Option<&Value> {
        let at = self.columns.iter().position(|c| c.name == column)?;
        self.values.get(at)
    }

    /// A number as JSON has it; 0 for none.
    pub(crate) fn number(&self, column: &str) -> String {
        match self.value(column) {
            Some(Value::Number { unscaled, .. }) => unscaled.to_string(),
            Some(Value::Text(text)) => text.parse::<u64>().unwrap_or_default().to_string(),
            _ => "0".to_string(),
        }
    }

    pub(crate) fn text(&self, column: &str) -> &str {
        match self.value(column) {
            Some(Value::Text(text)) => text,
            _ => "",
        }
    }
}

/// A JSON string.
pub(crate) fn string(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// A name as the API writes it: in quotes when it has not the shape of an
/// identifier, with the quotes in it as they are. Lower case alone needs none
/// (recorded 2026-12-28).
pub(crate) fn name(text: &str) -> String {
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
pub(crate) fn time(value: Option<&Value>) -> String {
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

/// A string, or `null` for none.
pub(crate) fn optional(text: Option<&str>) -> String {
    text.map_or_else(|| "null".to_string(), string)
}

pub(crate) fn list(values: impl Iterator<Item = String>) -> String {
    format!("[{}]", values.collect::<Vec<_>>().join(","))
}

/// A JSON object of these fields, in their order.
pub(crate) fn object(fields: Vec<(&str, String)>) -> String {
    let fields: Vec<String> = fields
        .into_iter()
        .map(|(name, value)| format!("{}:{value}", string(name)))
        .collect();
    format!("{{{}}}", fields.join(","))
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

/// The objects of a type in a schema, by database and schema.
type Beside = BTreeMap<(String, String), Vec<CatalogObject>>;

impl CatalogExec<'_> {
    /// The objects of `kind` in a schema, read once for all the rows of it.
    fn beside<'a>(
        &self,
        read: &'a mut Beside,
        kind: &str,
        database: &str,
        schema: &str,
    ) -> SfResult<&'a [CatalogObject]> {
        Ok(
            match read.entry((database.to_string(), schema.to_string())) {
                Entry::Occupied(within) => within.into_mut(),
                Entry::Vacant(within) => {
                    within.insert(self.store.objects(kind, Some(database), Some(schema))?)
                }
            },
        )
    }

    /// The object of the table of a row, unless it is gone since the `SHOW`.
    fn table_resource(
        &self,
        row: &Row<'_>,
        tables: &mut BTreeMap<(String, String), Vec<Table>>,
    ) -> SfResult<Option<String>> {
        let (database, schema) = (row.text("database_name"), row.text("schema_name"));
        let within = match tables.entry((database.to_string(), schema.to_string())) {
            Entry::Occupied(within) => within.into_mut(),
            Entry::Vacant(within) => {
                within.insert(self.store.tables(Some(database), Some(schema))?)
            }
        };
        // Another session may have dropped it since the `SHOW`.
        let name = row.text("name");
        let Some(found) = within.iter().find(|t| t.name == name) else {
            return Ok(None);
        };
        let mut found = found.clone();
        let mut keys = Vec::new();
        for key in std::mem::take(&mut found.constraints) {
            // One whose table is gone is no key any more.
            if is_alive(self.store, &key)? {
                keys.push(key);
            }
        }
        found.constraints = keys;
        Ok(Some(as_resource_table::table(row, &found)))
    }

    /// The object of the function or procedure of a row, unless it has none
    /// here.
    fn routine_resource(
        &self,
        row: &Row<'_>,
        kind: &str,
        read: &mut Beside,
    ) -> SfResult<Option<String>> {
        let database = row.text("catalog_name");
        let schema = row.text("schema_name");
        let within = self.beside(read, kind, database, schema)?;
        // Gone since the `SHOW`.
        let Some(found) = within.iter().find(|r| as_resource_routine::is_of(row, r)) else {
            return Ok(None);
        };
        // An external or data metric function is listed elsewhere by the API.
        if found.subtype.is_some() || !as_resource_routine::is_described(found) {
            let routine = format!("{database}.{schema}.{}", row.text("name"));
            tracing::warn!(%routine, "left out: the REST API cannot show it");
            return Ok(None);
        }
        Ok(Some(as_resource_routine::routine(row, found)))
    }

    /// `SHOW AS RESOURCE DATABASES | SCHEMAS | TABLES | VIEWS | STAGES | TASKS |
    /// WAREHOUSES | PROCEDURES | USER FUNCTIONS`: the rows of `shown`, that `SHOW`.
    pub(crate) fn show_as_resource(&mut self, shown: Compiled) -> SfResult<Output> {
        let of = match shown {
            Compiled::ShowDatabases(_) => Of::Database,
            Compiled::ShowSchemas { .. } => Of::Schema,
            Compiled::ShowTables { .. } => Of::Table,
            Compiled::ShowObjects { ty, .. } if ty.name == "VIEW" => Of::View,
            Compiled::ShowObjects { ty, .. } if ty.name == "STAGE" => Of::Stage,
            Compiled::ShowObjects { ty, .. } if ty.name == "TASK" => Of::Task,
            Compiled::ShowObjects { ty, .. } if ty.name == "FUNCTION" => Of::Routine("FUNCTION"),
            Compiled::ShowObjects { ty, .. } if ty.name == "PROCEDURE" => Of::Routine("PROCEDURE"),
            Compiled::ShowObjects { ty, .. } if ty.name == "WAREHOUSE" => Of::Warehouse,
            _ => return Err(SfError::internal("SHOW AS RESOURCE of an unknown kind")),
        };
        let listed = self.run(shown)?;
        let mut rows = Vec::with_capacity(listed.rows.len());
        // The tables of each schema that a row names, as the `SHOW` read them.
        let mut tables = BTreeMap::new();
        let mut views = BTreeMap::new();
        let mut stages = BTreeMap::new();
        let mut tasks = BTreeMap::new();
        let mut graphs = BTreeMap::new();
        let mut routines = BTreeMap::new();
        let warehouses = match of {
            Of::Warehouse => self.store.objects("WAREHOUSE", None, None)?,
            _ => Vec::new(),
        };
        for values in &listed.rows {
            let row = Row {
                columns: &listed.columns,
                values,
            };
            let text = match of {
                Of::Database => object(container(&row, false)),
                Of::Schema => object(container(&row, true)),
                Of::Table => match self.table_resource(&row, &mut tables)? {
                    Some(text) => text,
                    None => continue,
                },
                Of::View => {
                    let (database, schema) = (row.text("database_name"), row.text("schema_name"));
                    let within = self.beside(&mut views, "VIEW", database, schema)?;
                    let name = row.text("name");
                    let found = within.iter().find(|v| v.key.name == name);
                    // Gone since the `SHOW`, unless it is one that no statement made.
                    if found.is_none() && schema != information_schema::SCHEMA {
                        continue;
                    }
                    as_resource_view::view(&row, found)?
                }
                Of::Stage => {
                    let (database, schema) = (row.text("database_name"), row.text("schema_name"));
                    let within = self.beside(&mut stages, "STAGE", database, schema)?;
                    let name = row.text("name");
                    // Gone since the `SHOW`.
                    let Some(found) = within.iter().find(|s| s.key.name == name) else {
                        continue;
                    };
                    as_resource_stage::stage(&row, found)
                }
                Of::Task => {
                    let (database, schema) = (row.text("database_name"), row.text("schema_name"));
                    let within = self.beside(&mut tasks, "TASK", database, schema)?;
                    let name = row.text("name");
                    // Gone since the `SHOW`.
                    let Some(found) = within.iter().find(|t| t.key.name == name) else {
                        continue;
                    };
                    let after = self.predecessor_names(found)?;
                    let graph = graphs
                        .entry((database.to_string(), schema.to_string()))
                        .or_insert_with(|| as_resource_task::Graph::of(within));
                    as_resource_task::task(&row, found, &after, graph)
                }
                Of::Routine(kind) => match self.routine_resource(&row, kind, &mut routines)? {
                    Some(text) => text,
                    None => continue,
                },
                Of::Warehouse => {
                    let name = row.text("name");
                    // Gone since the `SHOW`.
                    let Some(found) = warehouses.iter().find(|w| w.key.name == name) else {
                        continue;
                    };
                    as_resource_warehouse::warehouse(&row, found)
                }
            };
            rows.push(vec![Value::Text(text)]);
        }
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
