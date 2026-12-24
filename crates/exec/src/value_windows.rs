//! The errors of window functions.
//!
//! What Snowflake does (recorded, #384):
//!
//! - `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`, `RANK`, `DENSE_RANK`, `ROW_NUMBER`, `LAG`
//!   and `NTILE` need an `ORDER BY` (`002061`). `LEAD`, `PERCENT_RANK` and `CUME_DIST` are
//!   treated the same, which isn't recorded.
//! - `FIRST_VALUE` and `LAST_VALUE` need an `OVER` (`002064`), and so does `NTH_VALUE` here.
//! - The position of `NTH_VALUE` is a whole constant (`001015`) above 0 (`001046` for 0,
//!   `100050` below).
//!
//! Without a frame the value functions read the whole partition, which
//! `snowmock-sql` writes into the query: here a default frame looks like a written
//! one.

use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::logical_expr::Expr;
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawWindowExpr,
};
use snowmock_core::SfError;

use crate::int_args::{constant_integer, constant_value, sf};

/// The functions that read values of the partition.
const VALUES: [&str; 3] = ["first_value", "last_value", "nth_value"];

/// The others that need an `ORDER BY`.
const RANKS: [&str; 8] = [
    "rank",
    "dense_rank",
    "row_number",
    "lag",
    "ntile",
    "lead",
    "percent_rank",
    "cume_dist",
];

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

/// Checks the position `n` of `NTH_VALUE`.
fn check_position(n: &Expr) -> Result<()> {
    let Some(ScalarValue::Int64(Some(whole))) = constant_integer(n)? else {
        return match constant_value(n) {
            Some(_) => Ok(()),
            None => Err(sf(not_constant("NTH_VALUE", 2, &written(n)))),
        };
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
        _ => Ok(()),
    }
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_window(&self, expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        let name = expr.func_def.name().to_ascii_lowercase();
        if !VALUES.contains(&name.as_str()) && !RANKS.contains(&name.as_str()) {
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
        if name == "nth_value"
            && let Some(n) = expr.args.get(1)
        {
            check_position(n)?;
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_aggregate(&self, expr: RawAggregateExpr) -> Result<PlannerResult<RawAggregateExpr>> {
        let name = expr.func.name();
        if !VALUES.contains(&name) {
            return Ok(PlannerResult::Original(expr));
        }
        let args: Vec<_> = expr.args.iter().map(written).collect();
        let call = format!("{}({})", name.to_ascii_uppercase(), args.join(", "));
        Err(sf(SfError::new(
            "002064",
            "42601",
            format!("SQL compilation error:\nMissing window specification for function [{call}]."),
        )))
    }
}
