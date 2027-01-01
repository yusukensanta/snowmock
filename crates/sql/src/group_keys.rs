//! `GROUP BY` of keys that differ only by their casts (#671).
//!
//! The engine names an expression without the casts in it, so it took `v::INT`
//! and `v::FLOAT` for one name and refused the statement, or read one key where
//! the other was written. Such a key is wrapped in [`NAMED_KEY`], which the
//! engine names with its casts, wherever the statement writes it. Keys that are
//! equal stay as they are: the engine groups by them once.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut, visit_expressions_mut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    CastKind, DataType, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr,
    GroupByWithModifier, Ident, OrderBy, OrderByKind, Query, Select, SelectItem, SetExpr,
    TableFactor, TableWithJoins, UnaryOperator, Value, Visitor, VisitorMut,
};

use crate::query::ColumnsOf;

/// The function that gives its argument as it is, under a name of its own.
pub const NAMED_KEY: &str = "snowmock_named_key";

/// Wraps the keys of each `GROUP BY` in `query` that need a name of their own.
pub(crate) fn name_apart(query: &mut Query, columns: &ColumnsOf<'_>) {
    let _ = VisitMut::visit(query, &mut Queries { columns });
}

struct Queries<'a> {
    columns: &'a ColumnsOf<'a>,
}

impl VisitorMut for Queries<'_> {
    type Break = ();

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        body(&mut query.body, query.order_by.as_mut(), self.columns);
        ControlFlow::Continue(())
    }
}

/// The selects of `body`; what is in brackets is a query of its own.
fn body(of: &mut SetExpr, order_by: Option<&mut OrderBy>, columns: &ColumnsOf<'_>) {
    match of {
        SetExpr::Select(select) => select_keys(select, order_by, columns),
        SetExpr::SetOperation { left, right, .. } => {
            body(left, None, columns);
            body(right, None, columns);
        }
        _ => {}
    }
}

/// Puts in the place of each position in a `ROLLUP`, `CUBE` or `GROUPING SETS`
/// the item of the SELECT list that it names: the engine reads it as a constant.
/// With a wildcard in the list, or a position of a subquery, the statement's
/// keys are left as they are.
///
/// A plain key that names no item, or an aggregate or window function, and
/// `ROLLUP`, `CUBE` and `GROUPING SETS` of more than 128 sets become a key that
/// [`group_by_error`] reads: Snowflake reports an unknown table or column
/// first, which only the engine knows.
///
/// # Errors
/// In a `ROLLUP`, `CUBE` or `GROUPING SETS`: `000979` / `42601` for a number that
/// names no item or an aggregate, and `002063` / `42601` for one of a window
/// function, as on Snowflake (#1300).
pub(crate) fn resolve_positions(query: &mut Query) -> SfResult<()> {
    match VisitMut::visit(query, &mut Positions) {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(()),
    }
}

struct Positions;

impl VisitorMut for Positions {
    type Break = SfError;

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<SfError> {
        match positions_of(&mut query.body) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    }
}

/// The selects of `body`, as [`body`] has them.
fn positions_of(of: &mut SetExpr) -> SfResult<()> {
    match of {
        SetExpr::Select(select) => {
            let items = &select.projection;
            let GroupByExpr::Expressions(by, _) = &mut select.group_by else {
                return Ok(());
            };
            let mut named = by.clone();
            let mut all = true;
            for expr in &mut named {
                let (Expr::Rollup(sets) | Expr::Cube(sets) | Expr::GroupingSets(sets)) = expr
                else {
                    continue;
                };
                for key in sets.iter_mut().flatten() {
                    match at_position(key, items).map_err(SfError::from)? {
                        // In brackets, a constant item isn't taken for a
                        // position again.
                        Some(item @ Expr::Value(_)) => {
                            *key = Expr::Nested(Box::new(item.clone()));
                        }
                        Some(item) => *key = item.clone(),
                        None => all &= !is_number(key),
                    }
                }
            }
            if all {
                *by = named;
            }
            refuse_keys(by, items, &select.from);
        }
        SetExpr::SetOperation { left, right, .. } => {
            positions_of(left)?;
            positions_of(right)?;
        }
        _ => {}
    }
    Ok(())
}

/// What begins the name of a column that stands for an error in a `GROUP BY`.
const GROUP_BY_ERROR: &str = "snowmock_group_by_error_";

