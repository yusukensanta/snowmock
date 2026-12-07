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
//!
//! The API is synchronous, like the service that calls it. DataFusion and the
//! object store are async, so the engine owns a small Tokio runtime and waits
//! for each job over a channel; that works from any thread without nesting
//! runtimes. Callers in async code should call it from a blocking task.

use std::sync::{Arc, Mutex, mpsc};

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch, new_null_array};
use arrow::compute::{CastOptions, cast_with_options, concat_batches};
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Field, Float32Type, Float64Type, Int8Type, Int16Type,
    Int32Type, Int64Type, Schema, SchemaRef, Time64NanosecondType, TimeUnit,
    TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
    TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::catalog::{MemoryCatalogProvider, MemorySchemaProvider};
use datafusion::datasource::MemTable;
use datafusion::error::DataFusionError;
use datafusion::prelude::{SessionConfig, SessionContext};
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_storage::{PartitionInfo, PartitionStore};

/// A table column, as the engine needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSpec {
    /// Canonical name.
    pub name: String,
    /// Declared type.
    pub ty: SfType,
    /// Whether NULL is allowed.
    pub nullable: bool,
}

/// One table a query reads: its fully qualified name, columns and the
/// partitions of the version to read.
#[derive(Debug, Clone)]
pub struct TableInput {
    /// `[database, schema, table]`, canonical.
    pub name: [String; 3],
    /// Columns in table order.
    pub columns: Vec<ColumnSpec>,
    /// Partition paths, in table-version order.
    pub partitions: Vec<String>,
}

/// A query result.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    /// Output columns: name and Snowflake type.
    pub columns: Vec<(String, SfType)>,
    /// Rows.
    pub rows: Vec<Vec<Value>>,
}

/// What an INSERT wrote.
#[derive(Debug, Clone)]
pub struct Inserted {
    /// Rows inserted.
    pub rows: u64,
    /// New partitions, for the catalog.
    pub partitions: Vec<PartitionInfo>,
}

/// The execution engine (see the crate docs).
pub struct Engine {
    /// Started on first use, so creating an engine cannot fail.
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    storage: PartitionStore,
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
        }
    }

    fn run<T: Send + 'static>(
        &self,
        job: impl Future<Output = SfResult<T>> + Send + 'static,
    ) -> SfResult<T> {
        let (tx, rx) = mpsc::channel();
        {
            let mut guard = self
                .runtime
                .lock()
                .map_err(|_| SfError::internal("engine runtime poisoned"))?;
            if guard.is_none() {
                *guard = Some(
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .thread_name("snowmock-exec")
                        .enable_all()
                        .build()
                        .map_err(|e| SfError::internal(format!("engine runtime: {e}")))?,
                );
            }
            let rt = guard
                .as_ref()
                .ok_or_else(|| SfError::internal("engine runtime missing"))?;
            rt.spawn(async move {
                let _ = tx.send(job.await);
            });
        }
        rx.recv()
            .map_err(|_| SfError::internal("engine job panicked"))?
    }

    /// Runs `sql` (already normalised) over `tables`.
    ///
    /// # Errors
    /// Snowflake-style errors for unknown columns and functions; `SNOWMOCK-0001`
    /// for what the engine cannot run yet.
    pub fn query(&self, sql: &str, tables: Vec<TableInput>) -> SfResult<QueryResult> {
        let storage = self.storage.clone();
        let sql = sql.to_string();
        self.run(async move {
            let ctx = context(&storage, &tables).await?;
            let (schema, batches) = collect(&ctx, &sql).await?;
            result(&schema, &batches, &tables)
        })
    }

    /// Runs `source_sql` and writes its rows into new partitions shaped like
    /// `target` (the table's columns, in order). `positions[i]` is the target
    /// column index for source column `i`; target columns no source column
    /// maps to are NULL.
    ///
    /// # Errors
    /// `002020` when the source has the wrong number of columns, `100038` /
    /// `100037` / `100040` when a value does not convert, `100074` for a too
    /// long string, `100072` for NULL in a NOT NULL column.
    pub fn insert(
        &self,
        target: Vec<ColumnSpec>,
        positions: Vec<usize>,
        source_sql: &str,
        tables: Vec<TableInput>,
    ) -> SfResult<Inserted> {
        let storage = self.storage.clone();
        let sql = source_sql.to_string();
        self.run(async move {
            let ctx = context(&storage, &tables).await?;
            let (schema, batches) = collect(&ctx, &sql).await?;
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
            let source = concat_batches(&schema, &batches)
                .map_err(|e| SfError::internal(format!("concat: {e}")))?;
            let batch = shape(&target, &positions, &source)?;
            let rows = u64::try_from(batch.num_rows()).unwrap_or(u64::MAX);
            let partitions = storage.write(&batch).await?;
            Ok(Inserted { rows, partitions })
        })
    }
}

