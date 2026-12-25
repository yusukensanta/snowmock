//! Data statements (issue #61): `SELECT ... FROM`, `INSERT`, `DELETE`, `UPDATE`,
//! `MERGE` (in `merge.rs`) and `TRUNCATE TABLE`.
//!
//! The service resolves table names against the session (cloud services),
//! picks the partitions of each table's current version from the catalog, and
//! hands the normalised SQL to the engine (compute). For `INSERT` the engine
//! writes new partitions and the catalog appends them to the table: a new
//! table version, as in Snowflake. `DELETE` and `UPDATE` are copy-on-write:
//! the engine writes the rows of the next version into new partitions, and the
//! catalog swaps the table's list for them. `TRUNCATE` swaps it for an empty one.

use snowmock_catalog::{ColumnStats, PartitionMeta, Table, model::does_not_exist};
use snowmock_core::stack::{self, on_own_stack};
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_exec::{
    Change, ColumnSpec, Planning, ResultColumn, ScanStats, StatementTime, TableInput, stack_for,
};
use snowmock_sql::{BindLiteral, ObjName, SqlQuery, VariableRef, is_large, is_string_constant};
use snowmock_storage::PartitionInfo;

use crate::catalog_exec::{CatalogExec, Output};
use crate::{Bind, Column};

mod merge;

/// Snowflake's error for a single-row subquery that returns several rows.
fn single_row_error() -> SfError {
    SfError::new(
        "090150",
        "22000",
        "Single-row subquery returns more than one row.",
    )
}

/// A converted bind value as a SQL literal (rendered and quoted by the parser).
fn literal(value: Value) -> SfResult<BindLiteral> {
    Ok(match value {
        Value::Null => BindLiteral::Null,
        Value::Boolean(b) => BindLiteral::Boolean(b),
        Value::Text(t) => BindLiteral::Text(t),
        Value::Float(f) if f.is_finite() => BindLiteral::Number(format!("{f:?}")),
        Value::Number { unscaled, scale } => {
            let digits = unscaled.unsigned_abs().to_string();
            let scale = usize::from(scale);
            let padded = format!("{digits:0>width$}", width = scale + 1);
            let (int, frac) = padded.split_at(padded.len() - scale);
            let sign = if unscaled < 0 { "-" } else { "" };
            BindLiteral::Number(if frac.is_empty() {
                format!("{sign}{int}")
            } else {
                format!("{sign}{int}.{frac}")
            })
        }
        other => return Err(SfError::not_supported(format!("bind value {other:?}"))),
    })
}

/// The literal for one bind (scalar binds) or one row of it (array binds).
fn bind_literal(bind: &Bind, row: Option<usize>) -> SfResult<BindLiteral> {
    let value = match (row, &bind.array) {
        (Some(r), Some(values)) => values.get(r).cloned().flatten(),
        _ => bind.value.clone(),
    };
    let (_, v) = bind.convert(value.as_deref())?;
    literal(v)
}