/// Puts in the place of the keys that Snowflake refuses a column of a name that
/// no table has, last, so that the engine reports what it can't find first.
fn refuse_keys(by: &mut Vec<Expr>, items: &[SelectItem], from: &[TableWithJoins]) {
    // What the other keys group by, for the column of a window item.
    let mut plain = Vec::new();
    for key in by.iter() {
        match key {
            Expr::Rollup(sets) | Expr::Cube(sets) | Expr::GroupingSets(sets) => {
                plain.extend(sets.iter().flatten());
            }
            key => plain.push(key),
        }
    }
    let grouped: Vec<Expr> = plain
        .into_iter()
        .filter_map(|key| match at_position(key, items) {
            Ok(Some(item)) => Some(item.clone()),
            Ok(None) => Some(key.clone()),
            Err(_) => None,
        })
        .collect();
    // A key that is an alias groups by its item too.
    let aliased: Vec<Expr> = items
        .iter()
        .filter_map(|item| match item {
            SelectItem::ExprWithAlias { expr, alias }
                if grouped
                    .iter()
                    .any(|key| matches!(key, Expr::Identifier(id) if *id == *alias)) =>
            {
                Some(expr.clone())
            }
            _ => None,
        })
        .collect();
    let grouped: Vec<Expr> = grouped.into_iter().chain(aliased).collect();
    // A number that names no item comes before any column.
    let no_item = by.iter().any(
        |key| matches!(at_position(key, items), Err(bad) if !bad.aggregate && bad.window.is_none()),
    );
    let mut errors = Vec::new();
    by.retain(|key| match at_position(key, items) {
        // Beside an aggregate position, Snowflake reports a column that isn't
        // grouped first.
        // A number that names no item speaks for the statement.
        Err(bad) if bad.aggregate && no_item => false,
        Err(bad) if bad.aggregate => {
            errors.push(match plain_ungrouped(items, &grouped, from) {
                Some(column) => stand_in("001104", &column),
                None => stand_in("000979", &bad.shown),
            });
            false
        }
        Err(bad) => {
            let column = bad.window.as_ref().and_then(|_| {
                let position = key.to_string().parse::<usize>().ok()?;
                ungrouped_column(items.get(position.checked_sub(1)?)?, &grouped, from)
            });
            errors.push(stand_in("000979", column.as_deref().unwrap_or(&bad.shown)));
            false
        }
        Ok(_) => true,
    });
    let sets = by
        .iter()
        .filter_map(|expr| match expr {
            Expr::Rollup(of) => Some(of.len() as u128 + 1),
            Expr::Cube(of) => Some(
                u32::try_from(of.len())
                    .ok()
                    .and_then(|keys| 1_u128.checked_shl(keys))
                    .unwrap_or(u128::MAX),
            ),
            Expr::GroupingSets(of) => Some(of.len() as u128),
            _ => None,
        })
        .fold(1_u128, u128::saturating_mul);
    if sets > MOST_SETS as u128 {
        // Their keys stay, each once, so that one that isn't found is reported.
        let mut kept: Vec<Expr> = Vec::new();
        for expr in std::mem::take(by) {
            let (Expr::Rollup(of) | Expr::Cube(of) | Expr::GroupingSets(of)) = expr else {
                kept.push(expr);
                continue;
            };
            for key in of.into_iter().flatten() {
                if !is_number(&key) && !kept.contains(&key) {
                    kept.push(key);
                }
            }
        }
        *by = kept;
        errors.push(stand_in("000980", &sets.to_string()));
    }
    by.append(&mut errors);
}

/// `expr` without what is no ungrouped column: a part that a key groups by, and
/// the date part of a call such as `DATEDIFF(day, …)`.
fn without_grouped(expr: &Expr, grouped: &[Expr]) -> Expr {
    let grouped: Vec<Expr> = grouped.iter().map(alike).collect();
    let null = || Expr::value(Value::Null);
    let mut expr = expr.clone();
    let _ = visit_expressions_mut(&mut expr, |e| {
        if grouped.contains(&alike(e)) {
            *e = null();
        } else if let Expr::Function(function) = e {
            let name = function.name.to_string().to_ascii_lowercase();
            if (name.contains("date") || name.contains("time"))
                && let FunctionArguments::List(list) = &mut function.args
                && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(first))) =
                    list.args.first_mut()
                && matches!(first, Expr::Identifier(_))
                && is_date_part(first)
            {
                *first = null();
            }
        }
        ControlFlow::<()>::Continue(())
    });
    expr
}

fn is_date_part(expr: &Expr) -> bool {
    const PARTS: [&str; 24] = [
        "year",
        "y",
        "yy",
        "yyyy",
        "quarter",
        "q",
        "month",
        "mm",
        "mon",
        "week",
        "wk",
        "day",
        "d",
        "dd",
        "dayofweek",
        "dayofyear",
        "hour",
        "h",
        "minute",
        "mi",
        "second",
        "s",
        "epoch_second",
        "nanosecond",
    ];
    matches!(expr, Expr::Identifier(id)
        if PARTS.iter().any(|p| id.value.eq_ignore_ascii_case(p)))
}

/// The first column that isn't grouped in the items that have no aggregate,
/// window function or subquery.
fn plain_ungrouped(
    items: &[SelectItem],
    grouped: &[Expr],
    from: &[TableWithJoins],
) -> Option<String> {
    items.iter().find_map(|item| {
        let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) = item else {
            return None;
        };
        let mut reads = Reads::default();
        let _ = Visit::visit(expr, &mut reads);
        if reads.aggregate || reads.window {
            return None;
        }
        ungrouped_column(item, grouped, from)
    })
}

