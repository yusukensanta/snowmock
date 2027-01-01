//! What an `ALTER` of a tag, a masking policy or a row access policy can say. One that
//! Snowflake refuses isn't taken without an effect (recorded 2026-12-30, #1426).

use snowmock_catalog::object_types::ObjectType;
use snowmock_core::{SfError, SfResult};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::Token;

use crate::clauses::properties_in;
use crate::dml_errors::Tokens;
use crate::generic::{Cursor, is_policy, syntax, takes_property, unknown_property};
use crate::literals::Tokenizer;
use crate::names::ObjName;
use crate::stored::{TextAlter, is_whole_expression, policy_clauses, tag_columns};

/// The words that begin an action in Snowflake's pages on `ALTER`, of any type
/// (2026-12-30).
const ACTIONS: &[&str] = &[
    "ABORT",
    "ADD",
    "ALTER",
    "APPLY",
    "APPROVE",
    "AS",
    "CLUSTER",
    "COMMIT",
    "CONNECT",
    "CONVERT",
    "CREATE",
    "DECLINE",
    "DELETE",
    "DEPLOY",
    "DEREGISTER",
    "DISABLE",
    "DISCONNECT",
    "DROP",
    "ENABLE",
    "ENROLL",
    "EXECUTE",
    "FETCH",
    "FORCE",
    "FROM",
    "INCREMENT",
    "MODIFY",
    "MOVE",
    "OPTIMIZE",
    "PRIMARY",
    "PUBLISH",
    "PULL",
    "PUSH",
    "RECLUSTER",
    "REFRESH",
    "REGISTER",
    "REMOVE",
    "RENAME",
    "REPLACE",
    "RESET",
    "RESTART",
    "RESTORE",
    "RESUME",
    "REVERT",
    "REVIEW",
    "ROTATE",
    "SET",
    "SPECIFICATION",
    "START",
    "STOP",
    "SUSPEND",
    "SWAP",
    "TERMINATE",
    "TRIGGERS",
    "UNPUBLISH",
    "UNSET",
    "UPDATE",
    "UPGRADE",
    "VERSION",
];

/// Refuses an `ALTER` of `ty` whose first word behind the name begins no action, or that
/// has none. A word that only other types have is taken.
pub(crate) fn check_action(mut c: Cursor<'_>, ty: &ObjectType, name: &ObjName) -> SfResult<()> {
    let is_action = |word: &str| ACTIONS.contains(&word);
    // The name can be left out (`ALTER WAREHOUSE SUSPEND`), and a type that snowmock
    // doesn't have can be read as one: `ALTER SNAPSHOT SET s ...`.
    if name.0.len() == 1 && is_action(name.last()) {
        return Ok(());
    }
    // Taken without one (recorded 2026-12-30).
    if ty.name == "RESOURCE MONITOR" && at_end(&c) {
        return Ok(());
    }
    // Only a refresh can have several (recorded 2026-12-30).
    if ty.name == "DYNAMIC TABLE" && c.peek() == Some(&Token::Comma) {
        while c.peek() == Some(&Token::Comma) {
            c.next();
            crate::generic::name(&mut c, 3)?;
        }
        let refresh = c.eat(&["REFRESH"]);
        c.eat(&["COPY", "SESSION"]);
        return if refresh && at_end(&c) {
            Ok(())
        } else {
            Err(c.unexpected())
        };
    }
    // `SNAPSHOT POLICY p` is no type here, so it is read as a snapshot named `POLICY`.
    if ty.name == "SNAPSHOT" && name.0.len() == 1 && name.last() == "POLICY" && !at_end(&c) {
        let own = c.word_at(0).is_some_and(|word| is_action(&word));
        if !own {
            crate::generic::name(&mut c, 3)?;
        }
    }
    match c.word_at(0) {
        Some(word) if is_action(&word) => Ok(()),
        _ => Err(c.unexpected()),
    }
}

