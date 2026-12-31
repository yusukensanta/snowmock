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
//!
//! A partition keeps the columns it was written with. Each file column carries
//! the catalog's column id as its Parquet field id, and a scan matches the
//! table's columns to the file's by id (by name in files written before ids
//! existed). A column the file doesn't have was added later: its rows hold the
//! DEFAULT it was added with, or NULL. Matching by id means a dropped column's
//! data never shows through a later column of the same name.

use crate::typing::{IsBytes as _, TypeOf as _};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Int64Array, RecordBatch, RecordBatchOptions, StringArray,
    UInt64Array, new_null_array,
};
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DataType, Schema, SchemaRef};
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::pruning::PruningStatistics;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema, ScalarValue};
use datafusion::datasource::MemTable;
use datafusion::error::{DataFusionError, Result as DfResult};
use datafusion::logical_expr::expr::{Cast, TryCast};
use datafusion::logical_expr::{Expr, Operator, TableProviderFilterPushDown, TableType};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{BinaryExpr, CaseExpr, InListExpr, LikeExpr, lit};
use datafusion::physical_expr::utils::collect_columns;
use datafusion::physical_optimizer::pruning::PruningPredicateBuilder;
use datafusion::physical_plan::ExecutionPlan;
use snowmock_catalog::{ColumnStats, PartitionMeta};
use snowmock_core::SfError;
use snowmock_storage::PartitionStore;

use crate::instants::{engines_type, ltz_type};
use crate::ltz;
use crate::ltz_pruning;
use crate::timestamp_tz::is_timestamp_tz;
use crate::wide_files;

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
    /// Each column's catalog id and name, in schema order.
    columns: Vec<(u32, String)>,
    /// Each column's value in partitions written before it existed (`None`:
    /// NULL), or why that value can't be computed.
    fills: Vec<Result<Option<ScalarValue>, SfError>>,
    partitions: Vec<PartitionMeta>,
    storage: PartitionStore,
    counter: Arc<ScanCounter>,
    /// Whether the last column is the number of the row in this version
    /// (`snowmock_sql::ROW_NUMBER`), which no partition holds.
    numbered: bool,
}

impl SnowTable {
    pub(crate) fn new(
        schema: SchemaRef,
        columns: Vec<(u32, String)>,
        fills: Vec<Result<Option<ScalarValue>, SfError>>,
        partitions: Vec<PartitionMeta>,
        storage: PartitionStore,
        counter: Arc<ScanCounter>,
        numbered: bool,
    ) -> Self {
        Self {
            schema,
            columns,
            fills,
            partitions,
            storage,
            counter,
            numbered,
        }
    }

    /// The number of its rows.
    pub(crate) fn rows(&self) -> u64 {
        self.partitions.iter().map(|p| p.row_count).sum()
    }

    /// The most values that `column` can have, if it has whole numbers: as many as there
    /// are from the smallest to the largest one. `None` if that isn't known.
    pub(crate) fn most_values(&self, column: &str) -> Option<u128> {
        let field = self.schema.field_with_name(column).ok()?;
        let ty = field.data_type();
        if !ty.is_integer() && !matches!(ty, DataType::Decimal128(_, 0)) {
            return None;
        }
        let statistics = PartitionStatistics {
            schema: &self.schema,
            columns: &self.columns,
            partitions: &self.partitions,
        };
        let column = Column::from_name(column);
        let mut range: Option<(i128, i128)> = None;
        for partition in &self.partitions {
            let stats = statistics.stats(partition, &column)?;
            if stats.null_count == partition.row_count {
                continue;
            }
            let bound = |text: &Option<String>| text.as_ref()?.parse::<i128>().ok();
            let (min, max) = (bound(&stats.min)?, bound(&stats.max)?);
            range = Some(range.map_or((min, max), |(a, b)| (a.min(min), b.max(max))));
        }
        let (min, max) = range?;
        Some(max.abs_diff(min).saturating_add(1))
    }

