//! Calls that the engine reads otherwise than Snowflake.

use std::collections::HashSet;
use std::sync::LazyLock;

use snowmock_core::SfError;
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments, Ident,
    NullTreatment, ObjectNamePart, Select, SelectItem, UnaryOperator, Value, WindowFrame,
    WindowFrameBound, WindowFrameUnits, WindowType,
};

/// The function that a call becomes that Snowflake refuses for its name. The first
/// argument is the name and the second one of the forms below; the engine plans the
/// others before it fails, as Snowflake reports a column that doesn't exist first.
pub const UNKNOWN: &str = "snowmock_unknown";

/// The engine function that gives the value column of an `UNPIVOT`.
pub const UNPIVOT: &str = "snowmock_unpivot";

/// A call of a function that Snowflake doesn't have.
pub const CALL: &str = "call";
/// The same with `OVER`.
pub const WINDOW: &str = "window";
/// A call of one of [`WINDOW_ONLY`] without `OVER`.
pub const NO_WINDOW: &str = "no window";
/// `ROW` as an item of a select list.
pub const ITEM: &str = "item";

/// Functions that need an `OVER` and are no aggregates in the engine either.
pub const WINDOW_ONLY: [&str; 8] = [
    "rank",
    "dense_rank",
    "row_number",
    "lag",
    "ntile",
    "lead",
    "percent_rank",
    "cume_dist",
];

/// The pattern of a `LIKE` that isn't a constant. The engine crate makes a call of
/// `REPLACE` of it that doubles its backslashes, if it is a string.
pub const LIKE_PATTERN: &str = "snowmock_like_pattern";

/// The pattern of a `LIKE` with an escape character other than the backslash,
/// and that character. The engine crate writes the pattern with the backslash,
/// which is the engine's only escape character.
pub const LIKE_ESCAPE: &str = "snowmock_like_escape";

/// The list of Snowflake's functions.
const REGISTRY: &str = include_str!("../../../registry/features.yaml");

/// Functions that Snowflake has and that the registry names in no entry of their
/// own.
const PARTLY_LISTED: [&str; 21] = [
    "datefromparts",
    "timefromparts",
    "timestamp_ltz_from_parts",
    "timestamp_ntz_from_parts",
    "timestamp_tz_from_parts",
    "timestampfromparts",
    "timestampltzfromparts",
    "timestampntzfromparts",
    "timestamptzfromparts",
    "bit_and",
    "bit_or",
    "bit_xor",
    "dayofmonth",
    "dayofweek",
    "dayofweekiso",
    "dayofyear",
    "row",
    "weekiso",
    "weekofyear",
    "yearofweek",
    "yearofweekiso",
];

/// The names of Snowflake's functions in the registry, in lower case.
fn listed() -> &'static HashSet<String> {
    static LISTED: LazyLock<HashSet<String>> = LazyLock::new(|| {
        let mut listed = HashSet::new();
        for line in REGISTRY.lines() {
            let Some((_, id)) = line.split_once("id: ") else {
                continue;
            };
            let id = id.trim_start_matches('\'');
            let Some(id) = id.strip_prefix("fn.") else {
                continue;
            };
            let id = id.split(['\'', ',']).next().unwrap_or(id);
            listed.insert(id.to_string());
            // Such as `LENGTH, LEN` or `HOUR / MINUTE / SECOND`. Others describe a form.
            let name = line
                .split_once("name: '")
                .and_then(|(_, name)| name.split_once('\''));
            let name = name.map_or("", |(name, _)| name);
            if !name.contains(['(', '[', '<']) {
                let names = name
                    .split([',', '/'])
                    .map(str::trim)
                    .filter(|name| !name.is_empty());
                for name in names.map(str::to_ascii_lowercase) {
                    // `TO_TIMESTAMP_` stands for one function for each type.
                    if name.ends_with('_') {
                        listed.extend(["ltz", "ntz", "tz"].map(|zone| format!("{name}{zone}")));
                    } else {
                        listed.insert(name);
                    }
                }
            }
        }
        listed
    });
    &LISTED
}

/// Whether Snowflake has the function `name` (in lower case) as far as snowmock
/// knows. The engine may lack it.
#[must_use]
pub fn is_function(name: &str) -> bool {
    listed().contains(name)
        || PARTLY_LISTED.contains(&name)
        || crate::aggregates::canonical(name).is_some()
        // Calls that snowmock writes.
        || name.starts_with("snowmock_")
}

