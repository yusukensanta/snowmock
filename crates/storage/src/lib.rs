//! Immutable micro-partitions in an object store, with column statistics (storage layer).
//!
//! Snowflake stores every table as a list of immutable **micro-partitions**:
//! columnar files that are never modified, only added (by `INSERT`/`COPY`) or
//! replaced by new ones (by `UPDATE`/`DELETE`). For every partition the cloud
//! services layer keeps per-column statistics (min, max, null count) so queries
//! can skip partitions that cannot match. That is *pruning*, and it is why
//! Snowflake needs no indexes.
//!
//! snowmock does the same on a smaller scale:
//! - [`PartitionStore::write`] splits a batch of rows into partitions of at
//!   most `rows_per_partition` rows, writes each as one Parquet file under
//!   `partitions/` in an [`object_store`] (local files with `--data-dir`,
//!   memory otherwise), and returns a [`PartitionInfo`] with its statistics
//!   for the catalog to record.
//! - [`PartitionStore::read`] reads a partition back as Arrow record batches.
//! - [`PartitionStore::hold`] keeps rows that were never a file, such as those
//!   of an `INFORMATION_SCHEMA` view, readable like a partition for as long as
//!   one statement needs them ([`held`]).
//! - [`PartitionStore::stages`] gives the files of internal stages, which live
//!   in the same object store ([`stage`]).
//!
//! This crate knows nothing about tables or SQL; the catalog decides which
//! partitions make up a table version.

pub mod held;
pub mod stage;
pub mod unload;

use std::path::Path;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use arrow::compute::SortOptions;
use arrow::util::display::{ArrayFormatter, FormatOptions};
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use parquet::arrow::ArrowWriter;
/// The Arrow field metadata key whose value is written as the Parquet field id
/// and read back from it.
pub use parquet::arrow::PARQUET_FIELD_ID_META_KEY as FIELD_ID_KEY;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use snowmock_core::{SfError, SfResult};

/// Default rows per micro-partition. Real partitions hold 50–500 MB of data;
/// snowmock counts rows instead, so tests can create many small partitions.
pub const DEFAULT_ROWS_PER_PARTITION: usize = 100_000;

/// Statistics of one column in one partition. Values are rendered as text
/// (Arrow's display format), as the catalog stores them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnStats {
    /// The field's id ([`FIELD_ID_KEY`] in its metadata), 0 when it has none.
    pub id: u32,
    /// Column name.
    pub name: String,
    /// Smallest non-NULL value, if any.
    pub min: Option<String>,
    /// Largest non-NULL value, if any.
    pub max: Option<String>,
    /// Number of NULLs.
    pub null_count: u64,
}

/// What the catalog records about one written partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionInfo {
    /// Object path, e.g. `partitions/<uuid>.parquet`.
    pub path: String,
    /// Number of rows.
    pub row_count: u64,
    /// Size of the Parquet file in bytes.
    pub bytes: u64,
    /// Per-column statistics, in column order.
    pub columns: Vec<ColumnStats>,
}

/// How the rows of a table are in a partition's file, where they are not as the engine
/// holds them. It is asked for each partition alone.
pub trait FileForm: Sync {
    /// `rows`, those of one partition, as its file has them.
    ///
    /// # Errors
    /// When the file can't hold them.
    fn stored(&self, rows: &RecordBatch) -> SfResult<RecordBatch>;

    /// Row `at` of a column of the file as the text of a bound, if it has another text
    /// than Arrow's.
    fn bound(&self, column: &ArrayRef, at: usize) -> Option<String>;
}

/// Rows that a file has as they are.
struct AsTheyAre;

impl FileForm for AsTheyAre {
    fn stored(&self, rows: &RecordBatch) -> SfResult<RecordBatch> {
        Ok(rows.clone())
    }

    fn bound(&self, _column: &ArrayRef, _at: usize) -> Option<String> {
        None
    }
}