/// The Arrow type a column is stored as.
///
/// # Errors
/// `SNOWMOCK-0001` for types tables cannot hold yet.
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
        SfType::TimestampNtz { .. } => DataType::Timestamp(TimeUnit::Nanosecond, None),
        SfType::TimestampLtz { .. } => {
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()))
        }
        other => {
            return Err(SfError::not_supported(format!(
                "{other} columns in table data (planned)"
            )));
        }
    })
}

fn table_schema(columns: &[ColumnSpec]) -> SfResult<SchemaRef> {
    Ok(Arc::new(Schema::new(
        columns
            .iter()
            .map(|c| Ok(Field::new(&c.name, arrow_type(c.ty)?, true)))
            .collect::<SfResult<Vec<_>>>()?,
    )))
}

/// A DataFusion session with every input table registered under its
/// three-part name, holding the rows of its partitions.
async fn context(storage: &PartitionStore, tables: &[TableInput]) -> SfResult<SessionContext> {
    let config = SessionConfig::new()
        .set_bool("datafusion.sql_parser.enable_ident_normalization", false)
        .set_str("datafusion.sql_parser.dialect", "snowflake");
    let ctx = SessionContext::new_with_config(config);
    for t in tables {
        let schema = table_schema(&t.columns)?;
        let mut batches = Vec::new();
        for path in &t.partitions {
            for b in storage.read(path).await? {
                // Same columns; re-wrap so the schema (nullability, metadata)
                // is exactly the table's.
                batches.push(
                    RecordBatch::try_new(schema.clone(), b.columns().to_vec())
                        .map_err(|e| SfError::internal(format!("partition {path}: {e}")))?,
                );
            }
        }
        let table = MemTable::try_new(schema, vec![batches])
            .map_err(|e| SfError::internal(format!("mem table: {e}")))?;
        let [db, sc, name] = &t.name;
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
    }
    Ok(ctx)
}

async fn collect(ctx: &SessionContext, sql: &str) -> SfResult<(SchemaRef, Vec<RecordBatch>)> {
    let df = ctx.sql(sql).await.map_err(|e| engine_error(&e))?;
    let schema: SchemaRef = Arc::new(df.schema().as_arrow().clone());
    let batches = df.collect().await.map_err(|e| engine_error(&e))?;
    Ok((schema, batches))
}

/// Maps engine errors to Snowflake's where there is a clear equivalent.
fn engine_error(e: &DataFusionError) -> SfError {
    let text = e.to_string();
    if let Some(rest) = text.split("No field named ").nth(1) {
        let name = rest
            .split(['.', ' '])
            .next()
            .unwrap_or(rest)
            .trim_matches('"');
        return SfError::new(
            "000904",
            "42000",
            format!(
                "SQL compilation error: error line 0 at position 0\ninvalid identifier '{name}'"
            ),
        );
    }
    if text.contains("Invalid function") {
        let name = text.split('\'').nth(1).unwrap_or("?").to_ascii_uppercase();
        return SfError::new(
            "002140",
            "42601",
            format!("SQL compilation error:\nUnknown function {name}"),
        );
    }
    SfError::not_supported(format!("this query in the engine ({text})"))
}

/// Converts a result to snowmock values. A column that is a plain table
/// column (same name, same Arrow type) keeps its declared type.
fn result(
    schema: &SchemaRef,
    batches: &[RecordBatch],
    tables: &[TableInput],
) -> SfResult<QueryResult> {
    let columns = schema
        .fields()
        .iter()
        .map(|f| {
            let declared = tables
                .iter()
                .flat_map(|t| &t.columns)
                .find(|c| {
                    c.name == *f.name() && arrow_type(c.ty).is_ok_and(|a| a == *f.data_type())
                })
                .map(|c| c.ty);
            Ok((
                f.name().clone(),
                declared.map_or_else(|| sf_type_of(f.data_type()), Ok)?,
            ))
        })
        .collect::<SfResult<Vec<_>>>()?;
    let mut rows = Vec::new();
    for b in batches {
        for i in 0..b.num_rows() {
            rows.push(
                b.columns()
                    .iter()
                    .map(|col| value_at(col, i))
                    .collect::<SfResult<Vec<_>>>()?,
            );
        }
    }
    Ok(QueryResult { columns, rows })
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
        DataType::Timestamp(_, None) => SfType::TimestampNtz { scale: 9 },
        DataType::Timestamp(_, Some(_)) => SfType::TimestampLtz { scale: 9 },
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

/// One cell as a snowmock value.
fn value_at(col: &ArrayRef, i: usize) -> SfResult<Value> {
    if col.is_null(i) {
        return Ok(Value::Null);
    }
    let int = |v: i128| Value::Number {
        unscaled: v,
        scale: 0,
    };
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
        other => return Err(SfError::not_supported(format!("result type {other}"))),
    })
}

/// Snowflake's error for a value that does not convert to `ty`.
fn conversion_error(ty: SfType, sample: &str) -> SfError {
    let (code, what) = match ty {
        SfType::Boolean => ("100037", "Boolean value"),
        SfType::Date => ("100040", "Date"),
        SfType::Time { .. } => ("100108", "Time"),
        SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } | SfType::TimestampTz { .. } => {
            ("100035", "Timestamp")
        }
        _ => ("100038", "Numeric value"),
    };
    SfError::new(
        code,
        "22018",
        format!("{what} '{sample}' is not recognized"),
    )
}

