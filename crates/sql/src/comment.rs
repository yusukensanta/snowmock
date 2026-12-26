//! `COMMENT ON`, and the actions of `ALTER TABLE` that set a comment.
//!
//! ```text
//! COMMENT [IF EXISTS] ON { TABLE | COLUMN | <type> } <name> IS '<text>'
//! ALTER TABLE [IF EXISTS] <t> { ALTER | MODIFY } [(] [COLUMN] <c> { COMMENT '<text>' | UNSET COMMENT } [, ...] [)]
//! ALTER TABLE [IF EXISTS] <t> { SET COMMENT = { '<text>' | NULL } | UNSET COMMENT }
//! ```
//!
//! sqlparser doesn't take `$$text$$` in `COMMENT ON`, and has no such actions of
//! `ALTER TABLE`. Codes, words and forms were recorded on Snowflake on 2026-12-26.

use std::collections::BTreeMap;

use snowmock_catalog::object_types;
use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, end, max_parts, name, signature, syntax};
use crate::names::ObjName;
use crate::{ColumnComment, Compiled, ObjectAlter, TableChange};

/// `'text'` or `$$text$$`.
pub(crate) fn text(c: &mut Cursor<'_>) -> SfResult<String> {
    match c.next() {
        Some(Token::SingleQuotedString(text)) => Ok(text.clone()),
        Some(Token::DollarQuotedString(text)) => Ok(text.value.clone()),
        _ => Err(syntax("expected a string literal")),
    }
}

/// `COMMENT …`, after its first word.
pub(crate) fn compile(c: &mut Cursor<'_>) -> SfResult<Compiled> {
    let if_exists = c.eat(&["IF", "EXISTS"]);
    if !c.eat(&["ON"]) {
        return Err(syntax("expected ON"));
    }
    if c.eat(&["TABLE"]) {
        let table = name(c, 3)?;
        let comment = is_text(c)?;
        return Ok(Compiled::AlterTable {
            name: table,
            if_exists,
            changes: vec![TableChange::SetComment(Some(comment))],
        });
    }
    if c.eat(&["COLUMN"]) {
        return column(c, if_exists);
    }
    if c.eat(&["SCHEMA"]) {
        return container(c, if_exists, 2);
    }
    // `DATABASE ROLE` is a type of its own.
    if c.word_at(1).as_deref() != Some("ROLE") && c.eat(&["DATABASE"]) {
        return container(c, if_exists, 1);
    }
    if c.eat(&["CONSTRAINT"]) {
        return Err(SfError::new(
            "000002",
            "0A000",
            "Unsupported feature 'comment'.",
        ));
    }
    let words = c.upcoming_words();
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let Some((ty, n)) = object_types::by_name(&refs) else {
        return Err(match refs.first() {
            None | Some(&"INDEX") => syntax("expected the type of an object"),
            Some(word) => SfError::new(
                "398014",
                "02000",
                format!(
                    "SQL compilation error: Object type or Class '{word}' does not exist or not \
                     authorized."
                ),
            ),
        });
    };
    c.pos += n;
    let object = name(c, max_parts(ty))?;
    let signature = if ty.signature {
        signature(c, false)?
    } else {
        String::new()
    };
    let comment = is_text(c)?;
    Ok(Compiled::AlterObject {
        ty,
        name: object,
        signature,
        if_exists,
        action: ObjectAlter::Set(BTreeMap::from([("COMMENT".to_string(), comment)])),
    })
}

/// `<database>` or `[<database>.]<schema>`, of at most `parts` parts, and
/// `IS '<text>'`.
fn container(c: &mut Cursor<'_>, if_exists: bool, parts: usize) -> SfResult<Compiled> {
    let object = name(c, usize::MAX)?;
    if object.0.len() > parts {
        return Err(SfError::new(
            "002043",
            "02000",
            "SQL compilation error:\nObject does not exist, or operation cannot be performed.",
        ));
    }
    Ok(Compiled::CommentContainer {
        name: object,
        schema: parts == 2,
        if_exists,
        comment: is_text(c)?,
    })
}

