//! Takes secrets out of a statement's text. What is compiled and kept loses the
//! values in a stage's `CREDENTIALS = (…)` and `ENCRYPTION = (…)`, and, in the
//! text of a program, the values that a `CREATE` or `ALTER` of a user, a secret
//! or an integration masks before storage (`is_secret`) (ADR 0017). Anything
//! else in such a text is data and stays. A log loses them wherever they stand.
//!
//! This reads the text on its own, not through the parser: a text that doesn't
//! parse has to lose its secrets too, since errors and logs repeat it.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

use crate::generic::{MODIFIERS, is_secret};

/// What a value in quotes becomes.
const HIDDEN: &str = "********";
/// What a literal with a letter in front, such as `x'…'`, becomes.
pub(crate) const HIDDEN_LITERAL: &str = "'********'";
/// What a value without quotes becomes: one word, so that it still reads.
const HIDDEN_WORD: &str = "MASKED";

/// The statement as snowmock runs and keeps it: in `CREATE STAGE`, `ALTER STAGE`
/// and `COPY INTO`, also inside the text of a procedure or a task, every value of
/// `CREDENTIALS` and `ENCRYPTION` is masked, but for the encryption `TYPE`.
/// In a statement that makes a procedure, a function, a task, an alert or a
/// pipe, whose text is kept in whatever language it is, every such clause is
/// masked, and so is the secret of each statement in it that would mask it
/// when it runs. Among the clauses of a generic object the value of every secret key
/// is masked (`clauses.rs`).
#[must_use]
pub fn redact(sql: &str) -> Cow<'_, str> {
    match crate::clauses::redact_clauses_of(sql) {
        Cow::Borrowed(sql) => redact_texts(sql),
        Cow::Owned(sql) => Cow::Owned(redact_texts(&sql).into_owned()),
    }
}

/// [`redact`] without the clauses of generic objects.
pub(crate) fn redact_texts(sql: &str) -> Cow<'_, str> {
    let program = makes_a_program(sql);
    let masked = apply(
        sql,
        if program {
            Over::Program
        } else {
            Over::Statement
        },
    );
    if !program {
        return masked;
    }
    match redact_clauses(&masked) {
        Some(kept) => Cow::Owned(kept),
        None => masked,
    }
}

/// Whether `sql` begins as `CREATE … PROCEDURE`, `FUNCTION`, `TASK`, `ALERT` or
/// `PIPE`, or changes what a task or an alert runs.
fn makes_a_program(sql: &str) -> bool {
    let mut words = tokens(sql)
        .into_iter()
        .filter(|t| t.kind == Kind::Word)
        .map(|t| sql[t.range].to_ascii_uppercase());
    // The words before the kind are few, and the text can be long.
    match words.next().as_deref() {
        Some("CREATE") => words
            .find(|w| {
                let before = [
                    "OR",
                    "REPLACE",
                    "ALTER",
                    "AGGREGATE",
                    "EXTERNAL",
                    "DATA",
                    "METRIC",
                ];
                !before.contains(&w.as_str()) && !MODIFIERS.contains(&w.as_str())
            })
            .is_some_and(|w| matches!(&*w, "PROCEDURE" | "FUNCTION" | "TASK" | "ALERT" | "PIPE")),
        Some("ALTER") => words.next().is_some_and(|w| w == "TASK" || w == "ALERT"),
        _ => false,
    }
}

/// The statement as a log may show it: every `CREDENTIALS = (…)` and
/// `ENCRYPTION = (…)` in it is masked, whatever it stands in, and so is the
/// value after a key that [`is_secret`] names, such as `PASSWORD = '…'`.
#[must_use]
pub fn redact_for_log(sql: &str) -> Cow<'_, str> {
    match crate::clauses::redact_clauses_in(sql) {
        Cow::Borrowed(sql) => redact_all(sql),
        Cow::Owned(sql) => Cow::Owned(redact_all(&sql).into_owned()),
    }
}

fn redact_all(sql: &str) -> Cow<'_, str> {
    let masked = apply(sql, Over::Log);
    // Also what stands in a string of another language.
    match written(&masked, false) {
        found if found.is_empty() => masked,
        found => Cow::Owned(replaced(&masked, found)),
    }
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
    let kept = apply(text, Over::Statement);
    redact_clauses(&kept).unwrap_or_else(|| kept.into_owned())
}

/// [`redact_stored`] for the text that a task, a pipe, an alert, a procedure or
/// a function keeps, masked as [`redact`] would have left it. `body` is for the
/// body of a routine, which stands for itself, `sql` is false for one in
/// another language, and `old` is for a routine that a version up to v0.14.13
/// stored: it could write a string back with its quotes no longer doubled, so
/// that the text can't be read as SQL.
#[must_use]
pub fn redact_stored_program(text: &str, body: bool, sql: bool, old: bool) -> String {
    let over = match (sql, body) {
        (false, _) => Over::Statement,
        (true, false) => Over::Program,
        (true, true) => Over::Body,
    };
    let mut kept = apply(text, over).into_owned();
    if let Some(clauses) = redact_clauses(&kept) {
        kept = clauses;
    }
    let found = if !sql {
        written_in_strings(&kept)
    } else if old {
        read_values(&kept, true, lost_value)
    } else {
        Vec::new()
    };
    kept = replaced(&kept, found);
    kept
}

/// Follows the words of a statement, to tell whether they have made or changed
/// an object whose secrets are masked before storage.
#[derive(Clone, Copy, Default)]
struct Head {
    /// The words end in `CREATE` or `ALTER`, with what may stand before the
    /// kind of the object.
    making: bool,
    /// How many more words may come before `INTEGRATION`.
    integration: u8,
    found: bool,
}

impl Head {
    /// Takes the next word, in upper case.
    fn push(&mut self, word: &str) {
        match word {
            "CREATE" | "ALTER" => {
                self.making = true;
                self.integration = 0;
            }
            "OR" | "REPLACE" if self.making => {}
            _ if self.making && MODIFIERS.contains(&word) => {}
            _ => {
                if self.making {
                    self.found |= matches!(word, "USER" | "SECRET" | "INTEGRATION");
                    let kinds = [
                        "API",
                        "SECURITY",
                        "STORAGE",
                        "NOTIFICATION",
                        "CATALOG",
                        "EXTERNAL",
                    ];
                    self.integration = if kinds.contains(&word) { 2 } else { 0 };
                    self.making = false;
                } else if self.integration > 0 {
                    self.integration -= 1;
                    self.found |= word == "INTEGRATION";
                }
            }
        }
    }
}

/// [`written`] in each string of a text in another language, on its own: the
/// statement ends where its string does, so that code after it is not read as
/// part of it. Strings that only blanks, `+` and brackets part are one.
///
/// Where a string begins depends on the language, on its comments and on what
/// else holds a quote, so the text is read in several ways, and what any of
/// them finds is masked.
fn written_in_strings(code: &str) -> Vec<(Range<usize>, &'static str)> {
    let mut found = Vec::new();
    for comments in [&[][..], &["//", "/*"], &["#"]] {
        for left_out in ["", "'", "\""] {
            in_strings(code, comments, left_out, &mut found);
        }
    }
    statement_strings(code, &mut found);
    found
}

/// [`written`] in each string that begins with `CREATE` or `ALTER`, whatever
/// holds a quote before it.
fn statement_strings(code: &str, found: &mut Vec<(Range<usize>, &'static str)>) {
    let bytes = code.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let quote = bytes[at];
        at += 1;
        if !matches!(quote, b'\'' | b'"' | b'`') {
            continue;
        }
        let rest = bytes[at..].trim_ascii_start();
        let begins = |word: &[u8]| {
            rest.get(..word.len())
                .is_some_and(|w| w.eq_ignore_ascii_case(word))
        };
        if !(begins(b"create") || begins(b"alter")) {
            continue;
        }
        let mut end = at;
        while end < bytes.len() && bytes[end] != quote && !(quote != b'`' && bytes[end] == b'\n') {
            end += if bytes[end] == b'\\' { 2 } else { 1 };
        }
        let mut end = end.min(bytes.len());
        while !code.is_char_boundary(end) {
            end += 1;
        }
        found.extend(
            written(&code[at..end], true)
                .into_iter()
                .map(|(value, with)| (at + value.start..at + value.end, with)),
        );
        at = end;
    }
}

