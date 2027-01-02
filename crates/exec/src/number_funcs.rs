//! The result types of `ABS`, unary plus, `SIGN`, `CEIL` and `FLOOR` over a
//! number (recorded on Snowflake 2026-12-19, #239).
//!
//! The engine gives each the input's own type, and an integer input a
//! `FLOAT`. Snowflake types the result by the input's `NUMBER(p, s)`:
//!
//! - `ABS` and unary plus: `NUMBER(max(p, s + 2), s)`, at most 38 digits.
//!   `abs(0.5)` is `NUMBER(3,1)`, `abs(5)` and `+5` are `NUMBER(2,0)`, but
//!   `abs(12.5)` stays `NUMBER(3,1)`.
//! - `SIGN`: `NUMBER(2,0)`, whatever the input.
//! - `CEIL` and `FLOOR` with no scale: scale 0 and one more digit when the
//!   input has a scale (`ceil(1.55)` is `NUMBER(4,0)` from `NUMBER(3,2)`);
//!   this is what `ROUND` and `TRUNC` give for a scale of 0
//!   ([`crate::round_types`]). With a scale (#243, #264) it is the type
//!   `ROUND` gives for that scale: a negative constant gives scale 0, and a
//!   scale from a cast or a column keeps the input's scale (recorded
//!   2026-12-21).
//!
//! A `NULL` argument gives `NUMBER(2,0)`; for `CEIL` and `FLOOR` it counts as
//! `NUMBER(18,0)`, so `ceil(null, -1)` is `NUMBER(19,0)`. A `FLOAT` stays
//! one, and so does a string, which Snowflake converts to a `FLOAT`
//! (recorded 2026-12-20, #243): `ABS`, `CEIL` and `FLOOR` cast a string to
//! `FLOAT`, but with a scale a string is a `NUMBER` read as `ROUND` reads
//! it (#274), and `abs('abc')` fails 100038.
//!
//! The scale of `CEIL` and `FLOOR` (recorded 2026-12-21, #278) is rounded half
//! away from zero when it is a fraction (`1.5` is 2) or a string (`'1.5'`).
//! The result is a `FLOAT`, and the scale a real exponent (`ceil(1.55, 1.5e0::float)`
//! is `50 / 10^1.5`), when the input or the scale is a `FLOAT`, or when both
//! are strings (a bare `NULL` counts as one). A `NULL` scale gives a `NULL`
//! of the type the other rules give.
//!
//! `SIGN` and unary plus are not engine functions, and the engine plans
//! `CEIL` and `FLOOR` itself, without asking [`Planner`]. The SQL rewrite
//! turns `+x` into `snowmock_plus(x)`, `CEIL(x)` into `snowmock_ceil(x)` and
//! `FLOOR(x)` into `snowmock_floor(x)`. These and `sign` are registered only
//! so the planner finds them, and it replaces each call.

use crate::argument_types::unread;
use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, LogicalPlan, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, Volatility, lit,
};
use datafusion::optimizer::AnalyzerRule;
use snowmock_core::SfError;

use crate::arith::{Fixed, MAX_PRECISION, Operand, Parsed, operand, parse_number, string_literal};
use crate::bitwise;
use crate::cast::numeric_not_recognized;
use crate::float_step;
use crate::ltz;
use crate::mixed_bytes;
use crate::round_types::{Scale, result_type as round_type, scale_of};

/// The engine name of unary plus.
pub(crate) const PLUS: &str = "snowmock_plus";
/// The engine name of unary minus over a non-literal.
const NEG: &str = "snowmock_neg";
/// The engine names of `CEIL` and `FLOOR`.
const CEIL: &str = "snowmock_ceil";
const FLOOR: &str = "snowmock_floor";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![
        ScalarUDF::from(Placeholder::new("sign")),
        ScalarUDF::from(Placeholder::new(snowmock_sql::COLLATE_FUNCTION)),
        ScalarUDF::from(Placeholder::new(PLUS)),
        ScalarUDF::from(Placeholder::new(NEG)),
        ScalarUDF::from(Placeholder::new(CEIL)),
        ScalarUDF::from(Placeholder::new(FLOOR)),
    ]
}

