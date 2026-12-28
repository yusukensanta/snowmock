//! Takes secrets out of a statement's text. What is compiled and kept loses the
//! values in a stage's `CREDENTIALS = (…)` and `ENCRYPTION = (…)` (ADR 0017); a
//! log loses those wherever they stand, and every value that is masked before
//! storage (`is_secret`).
//!
//! This reads the text on its own, not through the parser: a text that doesn't
//! parse has to lose its secrets too, since errors and logs repeat it.

use std::borrow::Cow;
use std::ops::Range;

use crate::generic::is_secret;

/// What a value in quotes becomes.
const HIDDEN: &str = "********";
/// What a value without quotes becomes: one word, so that it still reads.
const HIDDEN_WORD: &str = "MASKED";

/// The statement as snowmock runs and keeps it: in `CREATE STAGE`, `ALTER STAGE`
/// and `COPY INTO`, also inside the text of a procedure or a task, every value of
/// `CREDENTIALS` and `ENCRYPTION` is masked, but for the encryption `TYPE`.
/// In a statement that makes a procedure, a function, a task or a pipe, whose
/// text is kept in whatever language it is, every such clause is masked.
#[must_use]
pub fn redact(sql: &str) -> Cow<'_, str> {
    let masked = apply(sql, false);
    if !makes_a_program(sql) {
        return masked;
    }
    match redact_clauses(&masked) {
        Some(kept) => Cow::Owned(kept),
        None => masked,
    }
}

/// Whether `sql` begins as `CREATE … PROCEDURE`, `FUNCTION`, `TASK` or `PIPE`.
fn makes_a_program(sql: &str) -> bool {
    let mut words = tokens(sql)
        .into_iter()
        .filter(|t| t.kind == Kind::Word)
        .map(|t| sql[t.range].to_ascii_uppercase());
    // The words before the kind are few, and the text can be long.
    words.next().is_some_and(|w| w == "CREATE")
        && words
            .take(6)
            .any(|w| matches!(&*w, "PROCEDURE" | "FUNCTION" | "TASK" | "PIPE"))
}

/// The statement as a log may show it: every `CREDENTIALS = (…)` and
/// `ENCRYPTION = (…)` in it is masked, whatever it stands in, and so is the
/// value after a key that [`is_secret`] names, such as `PASSWORD = '…'`.
#[must_use]
pub fn redact_for_log(sql: &str) -> Cow<'_, str> {
    apply(sql, true)
}

/// What a stage keeps as `ENCRYPTION`, as [`redact`] would have left it: for
/// what an earlier version stored. `None` when nothing is to be masked.
#[must_use]
pub fn redact_encryption(value: &str) -> Option<String> {
    let kept = if value.starts_with('(') {
        const HEAD: &str = "CREATE STAGE s ENCRYPTION=";
        redact(&format!("{HEAD}{value}"))[HEAD.len()..].to_string()
    } else {
        HIDDEN.to_string()
    };
    (kept != value).then_some(kept)
}

/// The text an earlier version stored for a task, a pipe, a procedure or a
/// function, masked. Such a version could write a string back with its quotes no
/// longer doubled, so each clause is also read on its own, whatever stands
/// around it.
#[must_use]
pub fn redact_stored(text: &str) -> String {
    let kept = apply(text, false);
    redact_clauses(&kept).unwrap_or_else(|| kept.into_owned())
}

