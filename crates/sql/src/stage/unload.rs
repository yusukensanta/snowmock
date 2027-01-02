//! `COPY INTO <location>`: unloading a table or a query to a stage.
//!
//! ```text
//! COPY INTO <location> FROM { <table> | ( <query> ) }
//!   [ PARTITION BY { <column> | ( <expr> ) } ] [ <KEY> = <value> ... ]
//! ```

use sqlparser::ast::Statement;

use super::{Options, Scanner, StageLocation, Tok, syntax};
use crate::query::SqlQuery;
use crate::{Compiled, ignored, limits, select};
use snowmock_core::{SfError, SfResult};

/// `COPY INTO <location> FROM ... [PARTITION BY ...] [options]`
#[derive(Debug, Clone, PartialEq)]
pub struct Unload {
    /// Where the files go: a directory when the path is empty or ends with
    /// `/`, otherwise the start of the files' names.
    pub location: StageLocation,
    /// The location as written, without quotes; error messages show it.
    pub written: String,
    /// The rows. With `PARTITION BY`, its value is an additional last column.
    pub query: SqlQuery,
    /// Whether the statement has a `PARTITION BY`.
    pub partitioned: bool,
    /// The file format and the copy options, with their names as written:
    /// Snowflake's messages repeat them that way.
    pub options: Options,
}

/// The names that the engine's SQL has for the unloaded query and for the
/// partition of a row, which no other name in it is likely to be.
const QUERY: &str = "\"$unload\"";
const PARTITION: &str = "\"$partition\"";

/// `sql` as a query for the engine. Unlike [`crate::compile`], also one
/// without a table: its rows are written, so it needs no short way.
fn engine_query(sql: &str) -> SfResult<SqlQuery> {
    let marked = super::source::mark(sql)?;
    let sql = marked.as_ref();
    let mut statements = limits::parse(sql)?;
    let (Some(Statement::Query(mut query)), None) = (statements.pop(), statements.pop()) else {
        return Err(syntax(
            "expected a query in COPY INTO <location> FROM (...)",
        ));
    };
    crate::time_travel::settle(&mut *query)?;
    ignored::check(&query)?;
    crate::types::check_casts(&query)?;
    crate::truth_tests::check(&query, sql)?;
    crate::check_functions(&query)?;
    select::reject_sign_stacks(&query)?;
    Ok(SqlQuery::new(*query, sql))
}

/// The text up to the parenthesis that closes the one before the cursor,
/// which is consumed too. The second value is whether a comma is between
/// them, outside any other parentheses.
fn parenthesised<'a>(s: &mut Scanner<'a>) -> SfResult<(&'a str, bool)> {
    let start = s.pos;
    let (mut depth, mut comma) = (0_usize, false);
    loop {
        match s.next()? {
            None => return Err(syntax("expected ')'")),
            Some(Tok::LParen) => depth += 1,
            Some(Tok::RParen) if depth == 0 => return Ok((&s.text[start..s.pos - 1], comma)),
            Some(Tok::RParen) => depth -= 1,
            Some(Tok::Comma) if depth == 0 => comma = true,
            Some(_) => {}
        }
    }
}

/// `KEY = value` pairs up to the end of the statement or a `)`, with the keys
/// as written.
fn options(s: &mut Scanner<'_>) -> SfResult<Options> {
    use super::OptionValue;
    let mut options = Vec::new();
    loop {
        let at = s.pos;
        let Some(Tok::Word {
            text: key,
            quoted: false,
        }) = s.next()?
        else {
            s.pos = at;
            return Ok(options);
        };
        s.expect(&Tok::Eq, &format!("'=' after {key}"))?;
        let value = match s.peek()? {
            Some(Tok::LParen) if key.eq_ignore_ascii_case("FILE_FORMAT") => {
                s.next()?;
                let inner = s.nested(self::options)?;
                s.expect(&Tok::RParen, "')'")?;
                OptionValue::Options(inner)
            }
            // A negative number is a value, though never a valid one.
            Some(Tok::Other('-')) => {
                s.next()?;
                match s.next()? {
                    Some(Tok::Number(n)) => OptionValue::Word(format!("-{n}")),
                    _ => return Err(syntax("expected a number after '-'")),
                }
            }
            _ => s.value()?,
        };
        options.push((key, value));
        if s.peek()? == Some(Tok::Comma) {
            s.next()?;
        }
    }
}

