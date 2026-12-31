//! `UUID_STRING`: without arguments a random UUID (version 4), a new one for
//! each call and row, and with a UUID and a name the one of version 5 that they
//! make (RFC 9562).
//!
//! Recorded on Snowflake 2026-12-26 (#569): a NULL name is an empty one, and a
//! first argument that isn't a UUID in its form with hyphens, NULL too, fails
//! with `100156`.

use std::sync::Arc;

use arrow::array::StringArray;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use sha1::{Digest, Sha1};
use snowmock_core::SfError;
use uuid::{Builder, Uuid};

use crate::args::{self, Texts, text_type};

const NAME: &str = "uuid_string";

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(UuidString {
        call: 0,
        label: None,
        signature: Signature::user_defined(Volatility::Volatile),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UuidString {
    /// The number of the written call, 0 for one that needs none.
    call: u64,
    /// The number in the call's column name, which tells two aggregates apart.
    label: Option<u64>,
    signature: Signature,
}

/// The number of the written call, if `function` is this one.
pub(crate) fn call_of(function: &ScalarUDF) -> Option<u64> {
    let one = function.inner().downcast_ref::<UuidString>()?;
    Some(one.call)
}

/// `function` as call number `call`, if it is this one.
pub(crate) fn numbered(function: &ScalarUDF, call: u64, named: bool) -> Option<ScalarUDF> {
    let mut one = function.inner().downcast_ref::<UuidString>()?.clone();
    one.call = call;
    if named {
        one.label = Some(call);
    }
    Some(ScalarUDF::from(one))
}

/// The version 5 UUID of `name` in `namespace`.
fn named(namespace: Uuid, name: &str) -> Uuid {
    let hash = Sha1::new()
        .chain_update(namespace.as_bytes())
        .chain_update(name.as_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    Builder::from_sha1_bytes(bytes).into_uuid()
}

impl ScalarUDFImpl for UuidString {
    fn name(&self) -> &'static str {
        NAME
    }

    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let args = args.iter().map(|arg| arg.schema_name().to_string());
        let args = args.collect::<Vec<_>>().join(",");
        Ok(match self.label {
            Some(label) => format!("{NAME}_{label}({args})"),
            None => format!("{NAME}({args})"),
        })
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        // Others are refused with the result's type, which names them.
        Ok(types
            .iter()
            .map(|ty| text_type(ty).unwrap_or_else(|| ty.clone()))
            .collect())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let called = NAME.to_ascii_uppercase();
        let got = args.arg_fields.len();
        if got > 2 {
            return Err(failed(args::arity(&called, 2, got)));
        }
        let texts = args.arg_fields.iter().all(|f| f.data_type().is_string());
        if got == 1 || !texts {
            return Err(failed(crate::variant::invalid_types(&called, &args)));
        }
        Ok(Arc::new(Field::new(NAME, DataType::Utf8, false)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = call.number_rows;
        let [namespace, name] = call.args.as_slice() else {
            let random = (0..rows).map(|_| Some(Uuid::new_v4().to_string()));
            return Ok(ColumnarValue::Array(Arc::new(
                random.collect::<StringArray>(),
            )));
        };
        let namespace = Texts::new(namespace)?;
        let name = Texts::new(name)?;
        let made = |row| {
            let namespace = namespace
                .get(row)
                .filter(|text| text.len() == 36)
                .and_then(|text| Uuid::try_parse(text).ok());
            let Some(namespace) = namespace else {
                let message = "Badly formed UUID on line 0";
                return Err(failed(SfError::new("100156", "22000", message)));
            };
            Ok(named(namespace, name.get(row).unwrap_or_default()).to_string())
        };
        if call
            .args
            .iter()
            .all(|a| matches!(a, ColumnarValue::Scalar(_)))
        {
            return Ok(ColumnarValue::Scalar(ScalarValue::from(made(0)?)));
        }
        let made = (0..rows).map(|row| made(row).map(Some));
        Ok(ColumnarValue::Array(Arc::new(
            made.collect::<Result<StringArray>>()?,
        )))
    }
}

fn failed(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}
