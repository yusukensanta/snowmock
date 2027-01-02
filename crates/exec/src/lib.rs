//! Query execution with DataFusion (compute layer).
//!
//! In Snowflake a virtual warehouse reads the micro-partitions the cloud
//! services layer picked and runs the query plan. Here [`Engine`] plays that
//! role: it reads a table version's partitions from `snowmock-storage`, exposes
//! them to DataFusion as tables named `"DB"."SCHEMA"."TABLE"`, runs SQL that
//! `snowmock-sql` already normalised (every identifier canonical and quoted,
//! see `snowmock_sql::SqlQuery`) and converts the Arrow results to snowmock
//! values with Snowflake column types. It also prepares `INSERT` data: casting
//! source rows to the target columns' types and writing new partitions.
//! For `DELETE`, `UPDATE` and `MERGE` it writes the rows of the table's next
//! version ([`Engine::merge_as`]).
//!
//! The API is synchronous, like the service that calls it. DataFusion and the
//! object store are async, so the engine owns a small Tokio runtime and waits
//! for each job over a channel; that works from any thread without nesting
//! runtimes. Callers in async code should call it from a blocking task.

mod aggregate_errors;
mod aggregates;
mod alias_columns;
mod all_of_one;
mod apart;
mod args;
mod argument_types;
mod arith;
mod arith_chains;
mod as_text;
mod assign;
mod average;
mod bit_funcs;
mod bitmap;
mod bitmap_ops;
mod bitwise;
mod block_function;
mod bool_funcs;
mod boolean_casts;
mod boolean_numbers;
mod boolean_operands;
mod boolean_text;
mod branches;
mod by_row;
mod byte_funcs;
mod calendar;
#[cfg(test)]
mod cancel_tests;
mod cast;
mod cast_names;
mod chains;
mod coerce;
mod collation;
mod collecting;
mod comparisons;
mod compress;
mod concat;
mod connect_path;
mod convert_timezone;
mod correlated;
mod count;
mod count_tuples;
mod counted_calls;
mod date_add;
mod date_compare;
mod date_part;
mod date_trunc;
mod decfloat;
mod decimal_step;
mod decode;
mod detect;
mod domains;
mod encodings;
mod events;
mod exact_statistics;
mod float_args;
mod float_step;
mod format_funcs;
mod formats;
mod generator;
mod grand_totals;
mod group_keys;
mod guard;
mod guarded_filter;
mod half_even;
mod hash;
mod held;
mod hidden_aliases;
mod hidden_checks;
mod higher_order;
mod iff;
mod in_names;
mod in_order;
mod insert_multi;
mod inside;
mod instants;
mod int_args;
mod interval;
mod is_null;
mod join_order;
mod lateral_having;
mod lazy;
mod like_escape;
mod limits;
mod list_cells;
mod literal;
mod literal_columns;
mod literal_digits;
pub mod load;
mod long;
mod ltz;
mod ltz_pruning;
mod measures;
mod median;
mod merge;
mod missing_sorts;
mod mixed_bytes;
mod mixed_texts;
mod names;
mod nan;
mod negated;
mod not_in;
mod now;
mod ntile;
mod null_args;
mod number_format;
mod number_funcs;
mod number_text;
mod number_texts;
mod number_write;
mod on_subqueries;
mod operand_errors;
mod opposite;
mod order_by_all;
mod outer_refs;
mod per_row;
mod percentile;
mod percentile_state;
mod plan_widths;
mod probe;
mod random;
mod ranking;
mod recursive_retry;
mod recursive_types;
mod regexp;
mod regexp_syntax;
mod resample;
mod round_types;
mod scalar_subqueries;
mod seeded;
mod sequence;
mod session_formats;
mod set_cells;
mod set_numbers;
mod set_subqueries;
mod set_types;
mod shift;
mod sign;
mod sized;
mod stamp_cast;
mod stamp_guard;
mod stat_args;
mod stored;
mod stored_paths;
mod stream_columns;
mod strict_nulls;
mod sum;
mod summaries;
mod system_wait;
mod table;
mod text_funcs;
mod text_lengths;
mod text_match;
mod text_reads;
mod text_search;
mod time_scale;
mod timestamp_scale;
mod timestamp_tz;
mod to_boolean;
mod to_number;
mod try_casts;
mod tuple_in;
mod type_of;
mod typed_texts;
mod typing;
mod tz_compare;
mod tz_sets;
mod ungrouped;
mod unions;
mod unique_keys;
pub mod unload;
mod unpivot;
mod uuid_string;
mod uuid_type;
mod uuid_v7;
mod value_windows;
mod variance;
pub mod variant;
mod week;
mod whole_counts;
mod wide_files;
mod widen;
mod width_bucket;
mod widths;
mod window_sorts;
mod zero_funcs;

use crate::instants::Stamp;
use crate::typing::IsBytes as _;
use std::any::Any;
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray, RecordBatch, RecordBatchOptions, new_null_array};
use arrow::compute::concat_batches;
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Field, Float32Type, Float64Type, Int8Type, Int16Type,
    Int32Type, Int64Type, Schema, SchemaRef, Time64NanosecondType, TimeUnit,
    TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
    TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use arrow::temporal_conversions;
use datafusion::catalog::{MemoryCatalogProvider, MemorySchemaProvider};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::DataFusionError;
use datafusion::execution::FunctionRegistry as _;
use datafusion::execution::{SessionStateBuilder, TaskContext};
use datafusion::logical_expr::planner::ExprPlanner;
use datafusion::logical_expr::simplify::SimplifyContext;
use datafusion::logical_expr::{ColumnarValue, ScalarUDF};
use datafusion::optimizer::OptimizerRule;
use datafusion::optimizer::simplify_expressions::ExprSimplifier;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::prelude::{DataFrame, SessionConfig, SessionContext};
use session_formats::Storing;
use snowmock_catalog::PartitionMeta;
use snowmock_core::stack::{self, on_statement_thread};
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use snowmock_storage::{PartitionInfo, PartitionStore};
use tokio::runtime::Handle;
use tokio::task::JoinError;

pub use assign::{Refused, Target, refused};
pub use block_function::BlockFunctions;
pub use detect::is_far_timestamp;
pub use held::{HeldColumn, HeldTable};
pub use insert_multi::{HeldRows, IntoTarget, IntoWritten};
pub use instants::fits as is_timestamp;
pub use merge::{Merge, MergeAction, Merged};
pub use probe::ArgumentTypes;
pub use sequence::{Handed, Numbers, Sequences, Taken};
pub use session_formats::{FileOutput, OWN_TEXT, SessionFormats, Texts};
pub use stream_columns::stream_columns;
pub use table::ScanStats;
use table::{ScanCounter, SnowTable};

/// How the engine plans a statement.
#[derive(Debug)]
pub struct Planning<F> {
    /// The stack that it can need: [`stack_for`].
    pub stack: usize,
    /// On a thread of its own, for a statement that can take long to plan. The caller limits
    /// how many are planned like that. The engine's threads plan all others.
    pub apart: bool,
    /// Called when the engine's threads have evaluated the plan for [`LONG_AFTER`].
    pub if_long: F,
}

impl Planning<fn()> {
    /// For an ordinary statement.
    fn ordinary(stack: usize) -> Self {
        Self {
            stack,
            apart: false,
            if_long: || (),
        }
    }
}

/// How often a statement that is evaluated looks whether it was cancelled.
const LOOK: Duration = Duration::from_millis(20);

/// When the engine's threads have had a statement for long.
const LONG_AFTER: Duration = Duration::from_millis(100);

/// A table column, as the engine needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSpec {
    /// The catalog's column id, written into each partition as the Parquet
    /// field id; 0 writes none, and partitions without ids are read by name.
    pub id: u32,
    /// Canonical name.
    pub name: String,
    /// Declared type.
    pub ty: SfType,
    /// Whether NULL is allowed.
    pub nullable: bool,
    /// The value, as Snowflake SQL, of rows in partitions written before the
    /// column was added: its DEFAULT, or NULL when `None`.
    pub fill: Option<String>,
}

/// One table a query reads: its fully qualified name, columns and the
/// partitions of the version to read.
#[derive(Debug, Clone)]
pub struct TableInput {
    /// `[database, schema, table]`, canonical.
    pub name: [String; 3],
    /// Columns in table order.
    pub columns: Vec<ColumnSpec>,
    /// The version's partitions, in order, with the statistics used to prune them.
    pub partitions: Vec<PartitionMeta>,
}

/// One result column as a client sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultColumn {
    /// Snowflake's name for the column; names may repeat.
    pub name: String,
    /// Snowflake type.
    pub ty: SfType,
    /// Whether the column may hold NULL.
    pub nullable: bool,
}

/// A query result.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    /// Output columns.
    pub columns: Vec<ResultColumn>,
    /// Rows.
    pub rows: Vec<Vec<Value>>,
    /// Partitions considered and read by the statement's table scans.
    pub scan: ScanStats,
}

/// What an INSERT wrote.
#[derive(Debug, Clone)]
pub struct Inserted {
    /// Rows inserted.
    pub rows: u64,
    /// New partitions, for the catalog.
    pub partitions: Vec<PartitionInfo>,
    /// Partitions the source query considered and read.
    pub scan: ScanStats,
}

/// When and where a statement runs: what the current-time functions read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementTime {
    /// The statement's start instant, from the service's clock.
    pub start: Timestamp,
    /// The session's `TIMEZONE`, a tz database name. `CURRENT_TIME` gives
    /// the wall-clock time there, casts between `TIMESTAMP_LTZ` and
    /// zoneless types read and write wall clocks in it ([`ltz`]), and the
    /// date part functions read a `TIMESTAMP_LTZ` there.
    pub time_zone: String,
    /// The session's `WEEK_START`: 0 and 1 start a week on Monday, 2 to 7 on
    /// Tuesday to Sunday. `TRUNC` and `DATE_TRUNC` to `WEEK`, `DAYOFWEEK`,
    /// `WEEK`, `YEAROFWEEK` and these parts of `DATE_PART` and `EXTRACT`
    /// read it.
    pub week_start: u8,
    /// The session's `WEEK_OF_YEAR_POLICY`, 0 or 1. `WEEK` and `YEAROFWEEK`,
    /// as functions or parts, read it.
    pub week_of_year_policy: u8,
    /// The session's `*_INPUT_FORMAT` and `*_OUTPUT_FORMAT`.
    pub formats: SessionFormats,
    /// Where the values that are taken from sequences are listed, if the
    /// statement gives them back when it fails.
    pub numbers: Option<Numbers>,
}

impl From<Timestamp> for StatementTime {
    /// `start` in UTC.
    fn from(start: Timestamp) -> Self {
        Self {
            start,
            time_zone: "UTC".into(),
            week_start: 0,
            week_of_year_policy: 0,
            formats: SessionFormats::default(),
            numbers: None,
        }
    }
}

/// What the engine gets values from that only the service has.
struct Sources {
    sequences: Option<Arc<dyn Sequences>>,
    blocks: Option<Arc<dyn BlockFunctions>>,
}

impl Sources {
    fn register(self, ctx: &SessionContext, time: &StatementTime) -> SfResult<()> {
        sequence::register(ctx, self.sequences, time.numbers.clone());
        match self.blocks {
            Some(blocks) => block_function::register(ctx, &blocks, time),
            None => Ok(()),
        }
    }
}

/// The execution engine (see the crate docs).
pub struct Engine {
    /// Started on first use, so creating an engine cannot fail.
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    storage: PartitionStore,
    /// Where `<sequence>.NEXTVAL` gets its values, if anywhere.
    sequences: Option<Arc<dyn Sequences>>,
    /// What runs the functions whose body is a block, if anything.
    blocks: Option<Arc<dyn BlockFunctions>>,
    planned_on: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("storage", &self.storage)
            .finish_non_exhaustive()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Dropping a runtime blocks, which panics inside async code (the server
        // drops the service from its async main); shut it down in the background.
        if let Some(rt) = self.runtime.get_mut().ok().and_then(Option::take) {
            rt.shutdown_background();
        }
    }
}

impl Engine {
    /// An engine over `storage`.
    #[must_use]
    pub fn new(storage: PartitionStore) -> Self {
        Self {
            runtime: Mutex::new(None),
            storage,
            sequences: None,
            blocks: None,
            planned_on: Arc::default(),
        }
    }

    /// This engine with `sequences` as the source of `<sequence>.NEXTVAL`
    /// (`sequence.rs`). Without one, no statement can read a sequence.
    #[must_use]
    pub fn with_sequences(mut self, sequences: Arc<dyn Sequences>) -> Self {
        self.sequences = Some(sequences);
        self
    }

    /// This engine with `blocks` to run the functions whose body is a block
    /// (`block_function.rs`). Without it, no statement can call one.
    #[must_use]
    pub fn with_blocks(mut self, blocks: Arc<dyn BlockFunctions>) -> Self {
        self.blocks = Some(blocks);
        self
    }

    /// The source of sequence values, if there is one.
    pub(crate) fn sequences(&self) -> Option<&dyn Sequences> {
        self.sequences.as_deref()
    }

    /// What the functions need that ask the service for their values.
    fn sources(&self) -> Sources {
        Sources {
            sequences: self.sequences.clone(),
            blocks: self.blocks.clone(),
        }
    }

    /// The name of the thread that planned the last statement, for tests. Only a debug build
    /// knows it.
    #[must_use]
    pub fn planned_on(&self) -> Option<String> {
        self.planned_on.lock().ok()?.clone()
    }

    fn runtime(&self) -> SfResult<Handle> {
        let mut guard = self
            .runtime
            .lock()
            .map_err(|_| SfError::internal("engine runtime poisoned"))?;
        if guard.is_none() {
            *guard = Some(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("snowmock-exec")
                    .thread_stack_size(stack::WORKER)
                    .enable_all()
                    .build()
                    .map_err(|e| SfError::internal(format!("engine runtime: {e}")))?,
            );
        }
        Ok(guard
            .as_ref()
            .ok_or_else(|| SfError::internal("engine runtime missing"))?
            .handle()
            .clone())
    }

    /// Plans a statement with `plan` and gives what `evaluate` makes of it.
    ///
    /// The engine's two threads do both, so that no more than two statements are planned at
    /// once: what a plan takes can't be told from the text of its statement, as `SELECT *`
    /// can have thousands of columns. But one that is to be planned `apart`, or that needs more
    /// stack than those threads have, is planned on a thread made for the statement: the
    /// caller's if it is one, or a new one. The caller must limit how many do that.
    ///
    /// So no other thread ever plans ([`Self::describe_here`] keeps to that).
    /// The server has many that stay, and the allocator would
    /// keep what a plan took for each of them.
    fn run<P: Send + 'static, T: Send + 'static, F>(
        &self,
        planning: Planning<impl FnOnce()>,
        plan: impl Future<Output = SfResult<P>> + Send + 'static,
        evaluate: impl FnOnce(P) -> F + Send + 'static,
    ) -> SfResult<T>
    where
        F: Future<Output = SfResult<T>> + Send + 'static,
    {
        let runtime = self.runtime()?;
        let stack = planning.stack;
        let planned_on = Arc::clone(&self.planned_on);
        let plan = async move {
            if cfg!(debug_assertions)
                && let Ok(mut thread) = planned_on.lock()
            {
                *thread = std::thread::current().name().map(str::to_string);
            }
            plan.await
        };
        // Dropped when the evaluation begins, or when it never will.
        let (waits, begins) = mpsc::channel::<()>();
        let evaluate = move |planned| {
            drop(waits);
            evaluate(planned)
        };
        if !planning.apart && stack <= stack::WORKER {
            let job = async move { evaluate(plan.await?).await };
            return wait(&runtime, job, &begins, planning.if_long);
        }
        // If this is the statement's thread, its stack was chosen from the text and has room
        // to spare. What the engine gets has more words for the same levels, so only one with
        // more than twice as many needs a larger one.
        let planned = std::panic::catch_unwind(AssertUnwindSafe(|| {
            on_statement_thread(stack / 2, stack, || runtime.block_on(plan))?
        }))
        .map_err(|panic| panicked(panic.as_ref()))??;
        let job = async move { evaluate(planned).await };
        wait(&runtime, job, &begins, planning.if_long)
    }

    /// Runs `sql` (already normalised) over `tables`. `time` is when and
    /// where the statement runs: what the current-time functions return.
    ///
    /// # Errors
    /// Snowflake-style errors for unknown columns and functions; `SNOWMOCK-0001`
    /// for what the engine cannot run yet.
    pub fn query(
        &self,
        sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
    ) -> SfResult<QueryResult> {
        let planning = Planning::ordinary(stack_for(sql, &tables));
        self.query_as(sql, tables, time, planning)
    }

    /// [`Self::query`], planned as `planning` says.
    ///
    /// # Errors
    /// As [`Self::query`].
    pub fn query_as(
        &self,
        sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        planning: Planning<impl FnOnce()>,
    ) -> SfResult<QueryResult> {
        let (storage, sql, time) = (self.storage.clone(), sql.to_string(), time.into());
        let sources = self.sources();
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&storage, &tables, &counter, &time)?;
            sources.register(&ctx, &time)?;
            let plan = Plan::new(&ctx, &sql, &time, &[]).await?;
            let zone = ltz::zone(&time.time_zone).map_err(|e| engine_error(&e))?;
            Ok((plan, tables, counter, (time.formats, zone)))
        };
        self.run(
            planning,
            plan,
            |(plan, tables, counter, (formats, zone))| async move {
                let (schema, batches) = plan.collect().await?;
                let mut res = result(&schema, &batches, &tables, (&formats, zone))?;
                res.scan = counter.stats();
                Ok(res)
            },
        )
    }

    /// The result columns `sql` would have over `tables`, from planning alone:
    /// no partition is read (tables read theirs only when a plan executes).
    ///
    /// # Errors
    /// As [`Self::query`], for what fails at planning time.
    pub fn describe(
        &self,
        sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
    ) -> SfResult<Vec<ResultColumn>> {
        let planning = Planning::ordinary(stack_for(sql, &tables));
        self.describe_as(sql, tables, time, planning)
    }

    /// [`Self::describe`], planned as `planning` says.
    ///
    /// # Errors
    /// As [`Self::describe`].
    pub fn describe_as(
        &self,
        sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        planning: Planning<impl FnOnce()>,
    ) -> SfResult<Vec<ResultColumn>> {
        let (storage, sql, time) = (self.storage.clone(), sql.to_string(), time.into());
        let sources = self.sources();
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&storage, &tables, &counter, &time)?;
            sources.register(&ctx, &time)?;
            let df = plan(&ctx, &sql, &time, &[]).await?;
            columns(df.schema().as_arrow(), &tables)
        };
        self.run(planning, plan, |columns| std::future::ready(Ok(columns)))
    }

    /// [`Self::describe`] without the engine's threads: planned on a statement thread, this
    /// one if it is one and has room, else a new one that this one waits for. For a caller
    /// that holds a lock that the engine's threads take, such as the one for the values of
    /// sequences: they may all be waiting for it (#1629). The caller must see that few do
    /// this at once, as that lock does.
    ///
    /// `Ok(None)` when `sql` can't be planned.
    ///
    /// # Errors
    /// When it wasn't tried: `000604` for a cancelled statement, or no thread could be
    /// started.
    pub fn describe_here(
        &self,
        sql: &str,
        time: impl Into<StatementTime>,
    ) -> SfResult<Option<Vec<ResultColumn>>> {
        snowmock_core::cancel::current().check()?;
        let (storage, time) = (self.storage.clone(), time.into());
        let sources = self.sources();
        let runtime = self.runtime()?;
        // No less than the engine's threads have.
        let stack = stack_for(sql, &[]).max(stack::WORKER);
        let planning = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&storage, &[], &counter, &time)?;
            sources.register(&ctx, &time)?;
            let df = plan(&ctx, sql, &time, &[]).await?;
            columns(df.schema().as_arrow(), &[])
        };
        let planned = std::panic::catch_unwind(AssertUnwindSafe(|| {
            on_statement_thread(stack, stack, || runtime.block_on(planning))
        }));
        // A plan that panics is one that can't be made, as on the engine's threads.
        Ok(match planned {
            Ok(planned) => planned?.ok(),
            Err(panic) if snowmock_core::engine_locks::is_broken_rule(panic.as_ref()) => {
                std::panic::resume_unwind(panic)
            }
            Err(_) => None,
        })
    }

    /// [`Self::query`] without the engine's threads, over no tables: planned and
    /// evaluated on a statement thread with a runtime of its own, so that it needs
    /// nothing that they could be holding up. For the constant that a caller which
    /// holds a lock of theirs needs, as [`Self::describe_here`]. A constant takes no
    /// values of a sequence and calls no block: both would want what the caller holds.
    /// A statement that is cancelled stops where it next waits.
    ///
    /// # Errors
    /// As [`Self::query`], and when no thread or runtime could be started.
    pub fn query_here(&self, sql: &str, time: impl Into<StatementTime>) -> SfResult<QueryResult> {
        let cancel = snowmock_core::cancel::current();
        cancel.check()?;
        let (storage, time) = (self.storage.clone(), time.into());
        let sources = Sources {
            sequences: None,
            blocks: None,
        };
        let stack = stack_for(sql, &[]).max(stack::WORKER);
        let query = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&storage, &[], &counter, &time)?;
            sources.register(&ctx, &time)?;
            let plan = Plan::new(&ctx, sql, &time, &[]).await?;
            let zone = ltz::zone(&time.time_zone).map_err(|e| engine_error(&e))?;
            let (schema, batches) = plan.collect().await?;
            result(&schema, &batches, &[], (&time.formats, zone))
        };
        let until_cancelled = async move {
            let mut query = std::pin::pin!(query);
            loop {
                match tokio::time::timeout(LOOK, &mut query).await {
                    Ok(result) => return result,
                    Err(_) => cancel.check()?,
                }
            }
        };
        std::panic::catch_unwind(AssertUnwindSafe(|| {
            on_statement_thread(stack, stack, || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| SfError::internal(format!("engine runtime: {e}")))?
                    .block_on(until_cancelled)
            })?
        }))
        .map_err(|panic| {
            if snowmock_core::engine_locks::is_broken_rule(panic.as_ref()) {
                std::panic::resume_unwind(panic);
            }
            panicked(panic.as_ref())
        })?
    }

    /// The types of the arguments of each call of [`snowmock_sql::PROBE`] in `sql`,
    /// by the number of the call: `returns` has the type of each call's result. They
    /// are those that the plan told, also if it failed; then its error is beside
    /// them.
    ///
    /// # Errors
    /// When there is no engine.
    #[allow(clippy::type_complexity)] // two results of one plan
    pub fn argument_types(
        &self,
        sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        returns: &[SfType],
        planning: Planning<impl FnOnce()>,
    ) -> SfResult<(BTreeMap<usize, Vec<ArgumentTypes>>, Option<SfError>)> {
        let (storage, sql, time) = (self.storage.clone(), sql.to_string(), time.into());
        let sources = self.sources();
        let returns = returns
            .iter()
            .map(|ty| arrow_type(*ty))
            .collect::<SfResult<_>>()?;
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let mut ctx = context(&storage, &tables, &counter, &time)?;
            sources.register(&ctx, &time)?;
            let (probes, function, planner) = probe::Probes::new(returns);
            ctx.register_udf(function);
            ctx.register_expr_planner(planner)
                .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
            let failed = plan(&ctx, &sql, &time, &[]).await.err();
            Ok((probes.found(), failed))
        };
        self.run(planning, plan, |found| std::future::ready(Ok(found)))
    }

    /// The columns that a view of the query `sql` has: as [`Self::describe_as`],
    /// but only a table's own `NOT NULL` column is `NOT NULL`.
    ///
    /// # Errors
    /// As [`Self::describe`].
    pub fn describe_view(
        &self,
        sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        planning: Planning<impl FnOnce()>,
    ) -> SfResult<Vec<ResultColumn>> {
        let (storage, sql, time) = (self.storage.clone(), sql.to_string(), time.into());
        let sources = self.sources();
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&storage, &tables, &counter, &time)?;
            sources.register(&ctx, &time)?;
            let df = plan(&ctx, &sql, &time, &[]).await?;
            let schema = df.schema().as_arrow();
            let mut described = columns(schema, &tables)?;
            for (i, (column, field)) in described.iter_mut().zip(schema.fields()).enumerate() {
                column.nullable =
                    field.is_nullable() || !stored::is_table_column(df.logical_plan(), i);
            }
            Ok(described)
        };
        self.run(planning, plan, |columns| std::future::ready(Ok(columns)))
    }

    /// Runs `source_sql` and writes its rows into new partitions shaped like
    /// `target` (the table's columns, in order). `positions[i]` is the target
    /// column index for source column `i`; target columns no source column
    /// maps to are NULL. `time` is as for [`Self::query`].
    ///
    /// # Errors
    /// `002020` when the source has the wrong number of columns, `100038` /
    /// `100037` / `100040` when a value does not convert, `100078` for a too
    /// long string, `100072` for NULL in a NOT NULL column.
    pub fn insert(
        &self,
        target: impl Into<Target>,
        positions: Vec<usize>,
        source_sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
    ) -> SfResult<Inserted> {
        let planning = Planning::ordinary(stack_for(source_sql, &tables));
        self.insert_as(target, positions, source_sql, tables, time, planning)
    }

    /// [`Self::insert`], planned as `planning` says.
    ///
    /// # Errors
    /// As [`Self::insert`].
    pub fn insert_as(
        &self,
        target: impl Into<Target>,
        positions: Vec<usize>,
        source_sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        planning: Planning<impl FnOnce()>,
    ) -> SfResult<Inserted> {
        let (sql, time) = (source_sql.to_string(), time.into());
        let (read, storage) = (self.storage.clone(), self.storage.clone());
        let target: Target = target.into();
        let sources = self.sources();
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&read, &tables, &counter, &time)?;
            sources.register(&ctx, &time)?;
            let written: Vec<ColumnSpec> = positions
                .iter()
                .map(|&i| target.columns[i].clone())
                .collect();
            let plan = Plan::new(&ctx, &sql, &time, &written)
                .await
                .map_err(|e| list_cells::named(&ctx, &target.table, e))?;
            Ok((ctx, plan, target, positions, time, counter))
        };
        self.run(planning, plan, |(ctx, plan, target, positions, time, counter)| async move {
            let schema = Arc::clone(&plan.schema);
            if schema.fields().len() != positions.len() {
                return Err(SfError::new(
                    "002020",
                    "21S01",
                    format!(
                        "SQL compilation error:\nInsert value list does not match column list expecting {} but got {}",
                        positions.len(),
                        schema.fields().len()
                    ),
                ));
            }
            let pairs = positions
                .iter()
                .filter_map(|&i| target.columns.get(i))
                .zip(schema.fields().iter().map(AsRef::as_ref));
            if target.defines {
                assign::check_defined(pairs, &target.constants)?;
            } else {
                assign::check_types(pairs)?;
            }
            if target.plan_only {
                return Ok(Inserted {
                    rows: 0,
                    partitions: Vec::new(),
                    scan: counter.stats(),
                });
            }
            let (schema, batches) = plan
                .collect()
                .await
                .map_err(|e| list_cells::named(&ctx, &target.table, e))?;
            let source = concat_batches(&schema, &batches)
                .map_err(|e| SfError::internal(format!("concat: {e}")))?;
            let storing = Storing::new(&time).map_err(|e| engine_error(&e))?;
            let batch = shape(&target, &positions, &source, &storing)?;
            let rows = u64::try_from(batch.num_rows()).unwrap_or(u64::MAX);
            let partitions = storage.write_as(&batch, &wide_files::Form).await?;
            Ok(Inserted {
                rows,
                partitions,
                scan: counter.stats(),
            })
        })
    }
}

