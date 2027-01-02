//! What the engine's functions of a `FLOAT` take (recorded 2027-01-01, #1716).
//!
//! Snowflake reads a string as a number there, failing `100038` for a text that is
//! none, and refuses any other type that isn't a number with `001044`. The
//! engine's signatures take neither a string nor say so with that code, so
//! [`wrap_all`] gives each function a wrapper that does. `LN`, `SQRT` and the
//! other functions that can fail check theirs themselves ([`crate::domains`]),
//! and a `VARIANT` is read before either sees it.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::Result;
use datafusion::error::DataFusionError;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use datafusion::prelude::SessionContext;

use crate::variant::invalid_types;

/// Each function with the number of its arguments.
const FUNCTIONS: [(&str, usize); 14] = [
    ("asinh", 1),
    ("atan", 1),
    ("atan2", 2),
    ("cbrt", 1),
    ("cos", 1),
    ("cosh", 1),
    ("cot", 1),
    ("degrees", 1),
    ("exp", 1),
    ("radians", 1),
    ("sin", 1),
    ("sinh", 1),
    ("tan", 1),
    ("tanh", 1),
];

/// Whether a function of numbers reads a value of this type.
pub(crate) fn is_number(t: &DataType) -> bool {
    t.is_numeric() || t.is_string() || t.is_null()
}

/// The types to read arguments of `types` as: `to`, where the function takes them
/// all. Else they stay, for [`check`] to name in its error.
pub(crate) fn read_as(types: &[DataType], arity: usize, to: &DataType) -> Vec<DataType> {
    if types.len() != arity || !types.iter().all(is_number) {
        return types.to_vec();
    }
    vec![to.clone(); arity]
}

/// `000938` or `000939` for another number of arguments than `arity`, and `001044`
/// for one that is no number and no string.
pub(crate) fn check(name: &str, arity: usize, args: &ReturnFieldArgs) -> Result<()> {
    let got = args.arg_fields.len();
    let error = if got != arity {
        crate::args::arity(&name.to_uppercase(), arity, got)
    } else if args.arg_fields.iter().all(|f| is_number(f.data_type())) {
        return Ok(());
    } else {
        invalid_types(name, args)
    };
    Err(DataFusionError::External(Box::new(error)))
}

/// Replaces each of the functions in `ctx` with its wrapper.
pub(crate) fn wrap_all(ctx: &SessionContext) {
    let funcs = ctx.state().scalar_functions().clone();
    for (name, arity) in FUNCTIONS {
        if let Some(inner) = funcs.get(name) {
            ctx.register_udf(ScalarUDF::new_from_impl(FloatArgs {
                inner: Arc::clone(inner),
                signature: Signature::user_defined(Volatility::Immutable),
                arity,
            }));
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct FloatArgs {
    inner: Arc<ScalarUDF>,
    signature: Signature,
    arity: usize,
}

impl ScalarUDFImpl for FloatArgs {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn aliases(&self) -> &[String] {
        self.inner.aliases()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(read_as(types, self.arity, &DataType::Float64))
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Float64)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        check(self.name(), self.arity, &args)?;
        Ok(Arc::new(Field::new(self.name(), DataType::Float64, true)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        self.inner.invoke_with_args(args)
    }
}