/// The engine's view of a table's columns. A column's DEFAULT is also what
/// partitions written before the column was added hold in it.
fn spec(t: &Table) -> Vec<ColumnSpec> {
    t.columns
        .iter()
        .map(|c| ColumnSpec {
            id: c.id,
            name: c.name.clone(),
            ty: c.ty,
            nullable: c.nullable,
            fill: c.default.clone(),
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
        let partitions = self.store.partitions((&d, &s, &t))?;
        let input = TableInput {
            name: [d, s, t],
            columns: spec(&table),
            partitions,
        };
        Ok((table, input))
    }

    /// Resolves every table a query reads; returns them and the engine SQL.
    fn prepare(&self, query: &SqlQuery, action: &str) -> SfResult<(String, Vec<TableInput>)> {
        let sequenced = self.with_sequences(query);
        let query = sequenced.as_ref().unwrap_or(query);
        let mut inputs: Vec<(ObjName, TableInput)> = Vec::new();
        for name in query.tables() {
            // The records of staged files, for the INSERT of a COPY.
            let held = self
                .held
                .borrow()
                .iter()
                .find(|h| name.0 == h.input.name)
                .map(|h| h.input.clone());
            let input = match held {
                Some(held) => held,
                None => match self.metadata_view(&name, action)? {
                    Some(view) => view,
                    None => self.table_input(&name, action)?.1,
                },
            };
            inputs.push((name, input));
        }
        let resolve = |name: &ObjName| {
            inputs
                .iter()
                .find(|(n, _)| n == name)
                .map_or_else(|| name.clone(), |(_, t)| ObjName(t.name.to_vec()))
        };
        let columns = |full: &[String]| {
            inputs
                .iter()
                .find(|(_, t)| t.name.as_slice() == full)
                .map(|(_, t)| t.columns.iter().map(|c| c.name.clone()).collect())
        };
        let widest = inputs.iter().map(|(_, t)| t.columns.len()).max();
        let sql = if let Some(sql) = query.render_short(&resolve, &columns, widest.unwrap_or(0))? {
            sql
        } else {
            // A short text becomes a large one, whose trees need a turn and a stack that the
            // text didn't tell. Nothing large is held while this waits.
            self.take_turn();
            on_own_stack(stack::STATEMENT, || {
                query.render_checked(&resolve, &columns)
            })??
        };
        // Two spellings of one name (`t` and `s.t`) are one table to the engine.
        let mut tables: Vec<TableInput> = Vec::with_capacity(inputs.len());
        for (_, input) in inputs {
            if tables.iter().all(|t| t.name != input.name) {
                tables.push(input);
            }
        }
        Ok((sql, tables))
    }

    /// The query with `$name` and `GETVARIABLE('name')` replaced by the
    /// session's variables.
    fn with_variables(&self, query: &SqlQuery) -> SfResult<SqlQuery> {
        query.with_variables(&|reference, at| match reference {
            VariableRef::GetComputed(arg) => {
                let name = self.constant_text(arg)?;
                Ok(crate::variables::get_literal(
                    self.variables,
                    name.as_deref(),
                ))
            }
            other => crate::variables::reference(self.variables, other, at),
        })
    }

    /// The text `arg`, the argument of `GETVARIABLE`, computes: the engine
    /// evaluates it. `None` for NULL.
    fn constant_text(&self, arg: &str) -> SfResult<Option<String>> {
        let not_constant = |found: &str| {
            SfError::new(
                "001015",
                "22023",
                format!(
                    "SQL compilation error:\nargument 0 to function GETVARIABLE needs to be constant, found '{found}'"
                ),
            )
        };
        let result = self
            .engine
            .query(&format!("SELECT {arg}"), Vec::new(), self.statement_time())
            .map_err(|_| not_constant(arg))?;
        match result.rows.first().and_then(|row| row.first()) {
            Some(Value::Text(name)) => Ok(Some(name.clone())),
            Some(Value::Null) => Ok(None),
            _ => Err(not_constant(&format!("CAST({arg} AS VARCHAR(134217728))"))),
        }
    }

    /// Fills in placeholders from scalar binds.
    fn bound(&self, query: &SqlQuery) -> SfResult<SqlQuery> {
        let query = &self.with_variables(query)?;
        query.bind(&|pos, placeholder| {
            let bind = self
                .binds
                .get(&pos)
                .ok_or_else(|| placeholder.missing_bind())?;
            if bind.array.is_some() {
                return Err(SfError::not_supported(
                    "array binding outside INSERT ... VALUES",
                ));
            }
            bind_literal(bind, None)
        })
    }

    /// Fills in an INSERT's placeholders: one row per element when the binds
    /// are arrays (bulk INSERT), otherwise as scalars.
    fn bound_rows(&self, source: &SqlQuery) -> SfResult<SqlQuery> {
        let source = &self.with_variables(source)?;
        let lengths: Vec<usize> = self
            .binds
            .values()
            .filter_map(|b| b.array.as_ref().map(Vec::len))
            .collect();
        let Some(&rows) = lengths.first() else {
            return self.bound(source);
        };
        if lengths.iter().any(|&n| n != rows) {
            return Err(SfError::new(
                "002049",
                "42601",
                "SQL compilation error:\nArray bind variables must all have the same length.",
            ));
        }
        source.bind_rows(rows, &|row, pos, placeholder| {
            let bind = self
                .binds
                .get(&pos)
                .ok_or_else(|| placeholder.missing_bind())?;
            bind_literal(bind, Some(row))
        })
    }

    /// Fills in placeholders for a describe request: the binds that were
    /// sent (an array's first element), NULL for the rest. Only the result's
    /// shape is wanted, and drivers describe before they have values.
    fn described(&self, query: &SqlQuery) -> SfResult<SqlQuery> {
        let query = &self.with_variables(query)?;
        query.bind(&|pos, _| match self.binds.get(&pos) {
            Some(bind) => bind_literal(bind, bind.array.as_ref().map(|_| 0)),
            None => Ok(BindLiteral::Null),
        })
    }

    /// When and where the statement runs, for the engine's current-time
    /// functions: its start time and the session's time zone and week parameters.
    fn statement_time(&self) -> StatementTime {
        StatementTime {
            start: self.now,
            time_zone: crate::time_zone(self.session_parameters),
            week_start: crate::week_start(self.session_parameters),
            week_of_year_policy: crate::week_of_year_policy(self.session_parameters),
        }
    }

    /// Waits for a turn if the statement has none. For one whose text didn't tell that it is
    /// large, for example because it reads a long DEFAULT.
    fn take_turn(&self) {
        let turn = self.turn.take().unwrap_or_else(|| self.large.enter());
        self.turn.set(Some(turn));
    }

    /// How the engine is to run its SQL, which is all that is left of the statement by now:
    /// a large one is planned apart, and its turn ends when it takes long. `stack` is what
    /// it can need.
    fn planning(&self, stack: usize) -> Planning<impl FnOnce()> {
        if stack > stack::WORKER {
            self.take_turn();
        }
        let turn = self.turn.take();
        let apart = turn.is_some();
        self.turn.set(turn);
        Planning {
            stack,
            apart,
            if_long: || drop(self.turn.take()),
        }
    }

    /// The engine's SQL of a query and its tables.
    fn prepared(&self, query: &SqlQuery) -> SfResult<(String, Vec<TableInput>)> {
        self.prepare(&self.bound(query)?, "SELECT")
    }

    pub(crate) fn run_query(&self, query: SqlQuery) -> SfResult<Output> {
        let (sql, tables) = self.prepared(&query)?;
        drop(query);
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let result = self.engine.query_as(&sql, tables, time, planning)?;
        Ok(select_output(
            result.columns,
            result.rows,
            Some(result.scan),
        ))
    }

    /// `SET` from a query: the one row of `query` as `count` variables' types
    /// and values. Describing only plans the query and returns `None`.
    ///
    /// # Errors
    /// `002123` when the query has another number of columns, `090150` when
    /// it returns more than one row.
    pub(crate) fn set_values(
        &self,
        query: SqlQuery,
        count: usize,
        mode: crate::Mode,
    ) -> SfResult<Option<Vec<(Value, SfType)>>> {
        if mode == crate::Mode::Describe {
            let described = self.describe_query(&query)?;
            if described.columns.len() != count {
                return Err(snowmock_sql::variable_count_mismatch(
                    count,
                    described.columns.len(),
                ));
            }
            return Ok(None);
        }
        let (sql, tables) = self.prepared(&query)?;
        drop(query);
        let planning = self.planning(stack_for(&sql, &tables));
        let result = self
            .engine
            .query_as(&sql, tables, self.statement_time(), planning)
            .map_err(|e| {
                // The engine's scalar subquery check is Snowflake's `090150`.
                if e.message
                    .contains("Scalar subquery returned more than one row")
                {
                    single_row_error()
                } else {
                    e
                }
            })?;
        if result.columns.len() != count {
            return Err(snowmock_sql::variable_count_mismatch(
                count,
                result.columns.len(),
            ));
        }
        let mut rows = result.rows.into_iter();
        let row = match (rows.next(), rows.next()) {
            (_, Some(_)) => return Err(single_row_error()),
            (Some(row), None) => row,
            // A scalar subquery with no rows is NULL.
            (None, None) if count == 1 => vec![Value::Null],
            (None, None) => {
                return Err(SfError::not_supported("SET from a query with no rows"));
            }
        };
        Ok(Some(
            row.into_iter()
                .zip(result.columns)
                .map(|(value, column)| crate::variables::stored(value, column.ty))
                .collect(),
        ))
    }

    /// The columns `query` would return, planned but not run.
    pub(crate) fn describe_query(&self, query: &SqlQuery) -> SfResult<Output> {
        let query = self.described(query)?;
        let (sql, tables) = self.prepare(&query, "SELECT")?;
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let columns = self.engine.describe_as(&sql, tables, time, planning)?;
        Ok(select_output(columns, Vec::new(), None))
    }

    /// An INSERT's result shape, after the checks compiling it does (the
    /// table and the named columns exist). Nothing is written.
    pub(crate) fn describe_insert(&self, table: &ObjName, columns: &[String]) -> SfResult<Output> {
        let (target, _) = self.table_input(table, "INSERT")?;
        insert_positions(&target, columns)?;
        Ok(Output {
            columns: vec![rows_inserted_column()],
            rows: Vec::new(),
            scan: None,
        })
    }

    pub(crate) fn run_insert(
        &self,
        table: &ObjName,
        columns: &[String],
        source: SqlQuery,
    ) -> SfResult<Output> {
        self.insert(table, columns, source, false)
    }

    /// `INSERT`: the engine writes the source's rows into new partitions,
    /// which the catalog appends to the table. With `overwrite` they become
    /// the table's only ones instead, and its load history is emptied as by a
    /// `TRUNCATE`: the next version has the new rows alone. The source reads
    /// the version before it, and nothing changes when the engine can't write
    /// the new rows.
    ///
    /// An overwrite whose source reads the table itself starts again when
    /// another statement changed the table meanwhile, as an `UPDATE` does:
    /// its rows would else replace a change that they don't have.
    pub(crate) fn insert(
        &self,
        table: &ObjName,
        columns: &[String],
        source: SqlQuery,
        overwrite: bool,
    ) -> SfResult<Output> {
        self.table_input(table, "INSERT")
            .and_then(|(target, _)| insert_positions(&target, columns))?;
        let bound = self.bound_rows(&source)?;
        drop(source);
        // Here, and not only in `prepare`: a VALUES list is written out again below.
        let bound = self.with_sequences(&bound).unwrap_or(bound);
        // Only a source that reads a table can have to be read again.
        let again = (overwrite && !bound.tables().is_empty()).then(|| bound.clone());
        let mut next = Some(bound);
        for _ in 0..CHANGE_ATTEMPTS {
            let Some(bound) = next.take() else { break };
            if let Some(done) = self.write_rows(table, columns, bound, overwrite)? {
                return Ok(done);
            }
            next.clone_from(&again);
        }
        Err(SfError::internal(format!(
            "INSERT OVERWRITE: table '{table}' kept changing while the statement ran"
        )))
    }

    /// One attempt of [`Self::insert`]; `None` when the table changed under an
    /// overwrite that reads it. Then nothing was written.
    fn write_rows(
        &self,
        table: &ObjName,
        columns: &[String],
        bound: SqlQuery,
        overwrite: bool,
    ) -> SfResult<Option<Output>> {
        let (target, input) = self.table_input(table, "INSERT")?;
        let mut positions = insert_positions(&target, columns)?;
        let (mut sql, tables) = self.prepare(&bound, "INSERT")?;
        // The version that the source reads, if it reads the table.
        let read = if overwrite && tables.iter().any(|t| t.name == input.name) {
            Some(version_read(&tables, &input.name, "INSERT")?)
        } else {
            None
        };
        let semi_structured: Vec<Option<(String, SfType)>> = positions
            .iter()
            .map(|&p| {
                let column = &target.columns[p];
                matches!(column.ty, SfType::Variant | SfType::Object | SfType::Array)
                    .then(|| (column.name.clone(), column.ty))
            })
            .collect();
        if let Some(text_rows) = bound.values_for_columns(&semi_structured) {
            sql = text_rows;
        }
        drop(bound);
        // Omitted columns with a DEFAULT get it, evaluated by the engine next to
        // the source rows.
        let defaults: Vec<(usize, String)> = target
            .columns
            .iter()
            .enumerate()
            .filter(|(i, _)| !positions.contains(i))
            .filter(|(_, c)| c.default.is_some() || c.identity.is_some())
            .map(|(i, c)| {
                let Some(d) = c.default.as_deref() else {
                    // An AUTOINCREMENT / IDENTITY column: its own sequence.
                    return Ok((i, crate::sequences::identity_expr(&target, &c.name)));
                };
                if is_large(d) {
                    self.take_turn();
                }
                let e = self.default_expr(&target, d)?;
                // Snowflake reads a string constant for such a column as JSON
                // (recorded 2026-12-25); `'x'::VARIANT` is a value already.
                let semi = matches!(c.ty, SfType::Variant | SfType::Object | SfType::Array);
                let string = semi && is_string_constant(d);
                Ok((
                    i,
                    if string {
                        format!("parse_json({e})")
                    } else {
                        e
                    },
                ))
            })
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
        let planning = self.planning(stack_for(&sql, &tables));
        let inserted = self.engine.insert_as(
            input.columns,
            positions,
            &sql,
            tables,
            self.statement_time(),
            planning,
        )?;
        let [d, s, t] = &input.name;
        let parts = self.catalog_partitions(inserted.partitions);
        let written = if overwrite {
            self.store
                .replace_partitions((d, s, t), read.as_deref(), parts)
                .and_then(|replaced| {
                    if replaced {
                        self.store.clear_loads((d, s, t))?;
                    }
                    Ok(replaced)
                })
        } else {
            self.store.add_partitions((d, s, t), parts).map(|()| true)
        };
        let written = written.map_err(|e| {
            if e.code == "002003" {
                does_not_exist("Table", t)
            } else {
                e
            }
        })?;
        if !written {
            return Ok(None);
        }
        Ok(Some(Output {
            columns: vec![rows_inserted_column()],
            rows: vec![vec![Value::Number {
                unscaled: i128::from(inserted.rows),
                scale: 0,
            }]],
            // INSERT ... VALUES reads no table.
            scan: (inserted.scan.partitions_total > 0).then_some(inserted.scan),
        }))
    }

    /// What the engine wrote, as the catalog records it.
    fn catalog_partitions(&self, written: Vec<PartitionInfo>) -> Vec<PartitionMeta> {
        written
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
                        id: c.id,
                        name: c.name,
                        min: c.min,
                        max: c.max,
                        null_count: c.null_count,
                    })
                    .collect(),
            })
            .collect()
    }

    /// A DELETE's (`assigned` is `None`) or an UPDATE's result shape, after
    /// the checks compiling it does (the table and the assigned columns
    /// exist). Nothing is written.
    pub(crate) fn describe_change(
        &self,
        table: &ObjName,
        assigned: Option<&[String]>,
    ) -> SfResult<Output> {
        let action = if assigned.is_some() {
            "UPDATE"
        } else {
            "DELETE"
        };
        let (target, _) = self.table_input(table, action)?;
        if let Some(columns) = assigned {
            assigned_positions(&target, columns)?;
        }
        Ok(Output {
            columns: change_columns(assigned.is_some()),
            rows: Vec::new(),
            scan: None,
        })
    }

    /// `DELETE` (`assigned` is `None`) and `UPDATE`: the engine reads the
    /// table's current version through `source` and writes the next one,
    /// which replaces it in the catalog. `assigned` has the columns of the
    /// `SET` list, and which of their values are string constants. A statement that matches no row
    /// leaves the version as it is.
    pub(crate) fn run_change(
        &self,
        table: &ObjName,
        assigned: Option<(&[String], &[bool])>,
        source: &SqlQuery,
    ) -> SfResult<Output> {
        let action = if assigned.is_some() {
            "UPDATE"
        } else {
            "DELETE"
        };
        let bound = self.bound(source)?;
        // Another statement can change the table while this one computes its
        // next version from the one it read. Then this one starts again.
        for _ in 0..CHANGE_ATTEMPTS {
            let (target, input) = self.table_input(table, action)?;
            let change = match assigned {
                Some((columns, constants)) => Change::Update(
                    assigned_positions(&target, columns)?
                        .into_iter()
                        .zip(constants.iter().copied())
                        .collect(),
                ),
                None => Change::Delete,
            };
            let (sql, tables) = self.prepare(&bound, action)?;
            // The version that the engine reads is the one that must still be current
            // when the next one replaces it, so it is taken from the same read. A table
            // that was emptied and filled again in between would else look unchanged.
            let read = version_read(&tables, &input.name, action)?;
            let planning = self.planning(stack_for(&sql, &tables));
            let time = self.statement_time();
            let written =
                self.engine
                    .rewrite_as(input.columns, change, &sql, tables, time, planning)?;
            let [d, s, t] = &input.name;
            let replaced = written.rows == 0
                || self
                    .store
                    .replace_partitions(
                        (d, s, t),
                        Some(&read),
                        self.catalog_partitions(written.partitions),
                    )
                    .map_err(|e| {
                        if e.code == "002003" {
                            does_not_exist("Table", t)
                        } else {
                            e
                        }
                    })?;
            if replaced {
                let count = |n: u64| Value::Number {
                    unscaled: i128::from(n),
                    scale: 0,
                };
                let mut row = vec![count(written.rows)];
                if assigned.is_some() {
                    row.push(count(0));
                }
                return Ok(Output {
                    columns: change_columns(assigned.is_some()),
                    rows: vec![row],
                    scan: Some(written.scan),
                });
            }
        }
        Err(SfError::internal(format!(
            "{action}: table '{table}' kept changing while the statement ran"
        )))
    }

    /// `TRUNCATE [TABLE] [IF EXISTS]`: the table's next version has no
    /// partitions. The files of the old one stay in the store. The table's
    /// load history is emptied too, as on Snowflake, so that a `COPY` loads
    /// the same staged files again.
    pub(crate) fn run_truncate(&self, table: &ObjName, if_exists: bool) -> SfResult<Output> {
        let (d, s, t) = self.resolve_table(table, "TRUNCATE TABLE")?;
        if self.store.table(&d, &s, &t)?.is_none() {
            return if if_exists {
                Ok(Output::status(crate::catalog_exec::SUCCESS))
            } else {
                Err(does_not_exist("Table", &table.to_string()))
            };
        }
        self.store
            .replace_partitions((&d, &s, &t), None, Vec::new())?;
        self.store.clear_loads((&d, &s, &t))?;
        Ok(Output::status(crate::catalog_exec::SUCCESS))
    }
}