impl Engine {
    /// The values of `source_sql` that an insert of it into the columns
    /// `positions` of `target` would fail on, each with its place among
    /// `positions`: what a `COPY` that goes on after an error leaves out.
    /// Nothing is written. `source_sql` has one more column, the last, with
    /// the numbers of the rows, which the result has too.
    ///
    /// The statement is planned once. Its expressions are then computed for
    /// halves of the rows, down to those that fail.
    ///
    /// # Errors
    /// As [`Self::insert`], but for errors of single rows; `SNOWMOCK-0001`
    /// when the rows aren't computed one by one, as with an aggregate.
    pub fn refused_values(
        &self,
        target: impl Into<Target>,
        positions: Vec<usize>,
        source_sql: &str,
        tables: Vec<TableInput>,
        time: impl Into<StatementTime>,
        planning: Planning<impl FnOnce()>,
    ) -> SfResult<Vec<(usize, Refused)>> {
        let (sql, time) = (source_sql.to_string(), time.into());
        let read = self.storage.clone();
        let target: Target = target.into();
        let sources = self.sources();
        let plan = async move {
            let counter = Arc::new(ScanCounter::default());
            let ctx = context(&read, &tables, &counter, &time)?;
            sources.register(&ctx, &time)?;
            let written: Vec<ColumnSpec> = positions
                .iter()
                .map(|&i| target.columns[i].clone())
                .collect();
            let plan = Plan::new(&ctx, &sql, &time, &written).await?;
            Ok((plan, target, positions, time))
        };
        self.run(
            planning,
            plan,
            |(plan, target, positions, time)| async move {
                let fields = plan.schema.fields().clone();
                let columns: Vec<&ColumnSpec> =
                    positions.iter().map(|&i| &target.columns[i]).collect();
                assign::check_types(
                    columns
                        .iter()
                        .copied()
                        .zip(fields.iter().map(AsRef::as_ref)),
                )?;
                let by_row = by_row::ByRow::of(&plan.root).ok_or_else(|| {
                    SfError::not_supported("ON_ERROR with a transformation that isn't row by row")
                })?;
                let schema = by_row.input.schema();
                let input = Arc::clone(&by_row.input);
                let batches = datafusion::physical_plan::collect(input, plan.context)
                    .await
                    .map_err(|e| engine_error(&e))?;
                let batch = concat_batches(&schema, &batches)
                    .map_err(|e| SfError::internal(format!("concat: {e}")))?;
                // No row can be refused, and no expression is read over none (#1498).
                if batch.num_rows() == 0 {
                    return Ok(Vec::new());
                }
                let storing = Storing::new(&time).map_err(|e| engine_error(&e))?;
                let value = |i: usize, start: usize, len: usize| {
                    let value = by_row.column(i, &batch.slice(start, len));
                    value.map_err(|e| engine_error(&e))
                };
                let numbers = value(columns.len(), 0, batch.num_rows())?;
                let numbers = arrow::compute::cast(&numbers, &DataType::Int64)
                    .map_err(|e| SfError::internal(format!("row numbers: {e}")))?;
                let numbers = numbers.as_primitive::<arrow::datatypes::Int64Type>();
                let mut found = Vec::new();
                for (i, column) in columns.into_iter().enumerate() {
                    let part = |start, len| value(i, start, len);
                    let rows = batch.num_rows();
                    let refused = assign::refused_parts(column, &fields[i], rows, &storing, &part)?;
                    found.extend(refused.into_iter().map(|mut r| {
                        r.row = usize::try_from(numbers.value(r.row)).unwrap_or(usize::MAX);
                        (i, r)
                    }));
                }
                Ok(found)
            },
        )
    }
}

/// Runs `job` on the engine's threads, which all statements share, and waits for it. Calls
/// `if_long` when its evaluation, which starts when `begins` has no sender any more, has taken
/// [`LONG_AFTER`]. What it waited before that doesn't count: until it is planned, it still
/// takes the memory that its turn is for.
fn wait<T: Send + 'static>(
    runtime: &Handle,
    job: impl Future<Output = SfResult<T>> + Send + 'static,
    begins: &mpsc::Receiver<()>,
    if_long: impl FnOnce(),
) -> SfResult<T> {
    snowmock_core::engine_locks::assert_none_held();
    let cancel = snowmock_core::cancel::current();
    cancel.check()?;
    let (result, evaluated) = mpsc::channel();
    // A task of its own, whose panic is an error here.
    let job = runtime.spawn(job);
    let abort = job.abort_handle();
    runtime.spawn(async move {
        result.send(job.await.unwrap_or_else(|e| {
            Err(e.try_into_panic().map_or_else(
                |_| SfError::internal("engine job cancelled"),
                |panic| panicked(panic.as_ref()),
            ))
        }))
    });
    // Nothing is ever sent.
    let _ = begins.recv();
    // An evaluated statement is taken in the slices after which it looks whether it was
    // cancelled; a result ends the wait at once.
    let mut long = Some(if_long);
    let mut slices = 0;
    loop {
        match evaluated.recv_timeout(LOOK) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(SfError::internal("engine job panicked"));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Err(cancelled) = cancel.check() {
            // The engine drops the plan where it next yields.
            abort.abort();
            return Err(cancelled);
        }
        slices += 1;
        if LOOK * slices >= LONG_AFTER
            && let Some(if_long) = long.take()
        {
            if_long();
        }
    }
}

/// What a message says when the values of an Arrow array have more bytes than its offsets
/// can count. The array's builder panics with it, for example where the engine writes a
/// constant out for each row (#497).
const OFFSET_OVERFLOW: &str = "offset overflow";

/// The error for a job of the engine that ended with this `panic`.
fn panicked(panic: &(dyn Any + Send)) -> SfError {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied());
    if message.is_some_and(|text| text.contains(OFFSET_OVERFLOW)) {
        return byte_funcs::more_than_2_gb("values");
    }
    SfError::internal("engine job panicked")
}

/// Whether an array of the engine got more bytes than its offsets can count, as an error of
/// Arrow says (for a panic in a task see [`panicked_task`]). The names in a statement can
/// have the same words, so the text of the error doesn't tell.
fn is_offset_overflow(e: &DataFusionError) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(error) = cause {
        if matches!(
            error.downcast_ref(),
            Some(arrow::error::ArrowError::OffsetOverflowError(_))
        ) {
            return true;
        }
        cause = error.source();
    }
    false
}

/// The task of the engine whose panic `e` is.
fn panicked_task(e: &DataFusionError) -> Option<&JoinError> {
    let first: &(dyn std::error::Error + 'static) = e;
    std::iter::successors(Some(first), |error| error.source())
        .find_map(|error| {
            // The task's error is itself or shared.
            error
                .downcast_ref::<JoinError>()
                .or_else(|| error.downcast_ref::<Arc<JoinError>>().map(Arc::as_ref))
        })
        .filter(|task| task.is_panic())
}

/// The Arrow type a column is stored as.
///
/// # Errors
/// An internal error for a scale that no type has.
pub fn arrow_type(ty: SfType) -> SfResult<DataType> {
    Ok(match ty {
        SfType::Number { precision, scale } => DataType::Decimal128(
            precision,
            i8::try_from(scale).map_err(|_| SfError::internal("scale > 127"))?,
        ),
        SfType::Float => DataType::Float64,
        SfType::Varchar { .. } => DataType::Utf8,
        SfType::Binary { .. } => DataType::Binary,
        SfType::Boolean => DataType::Boolean,
        SfType::Date => DataType::Date32,
        SfType::Time { .. } => DataType::Time64(TimeUnit::Nanosecond),
        SfType::TimestampNtz { .. } => instants::ntz_type(),
        SfType::TimestampLtz { .. } => instants::ltz_type(),
        SfType::Variant => variant::Kind::Variant.data_type(),
        SfType::Object => variant::Kind::Object.data_type(),
        SfType::Array => variant::Kind::Array.data_type(),
        SfType::TimestampTz { .. } => timestamp_tz::struct_type(),
        SfType::Uuid => uuid_type::struct_type(),
        SfType::Unknown(ty) => return Err(SfError::not_supported(format!("the type {ty}"))),
    })
}

fn table_schema(columns: &[ColumnSpec]) -> SfResult<SchemaRef> {
    Ok(Arc::new(Schema::new(
        columns
            .iter()
            .map(|c| {
                Ok(Field::new(&c.name, arrow_type(c.ty)?, c.nullable)
                    .with_metadata(widths::declared(c.ty)))
            })
            .collect::<SfResult<Vec<_>>>()?,
    )))
}

/// The schema a partition is written with: the table's, with each column's id
/// as its Parquet field id. The engine plans with [`table_schema`] instead, so
/// the ids never meet in a join or a union.
fn file_schema(columns: &[ColumnSpec]) -> SfResult<SchemaRef> {
    Ok(Arc::new(Schema::new(
        columns
            .iter()
            .map(|c| {
                let field = Field::new(&c.name, arrow_type(c.ty)?, c.nullable);
                Ok(if c.id == 0 {
                    field
                } else {
                    field.with_metadata(std::collections::HashMap::from([(
                        snowmock_storage::FIELD_ID_KEY.to_string(),
                        c.id.to_string(),
                    )]))
                })
            })
            .collect::<SfResult<Vec<_>>>()?,
    )))
}

/// How the engine's parser reads a statement.
fn parser_config() -> SessionConfig {
    SessionConfig::new()
        .set_bool("datafusion.sql_parser.enable_ident_normalization", false)
        .set_str("datafusion.sql_parser.dialect", "snowflake")
        .set_bool("datafusion.sql_parser.parse_float_as_decimal", true)
        // `snowmock-sql` has parsed the statement with a lower limit, but it adds brackets
        // and calls of its own.
        .set_usize("datafusion.sql_parser.recursion_limit", 2500)
}

/// The engine's analyzer rules and, after them, snowmock's.
fn analyzer_rules(builder: SessionStateBuilder, time: &StatementTime) -> SessionStateBuilder {
    // The engine's own rules, its type coercion with snowmock's words for a minus.
    let engine = datafusion::optimizer::Analyzer::new()
        .rules
        .into_iter()
        .map(|rule| match rule.name() {
            "type_coercion" => Arc::new(number_funcs::Negations(rule)),
            _ => rule,
        })
        .collect();
    builder
        .with_analyzer_rules(engine)
        .with_analyzer_rule(Arc::new(hash::Stars))
        .with_analyzer_rule(Arc::new(as_text::Rule::new(time)))
        .with_analyzer_rule(Arc::new(on_subqueries::Rule))
        .with_analyzer_rule(Arc::new(nan::Rule::new()))
        .with_analyzer_rule(Arc::new(grand_totals::NoRows))
        .with_analyzer_rule(Arc::new(stamp_guard::Rule))
        .with_analyzer_rule(Arc::new(bitwise::Widths))
}

/// The engine's logical rules, with snowmock's.
fn optimizer_rules(time_zone: &str) -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    let rules = guard::optimizer_rules(unions::optimizer_rules(join_order::optimizer_rules(
        correlated::optimizer_rules(),
    )));
    // Last, since `guard` replaces `push_down_filter` and would drop this one's wrapper.
    let mut rules = unique_keys::optimizer_rules(grand_totals::optimizer_rules(rules));
    // After the engine has dropped from its projections what nothing reads.
    rules.push(Arc::new(variant::unread::LeaveOutUnread));
    // Last, after every rule that can change the key of a window.
    rules.push(Arc::new(window_sorts::Rule));
    // Before the engine takes a `BETWEEN` apart, or moves a condition before its guard.
    rules.insert(0, Arc::new(lazy::KeepBetween));
    rules.insert(1, Arc::new(chains::KeepChains));
    // Before anything moves a join's conditions or its sides.
    rules.insert(0, Arc::new(per_row::ValuePerRow));
    // Each time before the engine computes constants, or `long` does.
    let read = Arc::new(ltz::ReadConstants::new(time_zone));
    let mut all: Vec<Arc<dyn OptimizerRule + Send + Sync>> = Vec::with_capacity(rules.len() + 1);
    for rule in rules {
        if ["snowmock_keep_order", "simplify_expressions"].contains(&rule.name()) {
            all.push(read.clone());
        }
        all.push(rule);
    }
    all
}

/// The planners that come before the engine's own, which plan `SUBSTR` without
/// asking the others, and ask for the types of a `||`.
fn first_planners(time: &StatementTime, date_part: &ScalarUDF) -> Vec<Arc<dyn ExprPlanner>> {
    vec![
        Arc::new(format_funcs::Planner::new(time)),
        Arc::new(to_boolean::Planner),
        Arc::new(try_casts::Planner),
        Arc::new(bool_funcs::Planner),
        Arc::new(comparisons::Planner::new(&time.time_zone)),
        Arc::new(to_number::Planner),
        Arc::new(date_trunc::Planner::new(&time.time_zone, time.week_start)),
        Arc::new(week::Planner),
        Arc::new(date_part::Planner::new(time)),
        Arc::new(int_args::Planner::new()),
        Arc::new(null_args::Planner::new(date_part.clone())),
        Arc::new(number_funcs::Planner::new()),
        Arc::new(concat::OperatorPlanner::new()),
    ]
}

/// Whether the statement has an argument that was written twice ([`uuid_type::Planner`]).
#[derive(Default)]
struct Copies(Arc<AtomicBool>);

/// The settings of a session, and its first planners of all, one of which shares [`Copies`]
/// with them.
fn configured<T: Send + Sync + 'static>(
    planners: &mut Vec<Arc<dyn ExprPlanner>>,
    arguments: Arc<T>,
) -> SessionConfig {
    let copies = Copies::default();
    let planner = uuid_type::Planner {
        copies: Arc::clone(&copies.0),
    };
    planners.insert(0, Arc::new(planner));
    planners.insert(0, Arc::new(text_reads::Planner));
    planners.insert(0, Arc::new(literal_columns::Planner));
    planners.insert(0, Arc::new(argument_types::Planner));
    parser_config()
        .with_extension(arguments)
        .with_extension(Arc::new(copies))
}

/// A session that sees `tables` under their three-part names. Nothing is read
/// here: each table reads (and prunes) its partitions when a query scans it.
///
/// Its current time is `time.start`, the statement's start time from
/// snowmock's clock. The engine folds `now()`, `CURRENT_DATE` and the other
/// current-time functions to a query's start time while planning, and would
/// otherwise take that time from the system clock; [`plan`] carries it to
/// each statement. `CURRENT_TIME` also takes `time.time_zone`
/// ([`now::functions`]).
#[allow(clippy::too_many_lines)] // a list of registrations
fn context(
    storage: &PartitionStore,
    tables: &[TableInput],
    counter: &Arc<ScanCounter>,
    time: &StatementTime,
) -> SfResult<SessionContext> {
    let start = time.start;
    let start = temporal_conversions::timestamp_us_to_datetime(start.as_micros())
        .ok_or_else(|| SfError::internal(format!("clock time out of range: {start:?}")))?
        .and_utc();
    let date_part = date_part::function(&time.time_zone, time.week_start, time.week_of_year_policy);
    let (variant_planner, arguments) = variant::planner();
    let mut planners = first_planners(time, &date_part);
    planners.insert(0, variant_planner);
    planners.insert(0, Arc::new(interval::Planner::new(time)));
    planners.insert(0, Arc::new(tz_compare::Planner::new(&time.time_zone)));
    planners.insert(0, Arc::new(stamp_guard::Planner));
    let config = configured(&mut planners, arguments);
    let builder = SessionStateBuilder::new()
        .with_config(config)
        .with_expr_planners(planners)
        .with_type_planner(Arc::new(typing::Refused))
        .with_default_features();
    let state = analyzer_rules(builder, time)
        .with_optimizer_rules(optimizer_rules(&time.time_zone))
        .with_physical_optimizer_rules(guard::physical_optimizer_rules())
        .with_statistics_registry(exact_statistics::registry())
        .with_query_planner(Arc::new(ltz::ReadZulu::new(&time.time_zone)))
        .build();
    let mut ctx = SessionContext::new_with_state(state);
    // Column fills are planned with this state, statements with a copy.
    ctx.state_ref()
        .write()
        .execution_props_mut()
        .query_execution_start_time = Some(start);
    ctx.register_expr_planner(Arc::new(arith::Planner::new()))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(strict_nulls::Planner))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(concat::Planner))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(boolean_operands::Planner))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(decode::Planner::new(&time.time_zone)))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(iff::Planner::new(&time.time_zone)))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(branches::Planner::new(&time.time_zone)))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(convert_timezone::Planner::new()))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(date_add::Planner::new(time)))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(encodings::Planner))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(text_funcs::Planner::new()))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    register_relations(&ctx)?;
    register_aggregates(&mut ctx)?;
    register_checked(&mut ctx, time)?;
    for f in now::functions(&time.time_zone)
        .into_iter()
        .chain(iff::functions())
        .chain(lazy::functions())
        .chain(number_funcs::functions())
        .chain(seeded::functions())
        .chain(sized::functions())
        .chain([widen::functions(), connect_path::functions()].concat())
        .chain([
            time_scale::function(),
            timestamp_scale::function(),
            timestamp_tz::function(&time.time_zone),
            convert_timezone::function(),
            list_cells::function(),
            date_part,
        ])
        .chain(branches::functions())
        .chain(decode::functions())
        .chain(boolean_operands::functions())
        .chain(format_funcs::functions())
        .chain(date_add::functions())
        .chain([interval::function()])
        .chain(encodings::functions())
        .chain(text_funcs::functions())
        .chain(own_scalars())
        .chain(uuid_type::functions())
        .chain(ltz::functions(&time.time_zone))
        .chain(week::functions(time))
        .chain(resample::functions(time))
    {
        ctx.register_udf(f);
    }
    register_renamed(&ctx);
    // The engine's own `DATE_TRUNC` (and `datetrunc`) goes: it ignores
    // `WEEK_START` and gives other types than Snowflake's.
    ctx.deregister_udf("date_trunc");
    ctx.register_udf(date_trunc::date_trunc_function());
    strict_nulls::wrap_all(&ctx);
    float_args::wrap_all(&ctx);
    byte_funcs::register(&ctx);
    number_texts::register(&ctx);
    null_args::wrap_all(&ctx);
    // After the wrapping, which would hide that it is async.
    ctx.register_udf(system_wait::function());
    // It is looked for by its type.
    ctx.register_udf(uuid_v7::function(time.start));
    register_aliased(&ctx)?;
    variant::register(&ctx);
    for table in tables {
        register(&ctx, table, storage, counter)?;
    }
    Ok(ctx)
}

/// The engine's functions that Snowflake has under another name too.
fn register_renamed(ctx: &SessionContext) {
    // Snowflake's `TRUNCATE` is its `TRUNC`. An alias keeps the engine name
    // `trunc`, which the integer-argument planner looks for.
    ctx.register_udf(
        datafusion::functions::math::trunc()
            .as_ref()
            .clone()
            .with_aliases(["truncate"]),
    );
    ctx.register_udf(
        datafusion::functions::string::chr()
            .as_ref()
            .clone()
            .with_aliases(["char"]),
    );
}

/// The functions of text, booleans, UUIDs and bits, which need nothing of the statement.
fn own_scalars() -> impl Iterator<Item = ScalarUDF> {
    text_match::functions()
        .chain(to_boolean::functions())
        .chain(try_casts::functions())
        .chain(bool_funcs::functions())
        .chain(to_number::functions())
        .chain([number_text::function()])
        .chain([uuid_string::function(), type_of::function()])
        .chain([collation::function()])
        .chain(bitwise::functions())
        .chain(bit_funcs::functions())
        .chain(bitmap_ops::functions())
        .chain([bitmap::count(), hash::function()])
        .chain(compress::functions())
        .chain([width_bucket::function(), unpivot::function()])
        .chain([set_cells::function(), literal_columns::function()])
        .chain(measures::functions())
}

/// The functions under more names than one, which come last: `position` is also
/// an alias of the engine's `strpos`, and `LEN` is `LENGTH`.
fn register_aliased(ctx: &SessionContext) -> SfResult<()> {
    // `SUM` under one more name, then again as it was, without that alias.
    let sum = ctx.udaf("sum").map_err(|e| engine_error(&e))?;
    let copied = sum
        .as_ref()
        .clone()
        .with_aliases([snowmock_sql::COPIED_SUM]);
    ctx.register_udaf(copied);
    ctx.register_udaf(sum.as_ref().clone());
    ctx.register_udf(null_args::wrap(Arc::new(text_search::position())));
    ctx.register_udf(null_args::wrap(Arc::new(text_search::translate())));
    let length = ctx.udf("character_length").map_err(|e| engine_error(&e))?;
    ctx.register_udf(length.as_ref().clone().with_aliases(["len"]));
    // Also under the names just given.
    counted_calls::wrap_all(ctx);
    Ok(())
}

/// The columns as the partitions have them. A `ROLLBACK`, or a write that
/// began before `SET NOT NULL`, can leave a NULL in a `NOT NULL` column:
/// there are no transactions that would keep them apart. The engine must not
/// be told that there is none, or it answers `IS NULL` without looking.
fn as_stored(t: &TableInput) -> Vec<ColumnSpec> {
    let has_null = |column: &ColumnSpec| {
        t.partitions.iter().any(|p| {
            let by_id = p.columns.iter().any(|c| c.id != 0);
            p.columns.iter().any(|c| {
                let same = if by_id {
                    c.id == column.id
                } else {
                    c.name == column.name
                };
                same && c.null_count > 0
            })
        })
    };
    let mut columns = t.columns.clone();
    for column in &mut columns {
        column.nullable = column.nullable || has_null(column);
    }
    columns
}

/// Makes a table known to `ctx` under its three-part name.
fn register(
    ctx: &SessionContext,
    t: &TableInput,
    storage: &PartitionStore,
    counter: &Arc<ScanCounter>,
) -> SfResult<()> {
    let fills = t.columns.iter().map(|c| fill(ctx, c)).collect();
    let [db, sc, name] = &t.name;
    let table = SnowTable::new(
        table_schema(&as_stored(t))?,
        t.columns.iter().map(|c| (c.id, c.name.clone())).collect(),
        fills,
        t.partitions.clone(),
        storage.clone(),
        counter.clone(),
        name == snowmock_sql::TARGET,
    );
    let catalog = ctx.catalog(db).unwrap_or_else(|| {
        let c = Arc::new(MemoryCatalogProvider::new());
        ctx.register_catalog(db, c.clone());
        c
    });
    let schema_provider = if let Some(s) = catalog.schema(sc) {
        s
    } else {
        let s = Arc::new(MemorySchemaProvider::new());
        catalog
            .register_schema(sc, s.clone())
            .map_err(|e| SfError::internal(format!("register schema: {e}")))?;
        s
    };
    schema_provider
        .register_table(name.clone(), Arc::new(table))
        .map_err(|e| SfError::internal(format!("register table: {e}")))?;
    Ok(())
}

