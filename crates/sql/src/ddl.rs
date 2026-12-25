//! CREATE, DROP and ALTER for databases, schemas and tables.

use snowmock_catalog::{ColumnDef, CreateMode, TableKind};
use snowmock_core::{SfError, SfResult, SfType, Value};
use sqlparser::ast::{
    AlterTableOperation, ColumnOption, CommentDef, CreateTable, CreateTableLikeKind,
    CreateTableOptions, Expr, Ident, ObjectName, ObjectType, Query, RenameTableNameKind,
    SchemaName, SelectItem, SetExpr, SqlOption, Statement, TableConstraint, UnaryOperator,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::names::{ObjName, canon, obj_name};
use crate::print::sql_text;
use crate::select::literal;
use crate::types::sf_type;
use crate::{Compiled, DropKind, SqlQuery, TableChange, not_supported};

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
            other => {
                return Err(SfError::not_supported(format!("column option '{other}'")));
            }
        }
    }
    Ok(col)
}

fn table_kind(ct: &CreateTable) -> TableKind {
    if ct.temporary {
        TableKind::Temporary
    } else if ct.transient {
        TableKind::Transient
    } else {
        TableKind::Permanent
    }
}

/// The clauses of a `CREATE TABLE ... AS` or `... LIKE` that would change the
/// table and that snowmock doesn't model. `COPY GRANTS` is accepted: there
/// are no grants to copy.
fn reject_table_clauses(ct: &CreateTable, form: &str) -> SfResult<()> {
    let clause = if ct.cluster_by.is_some() {
        "CLUSTER BY"
    } else if ct.with_row_access_policy.is_some() {
        "ROW ACCESS POLICY"
    } else if ct.with_aggregation_policy.is_some() {
        "AGGREGATION POLICY"
    } else if ct.with_tags.is_some() {
        "TAG"
    } else if !ct.constraints.is_empty() {
        "a table constraint"
    } else if ct.with_storage_lifecycle_policy.is_some() {
        "STORAGE LIFECYCLE POLICY"
    } else if ct.default_ddl_collation.is_some() {
        "DEFAULT_DDL_COLLATION"
    } else if ct.change_tracking.is_some() {
        "CHANGE_TRACKING"
    } else if ct.data_retention_time_in_days.is_some() {
        "DATA_RETENTION_TIME_IN_DAYS"
    } else if ct.max_data_extension_time_in_days.is_some() {
        "MAX_DATA_EXTENSION_TIME_IN_DAYS"
    } else if ct.enable_schema_evolution.is_some() {
        "ENABLE_SCHEMA_EVOLUTION"
    } else if ct.volatile {
        "VOLATILE"
    } else if has_other_options(ct) {
        "table options other than COMMENT"
    } else {
        return Ok(());
    };
    Err(SfError::not_supported(format!(
        "CREATE TABLE ... {form} with {clause}"
    )))
}

/// Whether the table has an option that is not its `COMMENT`.
fn has_other_options(ct: &CreateTable) -> bool {
    match &ct.table_options {
        CreateTableOptions::None => false,
        CreateTableOptions::Plain(options) | CreateTableOptions::With(options) => options
            .iter()
            .any(|option| !matches!(option, SqlOption::Comment(_))),
        CreateTableOptions::Options(_) | CreateTableOptions::TableProperties(_) => true,
    }
}

/// Whether the SELECT list that names a query's columns has an item that is
/// neither a column nor aliased.
fn has_unnamed_item(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.projection.iter().any(
            |item| matches!(item, SelectItem::UnnamedExpr(e) if crate::query::column_ref(e).is_none()),
        ),
        SetExpr::Query(query) => has_unnamed_item(&query.body),
        SetExpr::SetOperation { left, .. } => has_unnamed_item(left),
        _ => false,
    }
}

/// The `COMMENT = '...'` of a `CREATE TABLE ... AS` or `... LIKE`, which the
/// parser keeps among the table's options.
fn table_comment(ct: &CreateTable) -> Option<String> {
    let (CreateTableOptions::Plain(options) | CreateTableOptions::With(options)) =
        &ct.table_options
    else {
        return ct.comment.as_ref().map(comment_text);
    };
    let comment = options.iter().find_map(|option| match option {
        SqlOption::Comment(comment) => Some(comment_text(comment)),
        _ => None,
    });
    comment.or_else(|| ct.comment.as_ref().map(comment_text))
}

