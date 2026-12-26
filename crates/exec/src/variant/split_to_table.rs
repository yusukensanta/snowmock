//! `SPLIT_TO_TABLE` and `STRTOK_SPLIT_TO_TABLE`: a row for each part of a string.
//!
//! They are written for the engine as `FLATTEN` is (see [`super::flatten`]): a
//! lateral subquery unnests one list for each output column, which is what the
//! functions here give. `SEQ` is the number of the input row, `INDEX` that of
//! the part, from 1. A NULL string or delimiter has no parts, an empty string
//! one empty part in `SPLIT_TO_TABLE` and none in the other (recorded
//! 2026-12-26).

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use arrow::array::{Array, ArrayRef, AsArray, Int64Array, ListArray, StringArray};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};

use super::arrays::tokens;
use super::flatten::wrong_type;

const SPLIT: &str = "snowmock_split_to_table";
const STRTOK: &str = "snowmock_strtok_split_to_table";

pub(super) fn is_ours(name: &str) -> bool {
    name == SPLIT || name == STRTOK
}

/// The functions to register in every engine session.
pub(super) fn functions() -> [ScalarUDF; 2] {
    [SPLIT, STRTOK].map(function)
}

pub(super) fn function(name: &str) -> ScalarUDF {
    ScalarUDF::from(Split {
        strtok: name == STRTOK,
        signature: Signature::any(3, Volatility::Immutable),
        next: Arc::new(AtomicI64::new(1)),
    })
}

#[derive(Debug)]
struct Split {
    strtok: bool,
    signature: Signature,
    /// The number of the next input row, which `SEQ` gives to its parts.
    next: Arc<AtomicI64>,
}

impl PartialEq for Split {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.next, &other.next)
    }
}

impl Eq for Split {}

impl std::hash::Hash for Split {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.strtok.hash(state);
    }
}

fn is_text(t: &DataType) -> bool {
    matches!(
        t,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null
    )
}

impl Split {
    fn parts(&self, text: &str, delimiter: &str) -> Vec<String> {
        if self.strtok {
            tokens(text, delimiter)
        } else if delimiter.is_empty() {
            vec![text.to_string()]
        } else {
            text.split(delimiter).map(str::to_string).collect()
        }
    }
}

impl ScalarUDFImpl for Split {
    fn name(&self) -> &'static str {
        if self.strtok { STRTOK } else { SPLIT }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let constant = |i: usize| args.scalar_arguments.get(i).copied().flatten();
        for (i, field) in args.arg_fields.iter().enumerate().take(2) {
            if !is_text(field.data_type()) {
                let place = (i + 1).to_string();
                return Err(wrong_type(field.data_type(), constant(i), &place));
            }
        }
        let column = constant(2).and_then(|c| c.try_as_str().flatten());
        let ty = if column == Some("VALUE") {
            DataType::Utf8
        } else {
            DataType::Int64
        };
        let list = DataType::List(Arc::new(Field::new_list_field(ty, true)));
        Ok(Arc::new(Field::new(self.name(), list, false)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [text, delimiter, ColumnarValue::Scalar(column)] = args.args.as_slice() else {
            return datafusion::common::internal_err!("{} takes its column", self.name());
        };
        let strings = |value: &ColumnarValue| -> Result<StringArray> {
            let array = value.to_array(args.number_rows)?;
            let array = arrow::compute::cast(&array, &DataType::Utf8)?;
            Ok(array.as_string::<i32>().clone())
        };
        let (texts, delimiters) = (strings(text)?, strings(delimiter)?);
        let rows: Vec<Vec<String>> = texts
            .iter()
            .zip(&delimiters)
            .map(|pair| match pair {
                (Some(text), Some(delimiter)) => self.parts(text, delimiter),
                _ => Vec::new(),
            })
            .collect();
        let places = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let values: ArrayRef = match column.try_as_str().flatten() {
            Some("SEQ") => {
                let first = self.next.fetch_add(places(rows.len()), Ordering::Relaxed);
                let seq = rows.iter().enumerate().flat_map(|(i, parts)| {
                    let seq = first.saturating_add(places(i));
                    std::iter::repeat_n(seq, parts.len())
                });
                Arc::new(Int64Array::from_iter_values(seq))
            }
            Some("INDEX") => {
                let index = rows.iter().flat_map(|parts| 1..=places(parts.len()));
                Arc::new(Int64Array::from_iter_values(index))
            }
            _ => Arc::new(StringArray::from_iter_values(rows.iter().flatten())),
        };
        let offsets = OffsetBuffer::<i32>::from_lengths(rows.iter().map(Vec::len));
        let field = Arc::new(Field::new_list_field(values.data_type().clone(), true));
        let list = ListArray::try_new(field, offsets, values, None)?;
        Ok(ColumnarValue::Array(Arc::new(list)))
    }
}