/// The type `ABS` and unary plus give a `NUMBER(p, s)`.
fn abs_type((p, s): Fixed) -> Fixed {
    (p.max(s.saturating_add(2)).min(MAX_PRECISION), s)
}

/// A function the planner always replaces.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Placeholder {
    name: &'static str,
    signature: Signature,
}

impl Placeholder {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for Placeholder {
    fn name(&self) -> &str {
        self.name
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, args: &[DataType]) -> Result<DataType> {
        Ok(args.first().cloned().unwrap_or(DataType::Null))
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        // Unary plus of a value the planner leaves alone.
        if let (PLUS, Some(v)) = (self.name, args.args.into_iter().next()) {
            Ok(v)
        } else {
            // A call the planner could not plan, such as `CEIL(x, 1.5)`.
            datafusion::common::not_impl_err!("{} with these arguments", self.name)
        }
    }
}

/// Plans the calls of this module's functions.
#[derive(Debug)]
pub(crate) struct Planner {
    ceil: Arc<ScalarUDF>,
    floor: Arc<ScalarUDF>,
    /// The exact cut of a `NUMBER` ([`crate::decimal_step`]): ceiling, floor.
    steps: (Arc<ScalarUDF>, Arc<ScalarUDF>),
}

impl Planner {
    pub(crate) fn new() -> Self {
        let wrap = |f| Arc::new(crate::null_args::wrap(f));
        Self {
            ceil: wrap(datafusion::functions::math::ceil()),
            floor: wrap(datafusion::functions::math::floor()),
            steps: crate::decimal_step::functions(),
        }
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let name = expr.func.name().to_string();
        if name == NEG {
            return negate(expr, schema);
        }
        if !matches!(name.as_str(), "abs" | CEIL | FLOOR | "sign" | PLUS) {
            return Ok(PlannerResult::Original(expr));
        }
        let rounding = matches!(name.as_str(), CEIL | FLOOR);
        // `CEIL(x, k)` and `FLOOR(x, k)`.
        if let (true, [arg, scale]) = (rounding, expr.args.as_slice()) {
            // A literal place below -38 fails to compile, except over a FLOAT,
            // which takes any place (`ceil(5.5::float, -40)` is 1e40, #280).
            if !arg.type_of(schema)?.is_floating() {
                crate::int_args::check_scale(Some(scale))?;
            }
            // A NULL, FLOAT or string scale is `ROUND`'s `None`; `CEIL` and
            // `FLOOR` read it as any other expression.
            let kind = if let Some(kind) = scale_of(scale) {
                kind
            } else {
                let ty = scale.type_of(schema)?;
                if !(ty.is_floating() || is_text(&ty) || ty == DataType::Null) {
                    return Ok(PlannerResult::Original(expr));
                }
                Scale::Variable
            };
            return self.with_scale(name == CEIL, arg, (kind, scale), schema, expr.clone());
        }
        // Other arities are the engine's to judge.
        let [arg] = expr.args.as_slice() else {
            return Ok(PlannerResult::Original(expr));
        };
        let func = match name.as_str() {
            CEIL => self.ceil.clone(),
            FLOOR => self.floor.clone(),
            _ => expr.func.clone(),
        };
        match operand(arg, schema) {
            Some(Operand::Number(input)) => {
                let out = match name.as_str() {
                    "abs" | PLUS => abs_type(input),
                    "sign" => (2, 0),
                    _ => round_type(input, Scale::Constant(0)),
                };
                let planned = typed(&name, &func, arg, (input, out), schema)?;
                Ok(PlannerResult::Planned(planned))
            }
            Some(Operand::Null) => {
                let out = if rounding { (18, 0) } else { (2, 0) };
                Ok(PlannerResult::Planned(Expr::Cast(Cast::new(
                    Box::new(unread(std::slice::from_ref(arg), ScalarValue::Null)),
                    decimal(out),
                ))))
            }
            None => other(name.as_str(), &func, expr, schema),
        }
    }
}

impl Planner {
    /// `CEIL` or `FLOOR` of `arg` to the places of `scale` (how it counts,
    /// and the expression the query wrote). A number is typed as `ROUND` is
    /// ([`round_type`]) and cut exactly ([`crate::decimal_step`]); a `FLOAT`,
    /// or two strings, give a `FLOAT`. What is not planned here goes to the
    /// engine.
    fn with_scale(
        &self,
        ceil: bool,
        arg: &Expr,
        (scale, written): (Scale, &Expr),
        schema: &DFSchema,
        expr: RawScalarExpr,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let arg_type = arg.type_of(schema)?;
        let scale_type = written.type_of(schema)?;
        // A FLOAT on either side, or a string beside a string (a bare NULL
        // counts as one), is a FLOAT with a real exponent (#278).
        if arg_type.is_floating()
            || scale_type.is_floating()
            || (is_text(&arg_type) && (is_text(&scale_type) || scale_type == DataType::Null))
        {
            return Ok(with_float_scale(ceil, arg, (scale, written), expr));
        }
        let converted;
        let arg = match string_as_number(arg, schema)? {
            Some(number) => {
                converted = number;
                &converted
            }
            None => arg,
        };
        match operand(arg, schema) {
            Some(Operand::Number(input)) => {
                let out = round_type(input, scale);
                let wide = (input.0.max(out.0).min(MAX_PRECISION), input.1);
                let x = bitwise::derived_cast(arg.clone(), decimal(wide), schema)?;
                let result = match scale {
                    Scale::Constant(k) if k >= i64::from(input.1) => x,
                    _ => {
                        let Some(places) = scale_arg(scale, written, &scale_type) else {
                            return Ok(PlannerResult::Original(expr));
                        };
                        let step = if ceil { &self.steps.0 } else { &self.steps.1 };
                        Expr::ScalarFunction(ScalarFunction::new_udf(step.clone(), vec![x, places]))
                    }
                };
                Ok(PlannerResult::Planned(bitwise::call_cast(
                    result,
                    decimal(out),
                    schema,
                )?))
            }
            // A NULL input counts as NUMBER(18,0).
            Some(Operand::Null) => Ok(PlannerResult::Planned(Expr::Cast(Cast::new(
                Box::new(unread(&[arg.clone(), written.clone()], ScalarValue::Null)),
                decimal(round_type((18, 0), scale)),
            )))),
            None => Ok(PlannerResult::Original(expr)),
        }
    }
}

/// `CEIL` or `FLOOR` as a `FLOAT`: `arg` cut at the place `scale` names,
/// a whole number or any real one (#278), `10^scale` apart.
fn with_float_scale(
    ceil: bool,
    arg: &Expr,
    (scale, written): (Scale, &Expr),
    expr: RawScalarExpr,
) -> PlannerResult<RawScalarExpr> {
    let x = Expr::Cast(Cast::new(Box::new(arg.clone()), DataType::Float64));
    let call =
        |func: Arc<ScalarUDF>, args| Expr::ScalarFunction(ScalarFunction::new_udf(func, args));
    let planned = match scale {
        Scale::Constant(k) => {
            let Ok(places) = i32::try_from(k) else {
                return PlannerResult::Original(expr);
            };
            // Past the range of a double every value has no digit below
            // the place: the value stays as it is.
            if places > 300 {
                x
            } else if places < -300 {
                return PlannerResult::Original(expr);
            } else {
                call(
                    float_step::function(ceil, false),
                    vec![x, lit(10_f64.powi(places.abs())), lit(places >= 0)],
                )
            }
        }
        Scale::Variable => {
            let places = Expr::Cast(Cast::new(Box::new(written.clone()), DataType::Float64));
            call(float_step::function(ceil, true), vec![places, x])
        }
    };
    PlannerResult::Planned(planned)
}

/// A string given with a scale is a number on Snowflake, as it is for `ROUND`
/// (#274): a literal by its digits (`NUMBER(18,s)` at least; a form that is
/// not a plain decimal is a `FLOAT`), anything else as `NUMBER(18,5)`.
/// `None` for an argument that is not a string.
fn string_as_number(arg: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    // A typed `NULL` string (`CAST(NULL AS VARCHAR)`) is the number `NULL`,
    // `NUMBER(18,0)` as an untyped one is (#278).
    if is_null_literal(arg) && is_text(&arg.type_of(schema)?) {
        return Ok(Some(lit(ScalarValue::Null)));
    }
    if let Some(text) = string_literal(arg) {
        let parsed = parse_number(text)
            .ok_or_else(|| DataFusionError::External(Box::new(numeric_not_recognized(text))))?;
        return Ok(Some(match parsed {
            Parsed::Decimal(v, digits, scale, _) => lit(ScalarValue::Decimal128(
                Some(v),
                digits.max(18),
                i8::try_from(scale).unwrap_or(0),
            )),
            Parsed::Float(f) => lit(f),
        }));
    }
    let text = matches!(
        arg.type_of(schema)?,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    );
    Ok(text.then(|| {
        Expr::Cast(Cast::new(
            Box::new(arg.clone()),
            DataType::Decimal128(18, 5),
        ))
    }))
}

/// The scale as the decimal [`crate::decimal_step`] takes: the constant, or
/// the query's expression cast (a string as `NUMBER(18,5)`, as `ROUND` reads
/// it). `None` for an expression that is not a number.
fn scale_arg(scale: Scale, written: &Expr, ty: &DataType) -> Option<Expr> {
    let target = match (scale, ty) {
        (Scale::Constant(k), _) => {
            return Some(lit(ScalarValue::Decimal128(Some(i128::from(k)), 38, 0)));
        }
        (_, DataType::Decimal128(..)) => return Some(written.clone()),
        (_, DataType::Null) => DataType::Decimal128(38, 0),
        (_, ty) if ty.is_integer() => DataType::Decimal128(38, 0),
        (_, ty) if is_text(ty) => DataType::Decimal128(18, 5),
        _ => return None,
    };
    Some(Expr::Cast(Cast::new(Box::new(written.clone()), target)))
}

fn is_text(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    )
}

