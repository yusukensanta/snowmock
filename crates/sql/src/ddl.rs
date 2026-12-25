//! CREATE, DROP and ALTER for databases, schemas and tables.

use snowmock_catalog::{ColumnDef, CreateMode, Identity, TableKind};
use snowmock_core::{SfError, SfResult, SfType, Value};
use sqlparser::ast::{
    AlterTableOperation, ColumnOption, CommentDef, CreateTable, Expr, IdentityPropertyFormatKind,
    IdentityPropertyKind, IdentityPropertyOrder, ObjectName, ObjectType, RenameTableNameKind,
    SchemaName, Statement, TableConstraint, UnaryOperator,
};

use crate::names::{ObjName, canon, obj_name};
use crate::print::sql_text;
use crate::select::literal;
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

/// An added column's DEFAULT fills the rows already in the table, so it must
/// be a literal of the column's type (recorded in #153): `002263` for any
/// other expression, `002023` for a literal of another type (NULL fits every
/// type), `002260` for a BINARY column.
fn check_added_default(col: &ColumnDef, expr: &Expr) -> SfResult<()> {
    let invalid = || {
        SfError::new(
            "002263",
            "22000",
            format!("SQL compilation error:\nInvalid column default expression [{expr}]"),
        )
    };
    if matches!(col.ty, SfType::Binary { .. }) {
        return Err(SfError::new(
            "002260",
            "22000",
            "SQL compilation error: Default values are not allowed on 'BINARY' columns.",
        ));
    }
    let mut inner = expr;
    while let Expr::Nested(e) = inner {
        inner = e;
    }
    let value = match inner {
        Expr::Value(v) => literal(&v.value, v.span.start)?,
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Value(v) => match literal(&v.value, v.span.start)? {
                Some(Value::Number { unscaled, scale }) => Some(Value::Number {
                    unscaled: -unscaled,
                    scale,
                }),
                Some(Value::Float(f)) => Some(Value::Float(-f)),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    let value = value.ok_or_else(invalid)?;
    let Some(got) = value.literal_type() else {
        return Ok(()); // NULL
    };
    let fits = match got {
        SfType::Number { .. } | SfType::Float => {
            matches!(col.ty, SfType::Number { .. } | SfType::Float)
        }
        SfType::Varchar { .. } => matches!(col.ty, SfType::Varchar { .. } | SfType::Variant),
        SfType::Boolean => col.ty == SfType::Boolean,
        _ => false,
    };
    if fits {
        Ok(())
    } else {
        Err(SfError::new(
            "002023",
            "22000",
            format!(
                "SQL compilation error:\nExpression type does not match column data type, expecting {} but got {got} for column {}",
                col.ty, col.name
            ),
        ))
    }
}

fn column(def: &sqlparser::ast::ColumnDef) -> SfResult<ColumnDef> {
    let mut col = ColumnDef::new(canon(&def.name), sf_type(&def.data_type.to_string())?);
    for opt in &def.options {
        match &opt.option {
            ColumnOption::Null => col.nullable = true,
            ColumnOption::NotNull => col.nullable = false,
            ColumnOption::Default(expr) => col.default = Some(sql_text(expr.clone())),
            ColumnOption::PrimaryKey(_) => {
                col.primary_key = true;
                col.nullable = false;
            }
            ColumnOption::Unique(_) => col.unique = true,
            ColumnOption::Comment(c) => col.comment = Some(c.clone()),
            ColumnOption::Identity(kind) => {
                if col.identity.is_some() {
                    return Err(identity_error("is given twice", &col));
                }
                col.identity = Some(identity(kind)?);
            }
            other => {
                return Err(SfError::not_supported(format!("column option '{other}'")));
            }
        }
    }
    if col.identity.is_some() {
        // Snowflake allows it for numeric types only, and not next to a DEFAULT.
        if col.default.is_some() {
            return Err(identity_error("can't have a DEFAULT too", &col));
        }
        if !matches!(col.ty, SfType::Number { .. } | SfType::Float) {
            return Err(identity_error("needs a numeric type", &col));
        }
    }
    Ok(col)
}

/// A column that Snowflake doesn't accept as `AUTOINCREMENT` / `IDENTITY`.
/// Snowflake's own codes for these are not recorded.
fn identity_error(what: &str, col: &ColumnDef) -> SfError {
    SfError::not_supported(format!(
        "An AUTOINCREMENT or IDENTITY column that {what} (column '{}'; Snowflake refuses it too)",
        col.name
    ))
}

/// A whole number written as a literal, with a minus sign or without.
fn identity_number(expr: &Expr, what: &str) -> SfResult<i64> {
    let text = match expr {
        Expr::Value(v) => match &v.value {
            sqlparser::ast::Value::Number(n, _) => Some(n.clone()),
            _ => None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Value(v) => match &v.value {
                sqlparser::ast::Value::Number(n, _) => Some(format!("-{n}")),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    text.and_then(|t| t.parse::<i64>().ok()).ok_or_else(|| {
        SfError::new(
            "001008",
            "22023",
            format!("SQL compilation error:\ninvalid value [{expr}] for parameter '{what}'"),
        )
    })
}

/// `AUTOINCREMENT` and `IDENTITY` are the same thing: `(start, step)`,
/// `START n INCREMENT n` or neither (1 and 1), then `ORDER` or `NOORDER`.
fn identity(kind: &IdentityPropertyKind) -> SfResult<Identity> {
    let (IdentityPropertyKind::Autoincrement(property) | IdentityPropertyKind::Identity(property)) =
        kind;
    let (start, increment) = match &property.parameters {
        Some(
            IdentityPropertyFormatKind::FunctionCall(p)
            | IdentityPropertyFormatKind::StartAndIncrement(p),
        ) => (
            identity_number(&p.seed, "START")?,
            identity_number(&p.increment, "INCREMENT")?,
        ),
        None => (1, 1),
    };
    if increment == 0 {
        return Err(SfError::new(
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value [0] for parameter 'INCREMENT'",
        ));
    }
    Ok(Identity {
        start,
        increment,
        order: property
            .order
            .as_ref()
            .map(|order| matches!(order, IdentityPropertyOrder::Order)),
        next: start,
    })
}

fn create_table(ct: &CreateTable) -> SfResult<Compiled> {
    if ct.query.is_some() || ct.like.is_some() || ct.clone.is_some() {
        return Err(SfError::not_supported("CREATE TABLE ... AS / LIKE / CLONE"));
    }
    // The grants on a replaced table are dropped with it (docs/internals/grants.md).
    if ct.copy_grants {
        return Err(SfError::not_supported("CREATE TABLE ... COPY GRANTS"));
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

/// `RENAME TO` stands alone in a statement (recorded on Snowflake).
fn check_rename_alone(changes: &[TableChange]) -> SfResult<()> {
    let renames = |c: &TableChange| matches!(c, TableChange::RenameTo(_));
    if changes.len() > 1 && changes.iter().any(renames) {
        return Err(SfError::new(
            "001003",
            "42000",
            "SQL compilation error:\nsyntax error unexpected 'RENAME'.",
        ));
    }
    Ok(())
}

/// The column of `ALTER TABLE ... ADD COLUMN`, checked.
fn added_column(def: &sqlparser::ast::ColumnDef) -> SfResult<ColumnDef> {
    let column = column(def)?;
    if column.identity.is_some() {
        // The rows a table has would need values too.
        return Err(SfError::not_supported(
            "ALTER TABLE ... ADD COLUMN with AUTOINCREMENT or IDENTITY",
        ));
    }
    for opt in &def.options {
        if let ColumnOption::Default(expr) = &opt.option {
            check_added_default(&column, expr)?;
        }
    }
    Ok(column)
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
                        column: added_column(column_def)?,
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
            check_rename_alone(&changes)?;
            Ok(Compiled::AlterTable {
                name: obj_name(&alter.name, 3)?,
                if_exists: alter.if_exists,
                changes,
            })
        })(),
        _ => return None,
    })
}
