//! The statements that change rows: `MERGE`, `UPDATE` and `DELETE`, the last
//! two also with a source of their own (`UPDATE … FROM`, `DELETE … USING`).
//!
//! Partitions are immutable, so such a statement writes the table's next
//! version. What the engine needs for that is a query, and this module writes
//! it. It has a row for every row of the table and, for a target row that
//! several source rows change, one for each of those; for a `MERGE` that
//! inserts, also one for every source row without a target row. It gives, in
//! order:
//!
//! 1. the target's columns;
//! 2. `__SNOWMOCK_ROW`, the number of the target row, NULL where there is
//!    none. The engine tells with it which rows of the query are one target row;
//! 3. `__SNOWMOCK_SOURCE`, true where there is a source row, else NULL;
//! 4. `__SNOWMOCK_CLAUSE`, the index of the first `WHEN` clause of the row's
//!    kind (matched, not matched) whose condition holds, else NULL. An `UPDATE`
//!    and a `DELETE` have one clause, which takes every row they match;
//! 5. one column per value of the clauses, in the order of the statement:
//!    an `UPDATE`'s new values and an `INSERT`'s values. The keyword `DEFAULT`
//!    has none.
//!
//! The target is read as [`TARGET`], a table that has one column more: the
//! number of the row. Two reads of it give a row the same number. So the rows
//! that change are found in a query of their own, and joined to all rows of the
//! table by that number:
//!
//! - An `UPDATE` or a `DELETE` is `SELECT <number>, <new values> FROM <target>,
//!   <sources> WHERE <condition>`: what the statement says, so that its names,
//!   joins, subqueries and the order of its conditions work as in a `SELECT`.
//! - A `MERGE` first finds the target rows of each source row. The conditions
//!   and values of its `WHEN NOT MATCHED` clauses are computed over the result,
//!   where the source's columns alone are in scope and only for the source rows
//!   without a target row, as in Snowflake. The other clauses are computed last,
//!   where both sides are.
//!
//! The statement's expressions are used more than once (a clause's condition
//! guards each of its values), so every `?` of a `MERGE` first gets the position
//! it has in the statement and is written `:n`.

use std::fmt::Write as _;
use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut, visit_expressions, visit_expressions_mut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Assignment, BinaryOperator, Expr, Function, Ident, InTarget, Merge as ParsedMerge, MergeAction,
    MergeClause as ParsedClause, MergeClauseKind, MergeInsertExpr, MergeInsertKind,
    MergeUpdateExpr, MergeUpdateKind, ObjectName, ObjectNamePart, Query, SetExpr, Statement,
    TableAlias, TableFactor, TableWithJoins, Value as AstValue, Visitor, VisitorMut,
};
use sqlparser::tokenizer::{Location, Span};

use crate::default_value::is_default;
use crate::dml_errors::{self, Tokens};
use crate::names::{ObjName, canon, obj_name};
use crate::placeholder::Positions;
use crate::staged_source::{
    as_subquery, is_location, name_locations, names_of_locations, reads_location,
};
use crate::star::{self, Star};
use crate::{Compiled, SqlQuery, dml, limits};

/// The name a statement's source query gives the table it changes, with the
/// number of each row in [`ROW_NUMBER`], its last column.
pub const TARGET: &str = "__SNOWMOCK_TARGET";
/// The column of [`TARGET`] with the number of the row.
pub const ROW_NUMBER: &str = "__SNOWMOCK_ROW";

/// How the names of a `MERGE` source's columns of new values begin. Each is in a
/// `CASE` of the statement's clause, unlike those of an `UPDATE`.
pub const MERGE_VALUE: &str = "__SNOWMOCK_SET_";

/// The alias of a source that has none of its own (a subquery).
const USING: &str = "__SNOWMOCK_USING";
/// What an expression of the statement stands in for in the template, and a number.
const SLOT: &str = "__SNOWMOCK_E_";
/// What the parser reads in place of `ALL BY NAME`, which it doesn't know.
const BY_NAME: &str = "__SNOWMOCK_BY_NAME";

/// What one `WHEN` clause does, and which of the source's value columns are its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeClause {
    /// `WHEN MATCHED … THEN UPDATE SET`.
    Update {
        /// The assigned columns, canonical, in order.
        columns: Vec<String>,
        /// For each, whether its new value is an expression (and has a value
        /// column in the source) or the keyword `DEFAULT` (and has none).
        given: Vec<bool>,
    },
    /// `WHEN MATCHED … THEN DELETE`. No value column.
    Delete,
    /// `WHEN NOT MATCHED … THEN INSERT [(columns)] VALUES (…)`.
    Insert {
        /// The named columns, canonical; empty means all, in table order.
        columns: Vec<String>,
        /// For each value, as for an `Update`.
        given: Vec<bool>,
    },
}

/// The statement a [`Merge`] was written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStatement {
    /// `MERGE`.
    Merge,
    /// `UPDATE`: one clause, which updates the matched rows.
    Update,
    /// `DELETE`: one clause, which deletes the matched rows.
    Delete,
}

impl MergeStatement {
    /// The statement's first word.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Merge => "MERGE",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }
}

/// A compiled `MERGE`, `UPDATE` or `DELETE`.
#[derive(Debug, Clone, PartialEq)]
pub struct Merge {
    /// How the statement was written.
    pub statement: MergeStatement,
    /// The table to change.
    pub table: ObjName,
    /// The `WHEN` clauses, in order. One written `ALL BY NAME` has no columns yet.
    pub clauses: Vec<MergeClause>,
    /// The names that the conditions of the clauses read `.NEXTVAL` of:
    /// sequences, or tables with a column of that name.
    pub condition_sequences: Vec<ObjName>,
    /// The rows, and what happens to each (see the module). With `by_name`,
    /// the rows of the statement's source instead.
    pub source: SqlQuery,
    /// The values that are string constants (or bind variables), or computed
    /// from the fields of staged files, by their
    /// place among the value columns: a semi-structured column reads those as
    /// JSON.
    pub constants: Vec<usize>,
    /// A `MERGE` with `ALL BY NAME`: it can be compiled when the columns of
    /// both sides are known.
    pub by_name: Option<Box<ByName>>,
}

/// A `MERGE` with `UPDATE ALL BY NAME` or `INSERT ALL BY NAME`.
#[derive(Debug, Clone, PartialEq)]
pub struct ByName {
    parts: Parts,
    clauses: Vec<Clause>,
    sql: String,
}

impl ByName {
    /// The statement with the columns written out: each column of the
    /// target gets the source's column of the same name.
    ///
    /// # Errors
    /// `002032` when the sides have another number of columns, `002033` when
    /// the source lacks a column of the target.
    pub fn with_columns(&self, target: &[String], source: &[String]) -> SfResult<Merge> {
        let fail = |code: &str, state: &str, message: String| {
            SfError::new(
                code,
                state,
                format!("SQL compilation error: error line 1 at position 0\n{message}"),
            )
        };
        if target.len() != source.len() {
            return Err(fail(
                "002032",
                "21000",
                format!(
                    "Column count mismatch in MERGE statement with ALL BY NAME subclause, source table has ({}) columns but target table has ({}).",
                    source.len(),
                    target.len()
                ),
            ));
        }
        if let Some(missing) = target.iter().find(|c| !source.contains(c)) {
            return Err(fail(
                "002033",
                "42601",
                format!(
                    "Missing column in MERGE statement with ALL BY NAME subclause, the column {missing} is in the target table but not the source."
                ),
            ));
        }
        let using = source_qualifier(self.parts.source()?)?;
        let mut clauses = self.clauses.clone();
        for clause in clauses.iter_mut().filter(|c| c.by_name) {
            clause.by_name = false;
            clause.values = target
                .iter()
                .map(|c| {
                    Expr::CompoundIdentifier(vec![using.clone(), Ident::with_quote('"', c.clone())])
                })
                .collect();
            let (names, all) = (target.to_vec(), vec![true; target.len()]);
            clause.action = match clause.action {
                MergeClause::Insert { .. } => MergeClause::Insert {
                    columns: names,
                    given: all,
                },
                _ => MergeClause::Update {
                    columns: names,
                    given: all,
                },
            };
        }
        match self.parts.clone().compile(clauses, &self.sql)? {
            Compiled::Merge(merge) => Ok(*merge),
            _ => Err(broken()),
        }
    }
}

