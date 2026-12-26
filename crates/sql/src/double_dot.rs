//! `database..name` is `database.PUBLIC.name` (recorded 2026-12-26). The text
//! is written out before anything parses it, since every reader of names would
//! otherwise need to know.

/// `sql` with `PUBLIC` between the two dots of every `database..name`, or
/// `None` when it has none. Dots in a string, a comment or the path of a stage
/// or a file stay.
///
/// One pass over the text, and not the tokenizer of the parser: that takes the
/// `//` of `file://` for a comment.
pub(crate) fn written_out(sql: &str) -> Option<String> {
    // Most statements have none, and can be long.
    if !sql.contains("..") {
        return None;
    }
    let mut scan = Scan {
        sql,
        at: 0,
        run: Run::default(),
        before: None,
    };
    let places = scan.places();
    if places.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(sql.len() + places.len() * 6);
    let mut from = 0;
    for place in places {
        out.push_str(&sql[from..place]);
        out.push_str("PUBLIC");
        from = place;
    }
    out.push_str(&sql[from..]);
    Some(out)
}

/// What was written since the last space: a path of a stage has `@…/`, and one
/// of a file `file:`.
#[derive(Default, Clone, Copy)]
struct Run {
    staged: bool,
    path: bool,
    file: bool,
}

struct Scan<'a> {
    sql: &'a str,
    at: usize,
    run: Run,
    /// The last character before this place that is no space or comment.
    before: Option<char>,
}

impl Scan<'_> {
    fn rest(&self) -> &str {
        &self.sql[self.at..]
    }

    /// Where `PUBLIC` belongs: before the second dot of each `name..name`.
    fn places(&mut self) -> Vec<usize> {
        let mut places = Vec::new();
        while let Some(c) = self.rest().chars().next() {
            if c.is_whitespace() {
                self.at += c.len_utf8();
                self.run = Run::default();
            } else if self.comment() {
                self.run = Run::default();
            } else if c == '\'' {
                self.quoted('\'', true);
                self.before = Some(c);
            } else if self.rest().starts_with("$$") {
                let end = self.rest()[2..].find("$$").map(|n| n + 4);
                self.at += end.unwrap_or(self.rest().len());
                self.before = Some(c);
            } else if c == '"' || is_word(c) {
                let (before, run) = (self.before, self.run);
                let name = if c == '"' {
                    self.quoted('"', false);
                    true
                } else {
                    let word = self.word();
                    self.run.file |=
                        word.eq_ignore_ascii_case("file") && self.rest().starts_with(':');
                    c.is_alphabetic() || c == '_'
                };
                self.before = Some(c);
                if name
                    && !matches!(before, Some('.' | ':'))
                    && !(run.path || self.run.file)
                    && self.rest().strip_prefix("..").is_some_and(begins_name)
                {
                    places.push(self.at + 1);
                    // The name behind the dots is no start of another one.
                    self.at += 2;
                    self.before = Some('.');
                }
            } else {
                self.at += c.len_utf8();
                self.run.staged |= c == '@';
                self.run.path |= c == '/' && self.run.staged;
                self.before = Some(c);
            }
        }
        places
    }

    /// Passes a comment, if one begins here.
    fn comment(&mut self) -> bool {
        let rest = self.rest();
        let length = if rest.starts_with("--") || rest.starts_with("//") && !self.run.file {
            rest.find('\n').unwrap_or(rest.len())
        } else if let Some(inside) = rest.strip_prefix("/*") {
            inside.find("*/").map_or(rest.len(), |n| n + 4)
        } else {
            return false;
        };
        self.at += length;
        true
    }

    /// Passes a string or a quoted name. A quote is written twice inside, and
    /// in a string also behind a backslash.
    fn quoted(&mut self, quote: char, escapes: bool) {
        self.at += 1;
        let mut chars = self.sql[self.at..].char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if escapes && c == '\\' {
                chars.next();
            } else if c == quote && chars.next_if(|(_, next)| *next == quote).is_none() {
                self.at += i + 1;
                return;
            }
        }
        self.at = self.sql.len();
    }

    fn word(&mut self) -> &str {
        let from = self.at;
        let length = self
            .rest()
            .find(|c| !is_word(c))
            .unwrap_or(self.rest().len());
        self.at += length;
        &self.sql[from..self.at]
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Whether a name begins here.
fn begins_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_alphabetic() || c == '_' || c == '"')
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::written_out;

    #[test]
    fn names_are_written_out_and_paths_stay() {
        for (sql, out) in [
            ("select * from d..t", "select * from d.PUBLIC.t"),
            (
                "select \"d\"..t.a,\n  d..s.nextval from d..t",
                "select \"d\".PUBLIC.t.a,\n  d.PUBLIC.s.nextval from d.PUBLIC.t",
            ),
            ("list @d..g/a..b", "list @d.PUBLIC.g/a..b"),
            ("list @%d..t", "list @%d.PUBLIC.t"),
            (
                "put file:///tmp/a..b @d..g // d..x",
                "put file:///tmp/a..b @d.PUBLIC.g // d..x",
            ),
            (
                "select concat('@s/',d..t.a), '@s/'||d..s.nextval",
                "select concat('@s/',d.PUBLIC.t.a), '@s/'||d.PUBLIC.s.nextval",
            ),
            (
                "select 'é..', é..t /* 'x */ -- \"",
                "select 'é..', é.PUBLIC.t /* 'x */ -- \"",
            ),
        ] {
            assert_eq!(written_out(sql).as_deref(), Some(out), "{sql}");
        }
        for sql in [
            "select 'd..t', 1 -- d..t",
            "list @s/dir..x",
            "list @~/a..b",
            "list @d.s.g/dir..x",
            "put file:///tmp/a..b @s",
            "select v:a..b from t",
            "select a.b..c from t",
            "select * from d. .t",
            "select v: a..b from t",
            "select 'it''s d..t', 'a\\' d..t', $$ d..t $$",
            "select 1..2, $1..x",
        ] {
            assert_eq!(written_out(sql), None, "{sql}");
        }
    }

    /// A long statement with many of them is read once.
    #[test]
    fn many_names_are_written_out() {
        let sql = format!("select{} from d..t", "d..t.a,".repeat(100_000));
        let written = written_out(&sql).unwrap();
        assert_eq!(written.matches("PUBLIC").count(), 100_001);
    }
}