/// The first column that `item` reads and `grouped` doesn't have, as Snowflake
/// names it (`T.D`): what it reports of a window function.
fn ungrouped_column(
    item: &SelectItem,
    grouped: &[Expr],
    from: &[TableWithJoins],
) -> Option<String> {
    let (SelectItem::UnnamedExpr(item) | SelectItem::ExprWithAlias { expr: item, .. }) = item
    else {
        return None;
    };
    let name = |ident: &Ident| crate::query::column_name(&ident.value).to_owned();
    let last = |expr: &Expr| match expr {
        Expr::Identifier(id) => Some(name(id)),
        Expr::CompoundIdentifier(parts) => parts.last().map(name),
        _ => None,
    };
    let item = &without_grouped(item, grouped);
    let grouped: Vec<String> = grouped.iter().filter_map(last).collect();
    // The one table's name, for a column written without it.
    let table = match from {
        [
            TableWithJoins {
                relation:
                    TableFactor::Table {
                        name: of, alias, ..
                    },
                joins,
            },
        ] if joins.is_empty() => match alias {
            Some(alias) => Some(name(&alias.name)),
            None => of.0.last().and_then(|part| part.as_ident()).map(name),
        },
        _ => None,
    };
    // A subquery's columns are its own, and a lambda's parameters are none.
    let mut reads = Reads::default();
    let _ = Visit::visit(item, &mut reads);
    if reads.query || reads.lambda {
        return None;
    }
    let found = crate::walk::visit_expressions(item, |expr| {
        let column = match expr {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => last(expr),
            _ => None,
        };
        match column {
            Some(column) if !grouped.contains(&column) => {
                let of = match expr {
                    Expr::CompoundIdentifier(parts) => parts
                        .iter()
                        .rev()
                        .nth(1)
                        .map(name)
                        .or_else(|| table.clone()),
                    _ => table.clone(),
                };
                ControlFlow::Break(match of {
                    Some(of) => format!("{of}.{column}"),
                    None => column,
                })
            }
            _ => ControlFlow::Continue(()),
        }
    });
    match found {
        ControlFlow::Break(column) => Some(column),
        ControlFlow::Continue(()) => None,
    }
}

/// A column that stands for the error `code` about `shown`.
fn stand_in(code: &str, shown: &str) -> Expr {
    let mut hex = String::new();
    for byte in shown.bytes() {
        // Writing to a `String` doesn't fail.
        let _ = write!(hex, "{byte:02x}");
    }
    let name = format!("{GROUP_BY_ERROR}{code}_{hex}");
    Expr::Identifier(Ident::with_quote('"', name))
}

/// Whether `sql`, as snowmock writes it, has a key that is refused.
#[must_use]
pub fn has_group_by_error(sql: &str) -> bool {
    sql.contains(GROUP_BY_ERROR)
}

/// The error of `GROUP BY` that `missing`, the engine's text about a column it
/// can't find, stands for.
#[must_use]
pub fn group_by_error(missing: &str) -> Option<SfError> {
    let (_, rest) = missing.split_once(GROUP_BY_ERROR)?;
    let (code, rest) = rest.split_once('_')?;
    let digits: Vec<u8> = rest.bytes().take_while(u8::is_ascii_hexdigit).collect();
    let bytes = digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let shown = String::from_utf8(bytes).ok()?;
    match code {
        "000979" => Some(not_a_key(&shown)),
        "001104" => Some(SfError::new(
            "001104",
            "42601",
            format!(
                "SQL compilation error: error line 0 at position -1\n\
                 '{shown}' in select clause is neither an aggregate nor in the group by clause."
            ),
        )),
        "000980" => Some(SfError::new(
            "000980",
            "42601",
            format!(
                "SQL compilation error:\nNumber of grouping sets ({shown}) exceeds maximum \
                 number of grouping sets allowed ({MOST_SETS})\n"
            ),
        )),
        _ => None,
    }
}

fn is_number(key: &Expr) -> bool {
    matches!(key, Expr::Value(v) if matches!(v.value, Value::Number(..)))
}

/// A position that `GROUP BY` can't take.
struct BadPosition {
    /// What Snowflake's message names.
    shown: String,
    /// Whether the item is an aggregate.
    aggregate: bool,
    /// The item, when it is a window function.
    window: Option<String>,
}

impl From<BadPosition> for SfError {
    fn from(bad: BadPosition) -> Self {
        match bad.window {
            Some(item) => SfError::new(
                "002063",
                "42601",
                format!(
                    "SQL compilation error:\nWindow function [{item}] appears outside of SELECT, \
                     QUALIFY, and ORDER BY clauses."
                ),
            ),
            None => not_a_key(&bad.shown),
        }
    }
}