fn broken() -> SfError {
    SfError::internal("the source template of a statement has another shape")
}

/// The expressions of the statement that the template has a slot for.
#[derive(Default)]
pub(crate) struct Slots(Vec<Option<Expr>>);

impl Slots {
    /// The text that stands for `expr` in the template.
    pub(crate) fn slot(&mut self, expr: Expr) -> String {
        self.0.push(Some(expr));
        format!("(\"{SLOT}{}\")", self.0.len() - 1)
    }
}

impl VisitorMut for Slots {
    type Break = ();

    // After its operands, so that what is put in isn't searched for slots.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::Identifier(Ident {
            value,
            quote_style: Some('"'),
            ..
        }) = expr
            && let Some(n) = value
                .strip_prefix(SLOT)
                .and_then(|n| n.parse::<usize>().ok())
            && let Some(filled) = self.0.get_mut(n).and_then(Option::take)
        {
            *expr = filled;
        }
        ControlFlow::Continue(())
    }
}

/// Gives every `?` its position as `:n`, in the order of the statement.
pub(crate) fn number_placeholders(statement: &mut impl VisitMut) {
    number_from(statement, &mut Positions::new());
}

/// [`number_placeholders`] for a part of a statement, after the parts that
/// `positions` has seen.
pub(crate) fn number_from(statement: &mut impl VisitMut, positions: &mut Positions) {
    let _ = visit_expressions_mut(statement, |e| {
        if let Expr::Value(v) = e
            && let AstValue::Placeholder(p) = &mut v.value
            && p == "?"
            && let Some(n) = positions.position(p)
        {
            *p = format!(":{n}");
        }
        ControlFlow::<()>::Continue(())
    });
}

/// The name the columns of a `MERGE`'s source are qualified with.
fn source_qualifier(source: &TableFactor) -> SfResult<Ident> {
    match source {
        TableFactor::Table {
            alias: Some(TableAlias { name, .. }),
            ..
        }
        | TableFactor::Derived {
            alias: Some(TableAlias { name, .. }),
            ..
        }
        | TableFactor::TableFunction {
            alias: Some(TableAlias { name, .. }),
            ..
        }
        | TableFactor::Function {
            alias: Some(TableAlias { name, .. }),
            ..
        } => Ok(name.clone()),
        TableFactor::Table {
            name, alias: None, ..
        } => match name.0.last() {
            Some(ObjectNamePart::Identifier(last)) => Ok(last.clone()),
            _ => Err(SfError::not_supported(format!("name '{name}'"))),
        },
        TableFactor::Derived { alias: None, .. } => Ok(Ident::with_quote('"', USING)),
        factor if let Some(name) = crate::results::default_name(factor) => Ok(name),
        TableFactor::NestedJoin { .. } => Err(dml_errors::merged_join()),
        other if crate::resample::is_resample(other) => Err(SfError::not_supported(
            "MERGE with RESAMPLE in its source outside a subquery",
        )),
        other => Err(SfError::not_supported(format!(
            "MERGE with a source that is neither a table, a subquery nor a function with an alias ('{other}')"
        ))),
    }
}

/// The names of the tables and subqueries that `from` joins.
fn source_names(from: &[TableWithJoins], names: &mut Vec<Ident>) {
    let mut add = |factor: &TableFactor| match factor {
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => source_names(std::slice::from_ref(table_with_joins), names),
        TableFactor::Table { .. }
        | TableFactor::Derived { alias: Some(_), .. }
        | TableFactor::TableFunction { alias: Some(_), .. }
        | TableFactor::Function { alias: Some(_), .. } => {
            names.extend(source_qualifier(factor));
        }
        factor => names.extend(crate::results::default_name(factor)),
    };
    for table in from {
        add(&table.relation);
        for join in &table.joins {
            add(&join.relation);
        }
    }
}

