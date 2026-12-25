//! CREATE, DROP and ALTER for databases, schemas and tables.

use snowmock_catalog::{ColumnDef, CreateMode, Identity, TableKind, sequence};
use snowmock_core::{SfError, SfResult, SfType, Value};
use sqlparser::ast::{
    AlterTableOperation, ColumnOption, CommentDef, ConstraintReferenceMatchKind, CreateTable,
    CreateTableOptions, Expr, ForeignKeyConstraint, IdentityPropertyFormatKind,
    IdentityPropertyKind, IdentityPropertyOrder, IndexColumn, ObjectName, ObjectType,
    ReferentialAction, RenameTableNameKind, SchemaName, SqlOption, Statement, TableConstraint,
    UnaryOperator,
};

use crate::names::{ObjName, canon, obj_name};
use crate::print::sql_text;
use crate::select::literal;
use crate::types::sf_type;
use crate::{Compiled, DropKind, NewConstraint, NewKey, TableChange, not_supported};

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
    let declared = def.data_type.to_string();
    let mut col = ColumnDef::new(canon(&def.name), sf_type(&declared)?);
    // The parser prints `NUMBER(10, 2)`, Snowflake `NUMBER(10,2)`.
    col.declared = Some(declared.to_uppercase().replace(", ", ","));
    for opt in &def.options {
        match &opt.option {
            ColumnOption::Null => col.nullable = true,
            ColumnOption::NotNull => col.nullable = false,
            ColumnOption::Default(_) if col.default.is_some() || col.identity.is_some() => {
                return Err(two_defaults(&col));
            }
            ColumnOption::Default(expr) => col.default = Some(sql_text(expr.clone())),
            ColumnOption::PrimaryKey(_) => {
                col.primary_key = true;
                col.nullable = false;
            }
            ColumnOption::Unique(_) => col.unique = true,
            // A key of the table (`inline_constraints`).
            ColumnOption::ForeignKey(_) => {}
            ColumnOption::Comment(c) => col.comment = Some(c.clone()),
            ColumnOption::Identity(kind) => {
                if col.default.is_some() || col.identity.is_some() {
                    return Err(two_defaults(&col));
                }
                col.identity = Some(identity(kind)?);
            }
            other => {
                return Err(SfError::not_supported(format!("column option '{other}'")));
            }
        }
    }
    if col.identity.is_some() && !matches!(col.ty, SfType::Number { .. } | SfType::Float) {
        return Err(SfError::new(
            "002261",
            "0A000",
            format!(
                "SQL compilation error: Autoincrement/Identity is not supported on non-numeric column '{} {}'.",
                col.name, col.ty
            ),
        ));
    }
    Ok(col)
}

/// `002092`: a column has one default, and `AUTOINCREMENT` counts as one
/// (recorded 2026-12-25).
fn two_defaults(col: &ColumnDef) -> SfError {
    SfError::new(
        "002092",
        "42601",
        format!(
            "SQL compilation error: \nMultiple DEFAULT or AUTOINCREMENT expressions declared for column {}.",
            col.name
        ),
    )
}

