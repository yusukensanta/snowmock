//! `CEIL(x, k)` and `FLOOR(x, k)` as a `FLOAT`, with `x` written once.
//!
//! The planner (`number_funcs.rs`) hands the cut to this function. It was a
//! `CASE` that wrote `x` four times or more, so the plan grew about seven times
//! for each call nested in another, and a volatile `x` was drawn again at each
//! of those places (#378).

use std::cmp::Ordering;
use std::sync::Arc;

use datafusion::arrow::array::{Array, Float64Array};
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::common::cast::{as_boolean_array, as_float64_array};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Case;
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility, lit,
};

/// The engine names of the cut at a constant place: `(x, factor, fraction)`,
/// where `factor` is the power of ten and `fraction` is true below the point.
pub(crate) const CEIL: &str = "snowmock_ceil_float";
pub(crate) const FLOOR: &str = "snowmock_floor_float";
/// The engine names of the cut at a computed place: `(places, x)`.
pub(crate) const CEIL_AT: &str = "snowmock_ceil_float_at";
pub(crate) const FLOOR_AT: &str = "snowmock_floor_float_at";

/// The cut of `ceil` (else the floor) at a constant place, or at a place that
/// is computed for each row.
pub(crate) fn function(ceil: bool, computed: bool) -> Arc<ScalarUDF> {
    Arc::new(ScalarUDF::from(FloatStep {
        ceil,
        computed,
        signature: Signature::any(if computed { 2 } else { 3 }, Volatility::Immutable),
    }))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct FloatStep {
    ceil: bool,
    computed: bool,
    signature: Signature,
}

impl ScalarUDFImpl for FloatStep {
    fn name(&self) -> &str {
        match (self.ceil, self.computed) {
            (true, false) => CEIL,
            (false, false) => FLOOR,
            (true, true) => CEIL_AT,
            (false, true) => FLOOR_AT,
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Float64)
    }

    /// Not null when the arguments are not (#152).
    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(
            self.name(),
            DataType::Float64,
            nullable,
        )))
    }

    /// A `NULL` place gives `NULL` without reading `x` for a row, so a
    /// conversion in `x` that fails doesn't. `x` stays in the plan, in a branch
    /// that is never taken: the engine still computes an aggregate or a
    /// subquery in it, which can fail.
    fn simplify(&self, args: Vec<Expr>, _info: &SimplifyContext) -> Result<ExprSimplifyResult> {
        match <[Expr; 2]>::try_from(args) {
            Ok([places, x])
                if self.computed && places.as_literal().is_some_and(ScalarValue::is_null) =>
            {
                let never = Box::new(lit(ScalarValue::Boolean(None)));
                Ok(ExprSimplifyResult::Simplified(Expr::Case(Case::new(
                    None,
                    vec![(never, Box::new(x))],
                    Some(Box::new(lit(ScalarValue::Float64(None)))),
                ))))
            }
            Ok(args) => Ok(ExprSimplifyResult::Original(args.into())),
            Err(args) => Ok(ExprSimplifyResult::Original(args)),
        }
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let out: Float64Array = match (self.computed, arrays.as_slice()) {
            (false, [x, factor, fraction]) => {
                let x = as_float64_array(x)?;
                let factor = as_float64_array(factor)?;
                let fraction = as_boolean_array(fraction)?;
                (0..x.len())
                    .map(|row| {
                        x.is_valid(row).then(|| {
                            cut(
                                self.ceil,
                                x.value(row),
                                fraction.value(row),
                                factor.value(row),
                            )
                        })
                    })
                    .collect()
            }
            (true, [places, x]) => {
                let places = as_float64_array(places)?;
                let x = as_float64_array(x)?;
                (0..x.len())
                    .map(|row| {
                        (x.is_valid(row) && places.is_valid(row))
                            .then(|| cut_at(self.ceil, x.value(row), places.value(row)))
                    })
                    .collect()
            }
            _ => {
                return Err(DataFusionError::Internal(format!(
                    "wrong number of arguments for {}",
                    self.name()
                )));
            }
        };
        Ok(ColumnarValue::Array(Arc::new(out)))
    }
}

/// `x` cut at `places`, any real number. Out of the range of a double the value
/// stays as it is. Numbers compare as the engine compares them, in the total
/// order, in which a NaN is above or below all others.
fn cut_at(ceil: bool, x: f64, places: f64) -> f64 {
    if places.total_cmp(&300.0) == Ordering::Greater || places.total_cmp(&-300.0) == Ordering::Less
    {
        x
    } else if places.total_cmp(&0.0) == Ordering::Less {
        cut(ceil, x, false, 10_f64.powf(-places))
    } else {
        cut(ceil, x, true, 10_f64.powf(places))
    }
}

