//! Data statements (issue #61): `SELECT ... FROM` and `INSERT`.
//!
//! The service resolves table names against the session (cloud services),
//! picks the partitions of each table's current version from the catalog, and
//! hands the normalised SQL to the engine (compute). For `INSERT` the engine
//! writes new partitions and the catalog appends them to the table: a new
//! table version, as in Snowflake.

use snowmock_catalog::{ColumnStats, PartitionMeta, Table, model::does_not_exist};
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_exec::{ColumnSpec, TableInput};
use snowmock_sql::{ObjName, SqlQuery, engine_expr};

use crate::catalog_exec::{CatalogExec, Output};
use crate::{Column, StatementKind};

fn spec(t: &Table) -> Vec<ColumnSpec> {
    t.columns
        .iter()
        .map(|c| ColumnSpec {
            name: c.name.clone(),
            ty: c.ty,
            nullable: c.nullable,
        })
        .collect()
}

impl CatalogExec<'_> {
    /// Loads a table and its current partitions for the engine.
    fn table_input(&self, name: &ObjName, action: &str) -> SfResult<(Table, TableInput)> {
        let (d, s, t) = self.resolve_table(name, action)?;
        let table = self.store.table(&d, &s, &t)?.ok_or_else(|| {
            SfError::new(
                "002003",
                "42S02",
                format!(
                    "SQL compilation error:\nObject '{name}' does not exist or not authorized."
                ),
            )
        })?;
        let partitions = self
            .store
            .partitions((&d, &s, &t))?
            .into_iter()
            .map(|p| p.path)
            .collect();
        let input = TableInput {
            name: [d, s, t],
            columns: spec(&table),
            partitions,
        };
        Ok((table, input))
    }

    /// Resolves every table a query reads; returns them and the engine SQL.
    fn prepare(&self, query: &SqlQuery, action: &str) -> SfResult<(String, Vec<TableInput>)> {
        let mut inputs: Vec<(ObjName, TableInput)> = Vec::new();
        for name in query.tables() {
            let (_, input) = self.table_input(&name, action)?;
            inputs.push((name, input));
        }
        let sql = query.render(&|name| {
            inputs
                .iter()
                .find(|(n, _)| n == name)
                .map_or_else(|| name.clone(), |(_, t)| ObjName(t.name.to_vec()))
        });
        Ok((sql, inputs.into_iter().map(|(_, t)| t).collect()))
    }

    pub(crate) fn run_query(&self, query: &SqlQuery) -> SfResult<Output> {
        let (sql, tables) = self.prepare(query, "SELECT")?;
        let result = self.engine.query(&sql, tables)?;
        Ok(Output {
            kind: StatementKind::Select,
            columns: result
                .columns
                .into_iter()
                .map(|(name, ty)| Column {
                    name,
                    ty,
                    nullable: true,
                })
                .collect(),
            rows: result.rows,
        })
    }

    pub(crate) fn run_insert(
        &self,
        table: &ObjName,
        columns: &[String],
        source: &SqlQuery,
    ) -> SfResult<Output> {
        let (target, input) = self.table_input(table, "INSERT")?;
        let mut positions = Vec::with_capacity(target.columns.len());
        if columns.is_empty() {
            positions.extend(0..target.columns.len());
        } else {
            for c in columns {
                let idx = target.columns.iter().position(|col| col.name == *c).ok_or_else(|| {
                    SfError::new(
                        "000904",
                        "42000",
                        format!("SQL compilation error: error line 0 at position 0\ninvalid identifier '{c}'"),
                    )
                })?;
                positions.push(idx);
            }
        }
        let (mut sql, tables) = self.prepare(source, "INSERT")?;
        if let Some(text_rows) = source.values_as_text() {
            sql = text_rows;
        }
        // Omitted columns with a DEFAULT get it, evaluated by the engine next to
        // the source rows.
        let defaults: Vec<(usize, String)> = target
            .columns
            .iter()
            .enumerate()
            .filter(|(i, _)| !positions.contains(i))
            .filter_map(|(i, c)| c.default.as_deref().map(|d| (i, d)))
            .map(|(i, d)| engine_expr(d).map(|e| (i, e)))
            .collect::<SfResult<_>>()?;
        if !defaults.is_empty() {
            let extra: Vec<String> = defaults
                .iter()
                .enumerate()
                .map(|(n, (_, e))| format!("{e} AS \"__DEFAULT_{n}\""))
                .collect();
            sql = format!(
                "SELECT *, {} FROM ({sql}) AS \"__SOURCE\"",
                extra.join(", ")
            );
            positions.extend(defaults.iter().map(|(i, _)| *i));
        }
        let inserted = self.engine.insert(input.columns, positions, &sql, tables)?;
        let [d, s, t] = &input.name;
        let parts = inserted
            .partitions
            .into_iter()
            .map(|p| PartitionMeta {
                path: p.path,
                row_count: p.row_count,
                bytes: p.bytes,
                created_on: self.now,
                columns: p
                    .columns
                    .into_iter()
                    .map(|c| ColumnStats {
                        name: c.name,
                        min: c.min,
                        max: c.max,
                        null_count: c.null_count,
                    })
                    .collect(),
            })
            .collect();
        self.store.add_partitions((d, s, t), parts).map_err(|e| {
            if e.code == "002003" {
                does_not_exist("Table", t)
            } else {
                e
            }
        })?;
        Ok(Output {
            kind: StatementKind::Insert,
            columns: vec![Column {
                name: "number of rows inserted".to_string(),
                ty: SfType::INTEGER,
                nullable: false,
            }],
            rows: vec![vec![Value::Number {
                unscaled: i128::from(inserted.rows),
                scale: 0,
            }]],
        })
    }
}
