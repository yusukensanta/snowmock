//! The timestamp columns of a partition's file.
//!
//! A file counts a timestamp in nanoseconds of 64 bits, which end in 2262, as every
//! version has written it. A column with a value beyond them is in the file as the
//! engine holds it instead, in bytes ([`crate::instants`], ADR 0016), and only that
//! column of only that partition ([`Form`]): an older version reads all the others. The
//! last byte of a `TIMESTAMP_LTZ`, and of the instant of a `TIMESTAMP_TZ`, is 0. Another
//! one would be of a format that this version doesn't know, and is refused.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, Int16Array, RecordBatch, RecordBatchOptions, StructArray,
};
use arrow::datatypes::{DataType, Field, Int16Type, Schema, TimeUnit, TimestampNanosecondType};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use snowmock_core::{SfError, SfResult};

use snowmock_storage::FileForm;

use crate::instants::{self, Stamp, ltz_type, ntz_type};
use crate::ltz::{overflow, wide};
use crate::{as_text, engine_error};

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

/// How a partition's file has its timestamps.
pub(crate) struct Form;

impl FileForm for Form {
    fn stored(&self, rows: &RecordBatch) -> SfResult<RecordBatch> {
        narrow(rows).map_err(|e| engine_error(&e))
    }

    /// The text that Arrow gives a timestamp of 64 bits. An older version, and the
    /// pruner here, can't read one beyond them, and keep the partition.
    fn bound(&self, column: &ArrayRef, at: usize) -> Option<String> {
        let zone = match Stamp::of(column.data_type())? {
            Stamp::Ntz => "",
            Stamp::Ltz => "Z",
            Stamp::Tz => return None,
        };
        let value = instants::value(column, at).ok()??;
        Some(format!("{}{zone}", as_text::exact_timestamp(value)))
    }
}

