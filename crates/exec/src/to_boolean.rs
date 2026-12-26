//! `TO_BOOLEAN` and `TRY_TO_BOOLEAN`.
//!
//! Both are the casts `::BOOLEAN` and `TRY_CAST(.. AS BOOLEAN)` for the types
//! that they take (recorded on Snowflake 2026-12-26, #569): a `FLOAT`, a date,
//! a time, a timestamp and binary fail with `001007`, and `TRY_TO_BOOLEAN`
//! takes a text or a boolean only (`001065`).

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    Cast, ColumnarValue, Expr, ExprSchemable, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, TryCast, Volatility,
};
use snowmock_core::SfError;

use crate::variant::Kind;
use crate::{args, iff, mixed_bytes};

const TO: &str = "to_boolean";
const TRY: &str = "try_to_boolean";

/// The names, for [`Planner`] to replace.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    [TO, TRY].into_iter().map(|name| {
        ScalarUDF::from(Named {
            name,
            signature: Signature::variadic_any(Volatility::Immutable),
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
        internal_err!("{} is planned as a cast", self.name)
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
        if name != TO && name != TRY {
            return Ok(PlannerResult::Original(expr));
        }
        let try_ = name == TRY;
        let called = name.to_ascii_uppercase();
        let got = expr.args.len();
        let (Some(value), 1) = (expr.args.into_iter().next(), got) else {
            return Err(sf(args::arity(&called, 1, got)));
        };
        Ok(PlannerResult::Planned(convert(
            &called, try_, value, schema,
        )?))
    }
}

/// The cast that `name` of `value` is.
fn convert(name: &str, try_: bool, value: Expr, schema: &DFSchema) -> Result<Expr> {
    let ty = value.get_type(schema)?;
    let number = ty.is_integer() || matches!(ty, DataType::Decimal128(..));
    // A value in a struct is a `VARIANT`, `OBJECT` or `ARRAY`.
    let semi = Kind::of(&ty).is_some();
    let takes = ty.is_string() || ty == DataType::Boolean || number || semi || ty == DataType::Null;
    if !takes {
        return Err(sf(SfError::new(
            "001007",
            "22023",
            format!(
                "SQL compilation error:\ninvalid type [{name}({})] for parameter 'TO_BOOLEAN'",
                mixed_bytes::written(&value).to_ascii_uppercase()
            ),
        )));
    }
    if try_ && (number || semi || ty == DataType::Null) {
        let from = iff::type_name(&value, schema)?;
        return Err(sf(SfError::new(
            "001065",
            "22023",
            format!(
                "SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of \
                 types {from} and BOOLEAN"
            ),
        )));
    }
    let value = Box::new(value);
    Ok(if try_ {
        Expr::TryCast(TryCast::new(value, DataType::Boolean))
    } else {
        Expr::Cast(Cast::new(value, DataType::Boolean))
    })
}

fn sf(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}
