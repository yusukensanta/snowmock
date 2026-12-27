//! CREATE, DROP and ALTER for databases, schemas and tables.

use std::collections::BTreeSet;

use snowmock_catalog::{ColumnDef, CreateMode, Identity, TableKind, sequence};
use snowmock_core::{SfError, SfResult, SfType, Value};
use sqlparser::ast::{
    AlterTable, AlterTableOperation, ColumnOption, CommentDef, CreateTable, CreateTableLikeKind,
    CreateTableOptions, DropBehavior, Expr, ForeignKeyConstraint, HiveDistributionStyle, Ident,
    IdentityPropertyFormatKind, IdentityPropertyKind, IdentityPropertyOrder, IndexColumn,
    ObjectName, ObjectType, Query, RenameTableNameKind, SchemaName, SelectItem, SetExpr, SqlOption,
    Statement, TableConstraint, UnaryOperator, WrappedCollection,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::key_options::{Kind, Written};
use crate::names::{ObjName, canon, obj_name};
use crate::print::sql_text;
use crate::select::literal;
use crate::types::sf_type;
use crate::{
    Compiled, DropKind, NewConstraint, NewKey, SqlQuery, TableChange, TableOptions, not_supported,
};

/// `COPY GRANTS` where there is no object to take grants from (recorded
/// 2026-12-26). Snowflake's message for a routine says more (`advice`).
pub(crate) fn no_grants_source(advice: &str) -> SfError {
    SfError::new(
        "002008",
        "55000",
        format!(
            "SQL compilation error:\nInvalid operation COPY GRANTS without specifying source object.{advice}"
        ),
    )
}

/// A `CREATE TABLE` without the `LINEAR` of its `CLUSTER BY`.
pub(crate) fn without_cluster_linear(sql: &str) -> Option<String> {
    let first = after_comments(sql).get(..6)?;
    first
        .eq_ignore_ascii_case("create")
        .then(|| crate::cluster::without_linear(sql))?
}

/// Gives the clustering key of `compiled` its `LINEAR` back, from the text as
/// it was written.
pub(crate) fn keep_cluster_linear(compiled: &mut Compiled, sql: &str) {
    match compiled {
        Compiled::CopyGrants(inner) => keep_cluster_linear(inner, sql),
        Compiled::WithOptions(_, options) => {
            if let Some(key) = &mut options.cluster_by
                && let Some(text) = crate::cluster::written(sql)
            {
                key.text = text;
            }
        }
        _ => {}
    }
}

/// A `CREATE TABLE`, wrapped when it gives settings that are kept.
fn with_options(ct: &CreateTable, sql: &str, compiled: Compiled) -> Compiled {
    let cluster_by = ct.cluster_by.as_ref().and_then(|by| {
        let (WrappedCollection::Parentheses(exprs) | WrappedCollection::NoWrapping(exprs)) = by;
        crate::cluster::key(sql, exprs)
    });
    let options = TableOptions {
        cluster_by,
        retention_days: ct.data_retention_time_in_days,
    };
    if options == TableOptions::default() {
        compiled
    } else {
        Compiled::WithOptions(Box::new(compiled), options)
    }
}

/// Refuses what the parser would not report about the `CLONE` of a
/// `CREATE TABLE`: it drops the clause when no name follows, which would make
/// an empty table, and it has no `AT` and `BEFORE`.
///
/// # Errors
/// `001003` without a name, `SNOWMOCK-0001` for Time Travel.
pub(crate) fn check_clone(sql: &str) -> SfResult<()> {
    let starts_with_create = after_comments(sql)
        .get(..6)
        .is_some_and(|word| word.eq_ignore_ascii_case("create"));
    if !starts_with_create {
        return Ok(());
    }
    // What can't be read is the parser's error.
    let Ok(tokens) = Tokenizer::new(&SnowflakeDialect {}, sql).tokenize() else {
        return Ok(());
    };
    let mut rest = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .peekable();
    let word = |token: &Token, expected: &str| matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(expected));
    // `CREATE [OR REPLACE] [<modifier> ...] TABLE`: words only.
    loop {
        match rest.next() {
            Some(token) if word(token, "TABLE") => break,
            Some(Token::Word(w)) if w.quote_style.is_none() => {}
            _ => return Ok(()),
        }
    }
    while rest
        .peek()
        .is_some_and(|t| ["IF", "NOT", "EXISTS"].iter().any(|w| word(t, w)))
    {
        rest.next();
    }
    // The table's own name, which can be `clone`.
    rest.next();
    // Also `database..name`.
    while rest.next_if(|t| **t == Token::Period).is_some() {
        rest.next_if(|t| **t == Token::Period);
        rest.next();
    }
    let mut depth = 0_usize;
    // Behind a dot, `LIKE` or `POLICY` the word is a name.
    let mut before: Option<&Token> = None;
    loop {
        // A statement without the clause.
        let Some(token) = rest.next() else {
            return Ok(());
        };
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            // The query of `AS` can call a column `clone`.
            _ if depth == 0 && word(token, "AS") => return Ok(()),
            _ if depth == 0
                && word(token, "CLONE")
                && !before.is_some_and(|t| {
                    *t == Token::Period || word(t, "LIKE") || word(t, "POLICY")
                }) =>
            {
                break;
            }
            _ => {}
        }
        before = Some(token);
    }
    if !matches!(rest.next(), Some(Token::Word(_))) {
        return Err(SfError::new(
            "001003",
            "42000",
            "SQL compilation error:\nsyntax error unexpected 'CLONE'.",
        ));
    }
    while rest.peek() == Some(&&Token::Period) {
        rest.next();
        rest.next();
    }
    let travels = rest
        .next()
        .is_some_and(|t| word(t, "AT") || word(t, "BEFORE"))
        && rest.next() == Some(&Token::LParen);
    if travels {
        return Err(SfError::not_supported(
            "CREATE TABLE ... CLONE ... AT | BEFORE",
        ));
    }
    Ok(())
}

