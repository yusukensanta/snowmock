//! The arguments of the statistics of two columns, `CORR`, `COVAR_*` and `REGR_*`: the
//! engine's aggregates take `FLOAT`s only, and Snowflake reads a text as a number there
//! (recorded 2027-01-02, #1716). A text is passed through a function whose coercion asks
//! for a `FLOAT`, so the engine adds the conversion, which reads the text as any implied
//! conversion does. Every other argument stays as it is. `REGR_COUNT` only asks whether a
//! value is there in its first argument, whatever the type, and converts the second only in
//! the rows where the first is there.

use std::sync::Arc;

use arrow::array::{Array, Float64Array};
use arrow::datatypes::DataType;
use datafusion::error::Result;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawWindowExpr,
};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility, when,
};

/// The name of the function that only tells whether a value is there, which any type has.
pub(crate) const PRESENCE: &str = "snowmock_stat_presence";

/// Whether the aggregate `name` is one of these.
fn takes_two(name: &str) -> bool {
    name.starts_with("regr_") || name == "corr" || name.starts_with("covar")
}

fn is_text(t: &DataType) -> bool {
    matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct StatArg {
    signature: Signature,
    /// Whether only the presence of the value counts: it is then 0 and not read.
    presence: bool,
}

impl ScalarUDFImpl for StatArg {
    fn name(&self) -> &'static str {
        if self.presence {
            PRESENCE
        } else {
            "snowmock_stat_arg"
        }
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
            _ if self.presence => DataType::Float64,
            Some(t) if is_text(t) => DataType::Float64,
            Some(t) => t.clone(),
            None => DataType::Null,
        })
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(value) = args.args.into_iter().next() else {
            return datafusion::common::internal_err!("snowmock_stat_arg without a value");
        };
        if !self.presence {
            return Ok(value);
        }
        let array = value.into_array(args.number_rows)?;
        let nulls = array.logical_nulls();
        let present: Float64Array = (0..array.len())
            .map(|row| {
                nulls
                    .as_ref()
                    .is_none_or(|n| n.is_valid(row))
                    .then_some(0.0)
            })
            .collect();
        Ok(ColumnarValue::Array(Arc::new(present)))
    }
}

fn call(arg: Expr, presence: bool) -> Expr {
    let udf = Arc::new(ScalarUDF::new_from_impl(StatArg {
        signature: Signature::user_defined(Volatility::Immutable),
        presence,
    }));
    Expr::ScalarFunction(ScalarFunction::new_udf(udf, vec![arg]))
}

fn wrap(name: &str, args: &mut [Expr]) -> Result<()> {
    if name == "regr_count"
        && let [y, x] = args
    {
        *y = call(std::mem::take(y), true);
        // The guard reads `y` a second time, which a volatile one answers differently.
        let read = if y.is_volatile() {
            std::mem::take(x)
        } else {
            when(y.clone().is_not_null(), std::mem::take(x)).end()?
        };
        *x = call(read, false);
        return Ok(());
    }
    for arg in args {
        *arg = call(std::mem::take(arg), false);
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_aggregate(
        &self,
        mut expr: RawAggregateExpr,
    ) -> Result<PlannerResult<RawAggregateExpr>> {
        if takes_two(expr.func.name()) {
            wrap(expr.func.name(), &mut expr.args)?;
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_window(&self, mut expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        let name = expr.func_def.name().to_string();
        if takes_two(&name) {
            wrap(&name, &mut expr.args)?;
        }
        Ok(PlannerResult::Original(expr))
    }
}
