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
use arrow::buffer::NullBuffer;
use arrow::compute::{filter, prep_null_mask_filter, take};
use arrow::datatypes::{DataType, Schema};
use datafusion::common::{exec_datafusion_err, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::{ColumnarValue, Operator};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::utils::collect_columns;

/// The sides of an `AND` or `OR`, evaluated in order.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct InOrder {
    op: Operator,
    sides: Vec<Arc<dyn PhysicalExpr>>,
    /// Whether it is NULL where the operator is, and not false.
    keeps_nulls: bool,
    /// The positions of the columns that each side reads.
    columns: Vec<Vec<usize>>,
}

impl InOrder {
    /// For a condition of which it counts only whether it is true: it is false where
    /// the operator would be NULL, as a side that is NULL ends an `AND`.
    pub(crate) fn new(op: Operator, sides: Vec<Arc<dyn PhysicalExpr>>) -> Self {
        Self::build(op, sides, false)
    }

    /// With the value of the operator on every row. A side that is NULL decides nothing.
    pub(crate) fn with_nulls(op: Operator, sides: Vec<Arc<dyn PhysicalExpr>>) -> Self {
        Self::build(op, sides, true)
    }

    fn build(op: Operator, sides: Vec<Arc<dyn PhysicalExpr>>, keeps_nulls: bool) -> Self {
        let columns = sides
            .iter()
            .map(|side| {
                let mut columns: Vec<_> = collect_columns(side).iter().map(Column::index).collect();
                columns.sort_unstable();
                columns
            })
            .collect();
        Self {
            op,
            sides,
            keeps_nulls,
            columns,
        }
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

    fn nullable(&self, input_schema: &Schema) -> Result<bool> {
        for side in &self.sides {
            if self.keeps_nulls && side.nullable(input_schema)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn evaluate(&self, batch: &RecordBatch) -> Result<ColumnarValue> {
        let is_or = self.op == Operator::Or;
        let mut result = BooleanBufferBuilder::new(batch.num_rows());
        result.append_n(batch.num_rows(), !is_or);
        // Where a side was NULL and none has decided yet. Empty until there is one.
        let mut unknown = BooleanBufferBuilder::new(0);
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
            let nulls = kept.nulls().filter(|nulls| nulls.null_count() > 0);
            let kept = if nulls.is_some() {
                prep_null_mask_filter(kept)
            } else {
                kept.clone()
            };
            // True decides an `OR`, anything else an `AND`.
            let mut decided = if is_or {
                kept.values().clone()
            } else {
                !kept.values()
            };
            if self.keeps_nulls
                && let Some(nulls) = nulls
            {
                decided = &decided & nulls.inner();
                if unknown.is_empty() {
                    unknown.append_n(batch.num_rows(), false);
                }
                for at in (!nulls.inner()).set_indices() {
                    unknown.set_bit(undecided.value(at) as usize, true);
                }
            }
            if decided.count_set_bits() == 0 {
                continue;
            }
            for at in decided.set_indices() {
                let row = undecided.value(at) as usize;
                result.set_bit(row, is_or);
                if !unknown.is_empty() {
                    unknown.set_bit(row, false);
                }
            }
            let left = filter(&undecided, &BooleanArray::new(!&decided, None))?;
            undecided = left.as_primitive().clone();
        }
        let known = (!unknown.is_empty()).then(|| NullBuffer::new(!&unknown.finish()));
        Ok(ColumnarValue::Array(Arc::new(BooleanArray::new(
            result.finish(),
            known,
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
        Ok(Arc::new(Self::build(self.op, children, self.keeps_nulls)))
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use arrow::array::ArrayRef;
    use arrow::datatypes::Field;
    use datafusion::physical_expr::expressions::BinaryExpr;

    use super::*;

    /// The operator on every combination of true, false and NULL in three columns, and
    /// where only one value of the first is left.
    #[test]
    fn it_has_the_value_of_the_operator() {
        let known = [Some(true), Some(false), None];
        let columns: Vec<ArrayRef> = [9, 3, 1]
            .map(|every| {
                let column: BooleanArray = (0..27).map(|row| known[row / every % 3]).collect();
                Arc::new(column) as ArrayRef
            })
            .into();
        let fields = ["a", "b", "c"].map(|name| Field::new(name, DataType::Boolean, true));
        let schema = Arc::new(Schema::new(fields.to_vec()));
        let batch = RecordBatch::try_new(Arc::clone(&schema), columns).unwrap();
        let sides: Vec<Arc<dyn PhysicalExpr>> = (0..3)
            .map(|at| Arc::new(Column::new(["a", "b", "c"][at], at)) as _)
            .collect();
        let value = |expr: &dyn PhysicalExpr, batch: &RecordBatch| -> Vec<Option<bool>> {
            let rows = batch.num_rows();
            let value = expr.evaluate(batch).unwrap().into_array(rows).unwrap();
            value.as_boolean().iter().collect()
        };
        for op in [Operator::And, Operator::Or] {
            let engine = sides.iter().cloned();
            let engine = engine.reduce(|l, r| Arc::new(BinaryExpr::new(l, op, r)));
            let engine = engine.unwrap();
            let (new, with_nulls) = (
                InOrder::new(op, sides.clone()),
                InOrder::with_nulls(op, sides.clone()),
            );
            assert!(!new.nullable(&schema).unwrap());
            assert!(with_nulls.nullable(&schema).unwrap());
            for rows in [
                batch.clone(),
                batch.slice(0, 9),
                batch.slice(9, 9),
                batch.slice(18, 9),
            ] {
                let want = value(engine.as_ref(), &rows);
                assert_eq!(value(&with_nulls, &rows), want, "{op}");
                let want: Vec<_> = want.iter().map(|v| Some(*v == Some(true))).collect();
                assert_eq!(value(&new, &rows), want, "{op}");
            }
        }
    }
}