/// Refuses the action of an `ALTER` of `ty`, a tag or a policy. `change` is the one of
/// its values or its body, if it is that.
pub(crate) fn check(
    mut c: Cursor<'_>,
    ty: &ObjectType,
    change: Option<&TextAlter>,
) -> SfResult<()> {
    match change {
        Some(TextAlter::Body(body)) => {
            check_body(body)?;
            // Nothing may follow the body: the first word is the wrong one.
            let words = words_behind(body, is_whole_expression);
            let tokens = Tokens::of(c.text());
            return match words {
                0 => Ok(()),
                _ => Err(tokens.unexpected(&[tokens.back_from_end(words)])),
            };
        }
        Some(_) => return Ok(()),
        None => {}
    }
    let policy = is_policy(ty);
    let others = names_others(&c, ty);
    if c.eat(&["RENAME", "TO"]) {
        return Ok(());
    }
    if !policy && (c.eat(&["ADD"]) || c.eat(&["DROP"])) {
        if c.eat(&["ALLOWED_VALUES"]) {
            behind_values(&mut c)?;
        }
        return Err(c.unexpected());
    }
    let set = c.eat(&["SET"]);
    if !set && !c.eat(&["UNSET"]) {
        return Err(c.unexpected());
    }
    if others {
        return if policy { tags(c, set) } else { Ok(()) };
    }
    if set {
        set_properties(c, ty)
    } else {
        unset_properties(c, ty)
    }
}

/// Whether `SET` or `UNSET`, which is next, is about other objects: the tags of a policy,
/// or a policy that a tag has for the columns that it is set on.
pub(crate) fn names_others(c: &Cursor<'_>, ty: &ObjectType) -> bool {
    let word = |at: usize, word: &str| c.word_at(at).as_deref() == Some(word);
    if !word(0, "SET") && !word(0, "UNSET") {
        return false;
    }
    if is_policy(ty) {
        return word(1, "TAG") && c.peek_at(2) != Some(&Token::Eq);
    }
    (2..4).any(|at| word(at, "POLICY") && c.peek_at(at + 1).is_some())
}

/// Whether a bind is next: `?`, `:1`, `:name`, `$name`.
fn is_bind(c: &Cursor<'_>) -> bool {
    matches!(c.peek(), Some(Token::Placeholder(_) | Token::Colon))
}

/// Goes behind the strings `'a', 'b'`. Snowflake takes a bind for one too.
fn behind_values(c: &mut Cursor<'_>) -> SfResult<()> {
    let is_text = |token: Option<&Token>| {
        matches!(
            token,
            Some(Token::SingleQuotedString(_) | Token::DollarQuotedString(_))
        )
    };
    while is_text(c.peek()) {
        c.next();
        if c.peek() != Some(&Token::Comma) {
            break;
        }
        c.next();
    }
    if is_bind(c) {
        return Err(SfError::not_supported(
            "ALLOWED_VALUES with a bind or a variable",
        ));
    }
    Ok(())
}

/// `TAG t = 'v', ...` or `TAG t, ...`, at the word `TAG`. A value that is no string
/// has codes of its own (recorded 2026-12-31).
pub(crate) fn tags(mut c: Cursor<'_>, set: bool) -> SfResult<()> {
    let start = c.clone();
    c.next();
    loop {
        let Ok(tag) = crate::generic::name(&mut c, 3) else {
            return Err(start.unexpected());
        };
        if set {
            if c.next() != Some(&Token::Eq) {
                return Err(start.unexpected());
            }
            let bind = is_bind(&c);
            // A bind can be two tokens: `:name`.
            c.pos += usize::from(c.peek() == Some(&Token::Colon));
            match c.next() {
                Some(Token::SingleQuotedString(_) | Token::DollarQuotedString(_)) => {}
                _ if bind => {}
                Some(Token::Number(number, _)) => {
                    return Err(SfError::new(
                        "001008",
                        "22023",
                        format!(
                            "SQL compilation error:\ninvalid value [{number}] for parameter \
                             'tagValue'"
                        ),
                    ));
                }
                Some(Token::Word(_)) => {
                    return Err(SfError::new(
                        "391805",
                        "0A000",
                        format!(
                            "SQL compilation error: Unsupported value data type for tag {}. \
                             Only string is supported.",
                            tag.last()
                        ),
                    ));
                }
                _ => return Err(start.unexpected()),
            }
        }
        if c.peek() != Some(&Token::Comma) {
            return if at_end(&c) {
                Ok(())
            } else {
                Err(c.unexpected())
            };
        }
        c.next();
    }
}

fn at_end(c: &Cursor<'_>) -> bool {
    matches!(c.peek(), None | Some(Token::SemiColon))
}

