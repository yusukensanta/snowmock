//! `INSERT [OVERWRITE] ALL | FIRST`: one query writes rows into several tables.
//!
//! The statement's query runs once, and the engine holds its rows as
//! [`SOURCE_ROWS`]. A second query over them computes for every row the
//! `WHEN` conditions and the values of every `INTO` clause, and each table gets
//! the rows of its clauses. So a random value or a sequence in the statement's
//! query has one value for all tables.
//!
//! The values of a clause are computed for every row, also one that the clause
//! doesn't take, as on Snowflake; with `FIRST` a condition is computed only
//! for the rows that no earlier one took (both recorded 2026-12-26).

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::ops::{ControlFlow, Range};

use crate::walk::{Visit, VisitMut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Function, Ident, Insert, MultiTableInsertIntoClause, MultiTableInsertType,
    MultiTableInsertValue, Query, SetExpr, Value as AstValue, Visitor, VisitorMut,
};

use crate::aliases::is_aggregate;
use crate::merge::{Slots, is_constant, number_from, template};
use crate::names::{ObjName, canon, obj_name};
use crate::placeholder::Positions;
use crate::{Compiled, SqlQuery};

/// The name of the table that holds the rows of the statement's query.
pub const SOURCE_ROWS: &str = "__SNOWMOCK_SOURCE";

/// The clause that an `INTO` belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Branch {
    /// There is no `WHEN`: every row.
    Always,
    /// The `WHEN` with this number.
    When(usize),
    /// `ELSE`.
    Else,
}

/// One `INTO` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct MultiInto {
    /// The table that gets the rows.
    pub table: ObjName,
    /// The columns the clause names; empty for all of the table's.
    pub columns: Vec<String>,
    branch: Branch,
    /// `None` without `VALUES`: the columns of the query, in their order. A
    /// value that is `None` is the keyword `DEFAULT`.
    values: Option<Vec<Option<Expr>>>,
}

/// An `INSERT ALL` or `INSERT FIRST`.
#[derive(Debug, Clone, PartialEq)]
pub struct MultiInsert {
    /// `OVERWRITE`: each table is emptied first.
    pub overwrite: bool,
    /// The `INTO` clauses, in the order of the statement.
    pub intos: Vec<MultiInto>,
    /// The statement's query.
    pub source: SqlQuery,
    first: bool,
    conditions: Vec<Expr>,
    /// The statement's text.
    sql: String,
}

/// What becomes of the rows of [`MultiRows::query`] for one `INTO` clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntoRows {
    /// The clause takes a row that has these numbers in these columns.
    pub filter: Vec<(usize, i64)>,
    /// The column of the query that holds each value; `None` for `DEFAULT`.
    pub values: Vec<Option<usize>>,
}

/// The query over the rows of the statement's query.
#[derive(Debug, Clone, PartialEq)]
pub struct MultiRows {
    /// The columns of the source rows, under the names that the query reads.
    pub names: Vec<String>,
    /// The query.
    pub query: SqlQuery,
    /// One for each [`MultiInsert::intos`].
    pub intos: Vec<IntoRows>,
    /// The columns of the query that are string constants.
    pub constants: Vec<usize>,
    /// How many columns the query has.
    pub width: usize,
}

pub(crate) fn compile(mut insert: Insert, sql: &str) -> SfResult<Compiled> {
    let first = matches!(
        insert.multi_table_insert_type,
        Some(MultiTableInsertType::First)
    );
    if first && insert.multi_table_when_clauses.is_empty() {
        let at = 7 + if insert.overwrite { 10 } else { 0 };
        return Err(SfError::new(
            "001034",
            "42601",
            format!(
                "SQL compilation error: error line 1 at position {at}\nUnconditional multi-table insert must use INSERT ALL (not INSERT FIRST)."
            ),
        ));
    }
    if !insert.optimizer_hints.is_empty() {
        return Err(SfError::not_supported("a hint in a multi-table INSERT"));
    }
    // `?` is numbered in the order of the text.
    let mut positions = Positions::new();
    for when in &mut insert.multi_table_when_clauses {
        number_from(&mut when.condition, &mut positions);
        for into in &mut when.into_clauses {
            number_from(into, &mut positions);
        }
    }
    for into in insert
        .multi_table_into_clauses
        .iter_mut()
        .chain(insert.multi_table_else_clause.iter_mut().flatten())
    {
        number_from(into, &mut positions);
    }
    let Some(mut source) = insert.source.take() else {
        return Err(SfError::internal("multi-table INSERT without a query"));
    };
    number_from(&mut source, &mut positions);
    // Snowflake reads a query here, and no `VALUES` list.
    if matches!(source.body.as_ref(), SetExpr::Values(_)) {
        return Err(SfError::new(
            "001003",
            "42000",
            "SQL compilation error:\nsyntax error unexpected 'VALUES'.",
        ));
    }
    let mut intos = Vec::new();
    for clause in insert.multi_table_into_clauses {
        intos.push(into(clause, Branch::Always)?);
    }
    let mut conditions = Vec::new();
    for (n, when) in insert.multi_table_when_clauses.into_iter().enumerate() {
        conditions.push(when.condition);
        for clause in when.into_clauses {
            intos.push(into(clause, Branch::When(n))?);
        }
    }
    for clause in insert.multi_table_else_clause.into_iter().flatten() {
        intos.push(into(clause, Branch::Else)?);
    }
    let values = intos
        .iter()
        .flat_map(|i| i.values.iter().flatten().flatten());
    for expr in conditions.iter().chain(values) {
        crate::check_functions(expr)?;
    }
    Ok(Compiled::MultiInsert(Box::new(MultiInsert {
        overwrite: insert.overwrite,
        intos,
        source: SqlQuery::new(*source, sql),
        first,
        conditions,
        sql: sql.to_string(),
    })))
}

