//! `INSERT ALL` and `INSERT FIRST`: the rows of several tables from one query.
//!
//! [`Engine::held_rows`] runs the statement's query once. [`Engine::insert_multi_as`]
//! runs a query over those rows, which computes every clause's condition and
//! values, and writes for each clause the rows that it takes.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BooleanArray, RecordBatch, new_null_array};
use arrow::compute::{cast, concat_batches, filter_record_batch};
use arrow::datatypes::{DataType, Int64Type, Schema};
use datafusion::datasource::MemTable;
use snowmock_core::{SfError, SfResult};
use snowmock_storage::PartitionInfo;

use crate::sequence;
use crate::session_formats::Storing;
use crate::table::ScanCounter;
use crate::{
    Engine, Plan, Planning, ScanStats, StatementTime, TableInput, Target, assign, context,
    engine_error, file_schema,
};

/// The rows of a query, for a second query to read.
#[derive(Debug)]
pub struct HeldRows {
    batch: RecordBatch,
    /// Partitions the query considered and read.
    pub scan: ScanStats,
}

/// The rows that one `INTO` clause writes.
#[derive(Debug, Clone)]
pub struct IntoTarget {
    /// The clause's table.
    pub target: Target,
    /// The clause takes a row that has these numbers in these columns of the
    /// query.
    pub filter: Vec<(usize, i64)>,
    /// A column of the table (its index) and the column of the query that
    /// holds its value. The other columns are NULL.
    pub values: Vec<(usize, usize)>,
}

/// What one clause wrote.
#[derive(Debug, Clone)]
pub struct IntoWritten {
    /// Its rows.
    pub rows: u64,
    /// Their partitions, for the catalog.
    pub partitions: Vec<PartitionInfo>,
}

fn internal(detail: impl std::fmt::Display) -> SfError {
    SfError::internal(format!("multi-table insert: {detail}"))
}