/// A `NULL` literal, typed or not (`NULL::VARCHAR` is a sized cast).
pub(crate) fn is_null_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(value, _) => value.is_null(),
        Expr::Cast(cast) => is_null_literal(&cast.expr),
        Expr::ScalarFunction(call) if call.func.name() == "snowmock_cast_varchar" => {
            call.args.first().is_some_and(is_null_literal)
        }
        _ => false,
    }
}

fn decimal((p, s): Fixed) -> DataType {
    DataType::Decimal128(p, i8::try_from(s).unwrap_or(0))
}

/// The call over a number `input`, as `NUMBER(out)`.
fn typed(
    name: &str,
    func: &Arc<ScalarUDF>,
    arg: &Expr,
    (input, out): (Fixed, Fixed),
    schema: &DFSchema,
) -> Result<Expr> {
    // Wide enough that the engine's own result doesn't overflow.
    let wide = (input.0.max(out.0).min(MAX_PRECISION), input.1);
    let arg = bitwise::derived_cast(arg.clone(), decimal(wide), schema)?;
    let result = match name {
        PLUS => arg,
        // Its digits don't follow from those of the value.
        "sign" => return Ok(Expr::Cast(Cast::new(Box::new(signed(arg)), decimal(out)))),
        _ => {
            let arg = if name == "abs" {
                crate::opposite::checked(arg, &decimal(wide))
            } else {
                arg
            };
            Expr::ScalarFunction(ScalarFunction::new_udf(func.clone(), vec![arg]))
        }
    };
    bitwise::call_cast(result, decimal(out), schema)
}