/// The statement after `COPY INTO`, at its location.
pub(super) fn parse(s: &mut Scanner<'_>) -> SfResult<Compiled> {
    s.skip();
    let start = s.pos;
    let location = s.location()?;
    let written = &s.text[start..s.pos];
    let quoted = written.strip_prefix('\'');
    let written = match quoted.and_then(|w| w.strip_suffix('\'')) {
        Some(inner) => inner.replace("''", "'"),
        None => written.to_string(),
    };
    if !s.eat_word("FROM") {
        return Err(syntax("expected FROM after the location of COPY INTO"));
    }
    let query = if s.peek()? == Some(Tok::LParen) {
        s.next()?;
        parenthesised(s)?.0.to_string()
    } else {
        s.skip();
        if matches!(s.peek_char(), Some('@' | '\'')) {
            // Recorded 2026-12-25: only a query reads staged files.
            return Err(syntax("a location after FROM; use a query"));
        }
        let start = s.pos;
        s.name(3)?;
        format!("SELECT * FROM {}", &s.text[start..s.pos])
    };
    let partition = if s.eat_word("PARTITION") {
        if !s.eat_word("BY") {
            return Err(syntax("expected BY after PARTITION"));
        }
        s.skip();
        if s.peek()? == Some(Tok::LParen) {
            s.next()?;
            let (expr, several) = parenthesised(s)?;
            if several {
                return Err(SfError::not_supported(
                    "PARTITION BY with several expressions",
                ));
            }
            Some(expr)
        } else {
            let start = s.pos;
            s.name(1)?;
            Some(&s.text[start..s.pos])
        }
    } else {
        None
    };
    let options = options(s)?;
    s.end()?;
    // Parsed on its own first, so that no parenthesis or comment in it can
    // reach into what is put around it. The line end closes a comment.
    let mut parsed = engine_query(&query)?;
    if let Some(expr) = partition {
        limits::parse_expr(expr)?;
        // The query stays before the expression, as the binds are counted.
        parsed = engine_query(&format!(
            "WITH {QUERY} AS ({query}\n) SELECT *, ({expr}\n) AS {PARTITION} FROM {QUERY}"
        ))?;
    }
    Ok(Compiled::Unload(Box::new(Unload {
        location,
        written,
        query: parsed,
        partitioned: partition.is_some(),
        options,
    })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::{OptionValue, StageRef};
    use super::*;
    use crate::compile;

    fn unload(sql: &str) -> Unload {
        match compile(sql).unwrap() {
            Compiled::Unload(unload) => *unload,
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn a_table_with_options() {
        let u = unload(
            "copy into @db.sc.s/a/b from t file_format = (type = csv Compression = none) \
             Header = true, max_file_size = -1;",
        );
        assert_eq!(u.location.path, "a/b");
        assert_eq!(u.written, "@db.sc.s/a/b");
        assert!(!u.partitioned);
        let word = |w: &str| OptionValue::Word(w.into());
        assert_eq!(
            u.options,
            vec![
                (
                    "file_format".into(),
                    OptionValue::Options(vec![
                        ("type".into(), word("csv")),
                        ("Compression".into(), word("none")),
                    ])
                ),
                ("Header".into(), word("true")),
                ("max_file_size".into(), word("-1")),
            ]
        );
        assert_eq!(u.query.tables()[0].0, ["T"]);
    }

    #[test]
    fn a_query_ends_at_its_own_parenthesis() {
        let u = unload(
            "COPY INTO '@~/it''s here' FROM (SELECT ')' a, \")\" FROM (SELECT 1 \")\") -- )\n) \
             PARTITION BY ('k=' || a) SINGLE = ?",
        );
        assert_eq!(u.location.stage, StageRef::User);
        assert_eq!(u.written, "@~/it's here");
        assert!(u.partitioned);
        assert_eq!(u.options, vec![("SINGLE".into(), OptionValue::Bind(1))]);
        assert_eq!(unload("COPY INTO '@s/x''' FROM t").written, "@s/x'");
        assert!(unload("COPY INTO @%t FROM (SELECT 1 a -- x\n) PARTITION BY a").partitioned);
        // Binds are counted over the whole statement.
        let u = unload("COPY INTO @s FROM (SELECT ? a) PARTITION BY (a || ?) HEADER = ?");
        assert_eq!(u.options, vec![("HEADER".into(), OptionValue::Bind(3))]);
    }

    #[test]
    fn errors() {
        for (sql, code) in [
            ("COPY INTO @s", "001003"),
            ("COPY INTO @s FROM", "001003"),
            ("COPY INTO @s FROM (SELECT 1", "001003"),
            ("COPY INTO @s FROM (SELECT 1) AS z", "001003"),
            ("COPY INTO @s FROM (DROP TABLE t)", "001003"),
            ("COPY INTO @s FROM (SELECT 1; SELECT 2)", "001003"),
            // PARTITION BY comes before the options (recorded).
            (
                "COPY INTO @s FROM (SELECT 1 a) HEADER = TRUE PARTITION BY (a)",
                "001003",
            ),
            (
                "COPY INTO @s FROM (SELECT 1 a) PARTITION BY (a) FROM t --)",
                "001003",
            ),
            (
                "COPY INTO @s FROM (SELECT 1 a, 2 b) PARTITION BY (a, b)",
                "SNOWMOCK-0001",
            ),
            ("COPY INTO @s FROM @t", "001003"),
            ("COPY INTO 's3://b/x' FROM t", "SNOWMOCK-0001"),
        ] {
            assert_eq!(compile(sql).unwrap_err().code, code, "{sql}");
        }
    }
}
