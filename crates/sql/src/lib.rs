//! SQL compilation: Snowflake SQL text to something snowmock can run.
//!
//! [`compile`] parses one statement with the Snowflake dialect and returns a
//! [`Compiled`] statement with canonical names (unquoted identifiers
//! upper-cased). Name resolution against the session context and the catalog
//! happens in the service, so this crate stays pure: no I/O, no state.
//!
//! Supported so far:
//! - engine-free `SELECT` (literals and context functions, no `FROM`)
//! - `CREATE` / `DROP` for databases, schemas and tables; `ALTER TABLE` add/drop
//!   column and rename
//! - `USE`, `SHOW DATABASES | SCHEMAS | TABLES`, `DESCRIBE TABLE`
//!
//! Anything else is reported as not supported, with a Snowflake-style error.

mod ddl;
pub mod names;
mod select;
mod show;
mod types;

use snowmock_catalog::show::ShowFilter;
use snowmock_catalog::{ColumnDef, CreateMode, TableKind};
use snowmock_core::{SfError, SfResult, Value};
use sqlparser::ast::Statement;
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

pub use names::ObjName;

/// A context function: its value comes from the session, not the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextFunction {
    /// `CURRENT_VERSION()`
    Version,
    /// `CURRENT_ACCOUNT()`
    Account,
    /// `CURRENT_USER()`
    User,
    /// `CURRENT_ROLE()`
    Role,
    /// `CURRENT_WAREHOUSE()`
    Warehouse,
    /// `CURRENT_DATABASE()`
    Database,
    /// `CURRENT_SCHEMA()`
    Schema,
    /// `CURRENT_SESSION()`
    Session,
}

impl ContextFunction {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_uppercase().as_str() {
            "CURRENT_VERSION" => Self::Version,
            "CURRENT_ACCOUNT" => Self::Account,
            "CURRENT_USER" => Self::User,
            "CURRENT_ROLE" => Self::Role,
            "CURRENT_WAREHOUSE" => Self::Warehouse,
            "CURRENT_DATABASE" => Self::Database,
            "CURRENT_SCHEMA" => Self::Schema,
            "CURRENT_SESSION" => Self::Session,
            _ => return None,
        })
    }
}

/// An expression that needs no table data.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstExpr {
    /// A literal value.
    Literal(Value),
    /// A value from the session context.
    Context(ContextFunction),
}

/// One item of a constant `SELECT`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConstItem {
    /// Column name as the client will see it.
    pub name: String,
    /// What to compute.
    pub expr: ConstExpr,
}

/// The kind of object a `DROP` removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropKind {
    /// `DROP DATABASE`
    Database,
    /// `DROP SCHEMA`
    Schema,
    /// `DROP TABLE`
    Table,
}

/// One change in an `ALTER TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableChange {
    /// `ADD [COLUMN] [IF NOT EXISTS] <col>`
    AddColumn {
        /// The new column.
        column: ColumnDef,
        /// Skip silently if the column exists.
        if_not_exists: bool,
    },
    /// `DROP [COLUMN] [IF EXISTS] <cols>`
    DropColumns {
        /// Columns to drop.
        names: Vec<String>,
        /// Skip silently if a column is missing.
        if_exists: bool,
    },
    /// `RENAME TO <name>`
    RenameTo(ObjName),
}

/// What a `USE` statement switches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UseTarget {
    /// `USE [DATABASE] db`
    Database(ObjName),
    /// `USE SCHEMA [db.]s` or `USE db.s`
    Schema(ObjName),
    /// `USE WAREHOUSE wh`
    Warehouse(ObjName),
    /// `USE ROLE r`
    Role(ObjName),
}

/// Where a SHOW command looks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShowScope {
    /// No `IN` clause: the current database if any, else the account.
    Default,
    /// `IN ACCOUNT`
    Account,
    /// `IN DATABASE` (the current one)
    CurrentDatabase,
    /// `IN DATABASE db`
    Database(ObjName),
    /// `IN SCHEMA` (the current one)
    CurrentSchema,
    /// `IN SCHEMA [db.]s` or `IN [db.]s`
    Schema(ObjName),
}

