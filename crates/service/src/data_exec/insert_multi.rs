//! `INSERT [OVERWRITE] ALL | FIRST`: the engine runs the statement's query
//! once, and writes each table's rows from them. The catalog gets all tables'
//! new partitions while no other statement can change a table.

use std::cell::Cell;

use snowmock_catalog::{Added, History, PartitionMeta, Table, TableKind};
use snowmock_core::{SfError, SfResult, Value};
use snowmock_exec::{ColumnSpec, IntoTarget, ResultColumn, TableInput, stack_for};
use snowmock_sql::{MultiInsert, MultiRows, SqlQuery};

use super::{CHANGE_ATTEMPTS, COUNT, column_positions, partition_paths, spec, written_table};
use crate::Column;
use crate::catalog_exec::{CatalogExec, Output};
use crate::txn::Writes;

/// A table that the statement writes, however often and under whatever names
/// its clauses name it.
struct Written {
    table: Table,
    input: TableInput,
}

/// The tables of a statement, and for each of its clauses the table's place
/// among them and the positions of the clause's columns.
struct Targets {
    tables: Vec<Written>,
    clauses: Vec<(usize, Vec<usize>)>,
}

/// Each clause's columns: a column of its table and the column of the query.
type Values = Vec<Vec<(usize, usize)>>;

/// The query over the rows of the statement's query, and each clause's
/// columns.
fn multi_rows(
    insert: &MultiInsert,
    targets: &Targets,
    names: &[String],
) -> SfResult<(MultiRows, Values)> {
    let rows = insert.rows(names)?;
    let mut values = Vec::with_capacity(rows.intos.len());
    for (into, (_, positions)) in rows.intos.iter().zip(&targets.clauses) {
        if into.values.len() != positions.len() {
            return Err(SfError::new(
                "002020",
                "21S01",
                format!(
                    "SQL compilation error:\nInsert value list does not match column list expecting {} but got {}",
                    positions.len(),
                    into.values.len()
                ),
            ));
        }
        let given = positions.iter().zip(&into.values);
        values.push(
            given
                .filter_map(|(&to, from)| Some((to, (*from)?)))
                .collect(),
        );
    }
    Ok((rows, values))
}

/// The query of a statement.
struct Source {
    names: Vec<String>,
    columns: Vec<ResultColumn>,
    sql: String,
    tables: Vec<TableInput>,
}

/// The rows of the statement's query as a table without partitions: what the
/// types of a function's arguments are told from before the rows are there
/// (`function_calls.rs`).
fn source_input(names: &[String], columns: &[ResultColumn]) -> TableInput {
    let columns = names.iter().zip(columns).zip(0..);
    TableInput {
        // Where the engine looks for a name without a schema.
        name: ["datafusion", "public", snowmock_sql::SOURCE_ROWS].map(str::to_string),
        columns: columns
            .map(|((name, column), id)| ColumnSpec {
                id,
                name: name.clone(),
                ty: column.ty,
                nullable: column.nullable,
                fill: None,
            })
            .collect(),
        partitions: Vec::new(),
    }
}

/// One column for each table, in the order the statement first names them.
fn result_columns(tables: &[Written]) -> Vec<Column> {
    tables
        .iter()
        .map(|w| Column {
            name: if tables.len() == 1 {
                "number of rows inserted".to_string()
            } else {
                format!("number of rows inserted into {}", w.table.name)
            },
            ty: COUNT,
            nullable: false,
        })
        .collect()
}