/// A `CREATE TABLE name (a, b) ... AS <query>` without its list of names, and
/// the names, canonical. The parser reads a column only with a type, so the
/// list is cut out before it parses. Blanks take its place in the text as it
/// was written, so that every other part of the statement stays what and
/// where it was. `None` for any other statement.
///
/// The list is the parenthesis right after the table's name, and nothing
/// else: one further on belongs to a clause or to the query.
pub(crate) fn without_ctas_names(sql: &str) -> Option<(String, Vec<String>)> {
    let starts_with_create = sql
        .trim_start()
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
    let word = |token: &Token, expected: &str| matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(expected));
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
    let open = rest.next()?;
    if open.token != Token::LParen {
        return None;
    }
    // Names and commas in turn, nothing else.
    let mut names = Vec::new();
    let mut expect_name = true;
    let close = loop {
        let token = rest.next()?;
        match &token.token {
            Token::Word(w) if expect_name => {
                names.push(canon(&match w.quote_style {
                    Some(quote) => Ident::with_quote(quote, w.value.clone()),
                    None => Ident::new(w.value.clone()),
                }));
                expect_name = false;
            }
            Token::Comma if !expect_name => expect_name = true,
            Token::RParen if !expect_name => break token,
            _ => return None,
        }
    };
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
    let from = crate::generic::offset(sql, open.span.start);
    let to = crate::generic::offset(sql, close.span.end);
    let list = sql.get(from..to)?;
    // One blank for each character, and every line break kept: lines and
    // columns after the list are those of the statement.
    let blanks: String = list
        .chars()
        .map(|c| if c == '\n' { '\n' } else { ' ' })
        .collect();
    Some((format!("{}{blanks}{}", &sql[..from], &sql[to..]), names))
}

/// `CREATE TABLE name [(a, b)] AS <query>`. The column list may only rename
/// (`names`, see [`without_ctas_names`]): a list with types would convert the
/// query's columns.
fn create_table_as(
    ct: &CreateTable,
    query: &Query,
    sql: &str,
    names: &[String],
) -> SfResult<Compiled> {
    reject_table_clauses(ct, "AS SELECT")?;
    if !ct.columns.is_empty() {
        return Err(SfError::not_supported(
            "CREATE TABLE ... AS SELECT with column types or options",
        ));
    }
    for (i, name) in names.iter().enumerate() {
        if names[..i].contains(name) {
            return Err(duplicate_column(name));
        }
    }
    // Snowflake wants a name it can use as written for every column (the
    // code and the message are not recorded).
    if names.is_empty() && has_unnamed_item(&query.body) {
        return Err(SfError::new(
            "002022",
            "42601",
            "SQL compilation error:\nMissing column specification",
        ));
    }
    crate::select::reject_sign_stacks(query)?;
    Ok(Compiled::CreateTableAs {
        name: obj_name(&ct.name, 3)?,
        mode: mode(ct.or_replace, ct.if_not_exists)?,
        kind: table_kind(ct),
        columns: names.to_vec(),
        comment: table_comment(ct),
        query: SqlQuery::new(query.clone(), sql),
    })
}

/// `002025` / `42S21`: a table can't have two columns of one name.
pub(crate) fn duplicate_column(name: &str) -> SfError {
    SfError::new(
        "002025",
        "42S21",
        format!("SQL compilation error:\nduplicate column name '{name}'"),
    )
}

fn create_table(ct: &CreateTable, sql: &str, names: &[String]) -> SfResult<Compiled> {
    if ct.clone.is_some() {
        return Err(SfError::not_supported("CREATE TABLE ... CLONE"));
    }
    if let Some(query) = &ct.query {
        if ct.like.is_some() {
            return Err(SfError::not_supported(
                "CREATE TABLE ... LIKE ... AS SELECT",
            ));
        }
        return create_table_as(ct, query, sql, names);
    }
    if let Some(like) = &ct.like {
        let CreateTableLikeKind::Plain(like) = like else {
            return Err(SfError::not_supported("CREATE TABLE name (LIKE ...)"));
        };
        if like.defaults.is_some() {
            return Err(SfError::not_supported(
                "CREATE TABLE ... LIKE ... INCLUDING | EXCLUDING DEFAULTS",
            ));
        }
        if !ct.columns.is_empty() {
            return Err(SfError::not_supported("CREATE TABLE ... LIKE with columns"));
        }
        reject_table_clauses(ct, "LIKE")?;
        return Ok(Compiled::CreateTableLike {
            name: obj_name(&ct.name, 3)?,
            mode: mode(ct.or_replace, ct.if_not_exists)?,
            kind: table_kind(ct),
            comment: table_comment(ct),
            source: obj_name(&like.name, 3)?,
        });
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
    Ok(Compiled::CreateTable {
        name: obj_name(&ct.name, 3)?,
        mode: mode(ct.or_replace, ct.if_not_exists)?,
        kind: table_kind(ct),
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
/// `sql` is the statement's text, which names the computed columns of a query,
/// and `ctas_names` the column names that [`without_ctas_names`] took from it.
pub(crate) fn compile(
    stmt: &Statement,
    sql: &str,
    ctas_names: &[String],
) -> Option<SfResult<Compiled>> {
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
        Statement::CreateTable(ct) => create_table(ct, sql, ctas_names),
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
                        let column = column(column_def)?;
                        for opt in &column_def.options {
                            if let ColumnOption::Default(expr) = &opt.option {
                                check_added_default(&column, expr)?;
                            }
                        }
                        TableChange::AddColumn {
                            column,
                            if_not_exists: *if_not_exists,
                        }
                    }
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