/// One way of reading [`written_in_strings`]: with these comments, and without
/// the strings in `left_out`.
fn in_strings(
    code: &str,
    comments: &[&str],
    left_out: &str,
    found: &mut Vec<(Range<usize>, &'static str)>,
) {
    // The strings that are one, and where each stands there and in the code.
    let mut joined = String::new();
    let mut parts: Vec<(usize, Range<usize>)> = Vec::new();
    let mut read = |joined: &mut String, parts: &mut Vec<(usize, Range<usize>)>| {
        for (value, with) in written(joined, true) {
            // A reading that leaves a quote out can take code for a string.
            if !left_out.is_empty() && with == HIDDEN_WORD {
                continue;
            }
            // One that is put together from two strings stays.
            let part = parts.partition_point(|(at, _)| *at <= value.start);
            if let Some((at, stands)) = part.checked_sub(1).map(|i| &parts[i])
                && value.end - at <= stands.len()
            {
                found.push((
                    stands.start + value.start - at..stands.start + value.end - at,
                    with,
                ));
            }
        }
        joined.clear();
        parts.clear();
    };
    let mut at = 0;
    // Where the last string ended.
    let mut last = 0;
    let bytes = code.as_bytes();
    while let Some(c) = code[at..].chars().next() {
        let rest = &code[at..];
        if let Some(comment) = comments.iter().find(|c| rest.starts_with(**c)) {
            let close = if *comment == "/*" { "*/" } else { "\n" };
            at = rest[comment.len()..]
                .find(close)
                .map_or(code.len(), |i| at + comment.len() + i + close.len());
            continue;
        }
        let Some(quote) = ["\"\"\"", "\'\'\'", "\"", "\'", "`"]
            .into_iter()
            .find(|q| rest.starts_with(q) && !(q.len() == 1 && left_out == *q))
        else {
            at += c.len_utf8();
            continue;
        };
        let from = at + quote.len();
        // A quote alone ends with its line.
        let single = quote == "\"" || quote == "\'";
        let mut end = from;
        while end < bytes.len()
            && !bytes[end..].starts_with(quote.as_bytes())
            && !(single && bytes[end] == b'\n')
        {
            end += if bytes[end] == b'\\' { 2 } else { 1 };
        }
        let mut end = end.min(bytes.len());
        // An escape can end inside a character of several bytes.
        while !code.is_char_boundary(end) {
            end += 1;
        }
        if !code[last..at]
            .chars()
            .all(|c| c.is_whitespace() || "+()\\".contains(c))
        {
            read(&mut joined, &mut parts);
        }
        parts.push((joined.len(), from..end));
        joined.push_str(&code[from..end]);
        at = if code[end..].starts_with(quote) {
            end + quote.len()
        } else {
            end
        };
        last = at;
    }
    read(&mut joined, &mut parts);
}

/// The values written as `KEY = …` in a text that isn't read as SQL, for a key
/// that [`is_secret`] names. With `of_statement`, only where the words since
/// the last `;` make or change an object that masks it.
fn written(text: &str, of_statement: bool) -> Vec<(Range<usize>, &'static str)> {
    read_values(text, of_statement, value_after)
}

/// The value of `= '…'` at `from` in a text whose quotes are no longer doubled:
/// it ends at the next quote. Two quotes there are data inside a string, and so
/// is what `||` joins.
fn lost_value(text: &str, from: usize) -> Option<(Range<usize>, bool)> {
    let rest = text[from..].trim_start().strip_prefix('=')?.trim_start();
    let (inside, quote) = match rest.strip_prefix("$$") {
        Some(inside) => (inside, "$$"),
        None => (
            rest.strip_prefix('\'').filter(|r| !r.starts_with('\''))?,
            "'",
        ),
    };
    let start = text.len() - inside.len();
    let value = &inside[..inside.find(quote)?];
    // And a string that ends behind the `=` is followed by the rest of its list.
    let joined = value.trim_start().starts_with("||")
        || value.trim_start().starts_with(')')
        || value.trim_end().ends_with("||");
    (!joined).then_some((start..start + value.len(), true))
}

/// The definition of an alert as v0.20.0 stored it, with the quotes in its
/// action no longer doubled, so that it can't be read as SQL: in an action that
/// makes or changes something or runs a text, each value in quotes of such a
/// statement is masked, up to the next quote. Another action holds data.
#[must_use]
pub fn redact_stored_alert(text: &str) -> String {
    let kept = redact_stored(text);
    let Some(from) = action_that_can_hold_a_secret(&kept) else {
        return kept;
    };
    let found = read_values(&kept[from..], true, lost_value)
        .into_iter()
        .map(|(value, with)| (from + value.start..from + value.end, with))
        .collect();
    replaced(&kept, found)
}

/// Where the first action behind a `THEN` begins that is no query and no DML.
fn action_that_can_hold_a_secret(text: &str) -> Option<usize> {
    let code: Vec<Token> = tokens(text)
        .into_iter()
        .filter(|t| t.kind != Kind::Comment)
        .collect();
    let is = |t: &Token, words: &[&str]| {
        words
            .iter()
            .any(|w| text[t.range.clone()].eq_ignore_ascii_case(w))
    };
    let found = code.windows(2).find_map(|w| {
        let acts = is(&w[1], &["ALTER", "CREATE", "EXECUTE", "BEGIN", "DECLARE"]);
        (is(&w[0], &["THEN"]) && acts).then_some(w[1].range.start)
    });
    // A quote that lost its double can leave the `THEN` inside a string.
    found.or_else(|| {
        let upper = text.to_ascii_uppercase();
        upper.match_indices("THEN").find_map(|(at, then)| {
            let rest = upper[at + then.len()..].trim_start();
            ["ALTER", "CREATE", "EXECUTE", "BEGIN", "DECLARE"]
                .iter()
                .any(|w| rest.starts_with(w))
                .then_some(at)
        })
    })
}

/// Reads the value behind a key at a place, and whether it stands in quotes.
type ValueAt = fn(&str, usize) -> Option<(Range<usize>, bool)>;

/// [`written`], with values read by `value_at`.
fn read_values(
    text: &str,
    of_statement: bool,
    value_at: ValueAt,
) -> Vec<(Range<usize>, &'static str)> {
    let bytes = text.as_bytes();
    let is_word = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_';
    let mut found = Vec::new();
    let mut head = Head::default();
    let mut at = 0;
    // Where the last word ended.
    let mut last = 0;
    // Where the last value in quotes ends: a `;` before that ends no statement.
    let mut quoted_to = 0;
    while at < bytes.len() {
        if bytes[at] == b';' && at >= quoted_to {
            head = Head::default();
        }
        if !is_word(&bytes[at]) {
            at += 1;
            continue;
        }
        let from = at;
        at = bytes[from..]
            .iter()
            .position(|c| !is_word(c))
            .map_or(bytes.len(), |i| from + i);
        let mut word = text[from..at].to_ascii_uppercase();
        // `\n` and the like stand between the words of a string.
        if word.len() > 1 && from > 0 && bytes[from - 1] == b'\\' {
            word.remove(0);
        }
        // The kind stands behind `CREATE` with blanks only, not as in
        // `create(user)`.
        if !bytes[last..from]
            .iter()
            .all(|c| c.is_ascii_whitespace() || *c == b'\\')
        {
            head.making = false;
        }
        head.push(&word);
        last = at;
        // What is in quotes is read all the same: it can be a statement.
        if let Some(value) = quoted_after(text, at) {
            quoted_to = quoted_to.max(value.end);
        }
        if is_secret(&word)
            && (!of_statement || head.found)
            && let Some((value, quoted)) = value_at(text, at)
        {
            let whole = prefixed_end(text, &value).filter(|_| !quoted);
            if let Some(end) = whole {
                found.push((value.start..end, HIDDEN_LITERAL));
            } else if !kept_as_it_is(&text[value.clone()])
                && (quoted
                    || is_plain(text, &value) && !names_no_secret(&word, &text[value.clone()]))
            {
                found.push((value.clone(), if quoted { HIDDEN } else { HIDDEN_WORD }));
            }
            // A secret, or a long word, is read once.
            at = whole.unwrap_or(value.end);
            last = at;
        }
    }
    found
}

/// Whether a value is no secret as written: empty, masked, or put together when
/// it runs.
fn kept_as_it_is(value: &str) -> bool {
    let joined = |mark: &str| mark.starts_with('+') || mark.starts_with("||");
    value.is_empty()
        || value == HIDDEN
        || value == HIDDEN_WORD
        || value.starts_with(['"', '`']) && joined(value[1..].trim_start())
        || value.starts_with("${") && value.ends_with('}')
}

/// The value of `= …` at `from`, and whether it stands in quotes: without
/// them, or between them.
fn value_after(text: &str, from: usize) -> Option<(Range<usize>, bool)> {
    if let Some(value) = quoted_after(text, from) {
        return Some((value, true));
    }
    let rest = text[from..].trim_start().strip_prefix('=')?.trim_start();
    let start = text.len() - rest.len();
    let ends = |c: char| c.is_whitespace() || "'\"`,;()+\\".contains(c);
    let end = rest.find(ends).unwrap_or(rest.len());
    (end > 0).then_some((start..start + end, false))
}

/// Whether a value without quotes is none: a word of SQL, or a name of
/// another object.
fn names_no_secret(key: &str, value: &str) -> bool {
    key == "WEBHOOK_SECRET"
        || value.contains('.')
        || ["NULL", "TRUE", "FALSE"]
            .iter()
            .any(|word| value.eq_ignore_ascii_case(word))
}

/// Whether a value without quotes is one: anything else says where the value
/// comes from.
fn is_plain(text: &str, value: &Range<usize>) -> bool {
    let rest = &text[value.end..];
    !text[value.start..].starts_with([':', '?', '$', '{', '=', '>', '%'])
        && !rest.starts_with('(')
        && !rest.trim_start().starts_with(['+', '|'])
}

/// Where `x'…'` ends, when the word of `value` is the letter in front of a
/// literal.
fn prefixed_end(text: &str, value: &Range<usize>) -> Option<usize> {
    let rest = text[value.end..].strip_prefix('\'')?;
    let inside = rest.find('\'').map_or(rest.len(), |i| i + 1);
    (value.len() == 1).then_some(value.end + 1 + inside)
}

/// The inside of the quotes of `= '…'` at `from`, however they are written.
fn quoted_after(text: &str, from: usize) -> Option<Range<usize>> {
    let rest = text[from..].trim_start().strip_prefix('=')?.trim_start();
    let start = text.len() - rest.len();
    // Also with the quotes doubled, as inside a string of SQL; `''` alone is
    // an empty value.
    let empty = |c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | '\'');
    if let Some(inside) = rest.strip_prefix("''")
        && !inside.is_empty()
        && !inside.starts_with(empty)
    {
        let end = inside.find("''")?;
        return Some(start + 2..start + 2 + end);
    }
    if let Some(inside) = rest.strip_prefix("\\'") {
        let mut end = inside.find("\\'")?;
        // Twice stands for the quote itself.
        while inside[end + 2..].starts_with("\\'") {
            end += 4 + inside[end + 4..].find("\\'")?;
        }
        return Some(start + 2..start + 2 + end);
    }
    if rest.starts_with('\'') {
        let end = closing(text.as_bytes(), start, b'\'', true);
        return (end < text.len()).then_some(start + 1..end);
    }
    let inside = rest.strip_prefix("$$")?;
    let end = inside.find("$$")?;
    Some(start + 2..start + 2 + end)
}

