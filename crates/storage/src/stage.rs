//! Staged files: the bytes behind internal stages.
//!
//! In Snowflake an internal stage is a prefix in the account's own cloud
//! bucket. A driver's `PUT` uploads a file there, and `COPY INTO <table>` reads
//! it from there. snowmock keeps staged files in the same [`object_store`] as
//! the micro-partitions, under `stages/`, with the bytes exactly as they were
//! uploaded. The name of a file begins with `%-` there: `a/b.csv` is
//! `a/%-b.csv`, so that a stage can have a file `a` beside it (#455).
//!
//! Next to each file, under `stage-meta/`, is what `LIST` reports and what the
//! object store can't tell: the MD5 of the bytes and the time of the upload
//! (from snowmock's clock, which a test can move), and the digest the driver
//! sent with the file.
//!
//! This module knows nothing about stages as objects. The service decides
//! which key a stage's files live under.
//!
//! The calls block, so they belong on threads that may block, where
//! statements run. A file is its bytes and its metadata, and is listed while
//! the latter is there. Within one server a lock keeps a listing, and another
//! upload or removal, out while the two change.

use std::sync::{Arc, PoisonError, RwLock};

use arrow::array::{RecordBatch, RecordBatchOptions};
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder};
use parquet::basic::{ConvertedType, LogicalType, Repetition, TimeUnit};

use futures::TryStreamExt;
use md5::{Digest, Md5};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use snowmock_core::{SfError, SfResult, Timestamp};

const DATA: &str = "stages";
const META: &str = "stage-meta";
/// Where a file is written before it gets its name. One that was being written
/// when snowmock was killed stays there: a start can't tell it from one that
/// another server on the directory is writing.
const NEW: &str = "stage-new";

/// A staged file, without its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFile {
    /// The file's key: `/`-separated, unique over all stages.
    pub key: String,
    /// Size in bytes, as uploaded (compressed, if the driver compressed it).
    pub size: u64,
    /// MD5 of the bytes, in hex.
    pub md5: String,
    /// When it was uploaded.
    pub last_modified: Timestamp,
    /// The digest the uploader sent along (a driver sends the SHA-256 of the
    /// file, to find out later whether it has to upload the file again).
    pub digest: Option<String>,
}

/// How many bytes a compressed staged file may have when decompressed, unless
/// the server is told otherwise: far above what a test loads.
pub const MAX_DECOMPRESSED: u64 = 1 << 30;

/// Staged files in an object store.
#[derive(Debug, Clone)]
pub struct StageStore {
    store: Arc<dyn ObjectStore>,
    /// Held to write while a file and what is known of it change one after the
    /// other, and to read while the latter is looked at.
    swapping: Arc<RwLock<()>>,
    /// The bytes that one compressed file or Parquet file may give when it is
    /// read.
    max_decompressed: u64,
    /// Fails the write of what is known of a file, as a server that stops
    /// there would.
    #[cfg(test)]
    cut: Arc<std::sync::atomic::AtomicBool>,
}

fn stage_error(context: &str, e: impl std::fmt::Display) -> SfError {
    SfError::internal(format!("stage storage: {context}: {e}"))
}

/// What the object store's name of an empty, `.` or `..` segment of a key
/// begins with. An object store can't have such a name, and a stage can
/// (#969). No other name has it: in an encoded name, two hexadecimal digits
/// follow a `%`. None of them ends with a dot, which Windows would drop.
const EMPTY: &str = "%_";
const DOT: &str = "%_1";
const DOTS: &str = "%_2";

/// The directory `key` under `root`. No key leaves its root: `.` and `..` are
/// names like any other here.
fn directory(root: &str, key: &str) -> SfResult<ObjectPath> {
    // The list of what is known of a file is made of lines.
    if key.is_empty() || key.contains(['\n', '\r']) {
        return Err(stage_error("invalid file key", key));
    }
    let names: Vec<String> = std::iter::once(root)
        .chain(key.split('/'))
        .map(|segment| match segment {
            "" => EMPTY.to_string(),
            "." => DOT.to_string(),
            ".." => DOTS.to_string(),
            // Characters an object store can't hold in a name are encoded.
            _ => ObjectPath::from_iter([segment]).as_ref().to_string(),
        })
        .collect();
    ObjectPath::parse(names.join("/")).map_err(|e| stage_error("file key", e))
}

/// What the name of a file begins with. A file system can't have a file and a
/// directory of one name, and a stage can, so a file has a name that no
/// directory has: in an encoded name, two hexadecimal digits follow a `%`.
const FILE: &str = "%-";

/// The object path of the file `key` under `root`.
fn path(root: &str, key: &str) -> SfResult<ObjectPath> {
    let plain = directory(root, key)?;
    let (parent, name) = plain.as_ref().rsplit_once('/').unwrap_or_default();
    ObjectPath::parse(format!("{parent}/{FILE}{name}")).map_err(|e| stage_error("file key", e))
}