/// `IS '<text>'` to the end of the statement.
fn is_text(c: &mut Cursor<'_>) -> SfResult<String> {
    if !c.eat(&["IS"]) {
        return Err(syntax("expected IS"));
    }
    let comment = text(c)?;
    end(c)?;
    Ok(comment)
}

/// `<table>.<column> IS '<text>'`.
fn column(c: &mut Cursor<'_>, if_exists: bool) -> SfResult<Compiled> {
    let (line, position) = c.location();
    let start = c.pos;
    let ObjName(mut parts) = name(c, usize::MAX)?;
    if parts.len() > 4 {
        return Err(SfError::new(
            "002043",
            "02000",
            "SQL compilation error:\nObject does not exist, or operation cannot be performed.",
        ));
    }
    let written = c.text_between(start, c.pos);
    let comment = is_text(c)?;
    let column = parts.pop().unwrap_or_default();
    if parts.is_empty() {
        return Err(SfError::new(
            "000905",
            "42000",
            format!(
                "SQL compilation error: error line {line} at position {position}\ninvalid column \
                 identifier '{written}'; expected table.column"
            ),
        ));
    }
    Ok(Compiled::AlterTable {
        name: ObjName(parts),
        if_exists,
        changes: vec![TableChange::CommentColumns(vec![ColumnComment {
            column,
            comment: Some(comment),
            at: None,
        }])],
    })
}

/// `ALTER TABLE … ` after `ALTER`, when what it does is to set comments; `None`
/// for any other statement.
pub(crate) fn alter_table(c: &Cursor<'_>) -> Option<Compiled> {
    let mut c = c.clone();
    if !c.eat(&["TABLE"]) {
        return None;
    }
    let if_exists = c.eat(&["IF", "EXISTS"]);
    let table = name(&mut c, 3).ok()?;
    let change = if c.eat(&["UNSET", "COMMENT"]) {
        TableChange::SetComment(None)
    } else if c.eat(&["SET", "COMMENT"]) {
        if c.next() != Some(&Token::Eq) {
            return None;
        }
        TableChange::SetComment(if c.eat(&["NULL"]) {
            None
        } else {
            Some(text(&mut c).ok()?)
        })
    } else if c.eat(&["ALTER"]) || c.eat(&["MODIFY"]) {
        crate::alter_columns::list(&mut c)?
    } else {
        return None;
    };
    c.done().then_some(Compiled::AlterTable {
        name: table,
        if_exists,
        changes: vec![change],
    })
}

/// `ALTER VIEW … {ALTER | MODIFY} …` after `ALTER`, when it sets comments of
/// columns; `None` for any other statement.
pub(crate) fn alter_view_columns(c: &Cursor<'_>) -> Option<Compiled> {
    let mut c = c.clone();
    if !c.eat(&["VIEW"]) {
        return None;
    }
    let if_exists = c.eat(&["IF", "EXISTS"]);
    let view = name(&mut c, 3).ok()?;
    if !c.eat(&["ALTER"]) && !c.eat(&["MODIFY"]) {
        return None;
    }
    let comments = columns(&mut c)?;
    c.done().then_some(Compiled::AlterTable {
        name: view,
        if_exists,
        changes: vec![TableChange::ViewColumnComments(comments)],
    })
}

