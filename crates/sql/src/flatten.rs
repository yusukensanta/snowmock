//! `FLATTEN`, `SPLIT_TO_TABLE` and `STRTOK_SPLIT_TO_TABLE` in a `FROM` clause:
//! how they are written for the engine, and the uses of them that Snowflake
//! refuses while it compiles a statement.
//!
//! The engine has no table function that reads the row beside it. [`factor`]
//! makes a lateral subquery of the call, which the engine's plan can be
//! made to run (`snowmock_exec`'s `variant/lateral.rs`).

use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JoinConstraint,
    JoinOperator, ObjectName, Query, Select, SelectItem, SetExpr, TableFactor, TableWithJoins,
    Value, Visitor, VisitorMut,
};
use sqlparser::tokenizer::Location;

use crate::limits;
use crate::placeholder::Positions;
use crate::query::{call, canon_ident};

/// The table functions of this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Flatten,
    /// `SPLIT_TO_TABLE`: the parts between a delimiter.
    Split,
    /// `STRTOK_SPLIT_TO_TABLE`: the parts between any of some characters.
    Strtok,
}

impl Which {
    const ALL: [Self; 3] = [Self::Flatten, Self::Split, Self::Strtok];

    fn of(name: &ObjectName) -> Option<Self> {
        let name = name.to_string();
        let mut all = Self::ALL.into_iter();
        all.find(|which| name.eq_ignore_ascii_case(which.name()))
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Flatten => "flatten",
            Self::Split => "split_to_table",
            Self::Strtok => "strtok_split_to_table",
        }
    }

    /// The engine function that gives the lists of one output column.
    const fn lists(self) -> &'static str {
        match self {
            Self::Flatten => "snowmock_flatten",
            Self::Split => "snowmock_split_to_table",
            Self::Strtok => "snowmock_strtok_split_to_table",
        }
    }

    const fn columns(self) -> &'static [&'static str] {
        match self {
            Self::Flatten => &["SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"],
            Self::Split | Self::Strtok => &["SEQ", "INDEX", "VALUE"],
        }
    }

    /// The names that arguments can have.
    const fn named(self) -> &'static [&'static str] {
        match self {
            Self::Flatten => &["INPUT", "PATH", "OUTER", "RECURSIVE", "MODE"],
            Self::Split | Self::Strtok => &["INPUT"],
        }
    }

    /// Whether `sql` can have a call of one of them.
    fn any_in(sql: &str) -> bool {
        let sql = sql.to_ascii_lowercase();
        Self::ALL.iter().any(|which| sql.contains(which.name()))
    }
}

/// The function that `factor` calls, its arguments, and where its name is.
fn call_of(factor: &TableFactor) -> Option<(Which, &[FunctionArg], Location)> {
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
    let at = name.0.last()?.as_ident()?.span.start;
    Some((Which::of(name)?, args, at))
}

/// Fails a statement whose calls Snowflake doesn't compile (recorded 2026-12-25
/// and 26).
///
/// # Errors
/// - `001072` for `LATERAL FLATTEN(…)` before a `CROSS`, `LEFT`, `RIGHT` or
///   `FULL JOIN`, also after an inner join. `TABLE(FLATTEN(…))` may be there.
/// - `000938` without arguments, `000937` for one that it doesn't have, `000939`
///   for more than two of a split.
pub(crate) fn check(statement: &impl Visit) -> SfResult<()> {
    match Visit::visit(statement, &mut Check) {
        ControlFlow::Break(e) => Err(e),
        ControlFlow::Continue(()) => Ok(()),
    }
}

struct Check;

