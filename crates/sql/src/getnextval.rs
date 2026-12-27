//! `TABLE(GETNEXTVAL(<sequence>))` in a `FROM` clause (#561).
//!
//! It has a column `NEXTVAL` with one value for each row of what stands to its
//! left, the same wherever the row is read. When it stands first, Snowflake
//! puts a row with a column `COLUMN1` before it, which gets the one value
//! (both recorded 2026-12-26). So it becomes a lateral subquery around
//! [`PER_ROW`], which the engine turns into a column of what is left of it
//! (`snowmock-exec`, `per_row.rs`).

use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, Join, JoinConstraint,
    JoinOperator, MergeClauseKind, Select, SelectItem, SetExpr, Statement, TableFactor,
    TableWithJoins, UpdateTableFromKind, Visitor,
};
use sqlparser::tokenizer::Location;

use crate::names::ObjName;
use crate::query::{call, canon_ident};
use crate::sequence::{self, SequenceName};

/// The engine function that marks the value of a `GETNEXTVAL` of a `FROM`.
pub const PER_ROW: &str = "snowmock_per_row";

/// The name of the row that stands before one that comes first.
const ONE: &str = "__SNOWMOCK_ONE";

/// The arguments of `factor` and the place of its name, if it calls
/// `GETNEXTVAL`.
fn call_of(factor: &TableFactor) -> Option<(&[FunctionArg], Location)> {
    let (name, args) = match factor {
        TableFactor::Function { name, args, .. } => (name, args.as_slice()),
        TableFactor::Table {
            name,
            args: Some(args),
            ..
        } => (name, args.args.as_slice()),
        TableFactor::TableFunction {
            expr: Expr::Function(f),
            ..
        } => match &f.args {
            FunctionArguments::List(list) => (&f.name, list.args.as_slice()),
            _ => return None,
        },
        _ => return None,
    };
    let [part] = name.0.as_slice() else {
        return None;
    };
    let ident = part.as_ident()?;
    let is = ident.quote_style.is_none() && ident.value.eq_ignore_ascii_case("GETNEXTVAL");
    is.then_some((args, ident.span.start))
}

/// The parts of the sequence's name, if `args` are one.
fn name_of(args: &[FunctionArg]) -> Option<Vec<Ident>> {
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))] = args else {
        return None;
    };
    match arg {
        Expr::Identifier(one) => Some(vec![one.clone()]),
        Expr::CompoundIdentifier(parts) if parts.len() <= 3 => Some(parts.clone()),
        _ => None,
    }
}

/// Fails for a call that can't be run.
///
/// # Errors
/// `000909` for another number of arguments than one, `SNOWMOCK-0001` for one
/// that is no name and for the joins that snowmock can't give a value per row.
pub(crate) fn check(statement: &impl Visit) -> SfResult<()> {
    match Visit::visit(statement, &mut Check) {
        ControlFlow::Break(e) => Err(e),
        ControlFlow::Continue(()) => Ok(()),
    }
}

struct Check;

const APART: &str = "a join with TABLE(GETNEXTVAL(…)) behind a comma or in brackets";

impl Check {
    /// The tables of a `FROM`, or of the `FROM` of an `UPDATE` or the `USING`
    /// of a `DELETE`.
    fn from(from: &[TableWithJoins]) -> ControlFlow<SfError> {
        if apart(from) {
            return match one_chain(from) {
                Some(chain) => Self::tables(&chain),
                None => refuse(APART),
            };
        }
        for tables in from {
            Self::tables(tables)?;
        }
        ControlFlow::Continue(())
    }

    fn tables(tables: &TableWithJoins) -> ControlFlow<SfError> {
        for join in &tables.joins {
            if call_of(&join.relation).is_some() && !is_inner(join) && !is_plain_left(join) {
                return refuse("an outer join with TABLE(GETNEXTVAL(…))");
            }
        }
        ControlFlow::Continue(())
    }
}

fn refuse(what: &str) -> ControlFlow<SfError> {
    ControlFlow::Break(SfError::not_supported(what.to_string()))
}

