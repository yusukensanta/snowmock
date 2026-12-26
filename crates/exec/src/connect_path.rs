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
use datafusion::common::cast::{as_binary_array, as_string_array};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;
use snowmock_sql::PATH_FUNCTION;

/// Stands before and after each row's values in a path.
const END: char = '\u{1e}';

/// The most bytes a path has: tens of thousands of rows of short values.
const LONGEST: usize = 1 << 19;

/// The function, for every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![ScalarUDF::from(ConnectPath {
        signature: Signature::variadic_any(Volatility::Immutable),
    })]
}

/// `array` as text that tells its values apart: bytes in hexadecimal, as not
/// all of them are text.
fn text(array: &ArrayRef) -> Result<ArrayRef> {
    let bytes = match array.data_type() {
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
            cast(array, &DataType::Binary)?
        }
        _ => return Ok(cast(array, &DataType::Utf8)?),
    };
    let hex = as_binary_array(&bytes)?.iter().map(|value| {
        value.map(|bytes| {
            bytes.iter().fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02X}");
                hex
            })
        })
    });
    Ok(Arc::new(hex.collect::<StringArray>()))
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
            .map(|a| text(&a.to_array(args.number_rows)?))
            .collect::<Result<_>>()?;
        let columns: Vec<&StringArray> = columns
            .iter()
            .map(|c| as_string_array(c))
            .collect::<Result<_>>()?;
        let Some(path) = columns.first() else {
            return Err(DataFusionError::Internal("a path without arguments".into()));
        };
        let mut out = StringBuilder::new();
        for row in 0..args.number_rows {
            let mut path = if path.is_null(row) {
                String::new()
            } else {
                path.value(row).to_string()
            };
            // Every row's values go on the path, a NULL too: a condition can
            // find rows by one (`PRIOR x IS NULL`).
            let mut node = END.to_string();
            for key in &columns[1..] {
                if key.is_null(row) {
                    node.push('N');
                } else {
                    // With its length, two lists of values can't read alike.
                    let value = key.value(row);
                    // Writing to a String can't fail.
                    let _ = write!(node, "{}:{value}", value.len());
                }
            }
            node.push(END);
            if path.contains(&node) {
                return Err(DataFusionError::External(Box::new(SfError::not_supported(
                    "a cycle in CONNECT BY",
                ))));
            }
            path.push_str(&node);
            // Whatever a cycle's values are, a branch ends here.
            if path.len() > LONGEST {
                return Err(DataFusionError::External(Box::new(SfError::not_supported(
                    "a CONNECT BY branch this deep",
                ))));
            }
            out.append_value(path);
        }
        Ok(ColumnarValue::Array(Arc::new(out.finish())))
    }
}
