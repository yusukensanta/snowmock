//! What Snowflake's lexer refuses and sqlparser does not: a `/*` with no end,
//! which the statements about stages took for a comment to the end of the
//! text, and `#`, which sqlparser reads as the start of a comment.
//!
//! This runs before every other reader of a statement, so that none of them
//! acts on a statement Snowflake would not run (issue #563).

use std::borrow::Cow;

use snowmock_core::{SfError, SfResult};

/// # Errors
/// `001003` / `42000` for the first `/*` without `*/`, or `#` outside a
/// string, a quoted name, a comment and a stage location.
pub(crate) fn check(sql: &str) -> SfResult<()> {
    walk(sql, &mut |_, _| {})
}

/// The statement with `_` for each character of the path of every unquoted
/// stage location, for a reader of SQL tokens: there `//`, `--` and `/*` start
/// a comment and `'` a string, which would hide the rest of the statement. All
/// of them are part of the path (recorded 2026-12-27). Lines and columns stay.
pub(crate) fn blank_paths(sql: &str) -> Cow<'_, str> {
    if !sql.contains('@') {
        return Cow::Borrowed(sql);
    }
    let mut paths = Vec::new();
    // What is refused here is refused by `check` first.
    let _ = walk(sql, &mut |start, location| {
        if let Some(slash) = path_start(location) {
            paths.push(start + slash + 1..start + location.len());
        }
    });
    let mut out = String::with_capacity(sql.len());
    let mut from = 0;
    for path in paths {
        out.push_str(&sql[from..path.start]);
        out.extend(sql[path.clone()].chars().map(|_| '_'));
        from = path.end;
    }
    out.push_str(&sql[from..]);
    Cow::Owned(out)
}

/// Where the `/` is that starts the path of a location: the first one that is
/// in no quoted name (`@"a/b"/path`).
fn path_start(location: &str) -> Option<usize> {
    let mut at = 0;
    while let Some(c) = location[at..].chars().next() {
        at += match c {
            '/' => return Some(at),
            '"' => quoted(&location[at..], '"', false),
            c => c.len_utf8(),
        };
    }
    None
}

/// Reads `sql` as [`check`] does, and reports each unquoted stage location with
/// where it starts.
fn walk(sql: &str, location_found: &mut dyn FnMut(usize, &str)) -> SfResult<()> {
    let mut at = 0;
    // In the statements about stages a path keeps `(` and `,`.
    let mut staged = None;
    // Where the last piece of a string ended. A quote right there is the
    // second of a doubled one, inside a literal whose escapes are read already;
    // reading from each one would take time by the square of the length.
    let mut string_end = None;
    while let Some(c) = sql[at..].chars().next() {
        let rest = &sql[at..];
        at += match c {
            // A local path in quotes has no escapes (`C:\dir\`).
            '\'' if starts_with(&rest[1..], "file://") => {
                rest[1..].find('\'').map_or(rest.len(), |end| end + 2)
            }
            '\'' => {
                if string_end != Some(at)
                    && let Err(refused) = crate::literals::read(rest)
                {
                    return Err(escape_refusal(sql, at, &refused));
                }
                let length = quoted(rest, '\'', true);
                string_end = Some(at + length);
                length
            }
            '"' => quoted(rest, '"', false),
            '$' if rest.starts_with("$$") => rest[2..].find("$$").map_or(rest.len(), |end| end + 4),
            '-' if rest.starts_with("--") => line(rest),
            '/' if rest.starts_with("//") => line(rest),
            '/' if rest.starts_with("/*") => match rest[2..].find("*/") {
                Some(end) => end + 4,
                None => return Err(refusal(sql, sql.len(), "parse", "near '<EOF>'")),
            },
            '#' => {
                // Snowflake names the `#` and the character after it.
                let found: String = rest.chars().take(2).collect();
                let found = format!("unexpected '{found}'");
                return Err(refusal(sql, at, "syntax", &found));
            }
            '@' => {
                let length = location(rest, staged == Some(true));
                location_found(at, &rest[..length]);
                length
            }
            // A word, so that `$$` inside a name opens no string.
            c if c.is_alphabetic() || c == '_' => {
                let word = rest
                    .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                    .unwrap_or(rest.len());
                staged.get_or_insert_with(|| {
                    ["put", "get", "list", "ls", "remove", "rm", "copy"]
                        .iter()
                        .any(|verb| rest[..word].eq_ignore_ascii_case(verb))
                });
                if starts_with(rest, "file://") {
                    // Without quotes: up to whitespace, or to a location in
                    // quotes that follows without one, as the Node.js driver
                    // writes it.
                    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                    rest[..end].find("'@").unwrap_or(end)
                } else {
                    word
                }
            }
            c => c.len_utf8(),
        };
    }
    Ok(())
}