fn is_inner(join: &Join) -> bool {
    matches!(
        join.join_operator,
        JoinOperator::Join(_) | JoinOperator::Inner(_) | JoinOperator::CrossJoin(_)
    )
}

fn is_plain_left(join: &Join) -> bool {
    matches!(
        join.join_operator,
        JoinOperator::Left(JoinConstraint::None) | JoinOperator::LeftOuter(JoinConstraint::None)
    )
}

/// The tables that brackets around `factor` hold, if it is such.
fn bracketed(factor: &TableFactor) -> Option<&TableWithJoins> {
    match factor {
        TableFactor::NestedJoin {
            table_with_joins,
            alias: None,
        } => Some(table_with_joins),
        _ => None,
    }
}

/// Whether the function is in brackets, or behind a comma with a join, where the
/// engine would give it a value for each row of its own side only.
fn apart(from: &[TableWithJoins]) -> bool {
    fn in_brackets(tables: &TableWithJoins) -> bool {
        let factors =
            std::iter::once(&tables.relation).chain(tables.joins.iter().map(|join| &join.relation));
        factors.into_iter().any(|factor| match factor {
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => calls(table_with_joins) || in_brackets(table_with_joins),
            _ => false,
        })
    }
    from.iter().enumerate().any(|(i, tables)| {
        in_brackets(tables) || (i > 0 && !tables.joins.is_empty() && calls(tables))
    })
}

/// Whether `factor` is brackets that hold the function.
fn holds(factor: &TableFactor) -> bool {
    matches!(factor, TableFactor::NestedJoin { table_with_joins, .. }
        if calls(table_with_joins)
            || holds(&table_with_joins.relation)
            || table_with_joins.joins.iter().any(|join| holds(&join.relation)))
}

/// Whether `join` is a `NATURAL` one or has `USING`.
fn by_name(join: &Join) -> bool {
    matches!(
        &join.join_operator,
        JoinOperator::Join(JoinConstraint::Using(_) | JoinConstraint::Natural)
            | JoinOperator::Inner(JoinConstraint::Using(_) | JoinConstraint::Natural)
            | JoinOperator::CrossJoin(JoinConstraint::Using(_) | JoinConstraint::Natural)
    )
}

/// The tables of a `FROM` as one chain of joins, which Snowflake reads from left
/// to right: a comma and brackets change no rows of inner joins, and each row of
/// what stands before the function has a value of its own (recorded 2026-12-26).
/// `None` if a join isn't inner, brackets have a condition on them or an alias, or
/// the function stands first in brackets, which isn't recorded.
fn one_chain(from: &[TableWithJoins]) -> Option<TableWithJoins> {
    fn push(factor: &TableFactor, joins: &mut Vec<Join>, join: &Join) -> Option<()> {
        match bracketed(factor) {
            // Brackets with a condition on them stay a table of their own.
            Some(inner) if matches!(join.join_operator, JoinOperator::CrossJoin(_)) => {
                if call_of(&inner.relation).is_some() {
                    return None;
                }
                push(&inner.relation, joins, join)?;
                append(&inner.joins, joins)
            }
            Some(_) => None,
            // Brackets with an alias stay a table, which must not hold the function.
            None if holds(factor) => None,
            None => {
                joins.push(Join {
                    relation: factor.clone(),
                    ..join.clone()
                });
                Some(())
            }
        }
    }
    fn append(more: &[Join], joins: &mut Vec<Join>) -> Option<()> {
        for join in more {
            if !(is_inner(join) || is_plain_left(join) && call_of(&join.relation).is_some()) {
                return None;
            }
            // As one chain, these would look for their columns in the tables
            // before the comma too.
            if by_name(join) {
                return None;
            }
            push(&join.relation, joins, join)?;
        }
        Some(())
    }
    let (first, rest) = from.split_first()?;
    let mut relation = &first.relation;
    let mut joins = Vec::new();
    // Brackets that begin the chain.
    while let Some(inner) = bracketed(relation) {
        if call_of(&inner.relation).is_some() {
            return None;
        }
        let mut tail = Vec::new();
        append(&inner.joins, &mut tail)?;
        tail.append(&mut joins);
        joins = tail;
        relation = &inner.relation;
    }
    if bracketed(relation).is_none() && holds(relation) {
        return None;
    }
    append(&first.joins, &mut joins)?;
    for tables in rest {
        push(
            &tables.relation,
            &mut joins,
            &cross(tables.relation.clone()),
        )?;
        append(&tables.joins, &mut joins)?;
    }
    Some(TableWithJoins {
        relation: relation.clone(),
        joins,
    })
}