impl Visitor for Check {
    type Break = SfError;

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<SfError> {
        for from in &select.from {
            let lateral = matches!(from.relation, TableFactor::Function { lateral: true, .. })
                && call_of(&from.relation).is_some();
            let inner = |join: &JoinOperator| {
                matches!(join, JoinOperator::Join(_) | JoinOperator::Inner(_))
            };
            if lateral && !from.joins.iter().all(|join| inner(&join.join_operator)) {
                return ControlFlow::Break(SfError::new(
                    "001072",
                    "42601",
                    "SQL compilation error:\nLateral View cannot be on the left side of join",
                ));
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<SfError> {
        let Some((which, args, at)) = call_of(factor) else {
            return ControlFlow::Continue(());
        };
        let fail = |code: &str, what: String| {
            ControlFlow::Break(SfError::new(
                code,
                "22023",
                format!(
                    "SQL compilation error: error line {} at position {}\n{what}",
                    at.line,
                    at.column.saturating_sub(1)
                ),
            ))
        };
        if args.is_empty() {
            return fail(
                "000938",
                format!(
                    "not enough arguments for function [{}], expected 1, got 0",
                    which.name()
                ),
            );
        }
        if which != Which::Flatten && args.len() > 2 {
            return fail(
                "000939",
                format!(
                    "too many arguments for function [{}] expected 2, got {}",
                    which.name(),
                    args.len()
                ),
            );
        }
        if which == Which::Split
            && let [FunctionArg::Unnamed(value)] = args
        {
            return ControlFlow::Break(SfError::new(
                "000938",
                "22023",
                format!(
                    "SQL compilation error: error line 0 at position -1\nnot enough arguments for function [SPLIT({value} AS \"1\")], expected 2, got 1"
                ),
            ));
        }
        for (place, arg) in args.iter().enumerate() {
            if let FunctionArg::Named { name, .. } = arg {
                let name = name.value.to_ascii_uppercase();
                if !which.named().contains(&name.as_str()) {
                    return fail(
                        "000937",
                        format!(
                            "invalid argument for function [{}] unexpected argument [{name}] at position {},",
                            which.name(),
                            place + 1
                        ),
                    );
                }
            }
        }
        ControlFlow::Continue(())
    }
}

/// `t LEFT JOIN LATERAL FLATTEN(…)` without a condition as a `CROSS JOIN`: on
/// Snowflake a row without elements disappears from it too (recorded
/// 2026-12-25).
pub(crate) fn joins(tables: &mut TableWithJoins) {
    for join in &mut tables.joins {
        if let JoinOperator::Left(c) | JoinOperator::LeftOuter(c) = &join.join_operator
            && *c == JoinConstraint::None
            && call_of(&join.relation).is_some()
        {
            join.join_operator = JoinOperator::CrossJoin(JoinConstraint::None);
        }
    }
}

/// Writes each `?` of a query with one of the functions as the `:n` it stands for, so
/// that [`factor`] can copy it, or [`crate::aggregates::rewrite`].
pub(crate) fn number_binds(query: &mut Query, sql: &str) {
    struct Number(Positions);
    impl VisitorMut for Number {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if let Expr::Value(value) = expr
                && let Value::Placeholder(name) = &mut value.value
                && name == "?"
                && let Some(position) = self.0.position(name)
            {
                *name = format!(":{position}");
            }
            ControlFlow::Continue(())
        }
    }
    if sql.contains('?') && (Which::any_in(sql) || crate::aggregates::copies_in(sql)) {
        let _ = VisitMut::visit(query, &mut Number(Positions::new()));
    }
}

/// Finds what can't be copied into each of a function's columns: a `?`, which
/// would be six in a `FLATTEN` ([`number_binds`] leaves none), and a subquery
/// with a call of its own, which would be six times six. A variable (`$v`) and a
/// numbered bind (`:1`) are the same value in each copy.
struct Copied;
impl sqlparser::ast::Visitor for Copied {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if call_of(factor).is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        match expr {
            // A call that is rewritten already.
            _ if is_column(expr) => ControlFlow::Break(()),
            Expr::Value(value) => match &value.value {
                Value::Placeholder(name) if name == "?" => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            },
            _ => ControlFlow::Continue(()),
        }
    }
}

/// Whether `expr` is an output column of a rewritten call. Its alias isn't
/// one that the statement wrote, so the arguments don't see it.
pub(crate) fn is_column(expr: &Expr) -> bool {
    let argument = |f: &Function, name: &str| match &f.args {
        FunctionArguments::List(list) if f.name.to_string() == name => match list.args.first() {
            Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(e))) => Some(e.clone()),
            _ => None,
        },
        _ => None,
    };
    let Expr::Function(unnest) = expr else {
        return false;
    };
    matches!(
        argument(unnest, "unnest"),
        Some(Expr::Function(f)) if Which::ALL.iter().any(|which| f.name.to_string() == which.lists())
    )
}

/// The arguments of a `FLATTEN` as the five that the engine function takes:
/// the input, then `PATH`, `OUTER`, `RECURSIVE` and `MODE` with their
/// defaults. `None` for arguments it doesn't have, which are left to fail.
fn arguments(args: &[FunctionArg]) -> Option<Vec<Expr>> {
    let mut input = None;
    let mut options = [
        (
            "PATH",
            Expr::value(Value::SingleQuotedString(String::new())),
        ),
        ("OUTER", Expr::value(Value::Boolean(false))),
        ("RECURSIVE", Expr::value(Value::Boolean(false))),
        (
            "MODE",
            Expr::value(Value::SingleQuotedString("BOTH".into())),
        ),
    ];
    let mut seen = Vec::new();
    for (place, arg) in args.iter().enumerate() {
        match arg {
            // Without names they are in this order.
            FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) if seen.is_empty() => {
                match place.checked_sub(1) {
                    None => input = Some(value.clone()),
                    Some(option) => options.get_mut(option)?.1 = value.clone(),
                }
            }
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(value),
                ..
            } => {
                let name = name.value.to_ascii_uppercase();
                if seen.contains(&name) {
                    return None;
                }
                if name == "INPUT" {
                    input = Some(value.clone());
                } else {
                    let option = options.iter_mut().find(|(option, _)| *option == name)?;
                    option.1 = value.clone();
                }
                seen.push(name);
            }
            _ => return None,
        }
    }
    let mut all = vec![input?];
    all.extend(options.into_iter().map(|(_, value)| value));
    Some(all)
}

