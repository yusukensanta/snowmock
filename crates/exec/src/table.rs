//! A table as DataFusion sees it, with statistics-based partition pruning.
//!
//! Snowflake never opens a micro-partition whose metadata proves it cannot hold
//! a matching row: the cloud services layer compares the query's filters with
//! each partition's per-column min/max and NULL count before the warehouse
//! reads anything. [`SnowTable`] does the same at the engine boundary.
//! DataFusion hands `scan` the filters it can push down, already typed and
//! resolved; DataFusion's pruning predicate rewrites them into checks on
//! the catalog's statistics; only the partitions that pass are read.
//!
//! Pruning is only ever a shortcut: the filters are pushed down as *inexact*,
//! so DataFusion still evaluates them on every row it reads. A partition whose
//! statistics are missing or cannot be decoded is kept. Wrong statistics could
//! drop rows, which is why the bounds come from the partition's own data
//! (`snowmock-storage` computes them when it writes the file).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow::array::{ArrayRef, BooleanArray, RecordBatch, StringArray, UInt64Array};
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::SchemaRef;
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::pruning::PruningStatistics;
use datafusion::common::{Column, DFSchema, ScalarValue};
use datafusion::datasource::MemTable;
use datafusion::error::{DataFusionError, Result as DfResult};
use datafusion::logical_expr::utils::conjunction;
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown, TableType};
use datafusion::physical_optimizer::pruning::PruningPredicateBuilder;
use datafusion::physical_plan::ExecutionPlan;
use snowmock_catalog::PartitionMeta;
use snowmock_storage::PartitionStore;

/// How many partitions the scans of one statement considered and read.
///
/// The numbers Snowflake shows as "Partitions total" and "Partitions scanned"
/// in a query profile, summed over every table scan in the statement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Partitions in the scanned table versions.
    pub partitions_total: u64,
    /// Partitions actually read after pruning.
    pub partitions_scanned: u64,
}

/// Counters shared by every [`SnowTable`] of one statement.
#[derive(Debug, Default)]
pub(crate) struct ScanCounter {
    total: AtomicU64,
    scanned: AtomicU64,
}

impl ScanCounter {
    pub(crate) fn stats(&self) -> ScanStats {
        ScanStats {
            partitions_total: self.total.load(Ordering::Relaxed),
            partitions_scanned: self.scanned.load(Ordering::Relaxed),
        }
    }
}

/// One table version: its schema and partitions, read lazily from storage.
#[derive(Debug)]
pub(crate) struct SnowTable {
    schema: SchemaRef,
    partitions: Vec<PartitionMeta>,
    storage: PartitionStore,
    counter: Arc<ScanCounter>,
}

impl SnowTable {
    pub(crate) fn new(
        schema: SchemaRef,
        partitions: Vec<PartitionMeta>,
        storage: PartitionStore,
        counter: Arc<ScanCounter>,
    ) -> Self {
        Self {
            schema,
            partitions,
            storage,
            counter,
        }
    }

    /// Which partitions might hold rows matching `filters` (all, if unsure).
    fn keep(&self, state: &dyn Session, filters: &[Expr]) -> Vec<bool> {
        let all = vec![true; self.partitions.len()];
        let Some(predicate) = conjunction(filters.iter().cloned()) else {
            return all;
        };
        // A filter the pruner cannot use is not an error: scan everything.
        let Ok(expr) = DFSchema::try_from(self.schema.as_ref().clone())
            .and_then(|df_schema| state.create_physical_expr(predicate, &df_schema))
        else {
            return all;
        };
        // `None` when the filter says nothing about any column's range.
        let Some(pruning) = PruningPredicateBuilder::new()
            .with_file_schema(self.schema.clone())
            .build(expr)
        else {
            return all;
        };
        pruning
            .prune(&PartitionStatistics::new(&self.schema, &self.partitions))
            .unwrap_or(all)
    }
}

#[async_trait::async_trait]
impl TableProvider for SnowTable {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DfResult<Vec<TableProviderFilterPushDown>> {
        // Inexact: used for pruning, and still applied to every row read.
        Ok(vec![TableProviderFilterPushDown::Inexact; filters.len()])
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> DfResult<Arc<dyn ExecutionPlan>> {
        let keep = self.keep(state, filters);
        let mut batches = Vec::new();
        let mut scanned = 0u64;
        for (partition, _) in self.partitions.iter().zip(&keep).filter(|(_, k)| **k) {
            scanned += 1;
            let read = self
                .storage
                .read(&partition.path)
                .await
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            for b in read {
                // Same columns; re-wrap so the schema (nullability, metadata)
                // is exactly the table's.
                batches.push(RecordBatch::try_new(
                    self.schema.clone(),
                    b.columns().to_vec(),
                )?);
            }
        }
        let total = u64::try_from(self.partitions.len()).unwrap_or(u64::MAX);
        self.counter.total.fetch_add(total, Ordering::Relaxed);
        self.counter.scanned.fetch_add(scanned, Ordering::Relaxed);
        MemTable::try_new(self.schema.clone(), vec![batches])?
            .scan(state, projection, &[], limit)
            .await
    }
}

/// The catalog's per-partition statistics, in the shape the pruner reads:
/// one array per column, one row per partition.
struct PartitionStatistics<'a> {
    schema: &'a SchemaRef,
    partitions: &'a [PartitionMeta],
}

impl<'a> PartitionStatistics<'a> {
    fn new(schema: &'a SchemaRef, partitions: &'a [PartitionMeta]) -> Self {
        Self { schema, partitions }
    }

    /// The bound (`min` or `max`) of `column` in each partition, decoded from
    /// the catalog's text into the column's Arrow type. Unknown or undecodable
    /// bounds are NULL, which keeps the partition.
    fn bounds(
        &self,
        column: &Column,
        pick: impl Fn(&snowmock_catalog::ColumnStats) -> Option<&String>,
    ) -> Option<ArrayRef> {
        let field = self.schema.field_with_name(&column.name).ok()?;
        let text: StringArray = self
            .partitions
            .iter()
            .map(|p| {
                p.columns
                    .iter()
                    .find(|c| c.name == column.name)
                    .and_then(&pick)
                    .map(String::as_str)
            })
            .collect();
        // `safe`: a value that does not parse becomes NULL (unknown), never an error.
        cast_with_options(&text, field.data_type(), &CastOptions::default()).ok()
    }
}

impl PruningStatistics for PartitionStatistics<'_> {
    fn min_values(&self, column: &Column) -> Option<ArrayRef> {
        self.bounds(column, |c| c.min.as_ref())
    }

    fn max_values(&self, column: &Column) -> Option<ArrayRef> {
        self.bounds(column, |c| c.max.as_ref())
    }

    fn num_containers(&self) -> usize {
        self.partitions.len()
    }

    fn null_counts(&self, column: &Column) -> Option<ArrayRef> {
        let counts: UInt64Array = self
            .partitions
            .iter()
            .map(|p| {
                p.columns
                    .iter()
                    .find(|c| c.name == column.name)
                    .map(|c| c.null_count)
            })
            .collect();
        Some(Arc::new(counts))
    }

    fn row_counts(&self) -> Option<ArrayRef> {
        let counts: UInt64Array = self.partitions.iter().map(|p| Some(p.row_count)).collect();
        Some(Arc::new(counts))
    }

    #[allow(clippy::mutable_key_type)] // the trait's signature
    fn contained(&self, _column: &Column, _values: &HashSet<ScalarValue>) -> Option<BooleanArray> {
        None // no per-value structures (like Bloom filters) yet
    }
}