/// The item that `key` names by its position, if it is a number and that item
/// can be told.
fn at_position<'a>(key: &Expr, items: &'a [SelectItem]) -> Result<Option<&'a Expr>, BadPosition> {
    let (sign, value) = match key {
        Expr::Value(value) => ("", value),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Value(value) => ("-", value),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    let Value::Number(number, _) = &value.value else {
        return Ok(None);
    };
    let Ok(at) = number.parse::<usize>() else {
        return Ok(None);
    };
    let no_item = || BadPosition {
        shown: format!("{sign}{number}"),
        aggregate: false,
        window: None,
    };
    if at == 0 || !sign.is_empty() {
        return Err(no_item());
    }
    // Past a wildcard a position doesn't say which item it names.
    let Some(exprs) = items
        .iter()
        .map(|item| match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let at = at - 1;
    let Some(item) = exprs.get(at) else {
        return Err(no_item());
    };
    let mut reads = Reads::default();
    let _ = Visit::visit(*item, &mut reads);
    if reads.window {
        return Err(BadPosition {
            shown: item.to_string(),
            aggregate: false,
            window: Some(item.to_string()),
        });
    }
    if reads.query {
        return Ok(None);
    }
    if reads.aggregate {
        // By the item's name: the expression may have snowmock's own by now.
        return Err(BadPosition {
            shown: match items.get(at) {
                Some(SelectItem::ExprWithAlias { alias, .. }) => {
                    crate::query::column_name(&alias.value).to_owned()
                }
                _ => item.to_string(),
            },
            aggregate: true,
            window: None,
        });
    }
    Ok(Some(*item))
}

fn not_a_key(shown: &str) -> SfError {
    SfError::new(
        "000979",
        "42601",
        format!("SQL compilation error:\n[{shown}] is not a valid group by expression"),
    )
}

/// What an expression reads beyond its own row.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // one flag for each thing seen
struct Reads {
    query: bool,
    window: bool,
    aggregate: bool,
    lambda: bool,
}

impl Visitor for Reads {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.query = true;
        ControlFlow::Break(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        self.lambda |= matches!(expr, Expr::Lambda(_));
        if let Expr::Function(function) = expr {
            // Two aggregates have a name of snowmock's own by now.
            let renamed = ["snowmock_listagg", "snowmock_percentile_disc"];
            let name = function.name.to_string();
            self.window |= function.over.is_some();
            self.aggregate |= function.over.is_none()
                && (renamed.contains(&name.as_str()) || crate::aliases::is_aggregate(function));
        }
        ControlFlow::Continue(())
    }
}

/// The most grouping sets that Snowflake takes from one `CUBE` or `ROLLUP`.
const MOST_SETS: usize = 128;

/// Writes a `ROLLUP` or `CUBE` that the engine can't read as the grouping sets
/// that it stands for (#1300): one with a key twice, which the engine names
/// once, or with several keys in brackets. One with a position is left as it is.
pub(crate) fn write_out_sets(query: &mut Query, columns: &ColumnsOf<'_>) {
    let _ = VisitMut::visit(query, &mut Sets { columns });
}

struct Sets<'a> {
    columns: &'a ColumnsOf<'a>,
}

impl VisitorMut for Sets<'_> {
    type Break = ();

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        sets_of(&mut query.body, self.columns);
        ControlFlow::Continue(())
    }
}

