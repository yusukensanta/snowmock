//! A whole number that is a column by itself is the `NUMBER` of its digits.
//!
//! Snowflake types `SELECT 7 a, 100 b` as `NUMBER(1,0)` and `NUMBER(3,0)`
//! (recorded 2026-12-31, #1550), where the engine has a 64-bit integer, which
//! says nothing of its digits. So a literal goes into a function, [`DIGITS`],
//! which `snowmock-exec` makes a `NUMBER` of its digits, where it is a column or
//! what a column is made of: an item of a `SELECT`, a cell of a `VALUES` list
//! that a query reads, and the value of an aggregate or a window function.
//! What reads the column then types it like one of a table.
//!
//! Not anywhere else: the engine takes only its own integers for `LIMIT`, the
//! offset of `LAG` and others, and types the operands of a call or an operator
//! by their digits already. Nor in the own list of an `INSERT`, whose cells take
//! the types of the table.

use sqlparser::ast::{
    DataType, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, SelectItem, SetExpr,
    UnaryOperator, Value, WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType,
};

/// The digits of the whole number that `expr` writes, maybe with minus signs and
/// parentheses. Its literal is in its shortest form by now.
fn digits(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Nested(inner)
        | Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: inner,
        } => digits(inner),
        Expr::Value(value) => match &value.value {
            Value::Number(text, _) if text.bytes().all(|b| b.is_ascii_digit()) => Some(text.len()),
            _ => None,
        },
        _ => None,
    }
}

/// The function around a whole number that is a column by itself, with its digits.
pub const DIGITS: &str = "snowmock_digits";

/// Puts `expr` into [`DIGITS`], if it is a whole number.
fn count(expr: &mut Expr) {
    let Some(digits) = digits(expr) else {
        return;
    };
    let number = std::mem::replace(expr, Expr::value(Value::Null));
    let digits = Expr::value(Value::Number(digits.to_string(), false));
    *expr = crate::query::call(DIGITS, vec![number, digits]);
}

/// The items of the `SELECT`s of `body`.
pub(crate) fn items(body: &mut SetExpr) {
    match body {
        SetExpr::Select(select) => {
            for item in &mut select.projection {
                match item {
                    SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                        count(expr);
                    }
                    SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) => {
                        let replaced = options.opt_replace.iter_mut().flat_map(|r| &mut r.items);
                        replaced.for_each(|item| count(&mut item.expr));
                    }
                    SelectItem::ExprWithAliases { .. } => {}
                }
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            items(left);
            items(right);
        }
        _ => {}
    }
}

/// Whether `cell` is a cast to an integer, which has 38 digits and is one of the
/// engine's own.
fn is_integer(cell: &Expr) -> bool {
    match cell {
        Expr::Nested(inner) | Expr::UnaryOp { expr: inner, .. } => is_integer(inner),
        Expr::Cast { data_type, .. } => matches!(
            data_type,
            DataType::Int(_) | DataType::Integer(_) | DataType::BigInt(_)
        ),
        _ => false,
    }
}

/// The cells of a `VALUES` list that a query reads. Not beside a cast to an
/// integer: the engine would count too few digits for the two.
pub(crate) fn cells(body: &mut SetExpr) {
    let SetExpr::Values(values) = body else {
        return;
    };
    let width = values.rows.first().map_or(0, |row| row.len());
    for at in 0..width {
        if !values
            .rows
            .iter()
            .filter_map(|row| row.get(at))
            .any(is_integer)
        {
            let cells = values.rows.iter_mut().filter_map(|row| row.get_mut(at));
            cells.for_each(count);
        }
    }
}

/// The functions whose result has the type of the value that they take first, or
/// one made from it; `SYSTEM$TYPEOF` says it.
const OF_THE_VALUE: [&str; 24] = [
    "any_value",
    "avg",
    "bitand_agg",
    "bitor_agg",
    "bitxor_agg",
    "first_value",
    "lag",
    "last_value",
    "lead",
    "max",
    "max_by",
    "median",
    "min",
    "min_by",
    "mode",
    "nth_value",
    "ratio_to_report",
    "sum",
    "system$typeof",
    "var_pop",
    "var_samp",
    "variance",
    "variance_pop",
    "variance_samp",
];

/// Puts `expr` into [`DIGITS`] with the digits and places that it needs at least.
fn widen(expr: &mut Expr, precision: u8, scale: u8) {
    let number = |n: u8| Expr::value(Value::Number(n.to_string(), false));
    let value = std::mem::replace(expr, Expr::value(Value::Null));
    *expr = crate::query::call(DIGITS, vec![value, number(precision), number(scale)]);
}

/// The key of a `RANGE` frame with a number as its offset, which the engine reads as
/// the type of the key.
fn range_key(window: &mut WindowSpec) {
    let is_offset = |bound: &WindowFrameBound| {
        matches!(bound, WindowFrameBound::Preceding(Some(n)) | WindowFrameBound::Following(Some(n))
            if matches!(n.as_ref(), Expr::Value(v) if matches!(v.value, Value::Number(..))))
    };
    let counts = window.window_frame.as_ref().is_some_and(|frame| {
        frame.units == WindowFrameUnits::Range
            && (is_offset(&frame.start_bound) || frame.end_bound.as_ref().is_some_and(is_offset))
    });
    if counts && let [key] = window.order_by.as_mut_slice() {
        widen(&mut key.expr, 38, 0);
    }
}

/// The value of `LAG` or `LEAD` with a number written as a string for its default:
/// the column has the digits of both, and a string with blanks around the number
/// counts as a `NUMBER(18,5)`. With a `BOOLEAN` default the value becomes one
/// (recorded 2026-12-31, #1550).
fn beside_a_default(args: &mut [FunctionArg]) {
    if let [
        FunctionArg::Unnamed(FunctionArgExpr::Expr(value)),
        _,
        FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(default))),
    ] = args
    {
        match &default.value {
            Value::SingleQuotedString(text) => {
                if let Some((precision, scale)) = crate::query::number_in_text(text) {
                    widen(value, precision, scale);
                } else if crate::query::number_in_text(text.trim()).is_some() {
                    widen(value, 18, 5);
                }
            }
            Value::Boolean(_) => {
                let own = std::mem::replace(value, Expr::value(Value::Null));
                *value = crate::query::call(DIGITS, vec![own]);
            }
            _ => {}
        }
    }
}

/// The value of an aggregate or a window function.
pub(crate) fn argument(function: &mut Function) {
    let [name] = function.name.0.as_slice() else {
        return;
    };
    let Some(name) = name.as_ident() else {
        return;
    };
    if let Some(WindowType::WindowSpec(window)) = &mut function.over {
        range_key(window);
    }
    let is = |known: &&str| name.value.eq_ignore_ascii_case(known);
    if OF_THE_VALUE.iter().any(is) {
        if let FunctionArguments::List(list) = &mut function.args
            && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(value))) = list.args.first_mut()
        {
            count(value);
            if ["lag", "lead"].iter().any(is) {
                beside_a_default(&mut list.args);
            }
        }
    } else if ["percentile_cont", "percentile_disc"].iter().any(is) {
        for key in &mut function.within_group {
            count(&mut key.expr);
        }
    }
}