/// The first window function of a condition or a value. One inside a
/// subquery is computed over the subquery's rows, and doesn't count.
fn window(tree: &impl Visit) -> Option<Function> {
    struct Windows(usize);
    impl sqlparser::ast::Visitor for Windows {
        type Break = Function;
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<Function> {
            self.0 += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<Function> {
            self.0 -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Function> {
            match expr {
                Expr::Function(function) if self.0 == 0 && function.over.is_some() => {
                    ControlFlow::Break(function.clone())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    tree.visit(&mut Windows(0)).break_value()
}

/// Whether an expression has a subquery.
pub(crate) fn has_query(expr: &Expr) -> bool {
    struct Queries;
    impl sqlparser::ast::Visitor for Queries {
        type Break = ();
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            ControlFlow::Break(())
        }
    }
    expr.visit(&mut Queries).is_break()
}

/// Functions that can give another value each time they are computed.
pub(crate) const VOLATILE: [&str; 13] = [
    "RANDOM",
    "RANDSTR",
    "UNIFORM",
    "NORMAL",
    "ZIPF",
    "UUIDV7",
    "UUID_STRING",
    "SEQ1",
    "SEQ2",
    "SEQ4",
    "SEQ8",
    "RAND",
    "SNOWMOCK_CHANGING_BLOCK_FUNCTION",
];

/// Whether a part of the statement can have another value when it is
/// computed again.
pub(crate) fn is_volatile(tree: &impl Visit) -> bool {
    calls_one_of(tree, &VOLATILE)
}

/// Whether another expression of the same `SELECT` list can compute a part of the
/// statement again: a `SEQn` counts the same rows there, and `UNIFORM`, `RANDSTR`,
/// `NORMAL` and `ZIPF` depend only on their seed.
pub(crate) fn repeats_in_a_row(tree: &impl Visit) -> bool {
    !calls_one_of(
        tree,
        &[
            "RANDOM",
            "RAND",
            "UUID",
            "UUIDV7",
            "UUID_STRING",
            "SNOWMOCK_CHANGING_BLOCK_FUNCTION",
        ],
    )
}

fn calls_one_of(tree: &impl Visit, names: &[&str]) -> bool {
    struct Volatile<'a>(&'a [&'a str]);
    impl sqlparser::ast::Visitor for Volatile<'_> {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            let found = match expr {
                Expr::Function(function) => function
                    .name
                    .0
                    .last()
                    .and_then(ObjectNamePart::as_ident)
                    .is_some_and(|name| self.0.contains(&canon(name).as_str())),
                _ => false,
            };
            if found {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    tree.visit(&mut Volatile(names)).is_break()
}

/// Whether `on` has a subquery that depends on the columns of `using`: it
/// names one with its table, or is compared with one by `IN`, `ANY` or `ALL`.
fn subquery_reads(on: &Expr, using: &Ident) -> bool {
    struct Reads<'a>(&'a Ident, usize);
    impl Reads<'_> {
        fn names(&self, expr: &Expr) -> bool {
            matches!(expr, Expr::CompoundIdentifier(parts)
                if parts.len() > 1 && canon(&parts[parts.len() - 2]) == canon(self.0))
        }
    }
    impl sqlparser::ast::Visitor for Reads<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.1 += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.1 -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            let compared = match expr {
                Expr::In {
                    expr,
                    target: InTarget::Subquery(_),
                    ..
                }
                | Expr::AnyOp { left: expr, .. }
                | Expr::AllOp { left: expr, .. } => {
                    // Inside it, a name counts as in the subquery.
                    expr.visit(&mut Reads(self.0, 1)).is_break()
                }
                _ => false,
            };
            if compared || (self.1 > 0 && self.names(expr)) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    on.visit(&mut Reads(using, 0)).is_break()
}

/// The first call of an aggregate function in `expr`, outside its subqueries,
/// as Snowflake writes it in an error: each column with its table, which is
/// `target` where none is written.
fn aggregate(expr: &Expr, target: &Ident) -> Option<String> {
    struct Find(usize);
    impl Visitor for Find {
        type Break = Expr;

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<Expr> {
            self.0 += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<Expr> {
            self.0 -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Expr> {
            match expr {
                Expr::Function(f)
                    if self.0 == 0 && f.over.is_none() && crate::aliases::is_aggregate(f) =>
                {
                    ControlFlow::Break(expr.clone())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    let ControlFlow::Break(mut found) = expr.visit(&mut Find(0)) else {
        return None;
    };
    let _ = visit_expressions_mut(&mut found, |expr| {
        let column = match expr {
            Expr::Identifier(id) => Some(vec![target.clone(), id.clone()]),
            Expr::CompoundIdentifier(ids) => Some(ids.clone()),
            _ => None,
        };
        if let Some(ids) = column {
            let names = ids.iter().map(|id| Ident::new(canon(id)));
            *expr = Expr::CompoundIdentifier(names.collect());
        }
        ControlFlow::<()>::Continue(())
    });
    let text = found.to_string();
    // The name of the function is in lower case still.
    let (name, rest) = text.split_at(text.find('(').unwrap_or(text.len()));
    Some(format!("{}{rest}", name.to_ascii_uppercase()))
}

/// Writes `db.schema.t.a` as `t.a`, for the tables whose name in the
/// statement is their only one: in the source query they have an alias.
/// `db.schema.t.NEXTVAL` stays, as it can be the sequence of that name; see
/// [`SqlQuery::short_names`].
struct Shorten(Vec<(ObjectName, Ident)>, usize);

impl VisitorMut for Shorten {
    type Break = ();

    // A subquery can read the same table itself.
    fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.1 += 1;
        ControlFlow::Continue(())
    }
    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.1 -= 1;
        ControlFlow::Continue(())
    }
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        // `OBJECT_CONSTRUCT(s.t.*)`.
        if self.1 == 0
            && let Expr::Function(function) = expr
            && let Some(Star::Of(table)) = star::of_object(function)
            && let Some((_, alias)) = self.0.iter().find(|(name, _)| {
                name.0.len() == table.0.len()
                    && name.0.iter().zip(&table.0).all(|(n, p)| {
                        matches!((n.as_ident(), p.as_ident()), (Some(n), Some(p)) if canon(n) == canon(p))
                    })
            })
        {
            *table = ObjectName::from(vec![alias.clone()]);
        }
        if self.1 == 0
            && let Expr::CompoundIdentifier(parts) = expr
            && parts.len() > 2
            && let Some(column) = parts.last()
            && canon(column) != "NEXTVAL"
            && let Some((_, alias)) = self.0.iter().find(|(name, _)| {
                name.0.len() + 1 == parts.len()
                    && name
                        .0
                        .iter()
                        .zip(parts.iter())
                        .all(|(n, p)| n.as_ident().is_some_and(|n| canon(n) == canon(p)))
            })
        {
            *expr = Expr::CompoundIdentifier(vec![alias.clone(), column.clone()]);
        }
        ControlFlow::Continue(())
    }
}

/// One clause as the template needs it.
#[derive(Debug, Clone, PartialEq)]
struct Clause {
    /// `WHEN MATCHED`, as opposed to `WHEN NOT MATCHED`.
    matched: bool,
    /// `AND …`.
    condition: Option<Expr>,
    /// What it does.
    action: MergeClause,
    /// Its value expressions, in order.
    values: Vec<Expr>,
    /// `ALL BY NAME`: the columns and the values aren't known yet.
    by_name: bool,
}

/// `UPDATE SET a = …[, …]` of a `WHEN MATCHED` clause.
fn update(
    update: MergeUpdateExpr,
    target: &Ident,
    sql: &str,
) -> SfResult<(MergeClause, Vec<Expr>)> {
    let MergeUpdateExpr {
        update_token: _,
        kind,
        update_predicate,
        delete_predicate,
    } = update;
    let MergeUpdateKind::Set(assignments) = kind else {
        return Err(SfError::not_supported("MERGE ... UPDATE SET *"));
    };
    if assignments.len() > 1 && is_by_name(assignments.first().map(|a| &a.value)) {
        return Err(SfError::not_supported(
            "MERGE ... UPDATE ALL BY NAME with more assignments",
        ));
    }
    if update_predicate.is_some() || delete_predicate.is_some() {
        return Err(SfError::not_supported("MERGE ... UPDATE ... WHERE"));
    }
    set(assignments, target, sql)
}

/// The columns `SET` assigns, and their new values.
fn set(
    assignments: Vec<Assignment>,
    target: &Ident,
    sql: &str,
) -> SfResult<(MergeClause, Vec<Expr>)> {
    let mut columns = Vec::with_capacity(assignments.len());
    let mut given = Vec::with_capacity(assignments.len());
    let mut values = Vec::with_capacity(assignments.len());
    for Assignment {
        target: column,
        value,
    } in assignments
    {
        columns.push(dml::assigned(&column, target, sql)?);
        given.push(!is_default(&value));
        if !is_default(&value) {
            values.push(value);
        }
    }
    Ok((MergeClause::Update { columns, given }, values))
}

/// Whether a value is a string constant or a bind variable.
pub(crate) fn is_constant(expr: &Expr) -> bool {
    crate::query::constant_text(expr).is_some()
        || matches!(expr, Expr::Value(v) if matches!(&v.value, AstValue::Placeholder(name)
            // `$1` is a column.
            if !name.starts_with('$') || name[1..].parse::<usize>().is_err()))
}

/// `INSERT [(a, …)] VALUES (…)` of a `WHEN NOT MATCHED` clause.
fn insert(insert: MergeInsertExpr) -> SfResult<(MergeClause, Vec<Expr>)> {
    let MergeInsertExpr {
        insert_token: _,
        columns,
        kind_token: _,
        kind,
        insert_predicate,
    } = insert;
    let MergeInsertKind::Values(values) = kind else {
        return Err(SfError::not_supported(
            "MERGE ... INSERT without VALUES (...)",
        ));
    };
    let mut rows = values.rows;
    let (Some(row), true, false, None) = (
        rows.pop(),
        rows.is_empty(),
        values.explicit_row,
        insert_predicate,
    ) else {
        return Err(SfError::not_supported(
            "MERGE ... INSERT with anything but one VALUES (...) list",
        ));
    };
    let columns = columns
        .iter()
        .map(|c| obj_name(c, 1).map(|n| n.last().to_string()))
        .collect::<SfResult<Vec<_>>>()?;
    let given: Vec<bool> = row.iter().map(|v| !is_default(v)).collect();
    let values = row.content.into_iter().filter(|v| !is_default(v)).collect();
    Ok((MergeClause::Insert { columns, given }, values))
}

/// Whether the parser read `ALL BY NAME` here ([`unparsed`]).
fn is_by_name(expr: Option<&Expr>) -> bool {
    matches!(expr, Some(Expr::Identifier(Ident { value, quote_style: Some('"'), .. })) if value == BY_NAME)
}

/// One `WHEN` clause.
fn clause(parsed: ParsedClause, target: &Ident, sql: &str) -> SfResult<Clause> {
    let ParsedClause {
        when_token: _,
        clause_kind,
        predicate,
        action,
    } = parsed;
    let matched = match clause_kind {
        MergeClauseKind::Matched => true,
        MergeClauseKind::NotMatched => false,
        MergeClauseKind::NotMatchedByTarget | MergeClauseKind::NotMatchedBySource => {
            return Err(SfError::not_supported(format!(
                "MERGE ... WHEN {clause_kind}"
            )));
        }
    };
    let (action, values) = match (matched, action) {
        (true, MergeAction::Update(set)) => update(set, target, sql)?,
        (true, MergeAction::Delete { .. }) => (MergeClause::Delete, Vec::new()),
        (false, MergeAction::Insert(values)) => insert(values)?,
        (_, action) => {
            return Err(SfError::not_supported(format!(
                "MERGE ... WHEN {clause_kind} THEN {action}"
            )));
        }
    };
    Ok(Clause {
        matched,
        condition: predicate,
        action,
        by_name: is_by_name(values.first()),
        values,
    })
}

/// The clauses of a statement. A clause without a condition takes every row
/// of its kind, so no clause of that kind may follow it.
fn clauses(parsed: Vec<ParsedClause>, target: &Ident, sql: &str) -> SfResult<Vec<Clause>> {
    if parsed.is_empty() {
        let tokens = Tokens::of(sql);
        return Err(tokens.unexpected(&[tokens.end()]));
    }
    let when: Vec<_> = parsed.iter().map(|c| c.when_token.0.span.start).collect();
    let clauses = parsed
        .into_iter()
        .map(|c| clause(c, target, sql))
        .collect::<SfResult<Vec<_>>>()?;
    for (n, clause) in clauses.iter().enumerate() {
        if clauses[..n]
            .iter()
            .any(|c| c.condition.is_none() && c.matched == clause.matched)
        {
            return Err(Tokens::of(sql).unreachable(when[n]));
        }
    }
    Ok(clauses)
}

/// The conditions that `condition` joins with `AND`, in order.
fn conjuncts<'e>(condition: &'e Expr, found: &mut Vec<&'e Expr>) {
    match condition {
        Expr::Nested(inner) => conjuncts(inner, found),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            conjuncts(left, found);
            conjuncts(right, found);
        }
        other => found.push(other),
    }
}

/// The most conditions of a clause that are kept in order.
const IN_ORDER: usize = 32;

/// `condition` as template text. Snowflake reads a clause's conditions in
/// order and stops at the first that doesn't hold, so that one can guard a
/// conversion in the next. The engine does that for the conditions of a
/// filter, not in a value, where a `CASE` does.
fn in_order(condition: &Expr, slots: &mut Slots) -> String {
    let mut parts = Vec::new();
    conjuncts(condition, &mut parts);
    if parts.len() == 1 || parts.len() > IN_ORDER {
        return slots.slot(condition.clone());
    }
    let mut text = String::new();
    let guards = parts.len() - 1;
    for (n, part) in parts.into_iter().enumerate() {
        let part = slots.slot(part.clone());
        if n < guards {
            let _ = write!(text, "CASE WHEN {part} THEN ");
        } else {
            text.push_str(&part);
        }
    }
    text + &" END".repeat(guards)
}

/// The index of the first clause of one kind (`WHEN MATCHED`, or `WHEN NOT
/// MATCHED`) whose condition holds, as template text.
fn first(clauses: &[Clause], matched: bool, slots: &mut Slots) -> String {
    let mut arms = String::new();
    for (n, clause) in clauses.iter().enumerate() {
        if clause.matched != matched {
            continue;
        }
        let condition = clause
            .condition
            .as_ref()
            .map_or_else(|| "TRUE".to_string(), |c| in_order(c, slots));
        let _ = write!(arms, " WHEN {condition} THEN {n}");
    }
    if arms.is_empty() {
        "NULL".to_string()
    } else {
        format!("CASE{arms} END")
    }
}

/// The one query of a template.
pub(crate) fn template(text: &str) -> SfResult<Query> {
    match limits::parse(text)?.pop() {
        Some(Statement::Query(query)) => Ok(*query),
        _ => Err(broken()),
    }
}

/// Puts tables of the statement in the places that the template has for them:
/// each table `name` becomes what `factor` returns.
struct Tables<'a, F: FnMut() -> Vec<TableWithJoins>> {
    name: &'a str,
    tables: F,
}

impl<F: FnMut() -> Vec<TableWithJoins>> VisitorMut for Tables<'_, F> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.body(&mut query.body);
        ControlFlow::Continue(())
    }
}

impl<F: FnMut() -> Vec<TableWithJoins>> Tables<'_, F> {
    fn body(&mut self, body: &mut SetExpr) {
        match body {
            SetExpr::Select(select) => {
                let from = std::mem::take(&mut select.from);
                for table in from {
                    let ours = matches!(&table.relation, TableFactor::Table { name, .. }
                        if matches!(name.0.as_slice(), [ObjectNamePart::Identifier(i)] if i.value == self.name));
                    if ours {
                        let mut tables = (self.tables)();
                        // The template's joins are with its only table here.
                        if let Some(last) = tables.last_mut() {
                            last.joins.extend(table.joins);
                        }
                        select.from.extend(tables);
                    } else {
                        select.from.push(table);
                    }
                }
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.body(left);
                self.body(right);
            }
            _ => {}
        }
    }
}

/// What the template has in place of the statement's sources.
const SOURCES: &str = "__SNOWMOCK_SOURCES";

/// The source query of an `UPDATE` or a `DELETE` with these new values.
fn changed(
    target: &Ident,
    sources: &[TableWithJoins],
    condition: Option<Expr>,
    values: Vec<Expr>,
) -> SfResult<Query> {
    const NEW: &str = "\"__SNOWMOCK_NEW\"";
    let mut slots = Slots::default();
    let mut outer = String::new();
    let mut inner = String::new();
    for (n, value) in values.into_iter().enumerate() {
        let _ = write!(outer, ", {NEW}.\"__SNOWMOCK_NEW_{n}\"");
        let _ = write!(inner, ", {} AS \"__SNOWMOCK_NEW_{n}\"", slots.slot(value));
    }
    let condition = condition.map_or_else(String::new, |c| format!(" WHERE {}", slots.slot(c)));
    let changed = format!("\"{TARGET}\" AS {target}");
    let from = if sources.is_empty() {
        changed
    } else if crate::getnextval::among(sources) {
        // Before the changed table: the values are those of the source rows,
        // which the target rows that join one share.
        format!("{SOURCES}, {changed}")
    } else {
        format!("{changed}, {SOURCES}")
    };
    let mut query = template(&format!(
        "SELECT \"__SNOWMOCK_ALL\".*, {NEW}.\"__SNOWMOCK_SOURCE\", \
         CASE WHEN {NEW}.\"__SNOWMOCK_SOURCE\" THEN 0 END AS \"__SNOWMOCK_CLAUSE\"{outer} \
         FROM \"{TARGET}\" AS \"__SNOWMOCK_ALL\" LEFT JOIN (\
         SELECT {target}.\"{ROW_NUMBER}\" AS \"__SNOWMOCK_MATCH\", TRUE AS \"__SNOWMOCK_SOURCE\"{inner} \
         FROM {from}{condition}) AS {NEW} \
         ON \"__SNOWMOCK_ALL\".\"{ROW_NUMBER}\" = {NEW}.\"__SNOWMOCK_MATCH\""
    ))?;
    let _ = VisitMut::visit(&mut query, &mut slots);
    let _ = VisitMut::visit(
        &mut query,
        &mut Tables {
            name: SOURCES,
            tables: || sources.to_vec(),
        },
    );
    Ok(query)
}

/// Where an alias that snowmock added stands in the statement: nowhere.
const ADDED: Span = Span {
    start: Location {
        line: u64::MAX,
        column: 0,
    },
    end: Location {
        line: u64::MAX,
        column: 0,
    },
};

/// `alias`, marked as one that snowmock gave a table, so that it stands for the
/// table's full name too. A user's alias of the same name doesn't (#627).
fn stands_for_table(alias: &Ident) -> Ident {
    let mut alias = alias.clone();
    alias.span = ADDED;
    alias
}

/// Whether snowmock added `alias` ([`stands_for_table`]).
pub(crate) fn is_added(alias: &Ident) -> bool {
    alias.span == ADDED
}

/// Marks the aliases of the template that are the source's.
struct StandsFor<'a>(&'a Ident);