/// The selects of `body`, as [`body`] has them.
fn sets_of(of: &mut SetExpr, columns: &ColumnsOf<'_>) {
    match of {
        SetExpr::Select(select) => {
            let taken = Taken::of(&select.from, columns);
            let items = &select.projection;
            if let GroupByExpr::Expressions(by, _) = &mut select.group_by {
                for expr in by {
                    if let Some(sets) = grouping_sets(expr, items, &taken) {
                        *expr = Expr::GroupingSets(sets);
                    }
                }
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            sets_of(left, columns);
            sets_of(right, columns);
        }
        _ => {}
    }
}

/// The grouping sets of a `ROLLUP` or `CUBE` that has to be written out.
fn grouping_sets(expr: &Expr, items: &[SelectItem], taken: &Taken) -> Option<Vec<Vec<Expr>>> {
    let (of, cube) = match expr {
        Expr::Rollup(of) => (of, false),
        Expr::Cube(of) => (of, true),
        _ => return None,
    };
    let count = if cube {
        u32::try_from(of.len())
            .ok()
            .and_then(|n| 1_usize.checked_shl(n))?
    } else {
        of.len() + 1
    };
    let keys = || of.iter().flatten();
    if count > MOST_SETS || keys().any(is_number) {
        return None;
    }
    let written: Vec<&Expr> = keys().collect();
    let named: Vec<Expr> = written
        .iter()
        .map(|key| alike(&expanded(key, items, taken)))
        .collect();
    // For each key, the first way of writing it.
    let first: Vec<usize> = named
        .iter()
        .map(|key| named.iter().position(|k| one_key(k, key)))
        .collect::<Option<_>>()?;
    let twice = first.iter().enumerate().any(|(i, first)| *first != i);
    if !twice && of.iter().all(|set| set.len() == 1) {
        return None;
    }
    // Each set names each of its keys once, in one order: the engine counts the
    // sets of the same keys apart, and plans wrongly if two of them are written
    // differently.
    let chosen = |take: &dyn Fn(usize) -> bool| -> Vec<Expr> {
        let mut at = 0;
        let mut ids = BTreeSet::<usize>::new();
        for (i, set) in of.iter().enumerate() {
            if take(i) {
                ids.extend(&first[at..at + set.len()]);
            }
            at += set.len();
        }
        ids.into_iter().map(|id| written[id].clone()).collect()
    };
    Some(if cube {
        (0..count)
            .map(|bits| chosen(&|i| bits & (1 << i) != 0))
            .collect()
    } else {
        (0..count).map(|first| chosen(&|i| i < first)).collect()
    })
}

/// Whether two keys are one to the engine: written alike, or one column with and
/// without its table's name.
fn one_key(a: &Expr, b: &Expr) -> bool {
    let of_table = |name: &Expr, full: &Expr| match (name, full) {
        (Expr::Identifier(column), Expr::CompoundIdentifier(parts)) => parts.last() == Some(column),
        _ => false,
    };
    a == b || of_table(a, b) || of_table(b, a)
}

/// The expressions that `group_by` groups by, those of its `ROLLUP`, `CUBE` and
/// `GROUPING SETS` one by one.
fn keys(group_by: &GroupByExpr) -> Vec<&Expr> {
    fn add<'a>(expr: &'a Expr, to: &mut Vec<&'a Expr>) {
        match expr {
            Expr::Rollup(sets) | Expr::Cube(sets) | Expr::GroupingSets(sets) => {
                sets.iter().flatten().for_each(|e| add(e, to));
            }
            Expr::Nested(inner) => add(inner, to),
            other => to.push(other),
        }
    }
    let GroupByExpr::Expressions(exprs, modifiers) = group_by else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for expr in exprs {
        add(expr, &mut keys);
    }
    for modifier in modifiers {
        if let GroupByWithModifier::GroupingSets(expr) = modifier {
            add(expr, &mut keys);
        }
    }
    keys
}

/// The names of the columns that a `SELECT` reads from, when all its sources
/// are tables whose columns are known.
struct Taken(Option<Vec<String>>);

impl Taken {
    fn of(from: &[TableWithJoins], columns: &ColumnsOf<'_>) -> Self {
        let mut names = Vec::new();
        for table in from {
            let joined = table.joins.iter().map(|join| &join.relation);
            for factor in std::iter::once(&table.relation).chain(joined) {
                let TableFactor::Table {
                    name, args: None, ..
                } = factor
                else {
                    return Self(None);
                };
                let parts = name.0.iter().filter_map(|p| p.as_ident());
                let parts: Vec<String> = parts.map(|i| i.value.clone()).collect();
                let Some(of_table) = columns(&parts) else {
                    return Self(None);
                };
                names.extend(of_table);
            }
        }
        Self(Some(names))
    }

    fn may_be_column(&self, name: &str) -> bool {
        self.0
            .as_ref()
            .is_none_or(|names| names.iter().any(|n| n == name))
    }
}

/// What `key` stands for: the item of a position, or of an alias.
fn meant<'a>(key: &'a Expr, items: &'a [SelectItem], taken: &Taken) -> &'a Expr {
    let item = match key {
        Expr::Value(value) => match &value.value {
            Value::Number(n, _) => n
                .parse::<usize>()
                .ok()
                .and_then(|n| items.get(n.checked_sub(1)?)),
            _ => None,
        },
        // A column of the same name comes before an alias.
        Expr::Identifier(id) if !taken.may_be_column(&id.value) => items.iter().find(|item| {
            matches!(item, SelectItem::ExprWithAlias { alias, .. } if alias.value == id.value)
        }),
        _ => None,
    };
    match item {
        Some(SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) => expr,
        _ => key,
    }
}

/// `expr` as the engine names it: without its casts and brackets.
fn uncast(expr: &Expr) -> Expr {
    let mut expr = expr.clone();
    let _ = visit_expressions_mut(&mut expr, |e| {
        while let Expr::Cast { expr: inner, .. } | Expr::Nested(inner) = e {
            *e = std::mem::replace(inner.as_mut(), Expr::Identifier("".into()));
        }
        ControlFlow::<()>::Continue(())
    });
    expr
}

fn has_cast(expr: &Expr) -> bool {
    struct Casts(bool);
    impl Visitor for Casts {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            self.0 |= matches!(expr, Expr::Cast { .. });
            ControlFlow::Continue(())
        }
    }
    let mut casts = Casts(false);
    let _ = Visit::visit(expr, &mut casts);
    casts.0
}

