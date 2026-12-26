//! The path of a row in a `CONNECT BY` hierarchy (#661).
//!
//! `snowmock_connect_path(path, key, …)` is the path of the parent with this
//! row's values that its children are found by. It fails when the path has
//! these values already: the same children would follow again, without an end.

use std::fmt::Write as _;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, StringArray, StringBuilder};
use arrow::compute::cast;
use arrow::datatypes::DataType;
use datafusion::common::cast::as_string_array;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;
use snowmock_sql::PATH_FUNCTION;

/// Stands before and after each row's values in a path.
const END: char = '\u{1e}';

/// The function, for every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![ScalarUDF::from(ConnectPath {
        signature: Signature::variadic_any(Volatility::Immutable),
    })]
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ConnectPath {
    signature: Signature,
}

impl ScalarUDFImpl for ConnectPath {
    fn name(&self) -> &'static str {
        PATH_FUNCTION
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let columns: Vec<ArrayRef> = args
            .args
            .iter()
            .map(|a| {
                let array = a.to_array(args.number_rows)?;
                Ok(cast(&array, &DataType::Utf8)?)
            })
            .collect::<Result<_>>()?;
        let columns: Vec<&StringArray> = columns
            .iter()
            .map(|c| as_string_array(c))
            .collect::<Result<_>>()?;
        let Some((path, keys)) = columns.split_first() else {
            return Err(DataFusionError::Internal("a path without arguments".into()));
        };
        let mut out = StringBuilder::new();
        for row in 0..args.number_rows {
            let mut path = if path.is_null(row) {
                String::new()
            } else {
                path.value(row).to_string()
            };
            // No row is found by a NULL, so it ends the branch.
            if keys.iter().all(|k| k.is_valid(row)) {
                let mut node = END.to_string();
                for key in keys {
                    // With its length, two lists of values can't read alike.
                    let value = key.value(row);
                    // Writing to a String can't fail.
                    let _ = write!(node, "{}:{value}", value.len());
                }
                node.push(END);
                if path.contains(&node) {
                    return Err(DataFusionError::External(Box::new(SfError::not_supported(
                        "a cycle in CONNECT BY",
                    ))));
                }
                path.push_str(&node);
            }
            out.append_value(path);
        }
        Ok(ColumnarValue::Array(Arc::new(out.finish())))
    }
}