/// Micro-partitions in an object store.
#[derive(Debug, Clone)]
pub struct PartitionStore {
    store: Arc<dyn ObjectStore>,
    rows_per_partition: usize,
    held: held::Shelf,
}

fn storage_error(context: &str, e: impl std::fmt::Display) -> SfError {
    SfError::internal(format!("storage: {context}: {e}"))
}

impl PartitionStore {
    /// Partitions kept in memory (lost on restart).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            store: Arc::new(InMemory::new()),
            rows_per_partition: DEFAULT_ROWS_PER_PARTITION,
            held: held::Shelf::default(),
        }
    }

    /// Partitions stored as files under `dir`.
    ///
    /// # Errors
    /// When the directory cannot be created.
    pub fn local(dir: &Path) -> SfResult<Self> {
        std::fs::create_dir_all(dir).map_err(|e| storage_error("creating data dir", e))?;
        stage::adopt(dir);
        let fs = object_store::local::LocalFileSystem::new_with_prefix(dir)
            .map_err(|e| storage_error("opening data dir", e))?;
        Ok(Self {
            store: Arc::new(fs),
            rows_per_partition: DEFAULT_ROWS_PER_PARTITION,
            held: held::Shelf::default(),
        })
    }

    /// The staged files kept in the same object store (see [`stage`]).
    #[must_use]
    pub fn stages(&self) -> stage::StageStore {
        stage::StageStore::new(Arc::clone(&self.store))
    }

    /// Keeps `batch` in memory and readable with [`Self::read`] under the
    /// path of the returned [`held::Held`], until that is dropped.
    #[must_use]
    pub fn hold(&self, batch: RecordBatch) -> held::Held {
        self.held.hold(batch)
    }

    /// Sets the row target per partition (at least 1).
    #[must_use]
    pub fn with_rows_per_partition(mut self, rows: usize) -> Self {
        self.rows_per_partition = rows.max(1);
        self
    }

    /// Writes `batch` as one or more new partitions and returns what the
    /// catalog needs to know about each. An empty batch writes nothing.
    ///
    /// # Errors
    /// When encoding or the object store fails.
    pub async fn write(&self, batch: &RecordBatch) -> SfResult<Vec<PartitionInfo>> {
        self.write_as(batch, &AsTheyAre).await
    }

    /// [`Self::write`] with the rows of each partition as `form` has them.
    ///
    /// # Errors
    /// When `form`, encoding or the object store fails.
    pub async fn write_as(
        &self,
        batch: &RecordBatch,
        form: &dyn FileForm,
    ) -> SfResult<Vec<PartitionInfo>> {
        let mut out = Vec::new();
        let mut offset = 0;
        while offset < batch.num_rows() {
            let len = self.rows_per_partition.min(batch.num_rows() - offset);
            let rows = form.stored(&batch.slice(offset, len))?;
            out.push(self.write_one(&rows, form).await?);
            offset += len;
        }
        Ok(out)
    }

    async fn write_one(&self, batch: &RecordBatch, form: &dyn FileForm) -> SfResult<PartitionInfo> {
        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, batch.schema(), None)
            .map_err(|e| storage_error("parquet writer", e))?;
        writer
            .write(batch)
            .map_err(|e| storage_error("parquet write", e))?;
        writer
            .close()
            .map_err(|e| storage_error("parquet close", e))?;
        let path = format!("partitions/{}.parquet", uuid::Uuid::new_v4());
        let bytes = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        self.store
            .put(&ObjectPath::from(path.as_str()), PutPayload::from(buf))
            .await
            .map_err(|e| storage_error("object store put", e))?;
        Ok(PartitionInfo {
            path,
            row_count: u64::try_from(batch.num_rows()).unwrap_or(u64::MAX),
            bytes,
            columns: batch
                .schema()
                .fields()
                .iter()
                .zip(batch.columns())
                .map(|(f, col)| ColumnStats {
                    id: f
                        .metadata()
                        .get(FIELD_ID_KEY)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0),
                    ..column_stats(f.name(), col, form)
                })
                .collect(),
        })
    }

    /// Reads a partition back.
    ///
    /// # Errors
    /// When the object is missing or not valid Parquet.
    pub async fn read(&self, path: &str) -> SfResult<Vec<RecordBatch>> {
        if held::is_held(path) {
            return self.held.read(path);
        }
        let bytes = self
            .store
            .get(&ObjectPath::from(path))
            .await
            .map_err(|e| storage_error("object store get", e))?
            .bytes()
            .await
            .map_err(|e| storage_error("object store read", e))?;
        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes)
            .map_err(|e| storage_error("parquet open", e))?
            .build()
            .map_err(|e| storage_error("parquet reader", e))?;
        reader
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| storage_error("parquet read", e))
    }
}