    /// Which partitions might hold rows matching `filters` (all, if unsure).
    fn keep(&self, state: &dyn Session, filters: &[Expr]) -> Vec<bool> {
        let all = vec![true; self.partitions.len()];
        // A condition on a zone conversion, as bounds of the column (#302).
        let Ok(filters) = ltz_pruning::bounded(filters, &self.schema) else {
            return all;
        };
        let Ok(filters) = of_instants(&filters, &self.schema) else {
            return all;
        };
        let Some(predicate) = crate::long::balanced(filters, Operator::And) else {
            return all;
        };
        let schema = instants(&self.schema);
        // A filter the pruner cannot use is not an error: scan everything.
        let Ok(expr) = DFSchema::try_from(schema.as_ref().clone()).and_then(|df_schema| {
            let predicate = null_tests_of_columns(predicate, &df_schema)?;
            state.create_physical_expr(predicate, &df_schema)
        }) else {
            return all;
        };
        let Ok(expr) = without_compared_cases(expr) else {
            return all;
        };
        // `None` when the filter says nothing about any column's range.
        let Some(pruning) = PruningPredicateBuilder::new()
            .with_file_schema(Arc::clone(&schema))
            .build(expr)
        else {
            return all;
        };
        pruning
            .prune(&PartitionStatistics {
                schema: &schema,
                columns: &self.columns,
                partitions: &self.partitions,
            })
            .unwrap_or(all)
    }

    /// A batch read from a partition, with the table columns `wanted` (indices,
    /// in `schema`'s order): the file's own where it has them, the fill value
    /// where not. `first` is the number of the batch's first row, and `place`
    /// the partition with that row's place in it.
    fn arrange(
        &self,
        batch: &RecordBatch,
        wanted: &[usize],
        schema: &SchemaRef,
        first: i64,
        place: (&str, i64),
    ) -> DfResult<RecordBatch> {
        let file = batch.schema();
        let file_ids: Vec<Option<u32>> = file
            .fields()
            .iter()
            .map(|f| {
                f.metadata()
                    .get(snowmock_storage::FIELD_ID_KEY)
                    .and_then(|v| v.parse().ok())
            })
            .collect();
        let by_id = file_ids.iter().any(Option::is_some);
        let rows = batch.num_rows();
        let columns = wanted
            .iter()
            .map(|&w| {
                let field = self.schema.field(w);
                if self.numbered && w + 1 == self.columns.len() {
                    let numbers: Int64Array = (first..).take(rows).map(Some).collect();
                    return Ok(cast_with_options(
                        &numbers,
                        field.data_type(),
                        &CastOptions::default(),
                    )?);
                }
                let (id, name) = &self.columns[w];
                if let Some(made) = crate::stream_columns::values(*id, place.0, place.1, rows) {
                    return Ok(cast_with_options(
                        &made,
                        field.data_type(),
                        &CastOptions::default(),
                    )?);
                }
                let missing = &self.fills[w];
                let found = if by_id {
                    file_ids.iter().position(|f| *f == Some(*id))
                } else {
                    file.fields().iter().position(|f| f.name() == name)
                };
                if let Some(i) = found {
                    let stored = batch.column(i);
                    if let Some(read) = wide_files::read(stored, field.data_type())? {
                        return Ok(read);
                    }
                    // `ALTER COLUMN` raised the precision of a number, or
                    // lowered one that all values fit.
                    if stored.data_type() != field.data_type() {
                        let exact = CastOptions {
                            safe: false,
                            ..CastOptions::default()
                        };
                        return Ok(cast_with_options(stored, field.data_type(), &exact)?);
                    }
                    return Ok(stored.clone());
                }
                match missing {
                    Ok(Some(value)) => value.to_array_of_size(rows),
                    Ok(None) => Ok(new_null_array(field.data_type(), rows)),
                    Err(e) => Err(DataFusionError::External(Box::new(e.clone()))),
                }
            })
            .collect::<DfResult<Vec<_>>>()?;
        Ok(RecordBatch::try_new_with_options(
            schema.clone(),
            columns,
            &RecordBatchOptions::new().with_row_count(Some(rows)),
        )?)
    }
}

