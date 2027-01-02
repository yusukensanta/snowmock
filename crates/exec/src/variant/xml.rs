//! `XMLGET(value, tag[, place])`, the element of a value that `PARSE_XML` made. There is
//! no `PARSE_XML` here, so no value is XML, and of any other value it is NULL (recorded
//! on Snowflake 2026-12-31 and 2027-01-02, #1716). What the arguments can be is in
//! [`crate::argument_types`].

use std::sync::Arc;

use arrow::array::StringArray;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};

use super::Kind;

pub(super) const NAME: &str = "xmlget";

/// The function to register in every engine session.
pub(super) fn function() -> ScalarUDF {
    ScalarUDF::from(XmlGet {
        signature: Signature::one_of(
            vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
            Volatility::Immutable,
        ),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct XmlGet {
    signature: Signature,
}

impl ScalarUDFImpl for XmlGet {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(Kind::Object.data_type())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let got = args.arg_fields.len();
        if !(2..=3).contains(&got) {
            let error = crate::args::arity("XMLGET", got.clamp(2, 3), got);
            return Err(DataFusionError::External(Box::new(error)));
        }
        Ok(Arc::new(Field::new(NAME, Kind::Object.data_type(), true)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = call.number_rows;
        // The place is read all the same: a text that is no number fails.
        if let Some(place) = call.args.get(2) {
            crate::bitwise::wholes(&place.to_array(rows)?)?;
        }
        let nulls = StringArray::new_null(rows);
        Ok(ColumnarValue::Array(Kind::Object.column(nulls)))
    }
}
