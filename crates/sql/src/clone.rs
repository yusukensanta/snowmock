//! `CREATE SCHEMA … CLONE` and `CREATE DATABASE … CLONE`, read from tokens.
//! The parser keeps the source and drops what follows it, such as `AT`, so
//! anything that is not read here is refused. A clone of a table goes through
//! the parser (`ddl.rs`).

use std::collections::BTreeSet;

use crate::literals::Tokenizer;
use snowmock_catalog::CreateMode;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::Ident;
use sqlparser::tokenizer::Token;

use crate::names::canon;
use crate::{Compiled, ContainerClone, ObjName};

/// The compiled statement, or `None` when `sql` is no clone of a schema or a
/// database.
///
/// # Errors
/// `001003` without a source, `001004` for `OR REPLACE` with `IF NOT EXISTS`,
/// `001424` for a property of a schema written twice, `SNOWMOCK-0001` for any other clause.
pub(crate) fn compile(sql: &str) -> Option<SfResult<Compiled>> {
    // Only for a database or a schema.
    if !["database", "schema"]
        .iter()
        .any(|word| crate::lexical::mentions(sql, word))
    {
        return None;
    }
    // What can't be read is the parser's error.
    let tokens = Tokenizer::new(sql).tokenize().ok()?;
    let mut tokens: Vec<Token> = tokens
        .into_iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    while tokens.last() == Some(&Token::SemiColon) {
        tokens.pop();
    }
    let mut reader = Reader { tokens, at: 0 };
    if !reader.eat("CREATE") {
        return None;
    }
    let or_replace = reader.eat("OR") && reader.eat("REPLACE");
    let transient = reader.eat("TRANSIENT");
    let database = reader.eat("DATABASE");
    if !database && !reader.eat("SCHEMA") {
        return None;
    }
    let if_not_exists = reader.eat("IF") && reader.eat("NOT") && reader.eat("EXISTS");
    let name = reader.name()?;
    if !reader.has_clause() {
        return None;
    }
    let what = if database { "DATABASE" } else { "SCHEMA" };
    let parts = if database { 1 } else { 2 };
    Some(
        crate::ddl::mode(or_replace, if_not_exists).and_then(|mode| {
            rest(&mut reader, sql, what, parts, (name, mode, transient)).map(if database {
                Compiled::CloneDatabase
            } else {
                Compiled::CloneSchema
            })
        }),
    )
}