/// Masks each `CREDENTIALS = (key = …)` and `ENCRYPTION = (key = …)` of a text
/// that speaks of a stage or a `COPY`, in whatever it stands: a string of SQL or
/// of another language. A value that is put together from parts stays. `None`
/// when nothing is to be masked.
///
/// Each clause is read from its own place on, from the last one to the first,
/// so that one sees what is masked behind it. A reading stops reading where it
/// meets one made before (`Seen`): a text of many lists that don't end would
/// otherwise be read to its end once for each, and so would a long value joined
/// with `||` ([`Joined`]). A text made for it can still take quadratic time:
/// lists that each mask something far behind them, or that each read one long
/// token, or a long run of tokens that stays for another reason.
fn redact_clauses(text: &str) -> Option<String> {
    let upper = text.to_ascii_uppercase();
    if !upper.contains("STAGE") && !upper.contains("COPY") {
        return None;
    }
    let mut clauses: Vec<usize> = ["CREDENTIALS", "ENCRYPTION"]
        .iter()
        .flat_map(|word| upper.match_indices(word).map(|(at, _)| at + word.len()))
        .collect();
    clauses.sort_unstable_by(|a, b| b.cmp(a));
    let mut kept = Tail::new(text);
    let mut seen = Seen::default();
    let mut unclosed = Unclosed::default();
    let mut joined = Joined::default();
    let mut changed = false;
    for after in clauses {
        kept.reach(after);
        let rest = kept.bytes();
        let Some(list) = trim_start(rest)
            .strip_prefix(b"=")
            .and_then(|r| trim_start(r).strip_prefix(b"("))
        else {
            continue;
        };
        let from = rest.len() - list.len();
        let mut code = Lexed::new(list, &mut unclosed);
        // Only `key = value`, not a query or an expression in brackets.
        if code.get(1).is_none_or(|t| &list[t.range] != b"=") {
            continue;
        }
        let mut found = Vec::new();
        let mut walk = Walk::new(&mut seen, &mut joined, list.len());
        values(list, &mut code, 0, &mut found, &mut walk);
        found.retain(|(range, with)| {
            let value = &list[range.clone()];
            value != with.as_bytes()
                && find_in(value, b"||").is_none()
                && find_in(value, b" + ").is_none()
        });
        let end = found.last().map_or(0, |(range, _)| range.end);
        walk.keep(end);
        if found.is_empty() {
            continue;
        }
        changed = true;
        unclosed.keep(list.len() - end);
        joined.keep(list.len() - end);
        let mut masked = Vec::with_capacity(end);
        let mut done = 0;
        for (range, with) in found {
            masked.extend_from_slice(&list[done..range.start]);
            masked.extend_from_slice(with.as_bytes());
            done = range.end;
        }
        kept.replace(from, from + end, &masked);
    }
    if !changed {
        return None;
    }
    kept.reach(0);
    // Only whole values give way to other text.
    Some(String::from_utf8_lossy(kept.bytes()).into_owned())
}

/// The end of a text, as far as it has been asked for, which can be changed
/// near its start at the cost of the change alone.
struct Tail<'a> {
    text: &'a str,
    /// What of `text` is not yet in `buf`.
    left: usize,
    /// Holds the end from `start` on.
    buf: Vec<u8>,
    start: usize,
}

impl<'a> Tail<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            left: text.len(),
            buf: vec![0; text.len()],
            start: text.len(),
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.buf[self.start..]
    }

    /// Takes in the text from `at` on.
    fn reach(&mut self, at: usize) {
        if at < self.left {
            self.prepend(&self.text.as_bytes()[at..self.left]);
            self.left = at;
        }
    }

    fn prepend(&mut self, bytes: &[u8]) {
        if bytes.len() > self.start {
            let room = self.buf.len() + bytes.len();
            let mut buf = vec![0; room];
            buf.extend_from_slice(&self.buf[self.start..]);
            self.start = room;
            self.buf = buf;
        }
        self.start -= bytes.len();
        self.buf[self.start..self.start + bytes.len()].copy_from_slice(bytes);
    }

    /// Puts `with` where `from..to` of [`Tail::bytes`] stands.
    fn replace(&mut self, from: usize, to: usize, with: &[u8]) {
        let head = self.buf[self.start..self.start + from].to_vec();
        self.start += to;
        self.prepend(with);
        self.prepend(&head);
    }
}

/// How long an end of the text is known to hold no end of a comment, so that
/// comments that stay open are not each searched to the end of the text.
/// Masking adds neither mark.
#[derive(Default)]
struct Unclosed {
    block: usize,
    line: usize,
}

impl Unclosed {
    /// Holds on to what stands in the last `untouched` bytes alone: masking
    /// moves and shortens what is before them.
    fn keep(&mut self, untouched: usize) {
        self.block = self.block.min(untouched);
        self.line = self.line.min(untouched);
    }
}

/// What a reading of a list met at a place where no value was awaited: where the
/// list of that depth ends. The places count from the end of the text, which
/// masking in front of them leaves as they are.
#[derive(Default)]
struct Seen(BTreeMap<usize, Exit>);

#[derive(Clone, Copy)]
enum Exit {
    /// At a `;` or the end of the text, whatever the depth.
    Stop,
    /// Behind a `)`, with what was awaited there.
    Close {
        behind: usize,
        value: bool,
        kind: bool,
    },
}

/// The runs without quotes that are joined with `||` or `+`: where each begins,
/// and where it ends, counted as in [`Seen`]. Such a value stays, so a list
/// that reaches one would otherwise read it to its end once more.
#[derive(Default)]
struct Joined(BTreeMap<usize, usize>);

impl Joined {
    /// Holds on to the runs that begin in the last `untouched` bytes alone.
    fn keep(&mut self, untouched: usize) {
        self.0.split_off(&(untouched + 1));
    }
}

/// One reading, against what [`Seen`] holds.
struct Walk<'a> {
    seen: Option<&'a mut Seen>,
    joined: Option<&'a mut Joined>,
    len: usize,
    /// The places met whose list has not ended, and their depth.
    open: Vec<(usize, usize)>,
    met: Vec<(usize, Exit)>,
}

impl<'a> Walk<'a> {
    fn new(seen: &'a mut Seen, joined: &'a mut Joined, len: usize) -> Self {
        Self {
            seen: Some(seen),
            joined: Some(joined),
            len,
            open: Vec::new(),
            met: Vec::new(),
        }
    }

    /// For a reading that is made once.
    fn once() -> Self {
        Self {
            seen: None,
            joined: None,
            len: 0,
            open: Vec::new(),
            met: Vec::new(),
        }
    }

    /// Takes a place where no value is awaited, and gives how its list ends
    /// when a reading before knows it.
    fn at(&mut self, begin: usize, depth: usize) -> Option<Exit> {
        let seen = self.seen.as_deref()?;
        let left = self.len - begin;
        let known = seen.0.get(&left).copied();
        self.open.push((left, depth));
        known
    }

    /// The first run that is known to be a joined one and begins at `begin` or
    /// behind it: where it begins and ends. It is asked for once and then
    /// compared with, as a lookup for each token of a long run adds up.
    fn joined_from(&self, begin: usize) -> Option<(usize, usize)> {
        let runs = &self.joined.as_deref()?.0;
        let (at, end) = runs.range(..=self.len - begin).next_back()?;
        Some((self.len - at, self.len - end))
    }

    /// Forgets the run that begins at `begin`, which a reading has passed
    /// inside a token: it would be passed again and again. Nothing but time
    /// hangs on what is kept here.
    fn forget_joined(&mut self, begin: usize) {
        if let Some(joined) = self.joined.as_deref_mut() {
            joined.0.remove(&(self.len - begin));
        }
    }

    /// Notes that the run `from..to` is a joined one.
    fn keep_joined(&mut self, from: usize, to: usize) {
        if let Some(joined) = self.joined.as_deref_mut() {
            joined.0.insert(self.len - from, self.len - to);
        }
    }

    /// The list of `depth` has ended so.
    fn closed(&mut self, depth: usize, exit: Exit) {
        while let Some(&(left, of)) = self.open.last()
            && of >= depth
        {
            self.open.pop();
            self.met.push((left, exit));
        }
    }

    fn stopped(&mut self) {
        self.closed(0, Exit::Stop);
    }

    /// Keeps what was met behind `masked`, where the text is changed; what
    /// stands before that moves.
    fn keep(mut self, masked: usize) {
        let Some(seen) = self.seen.take() else {
            return;
        };
        let left = self.len - masked;
        if masked > 0 {
            seen.0.split_off(&left);
        }
        seen.0.extend(
            self.met
                .drain(..)
                .filter(|(at, _)| *at < left || masked == 0),
        );
    }
}

/// Which text is read, and so which secrets are masked in it.
#[derive(Clone, Copy, PartialEq)]
enum Over {
    /// A statement to run: the clauses of stages.
    Statement,
    /// The text of a program: also the secrets of the statements in it that
    /// mask them.
    Program,
    /// As that, for the body of one.
    Body,
    /// A log: every secret, wherever it stands.
    Log,
}

