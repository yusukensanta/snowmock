//! Snowflake's aggregates that the engine doesn't have: what Snowflake refuses
//! about them while it compiles a statement, and how they are written for the
//! engine (`snowmock_exec`'s `collecting.rs`). Recorded 2026-12-26.

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    BinaryOperator, DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentClause, FunctionArguments, Ident, ObjectName, ObjectNamePart, OrderByExpr,
    OrderBySort, Statement, Value, WindowFrameBound, WindowSpec, WindowType, visit_expressions,
    visit_expressions_mut,
};
use sqlparser::tokenizer::Location;

use crate::query::call;

/// What a call of an aggregate can be.
struct Rules {
    name: &'static str,
    least: usize,
    most: usize,
    distinct: bool,
    /// Whether a window can grow or slide.
    frames: bool,
    /// The function that Snowflake's message about a missing `ORDER BY` names, for
    /// one that needs an `OVER` with it.
    ordered: Option<&'static str>,
    /// Whether it needs an `OVER`.
    window: bool,
}

const fn rules(name: &'static str, least: usize, most: usize) -> Rules {
    Rules {
        name,
        least,
        most,
        distinct: true,
        frames: false,
        ordered: None,
        window: false,
    }
}

const fn without_distinct(name: &'static str) -> Rules {
    Rules {
        distinct: false,
        ..rules(name, 1, 1)
    }
}

const fn event(name: &'static str, named: &'static str) -> Rules {
    Rules {
        ordered: Some(named),
        window: true,
        ..rules(name, 1, 1)
    }
}

const ALL: [Rules; 13] = [
    event("CONDITIONAL_TRUE_EVENT", "CONDITIONAL_TRUE_EVENT"),
    event("CONDITIONAL_CHANGE_EVENT", "LAG"),
    Rules {
        frames: true,
        window: true,
        ..rules("RATIO_TO_REPORT", 1, 1)
    },
    rules("LISTAGG", 1, 2),
    rules("MAX_BY", 2, 3),
    rules("MIN_BY", 2, 3),
    rules("ARRAY_UNION_AGG", 1, 1),
    rules("PERCENTILE_DISC", 1, usize::MAX),
    without_distinct("MODE"),
    without_distinct("BOOLAND_AGG"),
    without_distinct("BOOLOR_AGG"),
    without_distinct("BOOLXOR_AGG"),
    Rules {
        frames: true,
        ..without_distinct("COUNT_IF")
    },
];

/// The name of the function that `f` calls, if it isn't quoted or qualified.
fn name_of(f: &Function) -> Option<&Ident> {
    match f.name.0.as_slice() {
        [ObjectNamePart::Identifier(name)] if name.quote_style.is_none() => Some(name),
        _ => None,
    }
}

/// Fails a statement with a call that Snowflake doesn't compile.
///
/// # Errors
/// - `000938` and `000939` for the number of arguments;
/// - `001014` for a `DISTINCT` that the function doesn't take;
/// - `002303` for a window that isn't the whole partition;
/// - `002074` for a `PERCENTILE_DISC` without one `ORDER BY` element;
/// - `002024` for a `LISTAGG(DISTINCT …)` ordered by something else.
pub(crate) fn check(statement: &Statement) -> SfResult<()> {
    let found = visit_expressions(statement, |expr| match expr {
        Expr::Function(f) => match check_call(f) {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        },
        _ => ControlFlow::Continue(()),
    });
    match found {
        ControlFlow::Break(e) => Err(e),
        ControlFlow::Continue(()) => Ok(()),
    }
}

fn at(code: &str, sqlstate: &str, location: Location, what: &str) -> SfError {
    let (line, position) = (location.line, location.column.saturating_sub(1));
    SfError::new(
        code,
        sqlstate,
        format!("SQL compilation error: error line {line} at position {position}\n{what}"),
    )
}

