//! A `*` as the argument of a function: `OBJECT_CONSTRUCT(*)`, `HASH(t.*)`.
//!
//! It stands for the columns that a `*` in the select list would show. It is
//! allowed there, in a `GROUP BY` and in the values and the `WHEN` conditions of
//! a statement that changes rows, and nowhere else (recorded 2026-12-26).
//! `COUNT(*)` isn't one of these: it counts rows.

use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, FromTable, Function, FunctionArg, FunctionArgExpr, FunctionArguments, JoinConstraint,
    JoinOperator, ObjectName, OrderBy, OrderByKind, Query, Select, SelectItem, Statement,
    TableFactor, TableWithJoins, UpdateTableFromKind, Visitor, VisitorMut,
    WildcardAdditionalOptions,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

/// Writes `{*}`, `{t.*}` and `{* EXCLUDE ...}` as `OBJECT_CONSTRUCT(...)`, which
/// they stand for (recorded 2026-12-27). The added tokens stand where the braces
/// do, so the text stays as typed.
pub(crate) fn braced(tokens: &mut Vec<TokenWithSpan>) {
    if !tokens.iter().any(|t| t.token == Token::LBrace) {
        return;
    }
    // The tokens that are no space or comment.
    let shown: Vec<usize> = (0..tokens.len())
        .filter(|at| !matches!(tokens[*at].token, Token::Whitespace(_)))
        .collect();
    let token = |at: usize| shown.get(at).map(|at| &tokens[*at].token);
    let mut places = Vec::new();
    for open in 0..shown.len() {
        if token(open) != Some(&Token::LBrace) {
            continue;
        }
        let mut at = open + 1;
        while matches!(token(at), Some(Token::Word(_))) && token(at + 1) == Some(&Token::Period) {
            at += 2;
        }
        let option = |t: &Token| {
            matches!(t, Token::Word(w)
                if w.value.eq_ignore_ascii_case("exclude") || w.value.eq_ignore_ascii_case("ilike"))
        };
        if token(at) != Some(&Token::Mul)
            || !token(at + 1).is_some_and(|t| *t == Token::RBrace || option(t))
        {
            continue;
        }
        // The `}` that closes, past the parentheses of an `EXCLUDE`.
        if let Some(close) = (at + 1..shown.len()).find(|at| token(*at) == Some(&Token::RBrace)) {
            places.push((shown[open], "OBJECT_CONSTRUCT("));
            places.push((shown[close], ")"));
        }
    }
    // From the back, so that the places before stay.
    places.sort_unstable();
    for (place, text) in places.into_iter().rev() {
        let span = tokens[place].span;
        let Ok(added) = Tokenizer::new(&SnowflakeDialect {}, text).tokenize() else {
            continue;
        };
        let added = added.into_iter().map(|token| TokenWithSpan { token, span });
        tokens.splice(place..=place, added);
    }
}

/// What the names of the columns start with that snowmock adds to the query of
/// a statement that changes rows (`merge.rs`).
const OWN: &str = "__SNOWMOCK_";

/// The rest of those names, apart from the numbered ones.
const OWN_NAMES: [&str; 6] = ["ROW", "SOURCE", "MATCH", "CLAUSE", "INSERT", "FIELDS"];

/// What comes before the number in the rest of a numbered name.
const NUMBERED: [&str; 2] = ["SET_", "E_"];

/// Whether an engine column is one that snowmock has added, which no `*` shows.
#[must_use]
pub fn is_own_column(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(OWN) else {
        return false;
    };
    let is_number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    OWN_NAMES.contains(&rest)
        || NUMBERED
            .iter()
            .any(|before| rest.strip_prefix(before).is_some_and(is_number))
}

/// The arguments of a call.
fn arguments(function: &Function) -> &[FunctionArg] {
    match &function.args {
        FunctionArguments::List(list) => &list.args,
        _ => &[],
    }
}

