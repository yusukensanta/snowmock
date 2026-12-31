//! A whole number that is a column by itself, as the `NUMBER` of its digits.
//!
//! `snowmock-sql` puts such a literal into a function, [`DIGITS`], and
//! [`Planner`] makes it a decimal while the statement is planned: `7` is a
//! `DECIMAL(1,0)`. So what reads the column is planned as over one of a table.
//!
//! With three arguments the function is a value that needs at least the digits of a
//! `NUMBER(p, s)` where it stands: the value of `LAG` beside a longer string as its
//! default, and the key of a `RANGE` frame, whose offset the engine reads as the
//! type of the key. With one it is the value of `LAG` beside a `BOOLEAN` default,
//! which makes it one.
//!
//! One place takes it badly. The engine makes one type of the branches of a set
//! operation: a decimal for a decimal beside a `FLOAT`, and too few digits for one
//! beside an integer of its own. In a statement with such a set operation
//! ([`crate::set_cells::mixes_decimals`]) [`give_up`] has all literals stay the
//! engine's integers, and it is planned as it was up to v0.24.0. That is decided
//! before anything else is made of the plan.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arrow::datatypes::{DataType, FieldRef};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::FunctionRegistry;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility, cast,
};
use datafusion::prelude::SessionContext;
use snowmock_sql::DIGITS;

use crate::typing::TypeOf as _;
use crate::{iff, now};

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Digits {
        given_up: Arc::default(),
        signature: Signature::variadic_any(Volatility::Immutable),
    })
}

#[derive(Debug)]
struct Digits {
    /// Whether the literals of the statement stay the engine's integers.
    given_up: Arc<AtomicBool>,
    signature: Signature,
}

impl PartialEq for Digits {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.given_up, &other.given_up)
    }
}

impl Eq for Digits {}

impl std::hash::Hash for Digits {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        DIGITS.hash(state);
    }
}

impl ScalarUDFImpl for Digits {
    fn name(&self) -> &'static str {
        DIGITS
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("{DIGITS} is replaced while the statement is planned")
    }

    fn return_field_from_args(&self, _args: ReturnFieldArgs) -> Result<FieldRef> {
        internal_err!("{DIGITS} is replaced while the statement is planned")
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{DIGITS} is replaced while the statement is planned")
    }
}

/// Has the session `ctx` plan the literals of `sql` as the engine's integers from
/// now on. Whether it didn't yet, and `sql` has one.
pub(crate) fn give_up(ctx: &SessionContext, sql: &str) -> Result<bool> {
    let function = ctx.udf(DIGITS)?;
    let Some(digits) = function.inner().downcast_ref::<Digits>() else {
        return internal_err!("{DIGITS} is another function");
    };
    Ok(sql.contains(DIGITS) && !digits.given_up.swap(true, Ordering::Relaxed))
}

/// Whether a statement can fail with `error` for the digits of a literal alone: the
/// step of a recursive CTE whose anchor is a `*` has to have the anchor's type, and
/// the step of a `RESAMPLE` is read as the type of its column, to 15 places where a
/// literal stands beside a `FLOAT`.
pub(crate) fn fails_for_digits(error: &DataFusionError) -> bool {
    error.to_string().contains("in the non-recursive term but")
        || now::sf_cause(error).is_some_and(|e| e.code == "009959")
}

/// `value` as a `BOOLEAN`, if it is a decimal: the engine casts only its own integers
/// to one.
fn as_boolean(value: &Expr, schema: &DFSchema) -> Result<Expr> {
    Ok(match value.type_of(schema)? {
        ty @ DataType::Decimal128(..) => {
            let zero = ScalarValue::Int64(Some(0)).cast_to(&ty)?;
            value.clone().not_eq(Expr::Literal(zero, None))
        }
        _ => value.clone(),
    })
}

/// `value` with at least the digits of a `NUMBER(precision, scale)`, if it is a decimal.
fn at_least(value: &Expr, (precision, scale): (i64, i64), schema: &DFSchema) -> Result<Expr> {
    let ty = value.type_of(schema)?;
    let DataType::Decimal128(own, places) = ty else {
        return Ok(value.clone());
    };
    let (Ok(places), Ok(precision), Ok(scale)) = (
        u8::try_from(places),
        u8::try_from(precision),
        u8::try_from(scale),
    ) else {
        return Ok(value.clone());
    };
    let (precision, scale) = iff::common((own, places), (precision, scale));
    let wide = DataType::Decimal128(precision, i8::try_from(scale).unwrap_or(0));
    Ok(if wide == ty {
        value.clone()
    } else {
        cast(value.clone(), wide)
    })
}

/// The number that `expr` writes, with its minus signs. A constant and no cast: the
/// engine names a call without the casts in it, and `SUM(7)` beside `SUM(7::INT)` would
/// be two columns of one name.
fn constant(expr: &Expr) -> Result<Option<ScalarValue>> {
    Ok(match expr {
        Expr::Literal(value, _) => Some(value.clone()),
        Expr::Negative(inner) => constant(inner)?
            .map(|value| value.arithmetic_negate())
            .transpose()?,
        _ => None,
    })
}

/// Replaces [`DIGITS`].
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let RawScalarExpr { func, args } = &expr;
        let Some(digits) = func.inner().downcast_ref::<Digits>() else {
            return Ok(PlannerResult::Original(expr));
        };
        let (number, count) = match args.as_slice() {
            [value] => return as_boolean(value, schema).map(PlannerResult::Planned),
            [number, Expr::Literal(ScalarValue::Int64(Some(count)), _)] => (number, count),
            [
                value,
                Expr::Literal(ScalarValue::Int64(Some(precision)), _),
                Expr::Literal(ScalarValue::Int64(Some(scale)), _),
            ] => return at_least(value, (*precision, *scale), schema).map(PlannerResult::Planned),
            _ => return internal_err!("{DIGITS} takes a number and its digits"),
        };
        let number = number.clone();
        if digits.given_up.load(Ordering::Relaxed) {
            return Ok(PlannerResult::Planned(number));
        }
        let Ok(precision) = u8::try_from(*count) else {
            return internal_err!("{DIGITS} of a number with {count} digits");
        };
        let ty = DataType::Decimal128(precision, 0);
        Ok(PlannerResult::Planned(match constant(&number)? {
            Some(value) => Expr::Literal(value.cast_to(&ty)?, None),
            None => cast(number, ty),
        }))
    }
}