fn check_call(f: &Function) -> SfResult<()> {
    let Some(name) = name_of(f) else {
        return Ok(());
    };
    let Some(rules) = ALL.iter().find(|r| name.value.eq_ignore_ascii_case(r.name)) else {
        return Ok(());
    };
    let FunctionArguments::List(list) = &f.args else {
        return Ok(());
    };
    let args: Vec<String> = list.args.iter().map(ToString::to_string).collect();
    let (got, args) = (args.len(), args.join(", "));
    let start = name.span.start;
    let shown = rules.name;
    // It is a division by a `SUM` on Snowflake too.
    let counted = if shown == "RATIO_TO_REPORT" {
        "SUM"
    } else {
        shown
    };
    if got < rules.least {
        let expected = rules.least;
        let what = format!(
            "not enough arguments for function [{counted}({args})], expected {expected}, got {got}"
        );
        return Err(at("000938", "22023", start, &what));
    }
    if got > rules.most {
        let expected = rules.most;
        let what = format!(
            "too many arguments for function [{counted}({args})] expected {expected}, got {got}"
        );
        return Err(at("000939", "22023", start, &what));
    }
    let distinct = list.duplicate_treatment == Some(DuplicateTreatment::Distinct);
    if distinct && !rules.distinct {
        return Err(SfError::new(
            "001014",
            "42601",
            format!(
                "SQL compilation error:\ninvalid use of 'distinct' for function '{shown}(DISTINCT {})'",
                args.to_uppercase()
            ),
        ));
    }
    if shown == "PERCENTILE_DISC" && f.within_group.len() != 1 {
        return Err(SfError::new(
            "002074",
            "42601",
            "SQL compilation error:\nFunction PERCENTILE_DISC requires a WITHIN GROUP clause containing a single order by element.",
        ));
    }
    if shown == "LISTAGG"
        && distinct
        && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(value))) = list.args.first()
        && let Some(key) = f.within_group.iter().find(|k| !derived(&k.expr, value))
    {
        return Err(SfError::new(
            "002024",
            "42601",
            format!(
                "SQL compilation error:\n[{}] is not a valid order by expression",
                key.expr.to_string().to_uppercase()
            ),
        ));
    }
    if rules.window && f.over.is_none() {
        return Err(SfError::new(
            "002064",
            "42601",
            format!(
                "SQL compilation error:\nMissing window specification for function [{shown}({})].",
                args.to_uppercase()
            ),
        ));
    }
    if let (Some(named), Some(WindowType::WindowSpec(window))) = (rules.ordered, &f.over) {
        if window.order_by.is_empty() {
            return Err(SfError::new(
                "002061",
                "42601",
                format!(
                    "SQL compilation error:\nWindow function type [{named}] requires ORDER BY in window specification."
                ),
            ));
        }
        if distinct {
            let what = "distinct cannot be used with a window frame or an order.";
            return Err(at("002336", "42601", start, what));
        }
    }
    if !rules.frames
        && let Some(WindowType::WindowSpec(window)) = &f.over
        && let Some(kind) = part_of(window, rules.ordered.is_some())
    {
        let what = format!("{kind} window frame unsupported for function {shown}");
        return Err(at("002303", "0A000", start, &what));
    }
    Ok(())
}

/// Whether `sql` can have a call whose argument [`rewrite`] copies.
pub(crate) fn copies_in(sql: &str) -> bool {
    let sql = sql.to_ascii_lowercase();
    ["ratio_to_report", "percentile_disc"]
        .iter()
        .any(|name| sql.contains(name))
}

/// The columns of `expr` that are written with a table, as the table's name and the
/// column's.
fn qualified(expr: &Expr) -> Vec<[String; 2]> {
    let mut found = Vec::new();
    let _ = visit_expressions(expr, |e| {
        if let Expr::CompoundIdentifier(ids) = e
            && let [.., table, column] = ids.as_slice()
        {
            found.push([table, column].map(|id| {
                let mut id = id.clone();
                crate::query::canon_ident(&mut id);
                id.value
            }));
        }
        ControlFlow::<()>::Continue(())
    });
    found
}