/// `schema` as the pruner sees it. A timestamp column has the engine's own type, whose
/// casts from dates it knows to keep the order; a `TIMESTAMP_TZ` column is its instant, of
/// which the partitions have the smallest and the largest.
fn instants(schema: &SchemaRef) -> SchemaRef {
    let fields = schema.fields().iter().map(|f| {
        let ty = match f.data_type() {
            ty if is_timestamp_tz(ty) => engines_type(&ltz_type()),
            ty => engines_type(ty),
        };
        match ty {
            Some(ty) => Arc::new(f.as_ref().clone().with_data_type(ty)),
            None => Arc::clone(f),
        }
    });
    Arc::new(Schema::new(fields.collect::<Vec<_>>()))
}

/// `filter` over the columns of [`instants`], with its constants and casts of the same
/// types. A constant that the engine's type can't hold is an error.
fn with_engines_types(filter: Expr) -> DfResult<Expr> {
    filter
        .transform_up(|e| {
            Ok(match e {
                Expr::Literal(value, metadata) if engines_type(&value.data_type()).is_some() => {
                    let value = wide_files::counted_value(&value)?;
                    Transformed::yes(Expr::Literal(value, metadata))
                }
                Expr::Cast(Cast { expr, field }) => match engines_type(field.data_type()) {
                    Some(to) => Transformed::yes(Expr::Cast(Cast::new(expr, to))),
                    None => Transformed::no(Expr::Cast(Cast::new_from_field(expr, field))),
                },
                Expr::TryCast(TryCast { expr, field }) => match engines_type(field.data_type()) {
                    Some(to) => Transformed::yes(Expr::TryCast(TryCast::new(expr, to))),
                    None => Transformed::no(Expr::TryCast(TryCast::new_from_field(expr, field))),
                },
                e => Transformed::no(e),
            })
        })
        .data()
}

/// `filters`, all of which hold, over the columns of [`instants`]: the instant of a
/// `TIMESTAMP_TZ` column is that column there. A filter that reads such a column in
/// another way than that or a test for NULL is left out, which only prunes less.
fn of_instants(filters: &[Expr], schema: &SchemaRef) -> DfResult<Vec<Expr>> {
    let is_tz = |column: &Column| {
        schema
            .field_with_name(&column.name)
            .is_ok_and(|f| is_timestamp_tz(f.data_type()))
    };
    let mut kept = Vec::with_capacity(filters.len());
    for filter in filters {
        let mut other = false;
        let filter = filter.clone().transform_down(|e| {
            if let Some(column) = ltz::instant_of(&e)
                && is_tz(column)
            {
                let column = Expr::Column(column.clone());
                return Ok(Transformed::new(column, true, TreeNodeRecursion::Jump));
            }
            Ok(match e {
                Expr::IsNull(ref x) | Expr::IsNotNull(ref x)
                    if matches!(x.as_ref(), Expr::Column(c) if is_tz(c)) =>
                {
                    Transformed::new(e, false, TreeNodeRecursion::Jump)
                }
                Expr::Column(ref column) => {
                    other |= is_tz(column);
                    Transformed::no(e)
                }
                e => Transformed::no(e),
            })
        })?;
        if !other {
            // One that can't be written so prunes nothing.
            kept.extend(with_engines_types(filter.data).ok());
        }
    }
    Ok(kept)
}

/// Whether a cast of numbers is one that set operations put above their number
/// columns: to a type with room for every digit, or to the widest one.
fn widens(from: &DataType, to: &DataType) -> bool {
    let (precision, scale) = match from {
        DataType::Int64 => (19, 0),
        DataType::Decimal128(precision, scale) => (i16::from(*precision), i16::from(*scale)),
        _ => return false,
    };
    let DataType::Decimal128(to_precision, to_scale) = to else {
        return false;
    };
    let (to_precision, to_scale) = (i16::from(*to_precision), i16::from(*to_scale));
    to_scale >= scale && (to_precision == 38 || to_precision - to_scale >= precision - scale)
}

