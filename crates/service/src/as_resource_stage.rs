//! The object of one stage for `SHOW AS RESOURCE STAGES` (`as_resource.rs`).
//! snowmock keeps a stage's options as the text the statement had, and nothing
//! of their defaults, so this has only what it knows: no file format, copy
//! options or directory table. Fields in Snowflake's order.

use snowmock_catalog::CatalogObject;

use crate::as_resource::{Row, name, object, optional, string, time};

/// The object of the stage whose row of `SHOW STAGES` is `row`.
pub(crate) fn stage(row: &Row<'_>, stored: &CatalogObject) -> String {
    let property = |key: &str| stored.properties.get(key).map(String::as_str);
    let modifiers = property("MODIFIERS").unwrap_or_default();
    let temporary = modifiers
        .split(' ')
        .any(|w| ["TEMPORARY", "TEMP"].contains(&w));
    let comment = Some(row.text("comment")).filter(|c| !c.is_empty());
    object(vec![
        // In quotes where a database's name would be, unlike a table's.
        ("name", name(row.text("name"))),
        (
            "kind",
            string(if temporary { "TEMPORARY" } else { "PERMANENT" }),
        ),
        // Empty for an internal stage.
        ("url", string(property("URL").unwrap_or_default())),
        (
            "storage_integration",
            optional(property("STORAGE_INTEGRATION")),
        ),
        ("comment", optional(comment)),
        ("created_on", time(row.value("created_on"))),
        ("owner", string(row.text("owner"))),
        ("owner_role_type", string(row.text("owner_role_type"))),
    ])
}
