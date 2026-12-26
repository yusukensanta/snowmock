//! The errors for a column that is neither grouped nor in an aggregate function.
//!
//! Recorded on Snowflake 2026-12-25 (#473): `001104` for one in the SELECT list of a query
//! with `GROUP BY`, `000979` without one and in `HAVING`, and `002024` in `ORDER BY`. The
//! engine has one text for all of them:
//!
//! ```text
//! Column in SELECT must be in GROUP BY or an aggregate function: While expanding wildcard,
//! column "Q.X" must appear in the GROUP BY clause or must be part of an aggregate function,
//! currently only "Q.ID, max(Q.X)" appears in the SELECT clause satisfies this requirement
//! ```

use snowmock_core::SfError;

use crate::{collecting, variant};

/// Snowflake's error for `text`, an error of the engine, if it is about such a column.
pub(crate) fn error(text: &str) -> Option<SfError> {
    let (clause, rest) = text
        .split_once("Column in ")?
        .1
        .split_once(" must be in GROUP BY or an aggregate function")?;
    let (_, rest) = rest.split_once("column \"")?;
    let (column, rest) = rest.split_once("\" must appear in the GROUP BY clause")?;
    let (_, rest) = rest.split_once("currently only \"")?;
    let (valid, _) = rest.rsplit_once("\" appears in the SELECT clause")?;
    let column = shown(column);
    let not_valid = |code: &str, what: &str| {
        let message =
            format!("SQL compilation error:\n[{column}] is not a valid {what} expression");
        SfError::new(code, "42601", message)
    };
    Some(match clause {
        "ORDER BY" => not_valid("002024", "order by"),
        "SELECT" if has_group(valid) => SfError::new(
            "001104",
            "42601",
            format!(
                "SQL compilation error: error line 0 at position -1\n\
                 '{column}' in select clause is neither an aggregate nor in the group by clause."
            ),
        ),
        _ => not_valid("000979", "group by"),
    })
}

/// `error` of the query that snowmock writes for an `UPDATE`, a `DELETE` or a `MERGE`. If
/// a value there has an aggregate function, the engine refuses a column that the statement
/// doesn't name, and that can't be told from one in a subquery of the user's.
pub(crate) fn in_written_query(error: SfError) -> SfError {
    if error.code == "000979" {
        return SfError::not_supported(
            "an aggregate function beside a column that isn't grouped, in UPDATE, DELETE or MERGE,",
        );
    }
    error
}

/// `D.S.T.C` as `T.C`. A subquery without an alias has no name in the engine's text, and
/// Snowflake calls it `"values"`.
fn shown(column: &str) -> String {
    let mut parts = column.rsplit('.').map(quoted);
    let name = parts.next().unwrap_or_default();
    let table = parts.next().unwrap_or_else(|| "\"values\"".to_string());
    format!("{table}.{name}")
}

/// `name` as Snowflake writes it, with quotes if it needs them.
fn quoted(name: &str) -> String {
    let plain = |c: char| c.is_ascii_uppercase() || c == '_';
    if name.starts_with(plain)
        && name
            .chars()
            .all(|c| plain(c) || c.is_ascii_digit() || c == '$')
    {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// Whether `valid`, the engine's list of the group keys and then the aggregate functions,
/// starts with a key. The engine writes the names of the functions in lower case.
fn has_group(valid: &str) -> bool {
    let call = valid.split_once('(').map(|(name, _)| name);
    !valid.is_empty() && !call.is_some_and(is_aggregate)
}

fn is_aggregate(name: &str) -> bool {
    let functions = datafusion::functions_aggregate::all_default_aggregate_functions();
    let name = name.to_ascii_lowercase();
    ["object_agg", variant::ARRAY_UNION_AGG].contains(&name.as_str())
        || collecting::is_ours(&name)
        || functions
            .iter()
            .any(|f| f.name() == name || f.aliases().contains(&name))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn text(clause: &str, column: &str, valid: &str) -> String {
        format!(
            "Error during planning: Column in {clause} must be in GROUP BY or an aggregate \
             function: While expanding wildcard, column \"{column}\" must appear in the GROUP \
             BY clause or must be part of an aggregate function, currently only \"{valid}\" \
             appears in the SELECT clause satisfies this requirement"
        )
    }

    #[test]
    fn the_clause_and_the_group_decide() {
        for (clause, valid, code) in [
            ("SELECT", "D.S.A.ID", "001104"),
            ("SELECT", "upper(D.S.A.ID)", "001104"),
            ("SELECT", "D.S.A.ID, max(D.S.A.X)", "001104"),
            ("SELECT", "max(D.S.A.X), count(Int64(1))", "000979"),
            // Commas and parentheses in the arguments mean nothing.
            (
                "SELECT",
                "max(replace(D.S.A.S,Utf8(\"))\"),Utf8(\"\"))), min(D.S.A.ID)",
                "000979",
            ),
            (
                "SELECT",
                "array_agg(D.S.A.X) ORDER BY [D.S.A.X ASC NULLS LAST, D.S.A.ID ASC NULLS LAST]",
                "000979",
            ),
            ("SELECT", "", "000979"),
            ("HAVING", "D.S.A.ID", "000979"),
            ("ORDER BY", "D.S.A.ID", "002024"),
        ] {
            let error = error(&text(clause, "D.S.A.X", valid)).unwrap();
            assert_eq!(error.code, code, "{clause} {valid}");
            assert!(error.message.contains("A.X"), "{}", error.message);
        }
        assert!(error("something else").is_none());
    }

    #[test]
    fn names_are_written_as_snowflake_does() {
        assert_eq!(shown("D.S.A.X"), "A.X");
        assert_eq!(shown("B.y y"), "B.\"y y\"");
        assert_eq!(shown("X"), "\"values\".X");
    }
}
