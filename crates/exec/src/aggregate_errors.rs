//! The engine's words for an aggregate over a type that it doesn't take, as Snowflake's
//! `001044` for a sum or a variance, and `001007` for a statistic of two columns.
//!
//! Only a statement that the engine has already failed comes here, so nothing is refused
//! by this. A type that Snowflake may well take, such as a `VARIANT`, stays as it was.

use snowmock_core::SfError;

/// `001044` if `text` is the engine refusing the type of `SUM`, `AVG`, `STDDEV`,
/// `STDDEV_POP`, a variance or `REGR_R2`. `SUM` and `AVG` add, and Snowflake names `SUM`
/// for both (`AVG` with `DISTINCT`, which the engine doesn't say). The others multiply a
/// value by itself, and it names `*`.
pub(crate) fn error(text: &str) -> Option<SfError> {
    // The types of timestamps are structs and bytes to the engine.
    let text = crate::instants::with_names(text);
    let after = |words: &str| text.split_once(words).map(|(_, rest)| rest);
    for name in ["sum", "avg"] {
        if let Some(rest) = after(&format!("Function '{name}' failed to match any signature"))
            && let Some((_, rest)) = rest.split_once("but received ")
        {
            return Some(invalid("SUM", &[refused(type_at(rest))?]));
        }
    }
    for (name, reads) in STATISTICS {
        if let Some(rest) = after(&format!("call to '{name}' function: coercion from ")) {
            let types = listed(rest)?;
            // With another number of arguments, the count is what is wrong.
            if types.len() != 2 {
                return None;
            }
            return types
                .into_iter()
                .zip(reads)
                .filter(|(_, read)| *read)
                .find_map(|(ty, _)| refused(ty))
                .map(unread);
        }
    }
    let squared = |ty| Some(invalid("*", &[ty, ty]));
    let by_name = [
        ("stddev", 1),
        ("stddev_pop", 1),
        ("var", 1),
        ("var_pop", 1),
        ("regr_r2", 2),
    ];
    for (name, count) in by_name {
        if let Some(rest) = after(&format!("call to '{name}' function: coercion from ")) {
            let types = listed(rest)?;
            if types.len() != count {
                return None;
            }
            return squared(types.into_iter().find_map(refused)?);
        }
    }
    squared(refused(type_at(after(
        "coercion failed with: Error during planning: a variance of ",
    )?))?)
}

/// The statistics of two columns, and which of the two each reads as a number; of the
/// other it only asks whether it is there.
const STATISTICS: [(&str, [bool; 2]); 9] = [
    ("corr", [true, true]),
    ("covar_pop", [true, true]),
    ("covar_samp", [true, true]),
    ("regr_slope", [true, true]),
    ("regr_intercept", [true, true]),
    ("regr_syy", [true, true]),
    ("regr_sxx", [false, true]),
    ("regr_avgx", [false, true]),
    ("regr_avgy", [true, false]),
];

/// The types that `coercion from` lists, before the signature.
fn listed(text: &str) -> Option<Vec<&str>> {
    let (mut list, _) = text.split_once(" to the signature")?;
    let mut types = Vec::new();
    loop {
        let ty = type_at(list);
        // A comma stays on all but the last.
        types.push(ty.trim_end_matches(','));
        match list.get(ty.len()..).and_then(|rest| rest.strip_prefix(' ')) {
            Some(rest) => list = rest,
            None => return Some(types),
        }
    }
}

/// The name that a message has for `ty`, if it is a type that Snowflake doesn't add.
fn refused(ty: &str) -> Option<&'static str> {
    let names = [
        ("Boolean", "BOOLEAN"),
        ("Date", "DATE"),
        ("Time64", "TIME(9)"),
        ("Time(", "TIME(9)"),
        ("TIMESTAMP_NTZ", "TIMESTAMP_NTZ(9)"),
        ("TIMESTAMP_LTZ", "TIMESTAMP_LTZ(9)"),
        ("TIMESTAMP_TZ", "TIMESTAMP_TZ(9)"),
        ("Binary", "BINARY"),
        ("Struct(\"array\"", "ARRAY"),
        ("Struct(\"object\"", "OBJECT"),
    ];
    names
        .iter()
        .find(|(engine, _)| ty.starts_with(engine))
        .map(|(_, shown)| *shown)
}

/// The type that `text` begins with.
fn type_at(text: &str) -> &str {
    let mut depth = 0_usize;
    for (at, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            // What ends the sentence, or the one around it.
            ' ' | ':' | ')' | '.' if depth == 0 => return &text[..at],
            _ => {}
        }
    }
    text
}

/// `001007` for a value of `ty` where a number is read.
fn unread(ty: &str) -> SfError {
    SfError::new(
        "001007",
        "22023",
        format!("SQL compilation error:\ninvalid type [{ty}] for parameter 'TO_DOUBLE'"),
    )
}

fn invalid(function: &str, types: &[&str]) -> SfError {
    SfError::new(
        "001044",
        "42P13",
        format!(
            "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
             function '{function}': ({})",
            types.join(", ")
        ),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ends(text: &str, with: &str) {
        let error = error(text).unwrap();
        assert_eq!(error.code, "001044", "{text}");
        assert!(error.message.ends_with(with), "{}", error.message);
    }

    /// One text for each form of the engine's message.
    #[test]
    fn each_message_of_the_engine_gives_the_types() {
        ends(
            "Function 'avg' failed to match any signature, errors: Function 'avg' requires \
             Decimal, but received Date (DataType: Date32).",
            "'SUM': (DATE)",
        );
        ends(
            "call to 'stddev' function: coercion from Time64(ns) to the signature",
            "'*': (TIME(9), TIME(9))",
        );
        ends(
            "call to 'regr_r2' function: coercion from Decimal128(1, 0), Boolean to the signature",
            "'*': (BOOLEAN, BOOLEAN)",
        );
        ends(
            "user-defined coercion failed with: Error during planning: a variance of Date32. No \
             function matches",
            "'*': (DATE, DATE)",
        );
        let corr =
            error("call to 'corr' function: coercion from Int64, Date32 to the signature").unwrap();
        assert_eq!(corr.code, "001007");
        for text in [
            "a variance of Utf8. No function",
            r#"call to 'stddev' function: coercion from Struct("variant": Utf8) to the signature"#,
            "call to 'regr_r2' function: coercion from Int64, Utf8 to the signature",
            "call to 'corr' function: coercion from Date32 to the signature",
            "call to 'regr_sxx' function: coercion from Date32, Int64 to the signature",
            "table 'a variance of Date' not found",
        ] {
            assert!(super::error(text).is_none(), "{text}");
        }
    }
}