/// Min, max and null count of one column, for any Arrow type that can be
/// ordered. Types that cannot be compared get no min/max, and neither does a
/// struct: a `VARIANT`, `OBJECT` or `ARRAY` is one (ADR 0012), and the order
/// of its text is not the order of its values. A struct that begins with a
/// timestamp is a `TIMESTAMP_TZ`: its order is that of this instant, whatever
/// the offset, so it has the smallest and the largest instant.
fn column_stats(name: &str, col: &ArrayRef, form: &dyn FileForm) -> ColumnStats {
    use arrow::datatypes::DataType;

    let null_count = u64::try_from(col.null_count()).unwrap_or(u64::MAX);
    let whole = col;
    let col = match whole.as_struct_opt().and_then(|s| s.columns().first()) {
        Some(first)
            if matches!(
                first.data_type(),
                DataType::Timestamp(..) | DataType::FixedSizeBinary(_)
            ) =>
        {
            first
        }
        _ => whole,
    };
    let ordered = !matches!(col.data_type(), DataType::Struct(_));
    let extremes = arrow::array::make_comparator(col, col, SortOptions::default())
        .ok()
        .filter(|_| ordered)
        .and_then(|cmp| {
            // What a NULL struct has in its fields is arbitrary.
            let mut non_null = (0..col.len()).filter(|&i| whole.is_valid(i) && col.is_valid(i));
            let first = non_null.next()?;
            let (mut lo, mut hi) = (first, first);
            for i in non_null {
                if cmp(i, lo).is_lt() {
                    lo = i;
                }
                if cmp(i, hi).is_gt() {
                    hi = i;
                }
            }
            Some((lo, hi))
        });
    let render = |i: usize| {
        if let Some(text) = form.bound(col, i) {
            return Some(text);
        }
        ArrayFormatter::try_new(col.as_ref(), &FormatOptions::default())
            .ok()
            .map(|f| f.value(i).to_string())
    };
    ColumnStats {
        id: 0,
        name: name.to_string(),
        min: extremes.and_then(|(lo, _)| render(lo)),
        max: extremes.and_then(|(_, hi)| render(hi)),
        null_count,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};

    use super::*;

    fn batch() -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("NOTE", DataType::Utf8, true),
        ]));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![5, 1, 9, 3, 7])),
                Arc::new(StringArray::from(vec![
                    Some("b"),
                    None,
                    Some("a"),
                    Some("c"),
                    None,
                ])),
            ],
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_struct_column_has_a_null_count_and_no_min_or_max() {
        use arrow::array::StructArray;
        use arrow::datatypes::Fields;

        let fields = Fields::from(vec![Field::new("variant", DataType::Utf8, true)]);
        let texts = StringArray::from(vec![Some("2"), None, Some("10")]);
        let nulls = texts.nulls().cloned();
        let column = StructArray::new(fields.clone(), vec![Arc::new(texts) as ArrayRef], nulls);
        let schema = Arc::new(Schema::new(vec![Field::new(
            "v",
            DataType::Struct(fields),
            true,
        )]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(column)]).unwrap();
        let store = PartitionStore::in_memory();
        let parts = store.write(&batch).await.unwrap();
        let stats = &parts[0].columns[0];
        assert_eq!(
            (stats.min.as_deref(), stats.max.as_deref(), stats.null_count),
            (None, None, 1)
        );
        let read = store.read(&parts[0].path).await.unwrap();
        assert_eq!(read[0].column(0).null_count(), 1);
    }

    /// The struct that a `TIMESTAMP_TZ` is: an instant, and the offset beside it.
    #[tokio::test]
    async fn a_struct_that_begins_with_a_timestamp_has_its_min_and_max() {
        use arrow::array::{Int16Array, StructArray, TimestampNanosecondArray};
        use arrow::buffer::NullBuffer;
        use arrow::datatypes::{Fields, TimeUnit};

        let instant = DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()));
        let fields = Fields::from(vec![
            Field::new("instant", instant, true),
            Field::new("offset_minutes", DataType::Int16, true),
        ]);
        // The NULL's own instant is the smallest, and doesn't count.
        let instants = TimestampNanosecondArray::from(vec![5, -1, -9, 7]).with_timezone("UTC");
        let offsets = Int16Array::from(vec![60, 840, 0, -720]);
        let column = StructArray::new(
            fields.clone(),
            vec![Arc::new(instants) as ArrayRef, Arc::new(offsets)],
            Some(NullBuffer::from(vec![true, true, false, true])),
        );
        let schema = Arc::new(Schema::new(vec![Field::new(
            "tz",
            DataType::Struct(fields),
            true,
        )]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(column)]).unwrap();
        let store = PartitionStore::in_memory();
        let parts = store.write(&batch).await.unwrap();
        let stats = &parts[0].columns[0];
        assert_eq!(
            (stats.min.as_deref(), stats.max.as_deref(), stats.null_count),
            (
                Some("1969-12-31T23:59:59.999999999Z"),
                Some("1970-01-01T00:00:00.000000007Z"),
                1
            )
        );
        let read = store.read(&parts[0].path).await.unwrap();
        assert_eq!(read[0].column(0), batch.column(0));
    }

    #[tokio::test]
    async fn splits_into_partitions_with_statistics_and_reads_back() {
        let store = PartitionStore::in_memory().with_rows_per_partition(2);
        let parts = store.write(&batch()).await.unwrap();
        assert_eq!(
            parts.iter().map(|p| p.row_count).collect::<Vec<_>>(),
            [2, 2, 1]
        );
        assert!(
            parts
                .iter()
                .all(|p| p.bytes > 0 && p.path.starts_with("partitions/"))
        );

        // Partition 1 holds rows (5, "b") and (1, NULL).
        let first = &parts[0].columns;
        assert_eq!(
            (
                first[0].min.as_deref(),
                first[0].max.as_deref(),
                first[0].null_count
            ),
            (Some("1"), Some("5"), 0)
        );
        assert_eq!(
            (
                first[1].min.as_deref(),
                first[1].max.as_deref(),
                first[1].null_count
            ),
            (Some("b"), Some("b"), 1)
        );
        // Partition 3 holds only a NULL note: no min/max.
        assert_eq!(parts[2].columns[1].min, None);

        let mut ids = Vec::new();
        for p in &parts {
            for b in store.read(&p.path).await.unwrap() {
                let col = b.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
                ids.extend(col.values().iter().copied());
            }
        }
        assert_eq!(ids, [5, 1, 9, 3, 7]);
    }

    #[tokio::test]
    async fn local_files_survive_a_new_store() {
        let dir = std::env::temp_dir().join(format!("snowmock-storage-{}", uuid::Uuid::new_v4()));
        let parts = PartitionStore::local(&dir)
            .unwrap()
            .write(&batch())
            .await
            .unwrap();
        assert!(dir.join(&parts[0].path).exists());
        let reopened = PartitionStore::local(&dir).unwrap();
        assert_eq!(
            reopened.read(&parts[0].path).await.unwrap()[0].num_rows(),
            5
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn empty_batch_writes_nothing() {
        let empty = batch().slice(0, 0);
        assert_eq!(
            PartitionStore::in_memory().write(&empty).await.unwrap(),
            Vec::new()
        );
    }
}