/// A compiled statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Compiled {
    /// `SELECT <constants>` with no `FROM`: one row, computed without an engine.
    ConstSelect(Vec<ConstItem>),
    /// `CREATE [OR REPLACE] [TRANSIENT] DATABASE [IF NOT EXISTS] name [COMMENT = '...']`
    CreateDatabase {
        /// Database name (one part).
        name: ObjName,
        /// What to do if it exists.
        mode: CreateMode,
        /// `TRANSIENT`.
        transient: bool,
        /// Comment.
        comment: Option<String>,
    },
    /// `CREATE [OR REPLACE] SCHEMA [IF NOT EXISTS] [db.]name`
    CreateSchema {
        /// Schema name (one or two parts).
        name: ObjName,
        /// What to do if it exists.
        mode: CreateMode,
    },
    /// `CREATE [OR REPLACE] [TRANSIENT | TEMPORARY] TABLE [IF NOT EXISTS] name (cols)`
    CreateTable {
        /// Table name (one to three parts).
        name: ObjName,
        /// What to do if it exists.
        mode: CreateMode,
        /// Permanent, transient or temporary.
        kind: TableKind,
        /// Column definitions.
        columns: Vec<ColumnDef>,
        /// Comment.
        comment: Option<String>,
    },
    /// `DROP { DATABASE | SCHEMA | TABLE } [IF EXISTS] name`
    Drop {
        /// What to drop.
        kind: DropKind,
        /// Object name.
        name: ObjName,
        /// Skip silently if missing.
        if_exists: bool,
    },
    /// `ALTER TABLE [IF EXISTS] name <changes>`
    AlterTable {
        /// Table name.
        name: ObjName,
        /// Skip silently if missing.
        if_exists: bool,
        /// Changes, applied in order.
        changes: Vec<TableChange>,
    },
    /// `USE ...`
    Use(UseTarget),
    /// `SHOW DATABASES`
    ShowDatabases(ShowFilter),
    /// `SHOW SCHEMAS`
    ShowSchemas {
        /// Where to look.
        scope: ShowScope,
        /// LIKE / STARTS WITH / LIMIT.
        filter: ShowFilter,
    },
    /// `SHOW TABLES`
    ShowTables {
        /// Where to look.
        scope: ShowScope,
        /// LIKE / STARTS WITH / LIMIT.
        filter: ShowFilter,
    },
    /// `DESCRIBE TABLE name`
    DescribeTable(ObjName),
}

/// Compiles one SQL statement.
///
/// # Errors
/// - `001003` / `42000` when the text does not parse.
/// - `SNOWMOCK-0001` / `0A000` for valid SQL that snowmock cannot run yet.
pub fn compile(sql: &str) -> SfResult<Compiled> {
    let mut statements = Parser::parse_sql(&SnowflakeDialect {}, sql).map_err(|e| {
        SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\nsyntax error: {e}"),
        )
    })?;
    if statements.len() != 1 {
        return Err(SfError::new(
            "000008",
            "0A000",
            format!(
                "Actual statement count {} did not match the desired statement count 1.",
                statements.len()
            ),
        ));
    }
    let stmt = statements.remove(0);
    if let Statement::Query(query) = &stmt {
        return select::compile_query(query);
    }
    ddl::compile(&stmt)
        .or_else(|| show::compile(&stmt))
        .unwrap_or_else(|| Err(not_supported(&stmt)))
}

