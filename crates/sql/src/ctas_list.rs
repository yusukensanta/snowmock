//! The column list of a `CREATE TABLE … AS SELECT` where the parser can't read
//! it, since it reads a column only with a type.

use std::iter::Peekable;

use sqlparser::ast::Ident;
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::ddl::after_comments;
use crate::names::canon;

/// What [`ctas_list`] makes of a statement.
pub(crate) enum CtasList {
    /// The text without its list, and the list's names, canonical.
    Names(String, Vec<String>),
    /// The text with a type for each name that has none in a list where others
    /// have one, or that has a comment; and those names.
    Untyped(String, Vec<String>),
}

impl CtasList {
    /// The text to parse, the names alone, and the names without a type, of
    /// what [`ctas_list`] found in `sql`.
    pub(crate) fn parts<'a>(
        list: Option<&'a Self>,
        sql: &'a str,
    ) -> (&'a str, &'a [String], &'a [String]) {
        match list {
            Some(Self::Names(text, names)) => (text, names, &[]),
            Some(Self::Untyped(text, names)) => (text, &[], names),
            None => (sql, &[], &[]),
        }
    }
}

/// A token that stands for a name, and whether a comment follows it.
struct Untyped<'t> {
    token: &'t TokenWithSpan,
    name: String,
    commented: bool,
}

type Item<'t> = Vec<&'t TokenWithSpan>;

fn word(token: &Token, expected: &str) -> bool {
    matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(expected))
}

fn starts(item: &[&TokenWithSpan], at: usize, words: &[&str]) -> bool {
    item.get(at)
        .is_some_and(|t| words.iter().any(|expected| word(&t.token, expected)))
}

fn is_key(item: &[&TokenWithSpan]) -> bool {
    starts(item, 0, &["PRIMARY", "UNIQUE", "FOREIGN", "CONSTRAINT"])
}

/// Reads past `CREATE [OR REPLACE] [<modifier> ...] TABLE [IF NOT EXISTS]
/// <name> (` and returns the parenthesis.
fn open_of_list<'t>(
    rest: &mut Peekable<impl Iterator<Item = &'t TokenWithSpan>>,
) -> Option<&'t TokenWithSpan> {
    // `CREATE [OR REPLACE] [<modifier> ...] TABLE`: words only.
    loop {
        let token = &rest.next()?.token;
        if word(token, "TABLE") {
            break;
        }
        if !matches!(token, Token::Word(w) if w.quote_style.is_none()) {
            return None;
        }
    }
    // `[IF NOT EXISTS] <name>`, the name with one to three parts.
    if rest.peek().is_some_and(|t| word(&t.token, "IF")) {
        for expected in ["IF", "NOT", "EXISTS"] {
            if !word(&rest.next()?.token, expected) {
                return None;
            }
        }
    }
    loop {
        if !matches!(rest.next()?.token, Token::Word(_)) {
            return None;
        }
        if rest.peek().is_some_and(|t| t.token == Token::Period) {
            rest.next();
        } else {
            break;
        }
    }
    rest.next().filter(|t| t.token == Token::LParen)
}

/// The items of the list, split at the commas outside further parentheses,
/// and the parenthesis that closes it.
fn items<'t>(
    rest: &mut impl Iterator<Item = &'t TokenWithSpan>,
) -> Option<(Vec<Item<'t>>, &'t TokenWithSpan)> {
    let mut items: Vec<Item<'t>> = vec![Vec::new()];
    let mut depth = 0usize;
    loop {
        let token = rest.next()?;
        match token.token {
            Token::LParen => depth += 1,
            Token::RParen if depth == 0 => return Some((items, token)),
            Token::RParen => depth -= 1,
            Token::Comma if depth == 0 => {
                items.push(Vec::new());
                continue;
            }
            _ => {}
        }
        items.last_mut()?.push(token);
    }
}

/// The name of an item that is a name, or a name and a comment.
fn untyped<'t>(item: &[&'t TokenWithSpan]) -> Option<Untyped<'t>> {
    let (first, commented) = match item {
        [name] => (name, false),
        [name, comment, text]
            if word(&comment.token, "COMMENT")
                && matches!(
                    text.token,
                    Token::SingleQuotedString(_) | Token::DollarQuotedString(_)
                ) =>
        {
            (name, true)
        }
        _ => return None,
    };
    let Token::Word(w) = &first.token else {
        return None;
    };
    let name = canon(&match w.quote_style {
        Some(quote) => Ident::with_quote(quote, w.value.clone()),
        None => Ident::new(w.value.clone()),
    });
    Some(Untyped {
        token: first,
        name,
        commented,
    })
}

