//! Staged files as a source of a query: `FROM @stage[/path] [( FILE_FORMAT => ...,
//! PATTERN => ... )]`.
//!
//! A location is not made of SQL tokens (its path may hold `--` or `/*`), so
//! [`mark`] replaces it in the statement's text, before the parser sees it, by a
//! quoted table name that holds the location and its arguments as written. From
//! there on it is a table like any other wherever a table can stand, and
//! [`staged_source`] reads the name again when the statement is prepared.

use std::borrow::Cow;
use std::ops::Range;

use snowmock_core::{SfError, SfResult};

use super::{OptionValue, Scanner, StageLocation, Tok, syntax};
use crate::identifier_fn::{Given, Named, placeholder, variable_name};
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

/// An argument of a staged location whose value is a bind or a variable.
struct Open {
    key: String,
    /// Where the value is in the text.
    start: usize,
    end: usize,
    value: OpenValue,
}

enum OpenValue {
    /// A `?`, by its position among them.
    Bind(usize),
    /// `:1`.
    Numbered(usize),
    /// A session variable, by its name.
    Variable(String),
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

    /// The location at the cursor and the arguments after it. Those whose value
    /// isn't known yet go to `open`.
    fn staged_source(&mut self, open: &mut Vec<Open>) -> SfResult<StagedSource> {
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
            self.staged_argument(&mut source, open)?;
            match self.next()? {
                Some(Tok::Comma) => {}
                Some(Tok::RParen) => return Ok(source),
                _ => return Err(syntax("expected ',' or ')' after an argument")),
            }
        }
    }

    /// `FILE_FORMAT => <name>` or `PATTERN => '<regex>'` at the cursor.
    fn staged_argument(&mut self, source: &mut StagedSource, open: &mut Vec<Open>) -> SfResult<()> {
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
        let known = match key.as_str() {
            "FILE_FORMAT" => &mut source.format,
            "PATTERN" => &mut source.pattern,
            _ => return Err(no_table_arguments()),
        };
        let start = self.pos;
        if let Some(value) = self.open_value()? {
            let end = self.pos;
            open.push(Open {
                key,
                start,
                end,
                value,
            });
            return Ok(());
        }
        // Recorded 2026-12-26: a constant that isn't a string is ignored, and
        // the last of two arguments counts.
        let ignored = |word: &str| {
            word.starts_with(|c: char| c.is_ascii_digit())
                || word.eq_ignore_ascii_case("NULL")
                || key == "PATTERN"
                    && ["TRUE", "FALSE"]
                        .iter()
                        .any(|b| b.eq_ignore_ascii_case(word))
        };
        // The sign of a number.
        if matches!(self.peek_char(), Some('-' | '+')) {
            self.bump();
            if !matches!(self.next()?, Some(Tok::Number(_))) {
                return Err(syntax("expected a number after a sign"));
            }
            return Ok(());
        }
        match (key.as_str(), self.value()?) {
            (_, OptionValue::Word(word)) if ignored(&word) => {}
            (_, OptionValue::Text(text)) | ("FILE_FORMAT", OptionValue::Word(text)) => {
                *known = Some(text);
            }
            // Recorded: one pair in parentheses is a comparison, more are no SQL.
            ("FILE_FORMAT", OptionValue::Options(options)) if options.len() == 1 => {
                return Err(not_constant("FILE_FORMAT=>( … )"));
            }
            ("FILE_FORMAT", OptionValue::Options(_) | OptionValue::List(_)) => {
                return Err(syntax("FILE_FORMAT takes the name of a file format"));
            }
            _ => {
                return Err(SfError::not_supported(format!(
                    "{key} of a staged location that is not a constant"
                )));
            }
        }
        Ok(())
    }

    /// The bind or the session variable at the cursor, if there is one.
    fn open_value(&mut self) -> SfResult<Option<OpenValue>> {
        let rest = self.rest();
        if rest.starts_with('?') {
            let Some(Tok::Placeholder(position)) = self.next()? else {
                return Err(SfError::internal("a placeholder"));
            };
            return Ok(Some(OpenValue::Bind(position)));
        }
        if rest.starts_with('$') && !rest.starts_with("$$") {
            let (name, end) = variable_name(self.text, self.pos);
            self.pos = end;
            return Ok(Some(OpenValue::Variable(name)));
        }
        let digits = rest.strip_prefix(':').unwrap_or_default();
        let length = digits.bytes().take_while(u8::is_ascii_digit).count();
        if let Ok(position) = digits[..length].parse() {
            self.pos += 1 + length;
            return Ok(Some(OpenValue::Numbered(position)));
        }
        Ok(None)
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

/// Calls `found` with the place of each staged location that `sql` reads as a
/// table, arguments included, and those of its arguments whose value isn't
/// known. Returns whether there is one in text that can be read.
fn each_source(
    sql: &str,
    found: &mut dyn FnMut(Range<usize>, Vec<Open>) -> SfResult<()>,
) -> SfResult<bool> {
    let mut s = Scanner {
        text: sql,
        pos: 0,
        stored: false,
        binds: 0,
    };
    let mut any = false;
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
            let mut open = Vec::new();
            s.staged_source(&mut open)?;
            found(start..s.pos, open)?;
            any = true;
            (table, before) = (false, None);
            continue;
        }
        let Ok(tok) = s.next() else {
            // The parser says what is wrong.
            return Ok(false);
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
    Ok(any)
}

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
    let (mut out, mut copied) = (String::new(), 0);
    let any = each_source(sql, &mut |at, open| {
        if let Some(argument) = open.first() {
            return Err(SfError::not_supported(format!(
                "{} of a staged location that is a bind or a variable here",
                argument.key
            )));
        }
        out.push_str(&sql[copied..at.start]);
        out.push('"');
        out.push(MARK);
        out.push_str(&sql[at.clone()].replace('"', "\"\""));
        out.push('"');
        copied = at.end;
        Ok(())
    })?;
    if !any {
        return Ok(Cow::Borrowed(sql));
    }
    out.push_str(&sql[copied..]);
    Ok(Cow::Owned(out))
}

