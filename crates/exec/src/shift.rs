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

use arrow::datatypes::{DECIMAL128_MAX_PRECISION, DataType, Field, FieldRef};
use datafusion::common::plan_err;
use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::functions_window::lead_lag::{lag_udwf, lead_udwf};
use datafusion::logical_expr::ExprSchemable as _;
use datafusion::logical_expr::expr::{
    Alias, Case, Cast, NullTreatment, WindowFunction, WindowFunctionParams,
};
use datafusion::logical_expr::function::{
    ExpressionArgs, PartitionEvaluatorArgs, WindowUDFFieldArgs,
};
use datafusion::logical_expr::{
    Expr, LimitEffect, LogicalPlan, PartitionEvaluator, Projection, ReversedUDWF, Signature,
    Volatility, Window, WindowFunctionDefinition, WindowUDF, WindowUDFImpl, col, lit,
};
use datafusion::physical_expr::PhysicalExpr;

use crate::format_funcs::scale_of;
use crate::iff;
use crate::instants::is_ntz_or_ltz;
use crate::ltz;
use crate::now::SCALE;
use crate::plan_widths;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::widths::{self, Rule, Width};

/// The start of the name that the shift without its default has.
pub(crate) const VALUE: &str = "__snowmock_shift_value_";

/// Whether `case` is one that [`rewrite`] made of a `LAG` or `LEAD`, whose
/// width it takes from the value and the default as they were.
pub(crate) fn is_rewritten(case: &Case) -> bool {
    matches!(case.else_expr.as_deref(), Some(Expr::Column(c)) if c.name.starts_with(VALUE))
}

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
        if types.len() > 3 {
            return plan_err!("{} takes at most 3 arguments", self.name());
        }
        let mut types = types.to_vec();
        if let [value, _, default] = types.as_mut_slice() {
            (*value, *default) = common_types(value, default);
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
        // A signature of its own takes any number.
        if args.input_fields().is_empty() {
            return plan_err!("{} takes at least 1 argument", self.name());
        }
        // Beside a `TIMESTAMP_TZ` default the value becomes one, with the
        // finer of the two scales (recorded 2026-12-30, #918).
        if let [value, _, default] = args.input_fields()
            && zones(value.data_type(), default.data_type())
        {
            let scale = scale_of(value).max(scale_of(default));
            let mut metadata = default.metadata().clone();
            metadata.insert(SCALE.to_string(), scale.to_string());
            let field = Field::clone(default).with_name(args.name());
            return Ok(Arc::new(field.with_metadata(metadata).with_nullable(true)));
        }
        // What a string or a lower type is beside a timestamp ([`crate::typed_texts`],
        // [`rewrite`]). The engine doesn't know that one becomes the other.
        if let [value, _, default] = args.input_fields()
            && ltz::becomes(value.data_type(), default.data_type())
        {
            let field = Field::clone(default).with_name(args.name());
            return Ok(Arc::new(field.with_nullable(true)));
        }
        // A number becomes a `BOOLEAN` beside one ([`crate::typed_texts`]).
        if let [value, _, default] = args.input_fields()
            && value.data_type().is_numeric()
            && *default.data_type() == DataType::Boolean
        {
            let field = Field::new(args.name(), DataType::Boolean, true);
            return Ok(Arc::new(field));
        }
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

/// Whether a value of type `value` becomes a `TIMESTAMP_TZ` beside a default of
/// type `default`.
fn zones(value: &DataType, default: &DataType) -> bool {
    is_timestamp_tz(default) && (is_ntz_or_ltz(value) || *value == DataType::Date32)
}

/// The types that `LAG` and `LEAD` read their value and their default as.
fn common_types(value: &DataType, default: &DataType) -> (DataType, DataType) {
    let as_they_are = (value.clone(), default.clone());
    // What a conditional of the two is (recorded, #942), which
    // [`crate::typed_texts`] then converts them to.
    if value.is_string() {
        match default {
            // A text counts as a `NUMBER(18,5)`.
            ty if ty.is_floating() => return (DataType::Float64, DataType::Float64),
            DataType::Decimal128(precision, scale) => {
                let scale = u8::try_from(*scale).unwrap_or(0);
                let (precision, scale) = iff::common((18, 5), (*precision, scale));
                let both = DataType::Decimal128(precision, i8::try_from(scale).unwrap_or(0));
                return (both.clone(), both);
            }
            DataType::Date32 | DataType::Time64(_) => {
                return (default.clone(), default.clone());
            }
            _ => {}
        }
    }
    if value.is_numeric() && *default == DataType::Boolean {
        // The engine casts no `NUMBER` to a `BOOLEAN`: [`crate::typed_texts`] compares
        // it with 0 once the statement is planned.
        if matches!(value, DataType::Decimal128(..)) {
            return as_they_are;
        }
        return (DataType::Boolean, DataType::Boolean);
    }
    if value == default || !default.is_numeric() {
        return as_they_are;
    }
    // A whole number beside an integer or no number stays the engine's integer,
    // which it casts to more types than a decimal.
    let whole_number = matches!(default, DataType::Decimal128(precision, scale)
        if *scale <= 0 && i16::from(*precision) - i16::from(*scale) <= 18);
    if whole_number && (value.is_integer() || !value.is_numeric() && !value.is_null()) {
        return (value.clone(), DataType::Int64);
    }
    if !value.is_numeric() {
        return as_they_are;
    }
    if value.is_floating() || default.is_floating() {
        return (DataType::Float64, DataType::Float64);
    }
    // The digits before the point and after it.
    let digits = |ty: &DataType| match ty {
        // The engine writes 1000 as one digit with a scale of -3.
        DataType::Decimal128(precision, scale) => Some(match u8::try_from(*scale) {
            Ok(scale) => (precision.saturating_sub(scale), scale),
            Err(_) => (precision.saturating_add(scale.unsigned_abs()), 0),
        }),
        // `5::INT` has 38 digits (recorded 2026-12-31, #1550).
        ty if ty.is_integer() => Some((DECIMAL128_MAX_PRECISION, 0)),
        _ => None,
    };
    let (Some((whole, scale)), Some((other_whole, other_scale))) = (digits(value), digits(default))
    else {
        return as_they_are;
    };
    // Two integers of the engine need no decimal.
    if value.is_integer() && default.is_integer() {
        return as_they_are;
    }
    let (whole, scale) = (whole.max(other_whole), scale.max(other_scale));
    let precision = whole.saturating_add(scale).min(DECIMAL128_MAX_PRECISION);
    let Ok(scale) = i8::try_from(scale) else {
        return as_they_are;
    };
    let both = DataType::Decimal128(precision, scale);
    (both.clone(), both)
}

/// `plan` with each `LAG` and `LEAD` whose default is not a literal planned
/// as a `CASE` over the shift and a marker shift.
pub(crate) fn rewrite(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    let tag = Arc::new(widths::tag_function());
    plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::Window(window) if window.window_expr.iter().any(needs_rewrite) => Ok(
            Transformed::yes(window_rewritten(&tag, &window, time_zone)?),
        ),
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

/// Casts `value` and `default` of a shift over `from` to `TIMESTAMP_TZ` with the
/// finer of their scales.
fn zoned(value: &mut Expr, default: &mut Expr, from: &LogicalPlan, time_zone: &str) -> Result<()> {
    // A `UNION` has the scale of one branch until it is widened.
    let widened = plan_widths::widest(from.clone())?;
    let scale = scale_of(value.to_field(widened.schema())?.1.as_ref())
        .max(scale_of(default.to_field(widened.schema())?.1.as_ref()));
    let cast = timestamp_tz::function(time_zone);
    for side in [value, default] {
        let args = vec![std::mem::take(side), lit(i64::from(scale)), lit(false)];
        *side = cast.call(args);
    }
    Ok(())
}

/// `window` as the same columns over a window of plain shifts.
fn window_rewritten(
    tag: &Arc<datafusion::logical_expr::ScalarUDF>,
    window: &Window,
    time_zone: &str,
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
        let (of_value, of_default) = (value.type_of(&input)?, default.type_of(&input)?);
        let (to_value, to_default) = common_types(&of_value, &of_default);
        let cast_to = |expr: &Expr, from: &DataType, to: &DataType| {
            if from == to {
                return expr.clone();
            }
            Expr::Cast(Cast::new(Box::new(expr.clone()), to.clone()))
        };
        let mut value = cast_to(value, &of_value, &to_value);
        let mut default = cast_to(default, &of_default, &to_default);
        // A string read as a date or time ([`crate::typed_texts`]) takes the
        // value's scale (recorded, #579).
        let text = match &default {
            Expr::Cast(c) => c.expr.type_of(&input)?.is_string(),
            Expr::ScalarFunction(f) => ltz::held(f).is_some(),
            _ => false,
        };
        let widths = [
            Width::of_expr(&value, &input)?,
            Width::of_expr(if text { &value } else { &default }, &input)?,
        ];
        ltz::to_highest(&mut [&mut value, &mut default], &input)?;
        if zones(&of_value, &of_default) {
            zoned(&mut value, &mut default, &window.input, time_zone)?;
        }
        let (value, default) = (&value, &default);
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