fn apply(sql: &str, over: Over) -> Cow<'_, str> {
    let everywhere = over == Over::Log;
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
    if !(has("credentials")
        || has("encryption")
        || over != Over::Statement && for_log.into_iter().any(has))
    {
        return Cow::Borrowed(sql);
    }
    let mut found = Vec::new();
    let around = Around {
        stage: everywhere,
        everywhere,
        secrets: match over {
            Over::Program | Over::Body if runs_variables(sql) => Secrets::MaskedAlsoInVariables,
            Over::Program | Over::Body => Secrets::Masked,
            Over::Statement | Over::Log => Secrets::Left,
        },
        in_body: false,
        of: if over == Over::Body {
            Part::Body
        } else {
            Part::Statement
        },
    };
    scan(sql, around, &mut found);
    if found.is_empty() {
        return Cow::Borrowed(sql);
    }
    Cow::Owned(replaced(sql, found))
}

fn replaced(sql: &str, mut found: Vec<(Range<usize>, &'static str)>) -> String {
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
    out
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
    let mut out = Vec::new();
    let mut at = 0;
    let mut unclosed = Unclosed::default();
    while let Some((token, _, end)) = next_token(text.as_bytes(), at, &mut unclosed) {
        out.push(token);
        at = end;
    }
    out
}

/// The first token from `at` on, where it begins and where it ends.
fn next_token(
    text: &[u8],
    mut at: usize,
    unclosed: &mut Unclosed,
) -> Option<(Token, usize, usize)> {
    let token = |kind, range| Token {
        kind,
        range,
        quoted: false,
    };
    let find = |from: usize, mark: &[u8]| find_in(&text[from..], mark).map(|i| from + i);
    // `find`, without the end that is known not to hold the mark.
    let find_end = |from: usize, mark: &[u8], without: &mut usize| {
        let until = (text.len() - (*without).min(text.len()) + mark.len() - 1).min(text.len());
        let found = text
            .get(from..until)
            .and_then(|t| find_in(t, mark))
            .map(|i| from + i);
        if found.is_none() {
            *without = (*without).max(text.len().saturating_sub(from));
        }
        found
    };
    let mut c = first_char(&text[at..])?;
    while c.is_whitespace() {
        at += c.len_utf8();
        c = first_char(&text[at..])?;
    }
    let rest = &text[at..];
    let (found, end) = if rest.starts_with(b"--") || rest.starts_with(b"//") {
        let end = find_end(at, b"\n", &mut unclosed.line).unwrap_or(text.len());
        (token(Kind::Comment, at + 2..end), end)
    } else if rest.starts_with(b"/*") || rest.starts_with(b"$$") {
        let (kind, mark): (_, &[u8]) = if c == '/' {
            (Kind::Comment, b"*/")
        } else {
            (Kind::Text, b"$$")
        };
        let end = if c == '/' {
            find_end(at + 2, mark, &mut unclosed.block)
        } else {
            find(at + 2, mark)
        };
        (
            token(kind, at + 2..end.unwrap_or(text.len())),
            end.map_or(text.len(), |e| e + 2),
        )
    } else if c == '\'' {
        let end = closing(text, at, b'\'', true);
        let found = Token {
            kind: Kind::Text,
            range: at + 1..end,
            quoted: true,
        };
        (found, (end + 1).min(text.len()))
    } else if c == '"' {
        // A quoted name, so that a quote inside it opens nothing.
        let end = (closing(text, at, b'"', false) + 1).min(text.len());
        (token(Kind::Word, at..end), end)
    } else if is_word(c) {
        let mut end = at + c.len_utf8();
        while let Some(c) = first_char(&text[end..]).filter(|c| is_word(*c)) {
            end += c.len_utf8();
        }
        (token(Kind::Word, at..end), end)
    } else {
        let end = at + c.len_utf8();
        (token(Kind::Mark, at..end), end)
    };
    Some((found, at, end))
}

/// Where `mark`, which is not empty, first stands in `text`.
///
/// A comment or a value can be long and is searched once for each clause that
/// reads it, so blocks without the first two bytes of `mark` are passed over
/// at once: with no branch for each byte, the compiler compares many together.
fn find_in(text: &[u8], mark: &[u8]) -> Option<usize> {
    const BLOCK: usize = 32;
    let (&first, second) = (mark.first()?, mark.get(1).copied());
    let mut at = 0;
    while let Some(here) = text[at..].first_chunk::<BLOCK>()
        && let Some(next) = text[at + 1..].first_chunk::<BLOCK>()
    {
        let mut hit = false;
        for (&a, &b) in here.iter().zip(next) {
            hit |= (a == first) & second.is_none_or(|second| b == second);
        }
        if hit {
            break;
        }
        at += BLOCK;
    }
    text[at..]
        .windows(mark.len())
        .position(|w| w == mark)
        .map(|i| at + i)
}

/// The character that `text` begins with; `text` begins at one.
fn first_char(text: &[u8]) -> Option<char> {
    let &first = text.first()?;
    if first.is_ascii() {
        return Some(char::from(first));
    }
    let head = &text[..text.len().min(4)];
    let chunk = head.utf8_chunks().next()?;
    Some(
        chunk
            .valid()
            .chars()
            .next()
            .unwrap_or(char::REPLACEMENT_CHARACTER),
    )
}

fn trim_start(mut text: &[u8]) -> &[u8] {
    while let Some(c) = first_char(text).filter(|c| c.is_whitespace()) {
        text = &text[c.len_utf8()..];
    }
    text
}

/// The tokens that are no comment, by their number.
trait Code {
    fn get(&mut self, i: usize) -> Option<Token>;
    /// Where token `i`, which has been got, begins.
    fn begin(&self, i: usize) -> usize;
    /// Counts from the first token behind `at`.
    fn jump(&mut self, at: usize);
}

/// Tokens read before.
impl Code for &[&Token] {
    fn get(&mut self, i: usize) -> Option<Token> {
        <[_]>::get(self, i).map(|t| (*t).clone())
    }

    fn begin(&self, i: usize) -> usize {
        self[i].range.start
    }

    fn jump(&mut self, _: usize) {
        unreachable!("only a reading that is seen again jumps")
    }
}

/// Tokens read as they are asked for.
struct Lexed<'a> {
    text: &'a [u8],
    at: usize,
    read: Vec<(Token, usize)>,
    unclosed: &'a mut Unclosed,
}

impl<'a> Lexed<'a> {
    fn new(text: &'a [u8], unclosed: &'a mut Unclosed) -> Self {
        Self {
            unclosed,
            text,
            at: 0,
            read: Vec::new(),
        }
    }
}

impl Code for Lexed<'_> {
    fn get(&mut self, i: usize) -> Option<Token> {
        while self.read.len() <= i {
            let (token, begin, end) = next_token(self.text, self.at, self.unclosed)?;
            self.at = end;
            if token.kind != Kind::Comment {
                self.read.push((token, begin));
            }
        }
        Some(self.read[i].0.clone())
    }

    fn begin(&self, i: usize) -> usize {
        self.read[i].1
    }

    fn jump(&mut self, at: usize) {
        self.at = at;
        self.read.clear();
    }
}

/// Where the quote that opens at `from` is closed, or the end of the text. The
/// quote twice stands for itself, and so does one after a `\` if `escapes`.
fn closing(bytes: &[u8], from: usize, quote: u8, escapes: bool) -> usize {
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
    bytes.len()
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
    secrets: Secrets,
    /// The text stands in a body or a comment of the statement.
    in_body: bool,
    of: Part,
}

/// Whether to mask the secrets of the statements that would mask them when
/// they run.
#[derive(Clone, Copy, PartialEq)]
enum Secrets {
    Left,
    Masked,
    /// Also in a string that a variable keeps, which the text runs.
    MaskedAlsoInVariables,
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

/// Whether `name` is a language of a routine other than SQL.
#[must_use]
pub fn is_foreign(name: &str) -> bool {
    ["JAVASCRIPT", "PYTHON", "JAVA", "SCALA"]
        .iter()
        .any(|language| name.eq_ignore_ascii_case(language))
}

/// What stands before a text in its statement.
struct Before<'a> {
    words: &'a [String],
    /// `:=` is right before it.
    assigned: bool,
    /// The statement names a language that isn't SQL.
    foreign: bool,
}