/// The two arguments of a split. `STRTOK_SPLIT_TO_TABLE` has a space as its
/// delimiter if it isn't given.
fn split_arguments(which: Which, args: &[FunctionArg]) -> Option<Vec<Expr>> {
    let mut all = Vec::new();
    for arg in args {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) = arg else {
            return None;
        };
        all.push(value.clone());
    }
    if which == Which::Strtok && all.len() == 1 {
        all.push(Expr::value(Value::SingleQuotedString(" ".into())));
    }
    (all.len() == 2).then_some(all)
}

/// `FLATTEN(INPUT => v, …)` in a `FROM` clause (also inside `TABLE(…)` and
/// after `LATERAL`), as a lateral subquery that unnests one list for each of
/// its columns side by side:
/// `LATERAL (SELECT unnest(snowmock_flatten(v, …, 'SEQ')) AS "SEQ", …)`.
/// The engine has no table function that reads the row beside it. The splits are
/// written the same way.
pub(crate) fn factor(factor: &mut TableFactor) {
    let Some((which, ..)) = call_of(factor) else {
        return;
    };
    let (args, alias) = match factor {
        TableFactor::Function { args, alias, .. } => (args.clone(), alias.take()),
        TableFactor::Table {
            args: Some(args),
            alias,
            ..
        } => (args.args.clone(), alias.take()),
        TableFactor::TableFunction {
            expr: Expr::Function(f),
            alias,
        } if f.over.is_none()
            && f.filter.is_none()
            && f.within_group.is_empty()
            && f.null_treatment.is_none()
            && matches!(f.parameters, FunctionArguments::None) =>
        {
            let FunctionArguments::List(list) = &f.args else {
                return;
            };
            if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
                return;
            }
            (list.args.clone(), alias.take())
        }
        _ => return,
    };
    let restore = |factor: &mut TableFactor, alias| {
        if let TableFactor::Function { alias: a, .. }
        | TableFactor::Table { alias: a, .. }
        | TableFactor::TableFunction { alias: a, .. } = factor
        {
            *a = alias;
        }
    };
    let mut alias = alias;
    let new_names = alias
        .as_ref()
        .map_or_else(Vec::new, |a| a.columns.iter().map(|c| &c.name).collect());
    let arguments = match which {
        Which::Flatten => arguments(&args),
        Which::Split | Which::Strtok => split_arguments(which, &args),
    };
    let copied_safely = |all: &Vec<Expr>| {
        let mut args = all.iter();
        args.all(|arg| Visit::visit(arg, &mut Copied).is_continue())
    };
    let columns = which.columns();
    let arguments = arguments.filter(copied_safely);
    // A list that is too long stays, to be refused where the relation is planned.
    let is_too_long = new_names.len() > columns.len();
    let Some(arguments) = arguments else {
        restore(factor, alias);
        return;
    };
    // The names in `f(a, b, …)` take the place of the first columns'.
    let items: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            let name = new_names.get(i).map_or_else(
                || Ident::with_quote('"', *column),
                |name| {
                    let mut name = (*name).clone();
                    canon_ident(&mut name);
                    name
                },
            );
            format!("0 AS {name}")
        })
        .collect();
    if let Some(alias) = &mut alias
        && !is_too_long
    {
        alias.columns.clear();
    }
    let Ok(Expr::Subquery(mut subquery)) =
        limits::parse_expr(&format!("(SELECT {})", items.join(", ")))
    else {
        restore(factor, alias);
        return;
    };
    if let SetExpr::Select(select) = subquery.body.as_mut() {
        for (item, column) in select.projection.iter_mut().zip(columns) {
            if let SelectItem::ExprWithAlias { expr, .. } = item {
                let mut all = arguments.clone();
                all.push(Expr::value(Value::SingleQuotedString((*column).into())));
                *expr = call("unnest", vec![call(which.lists(), all)]);
            }
        }
    }
    *factor = TableFactor::Derived {
        lateral: true,
        subquery,
        alias,
        sample: None,
    };
}