/// `filter` with `CAST(x AS …) IS [NOT] NULL` written as a test of `x` itself
/// where the cast [`widens`] a number: the engine's pruner takes a NULL test of a
/// bare column only. A cast that succeeds is NULL exactly when its input is. One
/// to 38 digits can still overflow, but that is an error of a row, and a skipped
/// partition reports none, whatever the filter.
fn null_tests_of_columns(filter: Expr, schema: &DFSchema) -> DfResult<Expr> {
    let uncast = |mut tested: Box<Expr>| -> DfResult<Box<Expr>> {
        while let Expr::Cast(cast) = tested.as_ref()
            && widens(&cast.expr.type_of(schema)?, cast.field.data_type())
        {
            tested = cast.expr.clone();
        }
        Ok(tested)
    };
    filter
        .transform_up(|e| {
            Ok(match e {
                Expr::IsNull(x) => Transformed::yes(Expr::IsNull(uncast(x)?)),
                Expr::IsNotNull(x) => Transformed::yes(Expr::IsNotNull(uncast(x)?)),
                other => Transformed::no(other),
            })
        })
        .data()
}

/// Whether the pruner reads `op` as a comparison.
fn is_comparison(op: Operator) -> bool {
    matches!(
        op,
        Operator::Eq
            | Operator::NotEq
            | Operator::Lt
            | Operator::LtEq
            | Operator::Gt
            | Operator::GtEq
            | Operator::IsDistinctFrom
            | Operator::IsNotDistinctFrom
            | Operator::LikeMatch
            | Operator::NotLikeMatch
            | Operator::ILikeMatch
            | Operator::NotILikeMatch
    )
}

/// `expr` with `true` for each comparison of a `CASE` that reads a column, which is
/// what the pruner makes of one: it can't bound it. To say so it writes the `CASE`
/// out, and the engine writes a `CASE` with the branches in it twice, so that nested
/// ones took twice as long and twice the memory for each level (#379).
fn without_compared_cases(expr: Arc<dyn PhysicalExpr>) -> DfResult<Arc<dyn PhysicalExpr>> {
    let has_case = |e: &Arc<dyn PhysicalExpr>| {
        e.exists(|e| Ok(e.is::<CaseExpr>() && !collect_columns(e).is_empty()))
    };
    // From the outside in: a comparison of `true` with a column, as `b = (x > 1)`
    // would become, the pruner would take for a bound on `b`.
    expr.transform_down(|e| {
        let compared = if let Some(binary) = e.downcast_ref::<BinaryExpr>() {
            is_comparison(*binary.op()) && (has_case(binary.left())? || has_case(binary.right())?)
        } else if let Some(like) = e.downcast_ref::<LikeExpr>() {
            has_case(like.expr())? || has_case(like.pattern())?
        } else if let Some(list) = e.downcast_ref::<InListExpr>() {
            let mut compared = has_case(list.expr())?;
            for item in list.list() {
                compared = compared || has_case(item)?;
            }
            compared
        } else {
            false
        };
        Ok(if compared {
            Transformed::new(lit(true), true, TreeNodeRecursion::Jump)
        } else {
            Transformed::no(e)
        })
    })
    .data()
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
        let prunable = filters.iter().map(crate::guard::prunable);
        let keep = self.keep(state, &prunable.collect::<DfResult<Vec<_>>>()?);
        // Only the projected columns are built, so a column's fill is computed
        // (and can fail) only when the query reads that column.
        let wanted: Vec<usize> =
            projection.map_or_else(|| (0..self.columns.len()).collect(), <[usize]>::to_vec);
        let schema = Arc::new(self.schema.project(&wanted)?);
        let mut batches = Vec::new();
        let mut scanned = 0u64;
        // The number of the next partition's first row, also after one that is skipped.
        let mut next = 0i64;
        for (partition, keep) in self.partitions.iter().zip(&keep) {
            let start = next;
            let mut row = start;
            next = next.saturating_add_unsigned(partition.row_count);
            if !keep {
                continue;
            }
            scanned += 1;
            let read = self
                .storage
                .read(&partition.path)
                .await
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            for b in read {
                let place = (partition.path.as_str(), row - start);
                batches.push(self.arrange(&b, &wanted, &schema, row, place)?);
                row = row.saturating_add_unsigned(u64::try_from(b.num_rows()).unwrap_or(0));
            }
        }
        let total = u64::try_from(self.partitions.len()).unwrap_or(u64::MAX);
        self.counter.total.fetch_add(total, Ordering::Relaxed);
        self.counter.scanned.fetch_add(scanned, Ordering::Relaxed);
        MemTable::try_new(schema, vec![batches])?
            .scan(state, None, &[], limit)
            .await
    }
}