/// Whether the function is one of `tables` itself, not only in a subquery.
fn calls(tables: &TableWithJoins) -> bool {
    let is = |factor: &TableFactor| call_of(factor).is_some();
    is(&tables.relation) || tables.joins.iter().any(|join| is(&join.relation))
}

impl Visitor for Check {
    type Break = SfError;

    /// With a `WHEN NOT MATCHED` clause a `MERGE` can read its source twice, and each
    /// reading would take values of its own. Snowflake can't read the columns of
    /// such a source there (`000904`, recorded 2026-12-27).
    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<SfError> {
        match statement {
            Statement::Merge(merge)
                if call_of(&merge.source).is_some()
                    && merge
                        .clauses
                        .iter()
                        .any(|c| c.clause_kind != MergeClauseKind::Matched) =>
            {
                refuse("TABLE(GETNEXTVAL(…)) as a source of a MERGE with WHEN NOT MATCHED")
            }
            Statement::Update(update) => match &update.from {
                Some(
                    UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                ) => Self::from(from),
                None => ControlFlow::Continue(()),
            },
            Statement::Delete(delete) => Self::from(delete.using.as_deref().unwrap_or_default()),
            _ => ControlFlow::Continue(()),
        }
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<SfError> {
        Self::from(&select.from)
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<SfError> {
        let Some((args, at)) = call_of(factor) else {
            return ControlFlow::Continue(());
        };
        if args.len() != 1 {
            return ControlFlow::Break(SfError::new(
                "000909",
                "22023",
                format!(
                    "SQL compilation error: error line {} at position {}\ninvalid number of \
                     arguments for [GETNEXTVAL], expected 1, got {}",
                    at.line,
                    at.column.saturating_sub(1),
                    args.len()
                ),
            ));
        }
        if name_of(args).is_none() {
            return ControlFlow::Break(SfError::not_supported(
                "GETNEXTVAL of something else than the name of a sequence",
            ));
        }
        ControlFlow::Continue(())
    }
}

fn cross(relation: TableFactor) -> Join {
    Join {
        relation,
        global: false,
        join_operator: JoinOperator::CrossJoin(JoinConstraint::None),
    }
}

/// Whether the function is one of `tables`.
pub(crate) fn among(tables: &[TableWithJoins]) -> bool {
    tables.iter().any(|tables| {
        calls(tables) || holds(&tables.relation) || tables.joins.iter().any(|j| holds(&j.relation))
    })
}

/// `factor` as `(SELECT * FROM factor)` under its name, if it is the function: what a
/// `MERGE` can have as its source.
pub(crate) fn as_subquery(factor: &TableFactor) -> SfResult<Option<TableFactor>> {
    if call_of(factor).is_none() {
        return Ok(None);
    }
    let alias = match factor {
        TableFactor::Table { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::TableFunction { alias, .. } => alias.clone(),
        _ => None,
    };
    let text = format!("SELECT * FROM (SELECT * FROM {factor}) AS getnextval");
    let Some(Statement::Query(query)) = crate::limits::parse(&text)?.pop() else {
        return Err(SfError::internal("the subquery of a GETNEXTVAL"));
    };
    let SetExpr::Select(mut select) = *query.body else {
        return Err(SfError::internal("the subquery of a GETNEXTVAL"));
    };
    let Some(mut subquery) = select.from.pop().map(|from| from.relation) else {
        return Err(SfError::internal("the subquery of a GETNEXTVAL"));
    };
    if let TableFactor::Derived { alias: of, .. } = &mut subquery
        && let Some(mut alias) = alias
    {
        // A list of column names stays with the function inside.
        alias.columns.clear();
        *of = Some(alias);
    }
    Ok(Some(subquery))
}

/// Puts the row of `COLUMN1` before a `FROM` that begins with the function,
/// and writes a `LEFT JOIN` of it without a condition as the `CROSS JOIN` that
/// it is (recorded).
pub(crate) fn from(tables: &mut Vec<TableWithJoins>) {
    if apart(tables)
        && let Some(chain) = one_chain(tables)
    {
        *tables = vec![chain];
    }
    for tables in tables.iter_mut() {
        for join in &mut tables.joins {
            if matches!(
                join.join_operator,
                JoinOperator::Left(JoinConstraint::None)
                    | JoinOperator::LeftOuter(JoinConstraint::None)
            ) && call_of(&join.relation).is_some()
            {
                join.join_operator = JoinOperator::CrossJoin(JoinConstraint::None);
            }
        }
    }
    if tables
        .first()
        .is_none_or(|t| call_of(&t.relation).is_none())
    {
        return;
    }
    if let Some(one) = derived(&format!("(SELECT NULL AS \"COLUMN1\") AS \"{ONE}\""), false) {
        tables.insert(
            0,
            TableWithJoins {
                relation: one,
                joins: Vec::new(),
            },
        );
    }
}

/// The table factor that `text` is, a subquery.
fn derived(text: &str, lateral: bool) -> Option<TableFactor> {
    let lateral_word = if lateral { "LATERAL " } else { "" };
    let statements = crate::limits::parse(&format!("SELECT * FROM {lateral_word}{text}")).ok()?;
    let [sqlparser::ast::Statement::Query(query)] = statements.as_slice() else {
        return None;
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    select.from.first().map(|t| t.relation.clone())
}

/// Writes a call as the lateral subquery that the engine knows it by.
pub(crate) fn factor(factor: &mut TableFactor) {
    let Some(mut name) = call_of(factor).and_then(|(args, _)| name_of(args)) else {
        return;
    };
    let alias = match factor {
        TableFactor::Function { alias, .. }
        | TableFactor::Table { alias, .. }
        | TableFactor::TableFunction { alias, .. } => alias.take(),
        _ => return,
    };
    let Some(mut rewritten) = derived("(SELECT 0 AS \"NEXTVAL\")", true) else {
        return;
    };
    if let TableFactor::Derived {
        subquery,
        alias: own,
        ..
    } = &mut rewritten
    {
        *own = alias;
        name.push(Ident::new("NEXTVAL"));
        let value = call(PER_ROW, vec![Expr::CompoundIdentifier(name)]);
        if let SetExpr::Select(select) = subquery.body.as_mut()
            && let Some(SelectItem::ExprWithAlias { expr, .. }) = select.projection.first_mut()
        {
            *expr = value;
        }
    }
    *factor = rewritten;
}

/// Replaces the name in each call of [`PER_ROW`] for which `resolve` gives a
/// sequence by the engine's call for it. This is apart from the other
/// `<name>.NEXTVAL`, which can be a column: of the function itself, too.
pub(crate) fn replace<T: VisitMut>(
    node: &mut T,
    resolve: &dyn Fn(&ObjName) -> Option<SequenceName>,
) {
    let _ = crate::walk::visit_expressions_mut(node, |e| {
        if let Expr::Function(f) = e
            && f.name.to_string() == PER_ROW
        {
            sequence::replace(f, resolve);
        }
        ControlFlow::<()>::Continue(())
    });
}

/// The sequences that the calls of [`PER_ROW`] in `node` read, each with the
/// place of its name.
pub(crate) fn required<T: Visit>(node: &T) -> Vec<(ObjName, Location)> {
    let mut found = Vec::new();
    let _ = crate::walk::visit_expressions(node, |e| {
        if let Expr::Function(f) = e
            && f.name.to_string() == PER_ROW
            && let FunctionArguments::List(list) = &f.args
            && let [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::CompoundIdentifier(parts)))] =
                list.args.as_slice()
            && let Some((_, name)) = parts.split_last()
            && let Some(first) = name.first()
        {
            let mut parts = name.to_vec();
            parts.iter_mut().for_each(canon_ident);
            let name = ObjName(parts.into_iter().map(|id| id.value).collect());
            found.push((name, first.span.start));
        }
        ControlFlow::<()>::Continue(())
    });
    found
}