/// `batch`, the rows of one partition, with each of its timestamp columns in 64 bits if
/// all of its values fit there.
fn narrow(batch: &RecordBatch) -> Result<RecordBatch> {
    let schema = batch.schema();
    let mut fields = Vec::with_capacity(schema.fields().len());
    let mut columns = Vec::with_capacity(schema.fields().len());
    for (field, column) in schema.fields().iter().zip(batch.columns()) {
        let column = match Stamp::of(column.data_type()) {
            None => Arc::clone(column),
            Some(stamp) if !in_64_bits(column, stamp)? => whole(column, stamp)?,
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

/// Whether each value of `column` is one of 64 bits.
fn in_64_bits(column: &ArrayRef, stamp: Stamp) -> Result<bool> {
    let fits = |at: Option<i128>| at.is_none_or(|at| i64::try_from(at).is_ok());
    Ok(match stamp {
        Stamp::Tz => instants::zoned(column)?.all(|value| fits(value.map(|(at, _)| at))),
        _ => instants::values(column)?.all(fits),
    })
}

/// `column` as the engine holds it, without what a NULL has in its bytes.
fn whole(column: &ArrayRef, stamp: Stamp) -> Result<ArrayRef> {
    match stamp {
        Stamp::Tz => instants::zoned_column(instants::zoned(column)?.map(Ok), overflow),
        _ => instants::column(
            stamp == Stamp::Ltz,
            instants::values(column)?.map(Ok),
            overflow,
        ),
    }
}

/// `value`, a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ`, as the engine's own timestamp.
pub(crate) fn counted_value(value: &ScalarValue) -> Result<ScalarValue> {
    let array = value.to_array()?;
    let ltz = Stamp::of(array.data_type()) == Some(Stamp::Ltz);
    ScalarValue::try_from_array(&counted(instants::values(&array)?, ltz)?, 0)
}

/// `values` as the engine's own timestamps, of the zone UTC if `ltz`.
fn counted(values: impl Iterator<Item = Option<i128>>, ltz: bool) -> Result<ArrayRef> {
    let out = instants::to_engine(values.map(Ok), || wide("where 64 bits are needed"))?;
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

    fn wide(ty: &DataType) -> bool {
        match ty {
            DataType::Struct(parts) => wide(parts[0].data_type()),
            ty => matches!(ty, DataType::FixedSizeBinary(_)),
        }
    }

    /// Only the partitions, and there only the columns, that have a far value.
    #[test]
    fn a_column_is_wide_where_a_value_needs_it() {
        let store = PartitionStore::in_memory().with_rows_per_partition(2);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let near = [Some(1), Some(2)];
        let far = [Some(5), Some(FAR)];
        // Two partitions of one write.
        let both = partition(1, &[near, far].concat());
        let mut columns = both.columns().to_vec();
        columns[2] = bytes(&[Some(1), None, Some(2), Some(i64::MAX.into())], LTZ);
        let both = RecordBatch::try_new(both.schema(), columns).unwrap();
        let written = runtime.block_on(store.write_as(&both, &Form)).unwrap();
        let types = |at: usize| -> Vec<bool> {
            let file = runtime.block_on(store.read(&written[at].path)).unwrap();
            let fields = file[0].schema();
            fields
                .fields()
                .iter()
                .map(|f| wide(f.data_type()))
                .collect()
        };
        assert_eq!(types(0), [false; 4]);
        assert_eq!(types(1), [false, true, false, true]);
        // The bounds are the timestamps' text in both forms.
        let bounds = |at: usize, column: usize| {
            let column = &written[at].columns[column];
            (column.min.clone().unwrap(), column.max.clone().unwrap())
        };
        let nanos = |n: i32| format!("1970-01-01T00:00:00.00000000{n}");
        assert_eq!(bounds(0, 1), (nanos(1), nanos(2)));
        assert_eq!(bounds(1, 1), (nanos(5), "9999-12-31T00:00:00".into()));
        let ltz = (nanos(2) + "Z", "2262-04-11T23:47:16.854775807Z".into());
        assert_eq!(bounds(1, 2), ltz);
        assert_eq!(
            bounds(1, 3),
            (nanos(5) + "Z", "9999-12-31T00:00:00Z".into())
        );
    }

    /// A comparison with a constant.
    type Test = fn(&i128, &i128) -> bool;

    /// A filter skips no partition that has a row for it, whatever the partitions have:
    /// each filter gives the rows that it gives where nothing can be skipped.
    #[test]
    fn no_partition_with_a_far_value_is_skipped_wrongly() {
        const PAST: i128 = -62_135_596_800_000_000_000;
        const DAY: i128 = 86_400_000_000_000;
        let near = 19_800 * DAY;
        let store = PartitionStore::in_memory();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let parts: [&[Option<i128>]; 8] = [
            &[Some(near), Some(near + DAY)],
            &[Some(near), Some(FAR)],
            &[Some(PAST), Some(near)],
            &[Some(PAST), None, Some(FAR)],
            &[Some(FAR), Some(FAR - DAY)],
            &[Some(PAST), Some(PAST + DAY)],
            &[None, None],
            &[Some(i64::MAX.into()), Some(i64::MIN.into())],
        ];
        let (mut written, mut all) = (Vec::new(), Vec::<Option<i128>>::new());
        for values in parts {
            let rows = partition(i64::try_from(all.len()).unwrap(), values);
            written.extend(runtime.block_on(store.write_as(&rows, &Form)).unwrap());
            all.extend(values);
        }
        let engine = Engine::new(store);
        let ids = |sql: &str| -> (Vec<Vec<Value>>, u64) {
            let mut input = table(&written);
            input.columns = columns();
            let sql = sql.replace("{t}", r#""DB"."S"."T""#);
            let result = engine.query(&sql, vec![input], T0);
            let result = result.unwrap_or_else(|e| panic!("{sql}: {}", e.message));
            (result.rows, result.scan.partitions_scanned)
        };
        let mut fewest = u64::MAX;
        for column in ["N", "L", "Z"] {
            let ty = match column {
                "N" => "timestamp",
                "L" => "timestamp_ltz",
                _ => "timestamp_tz",
            };
            let constants = [
                ("0001-01-01", PAST),
                ("1500-01-01", -14_831_769_600_000_000_000),
                ("2024-03-18", near),
                ("2100-01-01", 4_102_444_800_000_000_000),
                ("9999-12-30", FAR - DAY),
                ("9999-12-31", FAR),
            ];
            for (text, at) in constants {
                let text = match ty {
                    "timestamp" => format!("cast('{text}' as timestamp)"),
                    "timestamp_ltz" => format!("snowmock_to_ltz('{text}')"),
                    _ => format!("snowmock_timestamp_tz('{text}', 9, false)"),
                };
                let tests: [(&str, Test); 6] = [
                    ("=", i128::eq),
                    ("<", i128::lt),
                    ("<=", i128::le),
                    (">", i128::gt),
                    (">=", i128::ge),
                    ("<>", i128::ne),
                ];
                for (op, holds) in tests {
                    let sql = format!(
                        r#"select "ID" from {{t}} where "{column}" {op} {text} order by "ID""#
                    );
                    let (rows, scanned) = ids(&sql);
                    let want = all.iter().enumerate();
                    let want: Vec<_> = want
                        .filter(|(_, value)| value.is_some_and(|value| holds(&value, &at)))
                        .map(|(id, _)| {
                            vec![Value::Number {
                                unscaled: i128::try_from(id).unwrap(),
                                scale: 0,
                            }]
                        })
                        .collect();
                    assert_eq!(rows, want, "{sql}");
                    fewest = fewest.min(scanned);
                }
            }
            let sql = format!(r#"select count(*) from {{t}} where "{column}" is null"#);
            let (rows, _) = ids(&sql);
            let three = Value::Number {
                unscaled: 3,
                scale: 0,
            };
            assert_eq!(rows, [[three]], "{sql}");
        }
        // It does skip some.
        assert!(fewest < 8, "{fewest}");
    }

    /// What a file has is what every version before wrote.
    #[test]
    fn a_partition_has_its_timestamps_in_64_bits() {
        let values = [Some(-1), None, Some(i64::MAX.into())];
        let batch = partition(1, &values);
        let file = Form.stored(&batch).unwrap();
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
        assert_eq!(
            Form.stored(&batch.slice(0, 0)).unwrap().schema(),
            file.schema()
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
            (counted([Some(1)].into_iter(), true).unwrap(), &ntz),
        ] {
            assert!(read(&array, to).unwrap().is_none(), "{to}");
        }
    }
}