impl VisitorMut for StandsFor<'_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table { alias: Some(a), .. }
        | TableFactor::Derived { alias: Some(a), .. } = factor
            && canon(&a.name) == canon(self.0)
        {
            a.name = stands_for_table(&a.name);
        }
        ControlFlow::Continue(())
    }
}

/// The source of a `MERGE` with the alias `using`, and whether it is snowmock
/// that added it.
fn with_alias(source: &TableFactor, using: &Ident) -> (TableFactor, bool) {
    let mut source = source.clone();
    if let TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. } = &mut source
        && alias.is_none()
    {
        *alias = Some(TableAlias {
            explicit: true,
            name: stands_for_table(using),
            columns: Vec::new(),
            at: None,
        });
        return (source, true);
    }
    (source, false)
}

/// The source query of a `MERGE`.
fn merged(
    target: &Ident,
    using: &Ident,
    source: &TableFactor,
    on: &Expr,
    clauses: &[Clause],
    stands_for_source: bool,
) -> SfResult<Query> {
    let mut slots = Slots::default();
    let inserts = clauses.iter().any(|c| !c.matched);
    // The clause of a row that has a source row, and maybe a target row.
    let update = |slots: &mut Slots| {
        format!(
            "CASE WHEN {using}.\"__SNOWMOCK_SOURCE\" THEN {} END",
            first(clauses, true, slots)
        )
    };
    let insert = |slots: &mut Slots| {
        format!(
            "CASE WHEN {using}.\"__SNOWMOCK_MATCH\" IS NULL THEN {} END",
            first(clauses, false, slots)
        )
    };
    let mut outer = if inserts {
        format!(
            "CASE WHEN {target}.\"{ROW_NUMBER}\" IS NULL THEN {using}.\"__SNOWMOCK_INSERT\" ELSE {} END",
            update(&mut slots)
        )
    } else {
        update(&mut slots)
    };
    outer.push_str(" AS \"__SNOWMOCK_CLAUSE\"");
    let mut inner = if inserts {
        format!(", {} AS \"__SNOWMOCK_INSERT\"", insert(&mut slots))
    } else {
        String::new()
    };
    let mut column = 0;
    for (n, clause) in clauses.iter().enumerate() {
        for value in &clause.values {
            if clause.matched {
                let taken = update(&mut slots);
                let value = slots.slot(value.clone());
                let _ = write!(
                    outer,
                    ", CASE WHEN {taken} = {n} THEN {value} END AS \"__SNOWMOCK_SET_{column}\""
                );
            } else {
                let taken = insert(&mut slots);
                let value = slots.slot(value.clone());
                let _ = write!(
                    inner,
                    ", CASE WHEN {taken} = {n} THEN {value} END AS \"__SNOWMOCK_SET_{column}\""
                );
                let _ = write!(outer, ", {using}.\"__SNOWMOCK_SET_{column}\"");
            }
            column += 1;
        }
    }
    // The source rows, each with the target rows it matches.
    let pairs = format!(
        "SELECT {using}.*, TRUE AS \"__SNOWMOCK_SOURCE\", {target}.\"{ROW_NUMBER}\" AS \"__SNOWMOCK_MATCH\" \
         FROM {SOURCES}"
    );
    let target_table = format!("\"{TARGET}\" AS {target}");
    let found = if !inserts {
        format!("{pairs}, {target_table} WHERE {}", slots.slot(on.clone()))
    } else if has_query(on) {
        // The engine doesn't plan a subquery in an outer join's condition.
        format!(
            "{pairs}, {target_table} WHERE {} UNION ALL \
             SELECT {using}.*, TRUE, NULL FROM {SOURCES} \
             WHERE NOT EXISTS (SELECT 1 FROM {target_table} WHERE {})",
            slots.slot(on.clone()),
            slots.slot(on.clone())
        )
    } else {
        format!(
            "{pairs} LEFT JOIN {target_table} ON {}",
            slots.slot(on.clone())
        )
    };
    let join = if inserts { "FULL" } else { "LEFT" };
    let mut query = template(&format!(
        "SELECT {target}.*, {using}.\"__SNOWMOCK_SOURCE\", {outer} \
         FROM {target_table} {join} JOIN (SELECT *{inner} FROM ({found}) AS {using}) AS {using} \
         ON {target}.\"{ROW_NUMBER}\" = {using}.\"__SNOWMOCK_MATCH\""
    ))?;
    // Before the statement's own parts go in: these aliases are all the template's.
    if stands_for_source {
        let _ = VisitMut::visit(&mut query, &mut StandsFor(using));
    }
    let _ = VisitMut::visit(&mut query, &mut slots);
    let _ = VisitMut::visit(
        &mut query,
        &mut Tables {
            name: SOURCES,
            tables: || {
                vec![TableWithJoins {
                    relation: source.clone(),
                    joins: Vec::new(),
                }]
            },
        },
    );
    Ok(query)
}