/// Whether a function other than `COUNT` has a `*` as an argument.
fn has_star(function: &Function) -> bool {
    let star = |arg: &FunctionArg| {
        matches!(
            arg,
            FunctionArg::Unnamed(
                FunctionArgExpr::Wildcard
                    | FunctionArgExpr::WildcardWithOptions(_)
                    | FunctionArgExpr::QualifiedWildcard(_)
            )
        )
    };
    // `"COUNT"(*)` counts rows too.
    let counts = matches!(function.name.0.as_slice(), [name]
        if name.as_ident().is_some_and(|id| id.value.eq_ignore_ascii_case("COUNT")));
    !counts && arguments(function).iter().any(star)
}

/// Fails for a `*` argument where Snowflake has none.
///
/// # Errors
/// `002079`.
pub(crate) fn check(statement: &Statement) -> SfResult<()> {
    match statement.visit(&mut Clauses) {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(()),
    }
}

/// Looks for a `*` argument in one clause, but not in its subqueries.
#[derive(Default)]
struct Clause {
    subqueries: usize,
}

impl Visitor for Clause {
    type Break = SfError;

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<SfError> {
        self.subqueries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<SfError> {
        self.subqueries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        match expr {
            Expr::Function(function) if self.subqueries == 0 && has_star(function) => {
                ControlFlow::Break(SfError::new(
                    "002079",
                    "42601",
                    "SQL compilation error:\nUse of * as a function argument is only allowed in \
                     the SELECT clause.",
                ))
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

/// The conditions of the joins of `tables`, also of those in brackets.
fn conditions<'a>(tables: &'a TableWithJoins, found: &mut Vec<&'a Expr>) {
    let joined = tables.joins.iter().map(|join| &join.relation);
    for factor in std::iter::once(&tables.relation).chain(joined) {
        if let TableFactor::NestedJoin {
            table_with_joins, ..
        } = factor
        {
            conditions(table_with_joins, found);
        }
    }
    for join in &tables.joins {
        let (JoinOperator::Join(constraint)
        | JoinOperator::Inner(constraint)
        | JoinOperator::Left(constraint)
        | JoinOperator::LeftOuter(constraint)
        | JoinOperator::Right(constraint)
        | JoinOperator::RightOuter(constraint)
        | JoinOperator::FullOuter(constraint)) = &join.join_operator
        else {
            continue;
        };
        if let JoinConstraint::On(condition) = constraint {
            found.push(condition);
        }
    }
}

/// Goes to the clauses of a statement that can have no `*` argument.
struct Clauses;

impl Clauses {
    fn none_in<'a>(exprs: impl IntoIterator<Item = &'a Expr>) -> ControlFlow<SfError> {
        for expr in exprs {
            expr.visit(&mut Clause::default())?;
        }
        ControlFlow::Continue(())
    }
}

impl Visitor for Clauses {
    type Break = SfError;

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<SfError> {
        match statement {
            Statement::Update(update) => {
                let mut found: Vec<&Expr> = update.selection.iter().collect();
                conditions(&update.table, &mut found);
                if let Some(
                    UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                ) = &update.from
                {
                    for tables in from {
                        conditions(tables, &mut found);
                    }
                }
                Self::none_in(found)
            }
            Statement::Delete(delete) => {
                let mut found: Vec<&Expr> = delete.selection.iter().collect();
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) =
                    &delete.from;
                for tables in from.iter().chain(delete.using.iter().flatten()) {
                    conditions(tables, &mut found);
                }
                Self::none_in(found)
            }
            Statement::Merge(merge) => Self::none_in([merge.on.as_ref()]),
            _ => ControlFlow::Continue(()),
        }
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<SfError> {
        let filters = [&select.selection, &select.having, &select.qualify];
        let mut found: Vec<&Expr> = filters.into_iter().flatten().collect();
        for tables in &select.from {
            conditions(tables, &mut found);
        }
        Self::none_in(found)
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<SfError> {
        // The arguments of a table function.
        match factor {
            TableFactor::Table { args, .. } => args.visit(&mut Clause::default()),
            TableFactor::Function { args, .. } => args.visit(&mut Clause::default()),
            TableFactor::TableFunction { expr, .. } => Self::none_in([expr]),
            _ => ControlFlow::Continue(()),
        }
    }

    fn pre_visit_order_by(&mut self, order_by: &OrderBy) -> ControlFlow<SfError> {
        match &order_by.kind {
            OrderByKind::Expressions(exprs) => Self::none_in(exprs.iter().map(|e| &e.expr)),
            OrderByKind::All(_) => ControlFlow::Continue(()),
        }
    }
}

/// Whether an expression has a `*` argument outside its subqueries.
pub(crate) fn is_in(expr: &Expr) -> bool {
    expr.visit(&mut Clause::default()).is_break()
}

/// What a `*` argument stands for.
pub(crate) enum Star<'a> {
    /// `*`.
    All,
    /// `t.*`.
    Of(&'a mut ObjectName),
}

/// The `*` that is the only argument of an `OBJECT_CONSTRUCT`, a `HASH` or a
/// `HASH_AGG`.
pub(crate) fn of_object(function: &mut Function) -> Option<Star<'_>> {
    let name = function.name.to_string().to_ascii_uppercase();
    let takes = [
        "OBJECT_CONSTRUCT",
        "OBJECT_CONSTRUCT_KEEP_NULL",
        "HASH",
        "HASH_AGG",
    ];
    if !takes.contains(&name.as_str()) {
        return None;
    }
    let FunctionArguments::List(list) = &mut function.args else {
        return None;
    };
    match list.args.as_mut_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)] => Some(Star::All),
        [FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(table))] => Some(Star::Of(table)),
        _ => None,
    }
}