/// The planners of relations that the engine doesn't have.
fn register_relations(ctx: &SessionContext) -> SfResult<()> {
    let failed = |e| SfError::internal(format!("register planner: {e}"));
    ctx.register_relation_planner(Arc::new(generator::Planner))
        .map_err(failed)?;
    ctx.register_relation_planner(Arc::new(unique_keys::Planner))
        .map_err(failed)?;
    // Registered last to be asked first: it plans what it takes with the others.
    ctx.register_relation_planner(Arc::new(alias_columns::Planner))
        .map_err(failed)
}

/// Snowflake's `AVG` and `MEDIAN`, in place of the engine's.
fn register_aggregates(ctx: &mut SessionContext) -> SfResult<()> {
    ctx.register_expr_planner(Arc::new(average::Planner::new()))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    // After the planners that look at an argument as it was written.
    ctx.register_expr_planner(Arc::new(cast_names::Planner))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(stat_args::Planner))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    ctx.register_expr_planner(Arc::new(whole_counts::Planner))
        .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    SessionContext::register_udf(ctx, group_keys::function());
    SessionContext::register_udaf(ctx, average::function());
    SessionContext::register_udaf(ctx, sum::function(sum::Use::Total));
    SessionContext::register_udaf(ctx, count::function());
    SessionContext::register_udaf(ctx, median::function());
    SessionContext::register_udaf(ctx, percentile::function());
    SessionContext::register_udf(ctx, percentile_state::function());
    SessionContext::register_udaf(ctx, hash::aggregate());
    for function in summaries::functions().chain(bitmap::aggregates()) {
        SessionContext::register_udaf(ctx, function);
    }
    for function in variance::functions()
        .into_iter()
        .chain(variance::deviations())
    {
        SessionContext::register_udaf(ctx, function);
    }
    for function in decfloat::functions() {
        SessionContext::register_udf(ctx, function);
    }
    for function in events::functions().into_iter().chain(shift::functions()) {
        SessionContext::register_udwf(ctx, function);
    }
    SessionContext::register_udwf(ctx, ntile::function());
    // Over the one just registered too.
    ranking::wrap_all(ctx);
    for function in collecting::functions() {
        SessionContext::register_udaf(ctx, function);
    }
    Ok(())
}

/// Functions in place of the engine's that share their names and not their rules.
fn register_checked(ctx: &mut SessionContext, time: &StatementTime) -> SfResult<()> {
    let planners: [Arc<dyn ExprPlanner>; 6] = [
        Arc::new(calendar::Planner::new(time)),
        Arc::new(names::Planner),
        Arc::new(domains::Planner),
        Arc::new(random::Planner),
        Arc::new(value_windows::Planner),
        Arc::new(zero_funcs::Planner::new()),
    ];
    for planner in planners {
        ctx.register_expr_planner(planner)
            .map_err(|e| SfError::internal(format!("register planner: {e}")))?;
    }
    for f in domains::functions()
        .chain(calendar::functions())
        .chain(regexp::functions())
        .chain(zero_funcs::functions())
        .chain([
            text_search::ascii(),
            random::function(),
            names::function(),
            concat::like_pattern_function(),
            like_escape::function(),
        ])
    {
        SessionContext::register_udf(ctx, f);
    }
    Ok(())
}

/// The stack for `sql` over `tables`, whose defaults are planned too. A query that needs
/// more than [`stack::WORKER`] is planned on a thread of its own.
#[must_use]
pub fn stack_for(sql: &str, tables: &[TableInput]) -> usize {
    tables
        .iter()
        .flat_map(|table| &table.columns)
        .filter_map(|column| column.fill.as_deref())
        .chain([sql])
        .map(snowmock_sql::stack_size)
        .max()
        .unwrap_or(stack::STATEMENT)
}

/// What a partition written before `column` existed holds in it. An error
/// only fails the scans that need the value.
fn fill(ctx: &SessionContext, column: &ColumnSpec) -> Result<Option<ScalarValue>, SfError> {
    let Some(sql) = &column.fill else {
        return Ok(None);
    };
    let ty = arrow_type(column.ty)?;
    if variant::Kind::of(&ty).is_some() {
        return Err(SfError::not_supported(
            "a DEFAULT of a VARIANT, OBJECT or ARRAY column added to a table that has rows",
        ));
    }
    let sql = snowmock_sql::engine_expr(sql)?.sql();
    let schema = Arc::new(DFSchema::empty());
    // Planning an expression alone does not fold the current-time functions;
    // simplifying it with the session's start time does.
    let (config, start) = {
        let state = ctx.state_ref();
        let state = state.read();
        (
            Arc::clone(state.config_options()),
            state.execution_props().query_execution_start_time,
        )
    };
    let simplifier = ExprSimplifier::new(
        SimplifyContext::builder()
            .with_schema(Arc::clone(&schema))
            .with_config_options(config)
            .with_query_execution_start_time(start)
            .build(),
    );
    let expr = ctx
        .parse_sql_expr(&sql, &schema)
        .and_then(|e| Ok(seeded::prepared(e, &schema, false)?.data))
        .and_then(|e| simplifier.coerce(e, &schema))
        .and_then(|e| simplifier.simplify(e))
        .and_then(|e| ctx.create_physical_expr(e, &schema))
        .map_err(|e| engine_error(&e))?;
    let one_row = RecordBatch::try_new_with_options(
        Arc::new(Schema::empty()),
        vec![],
        &RecordBatchOptions::new().with_row_count(Some(1)),
    )
    .map_err(|e| SfError::internal(format!("batch: {e}")))?;
    let value = match expr.evaluate(&one_row).map_err(|e| engine_error(&e))? {
        ColumnarValue::Scalar(v) => v,
        ColumnarValue::Array(a) => {
            ScalarValue::try_from_array(&a, 0).map_err(|e| engine_error(&e))?
        }
    };
    value.cast_to(&ty).map(Some).map_err(|e| engine_error(&e))
}

/// The engine's plan for `sql`, with Snowflake's lengths on its literals
/// ([`literal`]).
///
/// The engine plans each statement with a copy of the session's state that
/// it stamps with the system clock's time. The plan gets the session's start
/// time ([`context`]) instead, before anything folds the current-time
/// functions (that happens when the plan is optimised, as it runs).
async fn plan(
    ctx: &SessionContext,
    sql: &str,
    time: &StatementTime,
    columns: &[ColumnSpec],
) -> SfResult<DataFrame> {
    if let Some(copies) = ctx.state_ref().read().config().get_extension::<Copies>() {
        let copied = sql.contains(snowmock_sql::COPIED_SUM);
        copies.0.store(copied, Ordering::Relaxed);
    }
    let mut used = false;
    let marked = plan_marking(ctx, sql, time, columns, Some(&mut used)).await;
    // What reads a marked column was planned for its number. Where that can't
    // be planned to the end, such as a `LIKE` over it, the plan without marks
    // is the one to take (#1218).
    match marked {
        Ok(df) if used && df.clone().into_optimized_plan().is_err() => {}
        Err(_) if used => {}
        planned => return planned,
    }
    plan_marking(ctx, sql, time, columns, None).await
}

/// [`plan`], which marks the branches of set operations if it is given where to
/// say that it did.
async fn plan_marking(
    ctx: &SessionContext,
    sql: &str,
    time: &StatementTime,
    columns: &[ColumnSpec],
    used: Option<&mut bool>,
) -> SfResult<DataFrame> {
    let types = columns
        .iter()
        .map(|column| arrow_type(column.ty))
        .collect::<SfResult<Vec<_>>>()?;
    let start = ctx
        .state_ref()
        .read()
        .execution_props()
        .query_execution_start_time;
    // The types of the columns of `VALUES` lists are only known once they have
    // been planned ([`list_cells`]).
    let mut first = true;
    let mut retyped = set_types::SetTypes::new(sql);
    // The error of the statement's own text, if it had one.
    let mut failed = None;
    // The text with the branches of its set operations marked, once it is known
    // to need that ([`set_cells`]).
    let mut marked: Option<String> = None;
    // Whether the plan without marks is the one to take.
    let mut given_up = used.is_none();
    let (mut state, plan) = loop {
        let parsed = set_types::parsed(ctx, marked.as_deref().unwrap_or(&retyped.text)).await;
        // Each time there are more of them, until all are known: a list is
        // planned before what reads it.
        if list_cells::learn(ctx).map_err(|e| engine_error(&e))? {
            continue;
        }
        // A shape that the function doesn't go through stays as it was.
        if parsed.is_err() && marked.take().is_some() {
            given_up = true;
            continue;
        }
        if let Err(error) = &parsed
            && marked.is_none()
            && retyped
                .after_error(ctx, engine_error(error), &mut failed)
                .await
        {
            continue;
        }
        // What fails only for the digits of a literal, and not for an integer.
        if let Err(error) = &parsed
            && literal_columns::fails_for_digits(error)
            && literal_columns::give_up(ctx, &retyped.text).map_err(|e| engine_error(&e))?
        {
            failed = None;
            continue;
        }
        let (state, plan) =
            parsed.map_err(|e| failed.take().unwrap_or_else(|| engine_error(&e)))?;
        let (plan, columns) =
            list_cells::typed(ctx, plan, columns).map_err(|e| engine_error(&e))?;
        // Before the columns are marked for their types, which are those of this text.
        if set_cells::mixes_decimals(&plan).map_err(|e| engine_error(&e))?
            && literal_columns::give_up(ctx, &retyped.text).map_err(|e| engine_error(&e))?
        {
            set_cells::forget(ctx).map_err(|e| engine_error(&e))?;
            marked = None;
            given_up = used.is_none();
            continue;
        }
        // Some widths are only seen in the plan.
        if first && list_cells::set(ctx, columns).map_err(|e| engine_error(&e))? {
            first = false;
            continue;
        }
        // The numbers of the marks hold for one text, so it is settled first.
        if marked.is_none() && retyped.after_plan(&plan).map_err(|e| engine_error(&e))? {
            continue;
        }
        if set_cells::again(ctx, &plan, &retyped.text, &mut marked, &mut given_up)
            .map_err(|e| engine_error(&e))?
        {
            continue;
        }
        break (state, plan);
    };
    if let Some(used) = used {
        *used = marked.is_some();
    }
    state.execution_props_mut().query_execution_start_time = start;
    hidden_checks::check(&plan).map_err(|e| engine_error(&e))?;
    let plan = passes(plan, time, columns, &types).map_err(|e| engine_error(&e))?;
    // Rows take the values of a sequence in their order only one partition at
    // a time, and a `COPY` (which lists what it takes) reads its files in order:
    // it names the first bad row.
    if time.numbers.is_some()
        || seeded::counts_in(sql)
        || sql.contains(snowmock_sql::NEXTVAL_FUNCTION)
        || (sql.contains("random(") && random::is_seeded(&plan).map_err(|e| engine_error(&e))?)
    {
        let options = state.config_mut().options_mut();
        options.execution.target_partitions = 1;
    }
    Ok(DataFrame::new(state, plan))
}

/// What is done to a plan before it is optimised.
fn passes(
    plan: datafusion::logical_expr::LogicalPlan,
    time: &StatementTime,
    columns: &[ColumnSpec],
    types: &[DataType],
) -> datafusion::error::Result<datafusion::logical_expr::LogicalPlan> {
    set_cells::strip(plan)
        .and_then(literal_digits::plain)
        // Before the scalar subqueries are looked over, to be one of them.
        .and_then(all_of_one::rewrite)
        .and_then(scalar_subqueries::planned)
        .and_then(concat::joined)
        // Before the chains are one call each: it widens steps of them.
        .and_then(bitwise::int_casts)
        .and_then(arith_chains::joined)
        .and_then(collecting::prepare)
        .and_then(stored_paths::mark)
        .and_then(ltz::typed_unions)
        .and_then(try_casts::check)
        .and_then(uuid_type::rewrite)
        .and_then(|p| variant::rewrite(p, &time.time_zone))
        .and_then(count_tuples::rewrite)
        .and_then(|p| typed_texts::rewrite(p, &time.time_zone))
        .and_then(|p| tuple_in::rewrite(p, &time.time_zone))
        .and_then(|p| shift::rewrite(p, &time.time_zone))
        .and_then(|p| tz_sets::rewrite(p, &time.time_zone))
        .and_then(|p| format_funcs::from_numbers(p, &time.time_zone))
        .and_then(format_funcs::with_scales)
        .and_then(literal::with_lengths)
        // Not an `INSERT`'s own list: its errors name unsized types (recorded 2026-12-27).
        .and_then(|p| text_lengths::with_lengths(p, columns.is_empty(), true))
        .and_then(aggregates::retype)
        .and_then(|p| ltz::settle_texts(plan_widths::widest(p)?))
        .and_then(coerce::rewrite)
        .and_then(as_text::byte_lengths)
        .and_then(boolean_casts::rewrite)
        .and_then(boolean_text::rewrite)
        .and_then(boolean_numbers::rewrite)
        .and_then(|p| {
            // Before the next step, which can add the engine's implied casts.
            comparisons::check(&p)?;
            if mixed_bytes::has_bytes(&p)? {
                mixed_bytes::check(&p)?;
                as_text::no_characters_as_bytes(&p)?;
            }
            stamp_guard::check_casts(p)
        })
        .and_then(|p| stamp_guard::range_keys(tz_compare::rewrite(p)?))
        .and_then(|p| date_compare::rewrite(p, &time.time_zone))
        .and_then(|p| ltz::rewrite(p, &as_text::Rule::new(time), types))
        .and_then(not_in::rewrite)
        .and_then(format_funcs::with_fractions)
        .and_then(|p| as_text::exact_cells(p, columns, types, &time.formats))
        .and_then(|p| as_text::Rule::new(time).write_texts(p))
        .and_then(is_null::rewrite)
        // Last: the steps before look for the comparisons themselves.
        .and_then(negated::rewrite)
        .and_then(whole_counts::declare)
        .and_then(merge::keep_lengths)
        .and_then(type_of::mark)
}

/// A statement ready to be evaluated.
struct Plan {
    schema: SchemaRef,
    root: Arc<dyn ExecutionPlan>,
    context: Arc<TaskContext>,
}

impl Plan {
    async fn new(
        ctx: &SessionContext,
        sql: &str,
        time: &StatementTime,
        columns: &[ColumnSpec],
    ) -> SfResult<Self> {
        Self::of(plan(ctx, sql, time, columns).await?).await
    }

    async fn of(df: DataFrame) -> SfResult<Self> {
        let schema = Arc::new(df.schema().as_arrow().clone());
        let context = Arc::new(df.task_ctx());
        if correlated::repeats_rows(df.logical_plan()) {
            return Err(SfError::not_supported(
                "a LATERAL with DISTINCT or GROUP BY whose condition on the outer row is not an =",
            ));
        }
        if correlated::refused_in_the_outer_row(df.logical_plan()) {
            return Err(correlated::unsupported());
        }
        let refused = correlated::is_refused(df.logical_plan());
        let root = df.create_physical_plan().await;
        Ok(Self {
            schema,
            root: root.map_err(|e| match engine_error(&e) {
                // The engine finds no column there, or has no join for it.
                e if refused && (e.code == "000904" || e.code.starts_with("SNOWMOCK")) => {
                    correlated::unsupported()
                }
                e => e,
            })?,
            context,
        })
    }

    async fn collect(self) -> SfResult<(SchemaRef, Vec<RecordBatch>)> {
        let root = guard::runnable(self.root).map_err(|e| engine_error(&e))?;
        let batches = datafusion::physical_plan::collect(root, self.context).await;
        Ok((self.schema, batches.map_err(|e| engine_error(&e))?))
    }
}

/// The name at the start of `text` without its quotes: `"B"."Y". Did you …`
/// gives `B.Y`.
fn written_name(text: &str) -> String {
    let mut name = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => name.extend(chars.next()),
            '"' => quoted = !quoted,
            // A dot before anything else than a name ends the sentence.
            '.' if !quoted && chars.peek().is_none_or(|next| next.is_whitespace()) => break,
            c if !quoted && c.is_whitespace() => break,
            c => name.push(c),
        }
    }
    name
}

/// `002034` for a condition that isn't a boolean, if `text` (an engine error)
/// is about one: `… non-boolean predicate 'T.ID' returning Decimal128(38, 0)`.
/// The condition is shown as Snowflake does for a constant and a column, and as
/// `...` for others; the length of a text is known for a constant only.
fn predicate_error(text: &str) -> Option<SfError> {
    let (_, rest) = text.split_once("non-boolean predicate '")?;
    let (predicate, ty) = rest.rsplit_once("' returning ")?;
    let mut shown = predicate.to_string();
    let mut constant = None;
    for (open, close, quote) in [("Int64(", ")", ""), ("Utf8(\"", "\")", "'")] {
        while let Some((before, after)) = shown.split_once(open) {
            let (value, after) = after.split_once(close)?;
            if before.is_empty() && after.is_empty() {
                constant = Some(value.trim_start_matches('-').chars().count());
            }
            shown = format!("{before}{quote}{value}{quote}{after}");
        }
    }
    if constant.is_none() {
        if shown.contains([' ', '(', '\'']) {
            // The engine writes functions and operators in its own way.
            shown = "...".to_string();
        } else {
            // A column by its table's name alone.
            let parts: Vec<&str> = shown.split('.').collect();
            shown = parts[parts.len().saturating_sub(2)..].join(".");
        }
    }
    let ty = if ty.starts_with("Int64") {
        format!("NUMBER({},0)", constant.unwrap_or(38))
    } else if let Some(size) = ty.strip_prefix("Decimal128(") {
        format!("NUMBER({}", size.replace(", ", ","))
    } else if ty.starts_with("Utf8") {
        format!("VARCHAR({})", constant.unwrap_or(16_777_216))
    } else if ty.starts_with("Date32") {
        "DATE".to_string()
    } else if ty.starts_with("Float64") {
        "FLOAT".to_string()
    } else {
        return None;
    };
    Some(SfError::new(
        "002034",
        "22000",
        format!("SQL compilation error:\nInvalid data type [{ty}] for predicate [{shown}]"),
    ))
}

/// `002024` for a `SELECT DISTINCT` sorted by a column that it doesn't select.
fn unlisted_sort_key(text: &str) -> Option<SfError> {
    let rest = text
        .split("For SELECT DISTINCT, ORDER BY expressions ")
        .nth(1)?;
    let key = rest.split(" must appear in select list").next()?;
    let message = format!("SQL compilation error:\n[{key}] is not a valid order by expression");
    Some(SfError::new("002024", "42601", message))
}

/// Maps engine errors to Snowflake's where there is a clear equivalent.
fn engine_error(e: &DataFusionError) -> SfError {
    if let Some(sf) = now::sf_cause(e) {
        let mut sf = sf.clone();
        sf.message = snowmock_sql::without_hidden(&sf.message);
        return sf;
    }
    // Before the text is read: that of a panic can hold values, and can have the words of
    // any other error (#1673). The client gets what `panicked` says of it.
    if let Some(task) = panicked_task(e) {
        tracing::error!("a task of the engine panicked: {task}");
        if task.to_string().contains(OFFSET_OVERFLOW) {
            return byte_funcs::more_than_2_gb("values");
        }
        return SfError::internal("engine job panicked");
    }
    let text = snowmock_sql::without_hidden(&e.to_string());
    if let Some(sf) = cast::error(&text) {
        return sf;
    }
    if is_offset_overflow(e) {
        return byte_funcs::more_than_2_gb("values");
    }
    if let Some(error) = correlated::unknown_qualifier(&text) {
        return error;
    }
    // Unary minus of -2^127, the one `NUMBER` without an opposite (#631).
    if text.contains("Overflow happened on: - -170141183460469231731687303715884105728") {
        return SfError::new(
            "100046",
            "22003",
            "Number out of representable range: type FIXED[SB16](38,0), value 1.70141e+38",
        );
    }
    if let Some(rest) = text.split("No field named ").nth(1) {
        if let Some(error) = snowmock_sql::group_by_error(rest) {
            return error;
        }
        return names::invalid_identifier(&written_name(rest));
    }
    if text.contains("Scalar subquery returned more than one row") {
        return SfError::new(
            "090150",
            "22000",
            "Single-row subquery returns more than one row.",
        );
    }
    if text.contains("Correlated scalar subquery must be aggregated") {
        return SfError::new(
            "002031",
            "42601",
            "SQL compilation error:\nUnsupported subquery type cannot be evaluated at line 0, position 0",
        );
    }
    if let Some(error) = predicate_error(&text) {
        return error;
    }
    if let Some(error) = unlisted_sort_key(&text) {
        return error;
    }
    if let Some(error) = ungrouped::error(&text) {
        return error;
    }
    // A position past what a wildcard stands for.
    if let Some((at, _)) = text
        .split_once("Cannot find column with position ")
        .and_then(|(_, rest)| rest.split_once(" in SELECT clause"))
    {
        return SfError::new(
            "000979",
            "42601",
            format!("SQL compilation error:\n[{at}] is not a valid group by expression"),
        );
    }
    if text.contains("Invalid function") {
        let name = text.split('\'').nth(1).unwrap_or("?");
        return if name.contains('.') {
            names::unknown_in_schema(name)
        } else {
            snowmock_sql::unknown_function(name)
        };
    }
    // The engine runs an async function in a few places only.
    if text.contains("async functions should not be called directly") {
        return SfError::not_supported("SYSTEM$WAIT in this place");
    }
    // `operand_errors` reads the names of the types, `aggregate_errors` the engine's.
    let named = instants::with_names(&text);
    if let Some(error) = operand_errors::error(&named).or_else(|| aggregate_errors::error(&text)) {
        return error;
    }
    SfError::not_supported(format!("this query in the engine ({named})"))
}

/// Converts a result to snowmock values. A column that is a plain table
/// column (same name, same Arrow type) keeps its declared type.
fn result(
    schema: &SchemaRef,
    batches: &[RecordBatch],
    tables: &[TableInput],
    (formats, zone): (&SessionFormats, Tz),
) -> SfResult<QueryResult> {
    let columns = columns(schema, tables)?;
    let mut rows = Vec::new();
    for b in batches {
        let values = b.columns().iter();
        let values: Vec<_> = values
            .map(|column| variant::printed_column(column, formats, zone))
            .collect::<SfResult<_>>()?;
        for i in 0..b.num_rows() {
            rows.push(
                values
                    .iter()
                    .map(|col| value_at(col, i, zone))
                    .collect::<SfResult<Vec<_>>>()?,
            );
        }
    }
    Ok(QueryResult {
        columns,
        rows,
        scan: ScanStats::default(),
    })
}

/// Each result column's name, Snowflake type and nullability. A column passed
/// through from a table keeps its declared type (say `VARCHAR(20)`, which Arrow
/// can't tell apart from other lengths: its field's metadata has it,
/// [`widths::declared`]); a computed one gets the type of its Arrow type. Names are Snowflake's, which may repeat
/// ([`snowmock_sql::column_name`]).
///
/// Nullability is the engine's: table fields carry the declared `NOT NULL`,
/// and the planner derives it through expressions, joins and unions much as
/// Snowflake does. Snowflake reports comparisons, predicates and boolean
/// literals nullable, even `a = 1` over a `NOT NULL` column. A field alone
/// doesn't show which expression made it, so every BOOLEAN result is
/// reported nullable: a `NOT NULL` BOOLEAN column, `NOT` and `AND` over one,
/// and casts to BOOLEAN are nullable here but not on Snowflake.
fn columns(schema: &Schema, tables: &[TableInput]) -> SfResult<Vec<ResultColumn>> {
    schema
        .fields()
        .iter()
        .map(|f| {
            let name = snowmock_sql::column_name(f.name());
            let declared = tables
                .iter()
                .flat_map(|t| &t.columns)
                .filter(|_| !has_width(f.data_type()))
                .find(|c| c.name == name && arrow_type(c.ty).is_ok_and(|a| a == *f.data_type()))
                .map(|c| c.ty);
            let ty = declared.map_or_else(
                || sf_type_of(f.data_type()).map(|t| sized::with_length(now::with_scale(t, f), f)),
                Ok,
            )?;
            Ok(ResultColumn {
                name: name.to_string(),
                nullable: f.is_nullable() || ty == SfType::Boolean,
                ty,
            })
        })
        .collect()
}

