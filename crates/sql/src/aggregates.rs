//! Snowflake's aggregates, and a few other functions, that the engine doesn't have:
//! what Snowflake refuses about them while it compiles a statement, and how they are written for the
//! engine (`snowmock_exec`'s `collecting.rs`). Recorded 2026-12-26.

use std::ops::ControlFlow;

use crate::walk::{Visit, visit_expressions, visit_expressions_mut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    BinaryOperator, CastKind, DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentClause, FunctionArguments, Ident, ObjectName, ObjectNamePart, OrderByExpr,
    OrderBySort, Query, Select, SelectItem, SetExpr, TableFactor, UnaryOperator, Value, Visitor,
    WindowFrameBound, WindowSpec, WindowType,
};
use sqlparser::tokenizer::Location;

use crate::query::call;

/// The windows that a function can have.
#[derive(Clone, Copy)]
enum Over {
    /// None, or whole partitions.
    Whole,
    /// None, or any.
    Any,
    /// It needs one, of any kind.
    Needed,
    /// It needs one with an order and no frame. Snowflake's message about a missing
    /// order names this function.
    Ordered(&'static str),
    /// None: it is a function of a row.
    Never,
}

/// What a call of a function can be.
struct Rules {
    name: &'static str,
    least: usize,
    most: usize,
    distinct: bool,
    over: Over,
}

const fn rules(name: &'static str, least: usize, most: usize, over: Over) -> Rules {
    Rules {
        name,
        least,
        most,
        distinct: true,
        over,
    }
}

const fn without_distinct(name: &'static str, over: Over) -> Rules {
    Rules {
        distinct: false,
        ..rules(name, 1, 1, over)
    }
}

const ALL: [Rules; 27] = [
    rules("HASH_AGG", 1, usize::MAX, Over::Whole),
    rules("BITMAP_CONSTRUCT_AGG", 1, 1, Over::Whole),
    rules("BITMAP_OR_AGG", 1, 1, Over::Whole),
    rules("BITMAP_AND_AGG", 1, 1, Over::Whole),
    rules("LISTAGG", 1, 2, Over::Whole),
    rules("MAX_BY", 2, 3, Over::Whole),
    rules("MIN_BY", 2, 3, Over::Whole),
    rules("ARRAY_UNION_AGG", 1, 1, Over::Whole),
    rules("PERCENTILE_DISC", 1, usize::MAX, Over::Whole),
    rules("PERCENTILE_CONT", 1, usize::MAX, Over::Whole),
    without_distinct("MODE", Over::Whole),
    without_distinct("BOOLAND_AGG", Over::Whole),
    without_distinct("BOOLOR_AGG", Over::Whole),
    without_distinct("BOOLXOR_AGG", Over::Whole),
    without_distinct("COUNT_IF", Over::Any),
    rules("RATIO_TO_REPORT", 1, 1, Over::Needed),
    rules(
        "CONDITIONAL_TRUE_EVENT",
        1,
        1,
        Over::Ordered("CONDITIONAL_TRUE_EVENT"),
    ),
    rules("CONDITIONAL_CHANGE_EVENT", 1, 1, Over::Ordered("LAG")),
    rules("SEQ1", 0, 1, Over::Never),
    rules("SEQ2", 0, 1, Over::Never),
    rules("SEQ4", 0, 1, Over::Never),
    rules("SEQ8", 0, 1, Over::Never),
    rules("UNIFORM", 3, 3, Over::Never),
    rules("ZIPF", 3, 3, Over::Never),
    rules("RANDSTR", 2, 2, Over::Never),
    rules("NORMAL", 2, 3, Over::Never),
    without_distinct("SYSTEM$TYPEOF", Over::Never),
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
/// - `002024` for a `LISTAGG(DISTINCT …)` ordered by something else;
/// - `001080` for a `*` over nothing but a `GENERATOR`;
/// - `002014` for a call that a `VALUES` list takes not ([`crate::values_calls`]).
pub(crate) fn check(statement: &impl Visit) -> SfResult<()> {
    match statement.visit(&mut Check::default()) {
        ControlFlow::Break(e) => Err(e),
        ControlFlow::Continue(()) => Ok(()),
    }
}

#[derive(Default)]
struct Check {
    /// Where the `SELECT`s that sample a `GENERATOR` begin.
    wrappers: Vec<Location>,
}

impl Visitor for Check {
    type Break = SfError;

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        match expr {
            Expr::Function(f) => match check_call(f) {
                Ok(()) => ControlFlow::Continue(()),
                Err(e) => ControlFlow::Break(e),
            },
            _ => ControlFlow::Continue(()),
        }
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<SfError> {
        let SetExpr::Values(values) = query.body.as_ref() else {
            return ControlFlow::Continue(());
        };
        crate::values_calls::check(&values.rows)
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<SfError> {
        if let Some(select) = crate::sample::is_wrapper(factor) {
            self.wrappers.push(select.select_token.0.span.start);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<SfError> {
        if self.wrappers.contains(&select.select_token.0.span.start) {
            return ControlFlow::Continue(());
        }
        // A sampled `GENERATOR` has no column either.
        let without_columns = |relation: &TableFactor| {
            is_generator(relation) || crate::sample::is_wrapper(relation).is_some()
        };
        let only_generators = !select.from.is_empty()
            && select.from.iter().all(|from| {
                without_columns(&from.relation)
                    && from.joins.iter().all(|j| without_columns(&j.relation))
            });
        let all_columns = |item: &SelectItem| {
            matches!(
                item,
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
            )
        };
        if only_generators && select.projection.iter().all(all_columns) {
            let start = select.select_token.0.span.start;
            let what = "SELECT with no columns";
            return ControlFlow::Break(at("001080", "42601", start, what));
        }
        ControlFlow::Continue(())
    }
}

/// Whether `factor` is a `TABLE(GENERATOR(…))`, which has no column.
pub(crate) fn is_generator(factor: &TableFactor) -> bool {
    matches!(factor, TableFactor::TableFunction { expr: Expr::Function(f), .. }
        if name_of(f).is_some_and(|name| name.value.eq_ignore_ascii_case("generator")))
}

fn at(code: &str, sqlstate: &str, location: Location, what: &str) -> SfError {
    let (line, position) = (location.line, location.column.saturating_sub(1));
    SfError::new(
        code,
        sqlstate,
        format!("SQL compilation error: error line {line} at position {position}\n{what}"),
    )
}

/// The other names of aggregates, each with the one that snowmock goes by
/// (recorded 2026-12-27). A result column keeps the name as written.
const OTHER_NAMES: [(&str, &str); 12] = [
    ("approximate_count_distinct", "approx_count_distinct"),
    ("arrayagg", "array_agg"),
    ("bit_and_agg", "bitand_agg"),
    ("bit_andagg", "bitand_agg"),
    ("bitandagg", "bitand_agg"),
    ("bit_or_agg", "bitor_agg"),
    ("bit_oragg", "bitor_agg"),
    ("bitoragg", "bitor_agg"),
    ("bit_xor_agg", "bitxor_agg"),
    ("bit_xoragg", "bitxor_agg"),
    ("bitxoragg", "bitxor_agg"),
    ("objectagg", "object_agg"),
];

/// The name that the aggregate `name` is another of, in lower case.
pub(crate) fn canonical(name: &str) -> Option<&'static str> {
    let found = OTHER_NAMES
        .iter()
        .find(|(other, _)| name.eq_ignore_ascii_case(other));
    found.map(|(_, canonical)| *canonical)
}

/// Gives a call by another name of an aggregate the one that the engine knows.
pub(crate) fn rename(expr: &mut Expr) {
    let Expr::Function(f) = expr else {
        return;
    };
    if let [ObjectNamePart::Identifier(name)] = f.name.0.as_mut_slice()
        && let Some(canonical) = canonical(&name.value)
    {
        canonical.clone_into(&mut name.value);
    }
}

/// The refusal of `MEDIAN(DISTINCT x)`, `VARIANCE(DISTINCT x)` and
/// `REGR_COUNT(DISTINCT y, x)`; `VAR_SAMP`, `VAR_POP` and the like take it (recorded 2027-01-01, #1716).
fn check_distinct_of_one(name: &Ident, f: &Function) -> SfResult<()> {
    let FunctionArguments::List(list) = &f.args else {
        return Ok(());
    };
    if list.duplicate_treatment != Some(DuplicateTreatment::Distinct) {
        return Ok(());
    }
    // `REGR_COUNT` takes none either, with its two arguments (recorded 2027-01-02).
    if let [y, x] = list.args.as_slice()
        && name.value.eq_ignore_ascii_case("regr_count")
    {
        return Err(SfError::new(
            "001014",
            "42601",
            format!(
                "SQL compilation error:\ninvalid use of 'distinct' for function 'REGR_COUNT(DISTINCT {})'",
                format!("{y}, {x}").to_uppercase()
            ),
        ));
    }
    let [argument] = list.args.as_slice() else {
        return Ok(());
    };
    if name.value.eq_ignore_ascii_case("median") {
        return Err(SfError::new(
            "001014",
            "42601",
            format!(
                "SQL compilation error:\ninvalid use of 'distinct' for function 'MEDIAN(DISTINCT {})'",
                argument.to_string().to_uppercase()
            ),
        ));
    }
    if name.value.eq_ignore_ascii_case("variance") {
        return Err(SfError::new(
            "000002",
            "0A000",
            "Unsupported feature 'VARIANCE(DISTINCT)'.",
        ));
    }
    Ok(())
}

/// `000939` for `TO_CHAR` or `TO_VARCHAR` of a written `NULL` with a format: the
/// untyped `NULL` takes none (recorded 2026-12-31).
fn check_format_of_null(name: &Ident, f: &Function) -> SfResult<()> {
    let shown = name.value.to_ascii_uppercase();
    let FunctionArguments::List(list) = &f.args else {
        return Ok(());
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(value)), format] = list.args.as_slice() else {
        return Ok(());
    };
    let mut value = value;
    while let Expr::Nested(inner) = value {
        value = inner;
    }
    let null = matches!(value, Expr::Value(v) if v.value == Value::Null);
    if !null || !matches!(shown.as_str(), "TO_CHAR" | "TO_VARCHAR") {
        return Ok(());
    }
    let what =
        format!("too many arguments for function [{shown}(NULL, {format})] expected 1, got 2");
    Err(at("000939", "22023", name.span.start, &what))
}

fn check_call(f: &Function) -> SfResult<()> {
    let Some(name) = name_of(f) else {
        return Ok(());
    };
    check_format_of_null(name, f)?;
    check_distinct_of_one(name, f)?;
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
    if (shown == "PERCENTILE_CONT" || shown == "PERCENTILE_DISC")
        && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(percentile))) = list.args.first()
        && let Some(found) = computed(percentile)
    {
        return Err(SfError::new(
            "001015",
            "22023",
            format!(
                "SQL compilation error:\nargument 0 to function {shown} needs to be constant, found '{found}'"
            ),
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
    check_window(rules, f.over.as_ref(), distinct, &args, start)
}

/// How a percentile that isn't a written constant is shown, or `None` if it is
/// taken. Snowflake refuses every expression (recorded 2026-12-27). `CAST(x AS t)`
/// is taken here, because a block writes the value of a number variable that way.
fn computed(share: &Expr) -> Option<String> {
    match share {
        Expr::Nested(inner) => computed(inner),
        Expr::Cast {
            kind: CastKind::DoubleColon,
            expr,
            data_type,
            ..
        } => Some(format!("CAST({expr} AS {data_type})")),
        Expr::Cast {
            kind: CastKind::TryCast,
            ..
        }
        | Expr::Case { .. }
        | Expr::Ceil { .. }
        | Expr::Floor { .. }
        | Expr::Subquery(_)
        | Expr::BinaryOp { .. }
        | Expr::Function(_) => Some(share.to_string().to_uppercase()),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => Some(format!("UNARY PLUS({expr})")),
        Expr::Value(value) => match &value.value {
            Value::SingleQuotedString(_) | Value::Null => Some(share.to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// Fails for a window that the function of `rules` can't have, or for none if it
/// needs one.
fn check_window(
    rules: &Rules,
    over: Option<&WindowType>,
    distinct: bool,
    args: &str,
    start: Location,
) -> SfResult<()> {
    let shown = rules.name;
    let compile = |code: &str, what: String| {
        let message = format!("SQL compilation error:\n{what}");
        Err(SfError::new(code, "42601", message))
    };
    let window = match (rules.over, over) {
        (Over::Never, Some(_)) => {
            let what = format!("Invalid function type [{shown}] for window function.");
            return compile("002060", what);
        }
        (Over::Needed | Over::Ordered(_), None) => {
            let args = args.to_uppercase();
            let what = format!("Missing window specification for function [{shown}({args})].");
            return compile("002064", what);
        }
        (Over::Whole | Over::Ordered(_), Some(WindowType::WindowSpec(window))) => window,
        _ => return Ok(()),
    };
    let needs_order = if let Over::Ordered(named) = rules.over {
        if window.order_by.is_empty() {
            let what = format!(
                "Window function type [{named}] requires ORDER BY in window specification."
            );
            return compile("002061", what);
        }
        if distinct {
            let what = "distinct cannot be used with a window frame or an order.";
            return Err(at("002336", "42601", start, what));
        }
        true
    } else {
        false
    };
    if let Some(kind) = part_of(window, needs_order) {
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

/// The name of `SUM` in a `RATIO_TO_REPORT` of a value that is new each time it is computed. The
/// rewrite writes the value twice, so the engine has to take the copies for one written call.
pub const COPIED_SUM: &str = "snowmock_ratio_sum";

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
            let sum = if crate::query::has_new_values(&value) {
                COPIED_SUM
            } else {
                "sum"
            };
            f.name = ObjectName::from(vec![Ident::new(sum)]);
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
        // The engine has no `WITHIN GROUP` in a window: it is the aggregate of
        // the key and the percentile there.
        "percentile_cont" if f.over.is_some() && f.within_group.len() == 1 => {
            let [FunctionArg::Unnamed(FunctionArgExpr::Expr(percentile))] =
                list.args.as_mut_slice()
            else {
                return;
            };
            let key = &f.within_group[0];
            if key.options.sort == Some(OrderBySort::Desc) {
                // Down to a share is up to the rest of it.
                let Some(rest) = rest_of(percentile) else {
                    return;
                };
                *percentile = rest;
            }
            let value = FunctionArg::Unnamed(FunctionArgExpr::Expr(key.expr.clone()));
            list.args.insert(0, value);
            f.within_group.clear();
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
        "array_agg" | crate::query::UNIQUE_AGG if !f.within_group.is_empty() => {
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

/// One less the number `share`, written out: itself if it is no share from 0 to
/// 1, which the function refuses; `None` if it isn't a number.
fn rest_of(share: &Expr) -> Option<Expr> {
    if let Expr::Nested(inner) = share {
        return rest_of(inner);
    }
    // A constant is cast to its own type, which `1 - share` has too.
    if let Expr::Cast { expr, .. } = share {
        let mut cast = share.clone();
        if let Expr::Cast { expr: inner, .. } = &mut cast {
            **inner = rest_of(expr)?;
        }
        return Some(cast);
    }
    let Expr::Value(value) = share else {
        return None;
    };
    let Value::Number(text, long) = &value.value else {
        return None;
    };
    let (whole, part) = text.split_once('.').unwrap_or((text, ""));
    let places = u32::try_from(part.len()).ok()?;
    let unit = 10_u128.checked_pow(places)?;
    let digits: u128 = format!("{whole}{part}").parse().ok()?;
    let Some(rest) = unit.checked_sub(digits) else {
        return Some(share.clone());
    };
    let mut text = (rest / unit).to_string();
    if places > 0 {
        let width = part.len();
        text = format!("{text}.{:0width$}", rest % unit);
    }
    Some(Expr::value(Value::Number(text.parse().ok()?, *long)))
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