/// The statement without the word `SCOPED` of `CREATE [OR REPLACE] SCOPED
/// {TEMPORARY | TEMP} {TABLE | VIEW | STAGE | FILE FORMAT}`, which Snowpark writes
/// for its own temporary objects; `None` when there is none. The word is blanked,
/// so positions stay (recorded 2026-12-26).
pub(crate) fn without_scoped(sql: &str) -> Option<String> {
    let mut at = 0;
    if !next_word(sql, &mut at)?.1.eq_ignore_ascii_case("create") {
        return None;
    }
    let mut word = next_word(sql, &mut at)?;
    if word.1.eq_ignore_ascii_case("or") {
        if !next_word(sql, &mut at)?.1.eq_ignore_ascii_case("replace") {
            return None;
        }
        word = next_word(sql, &mut at)?;
    }
    let (start, scoped) = word;
    let kind = next_word(sql, &mut at)?.1;
    let is = |word: &str, words: &[&str]| words.iter().any(|w| word.eq_ignore_ascii_case(w));
    let temporary = is(kind, &["temporary", "temp"]);
    let object = next_word(sql, &mut at)?.1;
    let of_session = is(object, &["table", "view", "stage", "file"]);
    (scoped.eq_ignore_ascii_case("scoped") && temporary && of_session).then(|| {
        let end = start + scoped.len();
        format!(
            "{}{}{}",
            &sql[..start],
            " ".repeat(scoped.len()),
            &sql[end..]
        )
    })
}

/// The next word after `at`, over whitespace and comments, and where it starts.
fn next_word<'a>(sql: &'a str, at: &mut usize) -> Option<(usize, &'a str)> {
    loop {
        let rest = &sql[*at..];
        let trimmed = rest.trim_start();
        *at += rest.len() - trimmed.len();
        if trimmed.starts_with("--") || trimmed.starts_with("//") {
            *at += line(trimmed);
        } else if let Some(comment) = trimmed.strip_prefix("/*") {
            *at += comment.find("*/")? + 4;
        } else {
            let end = trimmed
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                .unwrap_or(trimmed.len());
            if end == 0 {
                return None;
            }
            let start = *at;
            *at += end;
            return Some((start, &trimmed[..end]));
        }
    }
}

fn starts_with(text: &str, start: &str) -> bool {
    text.get(..start.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(start))
}

/// The length of the string or quoted name at the start of `text`. A doubled
/// quote reads as two of them, one after the other. One without an end takes
/// the rest, for the parser to refuse.
fn quoted(text: &str, quote: char, escapes: bool) -> usize {
    let mut chars = text.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        if c == quote {
            return i + 1;
        }
        if escapes && c == '\\' {
            chars.next();
        }
    }
    text.len()
}

/// The length of a `--` or `//` comment, without its line break.
fn line(text: &str) -> usize {
    text.find('\n').unwrap_or(text.len())
}

/// The length of a stage location, `@stage/path`, which can hold `#`, `/*` and
/// quotes. It ends where [`crate::stage`] ends it.
fn location(text: &str, staged: bool) -> usize {
    let mut at = 1;
    let mut in_path = false;
    while let Some(c) = text[at..].chars().next() {
        at += match c {
            '"' if !in_path => quoted(&text[at..], '"', false),
            ';' | ')' => break,
            c if c.is_whitespace() => break,
            ',' if !staged => break,
            // The arguments of a location in a query: `@s(PATTERN => '..')`.
            '(' if !staged || opens_arguments(&text[at + 1..]) => break,
            c => {
                in_path |= c == '/';
                c.len_utf8()
            }
        };
    }
    at
}

/// Whether what follows a `(` is `)` or `name =>`.
fn opens_arguments(text: &str) -> bool {
    let text = text.trim_start();
    let after = text.trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == '_');
    text.starts_with(')') || after.len() < text.len() && after.trim_start().starts_with("=>")
}

/// The error of an escape in the string that begins at `offset`.
fn escape_refusal(sql: &str, offset: usize, refused: &crate::literals::Refused) -> SfError {
    let before = &sql[..offset];
    let line = before.matches('\n').count() + 1;
    let position = before.rsplit('\n').next().unwrap_or(before).chars().count();
    SfError::new(
        refused.code,
        "42601",
        format!(
            "SQL compilation error: error line {line} at position {position}\n{}",
            refused.what
        ),
    )
}

/// Snowflake's error at the byte `offset`: lines from 1, characters from 0.
fn refusal(sql: &str, offset: usize, kind: &str, what: &str) -> SfError {
    let before = &sql[..offset];
    let line = before.matches('\n').count() + 1;
    let position = before.rsplit('\n').next().unwrap_or(before).chars().count();
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\n{kind} error line {line} at position {position} {what}."),
    )
}
/// Whether `word` stands anywhere in `text`, in any case. For a check that can
/// only find something in a text that has it.
pub(crate) fn mentions(text: &str, word: &str) -> bool {
    text.as_bytes()
        .windows(word.len())
        .any(|w| w.eq_ignore_ascii_case(word.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn a_string_of_doubled_quotes_is_read_once() {
        // 200,000 doubled quotes: read from each one, this took minutes.
        let long = format!("select '{}'", "a''".repeat(200_000));
        assert!(check(&long).is_ok());
    }

    #[test]
    fn an_escape_behind_a_doubled_quote_is_still_checked() {
        for (sql, code, position) in [
            (r"select 'a''b\x4'", "001830", 7),
            (r"select 'a''''\u00'", "001831", 7),
            (r"select 'a''b', 'c''\x4'", "001830", 15),
            (r"select 'a' 'b\x4'", "001830", 11),
        ] {
            let Err(refused) = check(sql) else {
                panic!("{sql} is read")
            };
            assert_eq!(refused.code, code, "{sql}");
            let at = format!("at position {position}\n");
            assert!(refused.message.contains(&at), "{sql}: {}", refused.message);
        }
        assert!(check(r"select 'a''b\x41', 'c''\u0041'''").is_ok());
    }
}
