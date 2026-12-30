//! The errors of window functions.
//!
//! What Snowflake does (recorded, #384):
//!
//! - `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`, `RANK`, `DENSE_RANK`, `ROW_NUMBER`, `LAG`,
//!   `LEAD`, `NTILE`, `PERCENT_RANK` and `CUME_DIST` need an `OVER` (`002064`) with an
//!   `ORDER BY` (`002061`).
//! - The position of `NTH_VALUE` is a whole constant (`001015`) above 0 (`001046` for 0
//!   and NULL, `100050` below), which can be a string.
//!
//! Without a frame the value functions read the whole partition, which
//! `snowmock-sql` writes into the query: here a default frame looks like a written
//! one.

use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawWindowExpr,
};
use datafusion::logical_expr::{Expr, WindowFrame, WindowFrameBound, lit};
use snowmock_core::SfError;
use snowmock_sql::{FROM_LAST, WINDOW_ONLY};

use crate::int_args::{constant_integer, constant_value, is_text, sf};

/// The functions that read values of the partition.
const VALUES: [&str; 3] = ["first_value", "last_value", "nth_value"];

/// `expr` as Snowflake writes a column or a constant in its messages.
pub(crate) fn written(expr: &Expr) -> String {
    if let Expr::Column(column) = expr {
        return match &column.relation {
            Some(table) => format!("{}.{}", table.table(), column.name),
            None => column.name.clone(),
        };
    }
    match constant_value(expr) {
        Some(value) => value.to_string(),
        None => expr.to_string(),
    }
}

/// `001015`: the argument `at` of `function` isn't a constant but `found`.
pub(crate) fn not_constant(function: &str, at: usize, found: &str) -> SfError {
    SfError::new(
        "001015",
        "22023",
        format!(
            "SQL compilation error:\nargument {at} to function {function} needs to be constant, \
             found '{found}'"
        ),
    )
}

/// `002064`: `function` was called with `args` and no `OVER`.
pub(crate) fn missing_window(function: &str, args: &[Expr]) -> SfError {
    let args: Vec<_> = args.iter().map(written).collect();
    let call = format!("{}({})", function.to_ascii_uppercase(), args.join(", "));
    SfError::new(
        "002064",
        "42601",
        format!("SQL compilation error:\nMissing window specification for function [{call}]."),
    )
}

/// Checks the position `n` of `NTH_VALUE` and makes a number of a string.
fn check_position(n: &mut Expr) -> Result<()> {
    let Some(ScalarValue::Int64(Some(whole))) = constant_integer(n)? else {
        let Some(value) = constant_value(n) else {
            return Err(sf(not_constant("NTH_VALUE", 2, &written(n))));
        };
        if value.is_null() {
            return Err(sf(SfError::new(
                "001046",
                "22023",
                "SQL compilation error:\nInvalid value [null] for function 'NTH_VALUE', \
                 parameter 2: n in nth_value cannot be null",
            )));
        }
        return Ok(());
    };
    let text = written(n);
    if text.parse::<f64>().is_ok_and(|n| n.fract() != 0.0) {
        let found = format!("CAST({text} AS NUMBER(18,0))");
        return Err(sf(not_constant("NTH_VALUE", 2, &found)));
    }
    match whole {
        0 => Err(sf(SfError::new(
            "001046",
            "22023",
            "SQL compilation error:\nInvalid value [0] for function 'NTH_VALUE', \
             parameter 2: N (i.e., second argument) cannot be zero.",
        ))),
        ..0 => Err(sf(SfError::new(
            "100050",
            "22023",
            format!(
                "Invalid parameter value: {whole}. Reason: Second argument of the function must \
                 be a positive integer."
            ),
        ))),
        _ => {
            if constant_value(n).is_some_and(|value| is_text(&value.data_type())) {
                *n = lit(whole);
            }
            Ok(())
        }
    }
}

/// Makes `n` count from the last row. Snowflake does that over the whole
/// partition only, and refuses every other frame (recorded 2026-12-30).
fn count_from_last(n: &mut Expr, frame: &WindowFrame) -> Result<()> {
    let whole = matches!(frame.start_bound, WindowFrameBound::Preceding(ref v) if v.is_null())
        && matches!(frame.end_bound, WindowFrameBound::Following(ref v) if v.is_null());
    if !whole {
        return Err(sf(SfError::new(
            "002312",
            "0A000",
            "SQL compilation error:\nUnsupported function modifier 'window order'",
        )));
    }
    let Some(ScalarValue::Int64(Some(position))) = constant_integer(n)? else {
        return Err(sf(SfError::not_supported(
            "NTH_VALUE … FROM LAST with this position",
        )));
    };
    *n = lit(-position);
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_window(&self, mut expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        let name = expr.func_def.name().to_ascii_lowercase();
        if !VALUES.contains(&name.as_str()) && !WINDOW_ONLY.contains(&name.as_str()) {
            return Ok(PlannerResult::Original(expr));
        }
        if expr.order_by.is_empty() {
            let name = name.to_ascii_uppercase();
            return Err(sf(SfError::new(
                "002061",
                "42601",
                format!(
                    "SQL compilation error:\nWindow function type [{name}] requires ORDER BY \
                     in window specification."
                ),
            )));
        }
        if name == "nth_value" {
            let from_last = expr.args.len() == 3
                && matches!(expr.args.get(2), Some(Expr::Literal(ScalarValue::Utf8(Some(mark)), _))
                    if mark == FROM_LAST);
            if from_last {
                expr.args.truncate(2);
            }
            if let Some(n) = expr.args.get_mut(1) {
                check_position(n)?;
                if from_last {
                    count_from_last(n, &expr.window_frame)?;
                }
            }
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_aggregate(&self, expr: RawAggregateExpr) -> Result<PlannerResult<RawAggregateExpr>> {
        let name = expr.func.name();
        if !VALUES.contains(&name) {
            return Ok(PlannerResult::Original(expr));
        }
        Err(sf(missing_window(name, &expr.args)))
    }
}
