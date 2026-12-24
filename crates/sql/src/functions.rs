//! Calls that the engine reads otherwise than Snowflake.

use sqlparser::ast::{
    Expr, Function, ObjectNamePart, UnaryOperator, WindowFrame, WindowFrameBound, WindowFrameUnits,
    WindowType,
};

/// Goes before the name of a function that Snowflake doesn't have, so that the
/// engine doesn't find it. The engine needs some of them itself: `TRIM(s)` is its
/// `btrim`.
pub const UNKNOWN: &str = "unknown$";

/// Functions of the engine that Snowflake rejects (recorded, #384).
const UNKNOWN_FUNCTIONS: [&str; 6] = [
    "char_length",
    "character_length",
    "make_date",
    "btrim",
    "strpos",
    "to_hex",
];

/// Hides a function that Snowflake doesn't have from the engine. The name of
/// `function` is in lower case.
pub(crate) fn hide_unknown(function: &mut Function) {
    if let [ObjectNamePart::Identifier(id)] = function.name.0.as_mut_slice()
        && UNKNOWN_FUNCTIONS.contains(&id.value.as_str())
    {
        id.value.insert_str(0, UNKNOWN);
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
    let null = || Expr::value(sqlparser::ast::Value::Null);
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
    use sqlparser::ast::{DollarQuotedString, Value};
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
    fn functions_that_snowflake_lacks_are_hidden() {
        let hide = |text| {
            changed(text, |e| {
                if let Expr::Function(f) = e {
                    hide_unknown(f);
                }
            })
        };
        assert_eq!(hide("strpos(a, b)"), "unknown$strpos(a, b)");
        assert_eq!(hide("position(a, b)"), "position(a, b)");
    }
}