/// `KEY = value [,] ...`
fn set_properties(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    let text = c.written_text();
    let (_, found) = properties_in(&text, false);
    if c.peek_at(1) != Some(&Token::Eq) {
        if c.word_at(0).as_deref() == Some("ALLOWED_VALUES") {
            c.next();
            behind_values(&mut c)?;
            return Err(c.unexpected());
        }
        // The text of the error doesn't have what follows, which can be a secret.
        return Err(syntax("expected a property and ="));
    }
    let unknown = found.iter().filter(|p| !takes_property(ty, p.key, true));
    if let Some(key) = unknown
        .map(|p| p.shown)
        .min_by_key(|key| key.to_ascii_uppercase())
    {
        return Err(unknown_property(ty, key));
    }
    check_clauses_of_tag(&text)
}

/// `KEY, ...`
fn unset_properties(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    if c.eat(&["ALLOWED_VALUES"]) {
        return Err(c.unexpected());
    }
    let mut unknown: Option<String> = None;
    let mut multi = false;
    loop {
        let Some(Token::Word(word)) = c.peek() else {
            return Err(c.unexpected());
        };
        c.next();
        let key = word.to_string();
        multi |= key.eq_ignore_ascii_case("MULTI_VALUE");
        let first = unknown
            .as_ref()
            .is_none_or(|other| key.to_ascii_uppercase() < other.to_ascii_uppercase());
        if first && !takes_property(ty, &key, true) {
            unknown = Some(key);
        }
        if c.peek() != Some(&Token::Comma) {
            break;
        }
        c.next();
    }
    if !at_end(&c) {
        return Err(c.unexpected());
    }
    if let Some(key) = unknown {
        return Err(unknown_property(ty, &key));
    }
    check_multi_value(multi.then_some("FALSE"))
}

/// How many words that mean nothing `text` ends in: without them it is `whole`, and
/// with them it isn't. None where it isn't known, so that what the parser can't read
/// still runs. A keyword can be a part of an expression, and counts as that.
pub(crate) fn words_behind(text: &str, whole: impl Fn(&str) -> bool) -> usize {
    let Ok(tokens) = Tokenizer::new(text).tokenize_with_location() else {
        return 0;
    };
    let tokens = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::SemiColon));
    let last: Vec<_> = tokens.collect();
    for (count, token) in (1..=4).zip(last.into_iter().rev()) {
        if !matches!(&token.token, Token::Word(word) if word.keyword == Keyword::NoKeyword) {
            break;
        }
        let before = &text[..crate::generic::offset(text, token.span.start)];
        if whole(before) {
            return if whole(text) { 0 } else { count };
        }
    }
    0
}

/// Refuses a clause behind the new body of a policy: `SET BODY -> v COMMENT = 'c'`.
fn check_body(body: &str) -> SfResult<()> {
    let whole = format!("as (v int) returns int -> {body}");
    let (_, found) = properties_in(&whole, true);
    let behind = if let Some(first) = found.first() {
        // A body can compare what looks like a clause.
        (!is_whole_expression(body)).then_some(first.shown)
    } else {
        // Tags are read apart from the body.
        let read = policy_clauses(&whole).ok();
        let behind = read.and_then(|read| {
            Some(
                body.strip_prefix(&read.body)?
                    .trim_start()
                    .to_ascii_uppercase(),
            )
        });
        behind
            .is_some_and(|text| text.starts_with("TAG") || text.starts_with("WITH"))
            .then_some("TAG")
    };
    behind.map_or(Ok(()), |what| {
        Err(syntax(&format!("unexpected '{what}' behind the body")))
    })
}

/// [`check_multi_value`] in the clauses of a tag.
pub(crate) fn check_clauses_of_tag(clauses: &str) -> SfResult<()> {
    let others = tag_columns(clauses).others;
    let multi = others.iter().find(|clause| clause.key == "MULTI_VALUE");
    check_multi_value(multi.map(|clause| clause.value.as_str()))
}