/// `002139` for the function `name`.
#[must_use]
pub fn unknown_function(name: &str) -> SfError {
    let name = name.to_ascii_uppercase();
    SfError::new(
        "002139",
        "02000",
        format!("SQL compilation error:\nUnknown function {name}."),
    )
}

/// Makes a call that Snowflake refuses for its name one of [`UNKNOWN`]. The engine
/// has more functions, and needs some itself: `TRIM(s)` is its `btrim`. The name of
/// `function` is in lower case unless it is quoted.
pub(crate) fn refuse_unknown(function: &mut Function) {
    let [ObjectNamePart::Identifier(id)] = function.name.0.as_mut_slice() else {
        return;
    };
    // Snowflake's own functions have a quoted name in any case (recorded, #384).
    if id.quote_style.is_some() {
        let name = id.value.to_ascii_lowercase();
        if is_function(&name) {
            *id = Ident::new(name);
        }
    }
    // `GROUPING_ID` is another name for `GROUPING` with its arguments.
    if id.value == "grouping_id" {
        "grouping".clone_into(&mut id.value);
    }
    // The engine has aggregates of these names, which Snowflake doesn't.
    let two_numbers = ["bit_and", "bit_or", "bit_xor"].contains(&id.value.as_str());
    let form = match (is_function(&id.value), &function.over) {
        (true, Some(_)) if two_numbers => WINDOW,
        (true, None) if WINDOW_ONLY.contains(&id.value.as_str()) => NO_WINDOW,
        (true, _) => return,
        (false, None) => CALL,
        (false, Some(_)) => WINDOW,
    };
    refuse(function, form);
}

/// Refuses `ROW` where it is an item of the select list. It works elsewhere, as in
/// `(1, 2) = ROW(1, 2)`.
pub(crate) fn refuse_row(select: &mut Select) {
    for item in &mut select.projection {
        let (SelectItem::UnnamedExpr(item) | SelectItem::ExprWithAlias { expr: item, .. }) = item
        else {
            continue;
        };
        let mut expr = item;
        while let Expr::Nested(inner) = expr {
            expr = inner;
        }
        if let Expr::Function(function) = expr
            && let [ObjectNamePart::Identifier(id)] = function.name.0.as_slice()
            && id.value.eq_ignore_ascii_case("row")
        {
            refuse(function, ITEM);
        }
    }
}

/// Makes `function` a call of [`UNKNOWN`] in this `form`.
fn refuse(function: &mut Function, form: &str) {
    let name = function.name.0.iter().filter_map(ObjectNamePart::as_ident);
    let name = name.map(|id| id.value.clone()).collect();
    let mut args: Vec<_> = [name, form.to_string()]
        .map(|text| Expr::value(Value::SingleQuotedString(text)))
        .into();
    if let FunctionArguments::List(list) = &mut function.args {
        for arg in std::mem::take(&mut list.args) {
            if let FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))
            | FunctionArg::Named {
                arg: FunctionArgExpr::Expr(arg),
                ..
            }
            | FunctionArg::ExprNamed {
                arg: FunctionArgExpr::Expr(arg),
                ..
            } = arg
            {
                args.push(arg);
            }
        }
    }
    if let Expr::Function(call) = crate::query::call(UNKNOWN, args) {
        *function = call;
    }
}

/// `a [NOT] RLIKE b` and `a [NOT] REGEXP b` as calls of `regexp_like`.
pub(crate) fn regexp_operator(expr: &mut Expr) {
    let Expr::RLike {
        negated,
        expr: text,
        pattern,
        ..
    } = expr
    else {
        return;
    };
    let null = || Expr::value(Value::Null);
    let args = [text, pattern].map(|e| std::mem::replace(&mut **e, null()));
    let call = crate::query::call("regexp_like", args.into());
    *expr = if *negated {
        Expr::Nested(Box::new(Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr: Box::new(call),
        }))
    } else {
        call
    };
}

/// Writes the `pattern` of a `LIKE` for the engine, and takes its `ESCAPE` away
/// where the engine can't have it.
pub(crate) fn like_pattern(pattern: &mut Expr, escape_char: &mut Option<Box<Expr>>) {
    let Some(escape) = escape_char else {
        plain_backslashes(pattern);
        return;
    };
    // Snowflake takes a constant only; a column is left for the engine to refuse.
    let Expr::Value(value) = escape.as_ref() else {
        return;
    };
    if matches!(&value.value, Value::SingleQuotedString(c) if c == r"\") {
        return;
    }
    escaped_pattern(pattern, escape);
    *escape_char = None;
}

