//! `COLLATION(<expr>)`: the collation of an expression (#761).
//!
//! snowmock refuses every way of giving a value a collation, so no value has one
//! and the answer is always NULL, as Snowflake's is for a value without one.
//! Recorded on Snowflake 2026-12-30: binary, arrays and objects are refused
//! with `001044`.

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility, lit,
};
use snowmock_core::{SfError, SfType};

use crate::{args, int_args, sf_type_of};

pub(crate) const NAME: &str = "collation";

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Collation {
        signature: Signature::one_of(
            vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
            Volatility::Immutable,
        ),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Collation {
    signature: Signature,
}

fn refused(ty: SfType) -> DataFusionError {
    let ty = ty.to_string();
    let message = format!(
        "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
         function 'COLLATION': ({ty})"
    );
    int_args::sf(SfError::new("001044", "42P13", message))
}

impl ScalarUDFImpl for Collation {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn return_field_from_args(&self, call: ReturnFieldArgs) -> Result<FieldRef> {
        let [field] = call.arg_fields else {
            let got = call.arg_fields.len();
            return Err(int_args::sf(args::arity("COLLATION", 1, got)));
        };
        if let Ok(ty @ (SfType::Binary { .. } | SfType::Array | SfType::Object)) =
            sf_type_of(field.data_type())
        {
            return Err(refused(ty));
        }
        Ok(FieldRef::new(Field::new(NAME, DataType::Utf8, true)))
    }

    /// The answer is known from the type, so the argument is dropped here and
    /// never evaluated: `COLLATION(TO_NUMBER('x'))` is NULL on Snowflake too.
    fn simplify(&self, _: Vec<Expr>, _: &SimplifyContext) -> Result<ExprSimplifyResult> {
        Ok(ExprSimplifyResult::Simplified(lit(ScalarValue::Utf8(None))))
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        Ok(ColumnarValue::Scalar(ScalarValue::Utf8(None)))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    fn query(sql: &str) -> Result<Vec<Vec<Value>>, String> {
        let engine = crate::Engine::new(PartitionStore::in_memory());
        let at = Timestamp::from_micros(0);
        let result = engine.query(sql, vec![], at);
        result.map(|r| r.rows).map_err(|e| e.to_string())
    }

    /// Recorded on Snowflake 2026-12-30.
    #[test]
    fn nothing_has_a_collation() {
        let sql = "select collation('a'), collation(null), collation(1), collation(true), \
                   collation(current_date), collation(parse_json('\"a\"'))";
        assert_eq!(query(sql), Ok(vec![vec![Value::Null; 6]]));
        // The argument isn't evaluated.
        let sql = "select collation(to_number(x)), collation(1/0) from (values ('x')) t(x)";
        assert_eq!(query(sql), Ok(vec![vec![Value::Null; 2]]));
        let sql = "select collation(max(x)) from (values ('a'), (null)) t(x)";
        assert_eq!(query(sql), Ok(vec![vec![Value::Null]]));
        // Declared nullable, or a client refuses the NULL.
        let engine = crate::Engine::new(PartitionStore::in_memory());
        let at = Timestamp::from_micros(0);
        let result = engine.query("select collation('a')", vec![], at).unwrap();
        assert!(result.columns[0].nullable);
        for (sql, code) in [
            ("select collation()", "000938"),
            ("select collation('a', 'b')", "000939"),
            ("select collation(to_binary('00'))", "001044"),
            ("select collation(array_construct())", "001044"),
            ("select collation(object_construct())", "001044"),
        ] {
            let error = query(sql).unwrap_err();
            assert!(error.contains(code), "{sql}: {error}");
        }
    }
}