/// What the parser is given in place of `ALL BY NAME`, which it doesn't know.
fn read_by_name() -> (String, String) {
    (
        format!("UPDATE SET \"{BY_NAME}\" = \"{BY_NAME}\""),
        format!("INSERT VALUES (\"{BY_NAME}\")"),
    )
}

/// What a statement that didn't parse, with `error`, is if it is one that
/// Snowflake reads, or refuses, in another way than the parser.
pub(crate) fn unparsed(sql: &str, error: SfError) -> SfResult<Compiled> {
    let tokens = Tokens::of(sql);
    if let Some(wrong) = tokens.multi_table_insert() {
        return Err(wrong);
    }
    if tokens.is(0, "DELETE") && !tokens.is(1, "FROM") {
        return Err(tokens.unexpected(&[1]));
    }
    if !tokens.is(0, "MERGE") || sql.contains(BY_NAME) {
        return Err(error);
    }
    if let Some(wrong) = tokens.wrong_action() {
        return Err(wrong);
    }
    let (update, insert) = read_by_name();
    match tokens.without_by_name(sql, &update, &insert) {
        Some(sql) => crate::compile(&sql),
        None if tokens.merges_a_join() => Err(dml_errors::merged_join()),
        None => Err(error),
    }
}

/// Refuses a `MERGE` whose query would compute something more than once that
/// can be another value each time.
fn check_repeated(
    clauses: &[Clause],
    on: &Expr,
    source: &TableFactor,
    using: &Ident,
) -> SfResult<()> {
    // Each condition is computed for the clause and for each of its values.
    if clauses
        .iter()
        .filter_map(|c| c.condition.as_ref())
        .any(is_volatile)
    {
        return Err(SfError::not_supported(
            "a random value in a WHEN condition of a MERGE",
        ));
    }
    // Then the source is read twice (see `merged`).
    if has_query(on) && clauses.iter().any(|c| !c.matched) {
        if is_volatile(source)
            || crate::sample::is_in(source)
            || is_volatile(on)
            || !crate::sequence::candidates(source).is_empty()
            || !crate::sequence::candidates(on).is_empty()
        {
            return Err(SfError::not_supported(
                "a MERGE that inserts, with a subquery in ON and a random value or a sequence in its source",
            ));
        }
        if subquery_reads(on, using) {
            return Err(SfError::not_supported(
                "a MERGE that inserts, with a subquery in ON that depends on the source's columns",
            ));
        }
    }
    Ok(())
}

