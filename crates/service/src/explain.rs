//! `EXPLAIN`: the statement is compiled and checked, and nothing runs. The
//! columns and the three forms are Snowflake's; the plan is snowmock's own and
//! says only what is known without running: the tables that are read, with
//! their partitions, and what would be written.

use std::fmt::Write as _;

use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_exec::TableInput;
use snowmock_sql::{Compiled, ConstExpr, ExplainFormat, SqlQuery};

use crate::Column;
use crate::catalog_exec::{CatalogExec, Output};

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
    /// The plan of `statement` in `format`; no row for a describe request.
    pub(crate) fn explain(
        &mut self,
        format: ExplainFormat,
        statement: Compiled,
        describe: bool,
    ) -> SfResult<Output> {
        let mut out = if describe {
            shape(format)
        } else {
            let plan = self.plan_of(statement)?;
            written(format, &plan)
        };
        out.scan = None;
        Ok(out)
    }

    /// The tables a query reads, after the checks that planning it does.
    fn tables_read(&self, query: &SqlQuery) -> SfResult<Vec<TableInput>> {
        Ok(self.described_with_tables(query)?.1)
    }

    fn plan_of(&mut self, statement: Compiled) -> SfResult<Vec<Operator>> {
        Ok(match statement {
            Compiled::ConstSelect(items) => {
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
            Compiled::Query(query) => match self.tables_read(&query)?.as_slice() {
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
                self.describe_insert(&table, &columns)?;
                let tables = self.tables_read(&source)?;
                let (_, target) = self.insert_target(&table)?;
                let mut plan = writing("Insert", &target, Some("number of rows inserted"));
                if tables.is_empty() {
                    plan.push(Operator::new("Generator", Some(1)));
                }
                plan.extend(tables.iter().map(|t| scan(t, 1)));
                plan
            }
            Compiled::Merge(merge) => {
                self.describe_merge(&merge)?;
                let (operation, rows) = match merge.statement {
                    snowmock_sql::MergeStatement::Delete => {
                        ("Delete", Some("number of rows deleted"))
                    }
                    snowmock_sql::MergeStatement::Update => (
                        "Update",
                        Some("number of rows updated, number of multi-joined rows updated"),
                    ),
                    snowmock_sql::MergeStatement::Merge => ("Merge", None),
                };
                let (_, target) = self.insert_target(&merge.table)?;
                writing(operation, &target, rows)
            }
            Compiled::CreateTable { .. }
            | Compiled::ShowDatabases(_)
            | Compiled::ShowSchemas { .. }
            | Compiled::ShowTables { .. }
            | Compiled::ShowObjects { .. } => vec![Operator::new("Result", None)],
            _ => return Err(SfError::not_supported("EXPLAIN of this statement")),
        })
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