/// What follows the new name: the source and a comment, in either order.
#[allow(clippy::too_many_lines)] // one clause after the other
fn rest(
    reader: &mut Reader,
    sql: &str,
    what: &str,
    parts: usize,
    (name, mode, transient): (Vec<String>, CreateMode, bool),
) -> SfResult<ContainerClone> {
    let refused = |clause: &str| {
        Err(SfError::not_supported(format!(
            "CREATE {what} ... CLONE with {clause}"
        )))
    };
    let mut source = None;
    let (mut version, mut ignore_tables) = (None, false);
    let mut comment = None;
    let mut retention = None;
    let mut written = BTreeSet::new();
    let mut duplicate = None;
    // A property twice in the same spelling, as for a schema without `CLONE`
    // (recorded 2026-12-30, #1378). No database was made to record that one.
    let mut write = |name: String| {
        if what == "SCHEMA" && !written.insert(name.clone()) {
            duplicate.get_or_insert(name);
        }
    };
    while let Some(token) = reader.tokens.get(reader.at).cloned() {
        if source.is_none() && reader.eat("CLONE") {
            source = Some(reader.name().ok_or_else(|| {
                SfError::new(
                    "001003",
                    "42000",
                    "SQL compilation error:\nsyntax error unexpected 'CLONE'.",
                )
            })?);
            // Of a database nothing is recorded.
            if what == "SCHEMA" {
                if let Some(clause) = reader.version() {
                    version = Some(Box::new(crate::time_travel::read_clause(&clause, sql)?));
                }
                let words = ["TABLES", "WITH", "INSUFFICIENT", "DATA", "RETENTION"];
                if reader.eat("IGNORE") {
                    if !words.iter().all(|word| reader.eat(word)) {
                        return refused("IGNORE");
                    }
                    ignore_tables = true;
                }
            }
        } else if reader.eat("COMMENT") {
            match (
                reader.tokens.get(reader.at),
                reader.tokens.get(reader.at + 1),
            ) {
                (Some(Token::Eq), Some(Token::SingleQuotedString(text))) => {
                    write(token.to_string());
                    comment = Some(text.clone());
                    reader.at += 2;
                }
                _ => return refused("this COMMENT"),
            }
        } else if reader.eat("DATA_RETENTION_TIME_IN_DAYS") {
            // Not kept by a clone here; read on, to see it written twice.
            match (
                reader.tokens.get(reader.at),
                reader.tokens.get(reader.at + 1),
            ) {
                (Some(Token::Eq), Some(Token::Number(..))) => {
                    write(token.to_string());
                    retention.get_or_insert_with(|| token.to_string());
                    reader.at += 2;
                }
                _ => return refused(&token.to_string()),
            }
        } else if reader.eat("WITH") {
            // The clause, not its first word alone (#1403).
            return if reader.eat("MANAGED") && reader.eat("ACCESS") {
                refused("WITH MANAGED ACCESS")
            } else if let Some(Token::Word(w)) = reader.tokens.get(reader.at) {
                refused(&format!("WITH {}", w.value.to_uppercase()))
            } else {
                refused("WITH")
            };
        } else {
            return refused(&token.to_string());
        }
    }
    if let Some(name) = duplicate {
        return Err(crate::duplicate_property(&name));
    }
    if let Some(name) = retention {
        return refused(&name);
    }
    let Some(source) = source else {
        return refused("this clause");
    };
    if name.len() > parts || source.len() > parts {
        return refused("a name of too many parts");
    }
    Ok(ContainerClone {
        name: ObjName(name),
        mode,
        transient,
        comment,
        source: ObjName(source),
        version,
        ignore_tables,
    })
}

struct Reader {
    tokens: Vec<Token>,
    at: usize,
}

impl Reader {
    /// Passes the unquoted word `expected`, if it is next.
    fn eat(&mut self, expected: &str) -> bool {
        let found = matches!(self.tokens.get(self.at), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(expected));
        if found {
            self.at += 1;
        }
        found
    }

    /// An `AT (…)` or a `BEFORE (…)`, if it is next, as its text.
    fn version(&mut self) -> Option<String> {
        let start = self.at;
        if !(self.eat("AT") || self.eat("BEFORE"))
            || self.tokens.get(self.at) != Some(&Token::LParen)
        {
            self.at = start;
            return None;
        }
        let mut depth = 0_usize;
        while let Some(token) = self.tokens.get(self.at) {
            self.at += 1;
            match token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                break;
            }
        }
        let text = |token: &Token| match token {
            // Without the escapes that the token had.
            Token::SingleQuotedString(text) => {
                format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
            }
            token => token.to_string(),
        };
        let mut clause = String::new();
        for token in &self.tokens[start..self.at] {
            clause += &text(token);
            // A bind is `:1`, without a space in it.
            if *token != Token::Colon {
                clause.push(' ');
            }
        }
        Some(clause)
    }

    /// A dotted name, canonical.
    fn name(&mut self) -> Option<Vec<String>> {
        let mut parts = Vec::new();
        loop {
            let Some(Token::Word(w)) = self.tokens.get(self.at) else {
                return None;
            };
            parts.push(canon(&match w.quote_style {
                Some(quote) => Ident::with_quote(quote, w.value.clone()),
                None => Ident::new(w.value.clone()),
            }));
            self.at += 1;
            if self.tokens.get(self.at) != Some(&Token::Period) {
                return Some(parts);
            }
            self.at += 1;
        }
    }

    /// Whether the word `CLONE` is still to come.
    fn has_clause(&self) -> bool {
        self.tokens.iter().skip(self.at).any(|t| {
            matches!(t, Token::Word(w)
                if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("CLONE"))
        })
    }
}