/// Whether `sql`, without locations, has a bind like `:1`, which the ends of
/// `a::1` and `[1:2]` are not.
fn has_numbered_binds(sql: &str) -> bool {
    let mut s = Scanner {
        text: sql,
        pos: 0,
        stored: false,
        binds: 0,
    };
    loop {
        s.skip();
        let before = sql[..s.pos].chars().next_back();
        match s.next() {
            Ok(Some(Tok::Other(':'))) => {
                let operand = |c: char| c.is_alphanumeric() || "_$)]'\":".contains(c);
                if !before.is_some_and(operand) && s.peek_char().is_some_and(|c| c.is_ascii_digit())
                {
                    return true;
                }
            }
            Ok(Some(_)) => {}
            _ => return false,
        }
    }
}

/// Puts the values of binds and session variables into the arguments of staged
/// locations: `FROM @s (PATTERN => ?, FILE_FORMAT => $f)`. Returns `None` when
/// `sql` has no such argument.
///
/// # Errors
/// `002320` for a bind that isn't a string, `002049` and `002211` for a bind or
/// a variable that is missing (recorded 2026-12-26).
pub fn resolve_staged_arguments(sql: &str, given: Given<'_>) -> SfResult<Option<Named>> {
    // The text of a view or a task is stored as it is written, variables
    // included (recorded 2026-12-26).
    let mut first = Scanner {
        text: sql,
        pos: 0,
        stored: false,
        binds: 0,
    };
    if ["CREATE", "ALTER"].contains(&first.peek_word().as_str()) {
        return Ok(None);
    }
    let (mut out, mut copied, mut binds) = (String::new(), 0, Vec::new());
    // Whatever else is wrong with a location, the compiler says.
    let mut wrong = None;
    let read = each_source(sql, &mut |_, open| {
        for argument in open {
            let bind = |position: usize| match (given.bind)(position) {
                Ok(Some(text)) => Ok(Some(text)),
                Ok(None) => Err(placeholder(sql, argument.start, "?").missing_bind()),
                // Recorded as it is, with the braces.
                Err(_) => Err(SfError::new(
                    "002320",
                    "42601",
                    format!(
                        "Invalid bind value {{0}} for Stage option {}\n",
                        argument.key
                    ),
                )),
            };
            let value = match &argument.value {
                OpenValue::Bind(position) => {
                    binds.push(*position);
                    bind(*position)
                }
                OpenValue::Numbered(position) => bind(*position),
                OpenValue::Variable(name) => (given.variable)(name)
                    .ok_or_else(|| placeholder(sql, argument.start, "$").missing_variable(name)),
            };
            let value = value.inspect_err(|e| wrong = Some(e.clone()))?;
            out.push_str(&sql[copied..argument.start]);
            match value {
                Some(text) => {
                    let text = text.replace('\\', "\\\\").replace('\'', "''");
                    out.push('\'');
                    out.push_str(&text);
                    out.push('\'');
                }
                // A variable that holds no string is ignored.
                None => out.push_str("NULL"),
            }
            copied = argument.end;
        }
        Ok(())
    });
    if let Some(e) = wrong {
        return Err(e);
    }
    if copied == 0 || !matches!(read, Ok(true)) {
        return Ok(None);
    }
    out.push_str(&sql[copied..]);
    // Those would mean other binds when the `?` are gone.
    let has_numbered = |sql: &str| Ok::<_, SfError>(has_numbered_binds(&mark(sql)?));
    if !binds.is_empty() && has_numbered(&out)? {
        return Err(SfError::not_supported(
            "a ? in the arguments of a staged location beside numbered binds (:1)",
        ));
    }
    Ok(Some(Named { sql: out, binds }))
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
    s.staged_source(&mut Vec::new())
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
            ("pattern => a", "SNOWMOCK-0001"),
        ] {
            let e = mark(&format!("select $1 from @s ({arguments})")).unwrap_err();
            assert_eq!(e.code, code, "{arguments}: {}", e.message);
        }
    }

    fn resolved(sql: &str) -> SfResult<Option<Named>> {
        let given = Given {
            bind: &|position| match position {
                1 => Ok(Some("a'\\.b".to_string())),
                2 => Ok(None),
                _ => Err(SfError::internal("no string")),
            },
            variable: &|name| match name {
                "V" => Some(Some("f".to_string())),
                "N" => Some(None),
                _ => None,
            },
        };
        resolve_staged_arguments(sql, given)
    }

    #[test]
    fn binds_and_variables_in_arguments_get_their_values() {
        for (sql, expected, binds) in [
            ("select ? from @s (pattern => ?) where a = ?", None, vec![2]),
            (
                "select $1 from @s (pattern => ?, file_format => $v) t where a = ?",
                Some(
                    "select $1 from @s (pattern => 'a''\\\\.b', file_format => 'f') t where a = ?",
                ),
                vec![1],
            ),
            (
                "select $1 from @s (file_format => $n) join @u (pattern => :1) x",
                Some("select $1 from @s (file_format => NULL) join @u (pattern => 'a''\\\\.b') x"),
                vec![],
            ),
        ] {
            match (resolved(sql), expected) {
                (Ok(Some(named)), Some(expected)) => {
                    assert_eq!((named.sql.as_str(), named.binds), (expected, binds));
                }
                (Err(e), None) => assert_eq!(e.code, "002049"),
                (other, _) => panic!("{sql}: {other:?}"),
            }
        }
        // Not an argument of a location, or nothing to replace.
        for sql in [
            "select f(pattern => ?) from t",
            "select $1 from @s where a = ?",
            "select '@s (pattern => ?)'",
            "copy into t from @s pattern = ?",
            "create view v as select $1 from @s (pattern => $u)",
            "create task k as insert into t select $1 from @s (pattern => ?)",
        ] {
            assert_eq!(resolved(sql).unwrap(), None, "{sql}");
        }
        let e = resolved("select ?, ?, $1 from @s (pattern => ?)").unwrap_err();
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("002320", "42601"));
        assert_eq!(
            e.message,
            "Invalid bind value {0} for Stage option PATTERN\n"
        );
        let e = resolved("select $1 from @s (pattern => ?) where a = :2").unwrap_err();
        assert_eq!(e.code, "SNOWMOCK-0001");
        // These have no numbered bind.
        for sql in [
            "select $1 from @s/2026-12-26T10:00:00/ (pattern => ?)",
            "select $1, [1, 2, 3][1:2], $1::int, ':1' from @s (pattern => ?)",
        ] {
            assert_eq!(resolved(sql).unwrap().unwrap().binds, [1], "{sql}");
        }
        let e = resolved("select $1\nfrom @s (pattern => $u)").unwrap_err();
        let place = "error line 2 at position 20\nSession variable '$U' does not exist";
        assert_eq!(e.message, format!("SQL compilation error: {place}"));
    }
}