/// Gives every file below the data directory `dir` its [`path`] that an older
/// version of snowmock kept under its plain name. For a directory that is about
/// to be opened. When the older version stored a file again after this one had,
/// its file is the newer. What can't be renamed is left where it is, with a
/// warning.
///
/// Not through the object store: that runs its calls on the server's async
/// runtime, which this would block.
pub(crate) fn adopt(dir: &std::path::Path) {
    let warn = |path: &std::path::Path, e: &std::io::Error| {
        tracing::warn!(path = %path.display(), error = %e, "can't move a staged file of an older version");
    };
    // The bytes go first: a file is there once its metadata is.
    for root in [DATA, META] {
        let mut directories = vec![dir.join(root)];
        while let Some(directory) = directories.pop() {
            let entries = std::fs::read_dir(&directory).and_then(Iterator::collect);
            let entries: Vec<std::fs::DirEntry> = match entries {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    warn(&directory, &e);
                    continue;
                }
            };
            for entry in entries {
                let (old, name) = (entry.path(), entry.file_name());
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    directories.push(old);
                } else if !name.as_encoded_bytes().starts_with(FILE.as_bytes()) {
                    let mut new = std::ffi::OsString::from(FILE);
                    new.push(name);
                    if let Err(e) = std::fs::rename(&old, directory.join(new)) {
                        warn(&old, &e);
                    }
                }
            }
        }
    }
}

fn sidecar(file: &StagedFile) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n",
        file.key,
        file.size,
        file.md5,
        file.last_modified.as_micros(),
        file.digest.as_deref().unwrap_or_default()
    )
}

fn from_sidecar(text: &str) -> Option<StagedFile> {
    let mut lines = text.lines();
    Some(StagedFile {
        key: lines.next()?.to_string(),
        size: lines.next()?.parse().ok()?,
        md5: lines.next()?.to_string(),
        last_modified: Timestamp::from_micros(lines.next()?.parse().ok()?),
        digest: lines.next().filter(|d| !d.is_empty()).map(str::to_string),
    })
}

impl StageStore {
    /// The same files, of which a compressed one, or a Parquet file, may give
    /// `bytes` when read.
    #[must_use]
    pub fn with_max_decompressed(mut self, bytes: u64) -> Self {
        self.max_decompressed = bytes;
        self
    }

    /// The bytes that one compressed file or Parquet file may give when read.
    #[must_use]
    pub fn max_decompressed(&self) -> u64 {
        self.max_decompressed
    }

    pub(crate) fn new(store: Arc<dyn ObjectStore>) -> Self {
        Self {
            store,
            swapping: Arc::default(),
            max_decompressed: MAX_DECOMPRESSED,
            #[cfg(test)]
            cut: Arc::default(),
        }
    }

    /// Writes `bytes` elsewhere and then gives them their name. The object store
    /// would do that itself, but with a longer name beside the final one, and so
    /// not for every name that a file system can hold.
    async fn write(&self, to: &ObjectPath, bytes: Vec<u8>) -> object_store::Result<()> {
        let new = self.set_aside(bytes).await?;
        self.name(new, to).await
    }

    /// Writes `bytes` under a name of their own, for [`Self::name`].
    async fn set_aside(&self, bytes: Vec<u8>) -> object_store::Result<ObjectPath> {
        let new = ObjectPath::from_iter([NEW, &uuid::Uuid::new_v4().to_string()]);
        self.store.put(&new, PutPayload::from(bytes)).await?;
        Ok(new)
    }

    /// Gives what was set aside at `new` the name `to`.
    async fn name(&self, new: ObjectPath, to: &ObjectPath) -> object_store::Result<()> {
        let renamed = self.store.rename(&new, to).await;
        if renamed.is_err() {
            let _ = self.store.delete(&new).await;
        }
        renamed
    }