/// Masks each `CREDENTIALS = (key = …)` and `ENCRYPTION = (key = …)` of a text
/// that speaks of a stage or a `COPY`, in whatever it stands: a string of SQL or
/// of another language. A value that is put together from parts stays. `None`
/// when nothing is to be masked.
fn redact_clauses(text: &str) -> Option<String> {
    let upper = text.to_ascii_uppercase();
    if !upper.contains("STAGE") && !upper.contains("COPY") {
        return None;
    }
    // From the last one, so that the places before it stay as they are.
    let mut clauses: Vec<usize> = ["CREDENTIALS", "ENCRYPTION"]
        .iter()
        .flat_map(|word| upper.match_indices(word).map(|(at, _)| at + word.len()))
        .collect();
    clauses.sort_unstable_by(|a, b| b.cmp(a));
    let mut kept = text.to_string();
    for after in clauses {
        let rest = &kept[after..];
        let Some(list) = rest
            .trim_start()
            .strip_prefix('=')
            .and_then(|r| r.trim_start().strip_prefix('('))
        else {
            continue;
        };
        let from = kept.len() - list.len();
        let tokens = tokens(list);
        let code: Vec<&Token> = tokens.iter().filter(|t| t.kind != Kind::Comment).collect();
        // Only `key = value`, not a query or an expression in brackets.
        if code.get(1).is_none_or(|t| &list[t.range.clone()] != "=") {
            continue;
        }
        let mut found = Vec::new();
        values(list, &code, 0, &mut found);
        let found: Vec<(Range<usize>, &str)> = found
            .into_iter()
            .filter(|(range, _)| {
                let value = &list[range.clone()];
                !value.contains("||") && !value.contains(" + ")
            })
            .collect();
        for (range, with) in found.into_iter().rev() {
            kept.replace_range(from + range.start..from + range.end, with);
        }
    }
    (kept != text).then_some(kept)
}

fn apply(sql: &str, everywhere: bool) -> Cow<'_, str> {
    let has = |word: &str| {
        sql.as_bytes()
            .windows(word.len())
            .any(|w| w.eq_ignore_ascii_case(word.as_bytes()))
    };
    // Each key of `is_secret` holds one of the words that only a log looks for.
    let for_log = [
        "password",
        "secret",
        "token",
        "private_key",
        "passphrase",
        "api_key",
    ];
    if !(has("credentials") || has("encryption") || everywhere && for_log.into_iter().any(has)) {
        return Cow::Borrowed(sql);
    }
    let mut found = Vec::new();
    let around = Around {
        stage: everywhere,
        everywhere,
        of: Part::Statement,
    };
    scan(sql, around, &mut found);
    if found.is_empty() {
        return Cow::Borrowed(sql);
    }
    found.sort_by_key(|(range, _)| range.start);
    let mut out = String::with_capacity(sql.len());
    let mut done = 0;
    for (range, with) in found {
        if range.start >= done {
            out.push_str(&sql[done..range.start]);
            out.push_str(with);
            done = range.end;
        }
    }
    out.push_str(&sql[done..]);
    Cow::Owned(out)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A name, a keyword or a number.
    Word,
    /// `'…'` or `$$…$$`: the range is what stands between.
    Text,
    /// A comment, without its marks.
    Comment,
    /// One other character.
    Mark,
}

#[derive(Clone)]
struct Token {
    kind: Kind,
    range: Range<usize>,
    /// Written with `'`, so that what is inside is escaped.
    quoted: bool,
}

fn tokens(text: &str) -> Vec<Token> {
    let token = |kind, range| Token {
        kind,
        range,
        quoted: false,
    };
    let find = |from: usize, mark: &str| text[from..].find(mark).map(|i| from + i);
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        if c.is_whitespace() {
            at += c.len_utf8();
        } else if rest.starts_with("--") || rest.starts_with("//") {
            let end = find(at, "\n").unwrap_or(text.len());
            out.push(token(Kind::Comment, at + 2..end));
            at = end;
        } else if rest.starts_with("/*") {
            let end = find(at + 2, "*/");
            out.push(token(Kind::Comment, at + 2..end.unwrap_or(text.len())));
            at = end.map_or(text.len(), |e| e + 2);
        } else if rest.starts_with("$$") {
            let end = find(at + 2, "$$");
            out.push(token(Kind::Text, at + 2..end.unwrap_or(text.len())));
            at = end.map_or(text.len(), |e| e + 2);
        } else if c == '\'' {
            let end = closing(text, at, b'\'', true);
            out.push(Token {
                kind: Kind::Text,
                range: at + 1..end,
                quoted: true,
            });
            at = (end + 1).min(text.len());
        } else if c == '"' {
            // A quoted name, so that a quote inside it opens nothing.
            let end = (closing(text, at, b'"', false) + 1).min(text.len());
            out.push(token(Kind::Word, at..end));
            at = end;
        } else if is_word(c) {
            let end = rest.find(|c| !is_word(c)).map_or(text.len(), |i| at + i);
            out.push(token(Kind::Word, at..end));
            at = end;
        } else {
            out.push(token(Kind::Mark, at..at + c.len_utf8()));
            at += c.len_utf8();
        }
    }
    out
}

