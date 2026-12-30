//! `EXPLAIN`: the statement is compiled and checked, and nothing runs. The
//! columns and the three forms are Snowflake's; the plan is snowmock's own and
//! says only what is known without running: the tables that are read, with
//! their partitions, and what would be written.

use std::fmt::Write as _;

use snowmock_catalog::CreateMode;
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_exec::TableInput;
use snowmock_sql::{
    Compiled, ConstExpr, ConstItem, ExplainFormat, Merge, MergeStatement, ObjName, SqlQuery,
};

use crate::Column;
use crate::catalog_exec::{CatalogExec, Output};
use crate::data_exec::column_positions;

/// The partitions of what an operator reads, and their size.
#[derive(Debug, Clone, Copy, Default)]
struct Read {
    partitions: u64,
    bytes: u64,
}

#[derive(Debug, Default)]
struct Operator {
    operation: &'static str,
    /// `None` for one without a parent in Snowflake's plan of a write.
    parent: Option<i64>,
    object: Option<String>,
    expression: Option<String>,
    read: Option<Read>,
}

impl Operator {
    fn new(operation: &'static str, parent: Option<i64>) -> Self {
        Self {
            operation,
            parent,
            ..Self::default()
        }
    }
}

fn read_of(table: &TableInput) -> Read {
    Read {
        partitions: table.partitions.len() as u64,
        bytes: table.partitions.iter().map(|p| p.bytes).sum(),
    }
}

fn scan(table: &TableInput, parent: i64) -> Operator {
    Operator {
        object: Some(table.name.join(".")),
        read: Some(read_of(table)),
        ..Operator::new("TableScan", Some(parent))
    }
}