/// The catalog's per-partition statistics, in the shape the pruner reads:
/// one array per column, one row per partition.
struct PartitionStatistics<'a> {
    schema: &'a SchemaRef,
    /// The table's column ids and names.
    columns: &'a [(u32, String)],
    partitions: &'a [PartitionMeta],
}

impl PartitionStatistics<'_> {
    /// `column`'s statistics in `partition`: matched by id like the data
    /// ([`SnowTable::arrange`]), by name in partitions without ids. `None` for
    /// a partition written before the column existed, so it is kept.
    fn stats<'p>(&self, partition: &'p PartitionMeta, column: &Column) -> Option<&'p ColumnStats> {
        if partition.columns.iter().any(|c| c.id != 0) {
            let id = self.columns.iter().find(|(_, n)| *n == column.name)?.0;
            partition.columns.iter().find(|c| c.id == id)
        } else {
            partition.columns.iter().find(|c| c.name == column.name)
        }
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
            .map(|p| self.stats(p, column).and_then(&pick).map(String::as_str))
            .collect();
        if field.data_type().is_bytes() {
            // Bytes are kept as hexadecimal; the cast would take the digits
            // themselves for the bytes.
            let bytes: BinaryArray = text
                .iter()
                .map(|t| t.and_then(crate::sized::from_hex))
                .collect();
            return arrow::compute::cast(&bytes, field.data_type()).ok();
        }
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
            .map(|p| self.stats(p, column).map(|c| c.null_count))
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use arrow::datatypes::Field;
    use datafusion::physical_expr::expressions::{binary, case, col, in_list};

    use super::*;

    /// How many nodes `expr` has.
    fn size(expr: &Arc<dyn PhysicalExpr>) -> usize {
        let children = expr.children().into_iter().map(size);
        1 + children.sum::<usize>()
    }

    /// The pruner would write the `CASE` out to say that it can't bound it.
    #[test]
    fn a_compared_case_is_true_to_the_pruner() {
        let schema = Schema::new(vec![Field::new("Q", DataType::Int64, true)]);
        let q = col("Q", &schema).unwrap();
        let compare =
            |left: Arc<dyn PhysicalExpr>| binary(left, Operator::Gt, lit(1_i64), &schema).unwrap();
        let nested = (0..40).fold(Arc::clone(&q), |inner, _| {
            case(
                None,
                vec![(compare(Arc::clone(&q)), Arc::clone(&q))],
                Some(inner),
            )
            .unwrap()
        });
        let expr = without_compared_cases(compare(nested)).unwrap();
        assert_eq!(expr.to_string(), "true");

        // Also where the comparison is compared, or is in a list, so that nothing is
        // left of which a column's bounds could say something.
        let flag = col("Q", &schema).unwrap();
        let inner = case(None, vec![(compare(Arc::clone(&q)), Arc::clone(&q))], None).unwrap();
        let outer = binary(
            binary(flag, Operator::Eq, lit(1_i64), &schema).unwrap(),
            Operator::Eq,
            compare(Arc::clone(&inner)),
            &schema,
        )
        .unwrap();
        assert_eq!(without_compared_cases(outer).unwrap().to_string(), "true");
        let list = in_list(lit(1_i64), vec![inner, lit(2_i64)], &false, &schema).unwrap();
        assert_eq!(without_compared_cases(list).unwrap().to_string(), "true");

        // A Boolean `CASE` is a condition, which the pruner reads branch by branch.
        let condition = case(
            None,
            vec![(compare(Arc::clone(&q)), compare(Arc::clone(&q)))],
            Some(compare(Arc::clone(&q))),
        )
        .unwrap();
        let expr = without_compared_cases(Arc::clone(&condition)).unwrap();
        assert_eq!(size(&expr), size(&condition));
        assert_eq!(expr.to_string(), condition.to_string());
    }
}
