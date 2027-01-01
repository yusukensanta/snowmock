//! The second try at a recursive CTE whose step the engine refuses (#750).
//!
//! Snowflake gives a number column the larger scale of the anchor's and the
//! step's (`select 1 union all select n + 1.4 …` is `NUMBER(38,1)`), and a
//! `FLOAT` column takes a number (recorded 2026-12-26). The engine says which
//! column and which types; [`rewritten`] writes the casts. It does so for one column
//! of a statement.

use datafusion::error::DataFusionError;
use datafusion::prelude::{DataFrame, SessionContext};

/// The plan of `sql` where `error` refuses a step that computes a column of a
/// wildcard anchor, with those columns widened (#1672); `None` if it isn't one.
/// The columns' names are those of the anchor planned alone.
pub(crate) async fn widened(
    ctx: &SessionContext,
    sql: &str,
    error: &DataFusionError,
) -> Option<DataFrame> {
    let message = error.to_string();
    let refused = refused(&message)?;
    scale(refused.anchor).or_else(|| refused.anchor.starts_with("Int").then_some(0))?;
    let anchor = snowmock_sql::wildcard_anchor(sql, refused.name)?;
    let anchor = ctx.sql(&anchor).await.ok()?;
    let columns: Vec<String> = anchor
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect();
    // A list after the CTE's name renames them, which the step then reads.
    let named = snowmock_sql::cte_columns(sql, refused.name).unwrap_or_else(|| columns.clone());
    let next = snowmock_sql::widen_wildcard_anchor(sql, refused.name, &columns, &named)?;
    match ctx.sql(&next).await {
        Ok(planned) => Some(planned),
        // A step of another scale, which is cast as that of a named column is.
        Err(error) => ctx.sql(&rewritten(&next, &error)?).await.ok(),
    }
}

/// What the engine says it refuses.
struct Refused<'a> {
    name: &'a str,
    /// From 1.
    column: &'a str,
    anchor: &'a str,
    step: &'a str,
}

fn refused(message: &str) -> Option<Refused<'_>> {
    let (name, rest) = message
        .split_once("Recursive CTE '")?
        .1
        .split_once("' column ")?;
    let (column, rest) = rest.split_once(" has type ")?;
    let (anchor, rest) = rest.split_once(" in the non-recursive term but ")?;
    let (step, _) = rest.split_once(" in the recursive term")?;
    Some(Refused {
        name,
        column,
        anchor,
        step,
    })
}

/// `sql` with the casts for what `error` refuses, if it is such a step.
pub(crate) fn rewritten(sql: &str, error: &DataFusionError) -> Option<String> {
    let message = error.to_string();
    let Refused {
        name,
        column,
        anchor,
        step,
    } = refused(&message)?;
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