impl CatalogExec<'_> {
    fn multi_targets(&self, insert: &MultiInsert) -> SfResult<Targets> {
        let mut tables: Vec<Written> = Vec::new();
        let mut clauses = Vec::with_capacity(insert.intos.len());
        for into in &insert.intos {
            if self.is_view(&into.table, "INSERT")? {
                return Err(SfError::new(
                    "001759",
                    "42601",
                    "SQL compilation error:\nINSERT (MULTI-TABLE) statement's target must be a table",
                ));
            }
            let (table, input) = self.insert_target(&into.table)?;
            let positions = column_positions(&table, &into.columns)?;
            let place = tables.iter().position(|w| w.input.name == input.name);
            let place = place.unwrap_or_else(|| {
                tables.push(Written { table, input });
                tables.len() - 1
            });
            clauses.push((place, positions));
        }
        Ok(Targets { tables, clauses })
    }

    /// The columns of the statement's query, and the query for the engine.
    fn multi_source(&self, source: &SqlQuery) -> SfResult<Source> {
        let (sql, tables) = self.prepare(source, "SELECT", None)?;
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let columns = self
            .engine
            .describe_as(&sql, tables.clone(), time, planning)?;
        let names = columns.iter().map(|c| c.name.clone()).collect();
        Ok(Source {
            names,
            columns,
            sql,
            tables,
        })
    }

    /// The result shape of an `INSERT ALL` or `FIRST`, after the checks that
    /// need no rows. Nothing is written.
    pub(crate) fn describe_multi_insert(&self, insert: &MultiInsert) -> SfResult<Output> {
        let targets = self.multi_targets(insert)?;
        let source = self.described(&insert.source)?;
        let source = self.multi_source(&source)?;
        multi_rows(insert, &targets, &source.names)?;
        Ok(Output {
            columns: result_columns(&targets.tables),
            rows: Vec::new(),
            scan: None,
        })
    }

    /// `INSERT [OVERWRITE] ALL | FIRST`.
    pub(crate) fn run_multi_insert(&self, insert: &MultiInsert) -> SfResult<Output> {
        let source = self.bound(&insert.source)?;
        let mut targets = self.multi_targets(insert)?;
        // An overwrite whose source reads a table that it replaces takes its
        // turn for that table, as an INSERT OVERWRITE of one table does, and
        // starts again when the table changed meanwhile.
        let mut held = Vec::new();
        if insert.overwrite && !source.tables().is_empty() {
            let mut order: Vec<usize> = (0..targets.tables.len()).collect();
            order.sort_by_key(|&i| targets.tables[i].table.created_on);
            // A table is known by the time it was made.
            order.dedup_by_key(|&mut i| targets.tables[i].table.created_on);
            for i in order {
                let w = &targets.tables[i];
                let found = (w.table.clone(), w.input.clone());
                let ((table, input), guard) =
                    self.hold_table(found, |name| self.insert_target(name))?;
                targets.tables[i] = Written { table, input };
                held.push(guard);
            }
            // A table that was read anew can have other columns by now.
            for (into, (place, positions)) in insert.intos.iter().zip(&mut targets.clauses) {
                *positions = column_positions(&targets.tables[*place].table, &into.columns)?;
            }
        }
        for attempt in 1..=CHANGE_ATTEMPTS {
            let last = attempt == CHANGE_ATTEMPTS;
            if let Some(done) = self.write_multi(insert, &source, &targets, last)? {
                return Ok(done);
            }
            targets = self.multi_targets(insert)?;
        }
        Err(SfError::internal(
            "INSERT OVERWRITE: a table kept changing while the statement ran",
        ))
    }

    /// One attempt of [`Self::run_multi_insert`]; `None` when a table that an
    /// overwrite reads changed meanwhile, and nothing was written.
    fn write_multi(
        &self,
        insert: &MultiInsert,
        source: &SqlQuery,
        targets: &Targets,
        last: bool,
    ) -> SfResult<Option<Output>> {
        let Source {
            names,
            columns,
            sql: source_sql,
            tables: source_tables,
        } = self.multi_source(source)?;
        let (rows, values) = multi_rows(insert, targets, &names)?;
        let bound = self.bound(&rows.query)?;
        let source_rows = source_input(&rows.names, &columns);
        let (mut sql, mut tables) = self.prepare(&bound, "INSERT", Some(&source_rows))?;
        // The values of the columns that a clause gives none: `DEFAULT`, or
        // left out of its list.
        let mut extra: Vec<String> = Vec::new();
        let mut intos = Vec::with_capacity(rows.intos.len());
        for ((into, (place, positions)), mut values) in
            rows.intos.iter().zip(&targets.clauses).zip(values)
        {
            let written = &targets.tables[*place];
            for (at, column) in written.table.columns.iter().enumerate() {
                let given = positions.iter().position(|&p| p == at);
                let takes_default = match given {
                    Some(n) => into.values[n].is_none(),
                    None => column.default.is_some() || column.identity.is_some(),
                };
                if takes_default {
                    let value = self.value_without_one(&written.table, column)?;
                    values.push((at, rows.width + extra.len()));
                    extra.push(format!("{value} AS \"__DEFAULT_{}\"", extra.len()));
                }
            }
            intos.push(IntoTarget {
                target: written_table(&written.input),
                filter: into.filter.clone(),
                values,
            });
        }
        if !extra.is_empty() {
            sql = format!(
                "SELECT *, {} FROM ({sql}) AS \"__SOURCE\"",
                extra.join(", ")
            );
        }
        // A clause that takes a sequence's values numbers the rows as they come.
        let numbered = sql.contains(snowmock_sql::NEXTVAL_FUNCTION);
        let planning = self.planning(stack_for(&source_sql, &source_tables));
        let held = self.engine.held_rows(
            &source_sql,
            rows.names.clone(),
            source_tables.clone(),
            self.statement_time(),
            planning,
            numbered,
        )?;
        let scan = held.scan;
        // The versions of the tables that the statement read, also of those
        // that it writes.
        let read: Vec<Option<Vec<String>>> = targets
            .tables
            .iter()
            .map(|w| {
                let read = source_tables.iter().chain(&tables);
                let mut read = read.filter(|t| t.name == w.input.name);
                read.next().map(partition_paths)
            })
            .collect();
        let planning = self.planning(stack_for(&sql, &tables));
        for table in &mut tables {
            table.columns = targets
                .tables
                .iter()
                .find(|w| w.input.name == table.name)
                .map_or_else(|| table.columns.clone(), |w| spec(&w.table));
        }
        let written = self.engine.insert_multi_as(
            held,
            intos,
            rows.constants.clone(),
            &sql,
            tables,
            self.statement_time(),
            planning,
        )?;
        let mut parts: Vec<Vec<PartitionMeta>> =
            targets.tables.iter().map(|_| Vec::new()).collect();
        let mut counts = vec![0u64; targets.tables.len()];
        for (into, (place, _)) in written.into_iter().zip(&targets.clauses) {
            counts[*place] += into.rows;
            parts[*place].extend(self.catalog_partitions(into.partitions));
        }
        if !self.commit_multi(insert.overwrite, targets, &read, parts, last)? {
            return Ok(None);
        }
        Ok(Some(Output {
            columns: result_columns(&targets.tables),
            rows: vec![
                counts
                    .into_iter()
                    .map(|n| Value::Number {
                        unscaled: i128::from(n),
                        scale: 0,
                    })
                    .collect(),
            ],
            scan: (scan.partitions_total > 0).then_some(scan),
        }))
    }

    /// Gives each table its new partitions, while no other statement changes a
    /// table. False, and nothing is written, when an overwrite's table no
    /// longer has what the statement read of it.
    fn commit_multi(
        &self,
        overwrite: bool,
        targets: &Targets,
        read: &[Option<Vec<String>>],
        parts: Vec<Vec<PartitionMeta>>,
        last: bool,
    ) -> SfResult<bool> {
        let _writes = Writes::hold()?;
        // Every table's name before anything is written. A table that is gone
        // is written to nowhere.
        let names = targets
            .tables
            .iter()
            .map(|w| self.name_now(&w.table))
            .collect::<SfResult<Vec<_>>>()?;
        // Rows that are kept can be a COPY's, and the history that names its
        // files is emptied below.
        let mut keeps = Vec::with_capacity(names.len());
        for (name, read) in names.iter().zip(read) {
            let (Some([d, s, t]), Some(read), true) = (name, read, overwrite) else {
                keeps.push(false);
                continue;
            };
            let name = (d.as_str(), s.as_str(), t.as_str());
            let current = self.store.partitions(name)?;
            let current: Vec<&String> = current.iter().map(|p| &p.path).collect();
            let keep = last && self.store.loads(name)?.is_empty();
            let same = if keep {
                read.iter().all(|path| current.contains(&path))
            } else {
                read.iter().eq(current)
            };
            if !same {
                return Ok(false);
            }
            keeps.push(keep);
        }
        // Every table or, when one fails, none. Temporary tables are in
        // memory and can't be taken back, so they are written last.
        let (mut temporary, mut kept) = (Vec::new(), Vec::new());
        let mut into = Vec::new();
        let versions = names.into_iter().zip(parts).zip(read).zip(keeps);
        for ((((name, parts), read), keep), w) in versions.zip(&targets.tables) {
            let Some(name) = name else { continue };
            into.push(w.table.created_on);
            let version = Version {
                name,
                parts,
                read: read.as_deref(),
                keep,
            };
            if w.table.kind == TableKind::Temporary {
                temporary.push(version);
            } else {
                kept.push(version);
            }
        }
        let changed = Cell::new(false);
        let write = || {
            let mut kept = Some(kept);
            self.store.atomically(&mut || {
                for version in kept.take().into_iter().flatten() {
                    if !self.commit_version(overwrite, version)? {
                        // Another server on the directory changed the table since
                        // it was looked at. Only an error takes back the others.
                        changed.set(true);
                        return Err(SfError::internal("a table changed meanwhile"));
                    }
                }
                Ok(())
            })?;
            Ok(true)
        };
        #[cfg(test)]
        super::replaced_tests::meanwhile(&format!("{} was checked", targets.tables[0].table.name));
        // The streams that the statement has read move with the permanent
        // tables, and so before the temporary ones.
        match self.consuming(&into, false, write) {
            Err(_) if changed.get() => return Ok(false),
            done => done?,
        };
        // No other server has these, so they are as they were looked at.
        for version in temporary {
            self.commit_version(overwrite, version)?;
        }
        Ok(true)
    }

    /// Gives one table of a multi-table `INSERT` its new partitions. False, and
    /// nothing is written, as with [`Self::replace_read`].
    fn commit_version(&self, overwrite: bool, version: Version<'_>) -> SfResult<bool> {
        let [d, s, t] = &version.name;
        let name = (d.as_str(), s.as_str(), t.as_str());
        let added = Added::all(&version.parts);
        if overwrite {
            let empty = History::Replace(Vec::new());
            let parts = (version.parts, added);
            if !self.replace_read(name, version.read, parts, version.keep, empty)? {
                return Ok(false);
            }
        } else {
            self.store.add_partitions(name, version.parts, added)?;
        }
        self.store.touch_table(name, self.now)?;
        Ok(true)
    }
}

/// What a multi-table `INSERT` gives one table.
struct Version<'a> {
    name: [String; 3],
    parts: Vec<PartitionMeta>,
    /// What the statement read of the table.
    read: Option<&'a [String]>,
    /// Rows that others added since are kept.
    keep: bool,
}
