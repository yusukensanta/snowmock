//! The object of one view for `SHOW AS RESOURCE VIEWS` (`as_resource.rs`):
//! what `SHOW VIEWS` says of it, and its columns and query from the stored
//! definition. Fields in Snowflake's order; one that snowmock keeps nothing
//! for is left out.

use snowmock_catalog::{CatalogObject, information_schema, typed};
use snowmock_core::SfResult;

use crate::as_resource::{Row, list, object, optional, string, time};

fn column(name: &str, comment: Option<&str>, datatype: &str) -> String {
    object(vec![
        ("name", string(name)),
        ("comment", optional(comment)),
        ("datatype", string(datatype)),
    ])
}

/// The object of the view whose row of `SHOW VIEWS` is `row`. `stored` is
/// `None` for a view of `INFORMATION_SCHEMA`, which has no statement.
pub(crate) fn view(row: &Row<'_>, stored: Option<&CatalogObject>) -> SfResult<String> {
    let name = row.text("name");
    let (columns, select, modifiers) = if let Some(view) = stored {
        let columns = typed::listed_view_columns(view)?.unwrap_or_default();
        let columns = columns
            .iter()
            .map(|c| column(&c.name, c.comment.as_deref(), &c.ty.to_string()))
            .collect::<Vec<_>>();
        // `CREATE VIEW` also takes clauses that the reader of definitions
        // doesn't: such a view is listed without its query on its own.
        let mut select = view
            .definition
            .as_deref()
            .and_then(|d| snowmock_sql::view_query(d).ok());
        // The reader of definitions leaves the `;` off, which Snowflake
        // keeps (recorded 2026-12-29).
        if let Some(select) = &mut select
            && row.text("text").trim_end().ends_with(';')
            && !select.ends_with(';')
        {
            select.push(';');
        }
        let modifiers = view.properties.get("MODIFIERS").map(String::as_str);
        (columns, select, modifiers.unwrap_or_default())
    } else {
        let own = information_schema::VIEWS.iter().find(|v| v.name == name);
        let columns = own.map(|v| v.columns).unwrap_or_default();
        let columns = columns
            .iter()
            .map(|c| column(c.name, None, &c.declared.to_string()))
            .collect();
        (columns, None, "")
    };
    let has = |word| modifiers.split(' ').any(|w| w == word);
    let temporary = has("TEMPORARY") || has("TEMP") || has("VOLATILE");
    let comment = Some(row.text("comment")).filter(|c| !c.is_empty());
    let created = stored.and_then(|_| row.value("created_on"));
    Ok(object(vec![
        // Not in quotes, as with a table.
        ("name", string(name)),
        ("secure", (row.text("is_secure") == "true").to_string()),
        (
            "kind",
            string(if temporary { "TEMPORARY" } else { "PERMANENT" }),
        ),
        ("recursive", has("RECURSIVE").to_string()),
        ("columns", list(columns.into_iter())),
        ("comment", optional(comment)),
        // The whole statement, and what follows its `AS`.
        ("query", string(row.text("text"))),
        ("select_query", optional(select.as_deref())),
        ("change_tracking", "false".to_string()),
        ("created_on", time(created)),
        ("database_name", string(row.text("database_name"))),
        ("schema_name", string(row.text("schema_name"))),
        ("owner", string(row.text("owner"))),
        ("owner_role_type", string(row.text("owner_role_type"))),
    ]))
}