/// Where the quote that opens at `from` is closed, or the end of the text. The
/// quote twice stands for itself, and so does one after a `\` if `escapes`.
fn closing(text: &str, from: usize, quote: u8, escapes: bool) -> usize {
    let bytes = text.as_bytes();
    let mut end = from + 1;
    while end < bytes.len() {
        if escapes && bytes[end] == b'\\' {
            end += 2;
        } else if bytes[end] != quote {
            end += 1;
        } else if bytes.get(end + 1) == Some(&quote) {
            end += 2;
        } else {
            return end;
        }
    }
    text.len()
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || (!c.is_ascii() && !c.is_whitespace())
}

/// The text inside quotes as it is read, and where each of its bytes is written.
fn unquote(written: &str) -> (String, Vec<usize>) {
    let mut text = Vec::with_capacity(written.len());
    let mut places = Vec::with_capacity(written.len() + 1);
    let bytes = written.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let escape = bytes[at] == b'\\' || bytes[at] == b'\'';
        let from = at;
        if escape && at + 1 < bytes.len() {
            at += 1;
        }
        text.push(match (bytes[from], bytes[at]) {
            (b'\\', b'n') => b'\n',
            (b'\\', b't') => b'\t',
            (b'\\', b'r') => b'\r',
            (_, other) => other,
        });
        places.push(from);
        at += 1;
    }
    places.push(written.len());
    (String::from_utf8_lossy(&text).into_owned(), places)
}

/// What stands around a text that is scanned.
#[derive(Clone, Copy)]
struct Around {
    /// It is part of a statement of a stage.
    stage: bool,
    /// Mask wherever a clause stands, as for a log.
    everywhere: bool,
    of: Part,
}

/// Which part of the statement a text is.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    /// The statement itself.
    Statement,
    /// The body of a procedure or another text that runs.
    Body,
    /// A comment, or a text in one. Comments in it aren't read again, which
    /// would go on as long as the text is.
    Comment,
}

/// The words that can stand between `CREATE` and `STAGE`.
const BEFORE_STAGE: [&str; 7] = [
    "OR",
    "REPLACE",
    "TEMP",
    "TEMPORARY",
    "LOCAL",
    "TRANSIENT",
    "VOLATILE",
];

