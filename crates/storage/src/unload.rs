//! Writing the Parquet files of a `COPY INTO <location>`.
//!
//! Not a micro-partition: a file for others to read, with the column names of
//! the query and Snappy compression, as Snowflake writes them.

use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::datatypes::Schema;
use parquet::arrow::arrow_writer::ArrowWriterOptions;
use parquet::arrow::{ArrowSchemaConverter, ArrowWriter};
use parquet::basic::{Compression, ConvertedType, LogicalType};
use parquet::file::properties::WriterProperties;
use parquet::schema::types::{SchemaDescriptor, Type};
use snowmock_core::{SfError, SfResult};

/// How many rows are written before the size of the file is looked at.
const CHUNK: usize = 4096;

fn error(context: &str, e: impl std::fmt::Display) -> SfError {
    SfError::internal(format!("unload to Parquet: {context}: {e}"))
}

/// The Parquet schema of `schema` with the times and timestamps annotated as
/// Snowflake annotates them: by the older converted type alone, which every
/// reader knows (recorded 2026-12-26).
fn older_annotations(schema: &Schema) -> parquet::errors::Result<SchemaDescriptor> {
    let converted = ArrowSchemaConverter::new().convert(schema)?;
    let root = converted.root_schema();
    let fields = root.get_fields().iter().map(|field| {
        let info = field.get_basic_info();
        let older = match info.logical_type_ref() {
            Some(LogicalType::Time(_)) => ConvertedType::TIME_MILLIS,
            Some(LogicalType::Timestamp(_)) => ConvertedType::TIMESTAMP_MILLIS,
            _ => return Ok(field.clone()),
        };
        Type::primitive_type_builder(field.name(), field.get_physical_type())
            .with_repetition(info.repetition())
            .with_converted_type(older)
            .build()
            .map(Arc::new)
    });
    let fields = fields.collect::<parquet::errors::Result<_>>()?;
    let root = Type::group_type_builder(root.name())
        .with_fields(fields)
        .build()?;
    Ok(SchemaDescriptor::new(Arc::new(root)))
}

/// `batch` as one or more Parquet files, each with its number of rows. A file
/// ends once it has about `max_file_size` bytes, but never within a chunk of
/// rows, so it can be larger. No rows are one file without rows.
///
/// # Errors
/// When the batch can't be encoded.
pub fn write_parquet_files(
    batch: &RecordBatch,
    snappy: bool,
    max_file_size: u64,
) -> SfResult<Vec<(Vec<u8>, usize)>> {
    let limit = usize::try_from(max_file_size).unwrap_or(usize::MAX);
    let compression = if snappy {
        Compression::SNAPPY
    } else {
        Compression::UNCOMPRESSED
    };
    let properties = WriterProperties::builder()
        .set_compression(compression)
        .build();
    let descriptor = older_annotations(&batch.schema()).map_err(|e| error("schema", e))?;
    let (mut files, mut start) = (Vec::new(), 0);
    loop {
        let mut bytes = Vec::new();
        let options = ArrowWriterOptions::new()
            .with_properties(properties.clone())
            .with_parquet_schema(descriptor.clone())
            .with_skip_arrow_metadata(true);
        let mut writer = ArrowWriter::try_new_with_options(&mut bytes, batch.schema(), options)
            .map_err(|e| error("open", e))?;
        let first = start;
        while start < batch.num_rows() {
            let rows = CHUNK.min(batch.num_rows() - start);
            writer
                .write(&batch.slice(start, rows))
                .map_err(|e| error("write", e))?;
            start += rows;
            if writer.bytes_written() + writer.in_progress_size() >= limit {
                break;
            }
        }
        writer.close().map_err(|e| error("close", e))?;
        files.push((bytes, start - first));
        if start == batch.num_rows() {
            return Ok(files);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use arrow::array::{ArrayRef, Int64Array};

    use super::*;
    use crate::stage::read_parquet;

    #[test]
    fn a_file_ends_with_the_chunk_that_fills_it() {
        let ids: ArrayRef = Arc::new(Int64Array::from_iter_values(0..10_000));
        let batch = RecordBatch::try_from_iter([("id", ids)]).unwrap();
        for snappy in [true, false] {
            let files = write_parquet_files(&batch, snappy, 1).unwrap();
            let rows: Vec<_> = files.iter().map(|(_, rows)| *rows).collect();
            assert_eq!(rows, [4096, 4096, 1808]);
            let read = read_parquet(files[1].0.clone(), false, u64::MAX).unwrap();
            assert_eq!(read[0], batch.slice(4096, read[0].num_rows()));
            assert_eq!(
                write_parquet_files(&batch, snappy, u64::MAX).unwrap().len(),
                1
            );
        }
    }
}
