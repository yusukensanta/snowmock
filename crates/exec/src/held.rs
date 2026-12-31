//! Tables whose rows the service computed: `INFORMATION_SCHEMA` views and
//! the records of staged files.
//!
//! Snowflake's cloud services layer answers such a view from its metadata, and
//! the warehouse filters, joins and sorts the rows like any others. Here the
//! service computes the rows, and [`Engine::hold`] turns them into one Arrow
//! batch that `snowmock-storage` keeps in memory under a path of its own. The
//! [`TableInput`] that comes back names that path as the table's only
//! partition, so a query reads the view like a table: the same scan, the same
//! types, and no second kind of table in the engine. The partition has no
//! statistics, so it is never pruned.

use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float64Array, RecordBatch,
    StringArray, Time64NanosecondArray,
};
use arrow::datatypes::DataType;
use snowmock_catalog::PartitionMeta;
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use snowmock_storage::held::Held;

use crate::instants::{self, Stamp};
use crate::ltz::overflow;
use crate::variant::{Kind, json};
use crate::{ColumnSpec, Engine, TableInput, arrow_type, table_schema};

/// The values of one column of a held table.
#[derive(Debug)]
pub enum HeldColumn<'a> {
    /// Texts of a VARCHAR column, or stored JSON of a semi-structured one.
    Texts(&'a [Option<String>]),
    /// Values of a column of any type that a held table has.
    Values(Vec<Value>),
}

/// A table of computed rows. The rows are readable while this lives.
#[derive(Debug)]
pub struct HeldTable {
    /// The table as a query reads it.
    pub input: TableInput,
    /// Keeps the rows; `None` for a table without rows.
    _rows: Option<Held>,
}

fn mismatch(column: &ColumnSpec, value: &Value) -> SfError {
    SfError::internal(format!(
        "held table: {value:?} in column {} of type {}",
        column.name, column.ty
    ))
}

/// The values of `column` as the Arrow array `C`: NULL, or what `read` gives. A
/// value for which that is `None` isn't of the column's type.
fn each<'a, T, C: FromIterator<Option<T>>>(
    column: &ColumnSpec,
    values: impl Iterator<Item = &'a Value>,
    read: impl Fn(&'a Value) -> Option<T>,
) -> SfResult<C> {
    values
        .map(|value| match value {
            Value::Null => Ok(None),
            value => read(value).map(Some).ok_or_else(|| mismatch(column, value)),
        })
        .collect()
}

/// `values` as the Arrow array that a scan of `column` gives.
pub(crate) fn array<'a>(
    column: &ColumnSpec,
    values: impl Iterator<Item = &'a Value>,
) -> SfResult<ArrayRef> {
    let wrong = |e: &dyn std::fmt::Display| SfError::internal(format!("held table: {e}"));
    if let Some(kind) = Kind::of_sf(column.ty) {
        // As a result shows the value: JSON.
        let texts = values
            .map(|v| match v {
                Value::Null => Ok(None),
                Value::Text(shown) => json::read(shown).map(|json| Some(json.stored())),
                other => Err(mismatch(column, other)),
            })
            .collect::<SfResult<StringArray>>()?;
        return Ok(kind.column(texts));
    }
    if column.ty == SfType::Uuid {
        let texts: StringArray = each(column, values, |v| match v {
            Value::Text(t) => Some(t.as_str()),
            _ => None,
        })?;
        let texts: ArrayRef = Arc::new(texts);
        return crate::uuid_type::stored(&texts)?
            .ok_or_else(|| SfError::internal("held table: a UUID that is no text"));
    }
    Ok(match arrow_type(column.ty)? {
        DataType::Utf8 => Arc::new(each::<_, StringArray>(column, values, |v| match v {
            Value::Text(t) => Some(t.as_str()),
            _ => None,
        })?),
        DataType::Boolean => Arc::new(each::<_, BooleanArray>(column, values, |v| match v {
            Value::Boolean(b) => Some(*b),
            _ => None,
        })?),
        DataType::Decimal128(precision, scale) => Arc::new(
            each::<_, Decimal128Array>(column, values, |v| match v {
                Value::Number { unscaled, scale: s } if i8::try_from(*s) == Ok(scale) => {
                    Some(*unscaled)
                }
                _ => None,
            })?
            .with_precision_and_scale(precision, scale)
            .map_err(|e| wrong(&e))?,
        ),
        DataType::Float64 => Arc::new(each::<_, Float64Array>(column, values, |v| match v {
            Value::Float(f) => Some(*f),
            _ => None,
        })?),
        DataType::Date32 => Arc::new(each::<_, Date32Array>(column, values, |v| match v {
            Value::Date(days) => Some(*days),
            _ => None,
        })?),
        DataType::Time64(_) => Arc::new(each::<_, Time64NanosecondArray>(
            column,
            values,
            |v| match v {
                Value::Time(nanos) => Some(*nanos),
                _ => None,
            },
        )?),
        DataType::Binary => Arc::new(each::<_, BinaryArray>(column, values, |v| match v {
            Value::Binary(bytes) => Some(bytes.as_slice()),
            _ => None,
        })?),
        ty => match Stamp::of(&ty) {
            Some(Stamp::Tz) => {
                let values: Vec<_> = each(column, values, |v| match v {
                    Value::TimestampTz {
                        nanos,
                        offset_minutes,
                    } => Some((*nanos, *offset_minutes)),
                    _ => None,
                })?;
                instants::zoned_column(values.into_iter().map(Ok), overflow)
                    .map_err(|e| wrong(&e))?
            }
            Some(stamp) => {
                let values: Vec<_> = each(column, values, |v| match (v, stamp) {
                    (Value::TimestampNtz(nanos), Stamp::Ntz)
                    | (Value::TimestampLtz(nanos), Stamp::Ltz) => Some(*nanos),
                    _ => None,
                })?;
                instants::column(stamp == Stamp::Ltz, values.into_iter().map(Ok), overflow)
                    .map_err(|e| wrong(&e))?
            }
            None => return Err(wrong(&format!("no rows of type {ty} yet"))),
        },
    })
}