/// Whether `function` hashes its arguments, so that a `*` in it is the values
/// of the columns without their names.
pub(crate) fn hashes(function: &Function) -> bool {
    let name = function.name.to_string().to_ascii_uppercase();
    ["HASH", "HASH_AGG"].contains(&name.as_str())
}

/// The options of the `*` or `* EXCLUDE …` that is the only argument of an
/// `OBJECT_CONSTRUCT`, a `HASH` or a `HASH_AGG`.
pub(crate) fn of_all(function: &Function) -> Option<WildcardAdditionalOptions> {
    let name = function.name.to_string().to_ascii_uppercase();
    let object = ["OBJECT_CONSTRUCT", "OBJECT_CONSTRUCT_KEEP_NULL"].contains(&name.as_str());
    if !object && !hashes(function) {
        return None;
    }
    match arguments(function) {
        [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)] => {
            Some(WildcardAdditionalOptions::default())
        }
        [FunctionArg::Unnamed(FunctionArgExpr::WildcardWithOptions(options))] => {
            Some(options.clone())
        }
        _ => None,
    }
}

/// Makes the only argument of `function` the columns of `table`, or leaves the
/// function without arguments.
pub(crate) fn set_star(function: &mut Function, table: Option<ObjectName>) {
    if let FunctionArguments::List(list) = &mut function.args {
        list.args = table
            .map(|table| FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(table)))
            .into_iter()
            .collect();
    }
}

/// Calls `change` with the table of each `OBJECT_CONSTRUCT(t.*)` in `item`, an
/// item of a select list, but not with those in its subqueries.
pub(crate) fn each_table(item: &mut SelectItem, change: &dyn Fn(&mut ObjectName)) {
    struct Tables<'a> {
        subqueries: usize,
        change: &'a dyn Fn(&mut ObjectName),
    }
    impl VisitorMut for Tables<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.subqueries += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.subqueries -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if self.subqueries == 0
                && let Expr::Function(function) = expr
                && let Some(Star::Of(table)) = of_object(function)
            {
                (self.change)(table);
            }
            ControlFlow::Continue(())
        }
    }
    let mut tables = Tables {
        subqueries: 0,
        change,
    };
    let _ = VisitMut::visit(item, &mut tables);
}
