//! Rows that are readable like a partition without ever being a file.
//!
//! Snowflake answers a query over an `INFORMATION_SCHEMA` view from the
//! metadata its cloud services layer keeps; no micro-partition holds those
//! rows. snowmock computes them in the service for each statement and hands
//! them to the engine as one batch. The batch gets a path under `held/`, so
//! that a table version can name it next to real partitions, and
//! [`crate::PartitionStore::read`] returns it from memory. Nothing is written
//! to the object store, and the batch is gone when its [`Held`] is dropped:
//! at the end of the statement that asked for it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use arrow::array::RecordBatch;
use snowmock_core::{SfError, SfResult};

/// The prefix of every held batch's path. No partition file has it.
const PREFIX: &str = "held/";

/// Whether `path` names a held batch and not a partition file.
pub(crate) fn is_held(path: &str) -> bool {
    path.starts_with(PREFIX)
}

/// The held batches of one store, by path.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shelf(Arc<Mutex<HashMap<String, RecordBatch>>>);

impl Shelf {
    pub(crate) fn hold(&self, batch: RecordBatch) -> Held {
        let path = format!("{PREFIX}{}", uuid::Uuid::new_v4());
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.clone(), batch);
        Held {
            path,
            shelf: self.clone(),
        }
    }

    pub(crate) fn read(&self, path: &str) -> SfResult<Vec<RecordBatch>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
            .map(|batch| vec![batch.clone()])
            .ok_or_else(|| SfError::internal(format!("storage: held rows {path} are gone")))
    }
}

/// A batch kept in memory. Dropping this forgets the batch.
#[derive(Debug)]
pub struct Held {
    path: String,
    shelf: Shelf,
}

impl Held {
    /// The path [`crate::PartitionStore::read`] returns the batch for.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.shelf
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.path);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, RecordBatch};
    use arrow::datatypes::{DataType, Field, Schema};

    use crate::PartitionStore;

    #[tokio::test]
    async fn a_held_batch_is_read_until_it_is_dropped() {
        let store = PartitionStore::in_memory();
        let schema = Arc::new(Schema::new(vec![Field::new("N", DataType::Int64, true)]));
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![1, 2]))]).unwrap();
        let held = store.hold(batch.clone());
        // A clone of the store is the same store.
        let read = store.clone().read(held.path()).await.unwrap();
        assert_eq!(read, vec![batch]);
        let path = held.path().to_string();
        drop(held);
        let gone = store.read(&path).await.unwrap_err();
        assert!(gone.message.contains("are gone"), "{}", gone.message);
    }
}
