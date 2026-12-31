//! Parquet records as semi-structured values: what `$1` is for a Parquet
//! file, and what a `VARIANT` column gets from one.
//!
//! The rules were recorded on Snowflake on 2026-12-25 with files that pyarrow
//! wrote (`docs/internals/stages.md`):
//!
//! - NULL leaves its key out of an object. An object without keys is `null`
//!   where it is the value of a key, or the whole record, and `{}` in an array.
//! - A map is an object with the key `key_value`, an array of `key`/`value` pairs.
//! - A time or timestamp of the newer kind that isn't in UTC is the number in
//!   the file, unless `USE_LOGICAL_TYPE = TRUE`. One in UTC is a `TIMESTAMP_NTZ`,
//!   and with that option a `TIMESTAMP_LTZ`.

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Float64Type, Int64Type, Time64NanosecondType, UInt64Type,
};
use snowmock_core::{SfError, SfResult, civil};

use super::{one_type, reads_text};
use crate::instants::{self, Stamp};
use crate::ltz;
use crate::session_formats::SessionFormats;
use crate::variant::json::{Json, Number};
use crate::variant::typed::{Scale, Typed, offset};

/// How the values of a Parquet file are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParquetFormat {
    /// `BINARY_AS_TEXT`: bytes without a string type are text.
    pub binary_as_text: bool,
    /// `USE_LOGICAL_TYPE`.
    pub logical_types: bool,
    /// Whether lists, structs and maps are read; they are refused otherwise.
    pub nested: bool,
}

/// The rows of a Parquet file and what its Arrow form doesn't tell.
#[derive(Debug, Clone, Copy)]
pub struct ParquetRows<'a> {
    /// The file's path, for messages.
    pub file: &'a str,
    /// The rows.
    pub batches: &'a [RecordBatch],
    /// For each column of the file that holds values, nested ones included:
    /// whether it is a time or timestamp that is a number without
    /// `USE_LOGICAL_TYPE`.
    pub numbers: &'a [bool],
    /// The time zone of the session.
    pub zone: &'a str,
}

/// How many columns that hold values a column of type `ty` consists of.
fn leaves(ty: &DataType) -> usize {
    match ty {
        DataType::List(item) | DataType::Map(item, _) => leaves(item.data_type()),
        DataType::Struct(fields) => fields.iter().map(|f| leaves(f.data_type())).sum(),
        _ => 1,
    }
}

/// Reads columns, whose nested ones come in the order of `numbers`.
struct Reader<'a> {
    file: &'a str,
    format: ParquetFormat,
    numbers: std::slice::Iter<'a, bool>,
    zone: &'a str,
}

/// The value of a key: an object without keys is `null` there.
fn of_key(value: Json) -> Json {
    match value {
        Json::Object(pairs) if pairs.is_empty() => Json::Null,
        value => value,
    }
}

/// An object of the `pairs` whose value isn't NULL, by key.
fn object(pairs: impl Iterator<Item = (String, Json)>) -> Json {
    let mut pairs: Vec<_> = pairs
        .filter(|(_, value)| *value != Json::Undefined)
        .map(|(key, value)| (key, of_key(value)))
        .collect();
    pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
    Json::Object(pairs)
}

/// A decimal without the zeros at its end.
fn decimal(mut unscaled: i128, mut scale: u8) -> Json {
    while scale > 0 && unscaled % 10 == 0 {
        unscaled /= 10;
        scale -= 1;
    }
    Json::Number(Number::Fixed { unscaled, scale })
}

/// The numbers that the times or timestamps of `column` are in the file.
fn as_stored(name: &str, column: &ArrayRef) -> SfResult<ArrayRef> {
    let cast = |column: &ArrayRef, to: &DataType| {
        arrow::compute::cast(column, to).map_err(|e| {
            SfError::internal(format!("the numbers of the Parquet column '{name}': {e}"))
        })
    };
    match column.data_type() {
        // Arrow casts these only to a number of their own width.
        DataType::Time32(_) => cast(&cast(column, &DataType::Int32)?, &DataType::Int64),
        _ => cast(column, &DataType::Int64),
    }
}