/// Makes `pattern` a call of [`LIKE_ESCAPE`].
fn escaped_pattern(pattern: &mut Expr, escape: &Expr) {
    if let Expr::Nested(inner) = pattern {
        return escaped_pattern(inner, escape);
    }
    let source = std::mem::replace(pattern, Expr::value(Value::Null));
    *pattern = crate::query::call(LIKE_ESCAPE, vec![source, escape.clone()]);
}

/// Escapes the backslashes of the `pattern` of a `LIKE` without `ESCAPE`: they
/// are plain text on Snowflake (recorded for constants and columns, #384) and escapes
/// in the engine.
pub(crate) fn plain_backslashes(pattern: &mut Expr) {
    use sqlparser::ast::DollarQuotedString;
    match pattern {
        Expr::Nested(inner) => plain_backslashes(inner),
        // The values of variables and binds come later.
        Expr::Value(value) if !matches!(value.value, Value::Placeholder(_)) => {
            if let Value::SingleQuotedString(text)
            | Value::DollarQuotedString(DollarQuotedString { value: text, .. }) =
                &mut value.value
            {
                *text = text.replace('\\', r"\\");
            }
        }
        _ => {
            let source = std::mem::replace(pattern, Expr::value(Value::Null));
            *pattern = crate::query::call(LIKE_PATTERN, vec![source]);
        }
    }
}

/// Whether `function` reads the whole partition where the query writes no frame.
/// The engine reads up to the current row, as for other functions.
fn reads_partition(function: &Function) -> bool {
    matches!(function.name.0.as_slice(), [ObjectNamePart::Identifier(id)]
        if ["first_value", "last_value", "nth_value"].contains(&id.value.as_str()))
}

/// Writes the frame that `function` has on Snowflake. Without an `ORDER BY` the
/// call fails in the engine, whatever its frame.
pub(crate) fn default_frame(function: &mut Function) {
    if reads_partition(function)
        && let Some(WindowType::WindowSpec(spec)) = &mut function.over
        && spec.window_frame.is_none()
    {
        spec.window_frame = Some(WindowFrame {
            units: WindowFrameUnits::Rows,
            start_bound: WindowFrameBound::Preceding(None),
            end_bound: Some(WindowFrameBound::Following(None)),
        });
    }
}

/// The clause that a call took which `expr` ends with: only there can the
/// window function's own be. Elsewhere in it, one is followed by `)` or `,`.
fn swallowed(expr: &mut Expr) -> Option<NullTreatment> {
    match expr {
        // A function with an `OVER` of its own keeps its clause.
        Expr::Function(f) if f.over.is_none() => f.null_treatment.take(),
        Expr::BinaryOp { right: last, .. }
        | Expr::UnaryOp { expr: last, .. }
        | Expr::IsDistinctFrom(_, last)
        | Expr::IsNotDistinctFrom(_, last)
        | Expr::Between { high: last, .. }
        | Expr::Like { pattern: last, .. }
        | Expr::ILike { pattern: last, .. }
        | Expr::RLike { pattern: last, .. } => swallowed(last),
        _ => None,
    }
}

/// Writes a window function's `IGNORE NULLS` or `RESPECT NULLS` after its
/// parentheses. Inside them, after a call (`f(g(x) IGNORE NULLS)`), the parser
/// takes it for `g`'s, which would be dropped (#581). So does the engine's when
/// it reads the statement again, for a cast that became a call.
///
/// It runs before the arguments are rewritten: they still are as written.
pub(crate) fn outer_null_treatment(function: &mut Function) {
    if function.over.is_none() || function.null_treatment.is_some() {
        return;
    }
    let FunctionArguments::List(list) = &mut function.args else {
        return;
    };
    let mut found = None;
    list.clauses.retain(|clause| match clause {
        FunctionArgumentClause::IgnoreOrRespectNulls(treatment) => {
            found = Some(*treatment);
            false
        }
        _ => true,
    });
    for arg in &mut list.args {
        if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = arg
            && found.is_none()
        {
            found = swallowed(expr);
        }
    }
    function.null_treatment = found;
}

