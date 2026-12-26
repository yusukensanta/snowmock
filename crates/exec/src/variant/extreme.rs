//! `MIN` and `MAX` of `VARIANT`s, in Snowflake's order ([`super::compare`]).
//! JSON `null` is the greatest value; SQL NULL doesn't count.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, Signature, Volatility,
};

use super::compare::key;
use super::{Kind, json, text_at};

#[derive(Debug, PartialEq, Eq, Hash)]
struct Extreme {
    max: bool,
    signature: Signature,
}

/// `MAX` (or `MIN`) over a `VARIANT`, under the engine's name.
pub(super) fn function(max: bool) -> AggregateUDF {
    AggregateUDF::from(Extreme {
        max,
        signature: Signature::any(1, Volatility::Immutable),
    })
}

impl AggregateUDFImpl for Extreme {
    fn name(&self) -> &'static str {
        if self.max { "max" } else { "min" }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(Kind::Variant.data_type())
    }

    fn accumulator(&self, _args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        Ok(Box::new(Best {
            max: self.max,
            best: None,
        }))
    }

    fn state_fields(&self, _args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        Ok(vec![Arc::new(Field::new(
            "best",
            Kind::Variant.data_type(),
            true,
        ))])
    }
}

/// The best value so far: its key and its stored text.
#[derive(Debug)]
struct Best {
    max: bool,
    best: Option<(Vec<u8>, String)>,
}

impl Accumulator for Best {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let Some(column) = values.first() else {
            return Ok(());
        };
        if *column.data_type() == DataType::Null {
            return Ok(());
        }
        let column = column.as_struct();
        for text in (0..column.len()).filter_map(|i| text_at(column, i)) {
            let value = json::read(text).map_err(|e| DataFusionError::External(Box::new(e)))?;
            let new = key(&value);
            let better = self
                .best
                .as_ref()
                .is_none_or(|(old, _)| if self.max { new > *old } else { new < *old });
            if better {
                self.best = Some((new, text.to_string()));
            }
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let text = self.best.as_ref().map(|(_, text)| text.as_str());
        ScalarValue::try_from_array(&Kind::Variant.column(StringArray::from(vec![text])), 0)
    }

    fn size(&self) -> usize {
        size_of_val(self)
            + self
                .best
                .as_ref()
                .map_or(0, |(key, text)| key.capacity() + text.capacity())
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![self.evaluate()?])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        self.update_batch(states)
    }
}
