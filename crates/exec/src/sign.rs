//! `SIGN`, with its argument written once.
//!
//! The engine has no sign of a `DECIMAL`, and the planner (`number_funcs.rs`)
//! used to write a `CASE` over the comparisons with zero. That wrote the
//! argument three times, so nested `SIGN`s took three times as long to plan at
//! each level, and a volatile argument was drawn at each place (#789). The
//! comparisons also followed the total order of doubles, in which `-0.0` is
//! below zero and a `NaN` above it; Snowflake gives 0 for both (recorded
//! 2026-12-26).

use std::sync::Arc;

use datafusion::arrow::array::{Array, Int64Array};
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::cast::{as_decimal128_array, as_float64_array};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};

/// The engine name: `-1`, `0` or `1` by the sign of a `DECIMAL` or a double.
pub(crate) const NAME: &str = "snowmock_sign";

pub(crate) fn function() -> Arc<ScalarUDF> {
    Arc::new(ScalarUDF::from(Sign {
        signature: Signature::any(1, Volatility::Immutable),
    }))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Sign {
    signature: Signature,
}

impl ScalarUDFImpl for Sign {
    fn name(&self) -> &str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Int64)
    }

    /// Not null when the argument is not.
    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(NAME, DataType::Int64, nullable)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let [x] = arrays.as_slice() else {
            return Err(DataFusionError::Internal(format!(
                "{NAME} takes one argument"
            )));
        };
        let signs: Int64Array = if matches!(x.data_type(), DataType::Decimal128(..)) {
            let x = as_decimal128_array(x)?;
            x.iter()
                .map(|v| v.map(|v| i64::from(v > 0) - i64::from(v < 0)))
                .collect()
        } else {
            let x = as_float64_array(x)?;
            let sign = |v: f64| i64::from(v > 0.0) - i64::from(v < 0.0);
            x.iter().map(|v| v.map(sign)).collect()
        };
        Ok(ColumnarValue::Array(Arc::new(signs)))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::lazy::tests::work;

    /// By the nodes of the plan: the time would be hours if this broke.
    #[test]
    fn plans_grow_with_the_length_of_the_statement() {
        let run = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                for sql in ["select @ v from t", "select i from t where @ > 0"] {
                    let t = "(select column1 i from (values (1), (-1))) t";
                    let mut nodes = Vec::new();
                    for levels in [2, 4, 6] {
                        let nested = (0..levels)
                            .fold("i".into(), |inner: String, _| format!("sign({inner})"));
                        let sql = sql
                            .replace('@', &nested)
                            .replace("from t", &format!("from {t}"));
                        nodes.push(work(&sql).await.0);
                    }
                    assert!(
                        nodes[2] - nodes[1] <= nodes[1] - nodes[0],
                        "{sql}: {nodes:?}"
                    );
                }
            });
        };
        let thread = std::thread::Builder::new().stack_size(64 << 20);
        thread.spawn(run).unwrap().join().unwrap();
    }

    fn rows(sql: &str) -> Vec<Vec<Value>> {
        let engine = crate::Engine::new(PartitionStore::in_memory());
        let at = Timestamp::from_micros(0);
        engine.query(sql, vec![], at).unwrap().rows
    }

    /// Recorded on Snowflake 2026-12-26.
    #[test]
    fn a_negative_zero_and_a_nan_have_no_sign() {
        let got = rows(
            "select sign(cast(f as double)) from (values ('-0.0'), ('0'), ('NaN'), ('-NaN'), \
             ('inf'), ('-inf'), (null)) t(f)",
        );
        let float = |v| vec![Value::Float(v)];
        let mut expected: Vec<_> = [0.0, 0.0, 0.0, 0.0, 1.0, -1.0].map(float).into();
        expected.push(vec![Value::Null]);
        assert_eq!(got, expected);
    }

    /// Three draws would give 0 where the first two differ in sign.
    #[test]
    fn a_volatile_value_is_drawn_once() {
        let values = vec!["(1)"; 200].join(", ");
        let got = rows(&format!(
            "select sign(random()) from (values {values}) t(i)"
        ));
        let zero = Value::Number {
            unscaled: 0,
            scale: 0,
        };
        assert!(got.iter().all(|row| row[0] != zero), "{got:?}");
    }
}