/// The version of the table `name` that a statement's source reads: the
/// paths of its partitions.
fn version_read(tables: &[TableInput], name: &[String; 3], action: &str) -> SfResult<Vec<String>> {
    Ok(tables
        .iter()
        .find(|t| t.name == *name)
        .ok_or_else(|| SfError::internal(format!("{action}: the source doesn't read its table")))?
        .partitions
        .iter()
        .map(|p| p.path.clone())
        .collect())
}

/// How often a statement that rewrites the table it reads starts again because the table changed
/// under it.
const CHANGE_ATTEMPTS: usize = 16;

/// The columns a DELETE (one) or an UPDATE (two) returns.
fn change_columns(update: bool) -> Vec<Column> {
    let count = |name: &str| Column {
        name: name.to_string(),
        ty: SfType::INTEGER,
        nullable: false,
    };
    if update {
        vec![
            count("number of rows updated"),
            count("number of multi-joined rows updated"),
        ]
    } else {
        vec![count("number of rows deleted")]
    }
}

/// The index in `target` of each column an UPDATE assigns.
///
/// # Errors
/// `000904` for a column the table does not have; `SNOWMOCK-0001` for a
/// column assigned twice.
fn assigned_positions(target: &Table, columns: &[String]) -> SfResult<Vec<usize>> {
    let positions = insert_positions(target, columns)?;
    for (n, position) in positions.iter().enumerate() {
        if positions[..n].contains(position) {
            return Err(SfError::not_supported(format!(
                "UPDATE that sets column '{}' twice",
                columns[n]
            )));
        }
    }
    Ok(positions)
}

/// A row-returning statement's output.
fn select_output(
    columns: Vec<ResultColumn>,
    rows: Vec<Vec<Value>>,
    scan: Option<ScanStats>,
) -> Output {
    Output {
        columns: columns
            .into_iter()
            .map(|c| Column {
                name: c.name,
                ty: c.ty,
                nullable: c.nullable,
            })
            .collect(),
        rows,
        scan,
    }
}

/// The one column an INSERT returns.
fn rows_inserted_column() -> Column {
    Column {
        name: "number of rows inserted".to_string(),
        ty: SfType::INTEGER,
        nullable: false,
    }
}

/// For each INSERT column (all of the table's when none are named, in order),
/// its index in `target`.
fn insert_positions(target: &Table, columns: &[String]) -> SfResult<Vec<usize>> {
    if columns.is_empty() {
        return Ok((0..target.columns.len()).collect());
    }
    columns
        .iter()
        .map(|c| {
            target.columns.iter().position(|col| col.name == *c).ok_or_else(|| {
                SfError::new(
                    "000904",
                    "42000",
                    format!("SQL compilation error: error line 0 at position 0\ninvalid identifier '{c}'"),
                )
            })
        })
        .collect()
}
