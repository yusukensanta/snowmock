//! `TABLE(GETNEXTVAL(<sequence>))` in a `FROM` clause (#561).
//!
//! It has a column `NEXTVAL` with one value for each row of what stands to its
//! left, the same wherever the row is read. When it stands first, Snowflake
//! puts a row with a column `COLUMN1` before it, which gets the one value
//! (both recorded 2026-12-26). So it becomes a lateral subquery around
//! [`PER_ROW`], which the engine turns into a column of what is left of it
//! (`snowmock-exec`, `per_row.rs`).

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JoinConstraint, JoinOperator,
    Query, Select, SelectItem, SetExpr, Statement, TableFactor, TableWithJoins,
    UpdateTableFromKind, Visit, VisitMut, Visitor,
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

impl Check {
    fn tables(tables: &TableWithJoins, after_comma: bool) -> ControlFlow<SfError> {
        let refuse = |what: &str| ControlFlow::Break(SfError::not_supported(what.to_string()));
        // A comma binds looser than a join, so the engine would give the
        // function a value for each row of its own side only, not for the rows
        // before the comma.
        if after_comma && !tables.joins.is_empty() && calls(tables) {
            return refuse("a join with TABLE(GETNEXTVAL(…)) behind a comma or in brackets");
        }
        for join in &tables.joins {
            if call_of(&join.relation).is_none() {
                continue;
            }
            let inner = matches!(
                join.join_operator,
                JoinOperator::Join(_) | JoinOperator::Inner(_) | JoinOperator::CrossJoin(_)
            );
            let plain_left = matches!(
                join.join_operator,
                JoinOperator::Left(JoinConstraint::None)
                    | JoinOperator::LeftOuter(JoinConstraint::None)
            );
            if !inner && !plain_left {
                return refuse("an outer join with TABLE(GETNEXTVAL(…))");
            }
        }
        ControlFlow::Continue(())
    }
}

/// Whether the function is one of `tables` itself, not only in a subquery.
fn calls(tables: &TableWithJoins) -> bool {
    let is = |factor: &TableFactor| call_of(factor).is_some();
    is(&tables.relation) || tables.joins.iter().any(|join| is(&join.relation))
}

/// Whether `node` has the function anywhere.
fn has_call(node: &impl Visit) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            match call_of(factor) {
                Some(_) => ControlFlow::Break(()),
                None => ControlFlow::Continue(()),
            }
        }
    }
    node.visit(&mut Find).is_break()
}

/// Whether a `WITH` query of `query` is read twice while one of them has the
/// function: the engine runs such a query for each place, which gives other
/// values, where Snowflake runs it once (recorded 2026-12-26).
fn shares_a_query(query: &Query) -> bool {
    let Some(with) = &query.with else {
        return false;
    };
    if !with.cte_tables.iter().any(|cte| has_call(&*cte.query)) {
        return false;
    }
    let mut reads = vec![0_usize; with.cte_tables.len()];
    let _ = sqlparser::ast::visit_relations(query, |name| {
        let name = name.to_string();
        for (cte, count) in with.cte_tables.iter().zip(&mut reads) {
            *count += usize::from(cte.alias.name.value.eq_ignore_ascii_case(&name));
        }
        ControlFlow::<()>::Continue(())
    });
    reads.iter().any(|&count| count > 1)
}

impl Visitor for Check {
    type Break = SfError;

    /// The sources of a `DELETE`, an `UPDATE` or a `MERGE` stand behind the
    /// changed table, where the function would not have a value for each row.
    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<SfError> {
        let found = match statement {
            Statement::Update(update) => update.from.as_ref().is_some_and(|from| {
                let (UpdateTableFromKind::BeforeSet(tables)
                | UpdateTableFromKind::AfterSet(tables)) = from;
                tables.iter().any(calls)
            }),
            Statement::Delete(delete) => delete.using.iter().flatten().any(calls),
            Statement::Merge(merge) => call_of(&merge.source).is_some(),
            _ => false,
        };
        if found {
            return ControlFlow::Break(SfError::not_supported(
                "TABLE(GETNEXTVAL(…)) as a source of UPDATE, DELETE or MERGE",
            ));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<SfError> {
        if shares_a_query(query) {
            return ControlFlow::Break(SfError::not_supported(
                "TABLE(GETNEXTVAL(…)) in a WITH query of which one is read twice",
            ));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<SfError> {
        for (i, tables) in select.from.iter().enumerate() {
            Self::tables(tables, i > 0)?;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<SfError> {
        if let TableFactor::NestedJoin {
            table_with_joins, ..
        } = factor
        {
            // Behind brackets it is as after a comma.
            Self::tables(table_with_joins, true)?;
        }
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

/// Puts the row of `COLUMN1` before a `FROM` that begins with the function,
/// and writes a `LEFT JOIN` of it without a condition as the `CROSS JOIN` that
/// it is (recorded).
pub(crate) fn from(tables: &mut Vec<TableWithJoins>) {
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
    let _ = sqlparser::ast::visit_expressions_mut(node, |e| {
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
    let _ = sqlparser::ast::visit_expressions(node, |e| {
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
