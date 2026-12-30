//! The object of one warehouse for `SHOW AS RESOURCE WAREHOUSES`
//! (`as_resource.rs`): the row of `SHOW WAREHOUSES`, and the parameters a
//! warehouse carries. Fields in Snowflake's order.

use snowmock_catalog::CatalogObject;
use snowmock_catalog::parameters::{self, ParamLevel};
use snowmock_catalog::show::ShowFilter;
use snowmock_core::Value;

use crate::as_resource::{Row, name, object, optional, string, time};

/// The object of the warehouse whose row of `SHOW WAREHOUSES` is `row`.
pub(crate) fn warehouse(row: &Row<'_>, stored: &CatalogObject) -> String {
    // The parameters in effect for it, as `SHOW PARAMETERS` gives them.
    let shown = parameters::show_parameters(
        ParamLevel::Warehouse,
        &[("WAREHOUSE", &stored.properties)],
        &ShowFilter::default(),
    );
    let parameter = |wanted: &str| {
        let found = shown.rows.iter().find_map(|r| match (&r[0], &r[1]) {
            (Value::Text(key), Value::Text(value)) if key == wanted => value.parse::<i64>().ok(),
            _ => None,
        });
        found.map_or_else(|| "null".to_string(), |v| v.to_string())
    };
    let text = |column| string(row.text(column));
    let number = |column| row.number(column);
    let yes = |column| (row.text(column) == "Y").to_string();
    let null = || "null".to_string();
    // `NULL` in the `SHOW` for some types of warehouse.
    let given = |column| optional(Some(row.text(column)).filter(|v| !v.is_empty()));
    let comment = Some(row.text("comment")).filter(|c| !c.is_empty());
    let monitor = Some(row.text("resource_monitor")).filter(|m| *m != "null");
    object(vec![
        ("name", name(row.text("name"))),
        ("warehouse_type", text("type")),
        ("warehouse_size", text("size")),
        ("generation", given("generation")),
        ("resource_constraint", given("resource_constraint")),
        // Of a statement, not of a warehouse: Snowflake lists neither.
        ("wait_for_completion", null()),
        ("max_cluster_count", number("max_cluster_count")),
        ("min_cluster_count", number("min_cluster_count")),
        ("scaling_policy", text("scaling_policy")),
        ("auto_suspend", number("auto_suspend")),
        ("auto_resume", text("auto_resume")),
        ("initially_suspended", null()),
        ("resource_monitor", optional(monitor)),
        ("comment", optional(comment)),
        (
            "enable_query_acceleration",
            text("enable_query_acceleration"),
        ),
        (
            "query_acceleration_max_scale_factor",
            number("query_acceleration_max_scale_factor"),
        ),
        ("max_concurrency_level", parameter("MAX_CONCURRENCY_LEVEL")),
        (
            "statement_queued_timeout_in_seconds",
            parameter("STATEMENT_QUEUED_TIMEOUT_IN_SECONDS"),
        ),
        (
            "statement_timeout_in_seconds",
            parameter("STATEMENT_TIMEOUT_IN_SECONDS"),
        ),
        ("type", text("type")),
        ("size", text("size")),
        ("state", text("state")),
        ("started_clusters", number("started_clusters")),
        ("running", number("running")),
        ("queued", number("queued")),
        ("is_default", yes("is_default")),
        ("is_current", yes("is_current")),
        ("available", text("available")),
        ("provisioning", text("provisioning")),
        ("quiescing", text("quiescing")),
        ("other", text("other")),
        ("created_on", time(row.value("created_on"))),
        ("resumed_on", time(row.value("resumed_on"))),
        ("updated_on", time(row.value("updated_on"))),
        ("owner", text("owner")),
        // There are no budgets, and no warehouse has a kind.
        ("budget", null()),
        ("kind", null()),
        ("owner_role_type", text("owner_role_type")),
        // `NULL` in the `SHOW` too.
        ("query_throughput_multiplier", null()),
        ("max_query_performance_level", null()),
    ])
}