impl CatalogExec<'_> {
    /// The plan of `statement` in `format`; no row for a describe request,
    /// which checks the statement all the same.
    pub(crate) fn explain(
        &mut self,
        format: ExplainFormat,
        statement: Compiled,
        describe: bool,
    ) -> SfResult<Output> {
        let plan = self.plan_of(statement, describe)?;
        Ok(if describe {
            shape(format)
        } else {
            written(format, &plan)
        })
    }

    /// A constant `SELECT`: what reading its values would fail on.
    fn check_constants(&mut self, items: &[ConstItem], describe: bool) -> SfResult<()> {
        for item in items {
            match &item.expr {
                ConstExpr::Variable { name, at } if self.variables.get(name).is_none() => {
                    return Err(at.missing_variable(name));
                }
                ConstExpr::Bind {
                    position,
                    placeholder,
                } if !describe && !self.binds.contains_key(position) => {
                    return Err(placeholder.missing_bind());
                }
                ConstExpr::GetDdl {
                    object_type,
                    name: Some(name),
                    full,
                } => {
                    self.get_ddl(object_type, name, *full)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Plans a `MERGE`, an `UPDATE` or a `DELETE` as running it would, up to
    /// the engine's plan of what it reads.
    fn check_merge(&self, merge: &Merge) -> SfResult<TableInput> {
        self.describe_merge(merge)?;
        let (target, input) = self.insert_target(&merge.table)?;
        let found = (target, input);
        let merge = self.named(merge, &found)?;
        let (target, input) = found;
        let (_, defaults) = crate::data_exec::actions(&target, &merge.clauses)?;
        let bound = self.described(&merge.source)?;
        let (sql, tables) = self.prepare(&bound, merge.statement.name(), Some(&input))?;
        let sql = self.with_left_out(sql, &target, &defaults)?;
        self.planned(&sql, tables)?;
        Ok(input)
    }

    /// The tables an `INSERT`'s source reads, after the checks of compiling it.
    fn check_insert(
        &self,
        table: &ObjName,
        columns: &[String],
        source: &SqlQuery,
    ) -> SfResult<(TableInput, Vec<TableInput>)> {
        self.describe_insert(table, columns)?;
        let (target, input) = self.insert_target(table)?;
        let positions = column_positions(&target, columns)?;
        let filled = self.with_defaults(source, &target, &positions)?;
        let (values, tables) = self.described_with_tables(filled.as_ref().unwrap_or(source))?;
        if values.len() != positions.len() {
            return Err(SfError::new(
                "002020",
                "21S01",
                format!(
                    "SQL compilation error:\nInsert value list does not match column list expecting {} but got {}",
                    positions.len(),
                    values.len()
                ),
            ));
        }
        Ok((input, tables))
    }

    fn plan_of(&mut self, statement: Compiled, describe: bool) -> SfResult<Vec<Operator>> {
        Ok(match statement {
            Compiled::ConstSelect(items) => {
                self.check_constants(&items, describe)?;
                let values: Vec<String> = items
                    .iter()
                    .map(|item| match &item.expr {
                        ConstExpr::Literal(Value::Number { unscaled, scale: 0 }) => {
                            unscaled.to_string()
                        }
                        _ => item.name.clone(),
                    })
                    .collect();
                vec![Operator {
                    expression: Some(values.join(", ")),
                    ..Operator::new("Generator", Some(-1))
                }]
            }
            Compiled::Query(query) => match self.described_with_tables(&query)?.1.as_slice() {
                [] => vec![Operator::new("Generator", Some(-1))],
                [table] => vec![scan(table, -1)],
                tables => std::iter::once(Operator::new("Result", Some(-1)))
                    .chain(tables.iter().map(|t| scan(t, 0)))
                    .collect(),
            },
            Compiled::Insert {
                table,
                columns,
                source,
            }
            | Compiled::InsertOverwrite {
                table,
                columns,
                source,
            } => {
                let (target, tables) = self.check_insert(&table, &columns, &source)?;
                let mut plan = writing("Insert", &target, Some("number of rows inserted"));
                if tables.is_empty() {
                    plan.push(Operator::new("Generator", Some(1)));
                }
                plan.extend(tables.iter().map(|t| scan(t, 1)));
                plan
            }
            Compiled::Merge(merge) => {
                let target = self.check_merge(&merge)?;
                let (operation, rows) = match merge.statement {
                    MergeStatement::Delete => ("Delete", Some("number of rows deleted")),
                    MergeStatement::Update => (
                        "Update",
                        Some("number of rows updated, number of multi-joined rows updated"),
                    ),
                    MergeStatement::Merge => ("Merge", None),
                };
                writing(operation, &target, rows)
            }
            show @ (Compiled::ShowDatabases(_)
            | Compiled::ShowSchemas { .. }
            | Compiled::ShowTables { .. }
            | Compiled::ShowObjects { .. }) => {
                // Listing changes nothing, and fails as the statement does.
                self.describe(show)?;
                vec![Operator::new("Result", None)]
            }
            create @ (Compiled::CreateTable { .. }
            | Compiled::CreateTableAs { .. }
            | Compiled::CreateTableLike { .. }
            | Compiled::CreateTableClone { .. }) => self.plan_of_create(create)?,
            Compiled::CopyGrants(create) => {
                self.copy_grants = true;
                self.plan_of(*create, describe)?
            }
            Compiled::WithOptions(create, options) => {
                self.table_options = options;
                self.plan_of(*create, describe)?
            }
            _ => return Err(SfError::not_supported("EXPLAIN of this statement")),
        })
    }

    /// A `CREATE TABLE`: only one that reads a query has more than a `Result`
    /// (recorded 2026-12-30). Over a table that `IF NOT EXISTS` keeps, not
    /// even that one.
    fn plan_of_create(&mut self, create: Compiled) -> SfResult<Vec<Operator>> {
        let read = match &create {
            Compiled::CreateTableAs {
                name,
                mode,
                kind,
                query,
                ..
            } => {
                let (database, schema, name) = self.resolve_table(name, "CREATE TABLE")?;
                let kept = *mode == CreateMode::IfNotExists
                    && self.has_table_of(*kind, (&database, &schema, &name))?;
                let account = self.facts.account.to_string();
                let full = [account, database, schema, name].join(".");
                (!kept).then(|| (full, query.clone()))
            }
            _ => None,
        };
        // What `COPY GRANTS` adds to the checks; `run` isn't reached here.
        if self.copy_grants
            && let Compiled::CreateTable { name, .. }
            | Compiled::CreateTableAs { name, .. }
            | Compiled::CreateTableLike { name, .. }
            | Compiled::CreateTableClone { name, .. } = &create
        {
            let key = self.table_key(name)?;
            self.one_object_of_that_name(&create, &key)?;
        }
        self.run_create_table(create, true)?;
        let mut plan = vec![Operator::new("Result", None)];
        if let Some((full, query)) = read {
            let tables = self.described_with_tables(&query)?.1;
            plan.push(Operator {
                expression: Some(full),
                ..Operator::new("CreateTableAsSelect", Some(0))
            });
            if tables.is_empty() {
                plan.push(Operator::new("Generator", Some(1)));
            }
            plan.extend(tables.iter().map(|t| scan(t, 1)));
        }
        Ok(plan)
    }
}

/// What writes rows: their count, and below it the write itself.
fn writing(operation: &'static str, target: &TableInput, counted: Option<&str>) -> Vec<Operator> {
    vec![
        Operator {
            expression: counted.map(ToString::to_string),
            ..Operator::new("Result", None)
        },
        Operator {
            object: Some(target.name.join(".")),
            ..Operator::new(operation, Some(0))
        },
    ]
}

const LONG: SfType = SfType::Varchar { length: 16_777_216 };

fn column(name: &str, ty: SfType) -> Column {
    Column {
        name: name.to_string(),
        ty,
        nullable: true,
    }
}

fn shape(format: ExplainFormat) -> Output {
    let columns = if format == ExplainFormat::Tabular {
        let step = SfType::Number {
            precision: 9,
            scale: 0,
        };
        let count = SfType::INTEGER;
        vec![
            column("step", step),
            column("id", step),
            column("parentOperators", LONG),
            column("operation", LONG),
            column("objects", LONG),
            column("alias", LONG),
            column("expressions", LONG),
            column("partitionsTotal", count),
            column("partitionsAssigned", count),
            column("bytesAssigned", count),
        ]
    } else {
        vec![column("content", LONG)]
    };
    Output {
        columns,
        rows: Vec::new(),
        scan: None,
    }
}

fn written(format: ExplainFormat, plan: &[Operator]) -> Output {
    // Every partition of a table: pruning happens while a statement runs.
    let total = plan
        .iter()
        .filter_map(|o| o.read)
        .fold(Read::default(), |all, r| Read {
            partitions: all.partitions + r.partitions,
            bytes: all.bytes + r.bytes,
        });
    let mut out = shape(format);
    out.rows = match format {
        ExplainFormat::Tabular => rows(plan, total),
        ExplainFormat::Text => vec![vec![Value::Text(text(plan, total))]],
        ExplainFormat::Json => vec![vec![Value::Text(json(plan, total))]],
    };
    out
}

fn number(n: impl Into<i128>) -> Value {
    Value::Number {
        unscaled: n.into(),
        scale: 0,
    }
}

fn rows(plan: &[Operator], total: Read) -> Vec<Vec<Value>> {
    let text = |v: Option<String>| v.map_or(Value::Null, Value::Text);
    let read = |r: Option<Read>| match r {
        Some(r) => [number(r.partitions), number(r.partitions), number(r.bytes)],
        None => [Value::Null, Value::Null, Value::Null],
    };
    let mut global = vec![Value::Null, Value::Null, Value::Null];
    global.push(Value::Text("GlobalStats".to_string()));
    global.extend([Value::Null, Value::Null, Value::Null]);
    global.extend(read(Some(total)));
    let mut rows = vec![global];
    for (id, operator) in (0_i64..).zip(plan) {
        let mut row = vec![
            number(1),
            number(id),
            text(operator.parent.map(|p| format!("[{p}]"))),
            Value::Text(operator.operation.to_string()),
            text(operator.object.clone()),
            Value::Null,
            text(operator.expression.clone()),
        ];
        row.extend(read(operator.read));
        rows.push(row);
    }
    rows
}

fn text(plan: &[Operator], total: Read) -> String {
    let Read { partitions, bytes } = total;
    let mut out = format!(
        "GlobalStats:\n    partitionsTotal={partitions}\n    partitionsAssigned={partitions}\n    bytesAssigned={bytes}\nOperations:\n"
    );
    // How deep each operator is; a parent comes before its children.
    let mut depths: Vec<usize> = Vec::new();
    for (id, operator) in plan.iter().enumerate() {
        let parent = operator.parent.and_then(|p| usize::try_from(p).ok());
        let depth = parent.and_then(|p| depths.get(p)).map_or(0, |d| d + 1);
        depths.push(depth);
        let _ = write!(
            out,
            "1:{id}{}->{}  ",
            " ".repeat(5 + 5 * depth),
            operator.operation
        );
        for part in [&operator.object, &operator.expression]
            .into_iter()
            .flatten()
        {
            let _ = write!(out, "{part}  ");
        }
        if let Some(Read { partitions, bytes }) = operator.read {
            let _ = write!(
                out,
                "{{partitionsTotal={partitions}, partitionsAssigned={partitions}, bytesAssigned={bytes}}}"
            );
        }
        out.push('\n');
    }
    out
}

fn json(plan: &[Operator], total: Read) -> String {
    let string = |s: &str| serde_json::Value::from(s).to_string();
    let stats = |r: Read| {
        format!(
            r#""partitionsAssigned":{0},"partitionsTotal":{0},"bytesAssigned":{1}"#,
            r.partitions, r.bytes
        )
    };
    let operators: Vec<String> = plan
        .iter()
        .enumerate()
        .map(|(id, o)| {
            let mut fields = vec![
                format!(r#""id":{id}"#),
                format!(r#""operation":{}"#, string(o.operation)),
            ];
            if let Some(object) = &o.object {
                fields.push(format!(r#""objects":[{}]"#, string(object)));
            }
            if let Some(expression) = &o.expression {
                fields.push(format!(r#""expressions":[{}]"#, string(expression)));
            }
            if let Some(read) = o.read {
                fields.push(stats(read));
            }
            if let Some(parent) = o.parent {
                fields.push(format!(r#""parentOperators":[{parent}]"#));
            }
            format!("{{{}}}", fields.join(","))
        })
        .collect();
    format!(
        r#"{{"GlobalStats":{{"partitionsTotal":{0},"partitionsAssigned":{0},"bytesAssigned":{1}}},"Operations":[[{2}]]}}"#,
        total.partitions,
        total.bytes,
        operators.join(",")
    )
}
