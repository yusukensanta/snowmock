//! The engine's words for an operator, or a sum or variance, over types that it doesn't
//! take, as Snowflake's `001044`.
//!
//! Only a statement that the engine has already failed comes here, so nothing is refused
//! by this. A pair that Snowflake may well take stays `SNOWMOCK-0001`: dates, times and
//! timestamps subtracted from each other give an `INTERVAL` there.

use snowmock_core::SfError;

/// `001044` if `text` is the engine refusing the types of an operator or of an aggregate
/// that adds or squares.
pub(crate) fn error(text: &str) -> Option<SfError> {
    let after = |words: &str| text.split_once(words).map(|(_, rest)| rest);
    if let Some(rest) = after("logical boolean operation ") {
        let (left, op, right) = operands(rest, &["AND", "OR"])?;
        return Some(invalid(op, &[left, right]));
    }
    if let Some(rest) = after("string concat operation ") {
        let (left, _, right) = operands(rest, &["||"])?;
        return Some(invalid("||", &[left, right]));
    }
    if let Some(rest) = after("Cannot coerce arithmetic expression ")
        .or_else(|| after("Invalid arithmetic operation: "))
    {
        let (left, op, right) = operands(rest, &["+", "-", "*", "/", "%"])?;
        return taken_nowhere(left, op, right).then(|| invalid(op, &[left, right]));
    }
    if text.contains("Negation only supports") {
        return Some(invalid("NEGATE", &[]));
    }
    if let Some(rest) = after("Unary operator 'NOT' requires a boolean expression, got ") {
        return Some(invalid("NOT", &[type_at(rest)?]));
    }
    aggregate(text)
}

/// `SUM` and `AVG` add, and Snowflake names `SUM` for both (`AVG` with `DISTINCT`, which
/// the engine doesn't say). The variances and `REGR_R2` multiply a value by itself, and
/// it names `*`.
fn aggregate(text: &str) -> Option<SfError> {
    // The types of timestamps are structs and bytes to the engine.
    let text = crate::instants::with_names(text);
    let after = |words: &str| text.split_once(words).map(|(_, rest)| rest);
    let refused = |ty: &&str| {
        let names = [
            "Boolean",
            "Date",
            "Time",
            "TIMESTAMP",
            "Binary",
            "FixedSizeBinary",
            "Struct(\"array\"",
            "Struct(\"object\"",
        ];
        names.iter().any(|name| ty.starts_with(name))
    };
    for name in ["sum", "avg"] {
        if let Some(rest) = after(&format!("Function '{name}' failed to match any signature"))
            && let Some((_, rest)) = rest.split_once("but received ")
        {
            let ty = type_at(rest).filter(refused)?;
            return Some(invalid("SUM", &[ty]));
        }
    }
    let squared = |ty| Some(invalid("*", &[ty, ty]));
    for name in ["stddev", "stddev_pop", "var", "var_pop", "regr_r2"] {
        if let Some(rest) = after(&format!("call to '{name}' function: coercion from ")) {
            let first = type_at(rest)?;
            let second = rest
                .get(first.len()..)
                .and_then(|r| r.strip_prefix(' '))
                .and_then(type_at);
            // A comma stays on the first of two.
            let first = first.trim_end_matches(',');
            return squared([Some(first), second].into_iter().flatten().find(refused)?);
        }
    }
    squared(type_at(after("a variance of ")?).filter(refused)?)
}

/// Whether Snowflake has no `left op right`: an `ARRAY`, an `OBJECT`, a `BOOLEAN` or a
/// binary value in it, or two dates or times other than in a difference.
fn taken_nowhere(left: &str, op: &str, right: &str) -> bool {
    let of = |names: &[&str], ty: &str| names.iter().any(|name| ty.starts_with(name));
    let semi = |ty| of(&["Struct(\"array\"", "Struct(\"object\""], ty);
    // A `TIMESTAMP` with nine digits of a second is bytes of a fixed size (ADR 0016).
    let temporal = |ty| {
        let names = [
            "Date32",
            "Time64",
            "Timestamp",
            "TIMESTAMP",
            "FixedSizeBinary",
        ];
        of(&names, ty)
    };
    let other = |ty| of(&["Boolean", "Binary"], ty);
    semi(left)
        || semi(right)
        || other(left)
        || other(right)
        || (temporal(left) && temporal(right) && op != "-")
}

/// The type that `text` begins with.
fn type_at(text: &str) -> Option<&str> {
    let mut depth = 0_usize;
    for (at, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            // What ends the sentence, or the one around it.
            ' ' | ':' | ')' if depth == 0 => return Some(&text[..at]),
            _ => {}
        }
    }
    (!text.is_empty()).then_some(text)
}

/// `left op right` at the start of `text`, with one of `operators`.
fn operands<'a>(
    text: &'a str,
    operators: &[&'static str],
) -> Option<(&'a str, &'static str, &'a str)> {
    let left = type_at(text)?;
    let rest = text.get(left.len()..)?.strip_prefix(' ')?;
    let op = operators
        .iter()
        .find(|op| rest.strip_prefix(**op).is_some_and(|r| r.starts_with(' ')))?;
    Some((left, op, type_at(rest.get(op.len() + 1..)?)?))
}

/// The name that a message has for a type of the engine.
fn shown(ty: &str) -> String {
    let name = match ty.split('(').next().unwrap_or(ty) {
        "Struct" if ty.contains("\"array\"") => "ARRAY",
        "Struct" if ty.contains("\"object\"") => "OBJECT",
        "Struct" => "VARIANT",
        "Utf8" | "Utf8View" => "VARCHAR",
        "Boolean" => "BOOLEAN",
        "Date32" | "Date" => "DATE",
        "Time64" | "Time" => "TIME",
        "Timestamp" => "TIMESTAMP",
        "Binary" | "FixedSizeBinary" => "BINARY",
        "Float64" => "FLOAT",
        "Null" => "NULL",
        "Int64" => "NUMBER(18,0)",
        "Decimal128" => return ty.replacen("Decimal128", "NUMBER", 1).replace(' ', ""),
        _ => ty,
    };
    name.to_string()
}

fn invalid(operator: &str, types: &[&str]) -> SfError {
    let types: Vec<String> = types.iter().map(|ty| shown(ty)).collect();
    SfError::new(
        "001044",
        "42P13",
        format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
             function '{operator}': ({})",
            types.join(", ")
        ),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_types_that_snowflake_takes_nowhere_get_its_code() {
        let array = r#"Struct("array": Utf8)"#;
        let mapped = error(&format!(
            "Cannot coerce arithmetic expression {array} + Int64 to"
        ));
        assert!(
            mapped
                .unwrap()
                .message
                .ends_with("'+': (ARRAY, NUMBER(18,0))")
        );
        let and = error("logical boolean operation Null AND Date32");
        assert_eq!(and.unwrap().code, "001044");
        for text in [
            "Cannot coerce arithmetic expression Date32 - Timestamp(ns) to valid types",
            "Cannot coerce arithmetic expression Utf8 + Utf8 to valid types",
            r#"Cannot coerce arithmetic expression Struct("variant": Utf8) + Date32 to"#,
            "Cannot coerce arithmetic expression Timestamp(ns) + Int64 to valid types",
            r#"Cannot coerce arithmetic expression FixedSizeBinary(16) - Struct("tz": Utf8) to"#,
            "table 'x' not found",
        ] {
            assert!(error(text).is_none(), "{text}");
        }
    }
}