/// Adds what to replace in the text `t`, which `inside` would surround.
fn text_of(
    text: &str,
    t: &Token,
    before: &Before,
    inside: Around,
    found: &mut Vec<(Range<usize>, &'static str)>,
) {
    let words = before.words;
    let last = |w: &str| words.last().is_some_and(|l| l == w);
    // A body of a procedure or a task, or a statement to run: also one that a
    // variable keeps to be run later.
    let runs = inside.everywhere
        || last("AS")
        || last("IMMEDIATE")
        || (inside.in_body && last("DEFAULT"))
        || words.first().is_some_and(|w| w == "SET" || w == "LET")
        || before.assigned;
    if !runs {
        return;
    }
    // A body in another language is not read as SQL.
    let foreign = before.foreign && last("AS");
    // A string that a variable keeps is data, unless the text runs one.
    let stated =
        last("AS") || last("IMMEDIATE") || inside.secrets == Secrets::MaskedAlsoInVariables;
    let program = inside.secrets != Secrets::Left;
    let kept = Around {
        secrets: if foreign || !stated {
            Secrets::Left
        } else {
            inside.secrets
        },
        ..inside
    };
    nested(text, t, kept, found);
    if program && foreign {
        read_nested(text, t, found, written_in_strings);
    }
}

/// Whether `text`, or a body in it, has an `EXECUTE IMMEDIATE` of something
/// else than a text written there, so that a string kept in a variable can be
/// run.
fn runs_variables(text: &str) -> bool {
    let all = tokens(text);
    let code: Vec<&Token> = all.iter().filter(|t| t.kind != Kind::Comment).collect();
    let is = |i: usize, word: &str| {
        code.get(i)
            .is_some_and(|t| text[t.range.clone()].eq_ignore_ascii_case(word))
    };
    let runs = (0..code.len()).any(|i| {
        if !(is(i, "EXECUTE") && is(i + 1, "IMMEDIATE")) {
            return false;
        }
        // A text alone, not one that something is added to.
        let written = code.get(i + 2).is_some_and(|t| t.kind == Kind::Text);
        let alone = code.get(i + 3).is_none() || [";", ")", "USING"].iter().any(|w| is(i + 3, w));
        !(written && alone)
    });
    runs || code.iter().filter(|t| t.kind == Kind::Text).any(|t| {
        let inner = &text[t.range.clone()];
        if t.quoted {
            runs_variables(&unquote(inner).0)
        } else {
            runs_variables(inner)
        }
    })
}

/// What kind of key a value follows.
#[derive(Clone, Copy)]
struct Key {
    /// A secret, in a log.
    secret: bool,
    /// A secret of a statement in the text of a program.
    of_statement: bool,
}

/// The places to replace, and with what.
type Found = Vec<(Range<usize>, &'static str)>;

/// How deep the brackets of an expression are read. It keeps the time in bounds where
/// each bracket holds another key.
const DEEPEST: usize = 100;

fn is_mark(text: &str, code: &[&Token], at: usize, mark: &str) -> bool {
    code.get(at)
        .is_some_and(|t| t.kind == Kind::Mark && &text[t.range.clone()] == mark)
}

/// The string at `at` with the letter in front of it, such as `x'…'`: one value.
fn lettered(text: &str, code: &[&Token], at: usize) -> Option<Range<usize>> {
    let (letter, string) = (code.get(at)?, code.get(at + 1)?);
    let one = letter.kind == Kind::Word
        && letter.range.len() == 1
        && string.quoted
        && string.range.start == letter.range.end + 1;
    one.then(|| letter.range.start..(string.range.end + 1).min(text.len()))
}

/// The strings of the expression that begins or goes on at `from`, and the index behind
/// it: a comma, a `;`, a bracket that it doesn't open or the next `KEY =`. `None` when
/// its brackets are too deep.
fn expression(text: &str, code: &[&Token], from: usize) -> Option<(Found, usize)> {
    let mut found = Found::new();
    let mut depth = 0_usize;
    let mut at = from;
    while let Some(token) = code.get(at) {
        let part = &text[token.range.clone()];
        if let Some(range) = lettered(text, code, at) {
            found.push((range, HIDDEN_LITERAL));
            at += 2;
            continue;
        }
        match token.kind {
            Kind::Text if !token.range.is_empty() => found.push((token.range.clone(), HIDDEN)),
            Kind::Word if part.eq_ignore_ascii_case("CASE") => depth += 1,
            Kind::Word if part.eq_ignore_ascii_case("END") => {
                let Some(outside) = depth.checked_sub(1) else {
                    break;
                };
                depth = outside;
            }
            Kind::Word if depth == 0 && is_mark(text, code, at + 1, "=") => break,
            Kind::Mark => match part {
                "(" | "[" => depth += 1,
                ")" | "]" => {
                    let Some(outside) = depth.checked_sub(1) else {
                        break;
                    };
                    depth = outside;
                }
                "," if depth == 0 => break,
                ";" => break,
                _ => {}
            },
            _ => {}
        }
        if depth > DEEPEST {
            return None;
        }
        at += 1;
    }
    Some((found, at))
}

/// Adds the strings that `||` joins to a value that ends in front of `at`, and gives the
/// index behind the last part. What else is joined, such as a variable, stays.
fn joined_to(text: &str, code: &[&Token], at: usize, found: &mut Found) -> usize {
    let bar = |i: usize| is_mark(text, code, i, "|");
    if bar(at)
        && bar(at + 1)
        && let Some((strings, end)) = expression(text, code, at)
    {
        found.extend(strings);
        return end;
    }
    at
}

/// Adds what to replace of the value at `at`, after the `=` of a key, and gives
/// the index behind it; `None` when there is nothing to read past.
fn value_of(
    text: &str,
    code: &[&Token],
    mut at: usize,
    key: Key,
    found: &mut Vec<(Range<usize>, &'static str)>,
) -> Option<usize> {
    let is = |i: usize, mark: &str| is_mark(text, code, i, mark);
    let secret = key.secret || key.of_statement;
    while key.secret && (is(at, "=") || is(at, ">")) {
        at += 1;
    }
    // A function, a variable or brackets with something joined to it: `:v || '…'`.
    let call = is(at + 1, "(") && code.get(at).is_some_and(|t| t.kind == Kind::Word);
    if (call && secret || key.of_statement)
        && let Some((strings, end)) = expression(text, code, at)
        && (call || (at..end).any(|i| is(i, "|") && is(i + 1, "|")))
        && !strings.is_empty()
    {
        found.extend(strings);
        return Some(end);
    }
    if is(at, "(") {
        let mut read = code;
        let mut once = Walk::once();
        let end = values(text.as_bytes(), &mut read, at + 1, found, &mut once);
        return Some(if secret {
            joined_to(text, code, end, found)
        } else {
            end
        });
    }
    let value = code.get(at)?;
    if value.kind == Kind::Text {
        // An empty one is where a value is put in when it runs.
        if !(key.of_statement && value.range.is_empty()) {
            found.push((value.range.clone(), HIDDEN));
        }
        return Some(if secret {
            joined_to(text, code, at + 1, found)
        } else {
            at + 1
        });
    }
    if secret && let Some(range) = lettered(text, code, at) {
        found.push((range, HIDDEN_LITERAL));
        return Some(joined_to(text, code, at + 2, found));
    }
    // In a program only a plain word: `:v`, `?` and an expression say where the
    // value comes from.
    let plain = key.of_statement
        && value.kind == Kind::Word
        && !text[value.range.clone()].starts_with('$')
        && !names_no_secret("", &text[value.range.clone()])
        && !is(at + 1, ".")
        && !is(at + 1, "(")
        && !is(at + 1, "|");
    if plain || key.secret && ![")", ",", ";"].iter().any(|m| is(at, m)) {
        let mut read = code;
        let mut once = Walk::once();
        let Bare::Value(value, last) = bare(text.as_bytes(), &mut read, at, &mut once) else {
            unreachable!("only a reading that is seen again knows of joined runs")
        };
        found.push((value, HIDDEN_WORD));
        return Some(joined_to(text, code, last + 1, found));
    }
    None
}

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
    let mut head = Head::default();
    // Whether the statement names a language that isn't SQL.
    let mut foreign = false;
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
                let of_statement = !around.everywhere
                    && around.secrets != Secrets::Left
                    && around.of != Part::Comment
                    && is_secret(&now)
                    && now != "WEBHOOK_SECRET"
                    && head.found;
                let secret = around.everywhere && is_secret(&now);
                // In a log also `:=`, `==` and `=>`.
                let mut at = i + 1;
                if secret && is(at, ":") {
                    at += 1;
                }
                if (clause || secret || of_statement) && is(at, "=") {
                    let key = Key {
                        secret,
                        of_statement,
                    };
                    if let Some(next) = value_of(text, &code, at + 1, key, found) {
                        i = next;
                        continue;
                    }
                }
                head.push(&now);
                foreign |= words.last().is_some_and(|w| w == "LANGUAGE") && is_foreign(&now);
                words.push(now);
            }
            Kind::Mark if is(i, ";") => {
                in_stage = around.stage;
                words.clear();
                head = Head::default();
                foreign = false;
            }
            Kind::Text => {
                foreign |= words.last().is_some_and(|w| w == "LANGUAGE")
                    && is_foreign(&text[t.range.clone()]);
                let before = Before {
                    words: &words,
                    assigned: i >= 2 && is(i - 2, ":") && is(i - 1, "="),
                    foreign,
                };
                let inside = Around {
                    stage: in_stage,
                    in_body: around.of != Part::Statement,
                    of: if around.of == Part::Comment {
                        Part::Comment
                    } else {
                        Part::Body
                    },
                    ..around
                };
                text_of(text, t, &before, inside, found);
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
    read_nested(text, t, found, |read| {
        let mut inside = Vec::new();
        scan(read, around, &mut inside);
        inside
    });
}

/// Adds what `look` finds in the text of `t` as it is read.
fn read_nested(
    text: &str,
    t: &Token,
    found: &mut Vec<(Range<usize>, &'static str)>,
    look: impl FnOnce(&str) -> Vec<(Range<usize>, &'static str)>,
) {
    let inner = &text[t.range.clone()];
    let start = t.range.start;
    if t.quoted {
        let (read, places) = unquote(inner);
        let place = |i: usize| places.get(i).map_or(inner.len(), |&p| p);
        found.extend(
            look(&read)
                .into_iter()
                .map(|(r, with)| (start + place(r.start)..start + place(r.end), with)),
        );
    } else {
        found.extend(
            look(inner)
                .into_iter()
                .map(|(r, with)| (start + r.start..start + r.end, with)),
        );
    }
}

/// Masks the values of the list that starts at `from`, and gives the index
/// after its `)`.
fn values(
    text: &[u8],
    code: &mut impl Code,
    from: usize,
    found: &mut Vec<(Range<usize>, &'static str)>,
    walk: &mut Walk,
) -> usize {
    let mark = |t: &Token| (t.kind == Kind::Mark).then(|| &text[t.range.clone()]);
    let mut depth = 0;
    // Whether an `=` came, so that what follows is a value, whatever it holds.
    let mut value = false;
    // Whether the key of that `=` is `TYPE`.
    let mut kind = false;
    let mut i = from;
    while let Some(t) = code.get(i) {
        if !value {
            match walk.at(code.begin(i), depth) {
                Some(Exit::Close {
                    behind,
                    value: v,
                    kind: k,
                }) => {
                    let at = walk.len - behind;
                    walk.closed(
                        depth,
                        Exit::Close {
                            behind,
                            value: v,
                            kind: k,
                        },
                    );
                    code.jump(at);
                    i = 0;
                    if depth == 0 {
                        return i;
                    }
                    (depth, value, kind) = (depth - 1, v, k);
                    continue;
                }
                Some(Exit::Stop) => break,
                None => {}
            }
        }
        match mark(&t) {
            Some(b"(") => depth += 1,
            Some(b")") => {
                let behind = walk.len.saturating_sub(t.range.end);
                walk.closed(
                    depth,
                    Exit::Close {
                        behind,
                        value,
                        kind,
                    },
                );
                if depth == 0 {
                    return i + 1;
                }
                depth -= 1;
            }
            // The list was never closed: the next statement is not part of it.
            Some(b";") => {
                walk.stopped();
                return i;
            }
            Some(b",") => value = false,
            _ if t.kind != Kind::Text
                && !value
                && code.get(i + 1).is_some_and(|n| mark(&n) == Some(b"=")) =>
            {
                kind = text[t.range.clone()].eq_ignore_ascii_case(b"TYPE");
                value = true;
                i += 1;
            }
            _ if value && kind => {
                kind = false;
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
                value = false;
                match bare(text, code, i, walk) {
                    Bare::Value(range, last) => {
                        found.push((range, HIDDEN_WORD));
                        i = last;
                    }
                    Bare::Joined(end) => {
                        code.jump(end);
                        i = 0;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    walk.stopped();
    i
}

/// A value without quotes, as [`bare`] reads it.
enum Bare {
    /// Its range and the index of its last token.
    Value(Range<usize>, usize),
    /// It is joined from parts, so it stays; where it ends.
    Joined(usize),
}

/// A value without quotes, which starts at `from` and goes on to a space, a
/// comma or a `)`.
fn bare(text: &[u8], code: &mut impl Code, from: usize, walk: &mut Walk) -> Bare {
    let Some(first) = code.get(from) else {
        return Bare::Value(text.len()..text.len(), from);
    };
    let start = first.range.start;
    let mut ahead = walk.joined_from(start);
    if let Some((at, end)) = ahead
        && at == start
    {
        return Bare::Joined(end);
    }
    let mut end = first.range.end;
    let mut last = from;
    while let Some(next) = code.get(last + 1) {
        let ends =
            next.kind == Kind::Mark && matches!(&text[next.range.clone()], b")" | b"," | b";");
        if next.range.start != end || ends {
            break;
        }
        while let Some((at, _)) = ahead
            && at < next.range.start
        {
            walk.forget_joined(at);
            ahead = walk.joined_from(next.range.start);
        }
        if let Some((at, end)) = ahead
            && at == next.range.start
        {
            walk.keep_joined(start, end);
            return Bare::Joined(end);
        }
        end = next.range.end;
        last += 1;
    }
    let value = &text[start..end];
    if find_in(value, b"||").is_some() || find_in(value, b" + ").is_some() {
        walk.keep_joined(start, end);
    }
    Bare::Value(start..end, last)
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
            format!("select 1 -- password='{s}'"),
            format!("call p(password => '{s}')"),
            format!("begin let password := '{s}'; end"),
            format!("create procedure p() language python as $$ password == '{s}' $$"),
        ] {
            let shown = redact_for_log(&sql);
            assert!(!shown.contains(&s), "{sql} -> {shown}");
            // What is compiled and stored is not changed by this.
            assert_eq!(redact_texts(&sql), sql);
        }
        assert_eq!(
            redact_for_log("create user u password = 'p' default_role = r"),
            "create user u password = '********' default_role = r"
        );
    }

    #[test]
    fn a_program_loses_what_a_statement_in_it_would_mask() {
        let s = dummy(9);
        for sql in [
            format!("create task t as alter user u set password = '{s}'"),
            format!(
                "create or replace task t schedule='60 minute' as create or replace user u password=$${s}$$"
            ),
            format!("create task t as alter user if exists u set password = {s}"),
            format!("alter task t modify as alter user u set password = '{s}'"),
            format!("create pipe p as create secret c type=password username='u' password='{s}'"),
            format!(
                "create alert a if (exists (select 1)) then alter secret c set secret_string='{s}'"
            ),
            format!("alter alert a modify action alter api integration i set api_key='{s}'"),
            format!("create task t as create security integration i oauth_client_secret = '{s}'"),
            format!("create task t as create storage integration i azure_credentials=(k='{s}')"),
            format!("create task t as execute immediate 'alter user u set password=''{s}'''"),
            format!("create task t as execute immediate $$alter user u set password='{s}'$$"),
            format!("create procedure p() as $$ begin alter user u set password='{s}'; end $$"),
            format!("create procedure p() as 'begin alter user u set password=''{s}''; end'"),
            format!(
                "create procedure p() as $$ begin if (true) then create user u password='{s}'; end if; end $$"
            ),
            format!(
                "create procedure p() as $$ begin let q := 'alter user u set password=''{s}'''; execute immediate :q; end $$"
            ),
            format!(
                "create procedure p(x string) as $$ begin execute immediate 'alter user u set password=''{s}' || x || ''''; end $$"
            ),
            format!(
                "create procedure p() language javascript as $$ snowflake.execute({{sqlText: \"alter user u set password = '{s}'\"}}); $$"
            ),
            format!(
                "create procedure p() language javascript as $$ run('alter user u set password = \\'{s}\\'') $$"
            ),
            format!(
                "create function f() returns string language python as $$\nq = \"create secret c type=generic_string secret_string='{s}'\"\n$$"
            ),
            format!(
                "create function f() returns string language javascript as 'return \"alter user u set password = ''{s}''\";'"
            ),
        ] {
            let kept = redact(&sql);
            assert!(!kept.contains(&s), "{sql} -> {kept}");
            assert!(!redact_for_log(&sql).contains(&s), "{sql}");
            assert_eq!(redact(&kept), kept, "{sql}");
        }
        let sql = format!(
            "create task t as alter user u set password = '{s}' comment = 'password = ''a'''"
        );
        assert_eq!(
            redact(&sql),
            "create task t as alter user u set password = '********' comment = 'password = ''a'''"
        );
    }

    /// What only looks like such a secret is data, and stays byte for byte.
    #[test]
    fn a_program_keeps_its_data() {
        for text in [
            "create task t as update u set password = 'x'",
            "create task t as select * from u where api_key = 'x'",
            "create task t when password = 'x' as select 1",
            "create procedure p() as $$ begin update u set password='x'; delete from u where token='x'; end $$",
            "create function f() returns string as $$ 'alter user u set password = ''x''' $$",
            "create function f() returns string as 'select ''create secret c secret_string=''''x'''''''",
            "create procedure p() as $$ begin return 'alter user u set password=''x'''; end $$",
            "create procedure p() as $$ begin -- alter user u set password='x'\n return 1; end $$",
            "create task t as /* alter user u set password='x' */ select 1",
            "create task t as alter user u set comment = 'password=''x'''",
            "create procedure p(pw string) as $$ begin execute immediate 'alter user u set password=''' || pw || ''''; end $$",
            "create procedure p(pw string) as $$ begin alter user u set password = :pw; end $$",
            "create task t as alter user u set password = $pw",
            "create table user (password string default 'x')",
            "create view v as select 'x' as password from u where password = 'x'",
            "create task t as insert into u (user, password) values ('a', 'x')",
            "create procedure p() as $$ begin let password := 'x'; return password; end $$",
            "create task t as alter table user set comment = 'x'",
            "create function f() returns string as $$ $q$ '' \"password\" = 'x' $q$ $$",
            "create procedure p() language javascript as $$ var password = 'x'; return password; $$",
            "create procedure p() language python as $$\ndef run(s):\n    return {'password': 'x', 'api_key': 'y'}\n$$",
            "create procedure p() language javascript as $$ \"update u set password = 'x'\" $$",
            "create procedure p() language javascript as $$ \"alter user u set password = '\" + pw + \"'\" $$",
            "create procedure p() language javascript as $$ `alter user u set password = '${pw}'` $$",
            "update u set password = 'x'",
        ] {
            assert_eq!(redact(text), text);
            let sql = !text.contains("language ");
            assert_eq!(redact_stored_program(text, false, sql, false), text);
        }
    }

    /// Every string that is joined to a secret is a part of it (#1400).
    #[test]
    fn a_joined_secret_in_a_program_loses_all_its_strings() {
        let (a, b) = (dummy(5), format!("{}b", dummy(6)));
        let hides = |shown: &str| assert!(!shown.contains(&a) && !shown.contains(&b), "{shown}");
        let set = "create task k as alter user u set password =";
        let in_procedure = |value: &str| {
            format!(
                "create procedure p() returns string as $$ begin \
                 create user u password={value}; return 'x'||'y'; end $$"
            )
        };
        for (sql, want) in [
            (
                format!("{set} '{a}'||'{b}' comment = 'c'"),
                format!("{set} '********'||'********' comment = 'c'"),
            ),
            (
                format!("{set} '{a}' || :v || '{b}'"),
                format!("{set} '********' || :v || '********'"),
            ),
            (
                format!("{set} :v || '{a}'"),
                format!("{set} :v || '********'"),
            ),
            (
                format!("{set} upper('{a}') || lower(trim('{b}', 'x')) comment = 'c'"),
                format!(
                    "{set} upper('********') || lower(trim('********', '********')) comment = 'c'"
                ),
            ),
            (
                format!("{set} ('{a}') || ('x') || '{b}'"),
                format!("{set} ('********') || ('********') || '********'"),
            ),
            (
                format!("{set} v::string || o:a.b[0]::string(5) || '{b}'"),
                format!("{set} v::string || o:a.b[0]::string(5) || '********'"),
            ),
            (
                format!(
                    "{set} ? || '{a}' || -1 || case when x = 1 then 'c' end || 'd' collate 'e' || '{b}' b = 'c'"
                ),
                format!(
                    "{set} ? || '********' || -1 || case when x = 1 then '********' end || '********' collate '********' || '********' b = 'c'"
                ),
            ),
            (
                format!("{set} concat('{a}', '{b}'), comment = 'c'"),
                format!("{set} concat('********', '********'), comment = 'c'"),
            ),
            (
                format!("{set} x'00' || '{b}'"),
                format!("{set} '********' || '********'"),
            ),
            (
                in_procedure(&format!("'{a}'||'{b}'")),
                in_procedure("'********'||'********'"),
            ),
        ] {
            assert_eq!(redact(&sql), want);
            assert_eq!(redact(&want), want);
            hides(&redact_for_log(&sql));
        }
        hides(
            &redact_for_log(&format!("{set} upper('{a}') comment = '{a}c'"))
                .replace(&format!("{a}c"), ""),
        );
        let nested = format!("execute immediate 'create user u password = ''{a}''||''{b}'''");
        hides(&redact_for_log(&nested));
        let block = format!("begin create user u password = '{a}'||'{b}'; end");
        hides(&redact_for_log(&block));
        let bare =
            format!("create stage s credentials = (aws_key_id = {a} aws_secret_key = '{b}')");
        hides(&redact_for_log(&bare));
        // Brackets that hold brackets are read once and again only so deep.
        let deep = format!("{set} f({}", "password = f(".repeat(50_000));
        assert_eq!(redact(&deep), deep);
        // What v0.22.0 kept of one.
        let kept = format!("as alter user u set password = '********'||'{b}'");
        assert_eq!(
            redact_stored_program(&kept, false, true, false),
            "as alter user u set password = '********'||'********'"
        );
    }

    /// Run on its own it is masked as it is stored, so its text stays.
    #[test]
    fn a_statement_that_is_no_program_keeps_its_text() {
        let text = "alter user u set password = 'x'";
        assert_eq!(redact_texts(text), text);
    }

    #[test]
    fn a_stored_body_is_masked_as_its_language_is_read() {
        let s = dummy(10);
        for (body, sql, old) in [
            (
                format!(" begin alter user u set password='{s}'; end "),
                true,
                false,
            ),
            (
                format!(
                    "declare q string default 'alter user u set password=''{s}'''; begin execute immediate :q; end"
                ),
                true,
                false,
            ),
            (
                format!("s.execute({{sqlText: \"alter user u set password='{s}'\"}})"),
                false,
                false,
            ),
            // As a version up to v0.14.13 wrote it back.
            (
                format!("as 'begin alter user u set password='{s}'; end'"),
                true,
                true,
            ),
        ] {
            let kept = redact_stored_program(&body, true, sql, old);
            assert!(!kept.contains(&s), "{body} -> {kept}");
            assert_eq!(redact_stored_program(&kept, true, sql, old), kept);
        }
    }

    /// Forms that a review found kept or changed.
    #[test]
    fn the_forms_a_review_found() {
        let s = dummy(12);
        let js = "create procedure p() language javascript as";
        for sql in [
            format!(
                "create task t as create or replace temporary secret c type=generic_string secret_string='{s}'"
            ),
            format!("{js} $$ run(\"alter user u set comment='a;b' password='{s}'\") $$"),
            format!("{js} $$ run(\"create secret c comment='x;' secret_string='{s}'\") $$"),
            format!("{js} 'run(\"alter user u set password = $${s}$$\")'"),
            format!("{js} $$ run(\"alter user u set password = {s}\") $$"),
            format!("{js} $$ run(\"alter user u set password = '{{{s}}}'\") $$"),
            format!("{js} $$ run('alter user u set password = \\'ab\\'\\'{s}\\'') $$"),
        ] {
            let kept = redact(&sql);
            assert!(!kept.contains(&s), "{sql} -> {kept}");
        }
        for text in [
            "create procedure p() as $$ begin if ('a'='a'and true) then return 'alter user u set password=''x'''; end if; end $$",
            "create procedure p(language string) returns string as $$ begin return 'alter user u set password = ''x'''; end $$",
            "create procedure p() returns table(language string) language sql as $$ begin return 'alter user u set password=''x'''; end $$",
            "create procedure p() as $$ begin let q := 'alter user u set password=''x'''; return q; end $$",
            "create procedure p() as $$ declare q string default 'alter user u set password=''x'''; begin return q; end $$",
            "create procedure p() as $$ begin create table t (c string default 'alter user u set password=''x'''); end $$",
            "create procedure p() language python as $$\nc.create(user, token=\"abc\")\npassword = pw\n$$",
        ] {
            assert_eq!(redact(text), text);
        }
        let python = "c.create(user, token=\"abc\")\npassword = pw";
        assert_eq!(redact_stored_program(python, true, false, false), python);
    }

    /// A statement that a variable of another language keeps, and what a second
    /// look of a review found.
    #[test]
    fn a_statement_in_a_variable_of_another_language_loses_it() {
        let s = dummy(13);
        let js = "create procedure p() language javascript as";
        let py = "create procedure p() language python as";
        for sql in [
            format!("{js} $$ var q = 'alter user u set password = {s}'; run(q); $$"),
            format!("{js} $$ var q = 'alter user u set password=\\'{s}\\''; $$"),
            format!(
                "{js} $$ const sqlText = 'create secret c type=generic_string secret_string=\\'{s}\\''; $$"
            ),
            format!("{py} $$\nsql = 'alter user u set password = {s}'\n$$"),
            format!("{py} $$\nsql = '''alter user u set password='{s}' '''\n$$"),
            format!(
                "{py} $$\nq1 = 'alter user a set password = :p'\nq2 = 'alter user b set password=\\'{s}\\''\n$$"
            ),
        ] {
            let kept = redact(&sql);
            assert!(!kept.contains(&s), "{sql} -> {kept}");
            assert!(!redact_for_log(&sql).contains(&s), "{sql}");
        }
        let text = "create procedure p() as $$ begin -- runs immediately\n let q := \
                    'alter user u set password=''x'''; return q; end $$";
        assert_eq!(redact(text), text);
    }

    /// The words of a long body of another language are read once.
    #[test]
    fn many_values_are_read_in_one_pass() {
        for word in ["a=", "password=", "password=:", "x='", "password=x("] {
            let body = word.repeat(20_000);
            let sql = format!("create user u; {body}");
            let _ = redact_for_log(&sql);
            let _ = redact(&format!(
                "create procedure p() language python as $$ {sql} $$"
            ));
        }
    }

    /// What a second review of the parent session found.
    #[test]
    fn b_a_variable_that_is_run_however_it_is_written() {
        let s = dummy(14);
        for run in [
            "execute immediate '' || :q",
            "execute /**/ immediate :q",
            "execute -- now\n immediate q",
            "execute immediate 'x' || q using (a)",
        ] {
            let sql = format!(
                "create procedure p() as $$ begin let q := 'alter user u set password=''{s}'''; {run}; end $$"
            );
            assert!(!redact(&sql).contains(&s), "{sql}");
        }
    }

    #[test]
    fn c_a_statement_ends_with_the_string_of_another_language() {
        let py = "create procedure p() language python as";
        for text in [
            format!("{py} $$\n# then create user\npassword = pw\ntoken = 'abc'\n$$"),
            format!("{py} $$\n\"\"\"Calls alter user.\"\"\"\npassword = pw\ntoken = 'abc'\n$$"),
            format!("{py} $$\nlog(\"create user\")\ntoken = 'abc'\n$$"),
        ] {
            assert_eq!(redact(&text), text);
            assert_eq!(redact_stored_program(&text, false, true, false), text);
        }
        let s = dummy(15);
        for sql in [
            format!("{py} $$\nq = (\"alter user u \"\n     \"set password='{s}'\")\n$$"),
            format!("{py} $$\n# it's\nrun(\"alter user u set password='{s}'\")\n$$"),
        ] {
            assert!(!redact(&sql).contains(&s), "{sql}");
        }
    }

    #[test]
    fn d_what_is_no_secret_keeps_its_text() {
        for text in [
            "create task t as alter user u set password = null",
            "create task t as create notification integration i webhook_secret = db.s.name",
            "create task t as create notification integration i webhook_secret = my_secret",
            "create procedure p() language javascript as $$ run(\"alter user u set password = NULL\") $$",
        ] {
            assert_eq!(redact(text), text);
        }
        let s = dummy(16);
        for sql in [
            format!("create task t as alter user u set password = x'{s}'"),
            format!(
                "create procedure p() language javascript as $$ run(\"alter user u set password = x'{s}'\") $$"
            ),
        ] {
            let kept = redact(&sql);
            assert!(!kept.contains(&s) && !kept.contains("MASKED'"), "{kept}");
            assert!(kept.contains("password = '********'"), "{kept}");
        }
    }

    #[test]
    fn f_many_modifiers_do_not_hide_a_program() {
        let s = dummy(17);
        let sql = format!(
            "create or replace local temporary volatile secure recursive task t as alter user u set password='{s}'"
        );
        assert!(!redact(&sql).contains(&s), "{sql}");
    }

    /// What a third review found.
    #[test]
    fn a_quote_in_a_comment_or_a_pattern_hides_nothing() {
        let s = dummy(18);
        let js = "create procedure c() returns string language javascript as";
        for sql in [
            format!("{js} $$ /* don't */ q(\"alter user u set password = '{s}'\"); $$"),
            format!("{js} $$ // don't\n q(\"alter user u set password = '{s}'\"); $$"),
            format!(
                "{js} $$ x = y.replace(/'/g, ''); q(\"alter user u set password = '{s}'\"); $$"
            ),
            format!(
                "create procedure c() returns string language python as $$ # don't\nq(\"alter user u set password = '{s}'\") $$"
            ),
            format!(
                "create procedure c() returns string language 'javascript' as $$ q(\"alter user u set password = '{s}'\"); $$"
            ),
        ] {
            assert!(!redact(&sql).contains(&s), "{sql}");
        }
    }

    #[test]
    fn odd_values_neither_break_a_text_nor_panic() {
        let js = "create procedure c() returns string language javascript as";
        for text in [
            format!("{js} $$ q(\"alter user u set password='ab\" + \"c'\"); $$"),
            format!("{js} $$ q(\"alter user u set password = %s\" % pw); $$"),
        ] {
            assert_eq!(redact(&text), text);
        }
        for text in [
            format!("{js} $$ q(\"alter user u set password=x'\") $$"),
            "select \"password=x'".to_string(),
        ] {
            let _ = (redact(&text), redact_for_log(&text));
        }
    }

    /// What a fourth look found.
    #[test]
    fn a_statement_string_is_found_behind_any_noise() {
        let s = dummy(19);
        let sql = format!(
            "create procedure c() returns string language javascript as $$ // it's\n x = /\"/g; q(\"alter user u set password = '{s}'\") $$"
        );
        assert!(!redact(&sql).contains(&s), "{sql}");
        for text in [
            "create procedure p() language python as $$\nraise ValueError(\"can't create user\", token=tok, hint=\"don't retry\")\n$$",
            "create procedure p() language python as $$\nlog(\"it's: alter user\", password=pw) # isn't\n$$",
            "create procedure p() language javascript as $$ return \"can't create user\" + (password=fallback) + \"isn't\"; $$",
        ] {
            assert_eq!(redact(text), text);
        }
    }

    #[test]
    fn an_alert_whose_quotes_were_lost() {
        let s = dummy(20);
        for text in [
            format!("if (exists (select 'a'b')) then alter user u set password = '{s}'"),
            format!(
                "if (exists (select 1)) then execute /* c */ immediate 'alter user u set password = '{s}''"
            ),
            format!(
                "if (exists (select 1)) then execute immediate ('alter user u set password = '{s}'')"
            ),
            format!("if (exists (select 1)) then begin alter user u set password = $${s}$$; end"),
        ] {
            let kept = redact_stored_alert(&text);
            assert!(!kept.contains(&s), "{text} -> {kept}");
            assert_eq!(redact_stored_alert(&kept), kept);
        }
        for text in [
            "if (exists (select 1)) then execute immediate 'insert into log values ('alter user u set password=' || current_user() || ' soon')'",
            "if (exists (select 1)) then insert into log values ('o'clock', 'create user x password = hunter')",
            "if (exists (select 1)) then insert into log values ('to fix: alter user b set password=' || current_user() || ' soon')",
            "if (exists (select 1)) then insert into log values ('hint: create user x password='), ('second row')",
        ] {
            assert_eq!(redact_stored_alert(text), text);
        }
    }

    /// The words of a long statement are read once.
    #[test]
    fn many_keys_are_read_in_one_pass() {
        for (head, word) in [
            ("create task t as select ", "token, "),
            ("create task t as ", "alter token "),
        ] {
            let sql = format!("{head}{}", word.repeat(100_000));
            assert_eq!(redact(&sql), sql);
        }
    }

    /// What v0.20.0 makes of lists that nest, don't end, or stand in strings
    /// and comments, byte for byte: one reading stops where it meets another,
    /// and that must change nothing.
    #[test]
    fn lists_that_meet_are_masked_as_before() {
        for (text, kept) in [
            (
                "create task t as select stage credentials=(k='v' credentials=(k=1 x",
                "create task t as select stage credentials=(k='********' credentials=(MASKED MASKED",
            ),
            (
                "create task t as select stage credentials=(k=1 credentials=(k=2 )) , k='v' ; k=3",
                "create task t as select stage credentials=(k=MASKED credentials=(MASKED )) , k='v' ; k=3",
            ),
            (
                "create task t as select stage credentials=( credentials=( k='v' ) encryption=(type=a b",
                "create task t as select stage credentials=( credentials=( MASKED'********' ) encryption=(MASKED MASKED",
            ),
            (
                "create task t as select stage credentials=(k=credentials=(k=credentials=(k=(a b",
                "create task t as select stage credentials=(k=MASKED MASKED",
            ),
            (
                "create task t as select stage credentials=(k=/* credentials=(k='v' -- credentials=(k=a b",
                "create task t as select stage credentials=(k=/* credentials=(k='********' -- credentials=(k=MASKED MASKED",
            ),
            // The masking of a later list ends a comment that was open before.
            (
                "stage credentials=(k=/**/credentials=(k='credentials=(/*credentials=(k=a b",
                "stage credentials=(k=/**/MASKED'********",
            ),
            (
                "create stage s credentials=(k='v' encryption=(type='T' m=\u{a0}w)) x=(y)",
                "create stage s credentials=(k='********' encryption=(MASKED'********' m=\u{a0}MASKED)) x=(y)",
            ),
            (
                "copy into t encryption = (k=a||b c=d + e f=$$g$$ h=\"i\")",
                "copy into t encryption = (k=MASKED c=MASKED + MASKED f=$$********$$ h=MASKED)",
            ),
            (
                "create task t as select stage credentials=(k=||credentials=(k=||credentials=(k=||x",
                "create task t as select stage credentials=(k=||credentials=(k=||credentials=(k=||x",
            ),
            (
                "create task t as select stage credentials=(k=||credentials=(k=|| , j='v') x",
                "create task t as select stage credentials=(k=||credentials=(k=|| , j='********') x",
            ),
            (
                "create task t as select stage credentials=(k=a||b credentials=(k=c||d) , j=e)",
                "create task t as select stage credentials=(k=a||b credentials=(k=c||d) , j=MASKED)",
            ),
            (
                "create task t as select stage credentials=(k=credentials=(k=||x , j='v' ; z=1",
                "create task t as select stage credentials=(k=credentials=(k=||x , j='********' ; z=1",
            ),
            (
                "create task t as select stage credentials=(k=xcredentials=(k=||\"a b\"credentials=(k=||y) , j=w",
                "create task t as select stage credentials=(k=xcredentials=(k=||\"a b\"credentials=(k=||y) , j=w",
            ),
            (
                "create task t as select stage credentials=(k=||credentials=(k='v')||z , j=1",
                "create task t as select stage credentials=(k=||credentials=(k='********')||z , j=1",
            ),
            (
                "create task t as select stage credentials=(k=z\"a + b\"credentials=(k=1,j=2)",
                "create task t as select stage credentials=(k=z\"a + b\"credentials=(k=MASKED,j=MASKED)",
            ),
        ] {
            assert_eq!(redact_stored(text), kept, "{text}");
        }
    }

    /// A text of 1 MB with a list at every few bytes, in shapes that took
    /// minutes when each list was read to the end of the text.
    #[test]
    fn a_long_text_of_many_lists_is_read_in_seconds() {
        let head = "create task t as select stage ";
        for unit in [
            "credentials=(k='v') ",
            "credentials=( ",
            "credentials=(k=1 ",
            "credentials=(/* ",
            "credentials=(-- ",
            "credentials=(k='",
            "credentials=(k=||",
        ] {
            let sql = format!("{head}{}", unit.repeat(1_000_000 / unit.len()));
            let kept = redact(&sql);
            assert!(kept.starts_with(head), "{unit}");
            assert!(!kept.contains("k=1 ") && !kept.contains("k='v'"), "{unit}");
        }
    }

    #[test]
    fn a_mark_is_found_wherever_it_stands() {
        for mark in ["\n", "*/", "$$", "||", " + "] {
            // Across and at the ends of the blocks that are read at once.
            for before in 0..100 {
                for after in 0..40 {
                    // Its first byte alone, and its first two, are not the mark.
                    let near = if mark.len() == 1 {
                        "x"
                    } else {
                        &mark[..mark.len() - 1]
                    };
                    let mut text = near.repeat(before);
                    text.truncate(before);
                    text.push_str(mark);
                    text.push_str(&"x".repeat(after));
                    let wanted = text.find(mark);
                    assert_eq!(
                        find_in(text.as_bytes(), mark.as_bytes()),
                        wanted,
                        "{text:?}"
                    );
                    let cut = &text.as_bytes()[..before];
                    let found = text[..before].find(mark);
                    assert_eq!(find_in(cut, mark.as_bytes()), found, "{text:?}");
                }
            }
        }
    }

    /// The log reads a string of another language too.
    #[test]
    fn a_log_hides_it_in_a_string_of_another_language() {
        let s = dummy(11);
        for sql in [
            format!(
                "create function f() returns string language javascript as $$ return \"alter user u set password = '{s}'\"; $$"
            ),
            format!(
                "create procedure p() language javascript as $$ q(\"set api_key = \\'{s}\\'\") $$"
            ),
        ] {
            let shown = redact_for_log(&sql);
            assert!(!shown.contains(&s), "{sql} -> {shown}");
        }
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