/// A `CREATE TABLE`, wrapped when it has `COPY GRANTS`: it needs `OR REPLACE`,
/// `LIKE` or `CLONE`, which name what the grants come from.
fn copying_grants(ct: &CreateTable, compiled: Compiled) -> SfResult<Compiled> {
    if !ct.copy_grants {
        return Ok(compiled);
    }
    if !ct.or_replace && ct.like.is_none() && ct.clone.is_none() {
        return Err(no_grants_source(""));
    }
    Ok(Compiled::CopyGrants(Box::new(compiled)))
}

/// What a `CREATE` does with an object that exists.
///
/// # Errors
/// `001004` for both clauses (recorded 2026-12-26 for a table, a view, a
/// sequence and a stage).
pub(crate) fn mode(or_replace: bool, if_not_exists: bool) -> SfResult<CreateMode> {
    match (or_replace, if_not_exists) {
        (true, true) => Err(SfError::new(
            "001004",
            "0A000",
            "SQL compilation error:\noptions IF NOT EXISTS and OR REPLACE are incompatible.",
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
    // Fails when the table is altered: only the catalog knows whether there is
    // such a function.
    if crate::calls::calls_others(expr) {
        return Ok(());
    }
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
    // A `VARIANT` takes no number, and says so as for any new column
    // (recorded 2026-12-26).
    if col.ty == SfType::Variant && matches!(got, SfType::Number { .. } | SfType::Float) {
        return Err(SfError::new(
            "002262",
            "22000",
            format!(
                "SQL compilation error:\nDefault value data type does not match data type for column {}",
                col.name
            ),
        ));
    }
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
            // Keys of the table are read by `inline_constraints`.
            ColumnOption::NotNull | ColumnOption::PrimaryKey(_) => col.nullable = false,
            ColumnOption::Default(_) if col.default.is_some() || col.identity.is_some() => {
                return Err(two_defaults(&col));
            }
            ColumnOption::Default(expr) => {
                let written = sql_text(expr.clone());
                // Kept as Snowflake writes it, which means the same. A sequence's
                // name stays: its default is made from the sequence.
                let shown = crate::ddl_text::ddl_default(&written);
                // Its brackets can nest a long default deeper than it can be read.
                let kept = written.to_ascii_lowercase().contains("nextval")
                    || crate::limits::parse_expr(&shown).is_err();
                col.default = Some(if kept { written } else { shown });
            }
            ColumnOption::Unique(_) | ColumnOption::ForeignKey(_) => {}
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

fn table_kind(ct: &CreateTable) -> TableKind {
    // `VOLATILE` is another word for it (recorded 2026-12-27).
    if ct.temporary || ct.volatile {
        TableKind::Temporary
    } else if ct.transient {
        TableKind::Transient
    } else {
        TableKind::Permanent
    }
}

/// The clauses of a `CREATE TABLE ... AS` or `... LIKE` that would change the
/// table and that snowmock doesn't model.
fn reject_table_clauses(ct: &CreateTable, form: &str) -> SfResult<()> {
    let clause = if ct.with_row_access_policy.is_some() {
        "ROW ACCESS POLICY"
    } else if ct.with_aggregation_policy.is_some() {
        "AGGREGATION POLICY"
    } else if ct.with_tags.is_some() {
        "TAG"
    } else if ct.columns.is_empty() && !ct.constraints.is_empty() {
        "a table constraint"
    } else if ct.with_storage_lifecycle_policy.is_some() {
        "STORAGE LIFECYCLE POLICY"
    } else if ct.default_ddl_collation.is_some() {
        "DEFAULT_DDL_COLLATION"
    } else if ct.change_tracking.is_some() {
        "CHANGE_TRACKING"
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
/// neither a column nor aliased. In a set operation, a subquery or a CTE such
/// an item is fine: the column gets the name it has there.
fn has_unnamed_item(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.projection.iter().any(
            |item| matches!(item, SelectItem::UnnamedExpr(e) if crate::query::column_ref(e).is_none()),
        ),
        SetExpr::Query(query) => has_unnamed_item(&query.body),
        _ => false,
    }
}

/// `sql` from its first word on, without the comments before it.
fn after_comments(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        let rest = if sql.starts_with("--") || sql.starts_with("//") {
            sql.split_once('\n')
        } else if let Some(comment) = sql.strip_prefix("/*") {
            comment.split_once("*/")
        } else {
            return sql;
        };
        let Some((_, rest)) = rest else { return "" };
        sql = rest;
    }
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

/// The columns of a `CREATE TABLE` with their types, and its keys with the
/// options that are `written` in it.
fn columns_and_keys(
    ct: &CreateTable,
    keys: &Written,
) -> SfResult<(Vec<ColumnDef>, Vec<NewConstraint>)> {
    let mut columns = ct
        .columns
        .iter()
        .map(column)
        .collect::<SfResult<Vec<_>>>()?;
    let mut constraints: Vec<NewConstraint> = Vec::new();
    for (def, column) in ct.columns.iter().zip(&columns) {
        constraints.extend(inline_constraints(def, &column.name, keys)?);
    }
    for constraint in &ct.constraints {
        constraints.push(table_constraint(constraint, keys)?);
    }
    drop_unique_of_primary(&mut constraints);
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
                    column.primary_key |= constraint.options.kept;
                    column.nullable = false;
                }
                NewKey::Unique => column.unique |= constraint.options.kept,
                NewKey::Foreign { .. } => {}
            }
        }
    }
    Ok((columns, constraints))
}

/// Takes out the unique keys over the columns of a primary key of the same
/// statement: Snowflake has only the primary key, also when it doesn't keep
/// that one (recorded 2026-12-26).
fn drop_unique_of_primary(keys: &mut Vec<NewConstraint>) {
    let primary: Vec<Vec<String>> = keys
        .iter()
        .filter(|k| k.kind == NewKey::Primary)
        .map(|k| k.columns.clone())
        .collect();
    keys.retain(|k| k.kind != NewKey::Unique || !primary.contains(&k.columns));
}

/// `CREATE TABLE name [(a, b)] AS <query>`. A column list without types gives
/// names (`names`, see [`without_ctas_names`]); one with types defines the
/// columns, which the query's values are converted to.
fn create_table_as(
    ct: &CreateTable,
    query: &Query,
    sql: &str,
    names: &[String],
    keys: &Written,
) -> SfResult<Compiled> {
    reject_table_clauses(ct, "AS SELECT")?;
    let (definitions, constraints) = columns_and_keys(ct, keys)?;
    let names: Vec<String> = if definitions.is_empty() {
        names.to_vec()
    } else {
        definitions.iter().map(|c| c.name.clone()).collect()
    };
    for (i, name) in names.iter().enumerate() {
        if names[..i].contains(name) {
            return Err(duplicate_column(name));
        }
    }
    // Snowflake wants a name for every column (recorded 2026-12-26).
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
        columns: names,
        definitions,
        constraints,
        comment: table_comment(ct),
        query: SqlQuery::new(query.clone(), sql),
    })
}