/// `MULTI_VALUE` of a tag is `TRUE` or not there.
pub(crate) fn check_multi_value(value: Option<&str>) -> SfResult<()> {
    if value.is_some_and(|value| value.eq_ignore_ascii_case("FALSE")) {
        return Err(SfError::new(
            "391930",
            "23001",
            "MULTI_VALUE = FALSE is not supported. Tags can only be created with \
             MULTI_VALUE = TRUE.",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::compile;

    /// The code of the error of `ALTER <head> <action>`, and its text for `001420`.
    fn answer(head: &str, action: &str) -> String {
        match compile(&format!("alter {head} {action}")) {
            Ok(_) => "ok".into(),
            Err(e) if e.code == "001420" => e.message.rsplit('\n').next().unwrap_or("").into(),
            Err(e) => e.code,
        }
    }

    /// Recorded 2026-12-30, but for a policy that exists and for `PROPAGATE`, for which the
    /// recording role lacks a privilege.
    #[test]
    fn alter_tag() {
        for (want, actions) in [
            (
                "001003",
                &[
                    "",
                    "foo",
                    "foo = 1",
                    "set foo",
                    "set",
                    "unset",
                    "set comment",
                    "add",
                    "drop",
                    "add allowed_values",
                    "add allowed_values 'b' foo",
                    "add allowed_values 'b' comment = 'x'",
                    "add foo",
                    "set allowed_values 'a', 'b' comment = 'x'",
                    "unset allowed_values foo",
                    "unset allowed_values, comment",
                    "unset comment allowed_values",
                    "unset comment propagate",
                    "set tag d.s.t2 = 'q'",
                    "unset tag d.s.t2",
                    "rename",
                    "rename to",
                    "suspend",
                    "refresh",
                    "swap with t2",
                    "rename to t9 foo",
                    // Snowflake's page has it without a name.
                    "unset data movement policy",
                ][..],
            ),
            (
                "invalid property 'foo' for 'TAG'",
                &[
                    "set foo = 1",
                    "unset foo",
                    "set comment = 'a' foo = 1",
                    "set comment = 'a', foo = 1",
                    "unset comment, foo",
                ],
            ),
            (
                "invalid property 'allowed_values' for 'TAG'",
                &["set allowed_values = 'z'"],
            ),
            (
                "invalid property '\"comment\"' for 'TAG'",
                &["set \"comment\" = 'x'"],
            ),
            ("invalid property 'a' for 'TAG'", &["set b = 1 a = 2"]),
            ("391930", &["unset multi_value", "set multi_value = false"]),
            // Snowflake takes these.
            (
                "SNOWMOCK-0001",
                &["add allowed_values ?", "set allowed_values 'a', :1"],
            ),
            (
                "ok",
                &[
                    "unset comment",
                    "set comment = 'n'",
                    "set allowed_values 'z'",
                    "set multi_value = true",
                    "set comment = 'x', multi_value = true",
                    "unset propagate",
                    "unset on_conflict",
                    "unset comment, propagate",
                    "add allowed_values 'b';",
                    "set masking policy d.s.mp",
                    "unset masking policy d.s.mp",
                    "set data movement policy d.s.p force",
                    "unset data movement policy d.s.p",
                    "set propagate = on_dependency",
                ],
            ),
        ] {
            for action in actions {
                assert_eq!(answer("tag t", action), want, "{action}");
                assert_eq!(answer("tag if exists d.s.t", action), want, "{action}");
            }
        }
    }

    /// Recorded 2026-12-30.
    #[test]
    fn alter_policy() {
        for (want, actions) in [
            (
                "001003",
                &[
                    "",
                    "foo",
                    "set foo",
                    "set",
                    "unset",
                    "set body",
                    "set body ->",
                    "set body -> v foo = 1",
                    "set body -> v comment = 'x'",
                    "set body -> v exempt_other_policies = true",
                    "set body -> v with tag (a = 'b')",
                    "set body v",
                    "set tag",
                    "set tag d.s.t2",
                    "rename",
                    "rename to",
                    "suspend",
                    "set comment = 'a' body -> v",
                    "unset comment foo",
                ][..],
            ),
            (
                "invalid property 'foo' for 'KIND'",
                &[
                    "set foo = 1",
                    "unset foo",
                    "set comment = 'a' foo = 1",
                    "set comment = 'a', foo = 1",
                    "unset comment, foo",
                ],
            ),
            (
                "invalid property 'body' for 'KIND'",
                &["set body = v", "unset body"],
            ),
            (
                "invalid property 'exempt_other_policies' for 'KIND'",
                &[
                    "set exempt_other_policies = true",
                    "unset exempt_other_policies",
                ],
            ),
            (
                "invalid property 'log_level' for 'KIND'",
                &["set log_level = 'INFO'"],
            ),
            (
                "ok",
                &[
                    "unset comment",
                    "set comment = 'n'",
                    "set body -> v || 'x'",
                    "set body -> case when v = 'a' then 1 else 2 end = 1",
                    "set tag d.s.t2 = 'q'",
                    "set tag d.s.t2 = 'q', t = 'z';",
                    "set tag t = ?",
                    "set tag t = :1, u = ?",
                    "set body -> v::timestamp with local time zone = v and comment = 'x'",
                    "unset tag d.s.t2",
                    "unset tag d.s.t2, t",
                ],
            ),
        ] {
            for action in actions {
                for kind in ["masking policy", "row access policy"] {
                    let want = want.replace("KIND", &kind.to_uppercase().replace(' ', "_"));
                    assert_eq!(answer(&format!("{kind} p"), action), want, "{action}");
                }
            }
        }
    }

    /// Each takes time by its length, not by its square.
    #[test]
    fn long_statements() {
        for (part, end) in [
            ("comment, ", "comment"),
            ("comment = 'a' ", "comment = 'b'"),
        ] {
            let verb = if end == "comment" { "unset" } else { "set" };
            let action = format!("{verb} {}{end}", part.repeat(50_000));
            assert_eq!(answer("tag t", &action), "ok");
        }
    }

    /// Recorded 2026-12-30 with a name that doesn't exist.
    #[test]
    fn an_action_that_no_type_has() {
        for kind in [
            "alert",
            "dynamic table",
            "external table",
            "git repository",
            "network policy",
            "notebook",
            "pipe",
            "secret",
            "stage",
            "streamlit",
            "task",
            "user",
            "view",
            "warehouse",
        ] {
            for action in ["foo", "foo = 1", ""] {
                assert_eq!(
                    answer(&format!("{kind} n"), action),
                    "001003",
                    "{kind} {action}"
                );
            }
        }
        for statement in [
            "function n(int) foo",
            "dynamic table a, b foo",
            "dynamic table a, b suspend",
            "dynamic table a,",
            "dynamic table a, b refresh foo",
            // Snowflake's page has it there.
            "external table e if exists add partition (a = 'x') location 'y'",
            "stage a, b refresh",
            "task a, b resume",
            "snapshot policy p foo",
            "snapshot policy",
        ] {
            assert_eq!(answer(statement, ""), "001003", "{statement}");
        }
        for statement in [
            "resource monitor n",
            "warehouse suspend",
            "user abort all queries",
            "alert a resume",
            "dynamic table d refresh",
            "notebook n add live version from last",
            "git repository g fetch",
            "listing l as $$x$$",
            "user u reset password",
            "model m version v set comment = 'c'",
            "external table e add partition (a = 'x') location 'y'",
            "share s add accounts = a",
            "dynamic table a, d.s.b refresh copy session",
            "dynamic table if exists a, b, c refresh",
            "snapshot policy d.s.p set comment = 'x'",
            "snapshot policy p unset comment",
            "connection c primary",
        ] {
            assert_eq!(answer(statement, ""), "ok", "{statement}");
        }
    }

    #[test]
    fn an_error_does_not_show_a_secret() {
        let secret = format!("dummy{}", std::process::id());
        for action in [
            "set password ~",
            "set password ~ = 1",
            "set password = ~ a = 1",
        ] {
            let sql = format!("alter tag t {}", action.replace('~', &secret));
            let error = compile(&crate::redact(&sql)).unwrap_err();
            assert!(!error.message.contains(&secret), "{error}");
        }
    }

    /// Recorded 2026-12-30.
    #[test]
    fn a_tag_has_multi_value_or_not() {
        for (sql, ok) in [
            ("create tag t multi_value = false", false),
            ("create tag t allowed_values 'a' multi_value = false", false),
            ("create tag t multi_value = true comment = 'c'", true),
        ] {
            let answer = compile(sql).map(drop).map_err(|e| e.code);
            assert_eq!(
                answer,
                if ok { Ok(()) } else { Err("391930".into()) },
                "{sql}"
            );
        }
    }
}
