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

use std::sync::Arc;

use arrow::datatypes::{DECIMAL128_MAX_PRECISION, DataType, FieldRef};
use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::functions_window::lead_lag::{lag_udwf, lead_udwf};
use datafusion::logical_expr::expr::{
    Alias, Case, Cast, NullTreatment, WindowFunction, WindowFunctionParams,
};
use datafusion::logical_expr::function::{
    ExpressionArgs, PartitionEvaluatorArgs, WindowUDFFieldArgs,
};
use datafusion::logical_expr::{
    Expr, ExprSchemable, LimitEffect, LogicalPlan, PartitionEvaluator, Projection, ReversedUDWF,
    Signature, Volatility, Window, WindowFunctionDefinition, WindowUDF, WindowUDFImpl, col, lit,
};
use datafusion::physical_expr::PhysicalExpr;

use crate::widths::{self, Rule, Width};

/// The start of the name that the shift without its default has.
pub(crate) const VALUE: &str = "__snowmock_shift_value_";

/// `LAG` and `LEAD` as the engine has them, but for the type of a number with a
/// default: the engine casts the default to the value's type.
pub(crate) fn functions() -> [WindowUDF; 2] {
    [lag_udwf(), lead_udwf()].map(|inner| {
        WindowUDF::from(Shift {
            inner,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Shift {
    inner: Arc<WindowUDF>,
    signature: Signature,
}

impl WindowUDFImpl for Shift {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    /// The engine asks while it plans, so whatever is around the call is typed
    /// for the column's type (recorded, #862).
    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let mut types = types.to_vec();
        if let [value, _, default] = types.as_mut_slice()
            && let Some(both) = number_of_both(value, default)
        {
            *value = both.clone();
            *default = both;
        }
        Ok(types)
    }

    fn expressions(&self, args: ExpressionArgs) -> Vec<Arc<dyn PhysicalExpr>> {
        self.inner.inner().expressions(args)
    }

    fn partition_evaluator(
        &self,
        args: PartitionEvaluatorArgs,
    ) -> Result<Box<dyn PartitionEvaluator>> {
        self.inner.inner().partition_evaluator(args)
    }

    fn field(&self, args: WindowUDFFieldArgs) -> Result<FieldRef> {
        self.inner.inner().field(args)
    }

    fn reverse_expr(&self) -> ReversedUDWF {
        // The other direction with the same types.
        let [lag, lead] = functions();
        match self.inner.name() {
            "lag" => ReversedUDWF::Reversed(Arc::new(lag)),
            _ => ReversedUDWF::Reversed(Arc::new(lead)),
        }
    }

    fn limit_effect(&self, args: &[Arc<dyn PhysicalExpr>]) -> LimitEffect {
        self.inner.inner().limit_effect(args)
    }
}

/// The number type that holds a value of `value` and one of `default`, if
/// both are numbers of two types.
fn number_of_both(value: &DataType, default: &DataType) -> Option<DataType> {
    if value == default || !value.is_numeric() || !default.is_numeric() {
        return None;
    }
    if value.is_floating() || default.is_floating() {
        return Some(DataType::Float64);
    }
    // The digits before the point and after it.
    let digits = |ty: &DataType| match ty {
        // The engine writes 1000 as one digit with a scale of -3.
        DataType::Decimal128(precision, scale) => Some(match u8::try_from(*scale) {
            Ok(scale) => (precision.saturating_sub(scale), scale),
            Err(_) => (precision.saturating_add(scale.unsigned_abs()), 0),
        }),
        _ => None,
    };
    let ((whole, scale), (other_whole, other_scale)) = (digits(value)?, digits(default)?);
    let (whole, scale) = (whole.max(other_whole), scale.max(other_scale));
    let precision = (whole + scale).min(DECIMAL128_MAX_PRECISION);
    Some(DataType::Decimal128(precision, i8::try_from(scale).ok()?))
}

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
        // The casts that the engine adds later, without which its `CASE` of a
        // decimal and a float is a decimal.
        let both = number_of_both(&value.get_type(&input)?, &default.get_type(&input)?);
        let as_both = |expr: &Expr| match &both {
            Some(ty) => Expr::Cast(Cast::new(Box::new(expr.clone()), ty.clone())),
            None => expr.clone(),
        };
        let (value, default) = (&as_both(value), &as_both(default));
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
        let text = matches!(default, Expr::Cast(c) if c.expr.get_type(&input)?.is_string());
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