/// `key` with each alias of `items` in it replaced by what it stands for.
fn expanded(key: &Expr, items: &[SelectItem], taken: &Taken) -> Expr {
    let mut expr = key.clone();
    let _ = visit_expressions_mut(&mut expr, |e| {
        if matches!(e, Expr::Identifier(_)) {
            *e = meant(e, items, taken).clone();
        }
        ControlFlow::<()>::Continue(())
    });
    expr
}

/// `expr` with what is written in more than one way written in one: casts with
/// `::` or `CAST`, the integer types' names, and no brackets.
fn alike(expr: &Expr) -> Expr {
    let mut expr = expr.clone();
    let _ = visit_expressions_mut(&mut expr, |e| {
        while let Expr::Nested(inner) = e {
            *e = std::mem::replace(inner.as_mut(), Expr::Identifier("".into()));
        }
        if let Expr::Cast {
            kind, data_type, ..
        } = e
        {
            if *kind == CastKind::DoubleColon {
                *kind = CastKind::Cast;
            }
            if matches!(
                data_type,
                DataType::Int(_)
                    | DataType::Integer(_)
                    | DataType::BigInt(_)
                    | DataType::SmallInt(_)
                    | DataType::TinyInt(_)
            ) {
                *data_type = DataType::Int(None);
            }
        }
        ControlFlow::<()>::Continue(())
    });
    expr
}

fn select_keys(select: &mut Select, order_by: Option<&mut OrderBy>, columns: &ColumnsOf<'_>) {
    let taken = Taken::of(&select.from, columns);
    let items = &select.projection;
    // Each key as the statement writes it, or the item that it stands for, and
    // what it groups by.
    let written: Vec<(&Expr, Expr)> = keys(&select.group_by)
        .into_iter()
        .map(|key| {
            let key = meant(key, items, &taken);
            (key, alike(&expanded(key, items, &taken)))
        })
        .collect();
    if written.len() < 2 || !written.iter().any(|(_, key)| has_cast(key)) {
        return;
    }
    let names: Vec<Expr> = written.iter().map(|(_, key)| uncast(key)).collect();
    let apart: Vec<&Expr> = written
        .iter()
        .zip(&names)
        .filter(|((_, key), name)| {
            let mut others = written.iter().zip(&names);
            has_cast(key) && others.any(|((_, other), n)| n == *name && other != key)
        })
        .map(|((at, _), _)| *at)
        .collect();
    if apart.is_empty() {
        return;
    }
    // Every way of writing one key is replaced by the same one.
    let mut keys: Vec<(Expr, Expr)> = Vec::new();
    for key in apart {
        let like = alike(key);
        if !keys.iter().any(|(known, _)| *known == like) {
            keys.push((like, key.clone()));
        }
    }
    let mut wrap = Wrap {
        keys,
        depth: 0,
        wrapped_at: None,
    };
    for item in &mut select.projection {
        let _ = VisitMut::visit(item, &mut wrap);
    }
    if let GroupByExpr::Expressions(exprs, modifiers) = &mut select.group_by {
        let _ = VisitMut::visit(exprs, &mut wrap);
        let _ = VisitMut::visit(modifiers, &mut wrap);
    }
    let _ = VisitMut::visit(&mut select.having, &mut wrap);
    let _ = VisitMut::visit(&mut select.qualify, &mut wrap);
    if let Some(by) = order_by.and_then(|order| match &mut order.kind {
        OrderByKind::Expressions(by) => Some(by),
        OrderByKind::All(_) => None,
    }) {
        let _ = VisitMut::visit(by, &mut wrap);
    }
}

/// Wraps each of `keys`, from the outside in: what is in a wrapped one stays.
struct Wrap {
    /// Each key as [`alike`] has it, and as it is written out.
    keys: Vec<(Expr, Expr)>,
    depth: usize,
    wrapped_at: Option<usize>,
}