/// `expr` with its columns by their own names, unquoted ones in upper case, and
/// without parentheses, so that two ways to write one expression are equal.
fn plain(expr: &Expr) -> Expr {
    let mut expr = expr.clone();
    let _ = visit_expressions_mut(&mut expr, |e| {
        if let Expr::CompoundIdentifier(ids) = e
            && let Some(name) = ids.pop()
        {
            *e = Expr::Identifier(name);
        }
        match e {
            Expr::Identifier(id) => crate::query::canon_ident(id),
            Expr::Function(f) => {
                for part in &mut f.name.0 {
                    if let ObjectNamePart::Identifier(id) = part {
                        crate::query::canon_ident(id);
                    }
                }
            }
            Expr::Nested(inner) => {
                let inner = std::mem::replace(inner.as_mut(), Expr::value(Value::Null));
                *e = inner;
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    expr
}

/// Whether `key` has one value for each value of `value`: it reads nothing else.
fn derived(key: &Expr, value: &Expr) -> bool {
    let of_value = qualified(value);
    let other_table = qualified(key).into_iter().any(|[table, column]| {
        let mut same_name = of_value.iter().filter(|[_, c]| *c == column).peekable();
        same_name.peek().is_some() && same_name.all(|[t, _]| *t != table)
    });
    if other_table {
        return false;
    }
    let value = &plain(value);
    let mut key = plain(key);
    let _ = visit_expressions_mut(&mut key, |e| {
        if e == value {
            *e = Expr::value(Value::Null);
        }
        ControlFlow::<()>::Continue(())
    });
    visit_expressions(&key, |e| match e {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_continue()
}

/// What Snowflake calls a window that isn't always the whole partition. A function
/// that needs an order (`needs_order`) can have that without a frame.
fn part_of(window: &WindowSpec, needs_order: bool) -> Option<&'static str> {
    use WindowFrameBound::{Following, Preceding};
    let Some(frame) = &window.window_frame else {
        return (!needs_order && !window.order_by.is_empty()).then_some("Cumulative");
    };
    let first = matches!(frame.start_bound, Preceding(None));
    let last = matches!(frame.end_bound, Some(Following(None)));
    match (first, last) {
        (true, true) => None,
        (false, false) => Some("Sliding"),
        _ => Some("Cumulative"),
    }
}

/// `expr`, a call whose name is in lower case, as the engine's function:
///
/// - `COUNT_IF(c)` is `SUM(IFF(c, 1, 0))` on Snowflake too, which gives NULL for
///   no rows.
/// - `LISTAGG(x, d) WITHIN GROUP (ORDER BY a DESC, b)` is
///   `snowmock_listagg(x, d, ' dfal', a, b)`, and `PERCENTILE_DISC(p) WITHIN GROUP
///   (ORDER BY x)` is `snowmock_percentile_disc(x, p, ' al', x)`. The text says
///   how the arguments after it order the rows: `D` before anything else for a
///   `DISTINCT`, then for each key whether it ascends or descends, and has NULLs
///   first or last. As arguments the keys work in a window too.
/// - `RATIO_TO_REPORT(x) OVER (…)` is `x / NULLIF(SUM(x) OVER (…), 0)`, without the
///   order of the window, which Snowflake ignores.
/// - A `DISTINCT` in `MAX_BY`, `MIN_BY` and `ARRAY_UNION_AGG` changes nothing.
pub(crate) fn rewrite(expr: &mut Expr) {
    let Expr::Function(f) = expr else {
        return;
    };
    let Some(name) = name_of(f).map(|name| name.value.clone()) else {
        return;
    };
    let FunctionArguments::List(list) = &mut f.args else {
        return;
    };
    if !list.clauses.is_empty() {
        return;
    }
    match name.as_str() {
        "ratio_to_report" => {
            let [FunctionArg::Unnamed(FunctionArgExpr::Expr(value))] = list.args.as_slice() else {
                return;
            };
            let value = value.clone();
            if let Some(WindowType::WindowSpec(window)) = &mut f.over {
                window.order_by.clear();
                window.window_frame = None;
            }
            f.name = ObjectName::from(vec![Ident::new("sum")]);
            let sum = std::mem::replace(expr, Expr::value(Value::Null));
            let sum = call(
                "nullif",
                vec![sum, Expr::value(Value::Number("0".into(), false))],
            );
            *expr = Expr::Nested(Box::new(Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(value))),
                op: BinaryOperator::Divide,
                right: Box::new(sum),
            }));
        }
        "max_by" | "min_by" | "array_union_agg" => {
            list.duplicate_treatment = None;
        }
        "count_if" => {
            let condition = std::mem::take(&mut list.args).into_iter();
            let condition = condition.filter_map(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
                _ => None,
            });
            let number = |n: &str| Expr::value(Value::Number(n.into(), false));
            let args = condition.chain([number("1"), number("0")]).collect();
            list.args = vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(call(
                "iff", args,
            )))];
            f.name = ObjectName::from(vec![Ident::new("sum")]);
        }
        "listagg" => {
            let distinct = list.duplicate_treatment.take() == Some(DuplicateTreatment::Distinct);
            if list.args.len() == 1 {
                list.args.push(text(""));
            }
            let keys = std::mem::take(&mut f.within_group);
            list.args.extend(ordered(distinct, keys));
            f.name = ObjectName::from(vec![Ident::new("snowmock_listagg")]);
        }
        "percentile_disc" => {
            let keys = std::mem::take(&mut f.within_group);
            if let Some(key) = keys.first() {
                let value = FunctionArg::Unnamed(FunctionArgExpr::Expr(key.expr.clone()));
                list.args.insert(0, value);
            }
            list.args.extend(ordered(false, keys));
            f.name = ObjectName::from(vec![Ident::new("snowmock_percentile_disc")]);
        }
        // `array_agg(x ORDER BY y)` is how the engine writes it.
        "array_agg" if !f.within_group.is_empty() => {
            let keys = std::mem::take(&mut f.within_group);
            list.clauses.push(FunctionArgumentClause::OrderBy(keys));
        }
        _ => {}
    }
}

fn text(text: &str) -> FunctionArg {
    FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::value(
        Value::SingleQuotedString(text.into()),
    )))
}

/// The arguments that say how rows are ordered, and those they are ordered by.
fn ordered(distinct: bool, keys: Vec<OrderByExpr>) -> Vec<FunctionArg> {
    let mut how = String::from(if distinct { "D" } else { " " });
    let mut args = Vec::new();
    for key in keys {
        let descends = key.options.sort == Some(OrderBySort::Desc);
        // NULLs are the largest values.
        let nulls_first = key.options.nulls_first.unwrap_or(descends);
        how.push(if descends { 'd' } else { 'a' });
        how.push(if nulls_first { 'f' } else { 'l' });
        args.push(FunctionArg::Unnamed(FunctionArgExpr::Expr(key.expr)));
    }
    args.insert(0, text(&how));
    args
}
