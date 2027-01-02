//! `EQUAL_NULL`, `BOOLAND`, `BOOLOR`, `BOOLXOR` and `BOOLNOT`.
//!
//! `EQUAL_NULL(a, b)` is `a IS NOT DISTINCT FROM b`: `snowmock-sql` writes it as
//! `a <=> b`, so that it compares values as that does, and the planner here
//! counts the arguments of a call. The `BOOL…` functions take
//! numbers only, no booleans: each argument is the cast to `NUMBER(18,0)`, so
//! `0.3` is false, and the result is that of `AND`, `OR`, `!=` or `NOT` of
//! whether they are zero (recorded on Snowflake 2026-12-26,
//! `recorded_calls/booleans.txt`). `BOOLNOT` is planned as that expression. The
//! others read both arguments, also where the first one decides: `BOOLOR(1, 'abc')`
//! is `100038` (recorded 2027-01-01, #1716).

use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::array::{BooleanArray, Decimal128Array, Scalar};
use arrow::compute::kernels::cmp::neq;
use arrow::compute::{and_kleene, or_kleene};
use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, Operator, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility, binary_expr,
};
use snowmock_core::SfError;

use crate::variant::Kind;
use crate::{args, iff};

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
    let names = NAMES.into_iter().map(|(name, _)| name);
    names.map(|name| ScalarUDF::from(Named::new(name)))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Named {
    name: &'static str,
    signature: Signature,
}

impl Named {
    fn new(name: &'static str) -> Self {
        // The planner checks the arguments, so they fail with Snowflake's codes.
        let signature = Signature::one_of(
            vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
            Volatility::Immutable,
        );
        Self { name, signature }
    }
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

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [first, second] = call.args.as_slice() else {
            return internal_err!("{} is gone once it is planned", self.name);
        };
        args::result(&call.args, call.number_rows, |rows| {
            let truth = |value: &ColumnarValue| -> Result<BooleanArray> {
                let numbers = value.to_array(rows)?;
                let zero = Decimal128Array::new_scalar(0).into_inner();
                let zero = zero.with_precision_and_scale(18, 0)?;
                Ok(neq(&numbers, &Scalar::new(zero))?)
            };
            let (first, second) = (truth(first)?, truth(second)?);
            Ok(Arc::new(match self.name {
                "booland" => and_kleene(&first, &second)?,
                "boolor" => or_kleene(&first, &second)?,
                _ => neq(&first, &second)?,
            }))
        })
    }
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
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
        let Some(second) = second else {
            let not = binary_expr(number(first), Operator::Eq, zero);
            return Ok(PlannerResult::Planned(not));
        };
        let both = ScalarUDF::from(Named::new(name));
        let call = both.call(vec![number(first), number(second)]);
        Ok(PlannerResult::Planned(call))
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
        let ty = value.type_of(schema)?;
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