/// Casts the source columns into a batch shaped like `target`.
fn shape(
    target: &[ColumnSpec],
    positions: &[usize],
    source: &RecordBatch,
) -> SfResult<RecordBatch> {
    let schema = table_schema(target)?;
    let rows = source.num_rows();
    let mut columns: Vec<ArrayRef> = schema
        .fields()
        .iter()
        .map(|f| new_null_array(f.data_type(), rows))
        .collect();
    let strict = CastOptions {
        safe: false,
        ..CastOptions::default()
    };
    for (src_idx, &dst_idx) in positions.iter().enumerate() {
        let spec = &target[dst_idx];
        let to = schema.field(dst_idx).data_type();
        let from = source.column(src_idx);
        let cast = cast_with_options(from, to, &strict).map_err(|_| {
            // Find the first offending value for the message.
            let sample = (0..from.len())
                .find(|&i| {
                    from.is_valid(i) && cast_with_options(&from.slice(i, 1), to, &strict).is_err()
                })
                .and_then(|i| {
                    arrow::util::display::ArrayFormatter::try_new(
                        from.as_ref(),
                        &arrow::util::display::FormatOptions::default(),
                    )
                    .ok()
                    .map(|f| f.value(i).to_string())
                })
                .unwrap_or_default();
            conversion_error(spec.ty, &sample)
        })?;
        if let SfType::Varchar { length } = spec.ty {
            let strings = cast.as_string::<i32>();
            if let Some(long) = strings
                .iter()
                .flatten()
                .find(|s| s.chars().count() > usize::try_from(length).unwrap_or(usize::MAX))
            {
                return Err(SfError::new(
                    "100074",
                    "22000",
                    format!("String '{long}' is too long and would be truncated"),
                ));
            }
        }
        columns[dst_idx] = cast;
    }
    for (spec, col) in target.iter().zip(&columns) {
        if !spec.nullable && col.null_count() > 0 {
            return Err(SfError::new(
                "100072",
                "22000",
                format!("NULL result in a non-nullable column '{}'", spec.name),
            ));
        }
    }
    RecordBatch::try_new(schema, columns).map_err(|e| SfError::internal(format!("batch: {e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn cols() -> Vec<ColumnSpec> {
        vec![
            ColumnSpec {
                name: "ID".into(),
                ty: SfType::Number {
                    precision: 10,
                    scale: 0,
                },
                nullable: false,
            },
            ColumnSpec {
                name: "PRICE".into(),
                ty: SfType::Number {
                    precision: 10,
                    scale: 2,
                },
                nullable: true,
            },
            ColumnSpec {
                name: "NAME".into(),
                ty: SfType::Varchar { length: 5 },
                nullable: true,
            },
            ColumnSpec {
                name: "DAY".into(),
                ty: SfType::Date,
                nullable: true,
            },
        ]
    }

    fn table(partitions: Vec<String>) -> TableInput {
        TableInput {
            name: ["DB".into(), "S".into(), "T".into()],
            columns: cols(),
            partitions,
        }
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
                vec![],
            )
            .unwrap();
        assert_eq!(ins.rows, 3);
        assert_eq!(ins.partitions.len(), 2, "two rows per partition");
        let parts: Vec<String> = ins.partitions.iter().map(|p| p.path.clone()).collect();

        let res = engine
            .query(
                r#"SELECT "ID" AS "ID", "PRICE" AS "PRICE", "NAME" AS "NAME", "DAY" AS "DAY" FROM "DB"."S"."T" WHERE "ID" >= 2 ORDER BY "ID""#,
                vec![table(parts.clone())],
            )
            .unwrap();
        assert_eq!(
            res.columns,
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
                vec![table(parts)],
            )
            .unwrap();
        assert_eq!(agg.columns[0].1, SfType::INTEGER);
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
        let code =
            |sql: &str, pos: Vec<usize>| engine.insert(cols(), pos, sql, vec![]).unwrap_err().code;
        assert_eq!(
            code("VALUES ('1', 'x', 'a', NULL)", vec![0, 1, 2, 3]),
            "100038"
        );
        assert_eq!(
            code("VALUES ('1', '1', 'toolong', NULL)", vec![0, 1, 2, 3]),
            "100074"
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

    #[test]
    fn engine_errors_map_to_snowflake_codes() {
        let engine = Engine::new(PartitionStore::in_memory());
        let err = engine
            .query(
                r#"SELECT "NOPE" AS "NOPE" FROM "DB"."S"."T""#,
                vec![table(vec![])],
            )
            .unwrap_err();
        assert_eq!(err.code, "000904");
        assert!(err.message.contains("'NOPE'"), "{}", err.message);
        let err = engine
            .query(r#"SELECT no_such_fn(1) AS "X""#, vec![])
            .unwrap_err();
        assert_eq!(err.code, "002140");
    }
}