pub(crate) fn not_supported(stmt: &impl std::fmt::Display) -> SfError {
    let text = stmt.to_string();
    let head: String = text
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    SfError::not_supported(format!("statement '{head} …'"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use snowmock_catalog::show::ShowFilter;

    fn items(sql: &str) -> Vec<ConstItem> {
        match compile(sql) {
            Ok(Compiled::ConstSelect(items)) => items,
            Ok(other) => panic!("{sql}: not a constant select: {other:?}"),
            Err(e) => panic!("{sql}: {e}"),
        }
    }

    #[test]
    fn select_one() {
        let it = items("select 1");
        assert_eq!(it.len(), 1);
        assert_eq!(it[0].name, "1");
        assert_eq!(
            it[0].expr,
            ConstExpr::Literal(Value::Number {
                unscaled: 1,
                scale: 0
            })
        );
    }

    #[test]
    fn column_names_follow_snowflake_rules() {
        let names: Vec<String> =
            items("select 1 as one, 2 as \"Two\", 'abc', current_version(), CURRENT_ROLE()")
                .into_iter()
                .map(|i| i.name)
                .collect();
        assert_eq!(
            names,
            ["ONE", "Two", "'ABC'", "CURRENT_VERSION()", "CURRENT_ROLE()"]
        );
    }

    #[test]
    fn literals_keep_exact_values() {
        let it = items("select 12.50, -0.005, 1e3, true, null, 'x'");
        let exprs: Vec<ConstExpr> = it.into_iter().map(|i| i.expr).collect();
        assert_eq!(
            exprs,
            [
                ConstExpr::Literal(Value::Number {
                    unscaled: 1250,
                    scale: 2
                }),
                ConstExpr::Literal(Value::Number {
                    unscaled: -5,
                    scale: 3
                }),
                ConstExpr::Literal(Value::Float(1000.0)),
                ConstExpr::Literal(Value::Boolean(true)),
                ConstExpr::Literal(Value::Null),
                ConstExpr::Literal(Value::Text("x".into())),
            ]
        );
    }

    #[test]
    fn context_functions_with_and_without_parentheses() {
        let it = items("select current_user(), current_database()");
        assert_eq!(it[0].expr, ConstExpr::Context(ContextFunction::User));
        assert_eq!(it[1].expr, ConstExpr::Context(ContextFunction::Database));
    }

    fn compiled(sql: &str) -> Compiled {
        compile(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn name(parts: &[&str]) -> ObjName {
        ObjName(parts.iter().map(|p| (*p).to_string()).collect())
    }

    #[test]
    fn create_database_variants() {
        assert_eq!(
            compiled("create or replace transient database analytics comment = 'x'"),
            Compiled::CreateDatabase {
                name: name(&["ANALYTICS"]),
                mode: CreateMode::Replace,
                transient: true,
                comment: Some("x".into()),
            }
        );
        assert_eq!(
            compiled("create database if not exists \"MixedCase\""),
            Compiled::CreateDatabase {
                name: name(&["MixedCase"]),
                mode: CreateMode::IfNotExists,
                transient: false,
                comment: None,
            }
        );
        assert_eq!(
            compile("create or replace database if not exists d")
                .unwrap_err()
                .code,
            "001003"
        );
    }

    #[test]
    fn create_table_with_types_and_constraints() {
        let Compiled::CreateTable {
            name: n,
            kind,
            columns,
            ..
        } = compiled(
            "create transient table db.raw.orders (id int primary key, note varchar(30) default 'n/a' comment 'free', amount number(10,2) not null, tags variant, unique (note))",
        )
        else {
            panic!("not a create table")
        };
        assert_eq!(n, name(&["DB", "RAW", "ORDERS"]));
        assert_eq!(kind, TableKind::Transient);
        let described: Vec<(String, String, bool, bool, bool)> = columns
            .iter()
            .map(|c| {
                (
                    c.name.clone(),
                    c.ty.to_string(),
                    c.nullable,
                    c.primary_key,
                    c.unique,
                )
            })
            .collect();
        assert_eq!(
            described,
            [
                ("ID".into(), "NUMBER(38,0)".into(), false, true, false),
                ("NOTE".into(), "VARCHAR(30)".into(), true, false, true),
                ("AMOUNT".into(), "NUMBER(10,2)".into(), false, false, false),
                ("TAGS".into(), "VARIANT".into(), true, false, false),
            ]
        );
        assert_eq!(columns[1].default.as_deref(), Some("'n/a'"));
        assert_eq!(columns[1].comment.as_deref(), Some("free"));
    }

    #[test]
    fn drop_alter_use_show_describe() {
        assert_eq!(
            compiled("drop table if exists raw.orders"),
            Compiled::Drop {
                kind: DropKind::Table,
                name: name(&["RAW", "ORDERS"]),
                if_exists: true
            }
        );
        assert_eq!(
            compiled("alter table orders add column status string"),
            Compiled::AlterTable {
                name: name(&["ORDERS"]),
                if_exists: false,
                changes: vec![TableChange::AddColumn {
                    column: ColumnDef::new("STATUS", snowmock_core::SfType::TEXT),
                    if_not_exists: false,
                }],
            }
        );
        assert_eq!(
            compiled("alter table orders rename to orders_v2"),
            Compiled::AlterTable {
                name: name(&["ORDERS"]),
                if_exists: false,
                changes: vec![TableChange::RenameTo(name(&["ORDERS_V2"]))],
            }
        );
        assert_eq!(
            compiled("use analytics"),
            Compiled::Use(UseTarget::Database(name(&["ANALYTICS"])))
        );
        assert_eq!(
            compiled("use schema analytics.raw"),
            Compiled::Use(UseTarget::Schema(name(&["ANALYTICS", "RAW"])))
        );
        assert_eq!(
            compiled("use role sysadmin"),
            Compiled::Use(UseTarget::Role(name(&["SYSADMIN"])))
        );
        assert_eq!(
            compiled("show databases like '%prod%' starts with 'P' limit 5"),
            Compiled::ShowDatabases(ShowFilter {
                like: Some("%prod%".into()),
                starts_with: Some("P".into()),
                limit: Some(5),
            })
        );
        assert_eq!(
            compiled("show schemas in database analytics"),
            Compiled::ShowSchemas {
                scope: ShowScope::Database(name(&["ANALYTICS"])),
                filter: ShowFilter::default()
            }
        );
        assert_eq!(
            compiled("show tables in schema analytics.raw"),
            Compiled::ShowTables {
                scope: ShowScope::Schema(name(&["ANALYTICS", "RAW"])),
                filter: ShowFilter::default()
            }
        );
        assert_eq!(
            compiled("desc table orders"),
            Compiled::DescribeTable(name(&["ORDERS"]))
        );
        assert_eq!(
            compiled("describe table a.b.c"),
            Compiled::DescribeTable(name(&["A", "B", "C"]))
        );
    }

    #[test]
    fn unsupported_variants_say_so() {
        for sql in [
            "show databases history",
            "create table t2 clone t",
            "drop view v",
        ] {
            assert_eq!(compile(sql).unwrap_err().code, "SNOWMOCK-0001", "{sql}");
        }
    }

    #[test]
    fn table_queries_are_not_supported_yet() {
        let err = compile("select * from t").unwrap_err();
        assert_eq!(err.code, "SNOWMOCK-0001");
        assert_eq!(err.sqlstate, "0A000");
    }

    #[test]
    fn syntax_errors_use_snowflake_code() {
        let err = compile("select 1 +").unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("001003", "42000")
        );
    }

    #[test]
    fn multiple_statements_are_rejected() {
        assert_eq!(compile("select 1; select 2").unwrap_err().code, "000008");
    }
}
