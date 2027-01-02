//! The arguments of the statistics of two columns, `CORR`, `COVAR_*` and `REGR_*`: the
//! engine's aggregates take `FLOAT`s only, and Snowflake reads a text as a number there
//! (recorded 2027-01-02, #1716). A text is passed through a function whose coercion asks
//! for a `FLOAT`, so the engine adds the conversion, which reads the text as any implied
//! conversion does. Every other argument stays as it is. `REGR_COUNT` only asks whether a
//! value is there in some of the arguments, whatever the type, and converts the others only
//! in the rows where both are there.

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

/// The statistics of two columns, and which of the two each reads as a number. Of the
/// other it only asks whether a value is there.
const STATISTICS: [(&str, [bool; 2]); 12] = [
    ("corr", [true, true]),
    ("covar_pop", [true, true]),
    ("covar_samp", [true, true]),
    ("regr_slope", [true, true]),
    ("regr_intercept", [true, true]),
    ("regr_r2", [true, true]),
    ("regr_sxy", [true, true]),
    ("regr_syy", [true, true]),
    ("regr_sxx", [false, true]),
    ("regr_avgx", [false, true]),
    ("regr_avgy", [true, false]),
    ("regr_count", [false, true]),
];

/// Which arguments of the aggregate `name` are read, if it is one of these.
pub(crate) fn reads(name: &str) -> Option<[bool; 2]> {
    STATISTICS
        .iter()
        .find(|(statistic, _)| *statistic == name)
        .map(|(_, reads)| *reads)
}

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

/// Whether `expr` is a `NULL` as the statement writes it, cast or not.
fn written_null(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(value, _) => value.is_null(),
        Expr::Cast(cast) => written_null(&cast.expr),
        _ => false,
    }
}

fn wrap(name: &str, args: &mut [Expr]) -> Result<()> {
    // One value twice is there or not at once, and the engine takes `DISTINCT` of it
    // only as long as the two stay the same.
    if let Some(reads) = reads(name)
        && let [y, x] = args
        && y != x
    {
        let there = |arg: &Expr| call(crate::variant::unread(arg).clone(), true);
        let (there_y, there_x) = (there(y), there(x));
        // `REGR_R2` reads both in every row, and `REGR_SXY` unless the other is a
        // written `NULL`.
        let always =
            |other: &Expr| name == "regr_r2" || (name == "regr_sxy" && !written_null(other));
        let (always_y, always_x) = (always(x), always(y));
        let guarded = |arg: &mut Expr, read: bool, other: Expr| -> Result<Expr> {
            let arg = std::mem::take(arg);
            // The guard reads the other a second time, which a volatile one answers
            // differently. A `RANDOM` or `SEQn` that not every row reaches gives other
            // values, or none.
            let stays = |e: &Expr| -> Result<bool> {
                Ok(e.is_volatile() || crate::seeded::has_counter(e)?)
            };
            if read && !stays(&arg)? && !stays(&other)? {
                when(other.is_not_null(), arg).end()
            } else {
                Ok(arg)
            }
        };
        let first = guarded(y, reads[0] && !always_y, there_x)?;
        let second = guarded(x, reads[1] && !always_x, there_y)?;
        *y = call(first, !reads[0]);
        *x = call(second, !reads[1]);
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
