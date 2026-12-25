//! Staged files as a source of a query: `FROM @stage[/path] [( FILE_FORMAT => ...,
//! PATTERN => ... )]`.
//!
//! A location is not made of SQL tokens (its path may hold `--` or `/*`), so
//! [`mark`] replaces it in the statement's text, before the parser sees it, by a
//! quoted table name that holds the location and its arguments as written. From
//! there on it is a table like any other wherever a table can stand, and
//! [`staged_source`] reads the name again when the statement is prepared.

use std::borrow::Cow;

use snowmock_core::{SfError, SfResult};

use super::{OptionValue, Scanner, StageLocation, Tok, syntax};
use crate::names::ObjName;

/// The first character of a table name that stands for a staged location: a
/// control character, so that no name that someone wrote is taken for one.
const MARK: char = '\u{1e}';

/// Staged files that a query reads as a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSource {
    /// Which files.
    pub location: StageLocation,
    /// `FILE_FORMAT`: the name of a file format, as written.
    pub format: Option<String>,
    /// `PATTERN`.
    pub pattern: Option<String>,
}

/// Snowflake's error for an argument that a staged location doesn't have
/// (recorded 2026-12-25).
fn no_table_arguments() -> SfError {
    SfError::new("000002", "0A000", "Unsupported feature 'TABLE'.")
}

fn not_constant(argument: &str) -> SfError {
    SfError::new(
        "002018",
        "22023",
        format!(
            "SQL compilation error:\nInvalid argument [{argument}] for table function. Table \
             function argument is required to be a constant."
        ),
    )
}

impl Scanner<'_> {
    /// The word at the cursor, in upper case, without moving the cursor.
    fn peek_word(&mut self) -> String {
        match self.peek() {
            Ok(Some(Tok::Word {
                text,
                quoted: false,
            })) => text.to_ascii_uppercase(),
            _ => String::new(),
        }
    }

    /// The location at the cursor and the arguments after it.
    fn staged_source(&mut self) -> SfResult<StagedSource> {
        self.skip();
        let location = if self.peek_char() == Some('\'') {
            self.location()?
        } else {
            self.location_text(|c| !c.is_whitespace() && !matches!(c, ')' | '(' | ';' | ','))?
        };
        let mut source = StagedSource {
            location,
            format: None,
            pattern: None,
        };
        let end = self.pos;
        self.skip();
        if self.peek_char() != Some('(') {
            self.pos = end;
            return Ok(source);
        }
        self.bump();
        if self.peek()? == Some(Tok::RParen) {
            self.next()?;
            return Ok(source);
        }
        loop {
            self.staged_argument(&mut source)?;
            match self.next()? {
                Some(Tok::Comma) => {}
                Some(Tok::RParen) => return Ok(source),
                _ => return Err(syntax("expected ',' or ')' after an argument")),
            }
        }
    }

    /// `FILE_FORMAT => <name>` or `PATTERN => '<regex>'` at the cursor.
    fn staged_argument(&mut self, source: &mut StagedSource) -> SfResult<()> {
        let Some(Tok::Word {
            text,
            quoted: false,
        }) = self.next()?
        else {
            return Err(no_table_arguments());
        };
        let key = text.to_ascii_uppercase();
        if self.next()? != Some(Tok::Eq) {
            return Err(no_table_arguments());
        }
        if self.peek_char() != Some('>') {
            return Err(not_constant(&format!("{key} = …")));
        }
        self.bump();
        self.skip();
        let variable = |s: &Self| {
            s.peek_char() == Some(':') || s.rest().starts_with('$') && !s.rest().starts_with("$$")
        };
        let unsupported = || {
            SfError::not_supported(format!(
                "{key} of a staged location that is not a constant, or given twice"
            ))
        };
        if variable(self) {
            return Err(unsupported());
        }
        let known = match key.as_str() {
            "FILE_FORMAT" => &mut source.format,
            "PATTERN" => &mut source.pattern,
            _ => return Err(no_table_arguments()),
        };
        if known.is_some() {
            return Err(unsupported());
        }
        *known = Some(match (key.as_str(), self.value()?) {
            (_, OptionValue::Text(text)) | ("FILE_FORMAT", OptionValue::Word(text)) => text,
            // Recorded: one pair in parentheses is a comparison, more are no SQL.
            ("FILE_FORMAT", OptionValue::Options(options)) if options.len() == 1 => {
                return Err(not_constant("FILE_FORMAT=>( … )"));
            }
            ("FILE_FORMAT", OptionValue::Options(_) | OptionValue::List(_)) => {
                return Err(syntax("FILE_FORMAT takes the name of a file format"));
            }
            _ => return Err(unsupported()),
        });
        Ok(())
    }
}

/// What is known about the text between two brackets.
#[derive(Default, Clone, Copy)]
struct Level {
    /// It has a `SELECT`, so that a `FROM` in it starts a list of tables, and
    /// is not part of a call such as `EXTRACT(day FROM x)`.
    select: bool,
    /// The cursor is in the list of tables, where a comma separates two.
    tables: bool,
}