/// The parts of a statement.
#[derive(Debug, Clone, PartialEq)]
struct Parts {
    statement: MergeStatement,
    /// The table to change.
    table: TableWithJoins,
    /// What it is joined with: one table or subquery for a `MERGE`, any
    /// number for the others.
    sources: Vec<TableWithJoins>,
    /// The condition that joins them, or the `WHERE`.
    on: Option<Expr>,
}

/// The name of a table that has no alias, and that its columns are
/// qualified with.
fn unaliased(factor: &TableFactor) -> Option<(ObjectName, Ident)> {
    match factor {
        TableFactor::Table {
            name, alias: None, ..
        } => Some((name.clone(), name.0.last()?.as_ident()?.clone())),
        _ => None,
    }
}

impl Parts {
    /// The name the target's columns are qualified with.
    fn target(&self) -> SfResult<Ident> {
        dml::target(&self.table, self.statement.name()).map(|(_, qualifier)| qualifier)
    }

    /// The source of a `MERGE`.
    fn source(&self) -> SfResult<&TableFactor> {
        match self.sources.as_slice() {
            [TableWithJoins { relation, joins }] if joins.is_empty() => Ok(relation),
            _ => Err(SfError::internal("a MERGE has one source")),
        }
    }

    /// Fails for a window function where Snowflake has none.
    fn check_windows(&self, clauses: &[Clause], target: &Ident) -> SfResult<()> {
        let conditions = clauses.iter().filter_map(|c| c.condition.as_ref());
        let in_condition = self.on.iter().chain(conditions).find_map(window);
        let in_value = clauses.iter().flat_map(|c| &c.values).find_map(window);
        match (self.statement, in_condition, in_value) {
            (_, None, None) => Ok(()),
            (MergeStatement::Update, ..) => Err(dml_errors::window_in_update()),
            (_, Some(function), _) => {
                let only = self.sources.is_empty().then_some(target);
                Err(dml_errors::window_in_condition(&function, only))
            }
            // Snowflake computes it over all joined rows.
            _ => Err(SfError::not_supported(
                "a window function in a value of a MERGE",
            )),
        }
    }