/// `-1`, `0` or `1` by the sign of `x`, NULL for NULL ([`crate::sign`]).
fn signed(x: Expr) -> Expr {
    Expr::ScalarFunction(ScalarFunction::new_udf(crate::sign::function(), vec![x]))
}

/// The engine's type coercion, whose refusal of a minus doesn't say the type,
/// with that refusal in Snowflake's words. Only the words change: it fails what
/// the engine's rule fails, when that rule does.
#[derive(Debug)]
pub(crate) struct Negations(pub(crate) Arc<dyn AnalyzerRule + Send + Sync>);

impl AnalyzerRule for Negations {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn analyze(&self, plan: LogicalPlan, config: &ConfigOptions) -> Result<LogicalPlan> {
        // Looked for first, as the engine's rule takes the plan.
        let typed = untaken_minus(&plan);
        self.0.analyze(plan, config).map_err(|error| match typed {
            Some(typed) if error.to_string().contains("Negation only supports") => typed,
            _ => error,
        })
    }
}

/// The error for the first minus in `plan` of a value Snowflake has none for.
fn untaken_minus(plan: &LogicalPlan) -> Option<DataFusionError> {
    let mut found = None;
    // A type that can't be read here leaves the engine's own error.
    let _ = plan.apply_with_subqueries(|node| {
        let schema = ltz::input_schema(node)?;
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                if let Expr::Negative(arg) = e
                    && matches!(
                        arg.type_of(&schema)?,
                        DataType::Boolean
                            | DataType::Date32
                            | DataType::Time64(_)
                            | DataType::Binary
                    )
                {
                    let types = mixed_bytes::type_name(arg, &schema)?;
                    found = Some(mixed_bytes::invalid_arguments("NEGATE", &types));
                    return Ok(TreeNodeRecursion::Stop);
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })
    });
    found
}