impl Engine {
    /// A table named `name` with `columns` that holds `rows`, each in column
    /// order. `now` is when the statement that reads it runs.
    ///
    /// # Errors
    /// An internal error for a value that is not of its column's type.
    pub fn hold(
        &self,
        name: [String; 3],
        columns: Vec<ColumnSpec>,
        rows: &[Vec<Value>],
        now: Timestamp,
    ) -> SfResult<HeldTable> {
        if let Some(row) = rows.iter().find(|row| row.len() != columns.len()) {
            return Err(SfError::internal(format!(
                "held table: a row of {} values for {} columns",
                row.len(),
                columns.len()
            )));
        }
        let arrays = columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                array(
                    column,
                    rows.iter()
                        .map(|row| row.get(index).unwrap_or(&Value::Null)),
                )
            })
            .collect::<SfResult<Vec<_>>>()?;
        self.hold_arrays(name, columns, arrays, rows.len(), now)
    }

    /// The same table from its columns, all of `rows` values.
    ///
    /// # Errors
    /// As [`Self::hold`], and for columns of another length.
    pub fn hold_columns(
        &self,
        name: [String; 3],
        columns: Vec<(ColumnSpec, HeldColumn<'_>)>,
        rows: usize,
        now: Timestamp,
    ) -> SfResult<HeldTable> {
        let (mut specs, mut arrays) = (Vec::new(), Vec::new());
        for (spec, values) in columns {
            arrays.push(match values {
                HeldColumn::Values(values) => array(&spec, values.iter())?,
                HeldColumn::Texts(texts) => {
                    let texts: StringArray = texts.iter().map(Option::as_deref).collect();
                    match (Kind::of_sf(spec.ty), spec.ty) {
                        (Some(kind), _) => kind.column(texts),
                        (None, SfType::Varchar { .. }) => Arc::new(texts),
                        (None, ty) => {
                            return Err(SfError::internal(format!(
                                "held table: text in column {} of type {ty}",
                                spec.name
                            )));
                        }
                    }
                }
            });
            specs.push(spec);
        }
        self.hold_arrays(name, specs, arrays, rows, now)
    }

    fn hold_arrays(
        &self,
        name: [String; 3],
        columns: Vec<ColumnSpec>,
        arrays: Vec<ArrayRef>,
        rows: usize,
        now: Timestamp,
    ) -> SfResult<HeldTable> {
        if rows == 0 {
            let input = TableInput {
                name,
                columns,
                partitions: Vec::new(),
            };
            return Ok(HeldTable { input, _rows: None });
        }
        let batch = RecordBatch::try_new(table_schema(&columns)?, arrays)
            .map_err(|e| SfError::internal(format!("held table: {e}")))?;
        let held = self.storage.hold(batch);
        let partition = PartitionMeta {
            path: held.path().to_string(),
            row_count: u64::try_from(rows).unwrap_or(u64::MAX),
            bytes: 0,
            created_on: now,
            columns: Vec::new(),
        };
        let input = TableInput {
            name,
            columns,
            partitions: vec![partition],
        };
        Ok(HeldTable {
            input,
            _rows: Some(held),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use snowmock_core::{SfType, Timestamp, Value};

    use super::HeldColumn;
    use crate::{ColumnSpec, Engine};

    fn column(name: &str, ty: SfType) -> ColumnSpec {
        ColumnSpec {
            id: 0,
            name: name.to_string(),
            ty,
            nullable: true,
            fill: None,
        }
    }

    fn number(n: i128) -> Value {
        Value::Number {
            unscaled: n,
            scale: 0,
        }
    }

    #[test]
    fn held_rows_are_queried_like_a_table() {
        let engine = Engine::new(snowmock_storage::PartitionStore::in_memory());
        let name = ["D".to_string(), "S".to_string(), "T".to_string()];
        let columns = vec![
            column("NAME", SfType::TEXT),
            column("N", SfType::INTEGER),
            column("OK", SfType::Boolean),
            column("AT", SfType::TimestampLtz { scale: 9 }),
        ];
        let rows = vec![
            vec![
                Value::text("b"),
                number(2),
                Value::Boolean(true),
                Value::TimestampLtz(1_000_000_000),
            ],
            vec![Value::text("a"), number(1), Value::Null, Value::Null],
        ];
        let now = Timestamp::from_micros(0);
        let table = engine
            .hold(name.clone(), columns.clone(), &rows, now)
            .unwrap();
        let sql =
            r#"SELECT "NAME", "N" + 1, "OK", "AT" FROM "D"."S"."T" WHERE "N" < 5 ORDER BY "NAME""#;
        let result = engine.query(sql, vec![table.input.clone()], now).unwrap();
        assert_eq!(result.columns[0].ty, SfType::TEXT);
        assert_eq!(result.columns[3].ty, SfType::TimestampLtz { scale: 9 });
        assert_eq!(
            result.rows,
            vec![
                vec![Value::text("a"), number(2), Value::Null, Value::Null],
                vec![
                    Value::text("b"),
                    number(3),
                    Value::Boolean(true),
                    Value::TimestampLtz(1_000_000_000),
                ],
            ]
        );

        // Texts by column, of a VARIANT column too.
        let texts = [Some(r#"{"k":[1,2]}"#.to_string()), None];
        let columns_of = vec![
            (column("V", SfType::Variant), HeldColumn::Texts(&texts)),
            (
                column("AT", SfType::TimestampNtz { scale: 3 }),
                HeldColumn::Values(vec![Value::TimestampNtz(5_000_000), Value::Null]),
            ),
        ];
        let table = engine
            .hold_columns(name.clone(), columns_of, 2, now)
            .unwrap();
        let sql = r#"SELECT TO_JSON("V"), "AT" FROM "D"."S"."T""#;
        let result = engine.query(sql, vec![table.input.clone()], now).unwrap();
        assert_eq!(
            result.rows,
            vec![
                vec![
                    Value::text(r#"{"k":[1,2]}"#),
                    Value::TimestampNtz(5_000_000)
                ],
                vec![Value::Null, Value::Null],
            ]
        );

        // Without rows there is nothing to hold, and the table is empty.
        let empty = engine.hold(name, columns, &[], now).unwrap();
        let count = r#"SELECT COUNT(*) FROM "D"."S"."T""#;
        let result = engine.query(count, vec![empty.input.clone()], now).unwrap();
        assert_eq!(result.rows, vec![vec![number(0)]]);

        // A value of another type than its column's is a bug of the caller.
        let wrong = engine.hold(
            ["D".to_string(), "S".to_string(), "T".to_string()],
            vec![column("N", SfType::INTEGER)],
            &[vec![Value::text("x")]],
            now,
        );
        assert!(wrong.unwrap_err().message.contains("held table"));
    }
}
