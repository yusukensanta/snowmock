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
//! it (#274), and `abs('abc')` fails 100038. A `FLOAT` stays a `FLOAT` for any
//! whole-number scale. A `NULL` or fractional scale is left to the engine
//! (#264).
//!
//! `SIGN` and unary plus are not engine functions, and the engine plans
//! `CEIL` and `FLOOR` itself, without asking [`Planner`]. The SQL rewrite
//! turns `+x` into `snowmock_plus(x)`, `CEIL(x)` into `snowmock_ceil(x)` and
//! `FLOOR(x)` into `snowmock_floor(x)`. These and `sign` are registered only
//! so the planner finds them, and it replaces each call.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Case, ScalarFunction};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ExprSchemable, Operator, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, lit, when,
};
use snowmock_core::SfError;

use crate::arith::{Fixed, MAX_PRECISION, Operand, Parsed, operand, parse_number, string_literal};
use crate::cast::numeric_not_recognized;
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
    trunc: Arc<ScalarUDF>,
    power: Arc<ScalarUDF>,
}

impl Planner {
    pub(crate) fn new() -> Self {
        let wrap = |f| Arc::new(crate::null_args::wrap(f));
        Self {
            ceil: wrap(datafusion::functions::math::ceil()),
            floor: wrap(datafusion::functions::math::floor()),
            trunc: wrap(datafusion::functions::math::trunc()),
            power: wrap(datafusion::functions::math::power()),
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
            return match scale_of(scale) {
                Some(kind) => {
                    self.with_scale(name == CEIL, arg, (kind, scale), schema, expr.clone())
                }
                None => Ok(PlannerResult::Original(expr)),
            };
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
                Ok(PlannerResult::Planned(typed(
                    &name, &func, arg, input, out, schema,
                )?))
            }
            Some(Operand::Null) => {
                let out = if rounding { (18, 0) } else { (2, 0) };
                Ok(PlannerResult::Planned(Expr::Cast(Cast::new(
                    Box::new(lit(ScalarValue::Null)),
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
    /// ([`round_type`]); a `FLOAT` or a string gives a `FLOAT` for a constant
    /// scale. What is not planned here goes to the engine.
    fn with_scale(
        &self,
        ceil: bool,
        arg: &Expr,
        (scale, written): (Scale, &Expr),
        schema: &DFSchema,
        expr: RawScalarExpr,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let func = if ceil { &self.ceil } else { &self.floor };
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
                let x = Expr::Cast(Cast::new(Box::new(arg.clone()), decimal(wide)));
                let result = match scale {
                    Scale::Constant(k) if k >= i64::from(input.1) => x,
                    _ => {
                        let Some(places) = scale_places(scale, written, schema)? else {
                            return Ok(PlannerResult::Original(expr));
                        };
                        let Some(unit) = unit_of(scale, &places, wide, &self.power) else {
                            return Ok(PlannerResult::Original(expr));
                        };
                        decimal_to(ceil, &self.trunc, x, wide, places, unit)
                    }
                };
                Ok(PlannerResult::Planned(Expr::Cast(Cast::new(
                    Box::new(result),
                    decimal(out),
                ))))
            }
            // A NULL input counts as NUMBER(18,0).
            Some(Operand::Null) => Ok(PlannerResult::Planned(Expr::Cast(Cast::new(
                Box::new(lit(ScalarValue::Null)),
                decimal(round_type((18, 0), scale)),
            )))),
            None => {
                // A FLOAT (or a string that is not a plain decimal).
                if !arg.get_type(schema)?.is_floating() {
                    return Ok(PlannerResult::Original(expr));
                }
                let x = Expr::Cast(Cast::new(Box::new(arg.clone()), DataType::Float64));
                let rounded =
                    |v: Expr| Expr::ScalarFunction(ScalarFunction::new_udf(func.clone(), vec![v]));
                let planned = match scale {
                    Scale::Constant(k) => {
                        let Ok(places) = i32::try_from(k) else {
                            return Ok(PlannerResult::Original(expr));
                        };
                        // Past the range of a double every value has no digit
                        // below the place: the value stays as it is.
                        if places > 300 {
                            x
                        } else if places < -300 {
                            return Ok(PlannerResult::Original(expr));
                        } else {
                            float_to(
                                ceil,
                                &rounded,
                                &x,
                                places >= 0,
                                lit(10_f64.powi(places.abs())),
                            )?
                        }
                    }
                    Scale::Variable => {
                        let Some(places) = scale_places(scale, written, schema)? else {
                            return Ok(PlannerResult::Original(expr));
                        };
                        let places = Expr::Cast(Cast::new(Box::new(places), DataType::Float64));
                        let power = |exponent: Expr| {
                            Expr::ScalarFunction(ScalarFunction::new_udf(
                                self.power.clone(),
                                vec![lit(10_f64), exponent],
                            ))
                        };
                        let compare = |op, k: f64| {
                            Expr::BinaryExpr(datafusion::logical_expr::BinaryExpr::new(
                                Box::new(places.clone()),
                                op,
                                Box::new(lit(k)),
                            ))
                        };
                        let above = float_to(ceil, &rounded, &x, true, power(places.clone()))?;
                        let below = float_to(
                            ceil,
                            &rounded,
                            &x,
                            false,
                            power(Expr::Negative(Box::new(places.clone()))),
                        )?;
                        // Out of the range of a double the value stays as it
                        // is; a NULL scale matches no branch and gives NULL
                        // through `above`.
                        when(compare(Operator::Gt, 300.0), x.clone())
                            .when(compare(Operator::Lt, -300.0), x.clone())
                            .when(compare(Operator::GtEq, 0.0), above)
                            .otherwise(below)?
                    }
                };
                Ok(PlannerResult::Planned(planned))
            }
        }
    }
}

/// `x`, a `FLOAT`, ceiled or floored (`rounded`) at the place whose power of
/// ten is `factor` (a `FLOAT`), below the point when `fraction`. A place above
/// the point divides and multiplies back, so no power of ten below one
/// (inexact in a double) is used.
fn float_to(
    ceil: bool,
    rounded: &dyn Fn(Expr) -> Expr,
    x: &Expr,
    fraction: bool,
    factor: Expr,
) -> Result<Expr> {
    let (up, down) = if fraction {
        (Operator::Multiply, Operator::Divide)
    } else {
        (Operator::Divide, Operator::Multiply)
    };
    let binary = |l: Expr, op, r: Expr| {
        Expr::BinaryExpr(datafusion::logical_expr::BinaryExpr::new(
            Box::new(l),
            op,
            Box::new(r),
        ))
    };
    let scaled = binary(x.clone(), up, factor.clone());
    let result = binary(rounded(scaled), down, factor.clone());
    // The product can land a hair past a whole number (1.1 * 10 is
    // 11.000000000000002); then the place one unit nearer x is already on the
    // right side of it.
    let (step, side) = if ceil {
        (Operator::Minus, Operator::GtEq)
    } else {
        (Operator::Plus, Operator::LtEq)
    };
    let nearer = binary(
        binary(
            rounded(binary(x.clone(), up, factor.clone())),
            step,
            lit(1_f64),
        ),
        down,
        factor,
    );
    when(binary(nearer.clone(), side, x.clone()), nearer).otherwise(result)
}

/// A string given with a scale is a number on Snowflake, as it is for `ROUND`
/// (#274): a literal by its digits (`NUMBER(18,s)` at least; a form that is
/// not a plain decimal is a `FLOAT`), anything else as `NUMBER(18,5)`.
/// `None` for an argument that is not a string.
fn string_as_number(arg: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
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
        arg.get_type(schema)?,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    );
    Ok((text && !matches!(arg, Expr::Literal(..))).then(|| {
        Expr::Cast(Cast::new(
            Box::new(arg.clone()),
            DataType::Decimal128(18, 5),
        ))
    }))
}

/// `x`, a `DECIMAL(wide)`, ceiled or floored to `places` places below its
/// scale (above the point when negative): cut towards zero, then one `unit`
/// (a `DECIMAL(wide)` of 10 to the power of minus `places`) away from zero
/// when the cut value is on the wrong side of `x`.
fn decimal_to(
    ceil: bool,
    trunc: &Arc<ScalarUDF>,
    x: Expr,
    wide: Fixed,
    places: Expr,
    unit: Expr,
) -> Expr {
    let cut = Expr::Cast(Cast::new(
        Box::new(Expr::ScalarFunction(ScalarFunction::new_udf(
            trunc.clone(),
            vec![x.clone(), places],
        ))),
        decimal(wide),
    ));
    let binary = |l: Expr, op, r: Expr| {
        Expr::BinaryExpr(datafusion::logical_expr::BinaryExpr::new(
            Box::new(l),
            op,
            Box::new(r),
        ))
    };
    let (test, step) = if ceil {
        (Operator::Gt, Operator::Plus)
    } else {
        (Operator::Lt, Operator::Minus)
    };
    Expr::Case(Case::new(
        None,
        vec![(
            Box::new(binary(x, test, cut.clone())),
            Box::new(Expr::Cast(Cast::new(
                Box::new(binary(cut.clone(), step, unit)),
                decimal(wide),
            ))),
        )],
        Some(Box::new(cut)),
    ))
}

/// The scale as the `BIGINT` the engine's `trunc` takes: the constant, or the
/// query's expression cast. `None` when the expression is not a whole number
/// (Snowflake types those by other rules, and the engine refuses them).
fn scale_places(scale: Scale, written: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    Ok(match scale {
        Scale::Constant(k) => Some(lit(k)),
        Scale::Variable => {
            let whole = match written.get_type(schema)? {
                DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64 => true,
                DataType::Decimal128(_, s) => s == 0,
                _ => false,
            };
            whole.then(|| Expr::Cast(Cast::new(Box::new(written.clone()), DataType::Int64)))
        }
    })
}

/// One unit of the place `places` as a `DECIMAL(wide)`: 10 to the power of
/// minus `places`. `None` when `wide` has no room for it.
fn unit_of(scale: Scale, places: &Expr, wide: Fixed, power: &Arc<ScalarUDF>) -> Option<Expr> {
    match scale {
        Scale::Constant(k) => {
            let exponent = i64::from(wide.1).checked_sub(k)?;
            // The unscaled value has one digit more than the exponent.
            if exponent >= i64::from(wide.0) {
                return None;
            }
            let unit = 10_i128.checked_pow(u32::try_from(exponent).ok()?)?;
            Some(lit(ScalarValue::Decimal128(
                Some(unit),
                wide.0,
                i8::try_from(wide.1).ok()?,
            )))
        }
        // Only rows that need a unit compute it (it sits in a CASE branch),
        // as a double, which holds a power of ten up to 10^22 exactly: a unit of
        // more digits than that (scale minus place above 22) is inexact (#274).
        Scale::Variable => Some(Expr::Cast(Cast::new(
            Box::new(Expr::ScalarFunction(ScalarFunction::new_udf(
                power.clone(),
                vec![
                    lit(10_f64),
                    Expr::Negative(Box::new(Expr::Cast(Cast::new(
                        Box::new(places.clone()),
                        DataType::Float64,
                    )))),
                ],
            ))),
            decimal(wide),
        ))),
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
    input: Fixed,
    out: Fixed,
    schema: &DFSchema,
) -> Result<Expr> {
    // Wide enough that the engine's own result doesn't overflow.
    let wide = (input.0.max(out.0).min(MAX_PRECISION), input.1);
    let arg = Expr::Cast(Cast::new(Box::new(arg.clone()), decimal(wide)));
    let result = match name {
        PLUS => arg,
        "sign" => sign(&arg, schema)?,
        _ => Expr::ScalarFunction(ScalarFunction::new_udf(func.clone(), vec![arg])),
    };
    Ok(Expr::Cast(Cast::new(Box::new(result), decimal(out))))
}

/// `-1`, `0` or `1` by the sign of `x`, NULL for NULL. The result is NOT NULL
/// when `x` is: the last comparison then becomes the `ELSE`.
fn sign(x: &Expr, schema: &DFSchema) -> Result<Expr> {
    let zero = Expr::Cast(Cast::new(Box::new(lit(0_i64)), x.get_type(schema)?));
    let compare = |op| {
        Expr::BinaryExpr(datafusion::logical_expr::BinaryExpr::new(
            Box::new(x.clone()),
            op,
            Box::new(zero.clone()),
        ))
    };
    let mut arms = vec![
        (Box::new(compare(Operator::Gt)), Box::new(lit(1_i64))),
        (Box::new(compare(Operator::Lt)), Box::new(lit(-1_i64))),
    ];
    let otherwise = if x.nullable(schema)? {
        arms.push((Box::new(compare(Operator::Eq)), Box::new(lit(0_i64))));
        None
    } else {
        Some(Box::new(lit(0_i64)))
    };
    Ok(Expr::Case(Case::new(None, arms, otherwise)))
}

/// `-x`: a string is read as a `FLOAT` (recorded 2026-12-20, #268); anything
/// else is the engine's own negation.
fn negate(expr: RawScalarExpr, schema: &DFSchema) -> Result<PlannerResult<RawScalarExpr>> {
    let [arg] = expr.args.as_slice() else {
        return Ok(PlannerResult::Original(expr));
    };
    let text = matches!(
        arg.get_type(schema)?,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    );
    let arg = if text {
        Expr::Cast(Cast::new(Box::new(arg.clone()), DataType::Float64))
    } else {
        arg.clone()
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
    let ty = expr.args[0].get_type(schema)?;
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
        Expr::Cast(Cast::new(
            Box::new(sign(&float, schema)?),
            DataType::Float64,
        ))
    }))
}