    /// The query of the statement has columns of snowmock's own, which the
    /// statement can't read.
    fn check_own_names(&self, clauses: &[Clause]) -> SfResult<()> {
        let exprs = clauses
            .iter()
            .flat_map(|c| c.condition.iter().chain(&c.values));
        for expr in self.on.iter().chain(exprs) {
            let found = visit_expressions(expr, |expr| {
                let column = match expr {
                    Expr::Identifier(id) => Some(id),
                    Expr::CompoundIdentifier(ids) => ids.last(),
                    _ => None,
                };
                match column {
                    Some(id) if star::is_own_column(&canon(id)) => ControlFlow::Break(id.clone()),
                    _ => ControlFlow::Continue(()),
                }
            });
            if let ControlFlow::Break(id) = found {
                let start = id.span.start;
                return Err(SfError::new(
                    "000904",
                    "42000",
                    format!(
                        "SQL compilation error: error line {} at position {}\ninvalid identifier '{}'",
                        start.line,
                        start.column.saturating_sub(1),
                        canon(&id)
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Snowflake's errors for an aggregate function where a statement that
    /// changes rows has no group (recorded 2026-12-26). The values of an
    /// `INSERT` aren't refused: Snowflake ran `VALUES (MAX(s.x), 1)`.
    fn check_aggregates(&self, clauses: &[Clause]) -> SfResult<()> {
        let fail = |code: &str, message: String| {
            Err(SfError::new(
                code,
                "42601",
                format!("SQL compilation error:\n{message}"),
            ))
        };
        let (_, target) = dml::target(&self.table, self.statement.name())?;
        let aggregate = |expr: &Expr| aggregate(expr, &target);
        if let Some(found) = self.on.as_ref().and_then(aggregate) {
            let (code, clause) = match self.statement {
                MergeStatement::Merge => ("002083", "ON clause"),
                _ => ("002035", "where clause"),
            };
            return fail(
                code,
                format!("Invalid aggregate function in {clause} [{found}]"),
            );
        }
        let changed = clauses
            .iter()
            .filter(|c| c.matched)
            .flat_map(|c| c.condition.iter().chain(&c.values));
        if changed.into_iter().any(|expr| aggregate(expr).is_some()) {
            return fail(
                "000979",
                "[PSEUDOCOLUMN(VOL_ID)] is not a valid group by expression".to_string(),
            );
        }
        Ok(())
    }

    /// The compiled statement, with `clauses`.
    fn compile(mut self, mut clauses: Vec<Clause>, sql: &str) -> SfResult<Compiled> {
        let kind = self.statement;
        let statement = kind.name();
        let (name, target) = dml::target(&self.table, statement)?;
        name_locations(&mut self.sources);
        let mut names = vec![target.clone()];
        source_names(&self.sources, &mut names);
        // They are written into the template's text.
        if let Some(odd) = names
            .iter()
            .find(|q| !matches!(q.quote_style, None | Some('"')))
        {
            return Err(SfError::not_supported(format!(
                "{statement} with the alias {odd}"
            )));
        }
        dml_errors::distinct_aliases(&names)?;
        self.check_own_names(&clauses)?;
        self.check_aggregates(&clauses)?;
        self.check_windows(&clauses, &target)?;
        // The target's only alias is the one the template gives it.
        let mut shorten = Shorten(unaliased(&self.table.relation).into_iter().collect(), 0);
        if self.statement == MergeStatement::Merge {
            shorten.0.extend(unaliased(self.source()?));
        }
        let expressions = self.on.iter_mut().chain(
            clauses
                .iter_mut()
                .flat_map(|c| c.condition.iter_mut().chain(&mut c.values)),
        );
        for expr in expressions {
            let _ = VisitMut::visit(expr, &mut shorten);
        }
        let locations = names_of_locations(&self.sources);
        let values = clauses.iter().flat_map(|c| &c.values).enumerate();
        let constants = values
            .filter(|(_, value)| is_constant(value) || reads_location(value, &locations))
            .map(|(place, _)| place)
            .collect();
        let mut condition_sequences = Vec::new();
        for condition in clauses.iter().filter_map(|c| c.condition.as_ref()) {
            condition_sequences.extend(crate::sequence::candidates(condition));
        }
        if kind == MergeStatement::Merge && is_location(self.source()?) {
            if clauses.iter().any(|c| c.by_name) {
                return Err(SfError::not_supported(
                    "MERGE ... ALL BY NAME with a staged location as its source",
                ));
            }
            let alias = source_qualifier(self.source()?)?;
            let subquery = as_subquery(self.source()?, &alias)?;
            self.sources = vec![TableWithJoins {
                relation: subquery,
                joins: Vec::new(),
            }];
        }
        let mut by_name = None;
        let query = if self.statement != MergeStatement::Merge {
            let values = clauses.iter().flat_map(|c| c.values.clone()).collect();
            changed(&target, &self.sources, self.on, values)?
        } else if clauses.iter().any(|c| c.by_name) {
            let mut query = template(&format!("SELECT * FROM {SOURCES}"))?;
            let _ = VisitMut::visit(
                &mut query,
                &mut Tables {
                    name: SOURCES,
                    tables: || self.sources.clone(),
                },
            );
            by_name = Some(Box::new(ByName {
                parts: self,
                clauses: clauses.clone(),
                sql: sql.to_string(),
            }));
            query
        } else {
            let using = source_qualifier(self.source()?)?;
            let (source, added) = with_alias(self.source()?, &using);
            let on = self.on.ok_or_else(broken)?;
            check_repeated(&clauses, &on, &source, &using)?;
            merged(&target, &using, &source, &on, &clauses, added)?
        };
        Ok(Compiled::Merge(Box::new(Merge {
            statement: kind,
            table: name,
            clauses: clauses.into_iter().map(|c| c.action).collect(),
            condition_sequences,
            source: SqlQuery::new(query, sql).with_short_names(&shorten.0),
            constants,
            by_name,
        })))
    }
}

/// `MERGE INTO t USING s ON … WHEN …`.
pub(crate) fn merge(mut statement: Statement, sql: &str) -> SfResult<Compiled> {
    number_placeholders(&mut statement);
    let Statement::Merge(ParsedMerge {
        merge_token: _,
        optimizer_hints,
        into,
        table,
        source,
        on,
        clauses: parsed,
        output,
    }) = statement
    else {
        return Err(SfError::internal("not a MERGE"));
    };
    if !into {
        return Err(Tokens::of(sql).unexpected(&[1]));
    }
    if output.is_some() || !optimizer_hints.is_empty() {
        return Err(SfError::not_supported(
            "MERGE with anything but INTO, USING, ON and WHEN clauses",
        ));
    }
    let source = crate::getnextval::as_subquery(&source)?.unwrap_or(source);
    let mut sources = vec![TableWithJoins {
        relation: source,
        joins: Vec::new(),
    }];
    name_locations(&mut sources);
    source_qualifier(&sources[0].relation)?;
    let parts = Parts {
        statement: MergeStatement::Merge,
        table: TableWithJoins {
            relation: table,
            joins: Vec::new(),
        },
        sources,
        on: Some(*on),
    };
    let clauses = clauses(parsed, &parts.target()?, sql)?;
    parts.compile(clauses, sql)
}

/// `UPDATE t SET … [FROM s, …] [WHERE …]`.
pub(crate) fn update_table(
    table: TableWithJoins,
    assignments: Vec<Assignment>,
    mut sources: Vec<TableWithJoins>,
    on: Option<Expr>,
    sql: &str,
) -> SfResult<Compiled> {
    crate::getnextval::from(&mut sources);
    let parts = Parts {
        statement: MergeStatement::Update,
        table,
        sources,
        on,
    };
    let (action, values) = set(assignments, &parts.target()?, sql)?;
    let clause = Clause {
        matched: true,
        condition: None,
        action,
        values,
        by_name: false,
    };
    parts.compile(vec![clause], sql)
}

/// `DELETE FROM t [USING s, …] [WHERE …]`.
pub(crate) fn delete_from(
    table: TableWithJoins,
    mut sources: Vec<TableWithJoins>,
    on: Option<Expr>,
    sql: &str,
) -> SfResult<Compiled> {
    crate::getnextval::from(&mut sources);
    let parts = Parts {
        statement: MergeStatement::Delete,
        table,
        sources,
        on,
    };
    let clause = Clause {
        matched: true,
        condition: None,
        action: MergeClause::Delete,
        values: Vec::new(),
        by_name: false,
    };
    parts.compile(vec![clause], sql)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::compile;

    fn merge(sql: &str) -> Merge {
        match compile(sql).unwrap() {
            Compiled::Merge(merge) => *merge,
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn rendered(sql: &str) -> String {
        merge(sql).source.render(&|name| name.clone())
    }

    #[test]
    fn the_source_joins_both_tables_and_names_the_clause_of_each_row() {
        let merge = merge(
            "merge into raw.t using src s on t.id = s.id \
             when matched and s.gone then delete \
             when matched then update set v = s.v, \"n\" = t.\"n\" + 1 \
             when not matched and s.id > 0 then insert (id, v) values (s.id, default)",
        );
        assert_eq!(merge.table, ObjName(vec!["RAW".into(), "T".into()]));
        assert_eq!(
            merge.clauses,
            [
                MergeClause::Delete,
                MergeClause::Update {
                    columns: vec!["V".into(), "n".into()],
                    given: vec![true, true]
                },
                MergeClause::Insert {
                    columns: vec!["ID".into(), "V".into()],
                    given: vec![true, false]
                }
            ]
        );
        assert_eq!(
            merge.source.tables(),
            [ObjName(vec![TARGET.into()]), ObjName(vec!["SRC".into()])]
        );
        let update = concat!(
            r#"snowmock_case(CASE WHEN "S"."__SNOWMOCK_SOURCE" THEN "#,
            r#"snowmock_case(CASE WHEN ("S"."GONE") THEN 0 WHEN true THEN 1 END) END)"#
        );
        let insert = concat!(
            r#"snowmock_case(CASE WHEN "S"."__SNOWMOCK_MATCH" IS NULL THEN "#,
            r#"snowmock_case(CASE WHEN ("S"."ID" > 0) THEN 2 END) END)"#
        );
        assert_eq!(
            merge.source.render(&|name| name.clone()),
            format!(
                concat!(
                    r#"SELECT "T".*, "S"."__SNOWMOCK_SOURCE" AS "__SNOWMOCK_SOURCE", "#,
                    r#"snowmock_case(CASE WHEN "T"."__SNOWMOCK_ROW" IS NULL THEN "S"."__SNOWMOCK_INSERT" ELSE {update} END) AS "__SNOWMOCK_CLAUSE", "#,
                    r#"snowmock_case(CASE WHEN {update} = 1 THEN ("S"."V") END) AS "__SNOWMOCK_SET_0", "#,
                    r#"snowmock_case(CASE WHEN {update} = 1 THEN ("T"."n" + 1) END) AS "__SNOWMOCK_SET_1", "#,
                    r#""S"."__SNOWMOCK_SET_2" AS "__SNOWMOCK_SET_2" "#,
                    r#"FROM "__SNOWMOCK_TARGET" AS "T" "#,
                    r#"FULL JOIN (SELECT *, {insert} AS "__SNOWMOCK_INSERT", "#,
                    r#"snowmock_case(CASE WHEN {insert} = 2 THEN ("S"."ID") END) AS "__SNOWMOCK_SET_2" "#,
                    r#"FROM (SELECT "S".*, true AS "__SNOWMOCK_SOURCE", "T"."__SNOWMOCK_ROW" AS "__SNOWMOCK_MATCH" "#,
                    r#"FROM "SRC" "S" LEFT JOIN "__SNOWMOCK_TARGET" AS "T" ON ("T"."ID" = "S"."ID")) AS "S") AS "S" "#,
                    r#"ON "T"."__SNOWMOCK_ROW" = "S"."__SNOWMOCK_MATCH""#
                ),
                update = update,
                insert = insert
            )
        );
    }

    #[test]
    fn aliases_name_the_two_sides() {
        // Without a WHEN NOT MATCHED clause only the matches are needed.
        let sql = rendered(
            "merge into t x using (select 1 id) on x.id = id when matched then update set x.id = 2",
        );
        assert!(
            sql.ends_with(concat!(
                r#"FROM (SELECT snowmock_digits(1, 1) AS "ID") AS "__SNOWMOCK_USING", "__SNOWMOCK_TARGET" AS "X" "#,
                r#"WHERE ("X"."ID" = "ID")) AS "__SNOWMOCK_USING") AS "__SNOWMOCK_USING" "#,
                r#"ON "X"."__SNOWMOCK_ROW" = "__SNOWMOCK_USING"."__SNOWMOCK_MATCH""#
            )),
            "{sql}"
        );
        assert_eq!(
            compile("merge into t using s on t.a = s.a when matched then update set s.a = 1")
                .unwrap_err()
                .code,
            "000904"
        );
    }

    #[test]
    fn a_subquery_in_on_is_a_filter() {
        let sql = rendered(
            "merge into t using s on t.a = s.a and t.a in (select a from u) \
             when not matched then insert values (s.a)",
        );
        let on = r#"("T"."A" = "S"."A" AND "T"."A" IN (SELECT "A" AS "A" FROM "U"))"#;
        assert!(
            sql.contains(&format!(
                concat!(
                    r#"WHERE {on} UNION ALL SELECT "S".*, true AS "TRUE", NULL AS "NULL" FROM "S" AS "S" "#,
                    r#"WHERE NOT EXISTS (SELECT snowmock_digits(1, 1) AS "1" FROM "__SNOWMOCK_TARGET" AS "T" WHERE {on})"#
                ),
                on = on
            )),
            "{sql}"
        );
    }

    #[test]
    fn the_conditions_of_a_clause_guard_those_after_them() {
        let sql = rendered(
            "merge into t using s on t.a = s.a \
             when matched and s.k = 'n' and (s.v::int = 1 or s.v::int = 2) then delete",
        );
        assert!(
            sql.contains(r#"WHEN snowmock_case(CASE WHEN ("S"."K" = 'n') THEN ("#),
            "{sql}"
        );
    }

    #[test]
    fn by_name_pairs_the_columns_when_they_are_known() {
        let by_name = |sql: &str| merge(sql).by_name.unwrap();
        let names =
            |names: &[&str]| -> Vec<String> { names.iter().map(ToString::to_string).collect() };
        // A comment before the statement, as dbt sends it.
        let both = by_name(
            "/* {\"app\": \"dbt\"} */\nMerge into t using s on t.a = s.a\n\
             when matched then update all by  name when not matched then\n insert ALL by name",
        );
        let merge = both
            .with_columns(&names(&["A", "b"]), &names(&["b", "A"]))
            .unwrap();
        let (columns, given) = (names(&["A", "b"]), vec![true, true]);
        assert_eq!(
            merge.clauses,
            [
                MergeClause::Update {
                    columns: columns.clone(),
                    given: given.clone()
                },
                MergeClause::Insert { columns, given }
            ]
        );
        assert!(merge.by_name.is_none());
        let sql = merge.source.render(&|name| name.clone());
        assert!(
            sql.contains(r#"THEN ("S"."b") END) AS "__SNOWMOCK_SET_1""#),
            "{sql}"
        );
        let code = |source: &[&str]| {
            both.with_columns(&names(&["A", "b"]), &names(source))
                .unwrap_err()
                .code
        };
        assert_eq!(code(&["A"]), "002032");
        assert_eq!(code(&["A", "B"]), "002033");
    }

    #[test]
    fn placeholders_keep_the_positions_of_the_statement() {
        let sql = "merge into t using (select ? id, ? v) s on t.id = s.id and t.k = ? \
                   when matched and s.v <> ? then update set v = ? \
                   when not matched then insert (id, v) values (s.id, ?)";
        assert_eq!(crate::bind_count(sql), 6);
        let bound = merge(sql)
            .source
            .bind(&|position, _| Ok(crate::BindLiteral::Number((position * 11).to_string())))
            .unwrap()
            .render(&|name| name.clone());
        for part in [
            r#"SELECT 11 AS "ID", 22 AS "V""#,
            r#""T"."K" = 33"#,
            r#"WHEN ("S"."V" <> 44) THEN 0"#,
            r#"= 0 THEN (55) END) AS "__SNOWMOCK_SET_0""#,
            r#"= 1 THEN (66) END) AS "__SNOWMOCK_SET_2" FROM"#,
        ] {
            assert!(bound.contains(part), "{part}: {bound}");
        }
        assert!(!bound.contains("77"), "{bound}");
        // `:n` names a position and doesn't move `?` on.
        let sql = "merge into t using s on t.k = :2 when matched then update set v = ?, w = :2";
        assert_eq!(crate::bind_count(sql), 2);
        let bound = merge(sql)
            .source
            .bind(&|position, _| Ok(crate::BindLiteral::Number((position * 11).to_string())))
            .unwrap()
            .render(&|name| name.clone());
        for part in [r#""T"."K" = 22"#, "THEN (11) END", "THEN (22) END"] {
            assert!(bound.contains(part), "{part}: {bound}");
        }
    }

    #[test]
    fn forms_that_snowmock_cannot_run_as_snowflake_are_refused() {
        for (sql, what) in [
            (
                "merge into t using s on t.a = s.a when not matched then do nothing",
                "DO NOTHING",
            ),
            (
                "merge into t using s on t.a = s.a when matched then update set a = rank() over (order by s.a)",
                "window function",
            ),
            (
                "merge into t using s on t.a = s.a when not matched by source then delete",
                "BY SOURCE",
            ),
            (
                "merge into t using s on t.a = s.a when matched then update all by name, a = 1",
                "more assignments",
            ),
            (
                "merge into t using s on t.a = s.a when matched and random() > 0 then delete",
                "a random value",
            ),
            (
                "merge into t using (select a from s order by random() limit 1) s \
                 on t.a = s.a and t.a in (select a from u) when not matched then insert values (1)",
                "a random value",
            ),
            (
                "merge into t using s on t.a = s.a and exists (select 1 from u where u.a = s.a) \
                 when not matched then insert values (1)",
                "depends on the source",
            ),
            (
                "merge into t using s on t.a = s.a and s.a > all (select a from u) \
                 when not matched then insert values (1)",
                "depends on the source",
            ),
            (
                "merge into t using s on t.a = s.a and s.a in (select a from u) \
                 when not matched then insert values (1)",
                "depends on the source",
            ),
            (
                "merge into t using table(f(1)) on t.a = 1 when matched then delete",
                "neither a table",
            ),
        ] {
            let error = compile(sql).unwrap_err();
            assert_eq!(error.code, "SNOWMOCK-0001", "{sql}: {}", error.message);
            assert!(error.message.contains(what), "{sql}: {}", error.message);
        }
    }

    #[test]
    fn statements_that_snowflake_refuses_have_its_errors() {
        // Their messages are in `crates/service/tests/recorded/`.
        for (sql, code) in [
            (
                "merge t using s on t.a = s.a when matched then delete",
                "001003",
            ),
            ("merge into t using s on t.a = s.a", "001003"),
            (
                "merge into t using s on t.a = s.a when matched then update set (a, b) = (1, 2)",
                "001003",
            ),
            (
                "merge into t using s on t.a = s.a when matched then delete when matched then delete",
                "002045",
            ),
            (
                "merge into t using s on t.a = s.a when not matched then insert values (1) \
                 when not matched and s.a = 1 then insert values (2)",
                "002045",
            ),
            (
                "merge into t using s on t.a = s.a when matched and case when s.a = 1 then true end \
                 then insert values (1)",
                "002047",
            ),
            (
                "merge into t using s on t.a = s.a when not matched then delete",
                "002048",
            ),
            (
                "merge into t using s on t.a = s.a when not matched and row_number() over (order by s.a) = 1 \
                 then insert (a) values (s.a)",
                "002063",
            ),
            (
                "merge into t using t on t.a = t.a when matched then delete",
                "002027",
            ),
            (
                "merge into t using (s join u on s.a = u.a) on t.a = s.a when matched then delete",
                "000989",
            ),
        ] {
            let error = compile(sql).unwrap_err();
            assert_eq!(error.code, code, "{sql}: {}", error.message);
        }
    }
}
