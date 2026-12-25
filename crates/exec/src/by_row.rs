//! A plan whose columns are computed row by row, taken apart so that they can
//! be computed for some of the rows: how a `COPY` that goes on after errors
//! finds the rows that fail ([`crate::Engine::refused_values`]).

use std::sync::Arc;

use arrow::array::{ArrayRef, RecordBatch, RecordBatchOptions, new_null_array};
use arrow::datatypes::{Field, Schema, SchemaRef};
use datafusion::common::Result;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::utils::collect_columns;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::projection::ProjectionExec;

/// Expressions, the outermost first, over the rows of [`Self::input`].
pub(crate) struct ByRow {
    /// The expressions of each projection, and the columns that it reads.
    /// There are several when an expression that is used twice is computed
    /// below the others.
    levels: Vec<(Vec<Arc<dyn PhysicalExpr>>, SchemaRef)>,
    /// What the innermost projection reads: a table.
    pub(crate) input: Arc<dyn ExecutionPlan>,
}

/// Whether `node` only hands rows on.
fn passes(node: &Arc<dyn ExecutionPlan>) -> bool {
    matches!(
        node.name(),
        "CoalescePartitionsExec" | "RepartitionExec" | "CoalesceBatchesExec" | "CooperativeExec"
    )
}

impl ByRow {
    /// Takes the plan `root` apart; `None` if it is anything but projections
    /// of a table's rows.
    pub(crate) fn of(root: &Arc<dyn ExecutionPlan>) -> Option<Self> {
        let mut levels = Vec::new();
        let mut node = root;
        loop {
            let mut below = node;
            while passes(below) {
                below = below.children().first()?;
            }
            if let Some(found) = below.downcast_ref::<ProjectionExec>() {
                let exprs = found.expr().iter().map(|e| Arc::clone(&e.expr));
                levels.push((exprs.collect(), found.input().schema()));
                node = found.input();
            } else {
                let table = below.children().is_empty() && !levels.is_empty();
                return table.then(|| Self {
                    levels,
                    input: Arc::clone(node),
                });
            }
        }
    }

    /// Column `at` for `rows`, some rows of the input.
    pub(crate) fn column(&self, at: usize, rows: &RecordBatch) -> Result<ArrayRef> {
        self.compute(0, at, rows)
    }

    fn compute(&self, level: usize, at: usize, rows: &RecordBatch) -> Result<ArrayRef> {
        let (exprs, schema) = &self.levels[level];
        let expr = &exprs[at];
        if level + 1 == self.levels.len() {
            return expr.evaluate(rows)?.into_array(rows.num_rows());
        }
        // Only what it needs: an error elsewhere belongs to another column.
        let needed = collect_columns(expr);
        let mut fields = Vec::with_capacity(schema.fields().len());
        let mut columns = Vec::with_capacity(schema.fields().len());
        for (i, field) in schema.fields().iter().enumerate() {
            if needed.iter().any(|column| column.index() == i) {
                columns.push(self.compute(level + 1, i, rows)?);
                fields.push(Arc::clone(field));
            } else {
                columns.push(new_null_array(field.data_type(), rows.num_rows()));
                fields.push(Arc::new(Field::clone(field).with_nullable(true)));
            }
        }
        let schema = Schema::new_with_metadata(fields, schema.metadata().clone());
        let options = RecordBatchOptions::new().with_row_count(Some(rows.num_rows()));
        let below = RecordBatch::try_new_with_options(Arc::new(schema), columns, &options)?;
        expr.evaluate(&below)?.into_array(rows.num_rows())
    }
}