/// Writes a whole number as the default of `LAG` or `LEAD` as a decimal. The
/// engine would read it as a 64-bit integer, whose digits say nothing about how
/// wide the column has to be (recorded, #862).
pub(crate) fn digits_of_default(function: &mut Function) {
    let [name] = function.name.0.as_slice() else {
        return;
    };
    let shift = name.as_ident().is_some_and(|name| {
        ["LAG", "LEAD"]
            .iter()
            .any(|shift| name.value.eq_ignore_ascii_case(shift))
    });
    let FunctionArguments::List(list) = &mut function.args else {
        return;
    };
    if let (true, Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(default)))) =
        (shift, list.args.get_mut(2))
    {
        let mut number = default;
        while let Expr::Nested(inner)
        | Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Plus,
            expr: inner,
        } = number
        {
            number = inner;
        }
        if let Expr::Value(value) = number
            && let Value::Number(digits, _) = &mut value.value
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            digits.push('.');
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// `text` after `change`.
    fn changed(text: &str, change: impl Fn(&mut Expr)) -> String {
        let dialect = sqlparser::dialect::SnowflakeDialect {};
        let parser = sqlparser::parser::Parser::new(&dialect);
        let mut expr = parser
            .try_with_sql(text)
            .and_then(|mut p| p.parse_expr())
            .unwrap();
        change(&mut expr);
        expr.to_string()
    }

    #[test]
    fn the_regexp_operators_are_calls() {
        for (text, call) in [
            ("a rlike 'b'", "regexp_like(a, 'b')"),
            ("a regexp 'b'", "regexp_like(a, 'b')"),
            ("a not rlike b", "(NOT regexp_like(a, b))"),
            ("a like 'b'", "a LIKE 'b'"),
        ] {
            assert_eq!(changed(text, regexp_operator), call);
        }
    }

    #[test]
    fn every_pattern_gets_its_backslashes_doubled() {
        for (text, pattern) in [
            (r"$$a\b$$", r"$$a\\b$$"),
            (r"($$a\b$$)", r"($$a\\b$$)"),
            ("a", "snowmock_like_pattern(a)"),
            ("a || b", "snowmock_like_pattern(a || b)"),
            ("1", "1"),
            ("NULL", "NULL"),
            ("$v", "snowmock_like_pattern($v)"),
        ] {
            assert_eq!(changed(text, plain_backslashes), pattern);
        }
    }

    #[test]
    fn only_the_value_functions_get_a_frame() {
        let frame = |text| {
            changed(text, |e| {
                if let Expr::Function(f) = e {
                    default_frame(f);
                }
            })
        };
        assert_eq!(
            frame("last_value(a) over (order by b)"),
            "last_value(a) OVER (ORDER BY b ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)"
        );
        for text in [
            "sum(a) OVER (ORDER BY b)",
            "last_value(a)",
            "last_value(a) OVER (ORDER BY b ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)",
        ] {
            assert_eq!(frame(text), text);
        }
    }

    #[test]
    fn functions_that_snowflake_lacks_are_refused() {
        let refuse = |text| {
            changed(text, |e| {
                if let Expr::Function(f) = e {
                    refuse_unknown(f);
                }
            })
        };
        for (text, call) in [
            (
                "strpos(a, 'b')",
                "snowmock_unknown('strpos', 'call', a, 'b')",
            ),
            (
                "var(distinct a) over (order by b)",
                "snowmock_unknown('var', 'window', a)",
            ),
            ("foo()", "snowmock_unknown('foo', 'call')"),
            ("foo(x => 1)", "snowmock_unknown('foo', 'call', 1)"),
            ("foo(*)", "snowmock_unknown('foo', 'call')"),
            ("rank()", "snowmock_unknown('rank', 'no window')"),
            ("rank() OVER (ORDER BY a)", "rank() OVER (ORDER BY a)"),
            (r#""UPPER"(a)"#, "upper(a)"),
            (r#""Upper"(a)"#, "upper(a)"),
            (r#""FOO"(a)"#, "snowmock_unknown('FOO', 'call', a)"),
            ("row(a, b)", "row(a, b)"),
            ("position(a, b)", "position(a, b)"),
            ("snowmock_neg(a)", "snowmock_neg(a)"),
        ] {
            assert_eq!(refuse(text), call);
        }
    }

    #[test]
    fn the_registry_lists_functions() {
        for name in [
            "position",
            "substring",
            "len",
            "year",
            "to_timestamp",
            "current_version",
            "rlike",
            "listagg",
            "startswith",
            "editdistance",
            "to_timestamp_ntz",
            "try_to_timestamp_tz",
            "as_timestamp_ltz",
            "is_timestamp_ntz",
        ] {
            assert!(is_function(name), "{name}");
        }
        for name in [
            "btrim",
            "instr",
            "string_agg",
            "datepart",
            "list_sum",
            "",
            "foo",
            "to_timestamp_",
        ] {
            assert!(!is_function(name), "{name}");
        }
    }
}
