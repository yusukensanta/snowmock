//! The second try at a recursive CTE whose step the engine refuses (#750).
//!
//! Snowflake gives a number column the larger scale of the anchor's and the
//! step's (`select 1 union all select n + 1.4 …` is `NUMBER(38,1)`), and a
//! `FLOAT` column takes a number (recorded 2026-12-26). The engine says which
//! column and which types; [`rewritten`] writes the casts. It does so for one column
//! of a statement.

use datafusion::error::DataFusionError;

/// `sql` with the casts for what `error` refuses, if it is such a step.
pub(crate) fn rewritten(sql: &str, error: &DataFusionError) -> Option<String> {
    let message = error.to_string();
    let (name, rest) = message
        .split_once("Recursive CTE '")?
        .1
        .split_once("' column ")?;
    let (column, rest) = rest.split_once(" has type ")?;
    let (anchor, rest) = rest.split_once(" in the non-recursive term but ")?;
    let (step, _) = rest.split_once(" in the recursive term")?;
    let column = column.parse::<usize>().ok()?.checked_sub(1)?;
    let (ty, both) = match (scale(anchor), scale(step)) {
        (Some(anchor), Some(step)) if step > anchor => (format!("DECIMAL(38, {step})"), true),
        // A step of fewer places takes the anchor's (recorded 2026-12-30, #231).
        (Some(anchor), Some(step)) if step < anchor => (format!("DECIMAL(38, {anchor})"), false),
        (None, step_scale)
            if anchor == "Float64" && (step_scale.is_some() || step.starts_with("Int")) =>
        {
            ("DOUBLE".to_string(), false)
        }
        _ => return None,
    };
    snowmock_sql::retype_recursion(sql, name, column, &ty, both)
}

/// The scale in `Decimal128(p, s)`.
fn scale(ty: &str) -> Option<i8> {
    let inside = ty.strip_prefix("Decimal128(")?.strip_suffix(')')?;
    inside.split_once(", ")?.1.parse().ok()
}