    /// Stores `bytes` as the file `key`, replacing any file with that key.
    ///
    /// # Errors
    /// For an invalid key, or when the object store fails.
    pub fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        digest: Option<String>,
        now: Timestamp,
    ) -> SfResult<StagedFile> {
        let file = StagedFile {
            key: key.to_string(),
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            md5: snowmock_core::civil::hex_text(&Md5::digest(&bytes)).to_lowercase(),
            last_modified: now,
            digest,
        };
        let (data, meta) = (path(DATA, key)?, path(META, key)?);
        // Both are written before the lock is taken: under it there is then
        // little left that can fail.
        let (new_data, new_meta) = futures::executor::block_on(async {
            let new_data = self
                .set_aside(bytes)
                .await
                .map_err(|e| stage_error("put", e))?;
            match self.set_aside(sidecar(&file).into_bytes()).await {
                Ok(new_meta) => Ok((new_data, new_meta)),
                Err(e) => {
                    let _ = self.store.delete(&new_data).await;
                    Err(stage_error("put metadata", e))
                }
            }
        })?;
        let _swap = self
            .swapping
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        futures::executor::block_on(async {
            let done = self.swap((new_data.clone(), &data), (new_meta.clone(), &meta));
            let done = done.await;
            if done.is_err() {
                for new in [new_data, new_meta] {
                    let _ = self.store.delete(&new).await;
                }
            }
            done.map(|()| file)
        })
    }

    /// Gives the bytes and the metadata that were set aside their names.
    ///
    /// The metadata of a file that they replace goes first: a server that
    /// stops in between leaves no file, not new bytes with the old size and
    /// MD5. Call it with the lock held to write.
    async fn swap(
        &self,
        (new_data, data): (ObjectPath, &ObjectPath),
        (new_meta, meta): (ObjectPath, &ObjectPath),
    ) -> SfResult<()> {
        let old = match self.store.get(meta).await {
            Ok(found) => Some(
                found
                    .bytes()
                    .await
                    .map_err(|e| stage_error("put metadata", e))?,
            ),
            Err(object_store::Error::NotFound { .. }) => None,
            Err(e) => return Err(stage_error("put metadata", e)),
        };
        if old.is_some() {
            self.store
                .delete(meta)
                .await
                .map_err(|e| stage_error("put metadata", e))?;
        }
        if let Err(e) = self.name(new_data, data).await {
            // The old bytes are still there, and so is the old file.
            if let Some(old) = old {
                let _ = self.write(meta, old.to_vec()).await;
            }
            return Err(stage_error("put", e));
        }
        #[cfg(test)]
        if self.cut.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(stage_error("put metadata", "cut"));
        }
        if let Err(e) = self.name(new_meta, meta).await {
            // The old file is gone by now, and the new one isn't listed.
            let _ = self.store.delete(data).await;
            return Err(stage_error("put metadata", e));
        }
        Ok(())
    }

    /// The file `key`, if there is one.
    ///
    /// # Errors
    /// For an invalid key, or when the object store fails.
    pub fn head(&self, key: &str) -> SfResult<Option<StagedFile>> {
        let _swap = self.swapping.read().unwrap_or_else(PoisonError::into_inner);
        self.look(key)
    }

    /// [`Self::head`] for a caller that holds the lock.
    fn look(&self, key: &str) -> SfResult<Option<StagedFile>> {
        let meta = path(META, key)?;
        futures::executor::block_on(async {
            let found = match self.store.get(&meta).await {
                Ok(found) => found,
                Err(object_store::Error::NotFound { .. }) => return Ok(None),
                Err(e) => return Err(stage_error("head", e)),
            };
            let bytes = found.bytes().await.map_err(|e| stage_error("head", e))?;
            Ok(from_sidecar(&String::from_utf8_lossy(&bytes)))
        })
    }

    /// The bytes of the file `key`.
    ///
    /// # Errors
    /// When there is no such file, or the object store fails.
    pub fn read(&self, key: &str) -> SfResult<Vec<u8>> {
        let data = path(DATA, key)?;
        futures::executor::block_on(async {
            let bytes = self
                .store
                .get(&data)
                .await
                .map_err(|e| stage_error("get", e))?
                .bytes()
                .await
                .map_err(|e| stage_error("read", e))?;
            Ok(bytes.to_vec())
        })
    }

    /// The bytes of the file `key`, or `None` when it has been removed: a
    /// reader that has listed a file can find it gone.
    ///
    /// # Errors
    /// For an invalid key, or when the object store fails.
    pub fn read_if_there(&self, key: &str) -> SfResult<Option<Vec<u8>>> {
        let data = path(DATA, key)?;
        futures::executor::block_on(async {
            let found = match self.store.get(&data).await {
                Ok(found) => found,
                Err(object_store::Error::NotFound { .. }) => return Ok(None),
                Err(e) => return Err(stage_error("get", e)),
            };
            let bytes = found.bytes().await.map_err(|e| stage_error("read", e))?;
            Ok(Some(bytes.to_vec()))
        })
    }

    /// Takes the bytes of `key` away and leaves it listed: what a reader sees
    /// of a file that is removed between its listing and its reading. For tests.
    ///
    /// # Errors
    /// For an invalid key, or when the object store fails.
    #[doc(hidden)]
    pub fn remove_bytes(&self, key: &str) -> SfResult<()> {
        let data = path(DATA, key)?;
        futures::executor::block_on(self.store.delete(&data)).map_err(|e| stage_error("remove", e))
    }

    /// Every file whose key is below `root` (a key prefix that ends at a
    /// segment), ordered by key.
    ///
    /// # Errors
    /// For an invalid root, or when the object store fails.
    pub fn list(&self, root: &str) -> SfResult<Vec<StagedFile>> {
        let prefix = directory(META, root)?;
        let _swap = self.swapping.read().unwrap_or_else(PoisonError::into_inner);
        futures::executor::block_on(async {
            let found: Vec<_> = self
                .store
                .list(Some(&prefix))
                .try_collect()
                .await
                .map_err(|e| stage_error("list", e))?;
            let mut files = Vec::with_capacity(found.len());
            for object in found {
                let found = match self.store.get(&object.location).await {
                    Ok(found) => found,
                    // Removed since it was listed.
                    Err(object_store::Error::NotFound { .. }) => continue,
                    Err(e) => return Err(stage_error("list", e)),
                };
                let bytes = found.bytes().await.map_err(|e| stage_error("list", e))?;
                files.extend(from_sidecar(&String::from_utf8_lossy(&bytes)));
            }
            files.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(files)
        })
    }

    /// Moves every file below `from` to the same place below `to`, with what
    /// is known of it: the stage they belong to has another name.
    ///
    /// # Errors
    /// For an invalid key, or when the object store fails.
    pub fn rename(&self, from: &str, to: &str) -> SfResult<()> {
        // Moving a file onto itself would end with removing it.
        if from == to {
            return Ok(());
        }
        for listed in self.list(from)? {
            let old = listed.key;
            let _swap = self
                .swapping
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            // It can have been replaced or removed since it was listed.
            let Some(mut file) = self.look(&old)? else {
                continue;
            };
            let rest = old.get(from.len()..).unwrap_or_default();
            file.key = format!("{to}{rest}");
            let (data, new_data) = (path(DATA, &old)?, path(DATA, &file.key)?);
            let new_meta = path(META, &file.key)?;
            futures::executor::block_on(async {
                self.store
                    .rename(&data, &new_data)
                    .await
                    .map_err(|e| stage_error("rename", e))?;
                self.write(&new_meta, sidecar(&file).into_bytes())
                    .await
                    .map_err(|e| stage_error("rename metadata", e))
            })?;
            self.delete(&old)?;
        }
        Ok(())
    }

    /// Removes the file `key`. Removing a file that isn't there succeeds.
    ///
    /// # Errors
    /// For an invalid key, or when the object store fails.
    pub fn remove(&self, key: &str) -> SfResult<()> {
        let _swap = self
            .swapping
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        self.delete(key)
    }

    /// [`Self::remove`] for a caller that holds the lock.
    fn delete(&self, key: &str) -> SfResult<()> {
        let (data, meta) = (path(DATA, key)?, path(META, key)?);
        futures::executor::block_on(async {
            for object in [meta, data] {
                match self.store.delete(&object).await {
                    Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
                    Err(e) => return Err(stage_error("delete", e)),
                }
            }
            Ok(())
        })
    }
}

