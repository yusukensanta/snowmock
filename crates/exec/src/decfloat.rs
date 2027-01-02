//! A cast to `DECFLOAT`, a type that snowmock doesn't have (#1819): where the type of the
//! argument alone makes Snowflake refuse it, it fails with Snowflake's code, and else as
//! not supported. `snowmock-sql` writes the cast as one of these functions.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::instants::is_temporal;
use crate::timestamp_tz::is_timestamp_tz;
use crate::variant::Kind;

/// `CAST(x AS DECFLOAT)` and `TRY_CAST(x AS DECFLOAT)`.
pub(crate) fn functions() -> [ScalarUDF; 2] {
    [false, true].map(|tries| {
        ScalarUDF::from(Decfloat {
            tries,
            signature: Signature::any(1, Volatility::Immutable),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Decfloat {
    tries: bool,
    signature: Signature,
}

fn failed(code: &str, state: &str, message: String) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, state, message)))
}

/// Why a value of type `ty` is not cast.
fn refusal(ty: &DataType, tries: bool) -> DataFusionError {
    let kind = Kind::of(ty);
    let none = is_temporal(ty)
        || is_timestamp_tz(ty)
        || *ty == DataType::Binary
        || matches!(kind, Some(Kind::Object | Kind::Array));
    if none {
        return failed(
            "001007",
            "22023",
            "SQL compilation error:\ninvalid type for parameter 'TO_DECFLOAT'".into(),
        );
    }
    // `TRY_CAST` reads a text only.
    if tries && (ty.is_numeric() || *ty == DataType::Boolean || kind == Some(Kind::Variant)) {
        let from = crate::sf_type_of(ty).map_or_else(|_| "VARIANT".into(), |t| t.to_string());
        return failed(
            "001065",
            "22023",
            format!(
                "SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of \
                 types {from} and DECFLOAT(38)"
            ),
        );
    }
    crate::int_args::sf(SfError::not_supported("the DECFLOAT type"))
}

impl ScalarUDFImpl for Decfloat {
    fn name(&self) -> &'static str {
        if self.tries {
            "snowmock_try_cast_decfloat"
        } else {
            "snowmock_cast_decfloat"
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("{} has its type from its field", self.name())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let ty = args
            .arg_fields
            .first()
            .map_or(DataType::Null, |f: &Arc<Field>| f.data_type().clone());
        Err(refusal(&ty, self.tries))
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        datafusion::common::internal_err!("{} is left in a plan", self.name())
    }
}