impl VisitorMut for Wrap {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        self.depth += 1;
        if self.wrapped_at.is_none() {
            let like = alike(expr);
            if let Some((_, key)) = self.keys.iter().find(|(known, _)| *known == like) {
                self.wrapped_at = Some(self.depth);
                *expr = crate::query::call(NAMED_KEY, vec![key.clone()]);
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, _: &mut Expr) -> ControlFlow<()> {
        if self.wrapped_at == Some(self.depth) {
            self.wrapped_at = None;
        }
        self.depth -= 1;
        ControlFlow::Continue(())
    }
}

fn grouped(select: &Select) -> bool {
    match &select.group_by {
        GroupByExpr::All(_) => true,
        GroupByExpr::Expressions(by, _) => !by.is_empty(),
    }
}

/// Gives an alias that the `ORDER BY` of `query` reads a name that no column has,
/// when another item reads a column of the alias's name (#784): the engine takes
/// the alias in an `ORDER BY` for that column, and then for an item computed
/// from it, where Snowflake sorts by the alias. The result has the alias's name
/// all the same ([`crate::column_name`]).
///
/// Only for the statement's own query (what reads a subquery needs its names),
/// only with a `GROUP BY` (without one the engine sorts by the alias), and only
/// for sort keys of names, constants, operators and casts: a name in a call or a
/// subquery is the column, or no name at all.
pub(crate) fn sort_by_alias(query: &mut Query) {
    // What is in the parentheses that are all of a statement is its own query.
    if let SetExpr::Query(inner) = query.body.as_mut()
        && query.order_by.is_none()
        && query.limit_clause.is_none()
    {
        return sort_by_alias(inner);
    }
    let SetExpr::Select(select) = query.body.as_mut() else {
        return;
    };
    let Some(OrderByKind::Expressions(by)) = query.order_by.as_mut().map(|o| &mut o.kind) else {
        return;
    };
    if !grouped(select) {
        return;
    }
    let mut aliases: Vec<String> = Vec::new();
    for order in by.iter().filter(|order| plain(&order.expr)) {
        if let Expr::Value(value) = &order.expr
            && let Value::Number(n, _) = &value.value
        {
            let at = n.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            if let Some(SelectItem::ExprWithAlias { alias, .. }) =
                at.and_then(|at| select.projection.get(at))
            {
                aliases.push(alias.value.clone());
            }
        }
        let _ = crate::walk::visit_expressions(&order.expr, |e| {
            if let Expr::Identifier(id) = e {
                aliases.push(id.value.clone());
            }
            ControlFlow::<()>::Continue(())
        });
    }
    for name in aliases {
        let is_it = |item: &SelectItem| matches!(item, SelectItem::ExprWithAlias { alias, .. } if alias.value == name);
        let Some(at) = select.projection.iter().position(is_it) else {
            continue;
        };
        // Two items of one name are ambiguous to the `ORDER BY` (`002028`).
        let called = |item: &SelectItem| {
            matches!(item, SelectItem::ExprWithAlias { alias, .. }
                if crate::query::column_name(&alias.value) == name)
        };
        if select.projection.iter().filter(|item| called(item)).count() > 1 {
            continue;
        }
        // Another item reads a column of this name: what is left in an item of a
        // name that is no column has been replaced already (`aliases::expand`).
        let others = select.projection.iter().enumerate();
        if !others
            .filter(|(i, _)| *i != at)
            .any(|(_, item)| reads(item, &name))
        {
            continue;
        }
        let Some(SelectItem::ExprWithAlias { alias, .. }) = select.projection.get_mut(at) else {
            continue;
        };
        // No other name has a `0` after the separator.
        alias.value = format!("{name}{}0", crate::query::REPEAT);
        let renamed = alias.clone();
        for order in by.iter_mut().filter(|order| plain(&order.expr)) {
            let _ = visit_expressions_mut(&mut order.expr, |e| {
                if matches!(e, Expr::Identifier(id) if id.value == name) {
                    *e = Expr::Identifier(renamed.clone());
                }
                ControlFlow::<()>::Continue(())
            });
        }
    }
}

/// Whether every name in `expr` is read as a value of the row.
fn plain(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Value(_) => true,
        Expr::Nested(inner)
        | Expr::UnaryOp { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => plain(inner),
        Expr::BinaryOp { left, right, .. } => plain(left) && plain(right),
        _ => false,
    }
}

/// Whether `item` reads `name`, with or without a table's name before it.
fn reads(item: &SelectItem, name: &str) -> bool {
    struct Reads<'a>(&'a str, bool);
    impl Visitor for Reads<'_> {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            self.1 |= match expr {
                Expr::Identifier(id) => id.value == self.0,
                Expr::CompoundIdentifier(ids) => ids.last().is_some_and(|id| id.value == self.0),
                _ => false,
            };
            ControlFlow::Continue(())
        }
    }
    let mut reads = Reads(name, false);
    let _ = Visit::visit(item, &mut reads);
    reads.1
}

/// Fails a query in which `ORDER BY` can sort by another item than Snowflake
/// does (#838): an alias `k` that isn't the column `k`, beside an item that casts
/// that column, which the engine names as it names the column. [`sort_by_alias`]
/// sorts rightly by a name or a position in the statement's own query; a
/// subquery's can't be renamed, nor what a sort key's call reads.
pub(crate) fn check_sorted(query: &Query) -> SfResult<()> {
    let mut sorted = Sorted {
        statement: query,
        own: own_query(query),
    };
    match Visit::visit(query, &mut sorted) {
        ControlFlow::Break(e) => Err(e),
        ControlFlow::Continue(()) => Ok(()),
    }
}

/// The query whose rows are the statement's: `query`, or what is in the
/// parentheses that are all of it.
fn own_query(query: &Query) -> &Query {
    match query.body.as_ref() {
        SetExpr::Query(inner) if query.order_by.is_none() && query.limit_clause.is_none() => {
            own_query(inner)
        }
        _ => query,
    }
}

struct Sorted<'a> {
    statement: &'a Query,
    own: &'a Query,
}