fn into(clause: MultiTableInsertIntoClause, branch: Branch) -> SfResult<MultiInto> {
    Ok(MultiInto {
        table: obj_name(&clause.table_name, 3)?,
        columns: clause.columns.iter().map(canon).collect(),
        branch,
        values: clause.values.map(|values| {
            values
                .values
                .into_iter()
                .map(|value| match value {
                    MultiTableInsertValue::Expr(expr)
                        if !crate::default_value::is_default(&expr) =>
                    {
                        Some(expr)
                    }
                    _ => None,
                })
                .collect()
        }),
    })
}

/// What `tree` has outside of its subqueries.
struct Outside<F> {
    depth: usize,
    found: F,
}

impl<F: FnMut(&Expr) -> bool> Visitor for Outside<F> {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.depth == 0 && (self.found)(expr) {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

fn outside(tree: &Expr, found: impl FnMut(&Expr) -> bool) -> bool {
    Visit::visit(tree, &mut Outside { depth: 0, found }).is_break()
}

fn aggregates(expr: &Expr) -> bool {
    outside(
        expr,
        |e| matches!(e, Expr::Function(f @ Function { over: None, .. }) if is_aggregate(f)),
    )
}

/// The names under which the columns of the statement's query are read: a
/// name that two columns have stands for neither.
struct Names {
    /// The query's first column, which an aggregate's error names.
    first: String,
    all: Vec<String>,
    twice: BTreeSet<String>,
}

impl Names {
    fn new(source: &[String]) -> Self {
        let mut seen = BTreeSet::new();
        let twice: BTreeSet<String> = source
            .iter()
            .filter(|name| !seen.insert(*name))
            .cloned()
            .collect();
        let all = source
            .iter()
            .enumerate()
            .map(|(i, name)| {
                if twice.contains(name) {
                    format!("__SNOWMOCK_COL{i}")
                } else {
                    name.clone()
                }
            })
            .collect();
        let first = source.first().cloned().unwrap_or_default();
        Self { first, all, twice }
    }

    /// Fails for an aggregate in one of `exprs`, the conditions and values:
    /// Snowflake takes the query for one that isn't grouped. An unknown name
    /// in any of them is reported first, which the engine does (both
    /// recorded).
    fn check_aggregates(&self, exprs: &[&Expr]) -> SfResult<()> {
        let unknown = |expr: &Expr| match expr {
            Expr::Identifier(id) => !self.all.contains(&canon(id)),
            Expr::CompoundIdentifier(_) => true,
            Expr::Value(value) => matches!(value.value, AstValue::Placeholder(_)),
            _ => false,
        };
        if !exprs.iter().any(|e| aggregates(e)) || exprs.iter().any(|e| outside(e, unknown)) {
            return Ok(());
        }
        let plain = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || "_$".contains(c);
        let quoted = self
            .first
            .starts_with(|c: char| c.is_ascii_digit() || c == '$')
            || !self.first.chars().all(plain);
        let first = if quoted {
            format!("\"{}\"", self.first.replace('"', "\"\""))
        } else {
            self.first.clone()
        };
        Err(SfError::new(
            "000979",
            "42601",
            format!(
                "SQL compilation error:\n[\"values\".{first}] is not a valid group by expression"
            ),
        ))
    }

    /// A condition or a value as the engine is to read it, with `$1` for the
    /// query's first column.
    fn resolve(&self, expr: &Expr) -> SfResult<Expr> {
        let mut ambiguous = None;
        outside(expr, |e| {
            if let Expr::Identifier(id) = e
                && self.twice.contains(&canon(id))
            {
                ambiguous = Some(canon(id));
            }
            ambiguous.is_some()
        });
        if let Some(name) = ambiguous {
            return Err(SfError::new(
                "002028",
                "42601",
                format!("SQL compilation error:\nambiguous column name '{name}'"),
            ));
        }
        // `$n` in a subquery is a column of the subquery's own query.
        let mut expr = expr.clone();
        let mut columns = Positional {
            depth: 0,
            names: &self.all,
            unknown: None,
        };
        let _ = VisitMut::visit(&mut expr, &mut columns);
        let unknown = columns.unknown;
        match unknown {
            Some(p) => Err(SfError::new(
                "000904",
                "42000",
                format!("SQL compilation error:\ninvalid identifier '{p}'"),
            )),
            None => Ok(expr),
        }
    }
}

/// Writes `$n` outside subqueries as the name of the query's n-th column.
struct Positional<'a> {
    depth: usize,
    names: &'a [String],
    /// A `$n` that the query has no column for.
    unknown: Option<String>,
}

impl VisitorMut for Positional<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if self.depth == 0
            && let Expr::Value(v) = expr
            && let AstValue::Placeholder(p) = &v.value
            && let Some(n) = p.strip_prefix('$').and_then(|n| n.parse::<usize>().ok())
        {
            match n.checked_sub(1).and_then(|n| self.names.get(n)) {
                Some(name) => *expr = Expr::Identifier(Ident::with_quote('"', name.clone())),
                None => self.unknown = Some(p.clone()),
            }
        }
        ControlFlow::Continue(())
    }
}