impl Reader<'_> {
    /// The values of `column`; [`Json::Undefined`] is NULL.
    fn values(&mut self, name: &str, column: &ArrayRef) -> SfResult<Vec<Json>> {
        if !self.format.nested && column.data_type().is_nested() {
            return Err(SfError::not_supported(format!(
                "USE_VECTORIZED_SCANNER = TRUE for the nested Parquet column '{name}' as a VARIANT \
                 value ('{}')",
                self.file
            )));
        }
        match column.data_type() {
            DataType::List(_) => {
                let list = column.as_list::<i32>();
                let items = self.values(name, list.values())?;
                Ok((0..list.len())
                    .map(|row| {
                        let ends = list.value_offsets();
                        let at = |n: usize| usize::try_from(ends[n]).unwrap_or(0);
                        if list.is_null(row) {
                            return Json::Undefined;
                        }
                        let items = items[at(row)..at(row + 1)].iter();
                        Json::Array(
                            items
                                .map(|item| match item {
                                    Json::Undefined => Json::Null,
                                    item => item.clone(),
                                })
                                .collect(),
                        )
                    })
                    .collect())
            }
            DataType::Map(_, _) => {
                let map = column.as_map();
                let keys = self.values(name, map.keys())?;
                let values = self.values(name, map.values())?;
                Ok((0..map.len())
                    .map(|row| {
                        if map.is_null(row) {
                            return Json::Undefined;
                        }
                        let ends = map.value_offsets();
                        let at = |n: usize| usize::try_from(ends[n]).unwrap_or(0);
                        let pairs: Vec<Json> = (at(row)..at(row + 1))
                            .map(|i| {
                                let pair = [("key", &keys[i]), ("value", &values[i])];
                                object(pair.into_iter().map(|(k, v)| (k.to_string(), v.clone())))
                            })
                            .collect();
                        if pairs.is_empty() {
                            Json::Object(Vec::new())
                        } else {
                            Json::Object(vec![("key_value".to_string(), Json::Array(pairs))])
                        }
                    })
                    .collect())
            }
            DataType::Struct(fields) => {
                let fields = fields.clone();
                let row = column.as_struct();
                let mut children = Vec::with_capacity(fields.len());
                for (field, child) in fields.iter().zip(row.columns()) {
                    if children.iter().any(|(key, _)| key == field.name()) {
                        return Err(self.repeated(field.name()));
                    }
                    let values = self.values(field.name(), child)?;
                    children.push((field.name().clone(), values.into_iter()));
                }
                Ok((0..row.len())
                    .map(|at| {
                        // Each child gives its next value, also for a row that is NULL.
                        let pairs: Vec<_> = children
                            .iter_mut()
                            .map(|(key, values)| {
                                (key.clone(), values.next().unwrap_or(Json::Undefined))
                            })
                            .collect();
                        if row.is_null(at) {
                            Json::Undefined
                        } else {
                            object(pairs.into_iter())
                        }
                    })
                    .collect())
            }
            _ => self.leaf(name, column),
        }
    }

    fn repeated(&self, name: &str) -> SfError {
        SfError::not_supported(format!(
            "a Parquet record with two columns '{name}' as a value ('{}')",
            self.file
        ))
    }

    /// The values of a column that isn't nested.
    fn leaf(&mut self, name: &str, column: &ArrayRef) -> SfResult<Vec<Json>> {
        let is_number = self.numbers.next().copied().unwrap_or(false);
        let (column, in_utc) = if is_number && !self.format.logical_types {
            (as_stored(name, column)?, false)
        } else {
            one_type(self.file, name, column)?
        };
        let each = |value: &dyn Fn(usize) -> SfResult<Json>| -> SfResult<Vec<Json>> {
            (0..column.len())
                .map(|i| {
                    if column.is_valid(i) {
                        value(i)
                    } else {
                        Ok(Json::Undefined)
                    }
                })
                .collect()
        };
        let integer = |n: i128| {
            Json::Number(Number::Fixed {
                unscaled: n,
                scale: 0,
            })
        };
        match column.data_type() {
            DataType::Null => Ok(vec![Json::Undefined; column.len()]),
            DataType::Boolean => each(&|i| Ok(Json::Bool(column.as_boolean().value(i)))),
            DataType::Int64 => {
                each(&|i| Ok(integer(column.as_primitive::<Int64Type>().value(i).into())))
            }
            DataType::UInt64 => {
                each(&|i| Ok(integer(column.as_primitive::<UInt64Type>().value(i).into())))
            }
            DataType::Float64 => each(&|i| {
                let value = column.as_primitive::<Float64Type>().value(i);
                Ok(Json::Number(Number::Double(value)))
            }),
            DataType::Decimal128(_, scale) => {
                let scale = u8::try_from(*scale).map_err(|_| {
                    SfError::not_supported(format!(
                        "the Parquet column '{name}' with a negative scale ('{}')",
                        self.file
                    ))
                })?;
                each(&|i| {
                    let unscaled = column.as_primitive::<Decimal128Type>().value(i);
                    Ok(decimal(unscaled, scale))
                })
            }
            DataType::Utf8 => {
                each(&|i| Ok(Json::String(column.as_string::<i32>().value(i).to_string())))
            }
            DataType::Binary => each(&|i| {
                let bytes = column.as_binary::<i32>().value(i);
                if !self.format.binary_as_text {
                    return Ok(Json::Typed(Typed::Binary(bytes.to_vec())));
                }
                String::from_utf8(bytes.to_vec())
                    .map(Json::String)
                    .map_err(|_| {
                        SfError::new(
                            "100146",
                            "22000",
                            format!(
                                "Invalid UTF8 detected while decoding '0x{}'",
                                civil::hex_text(bytes)
                            ),
                        )
                    })
            }),
            DataType::Date32 => each(&|i| {
                let days = column.as_primitive::<Date32Type>().value(i);
                Ok(Json::Typed(Typed::Date(days)))
            }),
            DataType::Time64(_) => each(&|i| {
                let nanos = column.as_primitive::<Time64NanosecondType>().value(i);
                Ok(Json::Typed(Typed::Time(nanos, Scale::FULL)))
            }),
            ty if matches!(Stamp::of(ty), Some(Stamp::Ntz | Stamp::Ltz)) => {
                // One in UTC is a TIMESTAMP_LTZ only with the logical types.
                let zone = (in_utc && self.format.logical_types)
                    .then(|| ltz::zone(self.zone).map_err(|e| SfError::internal(e.to_string())))
                    .transpose()?;
                let value = |at: i128| {
                    let Some(zone) = zone else {
                        return Ok(Json::Typed(Typed::Ntz(at, Scale::FULL)));
                    };
                    let east = offset(at, zone)
                        .ok_or_else(|| SfError::internal("the offset of a timestamp"))?;
                    Ok(Json::Typed(Typed::Ltz(at, east, Scale::FULL)))
                };
                instants::values(&column)
                    .map_err(|e| crate::engine_error(&e))?
                    .map(|at| at.map_or(Ok(Json::Undefined), value))
                    .collect()
            }
            other => Err(SfError::not_supported(format!(
                "the Parquet column '{name}' of type {other} ('{}')",
                self.file
            ))),
        }
    }
}