/// Whether a type has a length or a scale that rides in its field's metadata. A
/// table's column has it there, so a field without it is a computed one, whose
/// type is not that of a column that happens to have its name.
fn has_width(ty: &DataType) -> bool {
    ty.is_string()
        || ty.is_bytes()
        || timestamp_tz::is_timestamp_tz(ty)
        || matches!(
            ty,
            DataType::Null | DataType::Time32(_) | DataType::Time64(_)
        )
        || instants::is_ntz_or_ltz(ty)
}

/// The Snowflake type of a computed (non-column) result.
fn sf_type_of(t: &DataType) -> SfResult<SfType> {
    Ok(match t {
        DataType::Decimal128(p, s) => SfType::Number {
            precision: *p,
            scale: u8::try_from(*s).unwrap_or(0),
        },
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => SfType::INTEGER,
        DataType::Float32 | DataType::Float64 => SfType::Float,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null => SfType::TEXT,
        DataType::Boolean => SfType::Boolean,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => SfType::Binary {
            length: snowmock_core::types::MAX_BINARY_LENGTH,
        },
        DataType::Date32 => SfType::Date,
        DataType::Time64(_) | DataType::Time32(_) => SfType::Time { scale: 9 },
        ty if instants::is_ntz(ty) => SfType::TimestampNtz { scale: 9 },
        ty if instants::is_ltz(ty) => SfType::TimestampLtz { scale: 9 },
        t if timestamp_tz::is_timestamp_tz(t) => SfType::TimestampTz { scale: 9 },
        t if uuid_type::is_uuid(t) => SfType::Uuid,
        t if variant::Kind::of(t).is_some() => {
            variant::Kind::of(t).map_or(SfType::Variant, variant::Kind::sf_type)
        }
        other => {
            return Err(SfError::not_supported(format!("result type {other}")));
        }
    })
}

fn nanos(unit: TimeUnit, v: i64) -> i128 {
    let v = i128::from(v);
    match unit {
        TimeUnit::Second => v * 1_000_000_000,
        TimeUnit::Millisecond => v * 1_000_000,
        TimeUnit::Microsecond => v * 1_000,
        TimeUnit::Nanosecond => v,
    }
}

/// One cell as a snowmock value, for a session with the time zone `zone`.
fn value_at(col: &ArrayRef, i: usize, zone: Tz) -> SfResult<Value> {
    if col.is_null(i) {
        return Ok(Value::Null);
    }
    let int = |v: i128| Value::Number {
        unscaled: v,
        scale: 0,
    };
    match Stamp::of(col.data_type()) {
        Some(Stamp::Tz) => {
            let value = instants::zoned_value(col, i).map_err(|e| engine_error(&e))?;
            return Ok(
                value.map_or(Value::Null, |(nanos, offset_minutes)| Value::TimestampTz {
                    nanos,
                    offset_minutes,
                }),
            );
        }
        Some(stamp) => {
            let value = instants::value(col, i).map_err(|e| engine_error(&e))?;
            let made = if stamp == Stamp::Ltz {
                Value::TimestampLtz
            } else {
                Value::TimestampNtz
            };
            return Ok(value.map_or(Value::Null, made));
        }
        None => {}
    }
    Ok(match col.data_type() {
        DataType::Decimal128(_, s) => Value::Number {
            unscaled: col.as_primitive::<Decimal128Type>().value(i),
            scale: u8::try_from(*s).unwrap_or(0),
        },
        DataType::Int8 => int(col.as_primitive::<Int8Type>().value(i).into()),
        DataType::Int16 => int(col.as_primitive::<Int16Type>().value(i).into()),
        DataType::Int32 => int(col.as_primitive::<Int32Type>().value(i).into()),
        DataType::Int64 => int(col.as_primitive::<Int64Type>().value(i).into()),
        DataType::UInt8 => int(col.as_primitive::<UInt8Type>().value(i).into()),
        DataType::UInt16 => int(col.as_primitive::<UInt16Type>().value(i).into()),
        DataType::UInt32 => int(col.as_primitive::<UInt32Type>().value(i).into()),
        DataType::UInt64 => int(col.as_primitive::<UInt64Type>().value(i).into()),
        DataType::Float32 => Value::Float(col.as_primitive::<Float32Type>().value(i).into()),
        DataType::Float64 => Value::Float(col.as_primitive::<Float64Type>().value(i)),
        DataType::Utf8 => Value::text(col.as_string::<i32>().value(i)),
        DataType::LargeUtf8 => Value::text(col.as_string::<i64>().value(i)),
        DataType::Utf8View => Value::text(col.as_string_view().value(i)),
        DataType::Boolean => Value::Boolean(col.as_boolean().value(i)),
        DataType::Binary => Value::Binary(col.as_binary::<i32>().value(i).to_vec()),
        DataType::Date32 => Value::Date(col.as_primitive::<Date32Type>().value(i)),
        DataType::Time64(TimeUnit::Nanosecond) => {
            Value::Time(col.as_primitive::<Time64NanosecondType>().value(i))
        }
        // One of the engine's own; snowmock's are read above.
        DataType::Timestamp(unit, tz) => {
            let raw = match unit {
                TimeUnit::Second => col.as_primitive::<TimestampSecondType>().value(i),
                TimeUnit::Millisecond => col.as_primitive::<TimestampMillisecondType>().value(i),
                TimeUnit::Microsecond => col.as_primitive::<TimestampMicrosecondType>().value(i),
                TimeUnit::Nanosecond => col.as_primitive::<TimestampNanosecondType>().value(i),
            };
            let n = nanos(*unit, raw);
            if tz.is_some() {
                Value::TimestampLtz(n)
            } else {
                Value::TimestampNtz(n)
            }
        }
        DataType::Null => Value::Null,
        t if uuid_type::is_uuid(t) => uuid_type::text_at(col, i).map_or(Value::Null, Value::Text),
        t if variant::Kind::of(t).is_some() => {
            variant::display_at(col, i, Some(zone))?.map_or(Value::Null, Value::Text)
        }
        other => return Err(SfError::not_supported(format!("result type {other}"))),
    })
}

