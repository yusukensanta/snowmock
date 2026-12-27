//! `IDENTIFIER(...)`: a name given as a string or a bind.
//!
//! Snowflake takes `IDENTIFIER('db.schema.t')`, `IDENTIFIER(?)` and
//! `IDENTIFIER($variable)` wherever an object's name can stand, so that a client can pass a name as a bind.
//! The connector's `write_pandas` names its stage and its table this way.
//!
//! The parsers know names only, so the call is replaced by the name in the
//! statement's text before the statement is compiled. The name is read as an
//! object name and written back quoted, part by part: nothing but a name can
//! come out of a bind.

use snowmock_core::{SfError, SfResult};

use crate::placeholder::Placeholder;
use crate::stage::object_name;

/// What the binds and session variables of a statement hold.
#[derive(Clone, Copy)]
pub struct Given<'a> {
    /// The text of the bind at a position, counted from 1 over the `?` of the
    /// whole statement; `None` when none was sent.
    pub bind: &'a dyn Fn(usize) -> SfResult<Option<String>>,
    /// The variable of a name; `None` when it isn't set, and `Some(None)` when
    /// its value isn't a string.
    pub variable: &'a dyn Fn(&str) -> Option<Option<String>>,
}

/// The placeholder `text` at the byte `at` of `sql`, for an error about it.
pub(crate) fn placeholder(sql: &str, at: usize, text: &str) -> Placeholder {
    let before = sql.get(..at).unwrap_or(sql);
    let position = before.chars().rev().take_while(|c| *c != '\n').count();
    Placeholder {
        line: u64::try_from(before.matches('\n').count() + 1).unwrap_or(u64::MAX),
        position: u64::try_from(position).unwrap_or(u64::MAX),
        text: text.to_string(),
    }
}

/// The name of the session variable at `at`, where its `$` is, in upper case,
/// and the index after it.
pub(crate) fn variable_name(sql: &str, at: usize) -> (String, usize) {
    let rest = sql.get(at + 1..).unwrap_or_default();
    let length = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
        .unwrap_or(rest.len());
    (rest[..length].to_ascii_uppercase(), at + 1 + length)
}

/// A statement in which names or strings stand for binds and variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    /// The statement with their values.
    pub sql: String,
    /// The positions of the `?` placeholders that were replaced, in ascending
    /// order. The other placeholders keep their order.
    pub binds: Vec<usize>,
}