/// `x` ceiled or floored at the place whose power of ten is `factor`, below the
/// point when `fraction`. A place above the point divides and multiplies back,
/// so no power of ten below one (inexact in a double) is used.
fn cut(ceil: bool, x: f64, fraction: bool, factor: f64) -> f64 {
    let up = |v: f64| if fraction { v * factor } else { v / factor };
    let down = |v: f64| if fraction { v / factor } else { v * factor };
    let rounded = if ceil { up(x).ceil() } else { up(x).floor() };
    // The product can land a hair past a whole number (1.1 * 10 is
    // 11.000000000000002); then the place one unit nearer x is already on the
    // right side of it.
    let nearer = down(if ceil { rounded - 1.0 } else { rounded + 1.0 });
    let holds = if ceil {
        nearer.total_cmp(&x) != Ordering::Less
    } else {
        nearer.total_cmp(&x) != Ordering::Greater
    };
    if holds { nearer } else { down(rounded) }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
    use datafusion::logical_expr::Expr;
    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::lazy::tests::work;

    const T0: Timestamp = Timestamp::from_micros(0);

    /// By the nodes of the plan: the time would be hours if this broke.
    #[test]
    fn plans_grow_with_the_length_of_the_statement() {
        let run = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                let calls = [
                    "ceil(@::float, 1)",
                    "floor(@::float, -1)",
                    "ceil(@::float, k)",
                    "floor(1.5::float, @)",
                ];
                for call in calls {
                    for sql in ["select @ v from t", "select k from t where @ > 1"] {
                        let t = "(select column1::float x, column2 k from (values (1.5, 1))) t";
                        let mut nodes = Vec::new();
                        for levels in [1, 2, 3] {
                            let nested = (0..levels)
                                .fold("x".into(), |inner: String, _| call.replace('@', &inner));
                            nodes.push(
                                work(
                                    &sql.replace('@', &nested)
                                        .replace("from t", &format!("from {t}")),
                                )
                                .await
                                .0,
                            );
                        }
                        // A level adds no more than the one before it.
                        assert!(
                            nodes[2] - nodes[1] <= nodes[1] - nodes[0],
                            "{call} in {sql}: {nodes:?}"
                        );
                    }
                }
            });
        };
        let thread = std::thread::Builder::new().stack_size(64 << 20);
        thread.spawn(run).unwrap().join().unwrap();
    }

    fn row(sql: &str) -> Vec<Value> {
        let engine = crate::Engine::new(PartitionStore::in_memory());
        engine.query(sql, vec![], T0).unwrap().rows.remove(0)
    }

    #[test]
    fn a_float_is_cut_at_a_constant_and_at_a_computed_place() {
        let values = row(
            "select snowmock_ceil(f, 1), snowmock_floor(f, 1), snowmock_ceil(f, -1), \
             snowmock_ceil(f, k), snowmock_floor(f, k - 2), snowmock_ceil(f, k * 400), \
             snowmock_floor(f, k * -400), snowmock_ceil(f, n), snowmock_ceil(g, 1), \
             snowmock_floor(g, k) \
             from (select cast(1.15 as double) f, 1 k, null::int n, cast(null as double) g)",
        );
        let float = Value::Float;
        assert_eq!(
            values,
            vec![
                float(1.2),
                float(1.1),
                float(10.0),
                float(1.2),
                float(0.0),
                float(1.15),
                float(1.15),
                Value::Null,
                Value::Null,
                Value::Null,
            ]
        );
    }

    #[test]
    fn a_null_place_still_computes_an_aggregate() {
        let engine = crate::Engine::new(PartitionStore::in_memory());
        let sql = "select snowmock_ceil(sum(cast(s as double)), null::int) from (select 'x' s)";
        let error = engine.query(sql, vec![], T0).unwrap_err();
        assert_eq!(error.code, "100038", "{error:?}");
    }

    #[test]
    fn a_null_place_reads_no_value() {
        for call in [
            "snowmock_ceil(cast(s as double), null::int)",
            "snowmock_floor(cast(s as double), cast(null as double))",
        ] {
            let value = row(&format!("select {call} from (values ('x'), ('y')) v(s)"));
            assert_eq!(value, vec![Value::Null], "{call}");
        }
    }

    /// A volatile value is drawn once for each row, not once at each place
    /// that the cut needs it.
    #[test]
    fn a_volatile_value_is_written_once() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let ctx = crate::tests::empty_context();
            for sql in [
                "select snowmock_ceil(cast(random() as double), 1)",
                "select snowmock_floor(cast(1.5 as double), random())",
            ] {
                let plan = crate::plan(&ctx, sql, &crate::tests::utc(), &[])
                    .await
                    .unwrap()
                    .into_optimized_plan()
                    .unwrap();
                let mut calls = 0;
                plan.apply_expressions(|e| {
                    e.apply(|e| {
                        calls += usize::from(
                            matches!(e, Expr::ScalarFunction(f) if f.func.name() == "random"),
                        );
                        Ok(TreeNodeRecursion::Continue)
                    })
                })
                .unwrap();
                assert_eq!(calls, 1, "{}", plan.display_indent());
            }
        });
    }
}
