//! `MIN` and `MAX` of `VARIANT`s, and `LEAST` and `GREATEST` of semi-structured
//! values, in Snowflake's order ([`super::compare`]). JSON `null` is the
//! greatest value. SQL NULL doesn't count in `MIN` and `MAX`, and makes a
//! `LEAST` or `GREATEST` NULL.
//!
//! In a moving window frame, rows leave again, so all of them are kept
//! ([`Moving`]). Of equal values (`1` and `1.0::FLOAT`) it gives the last one,
//! where `MIN` and `MAX` otherwise keep the first (recorded 2026-12-30).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, ColumnarValue, Expr, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility,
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

    fn create_sliding_accumulator(&self, _args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        Ok(Box::new(Moving {
            max: self.max,
            rows: BTreeMap::new(),
            bytes: 0,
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

/// The rows of a moving frame: the stored texts of each key, oldest first.
#[derive(Debug)]
struct Moving {
    max: bool,
    rows: BTreeMap<Vec<u8>, VecDeque<String>>,
    /// Of the keys and texts in `rows`.
    bytes: usize,
}

/// The stored texts of `values` that are not SQL NULL, with their keys.
fn keyed(values: &[ArrayRef]) -> Result<Vec<(Vec<u8>, &str)>> {
    let Some(column) = values.first() else {
        return Ok(Vec::new());
    };
    if *column.data_type() == DataType::Null {
        return Ok(Vec::new());
    }
    let column = column.as_struct();
    (0..column.len())
        .filter_map(|i| text_at(column, i))
        .map(|text| {
            let value = json::read(text).map_err(|e| DataFusionError::External(Box::new(e)))?;
            Ok((key(&value), text))
        })
        .collect()
}

impl Accumulator for Moving {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        for (key, text) in keyed(values)? {
            self.bytes += key.len() + text.len();
            self.rows
                .entry(key)
                .or_default()
                .push_back(text.to_string());
        }
        Ok(())
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        // Rows leave in the order in which they came.
        for (key, _) in keyed(values)? {
            let Some(texts) = self.rows.get_mut(&key) else {
                continue;
            };
            if let Some(text) = texts.pop_front() {
                self.bytes -= key.len() + text.len();
            }
            if texts.is_empty() {
                self.rows.remove(&key);
            }
        }
        Ok(())
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let best = if self.max {
            self.rows.last_key_value()
        } else {
            self.rows.first_key_value()
        };
        let text = best.and_then(|(_, texts)| texts.back()).map(String::as_str);
        ScalarValue::try_from_array(&Kind::Variant.column(StringArray::from(vec![text])), 0)
    }

    fn size(&self) -> usize {
        size_of_val(self) + self.bytes
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![self.evaluate()?])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        self.update_batch(states)
    }
}

pub(super) const GREATEST: &str = "snowmock_variant_greatest";
pub(super) const LEAST: &str = "snowmock_variant_least";

#[derive(Debug, PartialEq, Eq, Hash)]
struct Pick {
    greatest: bool,
    signature: Signature,
}

/// `GREATEST` (or `LEAST`) of `args`, which are values of one [`Kind`] or
/// NULLs. The first of equal ones is the result (recorded 2026-12-26).
pub(super) fn pick_call(greatest: bool, args: Vec<Expr>) -> Expr {
    let pick = ScalarUDF::from(Pick {
        greatest,
        signature: Signature::variadic_any(Volatility::Immutable),
    });
    Arc::new(pick).call(args)
}

impl ScalarUDFImpl for Pick {
    fn name(&self) -> &'static str {
        if self.greatest { GREATEST } else { LEAST }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        let kind = arg_types.iter().find_map(Kind::of);
        Ok(kind.unwrap_or(Kind::Variant).data_type())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let kind = Kind::of(args.return_field.data_type()).unwrap_or(Kind::Variant);
        let columns = ColumnarValue::values_to_arrays(&args.args)?;
        let rows = columns.first().map_or(0, Array::len);
        let mut out = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut best: Option<(Vec<u8>, &str)> = None;
            for column in &columns {
                let text = match column.data_type() {
                    DataType::Null => None,
                    _ => text_at(column.as_struct(), row),
                };
                let Some(text) = text else {
                    best = None;
                    break;
                };
                let value = json::read(text).map_err(|e| DataFusionError::External(Box::new(e)))?;
                let new = key(&value);
                let better = best.as_ref().is_none_or(|(old, _)| {
                    if self.greatest {
                        new > *old
                    } else {
                        new < *old
                    }
                });
                if better {
                    best = Some((new, text));
                }
            }
            out.push(best.map(|(_, text)| text));
        }
        Ok(ColumnarValue::Array(kind.column(StringArray::from(out))))
    }
}
