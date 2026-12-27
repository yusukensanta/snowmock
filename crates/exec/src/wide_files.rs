//! Timestamp columns that a partition's file has in 128 bits.
//!
//! A file counts a timestamp in nanoseconds of 64 bits, which end in 2262. One with a
//! value beyond them is to have the whole column in bytes instead (ADR 0016): the
//! 128-bit number of nanoseconds, the most significant byte first, with the sign bit
//! flipped, so that the bytes have the order of the values. That is
//! `FixedSizeBinary(16)` for a `TIMESTAMP_NTZ`. A `TIMESTAMP_LTZ`, and the instant of a
//! `TIMESTAMP_TZ`, has one more byte, which is 0. Another one would be of a format that
//! this version doesn't know, and is refused.
//!
//! Nothing writes such a file yet. A version that does may be tried and left again, so
//! this one reads its files, as far as the engine can hold their values.

use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{DataType, Int16Type};
use datafusion::error::{DataFusionError, Result};
use snowmock_core::SfError;

use crate::instants::{self, Stamp};
use crate::ltz::overflow;

/// How many bytes a `TIMESTAMP_NTZ` has.
const NTZ: i32 = 16;
/// How many a `TIMESTAMP_LTZ` has.
const LTZ: i32 = 17;

/// `stored`, a column of a file, as the type `to` of the table's column, if it is a
/// timestamp in bytes. A value that the engine can't hold is an error.
pub(crate) fn read(stored: &ArrayRef, to: &DataType) -> Result<Option<ArrayRef>> {
    let is_wide = |ty: &DataType, bytes| *ty == DataType::FixedSizeBinary(bytes);
    match Stamp::of(to) {
        Some(Stamp::Ntz) if is_wide(stored.data_type(), NTZ) => {
            instants::column(false, nanos(stored), overflow).map(Some)
        }
        Some(Stamp::Ltz) if is_wide(stored.data_type(), LTZ) => {
            instants::column(true, nanos(stored), overflow).map(Some)
        }
        Some(Stamp::Tz) => {
            let Some(parts) = stored.as_struct_opt() else {
                return Ok(None);
            };
            let [at, offsets] = parts.columns() else {
                return Ok(None);
            };
            let Some(offsets) = offsets.as_primitive_opt::<Int16Type>() else {
                return Ok(None);
            };
            if !is_wide(at.data_type(), LTZ) {
                return Ok(None);
            }
            // What a NULL struct has in its fields is arbitrary.
            let values = nanos(at).zip(offsets).enumerate();
            let values = values.map(|(i, (at, offset))| {
                if parts.is_valid(i) {
                    Ok(at?.zip(offset))
                } else {
                    Ok(None)
                }
            });
            instants::zoned_column(values, overflow).map(Some)
        }
        _ => Ok(None),
    }
}

/// The values of a column of bytes, which are 16 or 17 each.
fn nanos(stored: &ArrayRef) -> impl Iterator<Item = Result<Option<i128>>> {
    stored.as_fixed_size_binary().iter().map(|bytes| {
        let Some(bytes) = bytes else { return Ok(None) };
        match bytes.split_first_chunk::<16>() {
            Some((number, [] | [0])) => Ok(Some(i128::from_be_bytes(*number) ^ i128::MIN)),
            _ => Err(DataFusionError::External(Box::new(SfError::not_supported(
                "a timestamp in the format of a later version",
            )))),
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{FixedSizeBinaryArray, Int16Array, Int64Array, RecordBatch, StructArray};
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::{Field, Fields, Schema};
    use snowmock_core::{SfType, Timestamp, Value};
    use snowmock_storage::{FIELD_ID_KEY, PartitionStore};

    use super::*;
    use crate::tests::table;
    use crate::{ColumnSpec, Engine};

    const T0: Timestamp = Timestamp::from_micros(0);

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
            (
                instants::column(false, [Ok(Some(1))].into_iter(), overflow).unwrap(),
                &ntz,
            ),
        ] {
            assert!(read(&array, to).unwrap().is_none(), "{to}");
        }
    }
}