/// The start or the increment (`key`) of an identity column: a whole number
/// written as a literal, with a minus sign or without.
fn identity_number(expr: &Expr, key: &str) -> SfResult<i64> {
    let (sign, digits) = match expr {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => ("-", expr.as_ref()),
        other => ("", other),
    };
    let text = match digits {
        Expr::Value(v) => match &v.value {
            sqlparser::ast::Value::Number(n, _) if n.bytes().all(|b| b.is_ascii_digit()) => {
                format!("{sign}{n}")
            }
            _ => String::new(),
        },
        _ => String::new(),
    };
    if text.is_empty() {
        return Err(SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\nsyntax error unexpected '{expr}'."),
        ));
    }
    sequence::parse_integer(key, &text)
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
            identity_number(&p.seed, sequence::START)?,
            identity_number(&p.increment, sequence::INCREMENT)?,
        ),
        None => (1, 1),
    };
    if increment == 0 {
        return Err(sequence::zero_increment());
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

/// `COMMENT = '...'` of a table, which the parser keeps among the options.
fn table_comment(ct: &CreateTable) -> Option<String> {
    let options: &[SqlOption] = match &ct.table_options {
        CreateTableOptions::Plain(options) => options,
        _ => &[],
    };
    let written = options.iter().find_map(|option| match option {
        SqlOption::Comment(comment) => Some(comment),
        _ => None,
    });
    written.or(ct.comment.as_ref()).map(comment_text)
}

/// The columns of a `PRIMARY KEY (…)` or `UNIQUE (…)`.
fn key_columns(columns: &[IndexColumn]) -> SfResult<Vec<String>> {
    columns
        .iter()
        .map(|c| match &c.column.expr {
            Expr::Identifier(id) => Ok(canon(id)),
            other => Err(SfError::not_supported(format!("constraint on '{other}'"))),
        })
        .collect()
}

/// A foreign key over `columns`.
fn foreign_key(key: &ForeignKeyConstraint, columns: Vec<String>) -> SfResult<NewConstraint> {
    let default_rule =
        |rule: &Option<ReferentialAction>| matches!(rule, None | Some(ReferentialAction::NoAction));
    let kept = default_rule(&key.on_delete)
        && default_rule(&key.on_update)
        && matches!(
            key.match_kind,
            None | Some(ConstraintReferenceMatchKind::Full)
        );
    Ok(NewConstraint {
        name: key.name.as_ref().map(canon),
        kind: NewKey::Foreign {
            table: obj_name(&key.foreign_table, 3)?,
            columns: key.referred_columns.iter().map(canon).collect(),
            kept,
        },
        columns,
    })
}

/// A constraint of a table, in `CREATE TABLE` or `ALTER TABLE ... ADD`.
fn table_constraint(constraint: &TableConstraint) -> SfResult<NewConstraint> {
    let (name, kind, columns) = match constraint {
        TableConstraint::PrimaryKey(key) => (&key.name, NewKey::Primary, &key.columns),
        TableConstraint::Unique(key) => (&key.name, NewKey::Unique, &key.columns),
        TableConstraint::ForeignKey(key) => {
            return foreign_key(key, key.columns.iter().map(canon).collect());
        }
        other => {
            return Err(SfError::not_supported(format!(
                "table constraint '{other}'"
            )));
        }
    };
    Ok(NewConstraint {
        name: name.as_ref().map(canon),
        kind,
        columns: key_columns(columns)?,
    })
}

/// The keys that a column's definition gives the table.
fn inline_constraints(
    def: &sqlparser::ast::ColumnDef,
    column: &str,
) -> SfResult<Vec<NewConstraint>> {
    let mut found = Vec::new();
    for option in &def.options {
        let kind = match &option.option {
            ColumnOption::PrimaryKey(_) => NewKey::Primary,
            ColumnOption::Unique(_) => NewKey::Unique,
            ColumnOption::ForeignKey(key) => foreign_key(key, Vec::new())?.kind,
            _ => continue,
        };
        found.push(NewConstraint {
            name: option.name.as_ref().map(canon),
            kind,
            columns: vec![column.to_string()],
        });
    }
    Ok(found)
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
    let mut constraints: Vec<NewConstraint> = Vec::new();
    for (def, column) in ct.columns.iter().zip(&columns) {
        constraints.extend(inline_constraints(def, &column.name)?);
    }
    for constraint in &ct.constraints {
        constraints.push(table_constraint(constraint)?);
    }
    for constraint in &constraints {
        for name in &constraint.columns {
            let column = columns.iter_mut().find(|c| c.name == *name).ok_or_else(|| {
                SfError::new(
                    "000904",
                    "42000",
                    format!("SQL compilation error: error line 0 at position 0\ninvalid identifier '{name}'"),
                )
            })?;
            match constraint.kind {
                NewKey::Primary => {
                    column.primary_key = true;
                    column.nullable = false;
                }
                NewKey::Unique => column.unique = true,
                NewKey::Foreign { .. } => {}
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
        constraints,
        comment: table_comment(ct),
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
    for opt in &def.options {
        // One that reads a sequence is checked with the table at hand: it is
        // allowed while the table is empty.
        if let ColumnOption::Default(expr) = &opt.option
            && crate::sequence::candidates(expr).is_empty()
        {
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
                    } => {
                        let column = added_column(column_def)?;
                        let keys = inline_constraints(column_def, &column.name)?;
                        if *if_not_exists && !keys.is_empty() {
                            return Err(SfError::not_supported(
                                "ALTER TABLE ... ADD COLUMN IF NOT EXISTS with a key",
                            ));
                        }
                        changes.push(TableChange::AddColumn {
                            column,
                            if_not_exists: *if_not_exists,
                        });
                        changes.extend(keys.into_iter().map(TableChange::AddConstraint));
                        continue;
                    }
                    AlterTableOperation::AddConstraint {
                        constraint,
                        not_valid: false,
                    } => TableChange::AddConstraint(table_constraint(constraint)?),
                    AlterTableOperation::DropConstraint {
                        name,
                        if_exists: false,
                        ..
                    } => TableChange::DropConstraint(Some(canon(name))),
                    AlterTableOperation::DropPrimaryKey { .. } => TableChange::DropConstraint(None),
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
