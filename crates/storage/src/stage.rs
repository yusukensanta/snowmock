//! Staged files: the bytes behind internal stages.
//!
//! In Snowflake an internal stage is a prefix in the account's own cloud
//! bucket. A driver's `PUT` uploads a file there, and `COPY INTO <table>` reads
//! it from there. snowmock keeps staged files in the same [`object_store`] as
//! the micro-partitions, under `stages/`, exactly as they were uploaded.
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
//! statements run. An upload first writes the bytes and then the metadata, and
//! nothing serialises two uploads of one key.

use std::sync::Arc;

use arrow::array::RecordBatch;
use parquet::arrow::arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder};
use parquet::basic::{LogicalType, TimeUnit};

use futures::TryStreamExt;
use md5::{Digest, Md5};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use snowmock_core::{SfError, SfResult, Timestamp};

const DATA: &str = "stages";
const META: &str = "stage-meta";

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

/// Staged files in an object store.
#[derive(Debug, Clone)]
pub struct StageStore {
    store: Arc<dyn ObjectStore>,
}

fn stage_error(context: &str, e: impl std::fmt::Display) -> SfError {
    SfError::internal(format!("stage storage: {context}: {e}"))
}

/// The object path of `key` under `root`. A key is made of segments that are
/// not empty and not `.` or `..`, so that no key leaves its root.
fn path(root: &str, key: &str) -> SfResult<ObjectPath> {
    let bad = |s: &str| s.is_empty() || s == "." || s == ".." || s.contains(['\n', '\r']);
    if key.is_empty() || key.split('/').any(bad) {
        return Err(stage_error("invalid file key", key));
    }
    // Characters an object store can't hold in a name are encoded by `ObjectPath`.
    Ok(ObjectPath::from_iter(
        std::iter::once(root).chain(key.split('/')),
    ))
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
    pub(crate) fn new(store: Arc<dyn ObjectStore>) -> Self {
        Self { store }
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
        futures::executor::block_on(async {
            // The file is listed once its metadata is there, so the bytes go first.
            self.store
                .put(&data, PutPayload::from(bytes))
                .await
                .map_err(|e| stage_error("put", e))?;
            self.store
                .put(&meta, PutPayload::from(sidecar(&file).into_bytes()))
                .await
                .map_err(|e| stage_error("put metadata", e))?;
            Ok(file)
        })
    }

    /// The file `key`, if there is one.
    ///
    /// # Errors
    /// For an invalid key, or when the object store fails.
    pub fn head(&self, key: &str) -> SfResult<Option<StagedFile>> {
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

    /// Every file whose key is below `root` (a key prefix that ends at a
    /// segment), ordered by key.
    ///
    /// # Errors
    /// For an invalid root, or when the object store fails.
    pub fn list(&self, root: &str) -> SfResult<Vec<StagedFile>> {
        let prefix = path(META, root)?;
        futures::executor::block_on(async {
            let found: Vec<_> = self
                .store
                .list(Some(&prefix))
                .try_collect()
                .await
                .map_err(|e| stage_error("list", e))?;
            let mut files = Vec::with_capacity(found.len());
            for object in found {
                let bytes = self
                    .store
                    .get(&object.location)
                    .await
                    .map_err(|e| stage_error("list", e))?
                    .bytes()
                    .await
                    .map_err(|e| stage_error("list", e))?;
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
        for mut file in self.list(from)? {
            let old = file.key.clone();
            let rest = old.get(from.len()..).unwrap_or_default();
            file.key = format!("{to}{rest}");
            let (data, new_data) = (path(DATA, &old)?, path(DATA, &file.key)?);
            let new_meta = path(META, &file.key)?;
            futures::executor::block_on(async {
                self.store
                    .rename(&data, &new_data)
                    .await
                    .map_err(|e| stage_error("rename", e))?;
                self.store
                    .put(&new_meta, PutPayload::from(sidecar(&file).into_bytes()))
                    .await
                    .map_err(|e| stage_error("rename metadata", e))
            })?;
            self.remove(&old)?;
        }
        Ok(())
    }

    /// Removes the file `key`. Removing a file that isn't there succeeds.
    ///
    /// # Errors
    /// For an invalid key, or when the object store fails.
    pub fn remove(&self, key: &str) -> SfResult<()> {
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

/// The rows of a staged Parquet file, as Arrow record batches. `None` when
/// the bytes are not a Parquet file.
#[must_use]
pub fn read_parquet(bytes: Vec<u8>) -> Option<Vec<RecordBatch>> {
    ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes))
        .ok()?
        .build()
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()
}

/// The rows of a staged Parquet file for reading them as values: as the file
/// itself describes them, without the Arrow types that its writer may have
/// noted beside that. The second part says for each column that holds values,
/// nested ones included, whether it is a time or timestamp that only readers
/// of the newer logical types know: one that isn't in UTC, or in nanoseconds.
/// `None` when the bytes are not a Parquet file.
#[must_use]
pub fn read_parquet_values(bytes: Vec<u8>) -> Option<(Vec<RecordBatch>, Vec<bool>)> {
    let options = ArrowReaderOptions::new().with_skip_arrow_metadata(true);
    let bytes = bytes::Bytes::from(bytes);
    let reader = ParquetRecordBatchReaderBuilder::try_new_with_options(bytes, options).ok()?;
    let only_logical = |ty: Option<&LogicalType>| {
        matches!(ty, Some(LogicalType::Time(time) | LogicalType::Timestamp(time))
            if !time.is_adjusted_to_u_t_c || time.unit == TimeUnit::NANOS)
    };
    let columns = reader.parquet_schema().columns().iter();
    let numbers = columns
        .map(|c| only_logical(c.logical_type_ref()))
        .collect();
    let rows = reader.build().ok()?.collect::<Result<Vec<_>, _>>().ok()?;
    Some((rows, numbers))
}

/// The columns of a staged Parquet file, as an Arrow schema. `None` when the
/// bytes are not a Parquet file.
#[must_use]
pub fn parquet_schema(bytes: Vec<u8>) -> Option<arrow::datatypes::SchemaRef> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).ok()?;
    Some(reader.schema().clone())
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

        store.remove("s1/a.csv").unwrap();
        store.remove("s1/a.csv").unwrap();
        assert_eq!(keys("s1"), ["s1/dir/b.csv"]);
        assert!(store.read("s1/a.csv").is_err());

        for bad in ["", "a//b", "../x", "a/./b", "a/"] {
            assert!(store.put(bad, Vec::new(), None, at).is_err(), "{bad:?}");
        }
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
            std::fs::read(dir.join("stages/s1/dir/b.csv")).unwrap(),
            b"x"
        );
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
        assert_eq!(read_parquet(bytes).unwrap(), vec![batch.clone()]);
        assert_eq!(
            parquet_schema(write_parquet(&batch).unwrap()),
            Some(batch.schema())
        );
        assert_eq!(parquet_schema(b"1,2\n".to_vec()), None);
        assert_eq!(read_parquet(b"1,2\n".to_vec()), None);
        assert_eq!(read_parquet(Vec::new()), None);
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
