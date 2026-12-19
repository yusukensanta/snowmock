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
//!   ([`crate::round_types`]).
//!
//! A `NULL` argument gives `NUMBER(2,0)` (`NUMBER(18,0)` for `CEIL` and
//! `FLOOR`). A `FLOAT` stays one, and so does a string, which Snowflake
//! converts to a `FLOAT`. `ABS`, `CEIL` and `FLOOR` over a string, and the
//! scale argument of `CEIL` and `FLOOR`, are left to the engine.
//!
//! `SIGN` and unary plus are not engine functions, and the engine plans
//! `CEIL` and `FLOOR` itself, without asking [`Planner`]. The SQL rewrite
//! turns `+x` into `snowmock_plus(x)`, `CEIL(x)` into `snowmock_ceil(x)` and
//! `FLOOR(x)` into `snowmock_floor(x)`. These and `sign` are registered only
//! so the planner finds them, and it replaces each call.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Case, ScalarFunction};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ExprSchemable, Operator, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility, lit,
};
use snowmock_core::SfError;

use crate::arith::{Fixed, MAX_PRECISION, Operand, operand};
use crate::round_types::{Scale, result_type as round_type};

/// The engine name of unary plus.
pub(crate) const PLUS: &str = "snowmock_plus";
/// The engine names of `CEIL` and `FLOOR`.
const CEIL: &str = "snowmock_ceil";
const FLOOR: &str = "snowmock_floor";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![
        ScalarUDF::from(Placeholder::new("sign")),
        ScalarUDF::from(Placeholder::new(PLUS)),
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
            signature: Signature::any(1, Volatility::Immutable),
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
            internal_err!("{} is planned away", self.name)
        }
    }
}

/// Plans the calls of this module's functions.
#[derive(Debug)]
pub(crate) struct Planner {
    ceil: Arc<ScalarUDF>,
    floor: Arc<ScalarUDF>,
}

impl Planner {
    pub(crate) fn new() -> Self {
        let wrap = |f| Arc::new(crate::null_args::wrap(f));
        Self {
            ceil: wrap(datafusion::functions::math::ceil()),
            floor: wrap(datafusion::functions::math::floor()),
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
        if !matches!(name.as_str(), "abs" | CEIL | FLOOR | "sign" | PLUS) {
            return Ok(PlannerResult::Original(expr));
        }
        // Other arities are the engine's to judge.
        let [arg] = expr.args.as_slice() else {
            return Ok(PlannerResult::Original(expr));
        };
        let rounding = matches!(name.as_str(), CEIL | FLOOR);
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
