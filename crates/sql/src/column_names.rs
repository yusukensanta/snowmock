//! `002044`: a written list can't name a column `"$1"`, which would read as a
//! place (#1335).
//!
//! Recorded on Snowflake 2026-12-30: a `$` with digits alone is refused in the
//! column list of a table, of `CREATE TABLE … AS SELECT` and of a view, and in
//! `ADD COLUMN`, before anything is looked up. `RENAME COLUMN` takes it, and so
//! does a column that is named by a query.

use snowmock_core::{SfError, SfResult};

use crate::{ColumnDef, Compiled, TableChange, generic};
use sqlparser::ast::{Expr, Ident, SelectItem, SetExpr};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};

/// The name that the columns of a `CREATE` of an object `ty` repeat, where
/// `definition` is what follows the object's name (#1428, recorded 2026-12-30):
/// those of the written list, or else those that the query writes. A `*` isn't
/// expanded here, and an expression without an alias has no name to repeat.
#[must_use]
pub fn column_written_twice(ty: &str, definition: &str) -> Option<String> {
    if !["MATERIALIZED VIEW", "DYNAMIC TABLE", "HYBRID TABLE"].contains(&ty) {
        return None;
    }
    let mut names = generic::listed_columns(definition);
    if names.is_empty() && ty != "HYBRID TABLE" {
        names = query_names(definition)?;
    }
    let mut seen = std::collections::HashSet::new();
    names.into_iter().find(|name| !seen.insert(name.clone()))
}

/// The names that the query behind `AS` writes for its columns.
fn query_names(definition: &str) -> Option<Vec<String>> {
    let dialect = SnowflakeDialect {};
    let mut tokens = Tokenizer::new(&dialect, definition)
        .tokenize_with_location()
        .ok()?;
    crate::time_travel::names(&mut tokens);
    let mut depth = 0_usize;
    let mut word = String::new();
    let at = tokens.iter().position(|token| {
        match &token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(w) => {
                let before = std::mem::replace(&mut word, w.value.to_ascii_uppercase());
                // Not the `AS` of `EXECUTE AS`.
                return depth == 0 && word == "AS" && before != "EXECUTE";
            }
            _ => {}
        }
        false
    })?;
    let query = Parser::new(&dialect)
        .with_tokens_with_locations(tokens[at + 1..].to_vec())
        .parse_query()
        .ok()?;
    Some(select_names(&query.body))
}

fn select_names(body: &SetExpr) -> Vec<String> {
    match body {
        SetExpr::Select(select) => select
            .projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(canonical(alias)),
                SelectItem::UnnamedExpr(Expr::Identifier(name)) => Some(canonical(name)),
                SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => {
                    parts.last().map(canonical)
                }
                _ => None,
            })
            .collect(),
        SetExpr::SetOperation { left, .. } => select_names(left),
        SetExpr::Query(query) => select_names(&query.body),
        _ => Vec::new(),
    }
}

fn canonical(name: &Ident) -> String {
    if name.quote_style.is_some() {
        name.value.clone()
    } else {
        name.value.to_uppercase()
    }
}

/// Fails for the first name of a written list that is such a place.
pub(crate) fn check(compiled: &Compiled) -> SfResult<()> {
    let listed;
    let found = match compiled {
        // A clause that is kept beside the statement wraps it.
        Compiled::CopyGrants(inner) | Compiled::WithOptions(inner, _) => return check(inner),
        Compiled::CreateTable { columns, .. } => first(names(columns)),
        Compiled::CreateTableAs {
            columns,
            definitions,
            untyped,
            ..
        } => first(columns.iter().chain(names(definitions)).chain(untyped)),
        Compiled::AlterTable { changes, .. } => {
            first(changes.iter().filter_map(|change| match change {
                TableChange::AddColumn { column, .. } => Some(&column.name),
                _ => None,
            }))
        }
        Compiled::CreateObject {
            ty,
            definition: Some(definition),
            ..
        } if ty.name == "VIEW" || ty.name == "MATERIALIZED VIEW" => {
            // The list alone: what follows it may not be read here.
            listed = generic::listed_names(definition);
            first(listed.iter())
        }
        _ => None,
    };
    match found {
        Some(name) => Err(SfError::new(
            "002044",
            "42601",
            format!("SQL compilation error:\nUnsupported column name '{name}'"),
        )),
        None => Ok(()),
    }
}

fn names(columns: &[ColumnDef]) -> impl Iterator<Item = &String> {
    columns.iter().map(|column| &column.name)
}

fn first<'a>(mut names: impl Iterator<Item = &'a String>) -> Option<&'a String> {
    names.find(|name| {
        name.strip_prefix('$')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    })
}
