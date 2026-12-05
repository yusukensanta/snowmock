//! CREATE, DROP and ALTER for databases, schemas and tables.

use snowmock_catalog::{ColumnDef, CreateMode, TableKind};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    AlterTableOperation, ColumnOption, CommentDef, CreateTable, ObjectName, ObjectType,
    RenameTableNameKind, SchemaName, Statement, TableConstraint,
};

use crate::names::{ObjName, canon, obj_name};
use crate::types::sf_type;
use crate::{Compiled, DropKind, TableChange, not_supported};

fn mode(or_replace: bool, if_not_exists: bool) -> SfResult<CreateMode> {
    match (or_replace, if_not_exists) {
        (true, true) => Err(SfError::new(
            "001003",
            "42000",
            "SQL compilation error:\nOR REPLACE and IF NOT EXISTS cannot be used together.",
        )),
        (true, false) => Ok(CreateMode::Replace),
        (false, true) => Ok(CreateMode::IfNotExists),
        (false, false) => Ok(CreateMode::Fail),
    }
}

fn comment_text(c: &CommentDef) -> String {
    match c {
        CommentDef::WithEq(s) | CommentDef::WithoutEq(s) => s.clone(),
    }
}

fn column(def: &sqlparser::ast::ColumnDef) -> SfResult<ColumnDef> {
    let mut col = ColumnDef::new(canon(&def.name), sf_type(&def.data_type.to_string())?);
    for opt in &def.options {
        match &opt.option {
            ColumnOption::Null => col.nullable = true,
            ColumnOption::NotNull => col.nullable = false,
            ColumnOption::Default(expr) => col.default = Some(expr.to_string()),
            ColumnOption::PrimaryKey(_) => {
                col.primary_key = true;
                col.nullable = false;
            }
            ColumnOption::Unique(_) => col.unique = true,
            ColumnOption::Comment(c) => col.comment = Some(c.clone()),
            other => {
                return Err(SfError::not_supported(format!("column option '{other}'")));
            }
        }
    }
    Ok(col)
}

fn create_table(ct: &CreateTable) -> SfResult<Compiled> {
    if ct.query.is_some() || ct.like.is_some() || ct.clone.is_some() {
        return Err(SfError::not_supported("CREATE TABLE ... AS / LIKE / CLONE"));
    }
    let mut columns = ct
        .columns
        .iter()
        .map(column)
        .collect::<SfResult<Vec<_>>>()?;
    for constraint in &ct.constraints {
        let (cols, pk) = match constraint {
            TableConstraint::PrimaryKey(pk) => (&pk.columns, true),
            TableConstraint::Unique(u) => (&u.columns, false),
            other => {
                return Err(SfError::not_supported(format!(
                    "table constraint '{other}'"
                )));
            }
        };
        for ic in cols {
            let name = match &ic.column.expr {
                sqlparser::ast::Expr::Identifier(i) => canon(i),
                other => return Err(SfError::not_supported(format!("constraint on '{other}'"))),
            };
            let col = columns.iter_mut().find(|c| c.name == name).ok_or_else(|| {
                SfError::new(
                    "000904",
                    "42000",
                    format!("SQL compilation error: error line 0 at position 0\ninvalid identifier '{name}'"),
                )
            })?;
            if pk {
                col.primary_key = true;
                col.nullable = false;
            } else {
                col.unique = true;
            }
        }
    }
    let kind = if ct.temporary {
        TableKind::Temporary
    } else if ct.transient {
        TableKind::Transient
    } else {
        TableKind::Permanent
    };
    Ok(Compiled::CreateTable {
        name: obj_name(&ct.name, 3)?,
        mode: mode(ct.or_replace, ct.if_not_exists)?,
        kind,
        columns,
        comment: ct.comment.as_ref().map(comment_text),
    })
}

fn schema_name(name: &SchemaName) -> SfResult<ObjName> {
    match name {
        SchemaName::Simple(n) => obj_name(n, 2),
        _ => Err(SfError::not_supported("CREATE SCHEMA AUTHORIZATION")),
    }
}

fn single(names: &[ObjectName], max_parts: usize) -> SfResult<ObjName> {
    match names {
        [one] => obj_name(one, max_parts),
        _ => Err(SfError::not_supported(
            "dropping several objects in one statement",
        )),
    }
}

/// Compiles the DDL statements snowmock supports, or returns `None` for others.
pub(crate) fn compile(stmt: &Statement) -> Option<SfResult<Compiled>> {
    Some(match stmt {
        Statement::CreateDatabase {
            db_name,
            if_not_exists,
            or_replace,
            transient,
            clone,
            comment,
            ..
        } => {
            if clone.is_some() {
                return Some(Err(SfError::not_supported("CREATE DATABASE ... CLONE")));
            }
            mode(*or_replace, *if_not_exists).and_then(|mode| {
                Ok(Compiled::CreateDatabase {
                    name: obj_name(db_name, 1)?,
                    mode,
                    transient: *transient,
                    comment: comment.clone(),
                })
            })
        }
        Statement::CreateSchema {
            schema_name,
            or_replace,
            if_not_exists,
            ..
        } => mode(*or_replace, *if_not_exists).and_then(|mode| {
            Ok(Compiled::CreateSchema {
                name: self::schema_name(schema_name)?,
                mode,
            })
        }),
        Statement::CreateTable(ct) => create_table(ct),
        Statement::Drop {
            object_type,
            if_exists,
            names,
            ..
        } => {
            let (kind, parts) = match object_type {
                ObjectType::Database => (DropKind::Database, 1),
                ObjectType::Schema => (DropKind::Schema, 2),
                ObjectType::Table => (DropKind::Table, 3),
                _ => return Some(Err(not_supported(stmt))),
            };
            single(names, parts).map(|name| Compiled::Drop {
                kind,
                name,
                if_exists: *if_exists,
            })
        }
        Statement::AlterTable(alter) => (|| {
            let mut changes = Vec::new();
            for op in &alter.operations {
                changes.push(match op {
                    AlterTableOperation::AddColumn {
                        column_def,
                        if_not_exists,
                        ..
                    } => TableChange::AddColumn {
                        column: column(column_def)?,
                        if_not_exists: *if_not_exists,
                    },
                    AlterTableOperation::DropColumn {
                        column_names,
                        if_exists,
                        ..
                    } => TableChange::DropColumns {
                        names: column_names.iter().map(canon).collect(),
                        if_exists: *if_exists,
                    },
                    AlterTableOperation::RenameTable { table_name } => {
                        let (RenameTableNameKind::To(n) | RenameTableNameKind::As(n)) = table_name;
                        TableChange::RenameTo(obj_name(n, 3)?)
                    }
                    other => {
                        return Err(SfError::not_supported(format!("ALTER TABLE ... {other}")));
                    }
                });
            }
            Ok(Compiled::AlterTable {
                name: obj_name(&alter.name, 3)?,
                if_exists: alter.if_exists,
                changes,
            })
        })(),
        _ => return None,
    })
}