impl Visitor for Sorted<'_> {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<SfError> {
        // `query`, and what is in parentheses in it, down to its `SELECT`.
        let mut orders = Vec::new();
        let mut within = query;
        let mut kept = false;
        let mut depth = 0;
        let select = loop {
            if let Some(OrderByKind::Expressions(by)) = within.order_by.as_ref().map(|o| &o.kind) {
                orders.extend(by);
            }
            kept |= within.limit_clause.is_some() || within.fetch.is_some();
            match within.body.as_ref() {
                SetExpr::Query(inner) => within = inner,
                SetExpr::Select(select) => break select,
                _ => return ControlFlow::Continue(()),
            }
            depth += 1;
        };
        kept |= select.top.is_some();
        // The statement's own query is renamed (`sort_by_alias`), which
        // parentheses with an order or a limit of their own stand in the way of.
        let own = std::ptr::eq(within, self.own);
        let renamed = own && std::ptr::eq(query, self.own);
        let statement = std::ptr::eq(query, self.statement);
        if statement && depth > 0 && std::ptr::eq(within, self.own) {
            return ControlFlow::Continue(());
        }
        // A subquery's order shows only in which rows it keeps.
        if !grouped(select) || !(renamed || statement || kept) {
            return ControlFlow::Continue(());
        }
        for order in orders {
            if renamed && plain(&order.expr) {
                continue;
            }
            let mut names = Vec::new();
            if let Expr::Value(value) = &order.expr
                && let Value::Number(n, _) = &value.value
            {
                let at = n.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
                let item = at.and_then(|at| select.projection.get(at));
                if let Some(SelectItem::ExprWithAlias { alias, .. }) = item {
                    names.push(alias.value.clone());
                }
            }
            values_read(&order.expr, &mut names);
            if names.iter().any(|name| mistaken(&select.projection, name)) {
                return ControlFlow::Break(SfError::not_supported(
                    "ORDER BY an alias that is also a column which another item casts, \
                     in a subquery, parentheses or a function,",
                ));
            }
        }
        ControlFlow::Continue(())
    }
}

/// The names that `expr` reads outside its aggregates, windows and subqueries,
/// where a name is the column.
fn values_read(expr: &Expr, names: &mut Vec<String>) {
    struct Values<'a> {
        names: &'a mut Vec<String>,
        columns: usize,
    }
    impl Values<'_> {
        fn columns_only(expr: &Expr) -> bool {
            match expr {
                Expr::Function(f) => f.over.is_some() || crate::aliases::is_aggregate(f),
                Expr::Subquery(_) | Expr::Exists { .. } => true,
                _ => false,
            }
        }
    }
    impl Visitor for Values<'_> {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            self.columns += usize::from(Self::columns_only(expr));
            if let Expr::Identifier(id) = expr
                && self.columns == 0
            {
                self.names.push(id.value.clone());
            }
            ControlFlow::Continue(())
        }

        fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            self.columns -= usize::from(Self::columns_only(expr));
            ControlFlow::Continue(())
        }
    }
    let _ = Visit::visit(expr, &mut Values { names, columns: 0 });
}

/// Whether the engine can take the alias `name` for another item: it isn't the
/// column of its name, and an item casts that column.
fn mistaken(items: &[SelectItem], name: &str) -> bool {
    let column = |expr: &Expr| match expr {
        Expr::Identifier(id) => id.value == name,
        Expr::CompoundIdentifier(ids) => ids.last().is_some_and(|id| id.value == name),
        _ => false,
    };
    let aliased = |item: &SelectItem| {
        matches!(item, SelectItem::ExprWithAlias { expr, alias }
            if alias.value == name && !column(expr))
    };
    let casts = |item: &SelectItem| {
        let (SelectItem::ExprWithAlias { expr, .. } | SelectItem::UnnamedExpr(expr)) = item else {
            return false;
        };
        let mut within = expr;
        while let Some(inner) = cast_of(within) {
            within = inner;
        }
        !std::ptr::eq(within, expr) && column(within)
    };
    // Alone, `k::INT AS k` is the item that is meant.
    items.iter().enumerate().any(|(at, item)| {
        aliased(item)
            && items
                .iter()
                .enumerate()
                .any(|(other, item)| other != at && casts(item))
    })
}

/// What `expr` casts, if the engine names it as what is in it: a cast, a unary
/// plus, brackets around either, or a `TO_…` function that becomes a cast.
fn cast_of(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Cast { expr, .. } | Expr::Nested(expr) => Some(expr),
        Expr::Function(f) => {
            let name = f.name.to_string().to_ascii_lowercase();
            let name = name.strip_prefix("try_").unwrap_or(&name);
            // A unary plus is written as `snowmock_plus`.
            let casts = name == "snowmock_plus"
                || name.starts_with("to_") && !matches!(name, "to_char" | "to_varchar");
            let FunctionArguments::List(list) = &f.args else {
                return None;
            };
            match list.args.first() {
                Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(first))) if casts => Some(first),
                _ => None,
            }
        }
        _ => None,
    }
}