/// `002025` / `42S21`: a table can't have two columns of one name.
#[must_use]
pub fn duplicate_column(name: &str) -> SfError {
    SfError::new(
        "002025",
        "42S21",
        format!("SQL compilation error:\nduplicate column name '{name}'"),
    )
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

/// What a foreign key refers to.
fn foreign_key(key: &ForeignKeyConstraint) -> SfResult<NewKey> {
    Ok(NewKey::Foreign {
        table: obj_name(&key.foreign_table, 3)?,
        columns: key.referred_columns.iter().map(canon).collect(),
    })
}

/// A constraint of a table, in `CREATE TABLE` or `ALTER TABLE ... ADD`.
fn table_constraint(constraint: &TableConstraint, keys: &Written) -> SfResult<NewConstraint> {
    let first = |columns: &[IndexColumn]| match columns.first().map(|c| &c.column.expr) {
        Some(Expr::Identifier(id)) => Some(id.clone()),
        _ => None,
    };
    let (name, kind, columns, options) = match constraint {
        TableConstraint::PrimaryKey(key) => {
            let options = keys.of(Kind::Primary, first(&key.columns).as_ref(), 0);
            (
                &key.name,
                NewKey::Primary,
                key_columns(&key.columns)?,
                options,
            )
        }
        TableConstraint::Unique(key) => {
            let options = keys.of(Kind::Unique, first(&key.columns).as_ref(), 0);
            (
                &key.name,
                NewKey::Unique,
                key_columns(&key.columns)?,
                options,
            )
        }
        TableConstraint::ForeignKey(key) => {
            let options = keys.of(Kind::Foreign, key.columns.first(), 0);
            let columns = key.columns.iter().map(canon).collect();
            (&key.name, foreign_key(key)?, columns, options)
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
        columns,
        options,
    })
}

/// The keys that a column's definition gives the table.
fn inline_constraints(
    def: &sqlparser::ast::ColumnDef,
    column: &str,
    keys: &Written,
) -> SfResult<Vec<NewConstraint>> {
    let mut found = Vec::new();
    let mut seen = Vec::new();
    for option in &def.options {
        let (kind, written) = match &option.option {
            ColumnOption::PrimaryKey(_) => (NewKey::Primary, Kind::Primary),
            ColumnOption::Unique(_) => (NewKey::Unique, Kind::Unique),
            ColumnOption::ForeignKey(key) => (foreign_key(key)?, Kind::Foreign),
            _ => continue,
        };
        let before = seen.iter().filter(|kind| **kind == written).count();
        seen.push(written);
        found.push(NewConstraint {
            name: option.name.as_ref().map(canon),
            kind,
            columns: vec![column.to_string()],
            options: keys.of(written, Some(&def.name), before),
        });
    }
    Ok(found)
}

/// The first option of a statement that is written and that snowmock doesn't
/// keep.
fn unkept(of: &str, options: &[(&str, bool)]) -> SfResult<()> {
    match options.iter().find(|(_, written)| *written) {
        Some((option, _)) => Err(SfError::not_supported(format!("{of} with {option}"))),
        None => Ok(()),
    }
}

/// Refuses the options of a `CREATE TABLE` that would be dropped. Every field
/// of the parsed statement is named here, so that one that the parser learns to
/// read can't be dropped unnoticed.
fn reject_dropped_options(ct: &CreateTable) -> SfResult<()> {
    let CreateTable {
        // What the table is made from.
        name: _,
        columns: _,
        constraints: _,
        query: _,
        like: _,
        clone: _,
        // What is kept, or handled where the statement is compiled.
        or_replace: _,
        if_not_exists: _,
        temporary: _,
        transient: _,
        volatile: _,
        global: _,
        comment: _,
        cluster_by: _,
        copy_grants: _,
        data_retention_time_in_days: _,
        // Its `COMMENT`; others are refused below.
        table_options: _,
        hive_distribution,
        hive_formats,
        external,
        dynamic,
        unlogged,
        iceberg,
        snapshot,
        file_format,
        location,
        sqlite_table_options,
        version,
        on_commit,
        on_cluster,
        primary_key,
        order_by,
        partition_by,
        clustered_by,
        inherits,
        partition_of,
        for_values,
        enable_schema_evolution,
        change_tracking,
        max_data_extension_time_in_days,
        default_ddl_collation,
        with_aggregation_policy,
        with_row_access_policy,
        with_storage_lifecycle_policy,
        with_tags,
        external_volume,
        with_connection,
        base_location,
        catalog,
        catalog_sync,
        storage_serialization_policy,
        target_lag,
        warehouse,
        refresh_mode,
        initialize,
        require_user,
        diststyle,
        distkey,
        sortkey,
        backup,
        multiset,
        fallback,
        with_data,
    } = ct;
    unkept(
        "CREATE TABLE",
        &[
            ("EXTERNAL", *external),
            ("DYNAMIC", *dynamic),
            ("UNLOGGED", *unlogged),
            ("ICEBERG", *iceberg),
            ("SNAPSHOT", *snapshot),
            (
                "Hive clauses",
                *hive_distribution != HiveDistributionStyle::NONE || hive_formats.is_some(),
            ),
            ("a file format", file_format.is_some()),
            ("LOCATION", location.is_some()),
            ("SQLite clauses", !sqlite_table_options.options.is_empty()),
            ("AT | BEFORE", version.is_some() && ct.clone.is_none()),
            ("ON COMMIT", on_commit.is_some()),
            ("ON CLUSTER", on_cluster.is_some()),
            ("PRIMARY KEY after the columns", primary_key.is_some()),
            ("ORDER BY", order_by.is_some()),
            ("PARTITION BY", partition_by.is_some()),
            ("CLUSTERED BY", clustered_by.is_some()),
            ("INHERITS", inherits.is_some()),
            (
                "PARTITION OF",
                partition_of.is_some() || for_values.is_some(),
            ),
            // Off is what a table has anyway (recorded 2026-12-27).
            (
                "ENABLE_SCHEMA_EVOLUTION",
                *enable_schema_evolution == Some(true),
            ),
            ("CHANGE_TRACKING", *change_tracking == Some(true)),
            (
                "MAX_DATA_EXTENSION_TIME_IN_DAYS",
                max_data_extension_time_in_days.is_some(),
            ),
            ("DEFAULT_DDL_COLLATION", default_ddl_collation.is_some()),
            ("AGGREGATION POLICY", with_aggregation_policy.is_some()),
            ("ROW ACCESS POLICY", with_row_access_policy.is_some()),
            (
                "STORAGE LIFECYCLE POLICY",
                with_storage_lifecycle_policy.is_some(),
            ),
            ("TAG", with_tags.is_some()),
            ("EXTERNAL_VOLUME", external_volume.is_some()),
            ("CONNECTION", with_connection.is_some()),
            ("BASE_LOCATION", base_location.is_some()),
            ("CATALOG", catalog.is_some()),
            ("CATALOG_SYNC", catalog_sync.is_some()),
            (
                "STORAGE_SERIALIZATION_POLICY",
                storage_serialization_policy.is_some(),
            ),
            ("TARGET_LAG", target_lag.is_some()),
            ("WAREHOUSE", warehouse.is_some()),
            ("REFRESH_MODE", refresh_mode.is_some()),
            ("INITIALIZE", initialize.is_some()),
            ("REQUIRE USER", *require_user),
            (
                "Redshift clauses",
                diststyle.is_some() || distkey.is_some() || sortkey.is_some() || backup.is_some(),
            ),
            ("MULTISET", multiset.is_some() || fallback.is_some()),
            ("WITH DATA", with_data.is_some()),
        ],
    )
}

fn create_table(
    ct: &CreateTable,
    sql: &str,
    names: &[String],
    keys: &Written,
) -> SfResult<Compiled> {
    reject_dropped_options(ct)?;
    if let Some(source) = &ct.clone {
        return create_table_clone(ct, source);
    }
    if let Some(query) = &ct.query {
        if ct.like.is_some() {
            return Err(SfError::not_supported(
                "CREATE TABLE ... LIKE ... AS SELECT",
            ));
        }
        return create_table_as(ct, query, sql, names, keys);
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
    let (columns, constraints) = columns_and_keys(ct, keys)?;
    Ok(Compiled::CreateTable {
        name: obj_name(&ct.name, 3)?,
        mode: mode(ct.or_replace, ct.if_not_exists)?,
        kind: table_kind(ct),
        columns,
        constraints,
        comment: table_comment(ct),
    })
}

/// `CREATE TABLE name CLONE source`. Besides its mode and kind it can give a
/// comment and a retention time.
fn create_table_clone(ct: &CreateTable, source: &ObjectName) -> SfResult<Compiled> {
    // `AT` or `BEFORE` behind another clause, where [`check_clone`] doesn't look.
    let clause = if ct.version.is_some() {
        "AT | BEFORE"
    } else if ct.query.is_some() {
        "AS SELECT"
    } else if ct.like.is_some() {
        "LIKE"
    } else if !ct.columns.is_empty() {
        "columns"
    } else if ct.cluster_by.is_some() {
        "CLUSTER BY"
    } else {
        reject_table_clauses(ct, "CLONE")?;
        return Ok(Compiled::CreateTableClone {
            name: obj_name(&ct.name, 3)?,
            mode: mode(ct.or_replace, ct.if_not_exists)?,
            kind: table_kind(ct),
            comment: table_comment(ct),
            source: obj_name(source, 3)?,
        });
    };
    Err(SfError::not_supported(format!(
        "CREATE TABLE ... CLONE with {clause}"
    )))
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

/// Refuses `RESTRICT`: a drop here is as with `CASCADE`, which is the default.
fn reject_restrict(behavior: Option<DropBehavior>) -> SfResult<()> {
    unkept(
        "ALTER TABLE ... DROP",
        &[("RESTRICT", behavior == Some(DropBehavior::Restrict))],
    )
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

/// `ALTER TABLE` with one action, which can name several columns.
fn alter_table(alter: &AlterTable, written: &Written) -> SfResult<Compiled> {
    let AlterTable {
        name: _,
        if_exists: _,
        operations: _,
        end_token: _,
        only,
        location,
        on_cluster,
        table_type,
    } = alter;
    // Those types are objects of their own here, not tables.
    unkept(
        "ALTER TABLE",
        &[
            ("ONLY", *only),
            ("LOCATION", location.is_some()),
            ("ON CLUSTER", on_cluster.is_some()),
            (
                "the type ICEBERG, DYNAMIC or EXTERNAL",
                table_type.is_some(),
            ),
        ],
    )?;
    let mut changes = Vec::new();
    let mut dropped = BTreeSet::new();
    for op in &alter.operations {
        changes.push(match op {
            AlterTableOperation::DropColumn {
                column_names,
                if_exists,
                drop_behavior,
                has_column_keyword: _,
            } => {
                reject_restrict(*drop_behavior)?;
                for (i, name) in column_names.iter().enumerate() {
                    // A column that is named twice is dropped once, and each
                    // name has its own `IF EXISTS` (recorded).
                    let column = canon(name);
                    if dropped.insert(column.clone()) {
                        let own = written.optional.contains(&name.span.start);
                        changes.push(TableChange::DropColumns {
                            names: vec![column],
                            if_exists: own || i == 0 && *if_exists,
                        });
                    }
                }
                continue;
            }
            AlterTableOperation::AddColumn {
                column_def,
                if_not_exists,
                column_keyword: _,
                column_position,
            } => {
                unkept(
                    "ALTER TABLE ... ADD COLUMN",
                    &[("FIRST or AFTER", column_position.is_some())],
                )?;
                let column = added_column(column_def)?;
                let mut keys = inline_constraints(column_def, &column.name, written)?;
                drop_unique_of_primary(&mut keys);
                TableChange::AddColumn {
                    column,
                    keys,
                    if_not_exists: *if_not_exists,
                }
            }
            AlterTableOperation::AddConstraint {
                constraint,
                not_valid: false,
            } => TableChange::AddConstraint(table_constraint(constraint, written)?),
            AlterTableOperation::DropConstraint {
                name,
                if_exists: false,
                drop_behavior,
            } => {
                reject_restrict(*drop_behavior)?;
                TableChange::DropConstraint(Some(canon(name)))
            }
            AlterTableOperation::DropPrimaryKey { drop_behavior } => {
                reject_restrict(*drop_behavior)?;
                TableChange::DropConstraint(None)
            }
            AlterTableOperation::RenameTable { table_name } => {
                let (RenameTableNameKind::To(n) | RenameTableNameKind::As(n)) = table_name;
                TableChange::RenameTo(obj_name(n, 3)?)
            }
            AlterTableOperation::DropClusteringKey => TableChange::DropClusteringKey,
            AlterTableOperation::SuspendRecluster => TableChange::Recluster { suspend: true },
            AlterTableOperation::ResumeRecluster => TableChange::Recluster { suspend: false },
            other => {
                return Err(SfError::not_supported(format!("ALTER TABLE ... {other}")));
            }
        });
    }
    // Only lists of columns come in several changes (`alter_actions.rs`).
    let listed = |c: &TableChange| {
        matches!(
            c,
            TableChange::AddColumn { .. } | TableChange::DropColumns { .. }
        )
    };
    if changes.len() > 1 && !changes.iter().all(listed) {
        return Err(SfError::new(
            "001003",
            "42000",
            "SQL compilation error:\nsyntax error unexpected ','.",
        ));
    }
    Ok(Compiled::AlterTable {
        name: obj_name(&alter.name, 3)?,
        if_exists: alter.if_exists,
        changes,
    })
}

/// Compiles the DDL statements snowmock supports, or returns `None` for others.
/// `sql` is the statement's text, which names the computed columns of a query,
/// and `ctas_names` the column names that [`without_ctas_names`] took from it.
pub(crate) fn compile(
    stmt: &Statement,
    sql: &str,
    ctas_names: &[String],
    keys: &Written,
) -> Option<SfResult<Compiled>> {
    Some(match stmt {
        Statement::CreateDatabase {
            db_name,
            if_not_exists,
            or_replace,
            transient,
            clone,
            comment,
            data_retention_time_in_days,
            location,
            managed_location,
            max_data_extension_time_in_days,
            external_volume,
            catalog,
            replace_invalid_characters,
            default_ddl_collation,
            storage_serialization_policy,
            default_charset,
            default_collation,
            catalog_sync,
            catalog_sync_namespace_mode,
            catalog_sync_namespace_flatten_delimiter,
            with_tags,
            with_contacts,
        } => {
            if clone.is_some() {
                return Some(Err(SfError::not_supported("CREATE DATABASE ... CLONE")));
            }
            let dropped = unkept(
                "CREATE DATABASE",
                &[
                    // One day is what every database has here.
                    (
                        "DATA_RETENTION_TIME_IN_DAYS",
                        data_retention_time_in_days.is_some_and(|days| days != 1),
                    ),
                    ("LOCATION", location.is_some() || managed_location.is_some()),
                    (
                        "MAX_DATA_EXTENSION_TIME_IN_DAYS",
                        max_data_extension_time_in_days.is_some(),
                    ),
                    ("EXTERNAL_VOLUME", external_volume.is_some()),
                    ("CATALOG", catalog.is_some()),
                    (
                        "REPLACE_INVALID_CHARACTERS",
                        replace_invalid_characters.is_some(),
                    ),
                    ("DEFAULT_DDL_COLLATION", default_ddl_collation.is_some()),
                    (
                        "STORAGE_SERIALIZATION_POLICY",
                        storage_serialization_policy.is_some(),
                    ),
                    (
                        "a default character set or collation",
                        default_charset.is_some() || default_collation.is_some(),
                    ),
                    (
                        "CATALOG_SYNC",
                        catalog_sync.is_some()
                            || catalog_sync_namespace_mode.is_some()
                            || catalog_sync_namespace_flatten_delimiter.is_some(),
                    ),
                    ("TAG", with_tags.is_some()),
                    ("CONTACT", with_contacts.is_some()),
                ],
            );
            dropped
                .and(mode(*or_replace, *if_not_exists))
                .and_then(|mode| {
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
            with,
            options,
            default_collate_spec,
            clone,
        } => unkept(
            "CREATE SCHEMA",
            &[
                ("WITH", with.is_some()),
                ("OPTIONS", options.is_some()),
                ("DEFAULT COLLATE", default_collate_spec.is_some()),
                // Read before the parser (`clone.rs`).
                ("CLONE", clone.is_some()),
            ],
        )
        .and_then(|()| mode(*or_replace, *if_not_exists))
        .and_then(|mode| {
            Ok(Compiled::CreateSchema {
                name: self::schema_name(schema_name)?,
                mode,
                transient: false,
                comment: None,
            })
        }),
        Statement::CreateTable(ct) => create_table(ct, sql, ctas_names, keys)
            .map(|compiled| with_options(ct, sql, compiled))
            .and_then(|compiled| copying_grants(ct, compiled)),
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
        Statement::AlterTable(alter) => alter_table(alter, keys),
        _ => return None,
    })
}