/// Adds what to replace in `text`.
fn scan(text: &str, around: Around, found: &mut Vec<(Range<usize>, &'static str)>) {
    let all = tokens(text);
    let word = |t: &Token| text[t.range.clone()].to_ascii_uppercase();
    let code: Vec<&Token> = all.iter().filter(|t| t.kind != Kind::Comment).collect();
    let is = |i: usize, mark: &str| {
        code.get(i)
            .is_some_and(|t| t.kind == Kind::Mark && &text[t.range.clone()] == mark)
    };
    let mut in_stage = around.stage;
    // The words of the statement so far.
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < code.len() {
        let t = code[i];
        match t.kind {
            Kind::Word => {
                let now = word(t);
                let made = || {
                    words
                        .iter()
                        .rev()
                        .find(|w| !BEFORE_STAGE.contains(&w.as_str()))
                        .is_some_and(|w| w == "CREATE" || w == "ALTER")
                };
                if (now == "STAGE" && made())
                    || (now == "INTO" && words.last().is_some_and(|w| w == "COPY"))
                {
                    in_stage = true;
                }
                let clause = in_stage && (now == "CREDENTIALS" || now == "ENCRYPTION");
                let secret = around.everywhere && is_secret(&now);
                // In a log also `:=`, `==` and `=>`.
                let mut at = i + 1;
                if secret && is(at, ":") {
                    at += 1;
                }
                if (clause || secret) && is(at, "=") {
                    at += 1;
                    while secret && (is(at, "=") || is(at, ">")) {
                        at += 1;
                    }
                    if is(at, "(") {
                        i = values(text, &code, at + 1, found);
                        continue;
                    }
                    if let Some(v) = code.get(at).filter(|v| v.kind == Kind::Text) {
                        found.push((v.range.clone(), HIDDEN));
                        i = at + 1;
                        continue;
                    }
                    if secret
                        && code.get(at).is_some()
                        && ![")", ",", ";"].iter().any(|m| is(at, m))
                    {
                        let (value, last) = bare(text, &code, at);
                        found.push((value, HIDDEN_WORD));
                        i = last + 1;
                        continue;
                    }
                }
                words.push(now);
            }
            Kind::Mark if is(i, ";") => {
                in_stage = around.stage;
                words.clear();
            }
            Kind::Text => {
                // A body of a procedure or a task, or a statement to run: also
                // one that a variable keeps to be run later.
                let last = |w: &str| words.last().is_some_and(|l| l == w);
                let runs = around.everywhere
                    || last("AS")
                    || last("IMMEDIATE")
                    || (around.of != Part::Statement && last("DEFAULT"))
                    || words.first().is_some_and(|w| w == "SET" || w == "LET")
                    || (i >= 2 && is(i - 2, ":") && is(i - 1, "="));
                if runs {
                    let inside = Around {
                        stage: in_stage,
                        of: if around.of == Part::Comment {
                            Part::Comment
                        } else {
                            Part::Body
                        },
                        ..around
                    };
                    nested(text, t, inside, found);
                }
            }
            _ => {}
        }
        i += 1;
    }
    if around.of == Part::Comment {
        return;
    }
    for t in all.iter().filter(|t| t.kind == Kind::Comment) {
        // A comment in a stage's statement can hold an older clause of it.
        let inside = Around {
            stage: in_stage || around.everywhere,
            of: Part::Comment,
            ..around
        };
        nested(text, t, inside, found);
    }
}

fn nested(text: &str, t: &Token, around: Around, found: &mut Vec<(Range<usize>, &'static str)>) {
    let written = &text[t.range.clone()];
    let start = t.range.start;
    let mut inside = Vec::new();
    if t.quoted {
        let (read, places) = unquote(written);
        scan(&read, around, &mut inside);
        let place = |i: usize| places.get(i).map_or(written.len(), |&p| p);
        found.extend(
            inside
                .into_iter()
                .map(|(r, with)| (start + place(r.start)..start + place(r.end), with)),
        );
    } else {
        scan(written, around, &mut inside);
        found.extend(
            inside
                .into_iter()
                .map(|(r, with)| (start + r.start..start + r.end, with)),
        );
    }
}

/// Masks the values of the list that starts at `from`, and gives the index
/// after its `)`.
fn values(
    text: &str,
    code: &[&Token],
    from: usize,
    found: &mut Vec<(Range<usize>, &'static str)>,
) -> usize {
    let mark = |t: &Token| (t.kind == Kind::Mark).then(|| &text[t.range.clone()]);
    let mut depth = 0;
    let mut key = String::new();
    // Whether an `=` came, so that what follows is a value, whatever it holds.
    let mut value = false;
    let mut i = from;
    while i < code.len() {
        let t = code[i];
        match mark(t) {
            Some("(") => depth += 1,
            Some(")") if depth == 0 => return i + 1,
            Some(")") => depth -= 1,
            // The list was never closed: the next statement is not part of it.
            Some(";") => return i,
            Some(",") => value = false,
            _ if t.kind != Kind::Text
                && !value
                && code.get(i + 1).is_some_and(|n| mark(n) == Some("=")) =>
            {
                key = text[t.range.clone()].to_ascii_uppercase();
                value = true;
                i += 1;
            }
            _ if value && key == "TYPE" => {
                key.clear();
                value = false;
            }
            _ if t.kind == Kind::Text => {
                if !t.range.is_empty() {
                    found.push((t.range.clone(), HIDDEN));
                }
                value = false;
            }
            Some(_) if !value => {}
            _ => {
                let (bare, last) = bare(text, code, i);
                found.push((bare, HIDDEN_WORD));
                i = last;
                value = false;
            }
        }
        i += 1;
    }
    i
}

/// A value without quotes, which starts at `from` and goes on to a space, a
/// comma or a `)`: its range and the index of its last token.
fn bare(text: &str, code: &[&Token], from: usize) -> (Range<usize>, usize) {
    let mut end = code[from].range.end;
    let mut last = from;
    while let Some(next) = code.get(last + 1) {
        let ends = next.kind == Kind::Mark && matches!(&text[next.range.clone()], ")" | "," | ";");
        if next.range.start != end || ends {
            break;
        }
        end = next.range.end;
        last += 1;
    }
    (code[from].range.start..end, last)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Built here, so that no text in the repository looks like a key.
    fn dummy(n: u8) -> String {
        format!("dummy{n:02x}{:02x}", n.wrapping_mul(37))
    }

    #[test]
    fn a_stage_loses_every_value_but_the_encryption_type() {
        let (a, b, c) = (dummy(1), dummy(2), dummy(3));
        let sql = format!(
            "create or replace temporary stage s url='s3://b/' \
             credentials = (aws_key_id='{a}' Aws_Secret_Key = '{b}') \
             ENCRYPTION=(TYPE='AWS_CSE' MASTER_KEY='{c}') comment='kept'"
        );
        assert_eq!(
            redact(&sql),
            "create or replace temporary stage s url='s3://b/' \
             credentials = (aws_key_id='********' Aws_Secret_Key = '********') \
             ENCRYPTION=(TYPE='AWS_CSE' MASTER_KEY='********') comment='kept'"
        );
    }

    #[test]
    fn however_it_is_written() {
        let s = dummy(4);
        for sql in [
            format!("alter stage if exists s set credentials=(aws_token=$${s}$$)"),
            format!("alter stage s set credentials=(aws_token={s})"),
            format!("alter stage s set credentials=(aws_token='{s}"),
            format!("alter stage s set credentials=('{s}') x"),
            format!("alter stage s set credentials /* a */ = -- b\n (aws_token='{s}')"),
            format!("alter stage s set /* credentials=(aws_token='{s}') */ url='s3://b/'"),
            format!("-- create stage s credentials=(aws_token='{s}')\nselect 1"),
            format!("copy into @s from t CREDENTIALS=(AZURE_SAS_TOKEN='?sv=1&sig={s}')"),
            format!("create task t as create stage s credentials=(aws_token='{s}')"),
            format!(
                "create procedure p() as $$ begin create stage s credentials=(aws_token='{s}'); end $$"
            ),
            format!("set q = $$create stage s credentials=(aws_token='{s}')$$"),
            format!("begin let q := 'create stage s credentials=(k=''{s}'')'; end"),
            format!("execute immediate 'create stage s credentials=(aws_token=''{s}'')'"),
            format!("create stage \"it's\" url='s3://b/' encryption=(master_key='{s}')"),
            format!("create stage \"$$\" url='s3://b/' encryption=(master_key='{s}')"),
            format!("create stage s encryption\u{a0}=(master_key='{s}')"),
            format!("create stage s\x0bencryption\x0b=(master_key='{s}')"),
            format!("create stage s encryption=(master_key={s}==)"),
            format!("create stage s encryption='{s}'"),
            format!(
                "create procedure p() as $$ declare q string default 'create stage s credentials=(k=''{s}'')'; begin execute immediate :q; end $$"
            ),
            format!(
                "create task t as execute immediate 'alter stage s set credentials=(aws_token=\\'{s}\\')'"
            ),
        ] {
            let kept = redact(&sql);
            assert!(!kept.contains(&s), "{sql} -> {kept}");
            assert!(!redact_for_log(&sql).contains(&s), "{sql}");
        }
    }

    #[test]
    fn long_runs_of_comment_marks_are_read() {
        for mark in ["-", "/", "/* "] {
            let sql = format!("select 1 as encryption {}", mark.repeat(100_000));
            assert_eq!(redact(&sql), sql);
            assert_eq!(redact_for_log(&sql), sql);
        }
    }

    #[test]
    fn other_statements_are_left_as_they_are() {
        for sql in [
            "update t set credentials = (select 'a' from u)",
            "insert into t values ('create stage s credentials=(k=''v'')')",
            "select encryption from t; drop stage s",
            "create table t as select * from stage where encryption = ('none')",
            "create view v as select a from stage where credentials=('x')",
            "create stage s encryption=(type='SNOWFLAKE_SSE')",
        ] {
            assert_eq!(redact(sql), sql);
        }
    }

    #[test]
    fn text_that_an_old_version_wrote_back_loses_it_too() {
        let s = dummy(6);
        for text in [
            format!("create procedure p() as 'begin create stage s credentials=(k='{s}'); end'"),
            format!("begin create stage s credentials=(k='{s}'); end"),
            format!("execute immediate 'alter stage s set credentials=(aws_token='{s}')'"),
        ] {
            let kept = redact_stored(&text);
            assert!(!kept.contains(&s), "{text} -> {kept}");
            assert_eq!(redact_stored(&kept), kept);
        }
        for text in [
            "update stage set credentials = (select 'a' from u)",
            "begin return 'credentials'; end",
        ] {
            assert_eq!(redact_stored(text), text);
        }
    }

    #[test]
    fn a_program_in_any_language_loses_it() {
        let s = dummy(7);
        for sql in [
            format!(
                "create procedure p() returns string language javascript as $$ \
                 snowflake.execute({{sqlText: \"create stage x credentials=(k='{s}')\"}}); $$"
            ),
            format!(
                "create or replace secure function f() returns string language python as \
                 $$ q = \"create stage x encryption=(master_key='{s}')\" $$"
            ),
        ] {
            let kept = redact(&sql);
            assert!(!kept.contains(&s), "{sql} -> {kept}");
        }
        // A value that is put together when it runs is no secret of the text.
        let sql = "create procedure p(k string) returns string language sql as $$ begin \
                   execute immediate 'create stage x credentials=(k=''' || k || ''')'; end $$";
        assert_eq!(redact(sql), sql);
    }

    #[test]
    fn a_log_hides_what_is_masked_before_storage() {
        let s = dummy(8);
        for sql in [
            format!("create user u password = '{s}' must_change_password = true"),
            format!("alter user u set password=$${s}$$"),
            format!("alter user u set password = ('{s}')"),
            format!("alter user u set password={s}"),
            format!("alter user u set password=\"{s}\""),
            format!("alter user u set password=a!{s}"),
            format!("alter user u set PassWord /* a */ = -- b\n '{s}'"),
            format!("alter user u set password='{s}"),
            format!("create secret c type=generic_string secret_string='{s}'"),
            format!("create secret c type=oauth2 oauth_refresh_token='{s}'"),
            format!("alter secret c set token='{s}'"),
            format!("create api integration i api_provider=aws_api_gateway api_key='{s}'"),
            format!("alter api integration i set API_KEY = '{s}'"),
            format!("create security integration i oauth_client_secret = '{s}'"),
            format!("alter user u set private_key='{s}' private_key_passphrase='{s}'"),
            format!("alter user u set x_secret_key='{s}'"),
            format!("create storage integration i azure_credentials=(k='{s}')"),
            format!("alter user u set credentials={s}"),
            format!("execute immediate 'alter user u set password=''{s}'''"),
            format!("create task t as alter user u set password = '{s}'"),
            format!("select 1 -- password='{s}'"),
            format!("call p(password => '{s}')"),
            format!("begin let password := '{s}'; end"),
            format!("create procedure p() language python as $$ password == '{s}' $$"),
        ] {
            let shown = redact_for_log(&sql);
            assert!(!shown.contains(&s), "{sql} -> {shown}");
            // What is compiled and stored is not changed by this.
            assert_eq!(redact(&sql), sql);
        }
        assert_eq!(
            redact_for_log("create user u password = 'p' default_role = r"),
            "create user u password = '********' default_role = r"
        );
    }

    #[test]
    fn a_log_keeps_what_is_no_secret() {
        for sql in [
            "alter user u set must_change_password = true password_policy = p",
            "create password policy p password_min_length = 10",
            "create secret my_secret type = password username = 'u'",
            "select password, token from t where password is null",
            "select 1 from t where password != 'a'",
            "alter user u set password=",
        ] {
            assert_eq!(redact_for_log(sql), sql);
        }
    }

    #[test]
    fn a_log_hides_it_anywhere() {
        let s = dummy(5);
        for sql in [
            format!("select 'create stage s credentials=(k=''{s}'')'"),
            format!("credentials=(k='{s}')"),
        ] {
            assert!(!redact_for_log(&sql).contains(&s), "{sql}");
        }
    }
}
