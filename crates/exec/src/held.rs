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
    ArrayRef, BooleanArray, Decimal128Array, RecordBatch, StringArray, TimestampNanosecondArray,
};
use arrow::datatypes::DataType;
use snowmock_catalog::PartitionMeta;
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use snowmock_storage::held::Held;

use crate::variant::Kind;
use crate::{ColumnSpec, Engine, TableInput, arrow_type, file_schema};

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

/// `values` as the Arrow array a partition of `column` holds.
fn array<'a>(column: &ColumnSpec, values: impl Iterator<Item = &'a Value>) -> SfResult<ArrayRef> {
    Ok(match arrow_type(column.ty)? {
        DataType::Utf8 => Arc::new(
            values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    Value::Text(t) => Ok(Some(t.as_str())),
                    other => Err(mismatch(column, other)),
                })
                .collect::<SfResult<StringArray>>()?,
        ),
        DataType::Boolean => Arc::new(
            values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    Value::Boolean(b) => Ok(Some(*b)),
                    other => Err(mismatch(column, other)),
                })
                .collect::<SfResult<BooleanArray>>()?,
        ),
        DataType::Decimal128(precision, scale) => Arc::new(
            values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    Value::Number { unscaled, scale: s } if i8::try_from(*s) == Ok(scale) => {
                        Ok(Some(*unscaled))
                    }
                    other => Err(mismatch(column, other)),
                })
                .collect::<SfResult<Decimal128Array>>()?
                .with_precision_and_scale(precision, scale)
                .map_err(|e| SfError::internal(format!("held table: {e}")))?,
        ),
        DataType::Timestamp(_, None) => Arc::new(
            values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    Value::TimestampNtz(nanos) => i64::try_from(*nanos)
                        .map(Some)
                        .map_err(|_| mismatch(column, v)),
                    other => Err(mismatch(column, other)),
                })
                .collect::<SfResult<TimestampNanosecondArray>>()?,
        ),
        DataType::Timestamp(_, Some(zone)) => Arc::new(
            values
                .map(|v| match v {
                    Value::Null => Ok(None),
                    Value::TimestampLtz(nanos) => i64::try_from(*nanos)
                        .map(Some)
                        .map_err(|_| mismatch(column, v)),
                    other => Err(mismatch(column, other)),
                })
                .collect::<SfResult<TimestampNanosecondArray>>()?
                .with_timezone(zone),
        ),
        other => {
            return Err(SfError::internal(format!(
                "held table: no rows of type {other} yet"
            )));
        }
    })
}

impl Engine {
    /// A table named `name` with `columns` that holds `rows`, each in column
    /// order. `now` is when the statement that reads it runs.
    ///
    /// # Errors
    /// An internal error for a value that is not of its column's type, or a
    /// column type that no held table has yet: VARCHAR, NUMBER, BOOLEAN and
    /// `TIMESTAMP_LTZ` are built.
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
        let batch = RecordBatch::try_new(file_schema(&columns)?, arrays)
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