/// `-x`: a string is read as a `FLOAT` (recorded 2026-12-20, #268); anything
/// else is the engine's own negation.
fn negate(expr: RawScalarExpr, schema: &DFSchema) -> Result<PlannerResult<RawScalarExpr>> {
    let [arg] = expr.args.as_slice() else {
        return Ok(PlannerResult::Original(expr));
    };
    let text = matches!(
        arg.type_of(schema)?,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    );
    // `-NULL` is a `NUMBER(18,0)` (recorded 2027-01-01, #1716).
    let to = if text {
        Some(DataType::Float64)
    } else {
        arg.type_of(schema)?
            .is_null()
            .then_some(DataType::Decimal128(18, 0))
    };
    let arg = match to {
        Some(to) => Expr::Cast(Cast::new(Box::new(arg.clone()), to)),
        None => arg.clone(),
    };
    Ok(PlannerResult::Planned(Expr::Negative(Box::new(arg))))
}

/// A `FLOAT` or a string: `SIGN` and unary plus give a `FLOAT`. Anything
/// else is left as it is, or refused.
fn other(
    name: &str,
    func: &Arc<ScalarUDF>,
    expr: RawScalarExpr,
    schema: &DFSchema,
) -> Result<PlannerResult<RawScalarExpr>> {
    let ty = expr.args[0].type_of(schema)?;
    let text = matches!(
        ty,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    );
    // `ABS`, `CEIL` and `FLOOR` of a string read it as a `FLOAT` (#243).
    if text && !matches!(name, "sign" | PLUS) {
        let mut args = expr.args;
        args[0] = Expr::Cast(Cast::new(Box::new(args[0].clone()), DataType::Float64));
        return Ok(PlannerResult::Planned(Expr::ScalarFunction(
            ScalarFunction::new_udf(func.clone(), args),
        )));
    }
    if !(ty.is_floating() || text) || !matches!(name, "sign" | PLUS) {
        return match name {
            "sign" | PLUS => Err(DataFusionError::External(Box::new(SfError::new(
                "001044",
                "42P13",
                format!(
                    "SQL compilation error: error line 0 at position 0\nInvalid argument types for function '{}'",
                    if name == "sign" { "SIGN" } else { "+" }
                ),
            )))),
            _ => Ok(PlannerResult::Planned(Expr::ScalarFunction(
                ScalarFunction::new_udf(func.clone(), expr.args),
            ))),
        };
    }
    let float = Expr::Cast(Cast::new(Box::new(expr.args[0].clone()), DataType::Float64));
    Ok(PlannerResult::Planned(if name == PLUS {
        float
    } else {
        Expr::Cast(Cast::new(Box::new(signed(float)), DataType::Float64))
    }))
}
