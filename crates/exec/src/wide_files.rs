//! The timestamp columns of a partition's file.
//!
//! A file counts a timestamp in nanoseconds of 64 bits, which end in 2262, as every
//! version has written it. One with a value beyond them is to have the whole column as
//! the engine holds it instead, in bytes ([`crate::instants`], ADR 0016). A version that
//! does may be tried and left again, so this one reads its files, as far as its
//! timestamps can have their values. The last byte of a `TIMESTAMP_LTZ`, and of the
//! instant of a `TIMESTAMP_TZ`, is 0. Another one would be of a format that this version
//! doesn't know, and is refused.
//!
//! Nothing writes such a file yet: [`stored`] gives a file what it always had.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, Int16Array, RecordBatch, RecordBatchOptions, StructArray,
};
use arrow::datatypes::{DataType, Field, Int16Type, Schema, TimeUnit, TimestampNanosecondType};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use snowmock_core::{SfError, SfResult};

use crate::engine_error;
use crate::instants::{self, Stamp, ltz_type, ntz_type};
use crate::ltz::overflow;

/// `stored`, a column of a file, as the type `to` of the table's column, if both are the
/// same type of timestamp. A value out of range is an error.
pub(crate) fn read(stored: &ArrayRef, to: &DataType) -> Result<Option<ArrayRef>> {
    let Some(stamp) = Stamp::of(to) else {
        return Ok(None);
    };
    if stamp != Stamp::Tz {
        let ltz = stamp == Stamp::Ltz;
        let values = nanos(stored, ltz)?;
        return values
            .map(|values| instants::column(ltz, values, overflow))
            .transpose();
    }
    let Some(parts) = stored.as_struct_opt() else {
        return Ok(None);
    };
    let [at, offsets] = parts.columns() else {
        return Ok(None);
    };
    let (Some(at), Some(offsets)) = (nanos(at, true)?, offsets.as_primitive_opt::<Int16Type>())
    else {
        return Ok(None);
    };
    // What a NULL struct has in its fields is arbitrary.
    let values = at.zip(offsets).enumerate().map(|(i, (at, offset))| {
        if parts.is_valid(i) {
            Ok(at?.zip(offset))
        } else {
            Ok(None)
        }
    });
    instants::zoned_column(values, overflow).map(Some)
}

type Nanos<'a> = Box<dyn Iterator<Item = Result<Option<i128>>> + 'a>;

/// The values of a file's column of timestamps, with a zone if `ltz`. `None` for a
/// column of another type.
fn nanos(stored: &ArrayRef, ltz: bool) -> Result<Option<Nanos<'_>>> {
    let wide = if ltz { ltz_type() } else { ntz_type() };
    match stored.data_type() {
        DataType::Timestamp(TimeUnit::Nanosecond, zone) if zone.is_some() == ltz => {
            Ok(Some(Box::new(instants::of_engine(stored)?.map(Ok))))
        }
        ty if *ty == wide => {
            let known = stored
                .as_fixed_size_binary()
                .iter()
                .map(|bytes| match bytes {
                    Some(bytes) if !matches!(bytes.get(16..), Some([] | [0])) => {
                        Err(DataFusionError::External(Box::new(SfError::not_supported(
                            "a timestamp in the format of a later version",
                        ))))
                    }
                    _ => Ok(()),
                });
            let values = instants::values(stored)?;
            Ok(Some(Box::new(
                known
                    .zip(values)
                    .map(|(known, value)| known.map(|()| value)),
            )))
        }
        _ => Ok(None),
    }
}

/// `batch` as a partition's file has it.
pub(crate) fn stored(batch: &RecordBatch) -> SfResult<RecordBatch> {
    narrow(batch).map_err(|e| engine_error(&e))
}

/// `batch` with its timestamps in 64 bits.
fn narrow(batch: &RecordBatch) -> Result<RecordBatch> {
    let schema = batch.schema();
    let mut fields = Vec::with_capacity(schema.fields().len());
    let mut columns = Vec::with_capacity(schema.fields().len());
    for (field, column) in schema.fields().iter().zip(batch.columns()) {
        let column = match Stamp::of(column.data_type()) {
            None => Arc::clone(column),
            Some(Stamp::Ntz) => counted(instants::values(column)?, false)?,
            Some(Stamp::Ltz) => counted(instants::values(column)?, true)?,
            Some(Stamp::Tz) => {
                let (at, offsets): (Vec<_>, Vec<_>) =
                    instants::zoned(column)?.map(Option::unzip).unzip();
                let at = counted(at.into_iter(), true)?;
                let nulls = at.nulls().cloned();
                let DataType::Struct(parts) = column.data_type() else {
                    return Ok(batch.clone());
                };
                let types = [at.data_type().clone(), DataType::Int16];
                let parts = parts.iter().zip(types);
                let parts = parts.map(|(part, ty)| part.as_ref().clone().with_data_type(ty));
                let columns: Vec<ArrayRef> = vec![at, Arc::new(Int16Array::from(offsets))];
                Arc::new(StructArray::try_new(parts.collect(), columns, nulls)?)
            }
        };
        fields.push(Field::clone(field).with_data_type(column.data_type().clone()));
        columns.push(column);
    }
    let schema = Schema::new_with_metadata(fields, schema.metadata().clone());
    let rows = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
    Ok(RecordBatch::try_new_with_options(
        Arc::new(schema),
        columns,
        &rows,
    )?)
}

