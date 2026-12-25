//! Tables whose rows the service computed: `INFORMATION_SCHEMA` views.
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
use snowmock_core::{SfError, SfResult, Timestamp, Value};
use snowmock_storage::held::Held;

use crate::{ColumnSpec, Engine, TableInput, arrow_type, file_schema};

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

/// One column of `rows` as the Arrow array a partition of `column` holds.
fn array(column: &ColumnSpec, index: usize, rows: &[Vec<Value>]) -> SfResult<ArrayRef> {
    let values = rows
        .iter()
        .map(|row| row.get(index).unwrap_or(&Value::Null));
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
        if rows.is_empty() {
            let input = TableInput {
                name,
                columns,
                partitions: Vec::new(),
            };
            return Ok(HeldTable { input, _rows: None });
        }
        let arrays = columns
            .iter()
            .enumerate()
            .map(|(index, column)| array(column, index, rows))
            .collect::<SfResult<Vec<_>>>()?;
        let batch = RecordBatch::try_new(file_schema(&columns)?, arrays)
            .map_err(|e| SfError::internal(format!("held table: {e}")))?;
        let held = self.storage.hold(batch);
        let partition = PartitionMeta {
            path: held.path().to_string(),
            row_count: u64::try_from(rows.len()).unwrap_or(u64::MAX),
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
