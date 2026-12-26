//! `ARRAY_UNION_AGG(a)`: an array with each value as often as the array has it
//! that has it most often, in the order in which they are needed. NULLs are left
//! out, JSON `null` too, and no arrays give an empty one (recorded 2026-12-26).

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

use super::Kind;
use super::compare::key;
use super::functions::values;
use super::json::{self, Json};

pub(crate) const NAME: &str = "array_union_agg";

#[derive(Debug, PartialEq, Eq, Hash)]
struct ArrayUnion {
    nullable: bool,
    signature: Signature,
}

/// The aggregate, whose result is declared `nullable` or not.
pub(crate) fn function(nullable: bool) -> AggregateUDF {
    AggregateUDF::from(ArrayUnion {
        nullable,
        signature: Signature::any(1, Volatility::Immutable),
    })
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

impl AggregateUDFImpl for ArrayUnion {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(Kind::Array.data_type())
    }

    fn is_nullable(&self) -> bool {
        self.nullable
    }

    /// The value over no rows, which an outer row without a match has beside a
    /// `LATERAL`.
    fn default_value(&self, data_type: &DataType) -> Result<ScalarValue> {
        if self.nullable {
            ScalarValue::try_from(data_type)
        } else {
            United::default().evaluate()
        }
    }

    fn accumulator(&self, _args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        Ok(Box::new(United::default()))
    }

    fn state_fields(&self, _args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        Ok(vec![Arc::new(Field::new("items", DataType::Utf8, true))])
    }
}

/// The values so far, and how often each is there.
#[derive(Debug, Default)]
struct United {
    items: Vec<Json>,
    counts: BTreeMap<Vec<u8>, usize>,
}

impl United {
    fn add(&mut self, value: Json) {
        let items = match value {
            Json::Array(items) => items,
            other => vec![other],
        };
        let mut seen: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        for item in items {
            if matches!(item, Json::Null | Json::Undefined) {
                continue;
            }
            let key = key(&item);
            let here = seen.entry(key.clone()).or_default();
            *here += 1;
            let there = self.counts.entry(key).or_default();
            if *here > *there {
                *there = *here;
                self.items.push(item);
            }
        }
    }

    fn stored(&self) -> String {
        Json::Array(self.items.clone()).stored()
    }
}

impl Accumulator for United {
    fn update_batch(&mut self, columns: &[ArrayRef]) -> Result<()> {
        if let Some(column) = columns.first()
            && !column.data_type().is_null()
        {
            for value in values(column).map_err(sf)?.into_iter().flatten() {
                self.add(value);
            }
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let column = Kind::Array.column(StringArray::from(vec![Some(self.stored())]));
        ScalarValue::try_from_array(&column, 0)
    }

    fn size(&self) -> usize {
        let keys: usize = self.counts.keys().map(Vec::len).sum();
        size_of_val(self) + keys + self.items.len() * size_of::<Json>()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![ScalarValue::Utf8(Some(self.stored()))])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        if let Some(states) = states.first() {
            for text in states.as_string::<i32>().iter().flatten() {
                self.add(json::read(text).map_err(sf)?);
            }
        }
        Ok(())
    }
}