/// `value`, a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ`, as the engine's own timestamp.
pub(crate) fn counted_value(value: &ScalarValue) -> Result<ScalarValue> {
    let array = value.to_array()?;
    let ltz = Stamp::of(array.data_type()) == Some(Stamp::Ltz);
    ScalarValue::try_from_array(&counted(instants::values(&array)?, ltz)?, 0)
}

/// `values` as the engine's own timestamps, of the zone UTC if `ltz`.
fn counted(values: impl Iterator<Item = Option<i128>>, ltz: bool) -> Result<ArrayRef> {
    let out = instants::to_engine(values.map(Ok), overflow)?;
    if !ltz {
        return Ok(out);
    }
    let out = out.as_primitive::<TimestampNanosecondType>().clone();
    Ok(Arc::new(out.with_timezone("UTC")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{FixedSizeBinaryArray, Int64Array, TimestampNanosecondArray};
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::Fields;
    use snowmock_core::{SfType, Timestamp, Value};
    use snowmock_storage::{FIELD_ID_KEY, PartitionStore};

    use super::*;
    use crate::tests::table;
    use crate::{ColumnSpec, Engine};

    const T0: Timestamp = Timestamp::from_micros(0);

    const NTZ: i32 = 16;
    const LTZ: i32 = 17;

    /// 9999-12-31.
    const FAR: i128 = 253_402_214_400_000_000_000;

    fn bytes(values: &[Option<i128>], size: i32) -> ArrayRef {
        let values = values.iter().map(|value| {
            let mut bytes = (value.as_ref()? ^ i128::MIN).to_be_bytes().to_vec();
            bytes.resize(usize::try_from(size).unwrap(), 0);
            Some(bytes)
        });
        Arc::new(FixedSizeBinaryArray::try_from_sparse_iter_with_size(values, size).unwrap())
    }

    /// A `TIMESTAMP_TZ` at `+01:00`. A NULL has a value in its fields that doesn't count.
    fn zoned(values: &[Option<i128>]) -> ArrayRef {
        let at: Vec<_> = values.iter().map(|v| v.or(Some(FAR))).collect();
        let fields = Fields::from(vec![
            Field::new("instant", DataType::FixedSizeBinary(LTZ), true),
            Field::new("offset_minutes", DataType::Int16, true),
        ]);
        let offsets = Int16Array::from(vec![60; values.len()]);
        let nulls = values.iter().map(Option::is_some).collect::<Vec<_>>();
        Arc::new(StructArray::new(
            fields,
            vec![bytes(&at, LTZ), Arc::new(offsets)],
            Some(NullBuffer::from(nulls)),
        ))
    }

    fn columns() -> Vec<ColumnSpec> {
        let of = |id, name: &str, ty| ColumnSpec {
            id,
            name: name.into(),
            ty,
            nullable: true,
            fill: None,
        };
        vec![
            of(1, "ID", SfType::INTEGER),
            of(2, "N", SfType::TimestampNtz { scale: 9 }),
            of(3, "L", SfType::TimestampLtz { scale: 9 }),
            of(4, "Z", SfType::TimestampTz { scale: 9 }),
        ]
    }

    /// A partition whose three timestamp columns have `values`.
    fn partition(first: i64, values: &[Option<i128>]) -> RecordBatch {
        let ids = (first..).take(values.len()).collect::<Vec<_>>();
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from(ids)),
            bytes(values, NTZ),
            bytes(values, LTZ),
            zoned(values),
        ];
        let fields: Vec<_> = columns()
            .iter()
            .zip(&arrays)
            .map(|(column, array)| {
                let id = HashMap::from([(FIELD_ID_KEY.to_string(), column.id.to_string())]);
                Field::new(&column.name, array.data_type().clone(), true).with_metadata(id)
            })
            .collect();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).unwrap()
    }

    #[test]
    fn a_wide_column_is_read_until_a_value_does_not_fit() {
        let store = PartitionStore::in_memory();
        let near = [Some(-1), None, Some(1_704_164_645_987_654_321)];
        let far = [Some(5), Some(FAR)];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut written = runtime.block_on(store.write(&partition(1, &near))).unwrap();
        let near_only = written.clone();
        written.extend(runtime.block_on(store.write(&partition(4, &far))).unwrap());
        let engine = Engine::new(store);
        let query = |sql: &str, partitions: &[_]| {
            let mut input = table(partitions);
            input.columns = columns();
            engine.query(&sql.replace("{t}", r#""DB"."S"."T""#), vec![input], T0)
        };

        let all = r#"select "N", "L", "Z" from {t} order by "ID""#;
        let rows = query(all, &near_only).unwrap().rows;
        let want = near.map(|value| match value {
            Some(nanos) => vec![
                Value::TimestampNtz(nanos),
                Value::TimestampLtz(nanos),
                Value::TimestampTz {
                    nanos,
                    offset_minutes: 60,
                },
            ],
            None => vec![Value::Null; 3],
        });
        assert_eq!(rows, want);

        // Whatever bounds are kept of such a column, they skip no partition with a far
        // value: those of today are its bytes, and later ones may be its text.
        let mut as_text = written.clone();
        for column in as_text
            .iter_mut()
            .skip(near_only.len())
            .flat_map(|p| &mut p.columns)
        {
            if column.name != "ID" {
                column.min = Some("1970-01-01T00:00:00.000000005".into());
                column.max = Some("9999-12-31T00:00:00".into());
            }
        }
        for (column, written) in ["N", "L", "Z"]
            .into_iter()
            .flat_map(|column| [(column, &written), (column, &as_text)])
        {
            for sql in [
                format!(r#"select "{column}" from {{t}}"#),
                format!(r#"select 1 from {{t}} where "{column}" > '2100-01-01'::timestamp"#),
            ] {
                let error = query(&sql, written).unwrap_err();
                assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {}", error.message);
                assert!(
                    error.message.contains("outside 1677-09-21 to 2262-04-11"),
                    "{sql}: {}",
                    error.message
                );
            }
        }
        // The other columns of its rows are read, and it is counted.
        let rows = query(r#"select "ID" from {t} where "ID" >= 4"#, &written);
        assert_eq!(rows.unwrap().rows.len(), 2);
        let count = query("select count(*) from {t}", &written).unwrap();
        assert_eq!(
            count.rows,
            [[Value::Number {
                unscaled: 5,
                scale: 0
            }]]
        );
    }

    /// What a file has is what every version before wrote.
    #[test]
    fn a_partition_has_its_timestamps_in_64_bits() {
        let values = [Some(-1), None, Some(i64::MAX.into())];
        let batch = partition(1, &values);
        let file = stored(&batch).unwrap();
        let numbers = vec![Some(-1), None, Some(i64::MAX)];
        let ntz = TimestampNanosecondArray::from(numbers);
        let ltz = ntz.clone().with_timezone("UTC");
        let fields = Fields::from(vec![
            Field::new("instant", ltz.data_type().clone(), true),
            Field::new("offset_minutes", DataType::Int16, true),
        ]);
        let offsets = Int16Array::from(vec![Some(60), None, Some(60)]);
        let nulls = NullBuffer::from(vec![true, false, true]);
        let parts: Vec<ArrayRef> = vec![Arc::new(ltz.clone()), Arc::new(offsets)];
        let tz = StructArray::new(fields, parts, Some(nulls));
        let want: [ArrayRef; 3] = [Arc::new(ntz), Arc::new(ltz), Arc::new(tz)];
        assert_eq!(file.columns()[1..], want);
        for (field, own) in file.schema().fields().iter().zip(batch.schema().fields()) {
            assert_eq!(field.metadata(), own.metadata());
            assert_eq!(field.is_nullable(), own.is_nullable());
        }
        for (at, column) in batch.columns().iter().enumerate().skip(1) {
            let read = read(&file.columns()[at], column.data_type()).unwrap();
            let read = read.unwrap();
            assert_eq!(read.to_data().nulls(), column.to_data().nulls());
        }
        // One without rows keeps its columns.
        assert_eq!(stored(&batch.slice(0, 0)).unwrap().schema(), file.schema());
    }

    #[test]
    fn another_last_byte_is_of_a_later_format() {
        let mut one = [0x80; 17];
        one[16] = 1;
        let values = [Some(one)].into_iter();
        let array = FixedSizeBinaryArray::try_from_sparse_iter_with_size(values, LTZ).unwrap();
        let array: ArrayRef = Arc::new(array);
        let error = read(&array, &instants::ltz_type()).unwrap_err().to_string();
        assert!(error.contains("a later version"), "{error}");
    }

    /// Bytes that aren't of the column's type stay what they are.
    #[test]
    fn other_bytes_are_no_timestamps() {
        let ntz = instants::ntz_type();
        for (array, to) in [
            (bytes(&[Some(1)], LTZ), &ntz),
            (bytes(&[Some(1)], NTZ), &instants::ltz_type()),
            (bytes(&[Some(1)], NTZ), &DataType::Binary),
            (counted([Some(1)].into_iter(), true).unwrap(), &ntz),
        ] {
            assert!(read(&array, to).unwrap().is_none(), "{to}");
        }
    }
}