impl Engine {
    /// Runs `sql` and keeps its rows. Its columns get the names `names`. With
    /// `numbered`, the rows are to take values of a sequence in the order of
    /// the query, so it runs on one partition: with more, batches that are
    /// computed side by side come in any order (#1252).
    ///
    /// # Errors
    /// As [`Self::query`].
    pub fn held_rows(
        &self,
        sql: &str,
        names: Vec<String>,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        planning: Planning<impl FnOnce()>,
        numbered: bool,
    ) -> SfResult<HeldRows> {
        let (sql, time) = (sql.to_string(), time.into());
        let read = self.storage.clone();
        let sequences = self.sequences.clone();
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&read, &tables, &counter, &time)?;
            sequence::register(&ctx, sequences, None);
            if numbered {
                let state = ctx.state_ref();
                let mut state = state.write();
                state.config_mut().options_mut().execution.target_partitions = 1;
            }
            let plan = Plan::new(&ctx, &sql, &time, &[]).await?;
            Ok((plan, counter))
        };
        self.run(planning, plan, move |(plan, counter)| async move {
            let (schema, batches) = plan.collect().await?;
            let batch = concat_batches(&schema, &batches).map_err(internal)?;
            if names.len() != batch.num_columns() {
                return Err(internal("the query has another number of columns"));
            }
            let fields: Vec<_> = batch
                .schema_ref()
                .fields()
                .iter()
                .zip(names)
                .map(|(field, name)| field.as_ref().clone().with_name(name))
                .collect();
            let schema = Schema::new_with_metadata(fields, batch.schema().metadata().clone());
            let batch = RecordBatch::try_new(Arc::new(schema), batch.columns().to_vec())
                .map_err(internal)?;
            Ok(HeldRows {
                batch,
                scan: counter.stats(),
            })
        })
    }

    /// Runs `sql` over `tables` and `rows`, which it reads as
    /// [`snowmock_sql::SOURCE_ROWS`], and writes for each of `intos` the rows
    /// that it takes into new partitions. A column of the query in `constants`
    /// is a string constant, which a semi-structured column reads as JSON.
    /// Every value of every clause is converted before anything is written.
    ///
    /// # Errors
    /// As [`Self::insert`].
    #[allow(clippy::too_many_arguments)]
    pub fn insert_multi_as(
        &self,
        rows: HeldRows,
        intos: Vec<IntoTarget>,
        constants: Vec<usize>,
        sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        planning: Planning<impl FnOnce()>,
    ) -> SfResult<Vec<IntoWritten>> {
        let (sql, time) = (sql.to_string(), time.into());
        let (read, storage) = (self.storage.clone(), self.storage.clone());
        let sequences = self.sequences.clone();
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&read, &tables, &counter, &time)?;
            sequence::register(&ctx, sequences, None);
            let source = MemTable::try_new(rows.batch.schema(), vec![vec![rows.batch]])
                .map_err(|e| engine_error(&e))?;
            let name = datafusion::common::TableReference::bare(snowmock_sql::SOURCE_ROWS);
            ctx.register_table(name, Arc::new(source))
                .map_err(|e| engine_error(&e))?;
            let plan = Plan::new(&ctx, &sql, &time, &[]).await?;
            Ok((plan, intos, time))
        };
        self.run(planning, plan, move |(plan, intos, time)| async move {
            let fields = plan.schema.fields();
            for into in &intos {
                let pairs = into.values.iter().filter(|(to, from)| {
                    let semi = into
                        .target
                        .columns
                        .get(*to)
                        .is_some_and(|c| crate::variant::Kind::of_sf(c.ty).is_some());
                    !(semi && constants.contains(from))
                });
                assign::check_types(pairs.filter_map(|&(to, from)| {
                    Some((into.target.columns.get(to)?, fields.get(from)?.as_ref()))
                }))?;
            }
            let (schema, batches) = plan.collect().await?;
            let source = concat_batches(&schema, &batches).map_err(internal)?;
            let storing = Storing::new(&time).map_err(|e| engine_error(&e))?;
            let batches = intos
                .iter()
                .map(|into| taken(into, &constants, &source, &storing))
                .collect::<SfResult<Vec<_>>>()?;
            let mut written = Vec::with_capacity(batches.len());
            for batch in batches {
                let rows = u64::try_from(batch.num_rows()).unwrap_or(u64::MAX);
                let partitions = storage.write_as(&batch, &crate::wide_files::Form).await?;
                written.push(IntoWritten { rows, partitions });
            }
            Ok(written)
        })
    }
}

/// The rows of `source` that `into` takes, as its table stores them.
fn taken(
    into: &IntoTarget,
    constants: &[usize],
    source: &RecordBatch,
    storing: &Storing,
) -> SfResult<RecordBatch> {
    let mut mask = BooleanArray::from(vec![true; source.num_rows()]);
    for &(column, number) in &into.filter {
        let flags = source.columns().get(column);
        let flags = flags.ok_or_else(|| internal("no such flag"))?;
        let flags = cast(flags, &DataType::Int64).map_err(internal)?;
        let flags = flags.as_primitive::<Int64Type>();
        mask = mask
            .iter()
            .enumerate()
            .map(|(row, taken)| {
                Some(taken == Some(true) && flags.is_valid(row) && flags.value(row) == number)
            })
            .collect();
    }
    let source = filter_record_batch(source, &mask).map_err(internal)?;
    let schema = file_schema(&into.target.columns)?;
    let mut columns: Vec<ArrayRef> = schema
        .fields()
        .iter()
        .map(|f| new_null_array(f.data_type(), source.num_rows()))
        .collect();
    for &(to, from) in &into.values {
        let values = source.columns().get(from);
        let values = values.ok_or_else(|| internal("no such value"))?;
        let constant = constants.contains(&from);
        let field = (source.schema_ref().field(from), values);
        let target = schema.field(to).data_type();
        columns[to] = into.target.stored(to, target, field, constant, storing)?;
    }
    into.target.check_not_null(&columns)?;
    RecordBatch::try_new(schema, columns).map_err(|e| internal(format!("batch: {e}")))
}
