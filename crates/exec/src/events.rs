//! `CONDITIONAL_TRUE_EVENT(c)` and `CONDITIONAL_CHANGE_EVENT(v)`: numbers that
//! grow by one at each row, in the window's order, where `c` is true, or where
//! `v` differs from the row before. A NULL is no event, and neither is the row
//! after one (recorded 2026-12-26).

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array};
use arrow::datatypes::{DataType, Field, FieldRef};
use arrow::row::{RowConverter, SortField};
use datafusion::common::{Result, internal_err};
use datafusion::logical_expr::function::{PartitionEvaluatorArgs, WindowUDFFieldArgs};
use datafusion::logical_expr::{
    PartitionEvaluator, Signature, Volatility, WindowUDF, WindowUDFImpl,
};

use crate::variant;

/// The one whose argument is a condition.
pub(crate) const TRUE: &str = "conditional_true_event";
const CHANGE: &str = "conditional_change_event";

/// Whether `name` is one of the functions.
pub(crate) fn is_ours(name: &str) -> bool {
    name == TRUE || name == CHANGE
}

/// The functions to register in every engine session.
pub(crate) fn functions() -> [WindowUDF; 2] {
    [false, true].map(|change| {
        WindowUDF::from(Event {
            change,
            signature: Signature::any(1, Volatility::Immutable),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Event {
    change: bool,
    signature: Signature,
}

const TYPE: DataType = DataType::Decimal128(18, 0);

impl WindowUDFImpl for Event {
    fn name(&self) -> &'static str {
        if self.change { CHANGE } else { TRUE }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn partition_evaluator(
        &self,
        _args: PartitionEvaluatorArgs,
    ) -> Result<Box<dyn PartitionEvaluator>> {
        Ok(Box::new(Counter {
            change: self.change,
        }))
    }

    fn field(&self, args: WindowUDFFieldArgs) -> Result<FieldRef> {
        Ok(Arc::new(Field::new(args.name(), TYPE, false)))
    }
}

#[derive(Debug)]
struct Counter {
    change: bool,
}

/// Whether each of `values` differs from the one before.
fn changes(values: &ArrayRef) -> Result<Vec<bool>> {
    let keys = variant::comparable(values)?;
    let converter = RowConverter::new(vec![SortField::new(keys.data_type().clone())])?;
    let rows = converter.convert_columns(&[Arc::clone(&keys)])?;
    let nulls = keys.logical_nulls();
    let valid = |i: usize| nulls.as_ref().is_none_or(|n| n.is_valid(i));
    let changed = (0..keys.len())
        .map(|i| i > 0 && valid(i) && valid(i - 1) && rows.row(i) != rows.row(i - 1));
    Ok(changed.collect())
}

impl PartitionEvaluator for Counter {
    fn evaluate_all(&mut self, values: &[ArrayRef], num_rows: usize) -> Result<ArrayRef> {
        let Some(values) = values.first() else {
            return internal_err!("an event without its argument");
        };
        let events = if self.change {
            changes(values)?
        } else if values.data_type().is_null() {
            vec![false; num_rows]
        } else {
            let values = values.as_boolean().iter();
            values.map(|v| v == Some(true)).collect()
        };
        let mut count = 0_i128;
        let counts = events.into_iter().map(|event| {
            count += i128::from(event);
            count
        });
        let counts = Decimal128Array::from_iter_values(counts).with_data_type(TYPE);
        Ok(Arc::new(counts))
    }
}