/// The list of columns and comments, in brackets or not.
fn columns(c: &mut Cursor<'_>) -> Option<Vec<ColumnComment>> {
    let brackets = c.peek() == Some(&Token::LParen);
    if brackets {
        c.next();
    }
    let mut comments = Vec::new();
    loop {
        let _ = c.eat(&["COLUMN"]);
        // A reserved word: only a quoted name can be this one.
        if c.word_at(0).as_deref() == Some("COLUMN") {
            return None;
        }
        let at = Some(c.location());
        let column = name(c, 1).ok()?.last().to_string();
        let comment = if c.eat(&["UNSET", "COMMENT"]) {
            None
        } else if c.eat(&["COMMENT"]) {
            Some(text(c).ok()?)
        } else {
            return None;
        };
        comments.push(ColumnComment {
            column,
            comment,
            at,
        });
        if c.peek() != Some(&Token::Comma) {
            break;
        }
        c.next();
    }
    if brackets && c.next() != Some(&Token::RParen) {
        return None;
    }
    Some(comments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile;

    /// The columns and comments that `sql` sets.
    fn columns_of(sql: &str) -> Vec<(String, Option<String>)> {
        let Ok(Compiled::AlterTable { changes, .. }) = compile(sql) else {
            panic!("{sql}");
        };
        let [TableChange::CommentColumns(columns)] = changes.as_slice() else {
            panic!("{sql}: {changes:?}");
        };
        columns
            .iter()
            .map(|c| (c.column.clone(), c.comment.clone()))
            .collect()
    }

    #[test]
    fn text_is_in_quotes_or_dollars() {
        for (sql, expected) in [
            ("comment on table t is 'it''s'", "it's"),
            ("comment on table t is $$it's$$", "it's"),
            ("COMMENT ON TABLE t IS $$a $ b; c$$\n/* x */;", "a $ b; c"),
            ("/* x */ comment on table t is $$$$", ""),
            ("alter table t set comment = $$x$$", "x"),
        ] {
            let Ok(Compiled::AlterTable { changes, .. }) = compile(sql) else {
                panic!("{sql}");
            };
            let expected = TableChange::SetComment(Some(expected.into()));
            assert_eq!(changes, [expected], "{sql}");
        }
        let Ok(Compiled::AlterObject { ty, action, .. }) = compile("comment on view v is $$x$$")
        else {
            panic!("a view's comment");
        };
        assert_eq!(ty.name, "VIEW");
        let set = BTreeMap::from([("COMMENT".to_string(), "x".to_string())]);
        assert_eq!(action, ObjectAlter::Set(set));
    }

    #[test]
    fn comment_on_column_names_the_table_and_the_column() {
        let Ok(Compiled::AlterTable {
            name,
            if_exists,
            changes,
        }) = compile("comment if exists on column s.t.\"c\" is $$x$$")
        else {
            panic!("a column's comment");
        };
        assert_eq!(name, ObjName(vec!["S".into(), "T".into()]));
        assert!(if_exists);
        let expected = ColumnComment {
            column: "c".into(),
            comment: Some("x".into()),
            at: None,
        };
        assert_eq!(changes, [TableChange::CommentColumns(vec![expected])]);
        for (sql, code) in [
            ("comment on column 'x' is 'y'", "001003"),
            ("comment on column (a) is 'y'", "001003"),
            ("comment on column a.b.c.d.e is 'y'", "002043"),
        ] {
            let error = compile(sql).err().map(|e| e.code);
            assert_eq!(error.as_deref(), Some(code), "{sql}");
        }
    }

    #[test]
    fn columns_are_read_with_and_without_quotes() {
        let x = |name: &str| (name.to_string(), Some("x".to_string()));
        for (sql, expected) in [
            (
                "alter table t alter column \"COLUMN\" comment 'x'",
                x("COLUMN"),
            ),
            (
                "alter table t alter column \"comment\" comment 'x'",
                x("comment"),
            ),
            (
                "alter table t modify column a unset comment",
                ("A".into(), None),
            ),
        ] {
            assert_eq!(columns_of(sql), [expected], "{sql}");
        }
        // As dbt writes it.
        assert_eq!(
            columns_of("alter table db.s.t alter\n  \"A\" COMMENT $$x$$,\n  \"b\" COMMENT $$x$$;"),
            [x("A"), x("b")]
        );
    }

    #[test]
    fn other_actions_are_left_to_the_parser() {
        for sql in [
            "alter table t alter a set not null",
            "alter table t add column a int comment 'x'",
            "alter table t alter a comment 'x' b",
            "alter table t alter (a comment 'x'",
            "alter table t alter column comment 'x'",
            "alter table t alter column column comment 'x'",
        ] {
            let c = compile(sql);
            let is_comment = matches!(&c, Ok(Compiled::AlterTable { changes, .. })
                if matches!(changes[0], TableChange::CommentColumns(_)));
            assert!(!is_comment, "{sql}: {c:?}");
        }
    }
}
