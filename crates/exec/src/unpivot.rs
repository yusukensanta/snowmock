//! `snowmock_unpivot(at, name, column, …)`: the value column of an `UNPIVOT`,
//! which the query has one call of per row and listed column. It gives the
//! column that `at` counts to. The columns have to be of one type, which only
//! the engine knows.

use std::sync::Arc;

use arrow::array::{Array, AsArray};
use arrow::datatypes::{DataType, Field, FieldRef, Int64Type};
use datafusion::common::{DataFusionError, Result, internal_err};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::now::{NTZ_SCALE, SCALE};
use crate::sized::LENGTH;

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Unpivot {
        signature: Signature::variadic_any(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Unpivot {
    signature: Signature,
}

fn is_text(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8
    )
}

impl ScalarUDFImpl for Unpivot {
    fn name(&self) -> &'static str {
        snowmock_sql::UNPIVOT
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        // Pairs of a name and a column, after the place.
        let columns: Vec<&FieldRef> = args.arg_fields.iter().skip(2).step_by(2).collect();
        let Some(first) = columns.first() else {
            return internal_err!("an UNPIVOT without columns");
        };
        // A plain integer is the engine's, which says nothing of its digits:
        // beside it a whole `NUMBER` that such an integer holds is of its
        // type, as `GREATEST(1, 2)` beside `1` is (recorded 2026-12-30, #291).
        let integer = columns.iter().find(|c| c.data_type().is_integer());
        let first = integer.unwrap_or(first);
        let ty = first.data_type();
        let text = is_text(ty);
        for (at, column) in columns.iter().enumerate() {
            // The scale of a time or a timestamp is beside its engine type.
            let scale =
                |field: &Field| [SCALE, NTZ_SCALE].map(|k| field.metadata().get(k).cloned());
            let same = if text {
                is_text(column.data_type())
            } else if ty.is_integer()
                && matches!(column.data_type(), DataType::Decimal128(p, 0) if *p <= 19)
            {
                true
            } else {
                column.data_type() == ty && scale(column) == scale(first)
            };
            if !same {
                let name = args.scalar_arguments.get(1 + 2 * at).copied().flatten();
                let name = name.and_then(|name| name.try_as_str().flatten());
                return Err(DataFusionError::External(Box::new(SfError::new(
                    "001090",
                    "22000",
                    format!(
                        "SQL compilation error:\nThe type of column '{}' conflicts with the type \
                         of other columns in the UNPIVOT list.",
                        name.unwrap_or_default()
                    ),
                ))));
            }
        }
        // As long as the longest of the columns, when all have a length.
        let lengths = columns.iter().map(|column| {
            let length = column.metadata().get(LENGTH)?;
            length.parse::<u32>().ok()
        });
        let longest = lengths.collect::<Option<Vec<_>>>();
        let mut metadata = first.metadata().clone();
        match longest.and_then(|all| all.into_iter().max()) {
            Some(longest) => metadata.insert(LENGTH.to_string(), longest.to_string()),
            None => metadata.remove(LENGTH),
        };
        let field = Field::new(self.name(), ty.clone(), true).with_metadata(metadata);
        Ok(Arc::new(field))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = call.number_rows;
        let ty = call.return_field.data_type().clone();
        let mut args = call.args.into_iter();
        let Some(at) = args.next() else {
            return internal_err!("an UNPIVOT without arguments");
        };
        let at = at.cast_to(&DataType::Int64, None)?.to_array(rows)?;
        let columns = args
            .skip(1)
            .step_by(2)
            .map(|column| column.cast_to(&ty, None)?.to_array(rows))
            .collect::<Result<Vec<_>>>()?;
        if rows == 0 {
            return Ok(ColumnarValue::Array(arrow::array::new_empty_array(&ty)));
        }
        let at = at.as_primitive::<Int64Type>();
        let picks = (0..rows)
            .map(|row| match usize::try_from(at.value(row)) {
                Ok(column) if column < columns.len() => Ok((column, row)),
                _ => Err(DataFusionError::Internal("no such column".into())),
            })
            .collect::<Result<Vec<_>>>()?;
        let columns: Vec<&dyn Array> = columns.iter().map(AsRef::as_ref).collect();
        let picked = arrow::compute::interleave(&columns, &picks)?;
        Ok(ColumnarValue::Array(picked))
    }
}