impl ParquetRows<'_> {
    /// The values of every column whose name is `wanted`, by its name.
    fn columns(
        &self,
        format: ParquetFormat,
        wanted: &dyn Fn(&str) -> bool,
    ) -> SfResult<Vec<(String, Vec<Json>)>> {
        let Some(first) = self.batches.first() else {
            return Ok(Vec::new());
        };
        let schema = first.schema();
        let names = schema.fields().iter().map(|f| f.name().clone());
        let mut columns: Vec<_> = names.map(|name| (name, Vec::new())).collect();
        for batch in self.batches {
            let mut reader = Reader {
                file: self.file,
                format,
                numbers: self.numbers.iter(),
                zone: self.zone,
            };
            let read = columns.iter_mut().zip(batch.columns());
            for (((name, values), column), field) in read.zip(schema.fields()) {
                reader.format.binary_as_text = reads_text(field, format.binary_as_text);
                if wanted(name) {
                    values.extend(reader.values(name, column)?);
                } else {
                    let skipped = leaves(column.data_type());
                    reader.numbers.by_ref().take(skipped).for_each(drop);
                }
            }
        }
        columns.retain(|(name, _)| wanted(name));
        Ok(columns)
    }

    /// How many rows there are.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.batches.iter().map(RecordBatch::num_rows).sum()
    }

    /// Each row as one value, as a `VARIANT` column stores it, with only the
    /// keys that are `wanted`: the others are as if they were NULL.
    ///
    /// # Errors
    /// `100146` for bytes that aren't text with `BINARY_AS_TEXT`;
    /// `SNOWMOCK-0001` for a column that no value here can hold.
    pub fn records(
        &self,
        format: ParquetFormat,
        wanted: &dyn Fn(&str) -> bool,
    ) -> SfResult<Vec<Option<String>>> {
        let columns = self.columns(format, wanted)?;
        for (at, (name, _)) in columns.iter().enumerate() {
            if columns[..at].iter().any(|(other, _)| other == name) {
                return Err(SfError::not_supported(format!(
                    "a Parquet record with two columns '{name}' as a value ('{}')",
                    self.file
                )));
            }
        }
        let mut columns: Vec<_> = columns
            .into_iter()
            .map(|(name, values)| (name, values.into_iter()))
            .collect();
        Ok((0..self.rows())
            .map(|_| {
                let pairs = columns
                    .iter_mut()
                    .map(|(name, values)| (name.clone(), values.next().unwrap_or(Json::Undefined)));
                Some(of_key(object(pairs)).stored())
            })
            .collect())
    }

    /// The values of each column whose name is `wanted`, by its name, as the
    /// compact JSON that a `VARCHAR` column gets in a session with `formats`,
    /// as a cast of a `VARIANT` writes it; `None` is NULL.
    ///
    /// # Errors
    /// Those of [`Self::records`].
    pub fn compact_columns(
        &self,
        (format, formats): (ParquetFormat, &SessionFormats),
        wanted: &dyn Fn(&str) -> bool,
    ) -> SfResult<Vec<(String, Vec<Option<String>>)>> {
        let zone = ltz::zone(self.zone).map_err(|e| SfError::internal(e.to_string()))?;
        let text = |value: Json| match value {
            Json::Undefined => Ok(None),
            value => match of_key(value) {
                Json::Null => Ok(None),
                value => Ok(Some(value.printed(formats, zone)?.compact())),
            },
        };
        self.columns(format, wanted)?
            .into_iter()
            .map(|(name, values)| {
                let values = values.into_iter().map(text).collect::<SfResult<_>>()?;
                Ok((name, values))
            })
            .collect()
    }

    /// The values of each column whose name is `wanted`, by its name, stored
    /// the same way; `None` is NULL.
    ///
    /// # Errors
    /// Those of [`Self::records`].
    pub fn stored_columns(
        &self,
        format: ParquetFormat,
        wanted: &dyn Fn(&str) -> bool,
    ) -> SfResult<Vec<(String, Vec<Option<String>>)>> {
        Ok(self
            .columns(format, wanted)?
            .into_iter()
            .map(|(name, values)| {
                let stored = values
                    .into_iter()
                    .map(|value| (value != Json::Undefined).then(|| of_key(value).stored()))
                    .collect();
                (name, stored)
            })
            .collect())
    }
}