/// Casts the source columns into a batch shaped like `target`.
fn shape(
    target: &Target,
    positions: &[usize],
    source: &RecordBatch,
    storing: &Storing,
) -> SfResult<RecordBatch> {
    let schema = file_schema(&target.columns)?;
    let rows = source.num_rows();
    let mut columns: Vec<ArrayRef> = schema
        .fields()
        .iter()
        .map(|f| new_null_array(f.data_type(), rows))
        .collect();
    for (src_idx, &dst_idx) in positions.iter().enumerate() {
        let to = schema.field(dst_idx).data_type();
        let from = (source.schema_ref().field(src_idx), source.column(src_idx));
        let constant = target.constants.contains(&src_idx);
        columns[dst_idx] = target.stored(dst_idx, to, from, constant, storing)?;
    }
    target.check_not_null(&columns)?;
    RecordBatch::try_new(schema, columns).map_err(|e| SfError::internal(format!("batch: {e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A statement at the epoch, in UTC and with the default formats.
    pub(crate) fn utc() -> StatementTime {
        StatementTime::from(Timestamp::from_micros(0))
    }

    pub(crate) fn empty_context() -> SessionContext {
        context(
            &PartitionStore::in_memory(),
            &[],
            &Arc::new(ScanCounter::default()),
            &StatementTime::from(T0),
        )
        .unwrap()
    }

    /// The functions that read text come only after the engine has optimized
    /// the statement, and a correlated cast is computed below the aggregate.
    #[tokio::test]
    async fn a_text_cast_in_a_correlated_filter_becomes_a_group_key() {
        let ctx = empty_context();
        let sql = "select (select count(*) from (values ('2024-05-18')) y(s) \
                   where y.s::date in (x.d)) from (select current_date d) x";
        let plan = plan(&ctx, sql, &crate::tests::utc(), &[]).await.unwrap();
        let plan = plan
            .into_optimized_plan()
            .unwrap()
            .display_indent()
            .to_string();
        assert!(plan.contains("Left Join"), "{plan}");
        assert!(
            plan.contains("snowmock_correlated_key(CAST(y.s AS Date32)) AS __snowmock_key_"),
            "{plan}"
        );
        assert!(!plan.contains("snowmock_zulu"), "{plan}");
        assert!(!plan.contains("Subquery:"), "{plan}");
    }

    /// The outer condition holds for the computed key too, and the engine may
    /// test it there, but not in the filter that guards the conversion.
    #[tokio::test]
    async fn an_outer_condition_stays_above_a_computed_key() {
        let ctx = empty_context();
        let sql = "select x.id from (select id, d::date d from \
                   (values (1, '2024-05-18'), (2, '2024-05-17')) v(id, d)) x where x.d >= '2024-05-01' and \
                   (select count(*) from (values ('d', '2024-05-18'), ('x', 'abc')) y(k, s) \
                    where y.k = 'd' and y.s::date = x.d) > 0";
        let plan = plan(&ctx, sql, &crate::tests::utc(), &[]).await.unwrap();
        let logical = plan.clone().into_optimized_plan().unwrap();
        let logical = logical.display_indent().to_string();
        let physical = plan.create_physical_plan().await.unwrap();
        let physical = datafusion::physical_plan::displayable(physical.as_ref())
            .indent(false)
            .to_string();
        for (plan, above, guard) in [
            (
                logical,
                "Filter: __snowmock_key_",
                "Filter: column1 = Utf8(\"d\")\n",
            ),
            (
                physical,
                "FilterExec: __snowmock_key_",
                "FilterExec: column1@0 = d, projection",
            ),
        ] {
            assert!(plan.contains(above) && plan.contains(guard), "{plan}");
        }
    }

    /// A statement whose correlated filters are right as the engine handles
    /// them keeps the engine's plan.
    #[tokio::test]
    async fn other_correlated_filters_keep_the_engine_s_plan() {
        let y = "(values (1, '2024-05-18', cast(1.5 as decimal(4,1)))) y(id, s, m)";
        let x = "(select cast('2024-05-18' as date) d, 1 id, cast(2.25 as decimal(6,2)) m) x";
        for sql in [
            format!("select (select count(*) from {y} where y.id = x.id) from {x}"),
            format!("select (select max(y.id) from {y} where y.m = x.m) from {x}"),
            format!("select 1 from {x} where exists (select 1 from {y} where y.s::date = x.d)"),
            format!("select 1 from {x} where x.id in (select y.id from {y} where y.s::date = x.d)"),
            format!("select count(*) from {y}, {x} where y.s::date = x.d"),
        ] {
            let ctx = empty_context();
            let (state, plan) = plan(&ctx, &sql, &crate::tests::utc(), &[])
                .await
                .unwrap()
                .into_parts();
            let ours = state.optimize(&plan).unwrap().display_indent().to_string();
            let ctx = empty_context();
            let state = SessionStateBuilder::new_from_existing(ctx.state())
                .with_optimizer_rules(datafusion::optimizer::Optimizer::new().rules)
                .build();
            let engine = state.optimize(&plan).unwrap().display_indent().to_string();
            assert_eq!(ours, engine, "{sql}");
        }
    }

    /// This one ends only after it was called long.
    #[test]
    fn a_long_evaluation_says_so() {
        let engine = Engine::new(PartitionStore::in_memory());
        let runtime = engine.runtime().unwrap();
        // Has no sender, as for a job that has begun.
        let begun = mpsc::channel().1;
        let (said, heard) = tokio::sync::oneshot::channel();
        let job = async {
            heard
                .await
                .map_err(|_| SfError::internal("not called long"))
        };
        assert_eq!(wait(&runtime, job, &begun, || said.send(7).unwrap()), Ok(7));
        let panics = async { panic!("a job") };
        let result: SfResult<()> = wait(&runtime, panics, &begun, || ());
        assert_eq!(result.unwrap_err().code, "SNOWMOCK-0500");

        // Planning doesn't count, nor does the time before it.
        let slow = async {
            std::thread::sleep(LONG_AFTER * 2);
            Ok(())
        };
        let planning = Planning {
            stack: 0,
            apart: false,
            if_long: || panic!("only the planning was long"),
        };
        let evaluate = |()| std::future::ready(Ok(1));
        assert_eq!(engine.run(planning, slow, evaluate), Ok(1));
    }

    /// What a plan takes isn't known before, so their number is what bounds the memory.
    #[test]
    fn two_statements_are_planned_at_once_except_on_threads_of_their_own() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let engine = Engine::new(PartitionStore::in_memory());
        let count = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        std::thread::scope(|scope| {
            for _ in 0..20 {
                scope.spawn(|| {
                    let count = Arc::clone(&count);
                    let plan = async move {
                        let now = count.0.fetch_add(1, Ordering::SeqCst) + 1;
                        count.1.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(5));
                        count.0.fetch_sub(1, Ordering::SeqCst);
                        Ok(std::thread::current().id())
                    };
                    let evaluate = |thread| std::future::ready(Ok(thread));
                    let planned = engine.run(Planning::ordinary(0), plan, evaluate).unwrap();
                    assert_ne!(planned, std::thread::current().id());
                });
            }
        });
        assert_eq!(count.1.load(Ordering::SeqCst), 2);
        // One that is planned apart stays on its thread if that was made for it.
        let thread = || async { Ok(std::thread::current().id()) };
        let evaluate = |thread| std::future::ready(Ok(thread));
        let planned_here = || {
            let planning = Planning {
                stack: 0,
                apart: true,
                if_long: || (),
            };
            engine.run(planning, thread(), evaluate).unwrap() == std::thread::current().id()
        };
        assert!(stack::on_own_stack(0, planned_here).unwrap());
        // This one has the stack, as a server's threads do.
        stack::this_is_ordinary();
        assert!(!planned_here());
        // One that needs a larger stack than the engine's threads have isn't planned there.
        let name = || async { Ok(std::thread::current().name().map(str::to_string)) };
        let evaluate = |name| std::future::ready(Ok(name));
        for (stack, thread) in [
            (stack::WORKER, "snowmock-exec"),
            (stack::STATEMENT, "snowmock-statement"),
        ] {
            let planned = engine.run(Planning::ordinary(stack), name(), evaluate);
            assert_eq!(planned.unwrap().as_deref(), Some(thread));
        }
    }

    #[test]
    fn abs_sign_ceil_floor_types_follow_snowflake() {
        // Recorded on Snowflake (#239). A fraction under one is cast the way
        // the SQL rewrite writes it, as `0.5` alone is an engine `(1,1)`.
        let engine = Engine::new(PartitionStore::in_memory());
        let half = "cast(0.5 as decimal(2,1))";
        let cases = [
            (format!("abs({half})"), "NUMBER(3,1)"),
            (format!("abs(-{half})"), "NUMBER(3,1)"),
            ("abs(12.5)".to_string(), "NUMBER(3,1)"),
            ("abs(5)".to_string(), "NUMBER(2,0)"),
            ("abs(-5)".to_string(), "NUMBER(2,0)"),
            ("abs(55)".to_string(), "NUMBER(2,0)"),
            ("abs(1.5)".to_string(), "NUMBER(3,1)"),
            (
                "abs(cast(5 as decimal(38,37)))".to_string(),
                "NUMBER(38,37)",
            ),
            ("abs(cast(7 as decimal(3,2)))".to_string(), "NUMBER(4,2)"),
            ("abs(cast(7 as decimal(38,0)))".to_string(), "NUMBER(38,0)"),
            ("abs(1.5e0)".to_string(), "NUMBER(3,1)"),
            ("abs(cast(1.5 as double))".to_string(), "FLOAT"),
            ("abs(null)".to_string(), "NUMBER(2,0)"),
            (format!("snowmock_plus({half})"), "NUMBER(3,1)"),
            ("snowmock_plus(5)".to_string(), "NUMBER(2,0)"),
            ("snowmock_plus(1.5)".to_string(), "NUMBER(3,1)"),
            ("snowmock_plus(cast(1.5 as double))".to_string(), "FLOAT"),
            ("snowmock_plus('3')".to_string(), "FLOAT"),
            (format!("sign({half})"), "NUMBER(2,0)"),
            ("sign(5)".to_string(), "NUMBER(2,0)"),
            ("sign(-12345)".to_string(), "NUMBER(2,0)"),
            ("sign(cast(7 as decimal(38,10)))".to_string(), "NUMBER(2,0)"),
            ("sign(cast(1.5 as double))".to_string(), "FLOAT"),
            ("sign('2')".to_string(), "FLOAT"),
            ("sign(null)".to_string(), "NUMBER(2,0)"),
            (format!("snowmock_ceil({half})"), "NUMBER(3,0)"),
            (format!("snowmock_floor({half})"), "NUMBER(3,0)"),
            ("snowmock_ceil(1.55)".to_string(), "NUMBER(4,0)"),
            ("snowmock_floor(-1.55)".to_string(), "NUMBER(4,0)"),
            ("snowmock_ceil(5)".to_string(), "NUMBER(1,0)"),
            ("snowmock_floor(25)".to_string(), "NUMBER(2,0)"),
            (
                "snowmock_ceil(cast(7 as decimal(10,3)))".to_string(),
                "NUMBER(11,0)",
            ),
            (
                "snowmock_floor(cast(7 as decimal(38,10)))".to_string(),
                "NUMBER(38,0)",
            ),
            ("snowmock_ceil(cast(1.5 as double))".to_string(), "FLOAT"),
            ("snowmock_ceil(null)".to_string(), "NUMBER(18,0)"),
            ("snowmock_floor(null)".to_string(), "NUMBER(18,0)"),
        ];
        for (expr, want) in cases {
            let cols = engine
                .describe(&format!("select {expr}"), vec![], T0)
                .unwrap();
            assert_eq!(cols[0].ty.to_string(), want, "select {expr}");
        }
    }

    /// Arithmetic over a string column or expression, recorded on Snowflake
    /// 2026-12-20 (#257): a string beside a number is `NUMBER(18,5)`, a
    /// string beside a string or a `FLOAT` gives a `FLOAT`.
    #[test]
    fn arithmetic_over_string_columns_follows_snowflake() {
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (select '1.5' s, '4' t, '7' u, cast(2 as decimal(1,0)) n, cast(2.5 as decimal(5,2)) d, \
                    cast(1.5 as double) f, cast(null as varchar) nv)";
        let cases = [
            ("s + 1", "NUMBER(19,5)"),
            ("1 + s", "NUMBER(19,5)"),
            ("s + n", "NUMBER(19,5)"),
            ("s + d", "NUMBER(19,5)"),
            ("s + 1.25", "NUMBER(19,5)"),
            ("s * 2", "NUMBER(19,5)"),
            ("s / 2", "NUMBER(24,11)"),
            ("2 / t", "NUMBER(12,6)"),
            ("u % 4", "NUMBER(18,5)"),
            ("s + f", "FLOAT"),
            ("s + t", "FLOAT"),
            ("s - t", "FLOAT"),
            ("s * t", "FLOAT"),
            ("s / t", "FLOAT"),
            ("s % t", "FLOAT"),
            ("s + nv", "FLOAT"),
        ];
        for (expr, want) in cases {
            let cols = engine
                .describe(&format!("select {expr} {from}"), vec![], T0)
                .unwrap();
            assert_eq!(cols[0].ty.to_string(), want, "select {expr}");
        }
        let res = engine
            .query(
                &format!("select s + 1, s / 2, s + t, s * t, s % t, u % 4, s + nv {from}"),
                vec![],
                T0,
            )
            .unwrap();
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            res.rows[0],
            vec![
                n(250_000, 5),
                n(75_000_000_000, 11),
                Value::Float(5.5),
                Value::Float(6.0),
                Value::Float(1.5),
                n(300_000, 5),
                Value::Null,
            ]
        );
        let err = engine
            .query("select s + 1 from (select 'abc' s)", vec![], T0)
            .unwrap_err();
        assert_eq!(err.code, "100038", "{err:?}");
    }

    /// Unary minus over a string column or expression is a `FLOAT`, recorded
    /// on Snowflake 2026-12-20 (#268). The SQL layer writes `-x` as
    /// `snowmock_neg(x)` for anything that isn't a literal.
    #[test]
    fn unary_minus_over_a_string_is_float() {
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (select '1.5' s, cast(2.5 as decimal(5,2)) d, cast(null as varchar) nv)";
        for (expr, want) in [
            ("snowmock_neg(s)", "FLOAT"),
            ("snowmock_neg(nv)", "FLOAT"),
            ("snowmock_neg(d)", "NUMBER(5,2)"),
            ("snowmock_neg(cast(1.5 as double))", "FLOAT"),
        ] {
            let cols = engine
                .describe(&format!("select {expr} {from}"), vec![], T0)
                .unwrap();
            assert_eq!(cols[0].ty.to_string(), want, "select {expr}");
        }
        let res = engine
            .query(
                &format!("select snowmock_neg(s), snowmock_neg(nv), snowmock_neg(d) {from}"),
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(
            res.rows[0],
            vec![
                Value::Float(-1.5),
                Value::Null,
                Value::Number {
                    unscaled: -250,
                    scale: 2
                }
            ]
        );
        let err = engine
            .query("select snowmock_neg(s) from (select 'abc' s)", vec![], T0)
            .unwrap_err();
        assert_eq!(err.code, "100038", "{err:?}");
    }

    /// `ABS`, `CEIL` and `FLOOR` over a string are a `FLOAT`, recorded on
    /// Snowflake 2026-12-20 (#243).
    #[test]
    fn abs_ceil_floor_over_a_string_are_float() {
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (select '-2.25' s)";
        for f in ["abs", "snowmock_ceil", "snowmock_floor"] {
            for arg in ["s", "'-2.25'", "s || ''", "null::varchar"] {
                let cols = engine
                    .describe(&format!("select {f}({arg}) {from}"), vec![], T0)
                    .unwrap();
                assert_eq!(cols[0].ty.to_string(), "FLOAT", "{f}({arg})");
            }
        }
        let res = engine
            .query(
                &format!(
                    "select abs(s), snowmock_ceil(s), snowmock_floor(s), abs('-3'), \
                     snowmock_ceil('1.5'), snowmock_floor('-1.5'), abs('1e2'), \
                     abs(null::varchar) {from}"
                ),
                vec![],
                T0,
            )
            .unwrap();
        let f = Value::Float;
        assert_eq!(
            res.rows[0],
            vec![
                f(2.25),
                f(-2.0),
                f(-3.0),
                f(3.0),
                f(2.0),
                f(-2.0),
                f(100.0),
                Value::Null
            ]
        );
        let err = engine.query("select abs('abc')", vec![], T0).unwrap_err();
        assert_eq!(err.code, "100038", "{err:?}");
    }

    #[test]
    fn ceil_floor_of_a_string_or_float_with_a_scale_follow_snowflake() {
        // Recorded on Snowflake 2026-12-21 (#264, #274): with a scale (not a
        // string or NULL) a string is a NUMBER typed as ROUND types it (a column is read as
        // NUMBER(18,5), a literal by its digits), and a FLOAT stays a FLOAT.
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (select '155.55' s, cast(155.55 as double) f, cast(1 as int) k)";
        for (expr, want) in [
            ("snowmock_ceil('155.5', -1)", "NUMBER(19,0)"),
            ("snowmock_ceil('155.55', -1)", "NUMBER(19,0)"),
            ("snowmock_ceil('155.5', 1)", "NUMBER(18,1)"),
            ("snowmock_ceil('155.5', 0)", "NUMBER(19,0)"),
            ("snowmock_floor('155.5', k)", "NUMBER(38,1)"),
            ("snowmock_ceil(s, -1)", "NUMBER(19,0)"),
            ("snowmock_ceil(s, 1)", "NUMBER(19,1)"),
            ("snowmock_ceil(s, k)", "NUMBER(38,5)"),
            ("snowmock_floor(s, cast(1 as int))", "NUMBER(38,5)"),
            ("snowmock_ceil(f, k)", "FLOAT"),
            ("snowmock_floor(f, cast(-1 as int))", "FLOAT"),
        ] {
            let cols = engine
                .describe(&format!("select {expr} {from}"), vec![], T0)
                .unwrap();
            assert_eq!(cols[0].ty.to_string(), want, "select {expr}");
        }
        let res = engine
            .query(
                &format!(
                    "select snowmock_ceil('155.5', -1), snowmock_floor('155.55', 1), \
                     snowmock_ceil(s, k), snowmock_floor(s, k), snowmock_ceil(s, -2), \
                     snowmock_ceil(f, k), snowmock_floor(f, k), snowmock_ceil(f, -k - 1), \
                     snowmock_floor(f, k - 2) {from}"
                ),
                vec![],
                T0,
            )
            .unwrap();
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            res.rows[0],
            vec![
                n(160, 0),
                n(1555, 1),
                n(15_560_000, 5),
                n(15_550_000, 5),
                n(200, 0),
                Value::Float(155.6),
                Value::Float(155.5),
                Value::Float(200.0),
                Value::Float(150.0),
            ]
        );
        // A NULL scale column gives NULL for a string and for a FLOAT.
        let res = engine
            .query(
                "select snowmock_ceil(s, k), snowmock_ceil(f, k) \
                 from (select '1.5' s, cast(1.5 as double) f, cast(null as int) k)",
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(res.rows[0], vec![Value::Null, Value::Null]);
        // A string that is not a number fails as it does without a scale.
        let err = engine
            .query("select snowmock_ceil('abc', 1)", vec![], T0)
            .unwrap_err();
        assert_eq!(err.code, "100038", "{err:?}");
    }

    #[test]
    fn ceil_floor_with_a_fractional_or_null_scale_follow_snowflake() {
        // Recorded on Snowflake 2026-12-21 (#278): a fractional scale of a
        // NUMBER or a string is rounded half away from zero (`1.5` is 2), a
        // FLOAT scale (or a FLOAT input) is a real exponent (`ceil(1.55, 1.5ecast(0 as double))`
        // is 50 / 10^1.5), a NULL scale gives NULL typed as the input.
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (select '1.5' s, '-1' m, cast(1.55 as double) f, cast(null as int) n)";
        for (expr, want) in [
            ("snowmock_ceil(1.55, 1.5)", "NUMBER(18,2)"),
            ("snowmock_ceil(155.55, -1.5)", "NUMBER(18,2)"),
            ("snowmock_ceil(1.55, '1')", "NUMBER(18,2)"),
            ("snowmock_ceil(1.55, s)", "NUMBER(18,2)"),
            ("snowmock_ceil(5, 1.5)", "NUMBER(18,0)"),
            ("snowmock_ceil(1.55, null)", "NUMBER(18,2)"),
            ("snowmock_ceil(5, null)", "NUMBER(18,0)"),
            ("snowmock_ceil(1.55, n)", "NUMBER(18,2)"),
            ("snowmock_ceil(1.55, cast(null as double))", "FLOAT"),
            ("snowmock_ceil(f, null)", "FLOAT"),
            ("snowmock_ceil(f, 1.5)", "FLOAT"),
            ("snowmock_ceil(f, '1.5')", "FLOAT"),
            ("snowmock_ceil(1.55, cast(1.5 as double))", "FLOAT"),
            ("snowmock_ceil(1.55, cast(1 as double))", "FLOAT"),
            ("snowmock_ceil(5, cast(1.5 as double))", "FLOAT"),
            ("snowmock_ceil('1.55', null)", "FLOAT"),
            ("snowmock_ceil('1.55', cast(1.5 as double))", "FLOAT"),
            ("snowmock_ceil('1.55', '1.5')", "FLOAT"),
            ("snowmock_ceil(s, s)", "FLOAT"),
            ("snowmock_ceil(cast(null as varchar), 1)", "NUMBER(18,0)"),
        ] {
            let cols = engine
                .describe(&format!("select {expr} {from}"), vec![], T0)
                .unwrap();
            assert_eq!(cols[0].ty.to_string(), want, "select {expr}");
        }
    }

    #[test]
    fn ceil_floor_with_a_fractional_or_null_scale_values() {
        // Recorded on Snowflake 2026-12-21 (#278).
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (select '1.5' s, '-1' m, cast(1.55 as double) f, cast(null as int) n)";
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        let res = engine
            .query(
                &format!(
                    "select snowmock_ceil(1.55, 1.5), snowmock_ceil(1.55, 1.4), \
                     snowmock_ceil(1.55, 0.5), snowmock_ceil(1.55, 0.4), \
                     snowmock_ceil(1.55, -0.5), snowmock_ceil(1.55, -1.5), \
                     snowmock_floor(155.55, -1.5), snowmock_floor(155.55, -0.5), \
                     snowmock_ceil(1.55, '1'), snowmock_ceil(1.55, s), \
                     snowmock_ceil(155.55, m), snowmock_floor(1.55, 1.5), \
                     snowmock_ceil(5, 1.5) {from}"
                ),
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(
            res.rows[0],
            vec![
                n(155, 2),
                n(160, 2),
                n(160, 2),
                n(200, 2),
                n(1000, 2),
                n(10_000, 2),
                n(10_000, 2),
                n(15_000, 2),
                n(160, 2),
                n(155, 2),
                n(16_000, 2),
                n(155, 2),
                n(5, 0),
            ]
        );
        // NULL gives NULL; a string that is not a number fails 100038.
        let res = engine
            .query(
                &format!(
                    "select snowmock_ceil(1.55, null), snowmock_ceil(f, null), \
                     snowmock_ceil('1.55', null), snowmock_ceil(1.55, n), \
                     snowmock_ceil(cast(null as varchar), 1) {from}"
                ),
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(res.rows[0], vec![Value::Null; 5]);
        let err = engine
            .query("select snowmock_ceil(1.55, 'x')", vec![], T0)
            .unwrap_err();
        assert_eq!(err.code, "100038", "{err:?}");
        // A FLOAT, or a FLOAT scale, takes the scale as a real exponent.
        let res = engine
            .query(
                &format!(
                    "select snowmock_ceil(1.55, cast(1.5 as double)), snowmock_ceil(f, 1.4), \
                     snowmock_ceil(cast(155.55 as double), -1.5), snowmock_floor(cast(155.55 as double), -1.5), \
                     snowmock_ceil(1.55, cast(1 as double)), snowmock_ceil(5, cast(1.5 as double)), \
                     snowmock_ceil('1.55', '1.5'), snowmock_floor(f, '1.5') {from}"
                ),
                vec![],
                T0,
            )
            .unwrap();
        let want = [
            1.581_138_830_084_189_8,
            1.552_617_965_158_639_6,
            158.113_883_008_418_98,
            126.491_106_406_735_18,
            1.6,
            5.028_021_479_667_723,
            1.581_138_830_084_189_8,
            1.549_516_053_482_505_9,
        ];
        for (got, want) in res.rows[0].iter().zip(want) {
            let Value::Float(got) = got else {
                panic!("not a float: {got:?}")
            };
            assert!((got - want).abs() < 1e-12 * want.abs(), "{got} != {want}");
        }
    }

    #[test]
    fn ceil_floor_with_a_scale_from_a_column_are_exact() {
        // Recorded on Snowflake 2026-12-21 (#278): no double is involved in the
        // unit of the place or in cutting a NUMBER of many digits.
        let engine = Engine::new(PartitionStore::in_memory());
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        let res = engine
            .query(
                "select \
                 snowmock_ceil(cast(123456789012345678901234567.55 as decimal(38,2)), k), \
                 snowmock_floor(cast(-123456789012345678901234567.55 as decimal(38,2)), k), \
                 snowmock_ceil(cast(0.1234567890123456789012345678901234567 as decimal(38,37)), \
                               cast(30 as int)), \
                 snowmock_ceil(cast(0.0000000000000000000000012 as decimal(38,30)), \
                               cast(25 as int)), \
                 snowmock_ceil(cast(0.0000000000000000000000012 as decimal(38,30)), \
                               cast(24 as int)), \
                 snowmock_ceil(cast(55 as decimal(38,0)), cast(-37 as int)), \
                 snowmock_floor(cast(55 as decimal(38,0)), cast(-38 as int)) \
                 from (select cast(1 as int) k)",
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(
            res.rows[0],
            vec![
                n(12_345_678_901_234_567_890_123_456_760, 2),
                n(-12_345_678_901_234_567_890_123_456_760, 2),
                n(1_234_567_890_123_456_789_012_345_678_910_000_000, 37),
                n(1_200_000, 30),
                n(2_000_000, 30),
                n(10_i128.pow(37), 0),
                n(0, 0),
            ]
        );
        // A negative value with a fraction scale.
        let res = engine
            .query(
                "select snowmock_floor(-1.55, 0.5), snowmock_ceil(-1.55, 0.5)",
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(res.rows[0], vec![n(-160, 2), n(-150, 2)]);
    }

    #[test]
    fn ceil_floor_a_place_far_below_the_digits() {
        let engine = Engine::new(PartitionStore::in_memory());
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        // A place past the type's digits fails as it does on Snowflake
        // (recorded 2026-12-21, #280): a unit of exactly the digits is
        // `100046`, one more zero is `100050` (a place from a cast), and a
        // literal place below -38 does not compile (`001040`).
        for (q, code) in [
            ("snowmock_ceil(cast(55 as decimal(38,0)), -38)", "100046"),
            (
                "snowmock_ceil(cast(55 as decimal(38,0)), cast(-38 as int))",
                "100046",
            ),
            ("snowmock_floor(cast(-55 as decimal(38,0)), -38)", "100046"),
            (
                "snowmock_ceil(cast(55 as decimal(38,0)), cast(-39 as int))",
                "100050",
            ),
            (
                "snowmock_floor(cast(55 as decimal(38,0)), cast(-39 as int))",
                "100050",
            ),
            (
                "snowmock_ceil(cast(0 as decimal(38,0)), cast(-39 as int))",
                "100050",
            ),
            ("snowmock_ceil(5.5, cast(-38 as int))", "100050"),
            ("snowmock_ceil(5.5, -38)", "100050"),
            ("snowmock_ceil(5.5, cast(-99 as int))", "100050"),
            (
                "snowmock_ceil(cast(55 as decimal(5,0)), cast(-19 as int))",
                "100050",
            ),
            (
                "snowmock_ceil(cast(55 as decimal(5,0)), cast(-18 as int))",
                "100046",
            ),
            ("snowmock_ceil(cast(55 as decimal(38,0)), -38.5)", "100050"),
            ("snowmock_ceil(cast(55 as decimal(38,0)), -39)", "001040"),
            ("snowmock_floor(5.5, -40)", "001040"),
            ("snowmock_ceil(null, -40)", "001040"),
            ("snowmock_ceil('5.5', -40)", "001040"),
        ] {
            let err = engine
                .query(&format!("select {q}"), vec![], T0)
                .unwrap_err();
            assert_eq!(err.code, code, "{q}: {err:?}");
        }
        // Not a failure: the unit is one more than the digits, but the result
        // is 0 (a floor of a positive value), or the place is above the
        // scale.
        let res = engine
            .query(
                "select snowmock_floor(cast(55 as decimal(38,0)), -38), \
                 snowmock_ceil(cast(0 as decimal(38,0)), -38), \
                 snowmock_ceil(cast(55 as decimal(5,0)), cast(-17 as int)), \
                 snowmock_ceil(5.5, cast(99 as int))",
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(
            res.rows[0],
            vec![n(0, 0), n(0, 0), n(10_i128.pow(17), 0), n(55, 1)]
        );
        // A FLOAT takes any literal place, and a NULL value or place is NULL.
        engine
            .query("select snowmock_ceil(cast(5.5 as double), -40)", vec![], T0)
            .unwrap();
        let res = engine
            .query(
                "select snowmock_ceil(cast(null as decimal(38,0)), cast(-39 as int)), \
                 snowmock_ceil(cast(55 as decimal(38,0)), cast(null as int))",
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(res.rows[0], vec![Value::Null, Value::Null]);
    }

    /// Recorded on Snowflake 2026-12-28 (#631): a shift can give -2^127, whose
    /// absolute value no `NUMBER` holds.
    #[test]
    fn abs_of_the_smallest_number_is_out_of_range() {
        let engine = Engine::new(PartitionStore::in_memory());
        let min = "bitshiftleft(1, 127)";
        for sql in [
            format!("select abs({min})"),
            format!("select abs(x) from (select {min} as x)"),
        ] {
            let error = engine.query(&sql, vec![], T0).unwrap_err().to_string();
            assert!(
                error.contains("100046") && error.contains("value 1.70141e+38"),
                "{sql}: {error}"
            );
        }
        // Unary minus of a column, which the engine negates itself.
        let sql = format!("select snowmock_neg(x) from (select {min} as x)");
        let error = engine.query(&sql, vec![], T0).unwrap_err().to_string();
        assert!(error.contains("100046"), "{error}");
        let sql = "select abs(bitshiftleft(1, 126))";
        let row = &engine.query(sql, vec![], T0).unwrap().rows[0];
        let unscaled = 1 << 126;
        assert_eq!(row, &vec![Value::Number { unscaled, scale: 0 }]);
    }

    #[test]
    fn abs_sign_ceil_floor_values() {
        let engine = Engine::new(PartitionStore::in_memory());
        let res = engine
            .query(
                "select abs(-12.5), abs(-5), snowmock_plus(-5), sign(-2.5), sign(0), sign(7), \
                 sign(null), snowmock_ceil(1.55), snowmock_ceil(-1.55), snowmock_floor(1.55), snowmock_floor(-1.55), snowmock_ceil(99.5), \
                 snowmock_floor(-99.5), sign(cast(-3.5 as double)), snowmock_ceil(7), snowmock_floor(-7)",
                vec![],
                T0,
            )
            .unwrap();
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            res.rows[0],
            vec![
                n(125, 1),
                n(5, 0),
                n(-5, 0),
                n(-1, 0),
                n(0, 0),
                n(1, 0),
                Value::Null,
                n(2, 0),
                n(-1, 0),
                n(1, 0),
                n(-2, 0),
                n(100, 0),
                n(-100, 0),
                Value::Float(-1.0),
                n(7, 0),
                n(-7, 0),
            ]
        );
    }

    #[test]
    fn ceil_floor_with_a_scale_types_follow_snowflake() {
        // Same rule as ROUND, recorded on Snowflake 2026-12-19 (#243).
        let engine = Engine::new(PartitionStore::in_memory());
        let x = "cast(12.34 as decimal(5,2))";
        let cases = [
            (format!("snowmock_ceil({x}, 1)"), "NUMBER(6,1)"),
            (format!("snowmock_floor({x}, 1)"), "NUMBER(6,1)"),
            (format!("snowmock_ceil({x}, 0)"), "NUMBER(6,0)"),
            (format!("snowmock_ceil({x}, 2)"), "NUMBER(5,2)"),
            (format!("snowmock_floor({x}, 7)"), "NUMBER(5,2)"),
            ("snowmock_ceil(5, 1)".to_string(), "NUMBER(1,0)"),
            ("snowmock_ceil(cast(1.5 as double), 1)".to_string(), "FLOAT"),
        ];
        for (expr, want) in cases {
            let cols = engine
                .describe(&format!("select {expr}"), vec![], T0)
                .unwrap();
            assert_eq!(cols[0].ty.to_string(), want, "select {expr}");
        }
    }

    #[test]
    fn ceil_floor_with_a_scale_values() {
        let engine = Engine::new(PartitionStore::in_memory());
        let res = engine
            .query(
                "select snowmock_ceil(1.234, 1), snowmock_ceil(-1.234, 1), snowmock_floor(1.234, 1), snowmock_floor(-1.234, 1), \
                 snowmock_ceil(1.200, 1), snowmock_floor(-1.200, 1), snowmock_ceil(99.99, 1), snowmock_floor(-99.99, 0), \
                 snowmock_ceil(1.234, 3), snowmock_ceil(cast(1.234 as double), 1), snowmock_floor(cast(-1.234 as double), 2), \
                 snowmock_ceil(null, 1)",
                vec![],
                T0,
            )
            .unwrap();
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            res.rows[0],
            vec![
                n(13, 1),
                n(-12, 1),
                n(12, 1),
                n(-13, 1),
                n(12, 1),
                n(-12, 1),
                n(1000, 1),
                n(-100, 0),
                n(1234, 3),
                Value::Float(1.3),
                Value::Float(-1.24),
                Value::Null,
            ]
        );
    }

    #[test]
    fn ceil_floor_with_a_negative_or_variable_scale_types_follow_snowflake() {
        // Recorded on Snowflake 2026-12-21 (#264). A negative constant scale
        // is as for ROUND; a scale from a cast or column keeps the input's
        // scale and widens the precision to 18 (38 from 12 digits up).
        let engine = Engine::new(PartitionStore::in_memory());
        let x = "cast(1.55 as decimal(5,2))";
        let cases = [
            (format!("snowmock_ceil({x}, -1)"), "NUMBER(6,0)"),
            (format!("snowmock_floor({x}, -1)"), "NUMBER(6,0)"),
            (format!("snowmock_ceil({x}, -5)"), "NUMBER(8,0)"),
            (
                "snowmock_ceil(cast(1555 as decimal(4,0)), -2)".to_string(),
                "NUMBER(5,0)",
            ),
            (
                "snowmock_ceil(cast(1555 as decimal(38,0)), -2)".to_string(),
                "NUMBER(38,0)",
            ),
            ("snowmock_ceil(null, -1)".to_string(), "NUMBER(19,0)"),
            (
                "snowmock_ceil(cast(1.5 as double), -1)".to_string(),
                "FLOAT",
            ),
            (
                format!("snowmock_ceil({x}, cast(1 as int))"),
                "NUMBER(18,2)",
            ),
            (
                format!("snowmock_floor({x}, cast(0 as int))"),
                "NUMBER(18,2)",
            ),
            (
                format!("snowmock_ceil({x}, cast(-1 as int))"),
                "NUMBER(18,2)",
            ),
            (format!("snowmock_ceil({x}, 1 + 1)"), "NUMBER(18,2)"),
            (
                "snowmock_ceil(null, cast(1 as int))".to_string(),
                "NUMBER(38,0)",
            ),
        ];
        for (expr, want) in cases {
            let cols = engine
                .describe(&format!("select {expr}"), vec![], T0)
                .unwrap();
            assert_eq!(cols[0].ty.to_string(), want, "select {expr}");
        }
        // A scale far out of range is an error, not an overflow panic.
        for q in [
            format!("select snowmock_ceil({x}, -9223372036854775807)"),
            "select snowmock_ceil(null, -9223372036854775807)".to_string(),
        ] {
            let _ = engine.describe(&q, vec![], T0);
        }
        // NOT NULL in, NOT NULL out; a NULL scale makes it nullable.
        for (expr, nullable) in [
            (format!("snowmock_ceil({x}, cast(1 as int))"), false),
            (format!("snowmock_floor({x}, -1)"), false),
            (format!("snowmock_ceil({x}, cast(null as int))"), true),
        ] {
            let cols = engine
                .describe(&format!("select {expr}"), vec![], T0)
                .unwrap();
            assert_eq!(cols[0].nullable, nullable, "select {expr}");
        }
    }

    #[test]
    fn ceil_floor_with_a_negative_or_variable_scale_values() {
        let engine = Engine::new(PartitionStore::in_memory());
        let res = engine
            .query(
                "select snowmock_ceil(cast(1.55 as decimal(5,2)), -1), snowmock_floor(cast(155.5 as decimal(5,2)), -1), \
                 snowmock_ceil(cast(1.55 as decimal(5,2)), -5), snowmock_floor(cast(-155.5 as decimal(5,2)), -2), \
                 snowmock_ceil(cast(-1.55 as decimal(5,2)), -1), snowmock_floor(cast(1.55 as decimal(5,2)), -1), \
                 snowmock_ceil(cast(1555 as decimal(4,0)), -2), snowmock_ceil(cast(1555 as decimal(4,0)), -4), \
                 snowmock_ceil(cast(155.55 as double), -2), snowmock_floor(cast(155.55 as double), -2), \
                 snowmock_ceil(null, -1)",
                vec![],
                T0,
            )
            .unwrap();
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            res.rows[0],
            vec![
                n(10, 0),
                n(150, 0),
                n(100_000, 0),
                n(-200, 0),
                n(0, 0),
                n(0, 0),
                n(1600, 0),
                n(10_000, 0),
                Value::Float(200.0),
                Value::Float(100.0),
                Value::Null,
            ]
        );
        // A scale from a column is applied row by row; a NULL scale gives NULL.
        let res = engine
            .query(
                "select snowmock_ceil(x, k), snowmock_floor(x, k) \
                 from (values (cast(1.55 as decimal(5,2)), 1), (cast(1.55 as decimal(5,2)), 3), \
                 (cast(-1.55 as decimal(5,2)), 0), (cast(155.55 as decimal(5,2)), -1), \
                 (cast(1.55 as decimal(5,2)), null)) as t(x, k)",
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(
            res.rows,
            vec![
                vec![n(160, 2), n(150, 2)],
                vec![n(155, 2), n(155, 2)],
                vec![n(-100, 2), n(-200, 2)],
                vec![n(16000, 2), n(15000, 2)],
                vec![Value::Null, Value::Null],
            ]
        );
    }

    #[test]
    fn ceil_floor_of_a_float_to_a_scale_ignores_multiplication_error() {
        let engine = Engine::new(PartitionStore::in_memory());
        // 1.1 * 10 is 11.000000000000002 and 0.29 * 100 is 28.999999999999996.
        let res = engine
            .query(
                "select snowmock_ceil(cast(1.1 as double), 1), snowmock_ceil(cast(0.7 as double), 1), \
                 snowmock_floor(cast(0.29 as double), 2), snowmock_ceil(cast(1.15 as double), 1), \
                 snowmock_floor(cast(-1.15 as double), 1), snowmock_ceil(cast(1.5 as double), 400)",
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(
            res.rows[0],
            vec![
                Value::Float(1.1),
                Value::Float(0.7),
                Value::Float(0.29),
                Value::Float(1.2),
                Value::Float(-1.2),
                Value::Float(1.5),
            ]
        );
        // A scale the planner cannot use is an error, not a panic.
        for (q, code) in [
            ("select snowmock_ceil(1.234, true)", "001044"),
            (
                "select snowmock_floor(1.234, 99999999999999999999)",
                "SNOWMOCK-0001",
            ),
        ] {
            let err = engine.query(q, vec![], T0).unwrap_err();
            assert_eq!(err.code, code, "{q}");
        }
    }

    /// The statement start time tests run with: 2024-03-01 12:34:56.789012 UTC.
    const T0: Timestamp = Timestamp::from_micros(1_709_296_496_789_012);
    const DAY_MICROS: i64 = 86_400 * 1_000_000;

    fn pairs(columns: &[ResultColumn]) -> Vec<(String, SfType)> {
        columns.iter().map(|c| (c.name.clone(), c.ty)).collect()
    }

    fn cols() -> Vec<ColumnSpec> {
        vec![
            ColumnSpec {
                name: "ID".into(),
                ty: SfType::Number {
                    precision: 10,
                    scale: 0,
                },
                nullable: false,
                id: 0,
                fill: None,
            },
            ColumnSpec {
                name: "PRICE".into(),
                ty: SfType::Number {
                    precision: 10,
                    scale: 2,
                },
                nullable: true,
                id: 0,
                fill: None,
            },
            ColumnSpec {
                name: "NAME".into(),
                ty: SfType::Varchar { length: 5 },
                nullable: true,
                id: 0,
                fill: None,
            },
            ColumnSpec {
                name: "DAY".into(),
                ty: SfType::Date,
                nullable: true,
                id: 0,
                fill: None,
            },
        ]
    }

    /// The catalog's record of written partitions, as the service keeps it.
    pub(crate) fn table(partitions: &[PartitionInfo]) -> TableInput {
        let partitions = partitions
            .iter()
            .map(|p| PartitionMeta {
                path: p.path.clone(),
                row_count: p.row_count,
                bytes: p.bytes,
                created_on: snowmock_core::Timestamp::from_micros(0),
                columns: p
                    .columns
                    .iter()
                    .map(|c| snowmock_catalog::ColumnStats {
                        id: c.id,
                        name: c.name.clone(),
                        min: c.min.clone(),
                        max: c.max.clone(),
                        null_count: c.null_count,
                    })
                    .collect(),
            })
            .collect();
        TableInput {
            name: ["DB".into(), "S".into(), "T".into()],
            columns: cols(),
            partitions,
        }
    }

    fn spec(id: u32, name: &str, fill: Option<&str>) -> ColumnSpec {
        ColumnSpec {
            id,
            name: name.into(),
            ty: SfType::INTEGER,
            nullable: true,
            fill: fill.map(Into::into),
        }
    }

    #[test]
    fn partitions_keep_the_columns_they_were_written_with() {
        // Recorded on Snowflake (#153): rows written before ADD COLUMN read its
        // DEFAULT (or NULL), and a column dropped and added again reads NULL.
        let engine = Engine::new(PartitionStore::in_memory());
        let written = vec![spec(1, "A", None), spec(2, "Z", None)];
        let old = engine
            .insert(written, vec![0, 1], "SELECT 1, 9", vec![], T0)
            .unwrap()
            .partitions;
        // Z (id 2) dropped, then Z (id 3), B with a DEFAULT and C added.
        let mut t = table(&old);
        t.columns = vec![
            spec(1, "A", None),
            spec(3, "Z", None),
            spec(4, "B", Some("5")),
            spec(5, "C", None),
        ];
        let new = engine
            .insert(
                t.columns.clone(),
                vec![0, 1, 2, 3],
                "SELECT 2, 8, 7, 6",
                vec![],
                T0,
            )
            .unwrap()
            .partitions;
        t.partitions.extend(table(&new).partitions);
        let int = |v| Value::Number {
            unscaled: v,
            scale: 0,
        };
        let res = engine
            .query(
                r#"SELECT "A" AS "A", "Z" AS "Z", "B" AS "B", "C" AS "C" FROM "DB"."S"."T" ORDER BY "A""#,
                vec![t.clone()], T0,
            )
            .unwrap();
        assert_eq!(
            res.rows,
            [
                vec![int(1), Value::Null, int(5), Value::Null],
                vec![int(2), int(8), int(7), int(6)],
            ]
        );
        // Pruning reads the same columns: the old partition's Z (id 2) had no
        // NULLs, but the new Z is NULL there.
        let res = engine
            .query(
                r#"SELECT "A" AS "A" FROM "DB"."S"."T" WHERE "Z" IS NULL"#,
                vec![t.clone()],
                T0,
            )
            .unwrap();
        assert_eq!(res.rows, [vec![int(1)]]);
        let res = engine
            .query(
                r#"SELECT "A" AS "A" FROM "DB"."S"."T" WHERE "Z" = 9"#,
                vec![t.clone()],
                T0,
            )
            .unwrap();
        assert!(res.rows.is_empty(), "{:?}", res.rows);
        // Partitions written without ids are matched by name.
        let legacy = engine
            .insert(
                vec![spec(0, "A", None), spec(0, "Z", None)],
                vec![0, 1],
                "SELECT 3, 4",
                vec![],
                T0,
            )
            .unwrap()
            .partitions;
        let mut t = table(&legacy);
        t.columns = vec![spec(1, "Z", None), spec(2, "A", None), spec(3, "B", None)];
        let res = engine
            .query(
                r#"SELECT "A" AS "A", "Z" AS "Z", "B" AS "B" FROM "DB"."S"."T""#,
                vec![t],
                T0,
            )
            .unwrap();
        assert_eq!(res.rows, [vec![int(3), int(4), Value::Null]]);
    }

    #[test]
    fn a_fill_that_fails_only_fails_scans_that_need_it() {
        let engine = Engine::new(PartitionStore::in_memory());
        let old = engine
            .insert(vec![spec(1, "A", None)], vec![0], "SELECT 1", vec![], T0)
            .unwrap()
            .partitions;
        let mut t = table(&old);
        t.partitions.clear();
        t.columns = vec![
            spec(1, "A", None),
            spec(2, "B", Some("no_such_fn()")),
            spec(3, "C", Some("(((")),
        ];
        let sql = r#"SELECT "B" AS "B", "C" AS "C" FROM "DB"."S"."T""#;
        assert!(engine.query(sql, vec![t.clone()], T0).is_ok());
        t.partitions = table(&old).partitions;
        let code = |sql: &str| engine.query(sql, vec![t.clone()], T0).unwrap_err().code;
        assert_eq!(code(r#"SELECT "B" AS "B" FROM "DB"."S"."T""#), "002139");
        assert_eq!(code(r#"SELECT "C" AS "C" FROM "DB"."S"."T""#), "001003");
        // Columns the partition has don't need a fill.
        assert!(
            engine
                .query(
                    r#"SELECT "A" AS "A" FROM "DB"."S"."T""#,
                    vec![t.clone()],
                    T0
                )
                .is_ok()
        );
    }

    #[test]
    fn insert_then_query_round_trips_with_declared_types() {
        let engine = Engine::new(PartitionStore::in_memory().with_rows_per_partition(2));
        let ins = engine
            .insert(
                cols(),
                vec![0, 1, 2, 3],
                // As the service sends VALUES: every value as text, typed by the cast.
                "VALUES ('1', '12.50', 'ab', '2024-02-29'), ('2', NULL, NULL, NULL), ('3', '7', 'xyz', '2024-01-01')",
                vec![], T0,
            )
            .unwrap();
        assert_eq!(ins.rows, 3);
        assert_eq!(ins.partitions.len(), 2, "two rows per partition");
        let parts = ins.partitions;

        let res = engine
            .query(
                r#"SELECT "ID" AS "ID", "PRICE" AS "PRICE", "NAME" AS "NAME", "DAY" AS "DAY" FROM "DB"."S"."T" WHERE "ID" >= 2 ORDER BY "ID""#,
                vec![table(&parts)], T0,
            )
            .unwrap();
        assert_eq!(
            pairs(&res.columns),
            [
                (
                    "ID".to_string(),
                    SfType::Number {
                        precision: 10,
                        scale: 0
                    }
                ),
                (
                    "PRICE".to_string(),
                    SfType::Number {
                        precision: 10,
                        scale: 2
                    }
                ),
                ("NAME".to_string(), SfType::Varchar { length: 5 }),
                ("DAY".to_string(), SfType::Date),
            ]
        );
        assert_eq!(
            res.rows,
            [
                vec![
                    Value::Number {
                        unscaled: 2,
                        scale: 0
                    },
                    Value::Null,
                    Value::Null,
                    Value::Null
                ],
                vec![
                    Value::Number {
                        unscaled: 3,
                        scale: 0
                    },
                    Value::Number {
                        unscaled: 700,
                        scale: 2
                    },
                    Value::text("xyz"),
                    Value::Date(19723),
                ],
            ]
        );

        let agg = engine
            .query(
                r#"SELECT count(*) AS "COUNT(*)", sum("PRICE") AS "S" FROM "DB"."S"."T""#,
                vec![table(&parts)],
                T0,
            )
            .unwrap();
        // `COUNT` has 18 digits.
        let count = SfType::Number {
            precision: 18,
            scale: 0,
        };
        assert_eq!(agg.columns[0].ty, count);
        assert_eq!(
            agg.rows[0][0],
            Value::Number {
                unscaled: 3,
                scale: 0
            }
        );
    }

    #[test]
    fn insert_errors_follow_snowflake() {
        let engine = Engine::new(PartitionStore::in_memory());
        let code = |sql: &str, pos: Vec<usize>| {
            engine
                .insert(cols(), pos, sql, vec![], T0)
                .unwrap_err()
                .code
        };
        assert_eq!(
            code("VALUES ('1', 'x', 'a', NULL)", vec![0, 1, 2, 3]),
            "100038"
        );
        assert_eq!(
            code("VALUES ('1', '1', 'toolong', NULL)", vec![0, 1, 2, 3]),
            "100078"
        );
        assert_eq!(
            code("VALUES (NULL, '1', 'a', NULL)", vec![0, 1, 2, 3]),
            "100072"
        );
        assert_eq!(code("VALUES ('1', 'a')", vec![0, 1, 2, 3]), "002020");
        assert_eq!(
            code("VALUES ('1', '1', 'a', 'not a date')", vec![0, 1, 2, 3]),
            "100040"
        );
        // Unmapped columns are NULL, so leaving out a NOT NULL column fails.
        assert_eq!(code("VALUES ('a')", vec![2]), "100072");
    }

    /// A panic's message can hold values, and no client is to see them (#1673).
    #[test]
    fn a_panic_of_a_task_is_not_told() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let panic = |message: &'static str| {
            let task = runtime.spawn(async move { panic!("{message}") });
            runtime.block_on(task).unwrap_err()
        };
        // One that has the words of a failed cast would be read as one.
        for message in [
            "primitive array",
            "Cannot cast string 'secret' to value of Int64 type",
        ] {
            let shared = DataFusionError::External(Box::new(Arc::new(panic(message))));
            let boxed = DataFusionError::ExecutionJoin(Box::new(panic(message)));
            for error in [shared.context("Join Error"), boxed] {
                let sf = engine_error(&error);
                assert_eq!(sf.code, "SNOWMOCK-0500", "{error}");
                assert_eq!(sf.message, "internal snowmock error: engine job panicked");
            }
        }
        let overflow =
            DataFusionError::ExecutionJoin(Box::new(panic("byte array offset overflow")));
        assert_eq!(
            engine_error(&overflow),
            byte_funcs::more_than_2_gb("values")
        );
    }

    #[test]
    fn engine_errors_map_to_snowflake_codes() {
        let engine = Engine::new(PartitionStore::in_memory());
        let err = engine
            .query(
                r#"SELECT "NOPE" AS "NOPE" FROM "DB"."S"."T""#,
                vec![table(&[])],
                T0,
            )
            .unwrap_err();
        assert_eq!(err.code, "000904");
        assert!(err.message.contains("'NOPE'"), "{}", err.message);
        for (column, name) in [
            (r#""B"."Y""#, "B.Y"),
            (r#""B"."y""#, "B.y"),
            (r#""a.b"."Y z""#, "a.b.Y z"),
            (r#""D"."S"."T"."NOPE""#, "D.S.T.NOPE"),
        ] {
            let err = engine
                .query(
                    &format!(r#"SELECT {column} AS "C" FROM "DB"."S"."T""#),
                    vec![table(&[])],
                    T0,
                )
                .unwrap_err();
            assert_eq!(err.code, "000904");
            assert!(
                err.message.ends_with(&format!("'{name}'")),
                "{}",
                err.message
            );
        }
        let err = engine
            .query(r#"SELECT no_such_fn(1) AS "X""#, vec![], T0)
            .unwrap_err();
        assert_eq!(err.code, "002139");
    }

    /// Six rows in id order, two per partition: ids 1-2, 3-4 and 5-6.
    fn pruning_table(engine: &Engine) -> TableInput {
        let ins = engine
            .insert(
                cols(),
                vec![0, 1, 2, 3],
                "VALUES ('1', '10', 'ab', '2024-01-01'), ('2', '20', 'ac', '2024-01-02'), \
                        ('3', NULL, 'mm', '2024-02-01'), ('4', NULL, 'mn', '2024-02-02'), \
                        ('5', '50', 'yy', '2024-03-01'), ('6', '60', NULL, '2024-03-02')",
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(ins.partitions.len(), 3);
        table(&ins.partitions)
    }

    #[test]
    fn filters_prune_partitions_by_their_statistics() {
        let engine = Engine::new(PartitionStore::in_memory().with_rows_per_partition(2));
        let input = pruning_table(&engine);
        // (filter, ids returned, partitions scanned of 3)
        let cases: [(&str, &[i128], u64); 14] = [
            ("TRUE", &[1, 2, 3, 4, 5, 6], 3),
            (r#""ID" >= 5"#, &[5, 6], 1),
            (r#""ID" = 3 OR "ID" = 6"#, &[3, 6], 2),
            (r#""ID" BETWEEN 2 AND 3"#, &[2, 3], 2),
            (r#""ID" > 100"#, &[], 0),
            (r#""NAME" = 'mm'"#, &[3], 1),
            (r#""DAY" < DATE '2024-01-15'"#, &[1, 2], 1),
            // Also through a cast to a timestamp, which is a function of ours.
            (
                r#"CAST("DAY" AS TIMESTAMP) < TIMESTAMP '2024-01-15 01:00:00'"#,
                &[1, 2],
                1,
            ),
            // NULL counts: the middle partition is all NULL prices.
            (r#""PRICE" IS NOT NULL"#, &[1, 2, 5, 6], 2),
            (r#""PRICE" > 15"#, &[2, 5, 6], 2),
            // Not expressible as a range check: nothing is pruned, rows still filtered.
            (r#""ID" % 2 = 0"#, &[2, 4, 6], 3),
            // Beside a condition that can fail (#318), before it or after it.
            (
                r#""ID" >= 5 AND CAST(CAST("PRICE" AS VARCHAR) AS DECIMAL(10,2)) >= 60"#,
                &[6],
                1,
            ),
            (
                r#"CAST(CAST("PRICE" AS VARCHAR) AS DECIMAL(10,2)) >= 60 AND "ID" >= 5"#,
                &[6],
                1,
            ),
            (r#"CAST("ID" AS DECIMAL(38,0)) >= 5"#, &[5, 6], 1),
        ];
        for (filter, ids, scanned) in cases {
            let sql =
                format!(r#"SELECT "ID" AS "ID" FROM "DB"."S"."T" WHERE {filter} ORDER BY "ID""#);
            let res = engine.query(&sql, vec![input.clone()], T0).unwrap();
            let got: Vec<i128> = res
                .rows
                .iter()
                .map(|r| match r[0] {
                    Value::Number { unscaled, .. } => unscaled,
                    ref other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(got, ids, "{filter}");
            assert_eq!(
                res.scan,
                ScanStats {
                    partitions_total: 3,
                    partitions_scanned: scanned
                },
                "{filter}"
            );
        }
    }

    /// A condition above a join prunes, also one that can fail (#318).
    #[test]
    fn conditions_above_a_join_prune_partitions() {
        let engine = Engine::new(PartitionStore::in_memory().with_rows_per_partition(2));
        let input = pruning_table(&engine);
        // 5 and 6 are ids, 50 is a price.
        let numbers = |count: usize| {
            let numbers = [5, 6].into_iter().chain(50..).take(count);
            numbers
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let sides: Vec<String> = (50..95)
            .map(|price| format!(r#"CAST(T."PRICE" AS DECIMAL(4,0)) = {price}"#))
            .collect();
        // The pruner looks through casts and signs.
        let negated: Vec<String> = (50..95)
            .map(|price| format!(r#"-CAST(T."PRICE" AS DECIMAL(5,1)) = -{price}.0"#))
            .collect();
        let casts = (5..10).fold(r#"T."PRICE""#.to_string(), |value, digits| {
            format!("CAST({value} AS DECIMAL({digits},1))")
        });
        for (filter, scanned) in [
            (sides.join(" OR ").as_str(), 1),
            (negated.join(" OR ").as_str(), 1),
            (format!("{casts} IN ({})", numbers(45)).as_str(), 1),
            // The engine prunes with a list of a column up to 20 values.
            (format!(r#"T."ID" IN ({})"#, numbers(20)).as_str(), 1),
            (format!(r#"T."ID" IN ({})"#, numbers(45)).as_str(), 3),
            (
                format!(r#"CAST(T."PRICE" AS DECIMAL(4,0)) IN ({})"#, numbers(45)).as_str(),
                1,
            ),
            (r#"-CAST(T."PRICE" AS DECIMAL(4,0)) <= -40"#, 1),
            (r#"CAST(T."PRICE" AS DECIMAL(4,0)) >= 40"#, 1),
            (
                r#"T."ID" >= 5 AND CAST(T."NAME" AS DATE) >= '2024-01-01'"#,
                1,
            ),
            (
                r#"(T."ID" >= 6 AND CAST(T."NAME" AS DATE) >= '2024-01-01') OR T."ID" = 5"#,
                1,
            ),
        ] {
            for from in [
                r#"T JOIN (VALUES (7, 1)) x(i, j) ON T."ID" = x.i WHERE"#,
                r#"T WHERE T."ID" IN (SELECT column1 FROM (VALUES (7), (8))) AND"#,
            ] {
                let sql =
                    format!(r#"SELECT T."ID" AS "ID" FROM "DB"."S"."T" AS {from} ({filter})"#);
                let res = engine.query(&sql, vec![input.clone()], T0).unwrap();
                assert_eq!(res.scan.partitions_scanned, scanned, "{sql}");
            }
        }
    }

    /// A condition above unions, nested ones and joins in them included, prunes
    /// the partitions of every branch.
    #[test]
    fn filters_over_a_union_prune_every_branch() {
        let engine = Engine::new(PartitionStore::in_memory().with_rows_per_partition(2));
        let input = pruning_table(&engine);
        let plain = r#"SELECT "NAME", "ID" FROM "DB"."S"."T""#;
        let join = r#"SELECT a."NAME", b."ID" FROM "DB"."S"."T" a
            JOIN "DB"."S"."T" b ON a."ID" + b."ID" = 7"#;
        // (union, rows, partitions scanned). A plain branch reads one of its
        // three partitions, and a join one for `b` and three for `a`.
        for (union, rows, scanned) in [
            (format!("{plain} UNION ALL {plain}"), 2, 2),
            (format!("{plain} UNION ALL {plain} UNION ALL {plain}"), 3, 3),
            (format!("{join} UNION ALL {plain} UNION ALL {plain}"), 3, 6),
            (format!("{plain} UNION ALL {plain} UNION ALL {join}"), 3, 6),
            (
                format!("{join} UNION ALL ({plain} UNION ALL ({plain} UNION ALL {join}))"),
                4,
                10,
            ),
        ] {
            let sql = format!(r#"SELECT z."ID" FROM ({union}) z WHERE z."ID" = 6"#);
            let res = engine.query(&sql, vec![input.clone()], T0).unwrap();
            let six = vec![Value::Number {
                unscaled: 6,
                scale: 0,
            }];
            assert_eq!(res.rows, vec![six; rows], "{union}");
            assert_eq!(res.scan.partitions_scanned, scanned, "{union}");
        }
    }

    /// A condition on a set operation prunes its branches when a subquery
    /// reads its columns too.
    #[test]
    fn filters_over_a_set_operation_read_by_a_subquery_prune_its_branches() {
        let engine = Engine::new(PartitionStore::in_memory().with_rows_per_partition(2));
        let input = pruning_table(&engine);
        let id = r#"SELECT "ID" FROM "DB"."S"."T""#;
        let price = r#"SELECT "PRICE" FROM "DB"."S"."T" WHERE "ID" > 100"#;
        for op in ["UNION ALL", "UNION", "EXCEPT"] {
            let sql = format!(
                r#"SELECT p."ID" FROM ({id} {op} {price}) p WHERE p."ID" = 6
                AND EXISTS (SELECT 1 FROM "DB"."S"."T" z WHERE z."ID" = p."ID")"#
            );
            let res = engine.query(&sql, vec![input.clone()], T0).unwrap();
            assert_eq!(res.rows.len(), 1, "{op}");
            // One partition for `p` and all three for `z`: the set operation
            // has more digits than "ID", and a condition isn't carried over to
            // the other side of a join through a cast.
            assert_eq!(res.scan.partitions_scanned, 4, "{op}");
        }
    }

    /// A union casts its number columns to one type, which hides neither which
    /// partitions have NULLs nor which have only NULLs.
    #[test]
    fn null_tests_over_a_union_of_numbers_prune_every_branch() {
        let engine = Engine::new(PartitionStore::in_memory().with_rows_per_partition(2));
        let input = pruning_table(&engine);
        let id = r#"SELECT "NAME", "ID" AS "N" FROM "DB"."S"."T""#;
        let price = r#"SELECT "NAME", "PRICE" FROM "DB"."S"."T""#;
        // (union, condition, rows, partitions scanned). ID has no NULL, and
        // PRICE is NULL in the whole middle partition and nowhere else.
        for (union, test, rows, scanned) in [
            (format!("{id} UNION ALL {price}"), "IS NULL", 2, 1),
            (format!("{id} UNION ALL {price}"), "IS NOT NULL", 10, 5),
            (
                format!("{id} UNION ALL ({price} UNION ALL {id})"),
                "IS NULL",
                2,
                1,
            ),
            (
                format!("{id} UNION ALL ({price} UNION ALL {id})"),
                "IS NOT NULL",
                16,
                8,
            ),
        ] {
            let sql = format!(r#"SELECT z."N" FROM ({union}) z WHERE z."N" {test}"#);
            let res = engine.query(&sql, vec![input.clone()], T0).unwrap();
            assert_eq!(res.rows.len(), rows, "{union} {test}");
            assert_eq!(res.scan.partitions_scanned, scanned, "{union} {test}");
        }
    }

    #[test]
    fn missing_statistics_keep_the_partition() {
        let engine = Engine::new(PartitionStore::in_memory().with_rows_per_partition(2));
        let mut input = pruning_table(&engine);
        // Lose the ID bounds of the last partition, and corrupt the first one's.
        input.partitions[2].columns.retain(|c| c.name != "ID");
        input.partitions[0].columns[0].max = Some("not a number".into());
        let res = engine
            .query(
                r#"SELECT "ID" AS "ID" FROM "DB"."S"."T" WHERE "ID" >= 5"#,
                vec![input],
                T0,
            )
            .unwrap();
        assert_eq!(res.rows.len(), 2);
        assert_eq!(
            res.scan.partitions_scanned, 2,
            "unknown bounds are kept, known ones pruned"
        );
    }

    #[test]
    fn current_timestamp_is_an_ltz_instant() {
        let engine = Engine::new(PartitionStore::in_memory());
        let res = engine
            .query(
                r#"SELECT current_timestamp() AS "A", CURRENT_TIMESTAMP AS "B", now() AS "C""#,
                vec![],
                T0,
            )
            .unwrap();
        for c in &res.columns {
            assert_eq!(c.ty, SfType::TimestampLtz { scale: 9 }, "{}", c.name);
        }
        assert!(
            res.rows[0]
                .iter()
                .all(|v| matches!(v, Value::TimestampLtz(_))),
            "{:?}",
            res.rows[0]
        );
        assert_eq!(res.rows[0][0], res.rows[0][1], "one instant per statement");
    }

    #[test]
    fn current_time_functions_return_the_start_time() {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = r#"SELECT current_timestamp() AS "A", CURRENT_TIMESTAMP AS "B", now() AS "C", localtimestamp() AS "D", getdate() AS "E", systimestamp() AS "F", current_timestamp(3) AS "G", sysdate() AS "H", current_date() AS "I", CURRENT_DATE AS "J""#;
        // A second start a day and a microsecond later: each statement plans
        // with its own start, never the system clock's time.
        for start in [T0, T0.add_micros(DAY_MICROS + 1)] {
            let row = engine.query(sql, vec![], start).unwrap().rows.remove(0);
            let nanos = i128::from(start.as_micros()) * 1000;
            assert_eq!(row[..7], vec![Value::TimestampLtz(nanos); 7], "{row:?}");
            assert_eq!(row[7], Value::TimestampNtz(nanos));
            let day = i32::try_from(start.as_micros().div_euclid(DAY_MICROS)).unwrap();
            assert_eq!(row[8..], [Value::Date(day), Value::Date(day)]);
        }
    }

    #[test]
    fn the_start_time_reaches_filters_inserts_and_fills() {
        let engine = Engine::new(PartitionStore::in_memory());
        let ltz = |name: &str, id, fill: Option<&str>| ColumnSpec {
            ty: SfType::TimestampLtz { scale: 9 },
            ..spec(id, name, fill)
        };
        let nanos = |ts: Timestamp| Value::TimestampLtz(i128::from(ts.as_micros()) * 1000);
        // An INSERT's source rows.
        let written = engine
            .insert(
                vec![ltz("TS", 1, None)],
                vec![0],
                "SELECT current_timestamp()",
                vec![],
                T0,
            )
            .unwrap()
            .partitions;
        let mut t = table(&written);
        t.columns = vec![ltz("TS", 1, None)];
        let read = |sql: &str, t: &TableInput, start| {
            engine.query(sql, vec![t.clone()], start).unwrap().rows
        };
        let all = r#"SELECT "TS" AS "TS" FROM "DB"."S"."T""#;
        assert_eq!(read(all, &t, T0), [vec![nanos(T0)]]);
        // A filter, planned with the reading statement's start.
        let earlier = r#"SELECT "TS" AS "TS" FROM "DB"."S"."T" WHERE "TS" < current_timestamp()"#;
        let rows = read(earlier, &t, T0);
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(read(earlier, &t, T0.add_micros(1)), [vec![nanos(T0)]]);
        // A column added later, read from partitions written before it.
        t.columns.push(ltz("ADDED", 2, Some("CURRENT_TIMESTAMP()")));
        let later = T0.add_micros(DAY_MICROS);
        assert_eq!(
            read(r#"SELECT "ADDED" AS "ADDED" FROM "DB"."S"."T""#, &t, later),
            [vec![nanos(later)]]
        );
    }

    #[test]
    fn current_time_functions_have_snowflake_types() {
        let engine = Engine::new(PartitionStore::in_memory());
        let res = engine
            .query(
                r#"SELECT current_timestamp(3) AS "A", current_timestamp(0) AS "B", localtimestamp() AS "C", LOCALTIMESTAMP AS "D", localtimestamp(2) AS "E", getdate() AS "F", systimestamp() AS "G", sysdate() AS "H", current_timestamp(9.0) AS "I", current_timestamp(-0) AS "J""#,
                vec![], T0,
            )
            .unwrap();
        let ltz = |scale| SfType::TimestampLtz { scale };
        let types: Vec<_> = res.columns.iter().map(|c| c.ty).collect();
        assert_eq!(
            types,
            [
                ltz(3),
                ltz(0),
                ltz(9),
                ltz(9),
                ltz(2),
                ltz(9),
                ltz(9),
                SfType::TimestampNtz { scale: 9 },
                ltz(9),
                ltz(0),
            ]
        );
        let row = &res.rows[0];
        // The precision is the type's: the value is the statement's instant.
        assert!(row[..7].iter().all(|v| *v == row[0]), "{row:?}");
        let (Value::TimestampLtz(instant), Value::TimestampNtz(wall)) = (&row[0], &row[7]) else {
            panic!("{row:?}");
        };
        assert_eq!(
            instant, wall,
            "SYSDATE is the same instant as UTC wall time"
        );
        let described = engine.describe(
            r#"SELECT current_timestamp(3) AS "A" FROM (SELECT 1) AS "X""#,
            vec![],
            T0,
        );
        assert_eq!(pairs(&described.unwrap()), [("A".to_string(), ltz(3))]);
        // A cast takes the target type's default scale (recorded in #138).
        let cast = engine
            .describe(
                r#"SELECT CAST(current_timestamp(3) AS TIMESTAMP) AS "A""#,
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(
            pairs(&cast),
            [("A".to_string(), SfType::TimestampNtz { scale: 9 })]
        );
        // A table column of the same name and type doesn't take over.
        let mut t = table(&[]);
        t.columns = vec![ColumnSpec {
            name: "TS".into(),
            ty: SfType::TimestampLtz { scale: 3 },
            nullable: true,
            id: 0,
            fill: None,
        }];
        let shadowed = engine
            .describe(
                "SELECT current_timestamp(0) AS \"TS\", getdate() AS \"TS\u{1f}2\" FROM \"DB\".\"S\".\"T\"",
                vec![t], T0,
            )
            .unwrap();
        assert_eq!(
            pairs(&shadowed),
            [("TS".to_string(), ltz(0)), ("TS".to_string(), ltz(9))]
        );
    }

    #[test]
    fn current_time_functions_reject_bad_arguments() {
        let engine = Engine::new(PartitionStore::in_memory());
        let code = |sql: &str| {
            engine
                .query(&format!(r#"SELECT {sql} AS "A""#), vec![], T0)
                .unwrap_err()
        };
        for (sql, expected, sqlstate) in [
            ("current_timestamp(10)", "001813", "42601"),
            ("current_timestamp(-1)", "001813", "42601"),
            ("current_timestamp(99999999999999999999)", "001813", "42601"),
            ("localtimestamp(10)", "001813", "42601"),
            ("current_timestamp(1+2)", "001046", "22023"),
            ("current_timestamp('3')", "001046", "22023"),
            ("current_timestamp(3.5)", "001046", "22023"),
            ("current_timestamp(null)", "001046", "22023"),
            ("current_timestamp(3, 4)", "000939", "22023"),
            ("getdate(3)", "000939", "22023"),
            ("systimestamp(1)", "000939", "22023"),
            ("sysdate(3)", "000939", "22023"),
        ] {
            let err = code(sql);
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str()),
                (expected, sqlstate),
                "{sql}: {err:?}"
            );
        }
        let err = code("current_timestamp(10)");
        assert!(
            err.message
                .ends_with("Invalid timestamp scale: 10. Must be between 0 and 9."),
            "{err:?}"
        );
        let err = code("localtimestamp(1+1)");
        assert!(err.message.contains("'CURRENT_TIMESTAMP'"), "{err:?}");
    }

    /// `start` as a statement time in `zone`.
    fn in_zone(start: Timestamp, zone: &str) -> StatementTime {
        StatementTime {
            start,
            time_zone: zone.into(),
            week_start: 0,
            week_of_year_policy: 0,
            formats: crate::SessionFormats::default(),
            numbers: None,
        }
    }

    /// `h:m:s` plus `nanos` as a `TIME` value.
    fn time(h: i64, m: i64, s: i64, nanos: i64) -> Value {
        Value::Time(((h * 60 + m) * 60 + s) * 1_000_000_000 + nanos)
    }

    #[test]
    fn current_time_is_the_wall_clock_time_in_the_session_zone() {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = r#"SELECT current_time() AS "A", CURRENT_TIME AS "B", localtime() AS "C", LOCALTIME AS "D", current_time(3) AS "E""#;
        let at = |start, zone| {
            let row = engine
                .query(sql, vec![], in_zone(start, zone))
                .unwrap()
                .rows
                .remove(0);
            assert!(row.iter().all(|v| *v == row[0]), "{zone}: {row:?}");
            row[0].clone()
        };
        let frac = 789_012_000;
        assert_eq!(at(T0, "UTC"), time(12, 34, 56, frac));
        // A bare start time is in UTC.
        let row = engine.query(sql, vec![], T0).unwrap().rows.remove(0);
        assert_eq!(row[0], time(12, 34, 56, frac));
        assert_eq!(at(T0, "Asia/Tokyo"), time(21, 34, 56, frac));
        assert_eq!(at(T0, "America/Los_Angeles"), time(4, 34, 56, frac));
        assert_eq!(at(T0, "Etc/GMT+9"), time(3, 34, 56, frac));
        // Offsets that are not whole hours (recorded in #147 at this instant).
        let probed = Timestamp::from_micros(1_797_335_981_118_000);
        assert_eq!(at(probed, "Asia/Kathmandu"), time(17, 44, 41, 118_000_000));
        assert_eq!(at(probed, "America/St_Johns"), time(8, 29, 41, 118_000_000));
        // Past midnight, in daylight saving time (+13:45).
        assert_eq!(at(probed, "Pacific/Chatham"), time(1, 44, 41, 118_000_000));
        // Either side of the 2024 spring change in Los Angeles (10:00 UTC).
        let before = Timestamp::from_micros(1_710_063_000_000_000);
        assert_eq!(at(before, "America/Los_Angeles"), time(1, 30, 0, 0));
        let after = before.add_micros(3_600_000_000);
        assert_eq!(at(after, "America/Los_Angeles"), time(3, 30, 0, 0));
        // Inserted rows, and a column added later read from partitions
        // written before it, use the zone of the statement that runs.
        let tokyo = in_zone(T0, "Asia/Tokyo");
        let at_col = |id, fill: Option<&str>| ColumnSpec {
            ty: SfType::Time { scale: 9 },
            ..spec(id, "AT", fill)
        };
        let written = engine
            .insert(
                vec![at_col(1, None)],
                vec![0],
                "SELECT current_time()",
                vec![],
                tokyo.clone(),
            )
            .unwrap()
            .partitions;
        let mut t = table(&written);
        t.columns = vec![
            at_col(1, None),
            ColumnSpec {
                name: "ADDED".into(),
                ..at_col(2, Some("LOCALTIME"))
            },
        ];
        let rows = engine
            .query(
                r#"SELECT "AT" AS "AT", "ADDED" AS "ADDED" FROM "DB"."S"."T""#,
                vec![t],
                in_zone(T0, "Asia/Kathmandu"),
            )
            .unwrap()
            .rows;
        assert_eq!(rows, [vec![time(21, 34, 56, frac), time(18, 19, 56, frac)]]);
    }

    #[test]
    fn current_date_is_the_date_in_the_session_zone() {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = r#"SELECT current_date() AS "A", CURRENT_DATE AS "B""#;
        let at = |start, zone| {
            let res = engine.query(sql, vec![], in_zone(start, zone)).unwrap();
            let types: Vec<_> = res.columns.iter().map(|c| (c.ty, c.nullable)).collect();
            assert_eq!(types, [(SfType::Date, false); 2], "{zone}");
            let row = res.rows[0].clone();
            assert_eq!(row[0], row[1], "{zone}");
            row[0].clone()
        };
        // T0 is 2024-03-01 12:34:56 UTC (day 19783).
        let mar1 = Value::Date(19_783);
        assert_eq!(at(T0, "UTC"), mar1);
        assert_eq!(at(T0, "Asia/Tokyo"), mar1);
        // UTC+14 is already past midnight; UTC+13:45 in its summer too.
        assert_eq!(at(T0, "Pacific/Kiritimati"), Value::Date(19_784));
        assert_eq!(at(T0, "Pacific/Chatham"), Value::Date(19_784));
        // At 05:00 UTC, Los Angeles (UTC-8) is still on 29 February.
        let early = Timestamp::from_micros(1_709_269_200_000_000);
        assert_eq!(at(early, "America/Los_Angeles"), Value::Date(19_782));
        assert_eq!(at(early, "UTC"), mar1);
        // A filter and an inserted row see the session's date too.
        let rows = engine
            .query(
                r#"SELECT 1 AS "A" WHERE current_date = '2024-03-02'::date"#,
                vec![],
                in_zone(T0, "Pacific/Kiritimati"),
            )
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn current_time_has_snowflake_types() {
        let engine = Engine::new(PartitionStore::in_memory());
        let res = engine
            .query(
                r#"SELECT current_time() AS "A", localtime() AS "B", CURRENT_TIME AS "C", LOCALTIME AS "D", current_time(3) AS "E", localtime(0) AS "F", current_time(3.0) AS "G", current_time(-0) AS "H", "X" AS "I" FROM (SELECT current_time(3) AS "X") AS "S""#,
                vec![],
                in_zone(T0, "Asia/Tokyo"),
            )
            .unwrap();
        let t = |scale| SfType::Time { scale };
        let types: Vec<_> = res.columns.iter().map(|c| (c.ty, c.nullable)).collect();
        assert_eq!(
            types,
            [9, 9, 9, 9, 3, 0, 3, 0, 3].map(|s| (t(s), false)),
            "{:?}",
            res.columns
        );
        // The precision is the type's: the value keeps every digit.
        let row = &res.rows[0];
        assert!(row.iter().all(|v| *v == row[0]), "{row:?}");
        let described = engine
            .describe(
                r#"SELECT localtime(2) AS "A""#,
                vec![],
                in_zone(T0, "Asia/Tokyo"),
            )
            .unwrap();
        assert_eq!(
            described,
            [ResultColumn {
                name: "A".into(),
                ty: t(2),
                nullable: false
            }]
        );
    }

    #[test]
    fn current_time_rejects_bad_arguments() {
        let engine = Engine::new(PartitionStore::in_memory());
        let err = |sql: &str| {
            engine
                .query(&format!(r#"SELECT {sql} AS "A""#), vec![], T0)
                .unwrap_err()
        };
        // Recorded in #147.
        for (sql, code, sqlstate, message) in [
            (
                "current_time(10)",
                "001815",
                "42601",
                "Invalid time scale: 10. Must be between 0 and 9.",
            ),
            (
                "current_time(-1)",
                "001815",
                "42601",
                "Invalid time scale: -1. Must be between 0 and 9.",
            ),
            (
                "localtime(10)",
                "001815",
                "42601",
                "Invalid time scale: 10. Must be between 0 and 9.",
            ),
            (
                "current_time(10.0)",
                "001815",
                "42601",
                "Invalid time scale: 10. Must be between 0 and 9.",
            ),
            (
                "current_time(1+1)",
                "001046",
                "22023",
                "for function 'CURRENT_TIME', parameter 1: must be an integer constant",
            ),
            (
                "localtime(1+1)",
                "001046",
                "22023",
                "for function 'CURRENT_TIME', parameter 1: must be an integer constant",
            ),
            (
                "current_time('3')",
                "001046",
                "22023",
                "must be an integer constant",
            ),
            (
                "current_time(3.5)",
                "001046",
                "22023",
                "must be an integer constant",
            ),
            (
                "current_time(null)",
                "001046",
                "22023",
                "must be an integer constant",
            ),
            ("current_time(3, 4)", "000939", "22023", "expected 1, got 2"),
            ("localtime(3, 4)", "000939", "22023", "expected 1, got 2"),
            // Recorded on Snowflake in #186.
            ("current_date(1)", "000939", "22023", "expected 0, got 1"),
            ("current_date(null)", "000939", "22023", "expected 0, got 1"),
        ] {
            let e = err(sql);
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                (code, sqlstate),
                "{sql}: {e:?}"
            );
            assert!(e.message.ends_with(message), "{sql}: {e:?}");
        }
    }

    #[test]
    fn repeated_names_come_back_as_snowflake_names_with_declared_types() {
        let engine = Engine::new(PartitionStore::in_memory());
        // How snowmock-sql aliases `select name, name, 7, 7 from t`.
        let sql = "SELECT \"NAME\" AS \"NAME\", \"NAME\" AS \"NAME\u{1f}2\", 7 AS \"7\", 7 AS \"7\u{1f}2\" FROM \"DB\".\"S\".\"T\"";
        let res = engine.query(sql, vec![table(&[])], T0).unwrap();
        let names: Vec<_> = res.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["NAME", "NAME", "7", "7"]);
        assert_eq!(
            res.columns[1].ty,
            SfType::Varchar { length: 5 },
            "declared type kept"
        );
        let described = engine.describe(sql, vec![table(&[])], T0).unwrap();
        assert_eq!(described, res.columns);
    }

    #[test]
    fn sum_and_avg_have_snowflake_types_and_values() {
        // Recorded in #160 (2026-12-15): `PRICE` is NUMBER(10,2).
        let engine = Engine::new(PartitionStore::in_memory());
        let t = r#""DB"."S"."T""#;
        let types = |sql: &str| {
            let res = engine.describe(sql, vec![table(&[])], T0).unwrap();
            pairs(&res)
                .into_iter()
                .map(|(_, ty)| ty)
                .collect::<Vec<_>>()
        };
        let n = |precision, scale| SfType::Number { precision, scale };
        assert_eq!(
            types(&format!(r#"SELECT SUM("PRICE") FROM {t}"#)),
            [n(22, 2)]
        );
        assert_eq!(
            types(&format!(r#"SELECT AVG("PRICE") FROM {t}"#)),
            [n(28, 8)]
        );
        assert_eq!(
            types(&format!(r#"SELECT SUM("PRICE" * 2) FROM {t}"#)),
            [n(23, 2)]
        );
        assert_eq!(
            types(&format!(
                r#"SELECT AVG(CAST("ID" AS DECIMAL(38,0))) FROM {t}"#
            )),
            [n(38, 6)]
        );
        // The name and the group column survive the rewrite.
        let res = engine
            .describe(
                &format!(r#"SELECT "NAME", SUM("PRICE") AS "S", AVG("ID") FROM {t} GROUP BY "NAME" ORDER BY "NAME""#),
                vec![table(&[])],
                T0,
            )
            .unwrap();
        assert_eq!(res.len(), 3);
        assert_eq!(res[1].name, "S");
    }

    #[test]
    fn avg_of_integers_is_exact_to_six_places() {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = "SELECT AVG(x), SUM(x), AVG(CAST(y AS DECIMAL(10,2))) FROM (SELECT 1 AS x, 1.25 AS y UNION ALL SELECT 2, 2.5 UNION ALL SELECT 2, 2.5) q";
        let res = engine.query(sql, vec![], T0).unwrap();
        assert_eq!(
            res.columns[0].ty,
            SfType::Number {
                precision: 38,
                scale: 6
            }
        );
        let number = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            res.rows,
            [vec![
                number(1_666_667, 6),
                number(5, 0),
                number(208_333_333, 8)
            ]]
        );
    }

    #[test]
    fn avg_of_number_38_keeps_all_six_places() {
        // `AVG` of 1, 1, 2 over NUMBER(38,0) is 1.333333 (not 1.333300).
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "FROM (SELECT 1 AS x UNION ALL SELECT 1 UNION ALL SELECT 2) q";
        let sql = format!("SELECT AVG(CAST(x AS DECIMAL(38,0))) {from}");
        let res = engine.query(&sql, vec![], T0).unwrap();
        assert_eq!(
            res.columns[0].ty,
            SfType::Number {
                precision: 38,
                scale: 6
            }
        );
        assert_eq!(
            res.rows,
            [vec![Value::Number {
                unscaled: 1_333_333,
                scale: 6
            }]]
        );
        // No rows average to NULL.
        let sql = format!("SELECT AVG(CAST(x AS DECIMAL(38,0))) {from} WHERE x > 5");
        let res = engine.query(&sql, vec![], T0).unwrap();
        assert_eq!(res.rows, [vec![Value::Null]]);
    }

    /// COALESCE, NVL, IFNULL and NVL2 are typed like IFF and CASE, and are
    /// nullable by their last argument (NVL2: either branch), recorded on
    /// Snowflake 2026-12-21 (#258). `ID` is NUMBER(10,0) NOT NULL, `PRICE`
    /// NUMBER(10,2), `NAME` VARCHAR(5).
    #[test]
    fn coalesce_nvl_and_nvl2_are_typed_and_nullable_as_snowflake() {
        let engine = Engine::new(PartitionStore::in_memory());
        let t = r#""DB"."S"."T""#;
        for (expr, ty, nullable) in [
            (r#"coalesce("PRICE", 1)"#, "NUMBER(10,2)", false),
            (r#"coalesce("PRICE", 1.5)"#, "NUMBER(10,2)", false),
            (r#"coalesce("PRICE", "ID")"#, "NUMBER(12,2)", false),
            (r#"coalesce("ID", "PRICE")"#, "NUMBER(12,2)", true),
            (r#"coalesce("ID", 1)"#, "NUMBER(10,0)", false),
            (r#"coalesce("PRICE", 1, 2.5)"#, "NUMBER(10,2)", false),
            (r#"coalesce("PRICE", 1, NULL)"#, "NUMBER(10,2)", true),
            ("coalesce(NULL, 1)", "NUMBER(1,0)", false),
            (r#"nvl("PRICE", 1)"#, "NUMBER(10,2)", false),
            (r#"nvl("ID", "PRICE")"#, "NUMBER(12,2)", true),
            (r#"ifnull("PRICE", 2)"#, "NUMBER(10,2)", false),
            (r#"nvl2("PRICE", 1, 1.5)"#, "NUMBER(2,1)", false),
            (r#"nvl2("PRICE", "ID", 1.5)"#, "NUMBER(11,1)", false),
            (r#"nvl2("ID", "PRICE", 1)"#, "NUMBER(10,2)", true),
            (r#"nvl2("PRICE", 1, NULL)"#, "NUMBER(1,0)", true),
            (r#"coalesce("NAME", 'x')"#, "VARCHAR(5)", false),
            (r#"coalesce('x', "NAME")"#, "VARCHAR(5)", true),
        ] {
            let sql = format!(r#"SELECT {expr} AS "X" FROM {t}"#);
            let cols = engine.describe(&sql, vec![table(&[])], T0).unwrap();
            assert_eq!(
                (cols[0].ty.to_string(), cols[0].nullable),
                (ty.to_string(), nullable),
                "{expr}"
            );
        }
    }

    #[test]
    fn nullability_follows_snowflake() {
        // Recorded on a real account (#109): `ID` is NOT NULL, `PRICE` is not.
        let engine = Engine::new(PartitionStore::in_memory());
        let t = r#""DB"."S"."T""#;
        for (expr, nullable) in [
            (r#""ID""#, false),
            (r#""PRICE""#, true),
            (r#""ID" + 1"#, false),
            (r#""PRICE" + 1"#, true),
            (r#""ID" + "PRICE""#, true),
            (r#""ID" / 2"#, false),
            ("1", false),
            ("'x'", false),
            ("NULL", true),
            ("true", true),
            (r#""ID" = 1"#, true),
            (r#"coalesce("PRICE", 0)"#, false),
            (r#"CAST("ID" AS VARCHAR)"#, false),
            (r#"CASE WHEN "ID" > 0 THEN 1 END"#, true),
            (r#"CASE WHEN "ID" > 0 THEN 1 ELSE 2 END"#, false),
            ("current_timestamp()", false),
            ("count(*)", false),
            (r#"sum("ID")"#, true),
            (r#"max("ID")"#, true),
            (r#"row_number() OVER (ORDER BY "ID")"#, false),
        ] {
            let sql = format!(r#"SELECT {expr} AS "X" FROM {t}"#);
            let cols = engine.describe(&sql, vec![table(&[])], T0).unwrap();
            assert_eq!(cols[0].nullable, nullable, "{expr}");
        }
        for (sql, nullable) in [
            (
                format!(
                    r#"SELECT "ID" AS "ID" FROM {t} UNION ALL SELECT "PRICE" AS "PRICE" FROM {t}"#
                ),
                [true].as_slice(),
            ),
            (
                format!(r#"SELECT "ID" AS "ID" FROM {t} UNION ALL SELECT "ID" AS "ID" FROM {t}"#),
                &[false],
            ),
            (
                format!(
                    r#"SELECT "X"."ID" AS "ID", "Y"."ID" AS "ID{sep}2" FROM {t} AS "X" LEFT JOIN {t} AS "Y" ON "X"."ID" = "Y"."ID""#,
                    sep = '\u{1f}'
                ),
                &[false, true],
            ),
            (
                format!(r#"SELECT * FROM (SELECT "ID" AS "ID", "PRICE" AS "PRICE" FROM {t})"#),
                &[false, true],
            ),
        ] {
            let cols = engine.describe(&sql, vec![table(&[])], T0).unwrap();
            let got: Vec<bool> = cols.iter().map(|c| c.nullable).collect();
            assert_eq!(got, nullable, "{sql}");
        }
        // A query reports the same as a describe.
        let res = engine
            .query(
                &format!(r#"SELECT "ID" AS "ID", "PRICE" AS "PRICE" FROM {t}"#),
                vec![table(&[])],
                T0,
            )
            .unwrap();
        let got: Vec<bool> = res.columns.iter().map(|c| c.nullable).collect();
        assert_eq!(got, [false, true]);
    }

    #[test]
    fn scalar_functions_are_nullable_when_an_argument_is() {
        // Recorded on a real account (#152): over `A INT NOT NULL`,
        // `S VARCHAR(10) NOT NULL`, `D DATE NOT NULL` and a nullable `N`.
        let engine = Engine::new(PartitionStore::in_memory());
        let col = |name: &str, ty, nullable| ColumnSpec {
            id: 0,
            name: name.into(),
            ty,
            nullable,
            fill: None,
        };
        let int = SfType::Number {
            precision: 38,
            scale: 0,
        };
        let input = TableInput {
            name: ["DB".into(), "S".into(), "T".into()],
            columns: vec![
                col("A", int, false),
                col("S", SfType::Varchar { length: 10 }, false),
                col("D", SfType::Date, false),
                col("N", int, true),
            ],
            partitions: vec![],
        };
        for (expr, nullable) in [
            (r#"abs("A")"#, false),
            ("abs(-1)", false),
            (r#"length("S")"#, false),
            (r#"concat("S", 'x')"#, false),
            (r#"trim("S")"#, false),
            (r#"substr("S", 1, 2)"#, false),
            (r#"floor("A")"#, false),
            ("current_date()", false),
            ("current_date", false),
            (r#"greatest("A", 1)"#, false),
            (r#"replace("S", 'a', 'b')"#, false),
            (r#"upper("S")"#, false),
            (r#"round("A")"#, false),
            (r#"left("S", 2)"#, false),
            (r#"lpad("S", 5, 'x')"#, false),
            (r#"extract(year FROM "D")"#, false),
            (r#"position('a' IN "S")"#, false),
            (r#"date_trunc('month', "D")"#, false),
            (r#"nullif("A", 1)"#, true),
            (r#"abs("N")"#, true),
            (r#"substr("S", "N")"#, true),
            (r#"substr("S", 1, "N")"#, true),
            ("length(NULL)", true),
            (r#"concat("S", "N")"#, true),
            (r#"greatest("A", "N")"#, true),
        ] {
            let sql = format!(r#"SELECT {expr} AS "X" FROM "DB"."S"."T""#);
            let cols = engine.describe(&sql, vec![input.clone()], T0).unwrap();
            assert_eq!(cols[0].nullable, nullable, "{expr}");
        }
    }

    #[test]
    fn scalar_functions_over_not_null_columns_run_with_their_metadata() {
        // #152 with #227 (string lengths) and #229 (widths): the nullability
        // wrapper keeps what the functions' result fields carry, and a
        // timestamp outside the calendar's range doesn't put NULL in a NOT
        // NULL result.
        let engine = Engine::new(PartitionStore::in_memory());
        let col = |name: &str, ty| ColumnSpec {
            id: 0,
            name: name.into(),
            ty,
            nullable: false,
            fill: None,
        };
        let target = vec![
            col("S", SfType::Varchar { length: 10 }),
            col("TS", SfType::TimestampNtz { scale: 9 }),
        ];
        let ins = engine
            .insert(
                target.clone(),
                vec![0, 1],
                "VALUES ('abcd', '2024-02-29 01:02:03')",
                vec![],
                T0,
            )
            .unwrap();
        let input = TableInput {
            name: ["DB".into(), "S".into(), "T".into()],
            columns: target,
            partitions: table(&ins.partitions).partitions,
        };
        let sql = r#"SELECT substr("S", 1, 2) AS "A", length("S") AS "B", upper("S") AS "C", "S" || 'xy' AS "D", extract(year FROM "TS") AS "E" FROM "DB"."S"."T""#;
        let res = engine.query(sql, vec![input.clone()], T0).unwrap();
        let got: Vec<_> = res.columns.iter().map(|c| (c.ty, c.nullable)).collect();
        assert_eq!(
            got,
            [
                (SfType::Varchar { length: 10 }, false),
                (
                    SfType::Number {
                        precision: 18,
                        scale: 0
                    },
                    false
                ),
                (SfType::Varchar { length: 30 }, false),
                (SfType::Varchar { length: 12 }, false),
                (
                    SfType::Number {
                        precision: 4,
                        scale: 0
                    },
                    false
                ),
            ]
        );
        assert_eq!(
            res.rows,
            [vec![
                Value::text("ab"),
                Value::Number {
                    unscaled: 4,
                    scale: 0
                },
                Value::text("ABCD"),
                Value::text("abcdxy"),
                Value::Number {
                    unscaled: 2024,
                    scale: 0
                },
            ]]
        );
        // A describe reports the same.
        assert_eq!(engine.describe(sql, vec![input], T0).unwrap(), res.columns);
        // A timestamp past the calendar's range reads as NULL in the engine;
        // under a NOT NULL result that is an error instead.
        for q in [
            r#"SELECT extract(year FROM to_timestamp_micros(9000000000000000000)) AS "X""#,
            r#"SELECT extract(year FROM to_timestamp_micros(9223372036854775807)) AS "X""#,
        ] {
            let err = engine.query(q, vec![], T0).unwrap_err();
            assert_eq!(err.code, "SNOWMOCK-0001", "{q}");
        }
    }

    /// The type of each of `exprs` over `from`, and its value as text.
    fn typed(engine: &Engine, from: &str, exprs: &[&str]) -> Vec<(String, String)> {
        exprs
            .iter()
            .map(|expr| {
                let cols = engine
                    .describe(&format!("select {expr} {from}"), vec![], T0)
                    .unwrap_or_else(|e| panic!("describe {expr}: {e:?}"));
                let res = engine
                    .query(
                        &format!("select cast({expr} as varchar) {from}"),
                        vec![],
                        T0,
                    )
                    .unwrap_or_else(|e| panic!("query {expr}: {e:?}"));
                let value = match &res.rows[0][0] {
                    Value::Null => "NULL".to_string(),
                    Value::Text(s) => s.clone(),
                    other => panic!("{expr}: {other:?}"),
                };
                (cols[0].ty.to_string(), value)
            })
            .collect()
    }

    fn check_typed(from: &str, cases: &[(&str, &str, &str)]) {
        let engine = Engine::new(PartitionStore::in_memory());
        let exprs: Vec<&str> = cases.iter().map(|c| c.0).collect();
        let got = typed(&engine, from, &exprs);
        for ((expr, ty, value), got) in cases.iter().zip(got) {
            assert_eq!(got, ((*ty).to_string(), (*value).to_string()), "{expr}");
        }
    }

    /// A `DATE` plus or minus a number of scale 0 is that many days, recorded
    /// on Snowflake 2026-12-23.
    #[test]
    fn date_plus_or_minus_a_whole_number_is_a_date() {
        check_typed(
            "from (select cast('2024-05-17' as date) d, cast(2 as decimal(38,0)) i, \
             cast(2024 as decimal(4,0)) y, cast(null as decimal(38,0)) nn)",
            &[
                ("d + i", "DATE", "2024-05-19"),
                ("d - i", "DATE", "2024-05-15"),
                ("i + d", "DATE", "2024-05-19"),
                ("d + (y + 1) - 2024", "DATE", "2024-05-18"),
                ("d + nn", "DATE", "NULL"),
                ("d - extract(day from d) + 1", "DATE", "2024-05-01"),
                ("d - day(d) + 1", "DATE", "2024-05-01"),
                ("d - date_part('dow', d)", "DATE", "2024-05-12"),
                ("d + dayofweek(d)", "DATE", "2024-05-22"),
                ("d + 1", "DATE", "2024-05-18"),
                (
                    "cast('2024-06-01' as date) - extract(day from d)",
                    "DATE",
                    "2024-05-15",
                ),
            ],
        );
    }

    /// Expressions around an `AVG` see its final type, recorded on Snowflake
    /// 2026-12-23.
    #[test]
    fn expressions_over_an_average_see_its_type() {
        check_typed(
            "from (select cast(2022 as decimal(4,0)) y union all select cast(2023 as decimal(4,0)) \
             union all select cast(2023 as decimal(4,0)))",
            &[
                ("avg(y)", "NUMBER(22,6)", "2022.666667"),
                ("avg(y) - 1", "NUMBER(23,6)", "2021.666667"),
                ("avg(y) + 0", "NUMBER(23,6)", "2022.666667"),
                ("avg(y) * 2", "NUMBER(23,6)", "4045.333334"),
                ("avg(y) / 2", "NUMBER(28,12)", "1011.333333500000"),
                ("coalesce(avg(y), 0)", "NUMBER(22,6)", "2022.666667"),
                ("iff(true, avg(y), 0)", "NUMBER(22,6)", "2022.666667"),
                ("abs(avg(y))", "NUMBER(22,6)", "2022.666667"),
                ("avg(distinct y) - 1", "NUMBER(20,3)", "2021.500"),
            ],
        );
    }

    /// A window `AVG` over a whole partition or a `ROWS` frame has 3 more
    /// places, cut; a cumulative one has the aggregate's type, recorded on
    /// Snowflake 2026-12-23.
    #[test]
    fn window_averages_follow_their_frame() {
        check_typed(
            "from (select cast(2022 as decimal(4,0)) y, 1 k union all select cast(2023 as decimal(4,0)), 2 \
             union all select cast(2023 as decimal(4,0)), 3) order by 1 desc",
            &[
                ("avg(y) over ()", "NUMBER(19,3)", "2022.666"),
                ("avg(y) over () - 1", "NUMBER(20,3)", "2021.666"),
                ("coalesce(avg(y) over (), 0)", "NUMBER(19,3)", "2022.666"),
                (
                    "avg(y) over (order by k rows between unbounded preceding and unbounded following)",
                    "NUMBER(19,3)",
                    "2022.666",
                ),
                (
                    "avg(y) over (order by k desc)",
                    "NUMBER(22,6)",
                    "2023.000000",
                ),
            ],
        );
    }

    #[test]
    fn factorial_takes_a_number() {
        check_typed(
            "from (select cast(2.5 as decimal(2,1)) x, cast('2024-05-17' as date) d)",
            &[
                ("cast(factorial(x) as bigint)", "NUMBER(38,0)", "6"),
                (
                    "cast(factorial(extract(day from d)) as bigint)",
                    "NUMBER(38,0)",
                    "355687428096000",
                ),
            ],
        );
    }

    /// `MEDIAN` of `NUMBER(p,s)` is `NUMBER(p+3,s+3)`, recorded on Snowflake
    /// 2026-12-23.
    #[test]
    fn median_has_three_more_places() {
        check_typed(
            "from (select cast(2022 as decimal(4,0)) y union all select cast(2023 as decimal(4,0)))",
            &[
                ("median(y)", "NUMBER(7,3)", "2022.500"),
                ("median(y) - 1", "NUMBER(8,3)", "2021.500"),
                ("median(distinct y)", "NUMBER(7,3)", "2022.500"),
            ],
        );
        check_typed(
            "from (select cast(2022 as decimal(4,0)) y union all select cast(2023 as decimal(4,0))) limit 1",
            &[("median(y) over ()", "NUMBER(7,3)", "2022.500")],
        );
    }

    #[test]
    fn a_number_converts_to_a_boolean() {
        check_typed(
            "from (select cast(2 as decimal(38,0)) i, cast(0.00 as decimal(10,2)) z, \
             cast('2024-05-17' as date) d)",
            &[
                ("cast(i as boolean)", "BOOLEAN", "true"),
                ("cast(z as boolean)", "BOOLEAN", "false"),
                ("cast(extract(day from d) as boolean)", "BOOLEAN", "true"),
            ],
        );
    }

    /// A number beside a `FLOAT` is a `FLOAT`, recorded on Snowflake
    /// 2026-12-23.
    #[test]
    fn a_number_beside_a_float_is_a_float() {
        check_typed(
            "from (select cast(1e30 as double) f, cast(2024 as decimal(4,0)) y)",
            &[
                ("coalesce(y, f)", "FLOAT", "2024"),
                ("coalesce(f, y)", "FLOAT", "1e+30"),
                ("nvl(y, f)", "FLOAT", "2024"),
                ("iff(false, y, f)", "FLOAT", "1e+30"),
                (
                    "snowmock_case(case when true then y else f end)",
                    "FLOAT",
                    "2024",
                ),
                ("greatest(y, f)", "FLOAT", "1e+30"),
                ("least(y, f)", "FLOAT", "2024"),
                ("y = f", "BOOLEAN", "false"),
                ("y < f", "BOOLEAN", "true"),
                ("y in (f)", "BOOLEAN", "false"),
                ("y between 0 and f", "BOOLEAN", "true"),
                (
                    "snowmock_case(case y when f then 1 else 0 end)",
                    "NUMBER(1,0)",
                    "0",
                ),
                ("nullif(y, f) is null", "BOOLEAN", "false"),
            ],
        );
        let engine = Engine::new(PartitionStore::in_memory());
        for q in [
            "select cast(1 as decimal(4,0)) in (select cast(1e30 as double))",
            "select cast(1e30 as double) in (select cast(1 as decimal(4,0)))",
            "select 1 from (select cast(1 as decimal(4,0)) y) a \
             join (select cast(1e30 as double) f) b on a.y < b.f",
        ] {
            engine
                .query(q, vec![], T0)
                .unwrap_or_else(|e| panic!("{q}: {e:?}"));
        }
    }

    /// A whole `NUMBER` cast to a timestamp counts seconds, as recorded on
    /// Snowflake 2026-12-23; a date part was an integer, which the engine
    /// converted right.
    #[test]
    fn a_whole_number_cast_to_a_timestamp_counts_seconds() {
        let engine = Engine::new(PartitionStore::in_memory());
        for (from, x) in [
            ("from (select cast(3 as decimal(2,0)) x)", "x"),
            (
                "from (select cast('2024-05-03' as date) d)",
                "extract(day from d)",
            ),
            (
                "from (select extract(day from cast('2024-05-03' as date)) x union all select 3)",
                "x",
            ),
        ] {
            let expr = format!("extract(epoch_second from cast({x} as timestamp))");
            let got = typed(&engine, from, &[&expr]);
            assert_eq!(got[0].1, "3", "{expr} {from}");
            // `::TIMESTAMP_LTZ` as the rewrite gives it to the engine.
            let ltz = format!(
                "extract(epoch_second from \
                 snowmock_timestamp_scale(snowmock_to_ltz({x}), 9, true))"
            );
            let got = typed(&engine, from, &[&ltz]);
            assert_eq!(got[0].1, "3", "{ltz} {from}");
        }
    }

    /// Recorded on Snowflake 2026-12-25 (#301).
    #[test]
    fn a_number_has_no_try_cast_to_a_timestamp() {
        let engine = Engine::new(PartitionStore::in_memory());
        // A `FLOAT` has no cast to a timestamp under `TRY_CAST` at all (recorded
        // 2027-01-01, #1716).
        for (x, code) in [
            ("cast(5 as decimal(5,0))", "001065"),
            ("5", "001065"),
            ("cast(5 as double)", "001007"),
        ] {
            for cast in [
                format!("try_cast({x} as timestamp)"),
                format!("snowmock_timestamp_scale(snowmock_try_to_ltz({x}), 9, true)"),
            ] {
                let error = engine.query(&format!("select {cast}"), vec![], T0);
                assert_eq!(error.unwrap_err().code, code, "{cast}");
            }
        }
    }

    /// The doubles `expr` gives over the set operation `source`, sorted.
    fn doubles(engine: &Engine, source: &str, expr: &str) -> Vec<String> {
        let q =
            format!("with u as ({source}) select cast(cast({expr} as double) as varchar) from u");
        let res = engine
            .query(&q, vec![], T0)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
        res.rows
            .iter()
            .map(|row| match &row[0] {
                Value::Text(s) => s.clone(),
                Value::Null => "NULL".to_string(),
                other => panic!("{q}: {other:?}"),
            })
            .collect()
    }

    /// What is computed above a set operation of a `FLOAT` and a `NUMBER`
    /// column must not round its operand.
    #[test]
    fn arithmetic_over_a_set_of_floats_and_numbers_keeps_fractions() {
        const F: &str = "select cast(0.25 as double) x union all select cast(2.5 as double)";
        const N: &str =
            "select cast(1.5 as decimal(10,2)) x union all select cast(2.5 as decimal(10,2))";
        let engine = Engine::new(PartitionStore::in_memory());
        let union = format!("{F} union all {N}");
        let reversed = format!("{N} union all {F}");
        let with_null = format!("{union} union all select null");
        let with_zero = format!("{union} union all select 0");
        let intersect = format!("select * from ({F}) intersect select * from ({N})");
        let except = format!("select * from ({F}) except select * from ({N})");
        let cases: &[(&str, &str, &[&str])] = &[
            (&union, "x + 1", &["1.25", "2.5", "3.5", "3.5"]),
            (&union, "x - 1", &["-0.75", "0.5", "1.5", "1.5"]),
            (&union, "x * x", &["0.0625", "2.25", "6.25", "6.25"]),
            (&union, "x / 2", &["0.125", "0.75", "1.25", "1.25"]),
            (&union, "x % 2", &["0.25", "0.5", "0.5", "1.5"]),
            (&reversed, "x / 2", &["0.125", "0.75", "1.25", "1.25"]),
            (&with_null, "x + 1", &["1.25", "2.5", "3.5", "3.5", "NULL"]),
            (&with_zero, "x + 1", &["1", "1.25", "2.5", "3.5", "3.5"]),
            (&intersect, "x / 2", &["1.25"]),
            (&except, "x / 2", &["0.125"]),
        ];
        for (source, expr, expected) in cases {
            let mut got = doubles(&engine, source, expr);
            got.sort();
            // Sorted here: the engine can't order by a computed column.
            assert_eq!(got, *expected, "{expr} over {source}");
        }
        for (expr, expected) in [
            ("max(x) + 1", "3.5"),
            ("sum(x * 2)", "13.5"),
            ("sum(x - 1)", "2.75"),
            ("sum(x) * 2", "13.5"),
            ("avg(x) * 4", "6.75"),
            ("median(x) * 2", "4"),
        ] {
            let got = doubles(&engine, &union, expr);
            assert_eq!(got, [expected], "{expr}");
        }
        let res = engine
            .query(
                &format!("select x from ({union}) where x / 2 = 0.125"),
                vec![],
                T0,
            )
            .unwrap();
        assert_eq!(res.rows.len(), 1);
    }

    /// A string beside a number in a set operation is converted to a number
    /// (recorded 2026-12-26, #231).
    #[test]
    fn a_set_operation_converts_a_string_to_a_number() {
        const T: &str = "select cast('3.123456789' as varchar) v";
        const I: &str = "select cast(1 as int) v";
        const N: &str = "select cast(2.5 as decimal(10,2)) v";
        const F: &str = "select cast(1.5 as double) v";
        let engine = Engine::new(PartitionStore::in_memory());
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        let run = |sql: &str| {
            let res = engine
                .query(sql, vec![], T0)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            let mut rows: Vec<Value> = res.rows.into_iter().map(|mut r| r.remove(0)).collect();
            rows.sort_by_key(|v| format!("{v:?}"));
            (res.columns[0].ty.to_string(), rows)
        };
        for (sql, ty) in [
            (format!("{I} union all {T}"), "NUMBER(38,5)"),
            (format!("{T} union {I}"), "NUMBER(38,5)"),
            (format!("{N} union all {T}"), "NUMBER(18,5)"),
            (format!("{F} union all {T}"), "FLOAT"),
            (format!("{T} union all {I} union all {F}"), "FLOAT"),
            (
                format!("{T} union all {I} union all select cast(1 as decimal(19,9))"),
                "NUMBER(38,9)",
            ),
            (format!("{I} union all select '2.50'"), "NUMBER(38,1)"),
            ("select 1 v union all select '1e3'".into(), "NUMBER(4,0)"),
            (
                "select 1 v union all select ' -0.50 '".into(),
                "NUMBER(18,5)",
            ),
            (
                "select '0.1234567' v union all select 12".into(),
                "NUMBER(9,7)",
            ),
            (
                "select 1 v union all select cast(null as varchar) union all select '2.25'".into(),
                "NUMBER(3,2)",
            ),
        ] {
            assert_eq!(run(&sql).0, ty, "{sql}");
        }
        assert_eq!(
            run(&format!("{I} union all {T}")).1,
            [n(100_000, 5), n(312_346, 5)]
        );
        assert_eq!(
            run(&format!(
                "{T} intersect select cast(3.123456789 as decimal(19,9))"
            ))
            .1,
            [n(3_123_456_789, 9)]
        );
        assert_eq!(run(&format!("{T} except {N}")).1, [n(312_346, 5)]);
        for sql in [
            "select 1 v union all select 'a'",
            "select 1 v union all select ''",
            "select 1 v union all select cast('a' as varchar)",
        ] {
            let err = engine.query(sql, vec![], T0).unwrap_err();
            assert_eq!(err.code, "100038", "{sql}: {err:?}");
        }
        // What is written around the column gets the number as text.
        let text = |v: &str| Value::Text(v.into());
        let around = format!("from ({I} union all {T})");
        assert_eq!(
            run(&format!("select upper(v) {around}")).1,
            [text("1.00000"), text("3.12346")]
        );
        assert_eq!(
            run(&format!("select v || 'x' {around} where v = 1")).1,
            [text("1.00000x")]
        );
        assert_eq!(
            run(&format!("select upper(max(v)) {around}")).1,
            [text("3.12346")]
        );
        assert_eq!(run(&format!("select sum(v) {around}")).1, [n(412_346, 5)]);
    }

    /// A `FLOAT` place of `ROUND` and `TRUNC`, and a fraction over a `FLOAT`,
    /// is a real exponent (recorded 2026-12-19 and 2026-12-26, #251).
    #[test]
    fn round_and_trunc_take_a_float_place_as_an_exponent() {
        let engine = Engine::new(PartitionStore::in_memory());
        for (expr, want) in [
            ("round(1.234, cast(1.6 as double))", 1.230_824_351_439_694),
            ("trunc(1.234, cast(1.5 as double))", 1.233_288_287_465_667_9),
            ("round(-1.234, cast(1.6 as double))", -1.230_824_351_439_694),
            ("round(1234.5, cast(-1.5 as double))", 1_233.288_287_465_668),
            (
                "round(123.456, cast(-0.5 as double))",
                123.328_828_746_566_78,
            ),
            ("round(5, cast(0.5 as double))", 5.059_644_256_269_407),
            ("round('1.234', cast(1.6 as double))", 1.230_824_351_439_694),
            ("round(cast(1.234 as double), 1.6)", 1.230_824_351_439_694),
            ("round(cast(1.005 as double), cast(2 as double))", 1.0),
            ("trunc(cast(0.29 as double), cast(2 as double))", 0.28),
            ("round(1234567.5, cast(-2 as double))", 1_234_600.0),
        ] {
            let res = engine
                .query(&format!("select {expr}"), vec![], T0)
                .unwrap_or_else(|e| panic!("{expr}: {e:?}"));
            assert_eq!(res.rows[0][0], Value::Float(want), "{expr}");
        }
        for places in ["3e10", "-3e10", "400", "-400"] {
            let sql = format!("select round(1.234, cast({places} as double))");
            let res = engine.query(&sql, vec![], T0).unwrap();
            let Value::Float(got) = res.rows[0][0] else {
                panic!("{sql}: {:?}", res.rows);
            };
            assert!(got.is_nan(), "{sql}: {got}");
        }
        // The place is computed once for a row.
        let res = engine
            .query(
                "select count(*) from (select round(1.234, cast(uniform(2, 3, random()) \
                 as double)) r from table(generator(rowcount => 100))) where r not in (1.23, 1.234)",
                vec![],
                T0,
            );
        if let Ok(res) = res {
            assert_eq!(
                res.rows[0][0],
                Value::Number {
                    unscaled: 0,
                    scale: 0
                }
            );
        }
        for value in ["true", "cast('2026-01-01' as timestamp)"] {
            let sql = format!("select round({value}, cast(1.5 as double))");
            assert!(engine.query(&sql, vec![], T0).is_err(), "{sql}");
        }
        let res = engine
            .query("select round(1.234, cast(null as double))", vec![], T0)
            .unwrap();
        assert_eq!(res.rows[0][0], Value::Null);
    }

    /// `AVG(DISTINCT x)` has the type of a window `AVG`, cut (recorded
    /// 2026-12-25 and 2026-12-26, #484).
    #[test]
    fn avg_distinct_has_three_more_places_cut() {
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (select 0 x union all select 2 union all select 3 union all select 3)";
        for (expr, ty, unscaled, scale) in [
            ("avg(distinct x)", "NUMBER(38,3)", 1_666, 3),
            ("avg(distinct -x)", "NUMBER(38,3)", -1_666, 3),
            (
                "avg(distinct cast(x as decimal(10,2)))",
                "NUMBER(25,5)",
                166_666,
                5,
            ),
        ] {
            let res = engine
                .query(&format!("select {expr} {from}"), vec![], T0)
                .unwrap_or_else(|e| panic!("{expr}: {e:?}"));
            assert_eq!(res.columns[0].ty.to_string(), ty, "{expr}");
            assert_eq!(res.rows[0][0], Value::Number { unscaled, scale }, "{expr}");
        }
        let sql = "select avg(distinct cast(1.5 as decimal(38,35)))";
        let err = engine.query(sql, vec![], T0).unwrap_err();
        assert_eq!(err.code, "100046", "{err:?}");
        let sql = format!("select avg(distinct cast(x as decimal(38,37))) {from}");
        let err = engine.query(&sql, vec![], T0).unwrap_err();
        assert_eq!(err.code, "001814", "{err:?}");
    }

    /// A tuple `IN` compares part by part, as Snowflake does (recorded
    /// 2026-12-26, #303).
    #[test]
    fn a_tuple_in_list_compares_part_by_part() {
        let engine = Engine::new(PartitionStore::in_memory());
        let from = "from (select cast('2024-01-02 00:00:00' as timestamp) n, \
                    cast('2024-01-02' as date) d, 3 id, cast(null as int) z)";
        let (yes, no, null) = (Value::Boolean(true), Value::Boolean(false), Value::Null);
        for (expr, want) in [
            ("(n, id) in (struct(d, 3))", &yes),
            ("(d, id) in (struct(n, 3))", &yes),
            ("(id, 1) in (struct(3, z))", &null),
            ("(id, 1) not in (struct(3, z))", &null),
            ("(id, 1) in (struct(4, z))", &no),
            ("(id, 1) not in (struct(4, z), struct(3, 2))", &yes),
            ("(id, 1) in (struct(3, z), struct(3, 1))", &yes),
            ("(id, z) in (struct(3, 1))", &null),
        ] {
            let sql = format!(
                "select {} {from}",
                expr.replace("(n, id)", "struct(n, id)")
                    .replace("(d, id)", "struct(d, id)")
                    .replace("(id, 1)", "struct(id, 1)")
                    .replace("(id, z)", "struct(id, z)")
            );
            let res = engine
                .query(&sql, vec![], T0)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            assert_eq!(&res.rows[0][0], want, "{expr}");
        }
    }

    /// `MEDIAN` reads every value, or fails as Snowflake does (recorded
    /// 2026-12-23).
    #[test]
    fn median_drops_no_value() {
        let from = |ty: &str, values: &[&str]| {
            let rows: Vec<String> = values
                .iter()
                .map(|v| format!("select cast('{v}' as {ty}) x"))
                .collect();
            format!("from ({})", rows.join(" union all "))
        };
        let engine = Engine::new(PartitionStore::in_memory());
        let nines = "10000000000000000000000000000000000";
        let thirty = "30000000000000000000000000000000000";
        for (ty, values, expected) in [
            ("decimal(38,0)", &["1", "2"][..], "1.500"),
            (
                "decimal(38,0)",
                &[nines, thirty],
                "20000000000000000000000000000000000.000",
            ),
            (
                "decimal(36,34)",
                &["1", "2"],
                "1.5000000000000000000000000000000000000",
            ),
        ] {
            let got = typed(&engine, &from(ty, values), &["median(x)"]);
            assert_eq!(got[0].1, expected, "{ty} {values:?}");
        }
        let big = [
            "1",
            "2",
            "5000000000000000.5",
            "6000000000000000.5",
            "7000000000000000.5",
        ];
        for (ty, values, code) in [
            ("decimal(38,20)", &big[..], "100046"),
            ("decimal(36,35)", &["1", "2"], "100046"),
            ("decimal(38,37)", &["1", "2", "3"], "001814"),
        ] {
            let q = format!("select median(x) {}", from(ty, values));
            let err = engine.query(&q, vec![], T0).unwrap_err();
            assert_eq!(err.code, code, "{q}: {err:?}");
        }
    }

    #[test]
    fn describe_plans_without_reading_partitions() {
        let engine = Engine::new(PartitionStore::in_memory());
        let mut input = table(&[]);
        input.partitions.push(PartitionMeta {
            path: "partitions/does-not-exist.parquet".into(),
            row_count: 1,
            bytes: 1,
            created_on: snowmock_core::Timestamp::from_micros(0),
            columns: vec![],
        });
        let sql = r#"SELECT "NAME" AS "NAME", "ID" + 1 AS "NEXT" FROM "DB"."S"."T""#;
        assert!(
            engine.query(sql, vec![input.clone()], T0).is_err(),
            "query reads the partition"
        );
        let described = engine.describe(sql, vec![input.clone()], T0).unwrap();
        assert_eq!(
            pairs(&described)[0],
            ("NAME".to_string(), cols()[2].ty),
            "declared type kept"
        );
        assert_eq!(described[1].name, "NEXT");
        let err = engine
            .describe(
                r#"SELECT "NOPE" AS "NOPE" FROM "DB"."S"."T""#,
                vec![input],
                T0,
            )
            .unwrap_err();
        assert_eq!(err.code, "000904");
    }
}