/// The columns of [`MultiRows::query`], as they are put together.
struct Columns {
    slots: Slots,
    texts: Vec<String>,
    constants: Vec<usize>,
}

impl Columns {
    /// Adds a column of `text`, and returns its place.
    fn add(&mut self, text: &str) -> usize {
        let at = self.texts.len();
        self.texts.push(format!("{text} AS \"__SNOWMOCK_V{at}\""));
        at
    }

    /// The columns of the values of one clause.
    fn values(&mut self, into: &MultiInto, names: &Names) -> SfResult<Vec<Option<usize>>> {
        let Some(given) = &into.values else {
            return Ok(names
                .all
                .iter()
                .map(|name| Some(self.add(&format!("\"{}\"", name.replace('"', "\"\"")))))
                .collect());
        };
        given
            .iter()
            .map(|value| {
                let Some(value) = value else {
                    return Ok(None);
                };
                if is_constant(value) {
                    self.constants.push(self.texts.len());
                }
                let slot = self.slots.slot(names.resolve(value)?);
                Ok(Some(self.add(&slot)))
            })
            .collect()
    }
}

impl MultiInsert {
    /// The query that computes the conditions and the values. `source` are
    /// the names of the columns of the statement's query. A value or a
    /// condition can't name one that two columns have.
    ///
    /// # Errors
    /// `002028` for such a name, `000904` for a `$n` that the query has no
    /// column for.
    pub fn rows(&self, source: &[String]) -> SfResult<MultiRows> {
        let names = Names::new(source);
        let mut columns = Columns {
            slots: Slots::default(),
            texts: vec!["1 AS \"__SNOWMOCK_ONE\"".to_string()],
            constants: Vec::new(),
        };
        let values = self
            .intos
            .iter()
            .flat_map(|i| i.values.iter().flatten().flatten());
        let exprs: Vec<&Expr> = self.conditions.iter().chain(values).collect();
        let mut resolved = Vec::with_capacity(exprs.len());
        for expr in &exprs {
            resolved.push(names.resolve(expr)?);
        }
        names.check_aggregates(&resolved.iter().collect::<Vec<_>>())?;
        let flags = self.flags(&names, &mut columns)?;
        let mut intos = Vec::with_capacity(self.intos.len());
        for into in &self.intos {
            let filter = match into.branch {
                Branch::Always => Vec::new(),
                Branch::When(n) if self.first => vec![(flags.start, number(n))],
                Branch::When(n) => vec![(flags.start + n, 1)],
                Branch::Else if self.first => {
                    vec![(flags.start, number(self.conditions.len()))]
                }
                Branch::Else => flags.clone().map(|at| (at, 0)).collect(),
            };
            let values = columns.values(into, &names)?;
            intos.push(IntoRows { filter, values });
        }
        let mut query = template(&format!(
            "SELECT {} FROM \"{SOURCE_ROWS}\"",
            columns.texts.join(", ")
        ))?;
        let _ = VisitMut::visit(&mut query, &mut columns.slots);
        let mut query = SqlQuery::new(query, &self.sql);
        // No table of the catalog.
        query.ctes.insert(SOURCE_ROWS.to_string());
        Ok(MultiRows {
            width: columns.texts.len(),
            names: names.all,
            query,
            intos,
            constants: columns.constants,
        })
    }

    /// Adds the columns that say which clauses take a row, and returns their
    /// places. With `FIRST` it is one column with the number of the `WHEN`
    /// that takes the row, else one for each condition, 1 when it holds.
    fn flags(&self, names: &Names, columns: &mut Columns) -> SfResult<Range<usize>> {
        let start = columns.texts.len();
        let mut conditions = Vec::with_capacity(self.conditions.len());
        for condition in &self.conditions {
            // Snowflake's error for a condition that is no boolean.
            let slot = columns.slots.slot(names.resolve(condition)?);
            conditions.push(format!("IFF({slot}, 1, 0)"));
        }
        if self.first {
            let mut case = "CASE".to_string();
            for (n, condition) in conditions.iter().enumerate() {
                let _ = write!(case, " WHEN {condition} = 1 THEN {n}");
            }
            let _ = write!(case, " ELSE {} END", conditions.len());
            columns.add(&case);
        } else {
            for condition in &conditions {
                columns.add(condition);
            }
        }
        Ok(start..columns.texts.len())
    }
}

fn number(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}
