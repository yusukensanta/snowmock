//! `CREATE SCHEMA … CLONE` and `CREATE DATABASE … CLONE`, read from tokens.
//! The parser keeps the source and drops what follows it, such as `AT`, so
//! anything that is not read here is refused. A clone of a table goes through
//! the parser (`ddl.rs`).

use snowmock_catalog::CreateMode;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::Ident;
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::names::canon;
use crate::{Compiled, ContainerClone, ObjName};

/// The compiled statement, or `None` when `sql` is no clone of a schema or a
/// database.
///
/// # Errors
/// `001003` without a source, `001004` for `OR REPLACE` with `IF NOT EXISTS`,
/// `SNOWMOCK-0001` for any other clause.
pub(crate) fn compile(sql: &str) -> Option<SfResult<Compiled>> {
    // What can't be read is the parser's error.
    let tokens = Tokenizer::new(&SnowflakeDialect {}, sql).tokenize().ok()?;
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
            rest(&mut reader, what, parts, (name, mode, transient)).map(if database {
                Compiled::CloneDatabase
            } else {
                Compiled::CloneSchema
            })
        }),
    )
}

/// What follows the new name: the source and a comment, in either order.
fn rest(
    reader: &mut Reader,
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
    let mut comment = None;
    while let Some(token) = reader.tokens.get(reader.at).cloned() {
        if source.is_none() && reader.eat("CLONE") {
            source = Some(reader.name().ok_or_else(|| {
                SfError::new(
                    "001003",
                    "42000",
                    "SQL compilation error:\nsyntax error unexpected 'CLONE'.",
                )
            })?);
        } else if reader.eat("COMMENT") {
            match (
                reader.tokens.get(reader.at),
                reader.tokens.get(reader.at + 1),
            ) {
                (Some(Token::Eq), Some(Token::SingleQuotedString(text))) => {
                    comment = Some(text.clone());
                    reader.at += 2;
                }
                _ => return refused("this COMMENT"),
            }
        } else {
            return refused(&token.to_string());
        }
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