/// The words that end a list of tables.
const AFTER_TABLES: [&str; 18] = [
    "SELECT",
    "WHERE",
    "GROUP",
    "HAVING",
    "QUALIFY",
    "WINDOW",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "MINUS",
    "CONNECT",
    "WHEN",
    "SET",
    // The rows after it are separated by commas too.
    "VALUES",
];

/// `sql` with each staged location that it reads as a table replaced by the
/// table name that stands for it.
///
/// # Errors
/// Snowflake's for the arguments of a location, and `001003` for a location
/// that is none. Text that has no such place, or that can't be read, is left
/// to the parser.
pub(crate) fn mark(sql: &str) -> SfResult<Cow<'_, str>> {
    if !sql.contains('@') {
        return Ok(Cow::Borrowed(sql));
    }
    let mut s = Scanner {
        text: sql,
        pos: 0,
        stored: false,
        binds: 0,
    };
    let (mut out, mut copied) = (String::new(), 0);
    let mut outer: Vec<Level> = Vec::new();
    // Outside brackets every FROM is one of a statement.
    let mut level = Level {
        select: true,
        tables: false,
    };
    // Whether a table can stand at the cursor.
    let mut table = false;
    let mut before = None;
    // Whether the statement is one that joins its source to a table it changes.
    let verb = s.peek_word();
    let changes = ["MERGE", "UPDATE", "DELETE"].contains(&verb.as_str());
    loop {
        s.skip();
        let start = s.pos;
        if table && (s.rest().starts_with('@') || s.rest().starts_with("'@")) {
            // Brackets around the location alone change nothing.
            let in_query = !outer.is_empty()
                && (level.select || outer.iter().skip(1).any(|around| around.select));
            if changes && !in_query {
                return Err(SfError::not_supported(
                    "a staged location as the source of a MERGE, UPDATE or DELETE itself; read it \
                     in a subquery (USING (SELECT $1 AS a FROM @s) t)",
                ));
            }
            s.staged_source()?;
            out.push_str(&sql[copied..start]);
            out.push('"');
            out.push(MARK);
            out.push_str(&sql[start..s.pos].replace('"', "\"\""));
            out.push('"');
            copied = s.pos;
            (table, before) = (false, None);
            continue;
        }
        let Ok(tok) = s.next() else {
            // The parser says what is wrong.
            return Ok(Cow::Borrowed(sql));
        };
        let Some(tok) = tok else { break };
        table = match &tok {
            Tok::LParen => {
                outer.push(level);
                level = Level {
                    select: false,
                    tables: table,
                };
                table
            }
            Tok::RParen => {
                level = outer.pop().unwrap_or(level);
                false
            }
            Tok::Comma => level.tables,
            // `$from` is a variable, `v:from` a path and `t.from` a column.
            Tok::Word {
                text,
                quoted: false,
            } if !matches!(before, Some(Tok::Other('$' | ':') | Tok::Period)) => {
                let word = text.to_ascii_uppercase();
                let distinct = matches!(&before, Some(Tok::Word { text, quoted: false })
                    if text.eq_ignore_ascii_case("DISTINCT"));
                match word.as_str() {
                    // Not that of `a IS DISTINCT FROM b`.
                    "FROM" if level.select && !distinct => {
                        level.tables = true;
                        true
                    }
                    "JOIN" => {
                        level.tables = true;
                        true
                    }
                    // `MERGE INTO t USING @s`, `DELETE FROM t USING @s`.
                    "USING" => outer.is_empty(),
                    word if AFTER_TABLES.contains(&word) => {
                        level.tables = false;
                        level.select |= word == "SELECT";
                        false
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        before = Some(tok);
    }
    if copied == 0 {
        return Ok(Cow::Borrowed(sql));
    }
    out.push_str(&sql[copied..]);
    Ok(Cow::Owned(out))
}

/// `text` with the locations as they were written, where [`mark`] put names.
pub(crate) fn unmarked(text: &str) -> Cow<'_, str> {
    let start = format!("\"{MARK}");
    if !text.contains(&start) {
        return Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, name)) = rest.split_once(&start) {
        out.push_str(before);
        let mut chars = name.char_indices().peekable();
        rest = "";
        while let Some((at, c)) = chars.next() {
            if c == '"' && chars.next_if(|(_, next)| *next == '"').is_none() {
                rest = &name[at + 1..];
                break;
            }
            out.push(c);
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Whether a table name stands for a staged location.
#[must_use]
pub fn is_staged(name: &ObjName) -> bool {
    matches!(name.0.as_slice(), [one] if one.starts_with(MARK))
}

/// The staged files that a table name stands for.
///
/// # Errors
/// Those of the statement that named them.
pub(crate) fn staged_source(name: &ObjName) -> SfResult<StagedSource> {
    let text = name.last();
    let mut s = Scanner {
        text: text.strip_prefix(MARK).unwrap_or(text),
        pos: 0,
        stored: false,
        binds: 0,
    };
    s.staged_source()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::stage::StageRef;

    /// The locations that `sql` reads as tables, as written.
    fn found(sql: &str) -> Vec<String> {
        let marked = mark(sql).unwrap();
        marked
            .split(MARK)
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn locations_are_found_where_a_table_can_stand() {
        for (sql, locations) in [
            ("select $1 from @s", vec!["@s"]),
            (
                "select $1 from @a.b.s/x--y/*z.csv t",
                vec!["@a.b.s/x--y/*z.csv"],
            ),
            (
                "select $1 from @s/a.csv, @~/b, @%t;",
                vec!["@s/a.csv", "@~/b", "@%t"],
            ),
            (
                "select 1 from t join @s(file_format => f) s on s.$1 in ('x', '@y') and f('@z')",
                vec!["@s(file_format => f)"],
            ),
            (
                "with w as (select $1 from '@s/a b.csv') select * from w where a = '@s'",
                vec!["'@s/a b.csv'"],
            ),
            (
                "select $1 from (@s /* c */ ( pattern => '.*[)]' ) )",
                vec!["@s /* c */ ( pattern => '.*[)]' )"],
            ),
            (
                "merge into t using (select $1 a from @s) s on t.a = s.a",
                vec!["@s"],
            ),
            ("insert into t select $1 from @s", vec!["@s"]),
        ] {
            assert_eq!(found(sql), locations, "{sql}");
        }
    }

    #[test]
    fn text_that_only_looks_like_a_location_is_left() {
        for sql in [
            "select '@s', '@t' from t",
            "select 'from @s' /* from @s */ from t -- from @s",
            "select 1 from t where a is distinct from '@s'",
            "select 1 from t where a is not distinct from '@s'",
            "select extract(day from '@s'), \"from\", '@s' from t",
            "select * from values ('a', '@s'), ('@s', 'b')",
            "insert into t values ('@s'), ('@s')",
            "update t set a = 'x', b = '@s'",
            "select 1 from t group by a, '@s'",
            "select $from, '@s'",
            "select v:from, '@s', t.from, '@s', v:a.join, '@s' from t",
            "select 1 from t where a in ('x', '@s')",
            "select $$ from @s $$",
            "select ' from @s",
        ] {
            assert_eq!(mark(sql).unwrap(), sql, "{sql}");
        }
    }

    #[test]
    fn a_name_holds_the_location_and_its_arguments() {
        let read = |sql: &str| {
            let marked = mark(sql).unwrap().into_owned();
            let name = marked.split('"').collect::<Vec<_>>();
            staged_source(&ObjName(vec![
                name[1..name.len() - 1].join("\"").replace("\"\"", "\""),
            ]))
            .unwrap()
        };
        let source =
            read(r#"select $1 from @"My S"/a.csv (FILE_FORMAT => a."F f", pattern => '.*[.]csv')"#);
        assert_eq!(
            source.location,
            StageLocation {
                stage: StageRef::Named(ObjName(vec!["My S".into()])),
                path: "a.csv".into(),
            }
        );
        assert_eq!(source.format.as_deref(), Some(r#"a."F f""#));
        assert_eq!(source.pattern.as_deref(), Some(".*[.]csv"));
        let source = read("select $1 from @s ()");
        assert_eq!((source.format, source.pattern), (None, None));
        let source = read("select $1 from '@s/a (b)' (file_format => 'f')");
        assert_eq!(source.location.path, "a (b)");
        assert_eq!(source.format.as_deref(), Some("f"));
    }

    #[test]
    fn a_marked_text_can_be_read_as_it_was() {
        let sql = r#"(select 1 from @"a ""b".s (pattern => '"x"'), '@t') || "c""#;
        let marked = mark(sql).unwrap();
        assert_ne!(marked, sql);
        assert_eq!(unmarked(&marked), sql);
        assert_eq!(unmarked("a + \"b\""), "a + \"b\"");
    }

    #[test]
    fn a_location_is_no_source_of_a_change() {
        for sql in [
            "merge into t using @s s on t.a = s.$1 when matched then delete",
            "merge into t using (@s) s on t.a = s.$1 when matched then delete",
            "update t set a = s.$1 from ((@s s))",
            "delete from t using '@s' s where t.a = s.$1",
        ] {
            assert_eq!(mark(sql).unwrap_err().code, "SNOWMOCK-0001", "{sql}");
        }
    }

    #[test]
    fn arguments_that_a_location_does_not_have_fail() {
        for (arguments, code) in [
            ("foo => 'x'", "000002"),
            ("'f'", "000002"),
            ("file_format = 'f'", "002018"),
            ("file_format => (type = csv)", "002018"),
            ("file_format => (type = csv skip_header = 1)", "001003"),
            ("pattern => 'a' file_format => 'f'", "001003"),
            ("pattern => ?", "SNOWMOCK-0001"),
            ("pattern => $p", "SNOWMOCK-0001"),
            ("pattern => 5", "SNOWMOCK-0001"),
            ("pattern => 'a', pattern => 'b'", "SNOWMOCK-0001"),
        ] {
            let e = mark(&format!("select $1 from @s ({arguments})")).unwrap_err();
            assert_eq!(e.code, code, "{arguments}: {}", e.message);
        }
    }
}
