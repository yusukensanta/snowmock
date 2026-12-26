//! `LAG` and `LEAD` with a default that is not a literal.
//!
//! The engine accepts only a literal default (`lag(u, 1, s)` fails with
//! "only support Literal types"). Snowflake accepts any expression, evaluated
//! on the current row, and uses it only where the offset falls outside the
//! partition: a NULL value at the offset stays NULL.
//!
//! [`rewrite`] plans such a call as the shift without a default, plus a
//! marker shift of `TRUE` over the same window, which is NULL exactly where
//! the offset is out of range:
//!
//! ```text
//! CASE WHEN lag(TRUE, n) OVER w IS NULL THEN default ELSE lag(x, n) OVER w END
//! ```
//!
//! With `IGNORE NULLS` the marker is `TRUE` only where `x` is not NULL, so
//! the offset is counted over the same rows as the value. The result takes the
//! widest length or scale of the value and the default, as it does for a
//! literal default ([`crate::plan_widths`]).

use crate::typing::TypeOf as _;
use std::sync::Arc;

use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::logical_expr::expr::{
    Alias, Case, NullTreatment, WindowFunction, WindowFunctionParams,
};
use datafusion::logical_expr::{
    Expr, LogicalPlan, Projection, Window, WindowFunctionDefinition, col, lit,
};

use crate::widths::{self, Rule, Width};

/// The start of the name that the shift without its default has.
pub(crate) const VALUE: &str = "__snowmock_shift_value_";

/// `plan` with each `LAG` and `LEAD` whose default is not a literal planned
/// as a `CASE` over the shift and a marker shift.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    let tag = Arc::new(widths::tag_function());
    plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::Window(window) if window.window_expr.iter().any(needs_rewrite) => {
            Ok(Transformed::yes(window_rewritten(&tag, &window)?))
        }
        other => Ok(Transformed::no(other)),
    })
    .map(|t| t.data)
}

/// The shift call inside `expr`, when it has a default that is not a literal.
fn shift(expr: &Expr) -> Option<&WindowFunction> {
    let expr = match expr {
        Expr::Alias(Alias { expr, .. }) => expr,
        other => other,
    };
    let Expr::WindowFunction(f) = expr else {
        return None;
    };
    let WindowFunctionDefinition::WindowUDF(udf) = &f.fun else {
        return None;
    };
    let args = &f.params.args;
    (matches!(udf.name(), "lag" | "lead")
        && args.len() >= 3
        && !matches!(args[2], Expr::Literal(..)))
    .then_some(f.as_ref())
}

fn needs_rewrite(expr: &Expr) -> bool {
    shift(expr).is_some()
}

/// `window` as the same columns over a window of plain shifts.
fn window_rewritten(
    tag: &Arc<datafusion::logical_expr::ScalarUDF>,
    window: &Window,
) -> Result<LogicalPlan> {
    let input = window.input.schema().clone();
    let offset = input.fields().len();
    let mut exprs = Vec::with_capacity(window.window_expr.len());
    // The output, in the window's own order.
    let mut cases: Vec<Option<Expr>> = Vec::with_capacity(window.window_expr.len());
    for (j, expr) in window.window_expr.iter().enumerate() {
        let Some(call) = shift(expr) else {
            exprs.push(expr.clone());
            cases.push(None);
            continue;
        };
        let args = &call.params.args;
        let (value, count, default) = (&args[0], &args[1], &args[2]);
        let with = |args: Vec<Expr>| {
            Expr::WindowFunction(Box::new(WindowFunction {
                fun: call.fun.clone(),
                params: WindowFunctionParams {
                    args,
                    ..call.params.clone()
                },
            }))
        };
        let marker_value = if call.params.null_treatment == Some(NullTreatment::IgnoreNulls) {
            Expr::Case(Case {
                expr: None,
                when_then_expr: vec![(
                    Box::new(value.clone().is_null()),
                    Box::new(Expr::Literal(
                        datafusion::scalar::ScalarValue::Boolean(None),
                        None,
                    )),
                )],
                else_expr: Some(Box::new(lit(true))),
            })
        } else {
            lit(true)
        };
        let value_name = format!("{VALUE}{j}");
        let marker_name = format!("__snowmock_shift_marker_{j}");
        exprs.push(with(vec![value.clone(), count.clone()]).alias(&value_name));
        exprs.push(with(vec![marker_value, count.clone()]).alias(&marker_name));
        // A string read as a date or time ([`crate::typed_texts`]) takes the
        // value's scale (recorded, #579).
        let text = matches!(default, Expr::Cast(c) if c.expr.type_of(&input)?.is_string());
        let widths = [
            Width::of_expr(value, &input)?,
            Width::of_expr(if text { value } else { default }, &input)?,
        ];
        let case = Expr::Case(Case {
            expr: None,
            when_then_expr: vec![(
                Box::new(col(&marker_name).is_null()),
                Box::new(default.clone()),
            )],
            else_expr: Some(Box::new(col(&value_name))),
        });
        cases.push(Some(widths::tag(
            tag,
            case,
            widths::widest(&widths, Rule::Union),
        )));
    }
    let name_of = |j: usize| window.schema.field(offset + j).name().clone();
    let names: Vec<_> = (0..cases.len()).map(name_of).collect();
    let inner = LogicalPlan::Window(Window::try_new(exprs, Arc::clone(&window.input))?);
    let mut projection: Vec<Expr> = window
        .input
        .schema()
        .iter()
        .map(|(q, f)| Expr::Column(datafusion::common::Column::new(q.cloned(), f.name())))
        .collect();
    for (j, case) in cases.into_iter().enumerate() {
        projection.push(match case {
            Some(case) => case.alias(&names[j]),
            None => col(&names[j]),
        });
    }
    Ok(LogicalPlan::Projection(Projection::try_new(
        projection,
        Arc::new(inner),
    )?))
}