fn invalid(found: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!(
            "SQL compilation error:\nsyntax error: IDENTIFIER takes a string constant, a bind or a session variable, found '{found}'"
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

/// The index of the first byte from `i` that is no white space and in no comment.
fn skip_blank(bytes: &[u8], mut i: usize) -> usize {
    loop {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        match bytes.get(i..i + 2) {
            Some(b"--" | b"//") => {
                while bytes.get(i).is_some_and(|b| *b != b'\n') {
                    i += 1;
                }
            }
            Some(b"/*") => {
                let end = bytes[i + 2..].windows(2).position(|w| w == b"*/");
                i = end.map_or(bytes.len(), |end| i + end + 4);
            }
            _ => return i,
        }
    }
}

/// The quoted name that the argument of an `IDENTIFIER` call at `arg` gives, and the
/// index after the argument. `position` is the placeholder's, if it is one.
fn argument(sql: &str, arg: usize, position: usize, given: Given<'_>) -> SfResult<(String, usize)> {
    let bytes = sql.as_bytes();
    match bytes.get(arg) {
        Some(b'?') => {
            let text =
                (given.bind)(position)?.ok_or_else(|| placeholder(sql, arg, "?").missing_bind())?;
            Ok((quoted(&text)?, arg + 1))
        }
        Some(b'\'') => {
            let end = skip_quoted(bytes, arg, b'\'', false);
            let inner = sql.get(arg + 1..end.saturating_sub(1)).unwrap_or_default();
            Ok((quoted(&inner.replace("''", "'"))?, end))
        }
        // `$$…$$`, which `IDENTIFIER` takes too (recorded 2026-12-27).
        Some(b'$') if bytes.get(arg + 1) == Some(&b'$') && sql[arg + 2..].contains("$$") => {
            let end = sql[arg + 2..].find("$$").unwrap_or_default();
            let inner = sql.get(arg + 2..arg + 2 + end).unwrap_or_default();
            Ok((quoted(inner)?, arg + end + 4))
        }
        Some(b'$') => {
            let (name, end) = variable_name(sql, arg);
            let value = (given.variable)(&name)
                .ok_or_else(|| placeholder(sql, arg, "$").missing_variable(&name))?;
            // One that holds no name, also none that is NULL or a number
            // (recorded 2026-12-26).
            let name = value.and_then(|text| quoted(&text).ok()).ok_or_else(|| {
                let at = placeholder(sql, arg, "$");
                SfError::new(
                    "000904",
                    "42000",
                    format!(
                        "SQL compilation error: error line {} at position {}\ninvalid identifier '${name}'",
                        at.line, at.position
                    ),
                )
            })?;
            Ok((name, end))
        }
        Some(b':') => Err(SfError::not_supported("IDENTIFIER with a numbered bind")),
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

/// Whether the `TABLE` at `start`, whose bracket holds what is at `arg`, names a table by
/// a text or a variable where a table is read: `FROM TABLE('t')`.
pub(crate) fn is_table_of_a_name(sql: &str, start: usize, arg: usize) -> bool {
    let bytes = sql.as_bytes();
    let is_value = matches!(bytes.get(arg), Some(b'?' | b'\'' | b'$'));
    let before = sql[..start].trim_end();
    let after_word = |word: &str| {
        let head = before.len().checked_sub(word.len());
        head.is_some_and(|at| {
            before.as_bytes()[at..].eq_ignore_ascii_case(word.as_bytes())
                && !(before.as_bytes()[..at].last())
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        })
    };
    is_value && (before.ends_with(',') || ["FROM", "JOIN", "USING"].iter().any(|w| after_word(w)))
}

/// Whether a statement that starts with these words is about a task.
fn is_task(head: &[&str]) -> bool {
    let is = |word: &str, of: &str| word.eq_ignore_ascii_case(of);
    head.first()
        .is_some_and(|w| is(w, "CREATE") || is(w, "ALTER"))
        && head.iter().any(|w| is(w, "TASK"))
}

/// Whether `text` starts a block that isn't in quotes.
fn starts_block(text: &str) -> bool {
    let word: String = text.chars().take_while(char::is_ascii_alphabetic).collect();
    word.eq_ignore_ascii_case("BEGIN") || word.eq_ignore_ascii_case("DECLARE")
}

/// Replaces every `IDENTIFIER('<name>')`, `IDENTIFIER(?)` and
/// `IDENTIFIER($variable)` in `sql` by the name, and in a `FROM` the same forms of
/// `TABLE(…)`. Returns `None` when the
/// statement has no such call.
///
/// # Errors
/// `001003` when the argument is none of these, or is not an object name;
/// `000904` when a variable holds none; `002049` and `002211` when the bind or
/// the variable is missing; what `given.bind` fails with.
pub fn resolve_identifiers(sql: &str, given: Given<'_>) -> SfResult<Option<Named>> {
    let bytes = sql.as_bytes();
    let (mut out, mut copied, mut i) = (String::new(), 0, 0);
    let (mut placeholders, mut consumed) = (0, Vec::new());
    let mut numbered = false;
    // The first words, which say what the statement is.
    let mut head: Vec<&str> = Vec::new();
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
                let open = skip_blank(bytes, i);
                let word = &sql[start..i];
                if head.len() < 6 {
                    head.push(word);
                }
                // A task's block is kept as written: it runs, if ever, later.
                if word.eq_ignore_ascii_case("AS") && is_task(&head) && starts_block(&sql[open..]) {
                    break;
                }
                if bytes.get(open) != Some(&b'(') {
                    continue;
                }
                let arg = skip_blank(bytes, open + 1);
                let is_name = word.eq_ignore_ascii_case("IDENTIFIER")
                    || (word.eq_ignore_ascii_case("TABLE") && is_table_of_a_name(sql, start, arg));
                if !is_name {
                    continue;
                }
                if bytes.get(arg) == Some(&b'?') {
                    placeholders += 1;
                    consumed.push(placeholders);
                }
                let (name, after) = argument(sql, arg, placeholders, given)?;
                let close = skip_blank(bytes, after);
                if bytes.get(close) != Some(&b')') {
                    let found: String = sql[after..].chars().take(20).collect();
                    return Err(invalid(found.trim()));
                }
                out.push_str(&sql[copied..start]);
                out.push_str(&name);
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
        let given = Given {
            bind: &|pos| Ok(binds.get(pos - 1).map(ToString::to_string)),
            variable: &|name| match name {
                "V" => Some(Some("db.\"t 1\"".to_string())),
                "BAD" => Some(Some("not a name".to_string())),
                "N" => Some(None),
                _ => None,
            },
        };
        resolve_identifiers(sql, given)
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

    /// Recorded on Snowflake 10.44 on 2026-12-26.
    #[test]
    fn a_variable_can_hold_the_name() {
        let named = resolve("select a from identifier( $v ) x where b = ?", &["1"])
            .unwrap()
            .unwrap();
        assert_eq!(named.sql, "select a from \"DB\".\"t 1\" x where b = ?");
        assert_eq!(named.binds, Vec::<usize>::new());
        for (name, code, message) in [
            ("n", "000904", "invalid identifier '$N'"),
            ("bad", "000904", "invalid identifier '$BAD'"),
            ("u", "002211", "Session variable '$U' does not exist"),
        ] {
            let e = resolve(&format!("SELECT COUNT(*) N FROM IDENTIFIER(${name})"), &[]);
            let e = e.unwrap_err();
            assert_eq!(e.code, code);
            let expected = format!("SQL compilation error: error line 1 at position 34\n{message}");
            assert_eq!(e.message, expected);
        }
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
