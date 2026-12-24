//! Calls that the engine reads otherwise than Snowflake.

use std::collections::HashSet;
use std::sync::LazyLock;

use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart, UnaryOperator,
    Value, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowType,
};

/// The function that a call of one that Snowflake doesn't have becomes. Its first
/// argument is the name; the engine plans the others before it fails, as Snowflake
/// reports a column that doesn't exist first.
pub const UNKNOWN: &str = "snowmock_unknown";

/// The list of Snowflake's functions.
const REGISTRY: &str = include_str!("../../../registry/features.yaml");

/// Functions that Snowflake has and that the registry names in no entry of their
/// own.
const PARTLY_LISTED: [&str; 11] = [
    "bit_and",
    "bit_or",
    "bit_xor",
    "dayofmonth",
    "dayofweek",
    "dayofweekiso",
    "dayofyear",
    "weekiso",
    "weekofyear",
    "yearofweek",
    "yearofweekiso",
];

/// Functions of the engine that may or may not exist on Snowflake. They run until
/// that is recorded (#384).
const NOT_RECORDED: [&str; 92] = [
    "approx_percentile_cont_with_weight",
    "array_add",
    "array_any_value",
    "array_avg",
    "array_concat",
    "array_dims",
    "array_distance",
    "array_element",
    "array_empty",
    "array_extract",
    "array_has",
    "array_has_all",
    "array_has_any",
    "array_indexof",
    "array_intersect",
    "array_join",
    "array_ndims",
    "array_normalize",
    "array_pop_back",
    "array_pop_front",
    "array_positions",
    "array_product",
    "array_push_back",
    "array_push_front",
    "array_remove_all",
    "array_remove_n",
    "array_replace",
    "array_replace_all",
    "array_replace_n",
    "array_resize",
    "array_scale",
    "array_subtract",
    "array_union",
    "arrow_field",
    "arrow_metadata",
    "arrow_try_cast",
    "cast_to_type",
    "element_at",
    "list_add",
    "list_any_value",
    "list_avg",
    "list_cat",
    "list_compact",
    "list_concat",
    "list_contains",
    "list_dims",
    "list_distance",
    "list_distinct",
    "list_element",
    "list_empty",
    "list_except",
    "list_extract",
    "list_has",
    "list_has_all",
    "list_has_any",
    "list_indexof",
    "list_intersect",
    "list_join",
    "list_length",
    "list_max",
    "list_ndims",
    "list_normalize",
    "list_pop_back",
    "list_pop_front",
    "list_position",
    "list_positions",
    "list_prepend",
    "list_product",
    "list_push_back",
    "list_push_front",
    "list_remove",
    "list_remove_all",
    "list_remove_n",
    "list_repeat",
    "list_replace",
    "list_replace_all",
    "list_replace_n",
    "list_resize",
    "list_reverse",
    "list_scale",
    "list_slice",
    "list_subtract",
    "list_sum",
    "list_to_string",
    "list_union",
    "list_zip",
    "make_list",
    "map_extract",
    "map_values",
    "try_cast_to_type",
    "union_extract",
    "with_metadata",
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
                listed.extend(names.map(str::to_ascii_lowercase));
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
        || NOT_RECORDED.contains(&name)
        // Calls that snowmock writes.
        || name.starts_with("snowmock_")
}

/// Makes a call of a function that Snowflake doesn't have one of [`UNKNOWN`]. The
/// engine has more functions, and needs some itself: `TRIM(s)` is its `btrim`. The
/// name of `function` is in lower case.
pub(crate) fn refuse_unknown(function: &mut Function) {
    let [ObjectNamePart::Identifier(id)] = function.name.0.as_slice() else {
        return;
    };
    if is_function(&id.value) {
        return;
    }
    let mut args = vec![Expr::value(Value::SingleQuotedString(id.value.clone()))];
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

/// Escapes the backslashes of the `pattern` of a `LIKE` without `ESCAPE`: they
/// are plain text on Snowflake (recorded for constants, #384) and escapes in the
/// engine.
pub(crate) fn plain_backslashes(pattern: &mut Expr) {
    use sqlparser::ast::DollarQuotedString;
    match pattern {
        Expr::Nested(inner) => plain_backslashes(inner),
        Expr::Tuple(patterns) => patterns.iter_mut().for_each(plain_backslashes),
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
            let text = |text: &str| Expr::value(Value::SingleQuotedString(text.into()));
            let source = std::mem::replace(pattern, Expr::value(Value::Null));
            *pattern = crate::query::call("replace", vec![source, text(r"\"), text(r"\\")]);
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
            ("a", r"replace(a, '\', '\\')"),
            ("a || b", r"replace(a || b, '\', '\\')"),
            ("1", "1"),
            ("NULL", "NULL"),
            ("$v", r"replace($v, '\', '\\')"),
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
            ("strpos(a, 'b')", "snowmock_unknown('strpos', a, 'b')"),
            (
                "var(distinct a) over (order by b)",
                "snowmock_unknown('var', a)",
            ),
            ("foo()", "snowmock_unknown('foo')"),
            ("foo(x => 1)", "snowmock_unknown('foo', 1)"),
            ("foo(*)", "snowmock_unknown('foo')"),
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
        ] {
            assert!(is_function(name), "{name}");
        }
        for name in ["btrim", "instr", "string_agg", "datepart", "row", "", "foo"] {
            assert!(!is_function(name), "{name}");
        }
    }
}
