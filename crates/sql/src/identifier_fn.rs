//! `IDENTIFIER(...)`: a name given as a string or a bind.
//!
//! Snowflake takes `IDENTIFIER('db.schema.t')` and `IDENTIFIER(?)` wherever
//! an object's name can stand, so that a client can pass a name as a bind.
//! The connector's `write_pandas` names its stage and its table this way.
//!
//! The parsers know names only, so the call is replaced by the name in the
//! statement's text before the statement is compiled. The name is read as an
//! object name and written back quoted, part by part: nothing but a name can
//! come out of a bind.

use snowmock_core::{SfError, SfResult};

use crate::stage::object_name;

/// A statement whose `IDENTIFIER` calls were replaced by the names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    /// The statement with names in place of the calls.
    pub sql: String,
    /// The positions of the `?` placeholders that were names, in ascending
    /// order. The other placeholders keep their order.
    pub binds: Vec<usize>,
}

fn invalid(found: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!(
            "SQL compilation error:\nsyntax error: IDENTIFIER takes a string constant or a bind, found '{found}'"
        ),
    )
}

/// The canonical, quoted text of the object name `text` holds.
fn quoted(text: &str) -> SfResult<String> {
    let name = object_name(text)?;
    Ok(name
        .0
        .iter()
        .map(|part| format!("\"{}\"", part.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join("."))
}

/// The end of the quoted run that starts at `start` (the index of its opening
/// quote) and is closed by `quote`, which a doubled quote or, with
/// `backslash`, a backslash escapes: the index after the closing quote.
fn skip_quoted(bytes: &[u8], start: usize, quote: u8, backslash: bool) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if backslash && bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn skip_whitespace(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

/// The name that the argument of an `IDENTIFIER` call at `arg` gives, and the
/// index after the argument. `position` is the placeholder's, if it is one.
fn argument(
    sql: &str,
    arg: usize,
    position: usize,
    bind: &dyn Fn(usize) -> SfResult<Option<String>>,
) -> SfResult<(String, usize)> {
    let bytes = sql.as_bytes();
    match bytes.get(arg) {
        Some(b'?') => {
            let text = bind(position)?.ok_or_else(|| {
                SfError::new(
                    "002049",
                    "42601",
                    format!(
                        "SQL compilation error: error line 1 at position {arg}\nBind variable ? not set."
                    ),
                )
            })?;
            Ok((text, arg + 1))
        }
        Some(b'\'') => {
            let end = skip_quoted(bytes, arg, b'\'', false);
            let inner = sql.get(arg + 1..end.saturating_sub(1)).unwrap_or_default();
            Ok((inner.replace("''", "'"), end))
        }
        Some(b'$' | b':') => Err(SfError::not_supported(
            "IDENTIFIER with a session variable or a numbered bind",
        )),
        _ => {
            let found: String = sql
                .get(arg..)
                .unwrap_or_default()
                .chars()
                .take(20)
                .collect();
            Err(invalid(found.trim()))
        }
    }
}

/// Replaces every `IDENTIFIER('<name>')` and `IDENTIFIER(?)` in `sql` by the
/// name. `bind` gives the text of the bind at a position (counted from 1 over
/// the `?` of the whole statement), or `None` when none was sent. Returns
/// `None` when the statement has no such call.
///
/// # Errors
/// `001003` when the argument is neither a string nor a bind, or is not an
/// object name; `002049` when the bind is missing; what `bind` fails with.
pub fn resolve_identifiers(
    sql: &str,
    bind: &dyn Fn(usize) -> SfResult<Option<String>>,
) -> SfResult<Option<Named>> {
    let bytes = sql.as_bytes();
    let (mut out, mut copied, mut i) = (String::new(), 0, 0);
    let (mut placeholders, mut consumed) = (0, Vec::new());
    let mut numbered = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => i = skip_quoted(bytes, i, b'\'', true),
            b'"' => i = skip_quoted(bytes, i, b'"', false),
            b'$' if bytes.get(i + 1) == Some(&b'$') => {
                i = sql[i + 2..]
                    .find("$$")
                    .map_or(bytes.len(), |end| i + end + 4);
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = sql[i..].find('\n').map_or(bytes.len(), |end| i + end);
            }
            // `//` starts a comment too, but not in `file://`.
            b'/' if bytes.get(i + 1) == Some(&b'/')
                && (i == 0 || !matches!(bytes[i - 1], b':' | b'/')) =>
            {
                i = sql[i..].find('\n').map_or(bytes.len(), |end| i + end);
            }
            // `:1`: a bind by number, which a removed `?` would renumber.
            b':' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
                && (i == 0 || bytes[i - 1] != b':') =>
            {
                numbered = true;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |end| i + end + 4);
            }
            b'?' => {
                placeholders += 1;
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while bytes
                    .get(i)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
                {
                    i += 1;
                }
                let open = skip_whitespace(bytes, i);
                if !sql[start..i].eq_ignore_ascii_case("IDENTIFIER")
                    || bytes.get(open) != Some(&b'(')
                {
                    continue;
                }
                let arg = skip_whitespace(bytes, open + 1);
                if bytes.get(arg) == Some(&b'?') {
                    placeholders += 1;
                    consumed.push(placeholders);
                }
                let (name, after) = argument(sql, arg, placeholders, bind)?;
                let close = skip_whitespace(bytes, after);
                if bytes.get(close) != Some(&b')') {
                    let found: String = sql[after..].chars().take(20).collect();
                    return Err(invalid(found.trim()));
                }
                out.push_str(&sql[copied..start]);
                out.push_str(&quoted(&name)?);
                i = close + 1;
                copied = i;
            }
            _ => i += 1,
        }
    }
    if copied == 0 {
        return Ok(None);
    }
    if numbered && !consumed.is_empty() {
        return Err(SfError::not_supported(
            "IDENTIFIER(?) in a statement with numbered binds (:1)",
        ));
    }
    out.push_str(&sql[copied..]);
    Ok(Some(Named {
        sql: out,
        binds: consumed,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn resolve(sql: &str, binds: &[&str]) -> SfResult<Option<Named>> {
        resolve_identifiers(sql, &|pos| Ok(binds.get(pos - 1).map(ToString::to_string)))
    }

    #[test]
    fn strings_and_binds_become_quoted_names() {
        let named = resolve(
            "select * from identifier('db.sc.\"my t\"') where a = ?",
            &[],
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            named.sql,
            "select * from \"DB\".\"SC\".\"my t\" where a = ?"
        );
        assert_eq!(named.binds, Vec::<usize>::new());

        let named = resolve(
            "COPY INTO IDENTIFIER(?) (a) FROM @s ON_ERROR=? /* IDENTIFIER(?) */ FORCE = IDENTIFIER ( ? )",
            &["people", "abort_statement", "x"],
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            named.sql,
            "COPY INTO \"PEOPLE\" (a) FROM @s ON_ERROR=? /* IDENTIFIER(?) */ FORCE = \"X\""
        );
        assert_eq!(named.binds, [1, 3]);

        let named = resolve(
            "CREATE TEMPORARY STAGE IDENTIFIER(?) FILE_FORMAT=(TYPE=PARQUET)",
            &["\"d\".\"s\".\"st\""],
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            named.sql,
            "CREATE TEMPORARY STAGE \"d\".\"s\".\"st\" FILE_FORMAT=(TYPE=PARQUET)"
        );
    }

    #[test]
    fn text_that_only_looks_like_a_call_is_left() {
        for sql in [
            "select 'IDENTIFIER(?)' from t where a = ?",
            "select \"IDENTIFIER\" from t",
            "select identifier from t",
            "select my_identifier('x')",
            "select $$ identifier('x') $$",
            "select 1 -- identifier('x')",
            "select 1 // identifier('x')",
        ] {
            assert_eq!(resolve(sql, &[]).unwrap(), None, "{sql}");
        }
    }

    #[test]
    fn placeholders_in_comments_do_not_count() {
        let named = resolve(
            "// which?\nselect * from identifier(?) where x = ? // don't\n and y = ?",
            &["t", "1", "2"],
        )
        .unwrap()
        .unwrap();
        assert_eq!(named.binds, [1]);
        assert!(named.sql.contains("from \"T\" where x = ?"));
        // The slashes of a local path start no comment.
        let named = resolve("PUT file:///tmp/a?.csv @identifier(?)", &["x", "s"])
            .unwrap()
            .unwrap();
        assert_eq!(named.binds, [2]);
    }

    #[test]
    fn only_a_name_can_come_out() {
        assert_eq!(
            resolve("select * from identifier(?)", &[])
                .unwrap_err()
                .code,
            "002049"
        );
        for bind in ["t; drop table u", "t where 1 = 1", "a.b.c.d", ""] {
            assert!(
                resolve("select * from identifier(?)", &[bind]).is_err(),
                "{bind}"
            );
        }
        assert_eq!(
            resolve("select * from identifier($v)", &[])
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
        assert_eq!(
            resolve("select :2 from identifier(?)", &["t", "x"])
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
        // A cast is no numbered bind.
        assert!(resolve("select a::int from identifier(?)", &["t"]).is_ok());
        assert_eq!(
            resolve("select * from identifier('t' || 'u')", &[])
                .unwrap_err()
                .code,
            "001003"
        );
    }
}
