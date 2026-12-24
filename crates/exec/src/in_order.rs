//! `AND` and `OR` that evaluate each side only where those before it don't decide.
//!
//! The engine's own evaluate a side on every row unless at most a fifth of a batch
//! is undecided. Its `CASE` does skip rows, but one inside another is rewritten each
//! time the outer one is built, so planning one per side takes twice as long, and
//! twice the memory, for each further column. This is one expression for any
//! number of sides, and building it reads each of them once.

use std::fmt;
use std::sync::Arc;

use arrow::array::{
    Array, AsArray, BooleanArray, BooleanBufferBuilder, RecordBatch, RecordBatchOptions,
    UInt32Array, as_boolean_array,
};
use arrow::compute::{filter, prep_null_mask_filter, take};
use arrow::datatypes::{DataType, Schema};
use datafusion::common::{exec_datafusion_err, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::{ColumnarValue, Operator};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::utils::collect_columns;

/// The sides of an `AND` or `OR`, evaluated in order. Only for a condition whose
/// rows are kept if it is true: it is false where the operator would be NULL, as
/// a side that is NULL ends an `AND`.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct InOrder {
    op: Operator,
    sides: Vec<Arc<dyn PhysicalExpr>>,
    /// The positions of the columns that each side reads.
    columns: Vec<Vec<usize>>,
}

impl InOrder {
    pub(crate) fn new(op: Operator, sides: Vec<Arc<dyn PhysicalExpr>>) -> Self {
        let columns = sides
            .iter()
            .map(|side| {
                let mut columns: Vec<_> = collect_columns(side).iter().map(Column::index).collect();
                columns.sort_unstable();
                columns
            })
            .collect();
        Self { op, sides, columns }
    }
}

/// The `rows` of `batch`, right only in `columns`: the others have as many values, but
/// of other rows, which costs no copy.
pub(crate) fn only(
    batch: &RecordBatch,
    rows: &UInt32Array,
    columns: &[usize],
) -> Result<RecordBatch> {
    let mut arrays = Vec::with_capacity(batch.num_columns());
    for (at, column) in batch.columns().iter().enumerate() {
        arrays.push(if columns.binary_search(&at).is_ok() {
            take(column, rows, None)?
        } else {
            column.slice(0, rows.len())
        });
    }
    let options = RecordBatchOptions::new().with_row_count(Some(rows.len()));
    let batch = RecordBatch::try_new_with_options(batch.schema(), arrays, &options)?;
    Ok(batch)
}

impl PhysicalExpr for InOrder {
    fn data_type(&self, _input_schema: &Schema) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn nullable(&self, _input_schema: &Schema) -> Result<bool> {
        Ok(false)
    }

    fn evaluate(&self, batch: &RecordBatch) -> Result<ColumnarValue> {
        let is_or = self.op == Operator::Or;
        let mut result = BooleanBufferBuilder::new(batch.num_rows());
        result.append_n(batch.num_rows(), !is_or);
        let rows = u32::try_from(batch.num_rows()).map_err(|e| exec_datafusion_err!("{e}"))?;
        let mut undecided = UInt32Array::from_iter_values(0..rows);
        for (side, columns) in self.sides.iter().zip(&self.columns) {
            if undecided.is_empty() {
                break;
            }
            let value = if undecided.len() == batch.num_rows() {
                side.evaluate(batch)?
            } else {
                side.evaluate(&only(batch, &undecided, columns)?)?
            };
            let value = value.into_array(undecided.len())?;
            let kept = as_boolean_array(&value);
            let kept = if kept.null_count() > 0 {
                prep_null_mask_filter(kept)
            } else {
                kept.clone()
            };
            // True decides an `OR`, anything else an `AND`.
            let decided = if is_or {
                kept.values().clone()
            } else {
                !kept.values()
            };
            if decided.count_set_bits() == 0 {
                continue;
            }
            for at in decided.set_indices() {
                result.set_bit(undecided.value(at) as usize, is_or);
            }
            let left = filter(&undecided, &BooleanArray::new(!&decided, None))?;
            undecided = left.as_primitive().clone();
        }
        Ok(ColumnarValue::Array(Arc::new(BooleanArray::new(
            result.finish(),
            None,
        ))))
    }

    fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
        self.sides.iter().collect()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn PhysicalExpr>>,
    ) -> Result<Arc<dyn PhysicalExpr>> {
        if children.len() != self.sides.len() {
            return internal_err!("{} sides in place of {}", children.len(), self.sides.len());
        }
        Ok(Arc::new(Self::new(self.op, children)))
    }

    fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl fmt::Display for InOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IN ORDER (")?;
        for (at, side) in self.sides.iter().enumerate() {
            if at > 0 {
                write!(f, " {} ", self.op)?;
            }
            write!(f, "{side}")?;
        }
        write!(f, ")")
    }
}
