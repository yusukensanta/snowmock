//! `OBJECT_AGG(key, value)`: an object of a group's pairs. A pair with a NULL
//! in it is left out, and a key that comes twice fails, whatever its values
//! (recorded 2026-12-25).

use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

use super::Kind;
use super::arrays::duplicate_key;
use super::functions::{is_text, json_type, values, values_of_scale};
use super::json::{self, Json};
use crate::format_funcs::scale_of;
use crate::sf_type_of;

pub(super) const OBJECT_AGG: &str = "object_agg";

#[derive(Debug, PartialEq, Eq, Hash)]
struct ObjectAgg {
    signature: Signature,
    /// Whether it is NULL for an outer row without a match, as in a correlated scalar
    /// subquery.
    alone: bool,
}

/// The aggregate to register in every engine session, or the one that a correlated
/// scalar subquery has (`alone`).
pub(super) fn function(alone: bool) -> AggregateUDF {
    AggregateUDF::from(ObjectAgg {
        signature: Signature::user_defined(Volatility::Immutable),
        alone,
    })
}

/// Whether a value of this type is taken. It is a `VARIANT`, which Snowflake doesn't make
/// of a text (recorded 2027-01-01, #1300).
fn is_value(t: &DataType) -> bool {
    json_type(t) && !is_text(t) || crate::uuid_type::is_uuid(t)
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

impl AggregateUDFImpl for ObjectAgg {
    fn name(&self) -> &'static str {
        OBJECT_AGG
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    /// A key is its text, as `::VARCHAR` writes it: a number with the zeros of its
    /// scale, and a date or a time in the session's format (recorded 2027-01-01,
    /// #1716). The engine adds the cast for that, which it can't for a timestamp:
    /// those are refused still.
    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        let [key, value] = arg_types else {
            return datafusion::common::plan_err!(
                "{OBJECT_AGG} takes 2 arguments but received {}",
                arg_types.len()
            );
        };
        // With a value that isn't taken, the error names the key as the statement has it.
        let key = match key {
            DataType::Decimal128(_, 1..) | DataType::Date32 | DataType::Time64(_)
                if is_value(value) =>
            {
                DataType::Utf8
            }
            other => other.clone(),
        };
        Ok(vec![key, value.clone()])
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        if arg_types.iter().take(1).all(json_type) && arg_types.iter().skip(1).all(is_value) {
            return Ok(Kind::Object.data_type());
        }
        // Snowflake takes its text for the key.
        if arg_types.first().is_some_and(crate::uuid_type::is_uuid) {
            return Err(sf(SfError::not_supported(
                "OBJECT_AGG with a UUID as the key",
            )));
        }
        let name = |t: &DataType| sf_type_of(t).map_or_else(|_| t.to_string(), |t| t.to_string());
        let types: Vec<String> = arg_types.iter().map(name).collect();
        Err(sf(SfError::new(
            "001044",
            "42P13",
            format!(
                "SQL compilation error: error line 0 at position 0\nInvalid argument types for function 'OBJECT_AGG': ({})",
                types.join(", ")
            ),
        )))
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        if args.is_distinct {
            return Err(sf(SfError::not_supported("OBJECT_AGG(DISTINCT …)")));
        }
        let scale = args.expr_fields.get(1).map_or(9, |f| scale_of(f));
        Ok(Box::new(Pairs(Vec::new(), scale)))
    }

    /// The value over no rows, which an outer row without a match has beside a
    /// `LATERAL`.
    fn default_value(&self, data_type: &DataType) -> Result<ScalarValue> {
        if self.alone {
            return ScalarValue::try_from(data_type);
        }
        Pairs(Vec::new(), 9).evaluate()
    }

    fn state_fields(&self, _args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        Ok(vec![Arc::new(Field::new("pairs", DataType::Utf8, true))])
    }
}

/// A group's pairs so far, in the order of their keys.
#[derive(Debug)]
struct Pairs(Vec<(String, Json)>, u8);

impl Pairs {
    fn add(&mut self, name: String, value: Json) -> Result<()> {
        match self.0.binary_search_by(|(k, _)| k.as_str().cmp(&name)) {
            Ok(_) => Err(sf(duplicate_key(&name))),
            Err(at) => {
                self.0.insert(at, (name, value));
                Ok(())
            }
        }
    }

    fn value(&self) -> Json {
        Json::Object(self.0.clone())
    }
}

impl Accumulator for Pairs {
    fn update_batch(&mut self, columns: &[ArrayRef]) -> Result<()> {
        let [names, items] = columns else {
            return datafusion::common::internal_err!("{OBJECT_AGG} takes two columns");
        };
        let names = values(names).map_err(sf)?;
        let items = values_of_scale(items, self.1).map_err(sf)?;
        for (name, item) in names.into_iter().zip(items) {
            if let (Some(name), Some(item)) = (name.and_then(Json::varchar), item) {
                self.add(name, item)?;
            }
        }
        Ok(())
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let value = self.value();
        if value.depth() > json::MAX_DEPTH {
            return Err(sf(SfError::not_supported(
                "a value nested deeper than 1,000 levels",
            )));
        }
        let column = Kind::Object.column(StringArray::from(vec![Some(value.stored())]));
        ScalarValue::try_from_array(&column, 0)
    }

    fn size(&self) -> usize {
        size_of_val(self)
            + self
                .0
                .iter()
                .map(|(name, _)| name.len() + size_of::<Json>())
                .sum::<usize>()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![ScalarValue::Utf8(Some(self.value().stored()))])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let Some(states) = states.first() else {
            return Ok(());
        };
        for text in states.as_string::<i32>().iter().flatten() {
            if let Json::Object(pairs) = json::read(text).map_err(sf)? {
                for (name, value) in pairs {
                    self.add(name, value)?;
                }
            }
        }
        Ok(())
    }
}
