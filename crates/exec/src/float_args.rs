//! The arguments of the statistics of two columns, `CORR`, `COVAR_*` and `REGR_*`: the
//! engine's aggregates take `FLOAT`s only, and Snowflake reads a text as a number there
//! (recorded 2027-01-02, #1716). A text is passed through a function whose coercion asks
//! for a `FLOAT`, so the engine adds the conversion, which reads the text as any implied
//! conversion does. Every other argument stays as it is. `REGR_COUNT` only asks whether a
//! value is there, so the text of a column is not read for it; one that is written is.

use std::sync::Arc;

use arrow::array::{Array, Float64Array};
use arrow::datatypes::DataType;
use datafusion::error::Result;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawWindowExpr,
};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};

/// Whether the aggregate `name` is one of these.
fn takes_two(name: &str) -> bool {
    name.starts_with("regr_") || name == "corr" || name.starts_with("covar")
}

fn is_text(t: &DataType) -> bool {
    matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct FloatArg {
    signature: Signature,
    /// Whether only the presence of a text counts: it is then 0 and not read.
    presence: bool,
}

impl ScalarUDFImpl for FloatArg {
    fn name(&self) -> &'static str {
        "snowmock_float_arg"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types
            .iter()
            .map(|t| match t {
                t if is_text(t) && !self.presence => DataType::Float64,
                other => other.clone(),
            })
            .collect())
    }

    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        Ok(match types.first() {
            Some(t) if is_text(t) => DataType::Float64,
            Some(t) => t.clone(),
            None => DataType::Null,
        })
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.into_iter().next() else {
            return datafusion::common::internal_err!("snowmock_float_arg without a value");
        };
        if !is_text(&value.data_type()) {
            return Ok(value);
        }
        let array = value.into_array(args.number_rows)?;
        let present: Float64Array = (0..array.len())
            .map(|row| array.is_valid(row).then_some(0.0))
            .collect();
        Ok(ColumnarValue::Array(Arc::new(present)))
    }
}

fn wrap(name: &str, args: &mut [Expr]) {
    for arg in args {
        let udf = Arc::new(ScalarUDF::new_from_impl(FloatArg {
            signature: Signature::user_defined(Volatility::Immutable),
            presence: name == "regr_count" && !matches!(arg, Expr::Literal(..)),
        }));
        let value = std::mem::take(arg);
        *arg = Expr::ScalarFunction(ScalarFunction::new_udf(udf.clone(), vec![value]));
    }
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_aggregate(
        &self,
        mut expr: RawAggregateExpr,
    ) -> Result<PlannerResult<RawAggregateExpr>> {
        if takes_two(expr.func.name()) {
            wrap(expr.func.name(), &mut expr.args);
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_window(&self, mut expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        let name = expr.func_def.name().to_string();
        if takes_two(&name) {
            wrap(&name, &mut expr.args);
        }
        Ok(PlannerResult::Original(expr))
    }
}
