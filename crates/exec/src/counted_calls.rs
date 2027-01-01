//! `LENGTH`, `CHARINDEX` and their like, which count: Snowflake types each
//! with a few digits, also in what is computed from it (`LENGTH(s) + 1` is a
//! `NUMBER(19,0)`; recorded 2026-12-31, #1594), where the engine's integers are
//! `NUMBER(38,0)`. Each is the engine's function with its results converted, as
//! [`crate::count`] does for `COUNT`.
//!
//! The wrapper keeps the engine's name, which rules elsewhere look for. It
//! doesn't forward the engine's `simplify`, which would give the engine's type.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
};
use datafusion::prelude::SessionContext;

/// Each function with the digits of its result.
const FUNCTIONS: [(&str, u8); 6] = [
    ("character_length", 18),
    ("octet_length", 18),
    ("regexp_count", 18),
    ("bit_length", 19),
    ("position", 9),
    ("ascii", 4),
];

/// The engine's `octet_length` as Snowflake types it, which `LENGTH` of bytes
/// is too ([`crate::as_text`]).
pub(crate) fn octet_length() -> Arc<ScalarUDF> {
    Arc::new(ScalarUDF::new_from_impl(Counted {
        inner: datafusion::functions::string::octet_length(),
        digits: 18,
    }))
}

/// Replaces each of the functions in `ctx` with its converting wrapper.
pub(crate) fn wrap_all(ctx: &SessionContext) {
    let funcs = ctx.state().scalar_functions().clone();
    for (name, digits) in FUNCTIONS {
        if let Some(inner) = funcs.get(name) {
            ctx.register_udf(ScalarUDF::new_from_impl(Counted {
                inner: Arc::clone(inner),
                digits,
            }));
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Counted {
    inner: Arc<ScalarUDF>,
    digits: u8,
}

impl Counted {
    fn data_type(&self) -> DataType {
        DataType::Decimal128(self.digits, 0)
    }
}

impl ScalarUDFImpl for Counted {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn aliases(&self) -> &[String] {
        self.inner.aliases()
    }

    fn signature(&self) -> &Signature {
        self.inner.signature()
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        self.inner.coerce_types(arg_types)
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(self.data_type())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let field = self.inner.return_field_from_args(args)?;
        Ok(Arc::new(
            field.as_ref().clone().with_data_type(self.data_type()),
        ))
    }

    fn invoke_with_args(&self, mut args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let scalars: Vec<Option<ScalarValue>> = args
            .args
            .iter()
            .map(|a| match a {
                ColumnarValue::Scalar(s) => Some(s.clone()),
                ColumnarValue::Array(_) => None,
            })
            .collect();
        let scalar_arguments: Vec<Option<&ScalarValue>> =
            scalars.iter().map(Option::as_ref).collect();
        let own = self.inner.return_field_from_args(ReturnFieldArgs {
            arg_fields: &args.arg_fields,
            scalar_arguments: &scalar_arguments,
        })?;
        args.return_field = Arc::new(Field::new(self.name(), own.data_type().clone(), true));
        self.inner
            .invoke_with_args(args)?
            .cast_to(&self.data_type(), None)
    }
}