/// The rows of a staged Parquet file, as Arrow record batches, for columns
/// that are loaded as they are. Without `logical_types` (`USE_LOGICAL_TYPE`),
/// Snowflake knows only the older annotations (recorded 2026-12-26): a time or
/// timestamp that has only the newer logical type is the number in the file,
/// and a timestamp in UTC is the wall clock that it holds, not an instant.
///
/// # Errors
/// [`Unread`]: the bytes are not a Parquet file, or give more than `limit`.
pub fn read_parquet(
    bytes: Vec<u8>,
    logical_types: bool,
    limit: u64,
) -> Result<Vec<RecordBatch>, Unread> {
    let builder = as_written(bytes).ok_or(Unread::NotParquet)?;
    let schema = marked(&typed_schema(&builder, logical_types), &builder);
    decoded(builder, limit)?
        .into_iter()
        .map(|batch| {
            let columns = batch.columns().iter().zip(schema.fields());
            let columns = columns
                .map(|(column, field)| match column.data_type() {
                    // Arrow casts this only to a number of its own width.
                    DataType::Time32(_) if *field.data_type() == DataType::Int64 => {
                        let number = arrow::compute::cast(column, &DataType::Int32)?;
                        arrow::compute::cast(&number, &DataType::Int64)
                    }
                    _ => arrow::compute::cast(column, field.data_type()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            // Also for a file without columns, which has rows all the same.
            let rows = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
            RecordBatch::try_new_with_options(schema.clone(), columns, &rows)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Unread::NotParquet)
}

/// Why a staged Parquet file is not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    /// The bytes are not a Parquet file.
    NotParquet,
    /// It gives more bytes than the limit.
    TooLarge,
}

/// The rows that are decoded at once: few, since the limit is checked after
/// each of them.
const CHECKED_ROWS: usize = 32;

/// The rows of a batch that goes on: the reader's own size, since the load is
/// slower with many small ones.
const BATCH_ROWS: usize = 1024;

/// The rows of a file, of at most `limit` bytes. The sizes that the file says
/// its columns have are checked first; they can be wrong, or far below what an
/// encoded value gives, so what is decoded is counted too. Before that count,
/// memory can hold [`CHECKED_ROWS`] rows more, however large they are (one large
/// value that they all repeat, or long lists), and a page at the size that its
/// header gives.
fn decoded(
    builder: ParquetRecordBatchReaderBuilder<bytes::Bytes>,
    limit: u64,
) -> Result<Vec<RecordBatch>, Unread> {
    let groups = builder.metadata().row_groups().iter();
    let said = groups
        .flat_map(parquet::file::metadata::RowGroupMetaData::columns)
        .map(|column| u64::try_from(column.uncompressed_size()).unwrap_or(0))
        .fold(0, u64::saturating_add);
    if said > limit {
        return Err(Unread::TooLarge);
    }
    let reader = builder.with_batch_size(CHECKED_ROWS).build();
    let mut total = 0_u64;
    let mut batches = Vec::new();
    let mut small = Vec::new();
    for batch in reader.map_err(|_| Unread::NotParquet)? {
        let batch = batch.map_err(|_| Unread::NotParquet)?;
        for column in batch.columns() {
            let size = column.to_data().get_slice_memory_size();
            let size = size.map_err(|_| Unread::NotParquet)?;
            total = total.saturating_add(size as u64);
        }
        if total > limit {
            return Err(Unread::TooLarge);
        }
        small.push(batch);
        if small.len() == BATCH_ROWS / CHECKED_ROWS {
            batches.push(glued(&mut small)?);
        }
    }
    if !small.is_empty() {
        batches.push(glued(&mut small)?);
    }
    Ok(batches)
}

/// The batches of `small` as one, which leaves it empty.
fn glued(small: &mut Vec<RecordBatch>) -> Result<RecordBatch, Unread> {
    let schema = small[0].schema();
    let batch = arrow::compute::concat_batches(&schema, small.iter());
    small.clear();
    batch.map_err(|_| Unread::NotParquet)
}

/// A reader of a file as the file itself describes its columns, without the
/// Arrow types that its writer may have noted beside that.
fn as_written(bytes: Vec<u8>) -> Option<ParquetRecordBatchReaderBuilder<bytes::Bytes>> {
    let options = ArrowReaderOptions::new().with_skip_arrow_metadata(true);
    let bytes = bytes::Bytes::from(bytes);
    ParquetRecordBatchReaderBuilder::try_new_with_options(bytes, options).ok()
}

/// Whether a column is a time or timestamp that only readers of the newer
/// logical types know: one that isn't in UTC, or in nanoseconds.
fn only_logical(ty: Option<&LogicalType>) -> bool {
    matches!(ty, Some(LogicalType::Time(time) | LogicalType::Timestamp(time))
        if !time.is_adjusted_to_u_t_c || time.unit == TimeUnit::NANOS)
}

/// In the metadata of a field that [`is_plain_uuid`].
const PLAIN_UUID: &str = "snowmock_plain_uuid";

/// Whether `field`, a column that [`read_parquet`] or [`read_parquet_values`] read, is in the
/// file as Snowflake writes a `UUID`: `FIXED_LEN_BYTE_ARRAY(16)` without a logical or converted
/// type (recorded 2026-12-31).
#[must_use]
pub fn is_plain_uuid(field: &Field) -> bool {
    field.metadata().contains_key(PLAIN_UUID)
}

/// In the metadata of a field that the file has as Parquet's `ENUM`, which the reader
/// gives as bytes.
const PARQUET_ENUM: &str = "snowmock_parquet_enum";

/// `batches` of [`read_parquet`] with each `ENUM` column as text. How the vectorized scanner
/// of Snowflake reads one isn't recorded, so it stays text there (#1587). One that is no
/// UTF-8 stays bytes.
#[must_use]
pub fn enums_as_text(batches: Vec<RecordBatch>) -> Vec<RecordBatch> {
    batches.into_iter().map(with_enum_text).collect()
}

fn with_enum_text(batch: RecordBatch) -> RecordBatch {
    let schema = batch.schema();
    let mut fields = schema.fields().to_vec();
    let mut columns = batch.columns().to_vec();
    for (field, column) in fields.iter_mut().zip(&mut columns) {
        if !field.metadata().contains_key(PARQUET_ENUM) {
            continue;
        }
        let options = CastOptions {
            safe: false,
            ..CastOptions::default()
        };
        if let Ok(text) = cast_with_options(column, &DataType::Utf8, &options) {
            *field = Arc::new(field.as_ref().clone().with_data_type(DataType::Utf8));
            *column = text;
        }
    }
    let schema = Schema::new_with_metadata(fields, schema.metadata().clone());
    RecordBatch::try_new(Arc::new(schema), columns).unwrap_or(batch)
}

/// `schema`, that of the file of `builder`, with a mark on each field that [`is_plain_uuid`]
/// or is an `ENUM`.
/// One in a list, a struct or a map gets none: how Snowflake reads that isn't recorded.
fn marked(schema: &Schema, builder: &ParquetRecordBatchReaderBuilder<bytes::Bytes>) -> SchemaRef {
    let written = builder.parquet_schema().root_schema().get_fields();
    let fields = schema.fields().iter().zip(written).map(|(field, written)| {
        let info = written.get_basic_info();
        let plain = *field.data_type() == DataType::FixedSizeBinary(16)
            && info.logical_type_ref().is_none()
            && info.converted_type() == ConvertedType::NONE;
        let an_enum = written.is_primitive()
            && info.repetition() != Repetition::REPEATED
            && (info.logical_type_ref() == Some(&LogicalType::Enum)
                || info.converted_type() == ConvertedType::ENUM);
        let mark = match (plain, an_enum) {
            (true, _) => PLAIN_UUID,
            (_, true) => PARQUET_ENUM,
            _ => return field.clone(),
        };
        let mut metadata = field.metadata().clone();
        metadata.insert(mark.to_string(), String::new());
        Arc::new(field.as_ref().clone().with_metadata(metadata))
    });
    let fields = fields.collect::<Vec<_>>();
    Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
}

/// The Arrow schema of the file of `builder` as [`read_parquet`] reads it.
fn typed_schema(
    builder: &ParquetRecordBatchReaderBuilder<bytes::Bytes>,
    logical_types: bool,
) -> SchemaRef {
    let schema = builder.schema();
    if logical_types {
        return schema.clone();
    }
    let written = builder.parquet_schema().root_schema().get_fields();
    let fields = schema.fields().iter().zip(written).map(|(field, written)| {
        // A repeated one is a list, without the usual wrapper.
        let number = written.is_primitive()
            && written.get_basic_info().repetition() != Repetition::REPEATED
            && only_logical(written.get_basic_info().logical_type_ref());
        let ty = match field.data_type() {
            _ if number => DataType::Int64,
            DataType::Timestamp(unit, Some(_)) => DataType::Timestamp(*unit, None),
            _ => return field.clone(),
        };
        Arc::new(field.as_ref().clone().with_data_type(ty))
    });
    Arc::new(Schema::new(fields.collect::<Vec<_>>()))
}

/// The rows of a staged Parquet file for reading them as values: as the file
/// itself describes them, without the Arrow types that its writer may have
/// noted beside that. The second part says for each column that holds values,
/// nested ones included, whether it is a time or timestamp that only readers
/// of the newer logical types know: one that isn't in UTC, or in nanoseconds.
///
/// # Errors
/// [`Unread`], as [`read_parquet`].
pub fn read_parquet_values(
    bytes: Vec<u8>,
    limit: u64,
) -> Result<(Vec<RecordBatch>, Vec<bool>), Unread> {
    let reader = as_written(bytes).ok_or(Unread::NotParquet)?;
    let columns = reader.parquet_schema().columns().iter();
    let numbers = columns
        .map(|c| only_logical(c.logical_type_ref()))
        .collect();
    let schema = marked(reader.schema(), &reader);
    let batches = decoded(reader, limit)?.into_iter();
    let batches = batches.map(|batch| batch.with_schema(schema.clone()));
    let batches = batches.collect::<Result<_, _>>();
    Ok((batches.map_err(|_| Unread::NotParquet)?, numbers))
}

/// The columns of a staged Parquet file, as an Arrow schema, with the types
/// that [`read_parquet`] reads them as. `None` when the bytes are not a Parquet
/// file.
#[must_use]
pub fn parquet_schema(bytes: Vec<u8>, logical_types: bool) -> Option<SchemaRef> {
    Some(typed_schema(&as_written(bytes)?, logical_types))
}

/// `batch` as the bytes of a Parquet file.
///
/// # Errors
/// When the batch can't be encoded.
pub fn write_parquet(batch: &RecordBatch) -> SfResult<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut writer = parquet::arrow::ArrowWriter::try_new(&mut bytes, batch.schema(), None)
        .map_err(|e| stage_error("parquet writer", e))?;
    writer
        .write(batch)
        .map_err(|e| stage_error("parquet write", e))?;
    writer
        .close()
        .map_err(|e| stage_error("parquet close", e))?;
    Ok(bytes)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::PartitionStore;

    #[test]
    fn only_unmarked_bytes_of_16_are_a_plain_uuid() {
        use parquet::file::writer::SerializedFileWriter;
        let message = "message m {
            optional fixed_len_byte_array(16) plain;
            optional fixed_len_byte_array(16) marked (UUID);
            optional fixed_len_byte_array(17) longer;
            optional binary free;
            optional fixed_len_byte_array(16) number (DECIMAL(38, 0));
            optional group g { optional fixed_len_byte_array(16) inner; }
        }";
        let schema = parquet::schema::parser::parse_message_type(message).unwrap();
        let mut bytes = Vec::new();
        let mut writer =
            SerializedFileWriter::new(&mut bytes, Arc::new(schema), Arc::default()).unwrap();
        let mut group = writer.next_row_group().unwrap();
        while let Some(mut column) = group.next_column().unwrap() {
            let null = &[0_i16];
            match column.untyped() {
                parquet::column::writer::ColumnWriter::ByteArrayColumnWriter(w) => {
                    w.write_batch(&[], Some(null), None).unwrap()
                }
                parquet::column::writer::ColumnWriter::FixedLenByteArrayColumnWriter(w) => {
                    w.write_batch(&[], Some(null), None).unwrap()
                }
                _ => unreachable!(),
            };
            column.close().unwrap();
        }
        group.close().unwrap();
        writer.close().unwrap();
        let plain = |batch: &RecordBatch| -> Vec<bool> {
            let schema = batch.schema();
            schema.fields().iter().map(|f| is_plain_uuid(f)).collect()
        };
        let want = [true, false, false, false, false, false];
        for logical in [false, true] {
            let read = read_parquet(bytes.clone(), logical, u64::MAX).unwrap();
            assert_eq!(plain(&read[0]), want);
        }
        let (read, _) = read_parquet_values(bytes, u64::MAX).unwrap();
        assert_eq!(plain(&read[0]), want);
    }

    /// How the vectorized scanner reads an `ENUM` isn't recorded: it stays text (#1587).
    #[test]
    fn an_enum_stays_text() {
        use parquet::data_type::ByteArray;
        use parquet::file::writer::SerializedFileWriter;
        let message = "message m { optional binary e (ENUM); optional binary free; }";
        let schema = parquet::schema::parser::parse_message_type(message).unwrap();
        let mut bytes = Vec::new();
        let mut writer =
            SerializedFileWriter::new(&mut bytes, Arc::new(schema), Arc::default()).unwrap();
        let mut group = writer.next_row_group().unwrap();
        while let Some(mut column) = group.next_column().unwrap() {
            let parquet::column::writer::ColumnWriter::ByteArrayColumnWriter(w) = column.untyped()
            else {
                unreachable!()
            };
            w.write_batch(&[ByteArray::from("RED")], Some(&[1]), None)
                .unwrap();
            column.close().unwrap();
        }
        group.close().unwrap();
        writer.close().unwrap();
        let read = enums_as_text(read_parquet(bytes, true, u64::MAX).unwrap());
        let types: Vec<_> = read[0]
            .columns()
            .iter()
            .map(|c| c.data_type().clone())
            .collect();
        assert_eq!(types, [DataType::Utf8, DataType::Binary]);
    }

    #[test]
    fn a_put_that_is_cut_leaves_no_file_with_the_bytes_of_another() {
        let store = StageStore::new(Arc::new(object_store::memory::InMemory::new()));
        let at = Timestamp::from_micros(42);
        store.put("s1/a.csv", b"1,2\n".to_vec(), None, at).unwrap();
        store.cut.store(true, std::sync::atomic::Ordering::Relaxed);
        store
            .put("s1/a.csv", b"3,4,5\n".to_vec(), None, at)
            .unwrap_err();
        store.cut.store(false, std::sync::atomic::Ordering::Relaxed);
        // Not there, and so it can be put again.
        assert_eq!(store.head("s1/a.csv").unwrap(), None);
        assert_eq!(store.list("s1").unwrap(), Vec::new());
        let put = store
            .put("s1/a.csv", b"3,4,5\n".to_vec(), None, at)
            .unwrap();
        assert_eq!(store.head("s1/a.csv").unwrap(), Some(put));
        assert_eq!(store.read("s1/a.csv").unwrap(), b"3,4,5\n");
    }

    #[test]
    fn a_parquet_file_of_many_rows_is_read_in_whole_batches() {
        let ids = arrow::array::Int64Array::from_iter_values(0..2500);
        let rows = RecordBatch::try_from_iter([("ID", Arc::new(ids) as _)]).unwrap();
        let bytes = write_parquet(&rows).unwrap();
        let read = read_parquet(bytes, false, u64::MAX).unwrap();
        let sizes: Vec<usize> = read.iter().map(RecordBatch::num_rows).collect();
        assert_eq!(sizes, [1024, 1024, 452]);
        let whole = arrow::compute::concat_batches(&read[0].schema(), &read).unwrap();
        assert_eq!(whole.column(0), rows.column(0));
    }

    fn check(store: &StageStore) {
        let at = Timestamp::from_micros(42);
        assert_eq!(store.list("s1").unwrap(), Vec::new());
        assert_eq!(store.head("s1/a.csv").unwrap(), None);
        let put = store
            .put("s1/a.csv", b"1,2\n".to_vec(), Some("digest".into()), at)
            .unwrap();
        assert_eq!(put.size, 4);
        assert_eq!(put.md5.len(), 32);
        store.put("s1/dir/b.csv", b"x".to_vec(), None, at).unwrap();
        store.put("s10/c.csv", b"y".to_vec(), None, at).unwrap();
        store
            .put("s2/my file #1%.csv", b"z".to_vec(), None, at)
            .unwrap();
        assert_eq!(store.list("s2").unwrap()[0].key, "s2/my file #1%.csv");
        assert_eq!(store.read("s2/my file #1%.csv").unwrap(), b"z");

        assert_eq!(store.head("s1/a.csv").unwrap(), Some(put.clone()));
        assert_eq!(store.read("s1/a.csv").unwrap(), b"1,2\n");
        let keys = |root: &str| -> Vec<String> {
            store
                .list(root)
                .unwrap()
                .into_iter()
                .map(|f| f.key)
                .collect()
        };
        // A root ends at a segment: `s1` is not a prefix of `s10`.
        assert_eq!(keys("s1"), ["s1/a.csv", "s1/dir/b.csv"]);
        assert_eq!(keys("s1/dir"), ["s1/dir/b.csv"]);

        // Putting again replaces the file.
        let again = store
            .put(
                "s1/a.csv",
                b"3,4,5\n".to_vec(),
                None,
                Timestamp::from_micros(43),
            )
            .unwrap();
        assert_ne!(again.md5, put.md5);
        assert_eq!(store.head("s1/a.csv").unwrap(), Some(again));

        store.rename("s10", "s10").unwrap();
        assert_eq!(keys("s10"), ["s10/c.csv"]);
        store.rename("s10", "s11/new").unwrap();
        assert_eq!(keys("s10"), Vec::<String>::new());
        assert_eq!(keys("s11"), ["s11/new/c.csv"]);
        assert_eq!(store.read("s11/new/c.csv").unwrap(), b"y");
        assert_eq!(
            store.head("s11/new/c.csv").unwrap().unwrap().last_modified,
            at
        );

        // A `/` is only a character of a key: `s1/dir` can be a file too.
        assert_eq!(store.head("s1/dir").unwrap(), None);
        store.remove("s1/dir").unwrap();
        store.put("s1/dir", b"file".to_vec(), None, at).unwrap();
        store
            .put("s1/a.csv/b", b"below".to_vec(), None, at)
            .unwrap();
        assert_eq!(
            keys("s1"),
            ["s1/a.csv", "s1/a.csv/b", "s1/dir", "s1/dir/b.csv"]
        );
        assert_eq!(store.read("s1/dir").unwrap(), b"file");
        assert_eq!(store.read("s1/dir/b.csv").unwrap(), b"x");
        store.rename("s1", "s12").unwrap();
        store.rename("s12", "s1").unwrap();
        assert_eq!(store.read("s1/a.csv/b").unwrap(), b"below");
        store.remove("s1/dir").unwrap();
        store.remove("s1/a.csv/b").unwrap();
        assert_eq!(keys("s1"), ["s1/a.csv", "s1/dir/b.csv"]);

        store.remove("s1/a.csv").unwrap();
        store.remove("s1/a.csv").unwrap();
        assert_eq!(keys("s1"), ["s1/dir/b.csv"]);
        assert!(store.read("s1/a.csv").is_err());

        // A stage takes a path as it is written: empty, `.` and `..` parts
        // are names like any other (recorded, #969). Each is its own file.
        let odd = [
            "s3//a/b",
            "s3/a//b",
            "s3/a/b",
            "s3/c/",
            "s3/c/./g/../h",
            "s3/../x",
            "s3/%_e/x",
        ];
        for key in odd {
            store.put(key, key.as_bytes().to_vec(), None, at).unwrap();
        }
        let mut sorted = odd;
        sorted.sort_unstable();
        assert_eq!(keys("s3"), sorted);
        for key in odd {
            assert_eq!(store.read(key).unwrap(), key.as_bytes(), "{key}");
            assert_eq!(store.head(key).unwrap().unwrap().key, key);
        }
        store.rename("s3", "s4").unwrap();
        assert_eq!(store.read("s4//a/b").unwrap(), b"s3//a/b");
        for key in keys("s4") {
            store.remove(&key).unwrap();
        }
        assert_eq!(keys("s4"), Vec::<String>::new());

        for bad in ["", "a\nb"] {
            assert!(store.put(bad, Vec::new(), None, at).is_err(), "{bad:?}");
        }
    }

    /// A `PURGE` or a `REMOVE` of another statement can take a file away
    /// while this one lists it (#620).
    #[test]
    fn a_file_that_is_removed_while_the_files_are_listed_is_left_out() {
        let store = StageStore::new(Arc::new(object_store::memory::InMemory::new()));
        let put = |n: usize| {
            let key = format!("s/f{n}.csv");
            store
                .put(&key, b"1".to_vec(), None, Timestamp::from_micros(0))
                .unwrap();
        };
        (0..20).for_each(put);
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                for round in 0..2_000 {
                    store.remove(&format!("s/f{}.csv", round % 20)).unwrap();
                    put(round % 20);
                }
            });
            while !other.is_finished() {
                assert!(store.list("s").unwrap().len() <= 20);
            }
        });
    }

    #[test]
    fn files_in_memory() {
        check(&PartitionStore::in_memory().stages());
    }

    #[test]
    fn files_on_disk_are_kept_as_uploaded() {
        let dir = std::env::temp_dir().join(format!("snowmock-stage-{}", uuid::Uuid::new_v4()));
        check(&PartitionStore::local(&dir).unwrap().stages());
        assert_eq!(
            std::fs::read(dir.join("stages/s1/dir/%-b.csv")).unwrap(),
            b"x"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_of_an_older_version_are_found() {
        let dir = std::env::temp_dir().join(format!("snowmock-stage-{}", uuid::Uuid::new_v4()));
        let open = || PartitionStore::local(&dir).unwrap().stages();
        let at = Timestamp::from_micros(42);
        // The longest name that an older version could store.
        let long = format!("s/{}", "y".repeat(253));
        let keys = ["s/a", "s/b", "s/c d#%-e", "s/dir/x", &long];
        for key in keys {
            for root in [DATA, META] {
                let file = dir.join(directory(root, key).unwrap().as_ref());
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                let content = if root == DATA {
                    key.to_string()
                } else {
                    sidecar(&StagedFile {
                        key: key.to_string(),
                        size: 3,
                        md5: String::new(),
                        last_modified: at,
                        digest: None,
                    })
                };
                std::fs::write(file, content).unwrap();
            }
        }
        // Bytes that never got their metadata.
        std::fs::write(dir.join("stages/s/lost"), "x").unwrap();

        let store = open();
        let listed = |store: &StageStore| -> Vec<_> {
            let files = store.list("s").unwrap();
            files.into_iter().map(|f| f.key).collect()
        };
        assert_eq!(listed(&store), keys);
        for key in keys {
            assert_eq!(store.read(key).unwrap(), key.as_bytes());
        }
        assert_eq!(store.head("s/a/below").unwrap(), None);
        for key in ["s/a/below", "s/lost/below"] {
            store.put(key, b"y".to_vec(), None, at).unwrap();
        }

        // A name of any length can be replaced and get another stage.
        store.put(&long, b"new".to_vec(), None, at).unwrap();
        store.rename("s", "t").unwrap();
        store.rename("t", "s").unwrap();
        assert_eq!(store.read(&long).unwrap(), b"new");

        // The older version stores a file again, and this one opens the store
        // twice more.
        for root in ["stages", "stage-meta"] {
            let new = std::fs::read(dir.join(root).join("s/dir/%-x")).unwrap();
            std::fs::write(dir.join(root).join("s/b"), new).unwrap();
        }
        open();
        assert_eq!(open().read("s/b").unwrap(), b"s/dir/x");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The server opens its store on the async runtime.
    #[tokio::test]
    async fn many_files_of_an_older_version_are_moved() {
        let dir = std::env::temp_dir().join(format!("snowmock-stage-{}", uuid::Uuid::new_v4()));
        for root in [DATA, META] {
            std::fs::create_dir_all(dir.join(root).join("s/%-odd")).unwrap();
            for i in 0..500 {
                std::fs::write(dir.join(root).join(format!("s/{i}")), "x").unwrap();
            }
            // One that can't be moved stays, and the others don't wait for it.
            std::fs::write(dir.join(root).join("s/odd"), "x").unwrap();
        }
        // What another server may be writing.
        std::fs::create_dir_all(dir.join(NEW)).unwrap();
        std::fs::write(dir.join(NEW).join("upload"), "x").unwrap();
        PartitionStore::local(&dir).unwrap();
        for root in [DATA, META] {
            assert!((0..500).all(|i| dir.join(root).join(format!("s/%-{i}")).is_file()));
            assert!(dir.join(root).join("s/odd").is_file());
        }
        assert!(dir.join(NEW).join("upload").is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parquet_files_are_written_and_read_back() {
        use arrow::array::{ArrayRef, Int64Array, StringArray};
        let columns: Vec<(&str, ArrayRef)> = vec![
            ("id", Arc::new(Int64Array::from(vec![1, 2]))),
            ("name", Arc::new(StringArray::from(vec![Some("a"), None]))),
        ];
        let batch = RecordBatch::try_from_iter(columns).unwrap();
        let bytes = write_parquet(&batch).unwrap();
        assert_eq!(
            read_parquet(bytes, false, u64::MAX).unwrap(),
            vec![batch.clone()]
        );
        assert_eq!(
            parquet_schema(write_parquet(&batch).unwrap(), false),
            Some(batch.schema())
        );
        assert_eq!(parquet_schema(b"1,2\n".to_vec(), false), None);
        let not = Err(Unread::NotParquet);
        assert_eq!(read_parquet(b"1,2\n".to_vec(), false, u64::MAX), not);
        assert_eq!(read_parquet(Vec::new(), false, u64::MAX), not);
    }

    #[test]
    fn md5_is_the_hex_digest_of_the_bytes() {
        let store = PartitionStore::in_memory().stages();
        let put = store
            .put("k", b"hello".to_vec(), None, Timestamp::from_micros(0))
            .unwrap();
        assert_eq!(put.md5, "5d41402abc4b2a76b9719d911017c592");
    }
}
