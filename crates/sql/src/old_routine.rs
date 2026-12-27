//! A function or procedure as a version up to v0.14.13 stored it: its argument
//! types, and the text behind the arguments, which nothing had read (#945).

use std::collections::BTreeMap;

use snowmock_catalog::routine;
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Span, Token, Tokenizer};

use crate::generic::{Cursor, arguments, routine_details};

/// What can still be said about such a routine.
#[derive(Debug, PartialEq, Eq)]
pub struct UpgradedRoutine {
    /// The signature as it is spelled today.
    pub signature: String,
    /// The properties that `CREATE` sets now, but for those that need the
    /// names of the arguments, which were not kept.
    pub properties: BTreeMap<String, String>,
    /// A comment written behind the arguments.
    pub comment: Option<String>,
}

/// Reads the stored `signature` and `definition`; `None` when they can't be.
#[must_use]
pub fn upgraded_routine(signature: &str, definition: &str) -> Option<UpgradedRoutine> {
    // Of a quoted argument name with a blank, the end stayed in front of the
    // type: `ARG" INT`.
    let inside = signature.strip_prefix('(')?.strip_suffix(')')?;
    let inside: Vec<&str> = inside
        .split(", ")
        .map(|ty| ty.rsplit_once("\" ").map_or(ty, |(_, ty)| ty))
        .collect();
    let (types, marked) = read(&format!("({})", inside.join(", ")), |c| {
        arguments(c, false)
            .ok()
            .map(|found| (found.types, found.marked))
    })??;
    // The body stands as it was: a string lost the doubling of its quotes, so
    // the text can only be read up to it. Where even that can't be read, the
    // signature still is.
    let (head, body, lost) = split_body(definition);
    let (mut properties, comment) =
        read(&doubled(head, &lost), |c| routine_details(c.clone())).unwrap_or_default();
    if let Some(body) = body {
        let body = unquoted(after_comments(body));
        properties.insert(routine::BODY.to_string(), body.to_string());
    }
    properties.insert(routine::TYPES.to_string(), marked);
    Some(UpgradedRoutine {
        signature: types,
        properties,
        comment,
    })
}

/// Runs `f` on the tokens of `text`.
fn read<T>(text: &str, f: impl FnOnce(&mut Cursor<'_>) -> T) -> Option<T> {
    let (tokens, spans): (Vec<Token>, Vec<Span>) = Tokenizer::new(&SnowflakeDialect {}, text)
        .tokenize_with_location()
        .ok()?
        .into_iter()
        .map(|t| (t.token, t.span))
        .unzip();
    Some(f(&mut Cursor::new(&tokens, &spans, text)))
}

/// `head` with the quotes at `lost` written twice again.
fn doubled(head: &str, lost: &[usize]) -> String {
    let mut out = head.to_string();
    for &at in lost.iter().rev().filter(|&&at| at < head.len()) {
        out.insert(at, '\'');
    }
    out
}

/// The text with its comments and what is in quotes blanked, byte for byte, and
/// where a string has a quote that was written twice: a `'` before a letter or a
/// digit doesn't end a string.
fn masked(text: &str) -> (Vec<u8>, Vec<usize>) {
    let mut lost = Vec::new();
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let find = |from: usize, what: &str| text.get(from..).and_then(|rest| rest.find(what));
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let end = if rest.starts_with(b"--") || rest.starts_with(b"//") {
            find(at, "\n").map_or(bytes.len(), |n| at + n)
        } else if rest.starts_with(b"/*") {
            find(at + 2, "*/").map_or(bytes.len(), |n| at + 2 + n + 2)
        } else if let quote @ (b'\'' | b'"') = rest[0] {
            let ends = |i: &usize| {
                if bytes[*i] != quote {
                    return false;
                }
                let next = bytes.get(i + 1);
                let inside = quote == b'\'' && next.is_some_and(u8::is_ascii_alphanumeric);
                if inside {
                    lost.push(*i);
                }
                !inside
            };
            (at + 1..bytes.len())
                .find(ends)
                .map_or(bytes.len(), |i| i + 1)
        } else {
            at += 1;
            continue;
        };
        out[at..end].fill(b' ');
        at = end;
    }
    (out, lost)
}

/// The text in front of the `AS` of the body, what follows it, and the quotes
/// that [`masked`] found lost. The `AS` of `EXECUTE AS`, and one in a comment,
/// quotes or parentheses, is not that one.
fn split_body(definition: &str) -> (&str, Option<&str>, Vec<usize>) {
    let (mask, lost) = masked(definition);
    let in_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii();
    let mut depth = 0_usize;
    let mut word = 0;
    let mut before: &[u8] = b"";
    for (at, byte) in mask.iter().copied().chain(*b" ").enumerate() {
        if in_word(byte) {
            continue;
        }
        let found = &mask[word..at];
        word = at + 1;
        if depth == 0
            && found.eq_ignore_ascii_case(b"as")
            && !before.eq_ignore_ascii_case(b"execute")
        {
            let body = definition.get(at..).unwrap_or_default().trim();
            return (&definition[..at - found.len()], Some(body), lost);
        }
        if !found.is_empty() {
            before = found;
        }
        match byte {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    (definition, None, lost)
}

/// A body from where its comments in front end.
fn after_comments(mut body: &str) -> &str {
    loop {
        let after = if body.starts_with("--") || body.starts_with("//") {
            body.split_once('\n').map(|(_, rest)| rest)
        } else {
            body.strip_prefix("/*")
                .and_then(|rest| rest.split_once("*/"))
                .map(|(_, rest)| rest)
        };
        match after {
            Some(rest) => body = rest.trim_start(),
            None => return body,
        }
    }
}

/// A body without the quotes around it.
fn unquoted(body: &str) -> &str {
    ["$$", "'"]
        .iter()
        .find_map(|quote| body.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(body)
}
