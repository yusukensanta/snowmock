//! `EQUAL_NULL`, `BOOLAND`, `BOOLOR`, `BOOLXOR` and `BOOLNOT`.
//!
//! `EQUAL_NULL(a, b)` is `a IS NOT DISTINCT FROM b`: `snowmock-sql` writes it as
//! `a <=> b`, so that it compares values as that does. The planner here counts
//! the arguments of a call, and refuses a date, time or timestamp beside a
//! number or a boolean in a `<=>`, where the engine would find no two equal.
//! The `BOOL…` functions take
//! numbers only, no booleans: each argument is the cast to `NUMBER(18,0)`, so
//! `0.3` is false, and the result is that of `AND`, `OR`, `!=` or `NOT` of
//! whether they are zero (recorded on Snowflake 2026-12-26,
//! `recorded_calls/booleans.txt`). Each is planned as that expression.

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ExprSchemable, Operator, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, TypeSignature, Volatility, binary_expr,
};
use datafusion::sql::sqlparser::ast::BinaryOperator;
use snowmock_core::SfError;

use crate::variant::Kind;
use crate::{args, iff, mixed_bytes};

/// The names and how many arguments each takes.
const NAMES: [(&str, usize); 5] = [
    ("equal_null", 2),
    ("booland", 2),
    ("boolor", 2),
    ("boolxor", 2),
    ("boolnot", 1),
];

/// The names, for [`Planner`] to replace.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    NAMES.into_iter().map(|(name, _)| {
        ScalarUDF::from(Named {
            name,
            // The planner checks the arguments, so they fail with Snowflake's codes.
            signature: Signature::one_of(
                vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
                Volatility::Immutable,
            ),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Named {
    name: &'static str,
    signature: Signature,
}

impl ScalarUDFImpl for Named {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} is planned as an expression", self.name)
    }
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    /// `a <=> b`, which `EQUAL_NULL` is written as.
    fn plan_binary_op(
        &self,
        expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        if expr.op == BinaryOperator::Spaceship {
            // A type that can't be told yet is left to the engine.
            let ty = |e: &Expr| e.get_type(schema).unwrap_or(DataType::Null);
            let temporal = |t: &DataType| {
                matches!(
                    t,
                    DataType::Date32 | DataType::Time64(_) | DataType::Timestamp(..)
                )
            };
            let plain = |t: &DataType| t.is_numeric() || *t == DataType::Boolean;
            let (left, right) = (ty(&expr.left), ty(&expr.right));
            if (temporal(&left) && plain(&right)) || (plain(&left) && temporal(&right)) {
                return Err(mixed_bytes::unlike(&expr.left, &expr.right, schema)?);
            }
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let name = expr.func.name();
        let Some(&(name, takes)) = NAMES.iter().find(|(n, _)| *n == name) else {
            return Ok(PlannerResult::Original(expr));
        };
        let called = name.to_ascii_uppercase();
        let got = expr.args.len();
        if got != takes {
            return Err(sf(args::arity(&called, takes, got)));
        }
        let mut args = expr.args.into_iter();
        let (Some(first), second) = (args.next(), args.next()) else {
            return internal_err!("{called} takes a value");
        };
        if name == "equal_null" {
            // With `OVER` or `DISTINCT`, which `snowmock-sql` leaves as they are.
            return Err(sf(SfError::not_supported(format!("{called} in this form"))));
        }
        check_numbers(&called, std::iter::once(&first).chain(&second), schema)?;
        let zero = Expr::Literal(ScalarValue::Decimal128(Some(0), 18, 0), None);
        let number = |value: Expr| Expr::Cast(Cast::new(Box::new(value), NUMBER));
        let truth = |value: Expr| binary_expr(number(value), Operator::NotEq, zero.clone());
        let Some(second) = second else {
            let not = binary_expr(number(first), Operator::Eq, zero.clone());
            return Ok(PlannerResult::Planned(not));
        };
        let (first, second) = (truth(first), truth(second));
        Ok(PlannerResult::Planned(match name {
            "booland" => first.and(second),
            "boolor" => first.or(second),
            _ => binary_expr(first, Operator::NotEq, second),
        }))
    }
}

/// The type that the `BOOL…` functions read an argument as.
const NUMBER: DataType = DataType::Decimal128(18, 0);

/// `001044` for a value that is no number and can't be read as one.
fn check_numbers<'a>(
    name: &str,
    values: impl Iterator<Item = &'a Expr> + Clone,
    schema: &DFSchema,
) -> Result<()> {
    for value in values.clone() {
        let ty = value.get_type(schema)?;
        let takes = ty.is_string()
            || ty == DataType::Null
            || ty.is_integer()
            || ty.is_floating()
            || matches!(ty, DataType::Decimal128(..))
            || Kind::of(&ty) == Some(Kind::Variant);
        if !takes {
            let types: Result<Vec<_>> = values.map(|v| iff::type_name(v, schema)).collect();
            let message = format!(
                "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
                 function '{name}': ({})",
                types?.join(", ")
            );
            return Err(sf(SfError::new("001044", "42P13", message)));
        }
    }
    Ok(())
}

fn sf(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}