/// `a NOT NULL` has no type either, which is Snowflake's syntax error; with the
/// others given one, the parser would take the word for a type.
fn constrained_without_type(item: &[&TokenWithSpan]) -> bool {
    const CONSTRAINTS: [&str; 10] = [
        "NOT",
        "NULL",
        "DEFAULT",
        "UNIQUE",
        "PRIMARY",
        "REFERENCES",
        "IDENTITY",
        "AUTOINCREMENT",
        "CONSTRAINT",
        "CHECK",
    ];
    !is_key(item)
        && (starts(item, 1, &CONSTRAINTS) || (starts(item, 1, &["COMMENT"]) && item.len() > 3))
}

/// Reads the column list of a `CREATE TABLE name (...) ... AS <query>` where
/// the parser can't, since it reads a column only with a type. A list of names
/// alone is cut out before it parses: blanks take its place in the text as it
/// was written, so that every other part of the statement stays what and
/// where it was. In a list that also has types (recorded 2026-12-27), a name
/// without one gets `VARCHAR` until the query has told its type. `None` for
/// any other statement.
///
/// The list is the parenthesis right after the table's name, and nothing
/// else: one further on belongs to a clause or to the query.
pub(crate) fn ctas_list(sql: &str) -> Option<CtasList> {
    // Most statements are no CREATE, and can be long.
    let starts_with_create = after_comments(sql)
        .get(..6)
        .is_some_and(|word| word.eq_ignore_ascii_case("create"));
    if !starts_with_create {
        return None;
    }
    let tokens = Tokenizer::new(&SnowflakeDialect {}, sql)
        .tokenize_with_location()
        .ok()?;
    let mut rest = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .peekable();
    let open = open_of_list(&mut rest)?;
    let (items, close) = items(&mut rest)?;
    let untyped: Vec<Option<Untyped>> = items.iter().map(|item| untyped(item)).collect();
    if items.iter().any(Vec::is_empty) || untyped.iter().all(Option::is_none) {
        return None;
    }
    // Keys beside names alone are not such a list: Snowflake finds no column
    // for them (`000904`).
    let mixed = items.iter().zip(&untyped).any(|(item, name)| match name {
        Some(name) => name.commented,
        None => !is_key(item),
    });
    if (!mixed && items.iter().any(|item| is_key(item)))
        || items.iter().any(|item| constrained_without_type(item))
    {
        return None;
    }
    // A query must follow, after any clauses: without `AS` outside
    // parentheses this is no CTAS, and the parser says what is wrong with it.
    let mut depth = 0usize;
    let has_query = rest.any(|t| {
        match &t.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            token => return depth == 0 && word(token, "AS"),
        }
        false
    });
    if !has_query {
        return None;
    }
    if untyped
        .iter()
        .all(|item| item.as_ref().is_some_and(|name| !name.commented))
    {
        let from = crate::generic::offset(sql, open.span.start);
        let to = crate::generic::offset(sql, close.span.end);
        let list = sql.get(from..to)?;
        // One blank for each character, and every line break kept: lines and
        // columns after the list are those of the statement.
        let blanks: String = list
            .chars()
            .map(|c| if c == '\n' { '\n' } else { ' ' })
            .collect();
        let names = untyped.into_iter().flatten().map(|item| item.name);
        let text = format!("{}{blanks}{}", &sql[..from], &sql[to..]);
        return Some(CtasList::Names(text, names.collect()));
    }
    let (mut text, mut names, mut done) = (String::new(), Vec::new(), 0);
    for Untyped { token, name, .. } in untyped.into_iter().flatten() {
        let end = crate::generic::offset(sql, token.span.end);
        text.push_str(sql.get(done..end)?);
        text.push_str(" VARCHAR");
        done = end;
        names.push(name);
    }
    text.push_str(sql.get(done..)?);
    Some(CtasList::Untyped(text, names))
}
