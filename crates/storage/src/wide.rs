//! PROTOTYPE (#973): wide timestamps, and the files that hold them.
#![allow(clippy::pedantic, missing_docs)]
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch, TimestampNanosecondArray};
use arrow::datatypes::{DataType, Schema, TimeUnit};

#[must_use]
pub fn encode(v: i128) -> [u8; 16] {
    (v ^ i128::MIN).to_be_bytes()
}

#[must_use]
pub fn decode(b: &[u8]) -> i128 {
    i128::from_be_bytes(b.try_into().unwrap_or_default()) ^ i128::MIN
}

/// The column as 64-bit nanoseconds, if every value fits.
#[must_use]
pub fn narrowed(col: &ArrayRef) -> Option<ArrayRef> {
    let wide = col.as_fixed_size_binary_opt()?;
    let mut out = Vec::with_capacity(col.len());
    for v in wide.iter() {
        out.push(match v {
            Some(v) => Some(i64::try_from(decode(v)).ok()?),
            None => None,
        });
    }
    Some(Arc::new(TimestampNanosecondArray::from(out)))
}

/// `batch` as its file has it: a wide column whose values all fit is what it always was.
#[must_use]
pub fn for_file(batch: &RecordBatch) -> RecordBatch {
    let mut fields = Vec::new();
    let mut columns = Vec::new();
    for (f, c) in batch.schema().fields().iter().zip(batch.columns()) {
        match narrowed(c) {
            Some(n) => {
                let ty = DataType::Timestamp(TimeUnit::Nanosecond, None);
                fields.push(Arc::new(f.as_ref().clone().with_data_type(ty)));
                columns.push(n);
            }
            None => {
                fields.push(f.clone());
                columns.push(c.clone());
            }
        }
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap_or_else(|_| batch.clone())
}
