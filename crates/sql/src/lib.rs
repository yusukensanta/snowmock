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
//!   column and rename; `CREATE TABLE ... AS SELECT` and `... LIKE`
//! - queries over tables and views, and `INSERT` (`query.rs`, `views.rs`)
//! - `DELETE`, `UPDATE` and `TRUNCATE TABLE` over one table (`dml.rs`)
//! - `USE`, `SHOW DATABASES | SCHEMAS | TABLES`, `DESCRIBE TABLE`
//! - `CREATE` / `ALTER` / `DROP` / `UNDROP` / `DESCRIBE` / `SHOW` for every
//!   generic object type (`generic.rs`, types from `snowmock_catalog::object_types`)
//!
//! - `GRANT`, `REVOKE` and `SHOW GRANTS` (`grant.rs`)
//!
//! Anything else is reported as not supported, with a Snowflake-style error.

mod aggregates;
mod aliases;
mod alter_actions;
mod alter_columns;
mod alter_retention;
mod alter_text;
mod ambiguous;
mod binary_literals;
mod block_body;
mod calls;
mod clauses;
mod clone;
mod cluster;
mod column_names;
pub use column_names::column_written_twice;
mod comment;
mod computed_once;
mod connect_by;
mod ctas_list;
mod cte_names;
mod ctes;
mod ddl;
mod ddl_text;
mod default_value;
mod describe_type;
mod diagnosis;
mod directed_join;
mod distinct_order;
mod dml;
mod dml_errors;
mod double_dot;
mod dual;
mod dynamic;
mod event_table_words;
mod execute_immediate;
mod explain;
mod first_branch;
mod flatten;
mod from_values;
mod functions;
mod generic;
mod getnextval;
pub mod grant;
mod group_keys;
mod identifier_fn;
mod ignored;
mod insert_multi;
mod key_options;
mod lexical;
mod like_any;
mod limits;
mod literal_columns;
mod literals;
mod marked;
mod merge;
mod mview_words;
pub mod names;
mod nth_from;
mod old_routine;
mod one_key;
mod pipe_words;
mod pivot;
mod pivot_values;
mod placeholder;
mod policy_words;
mod positions;
mod print;
mod prior_brackets;
mod qualify;
mod recursive_literals;
mod relation_places;
mod stream_checks;
pub use qualify::name_window_in_qualify;
mod query;
mod recursion_types;
mod redact;
mod resample;
mod results;
mod routine_words;
mod row_counts;
mod sample;
mod schema_options;
pub mod script;
mod select;
mod sequence;
mod session;
mod session_functions;
mod set_cells;
mod show;
mod source;
mod source_names;
pub mod stage;
mod stage_words;
mod staged;
mod staged_source;
mod star;
mod stored;
mod stream;
pub use stream::unsupported_target as unsupported_stream_target;
mod table_query;
mod table_words;
mod tag_words;
mod task;
mod task_words;
mod time_travel;
mod transaction;
mod truth_tests;
mod types;
mod unkept;
mod unnamed;
mod unpivot;
mod using;
mod values_calls;
mod variable;
mod view_words;
mod views;
mod walk;
mod window_frames;

use snowmock_catalog::show::ShowFilter;
use std::collections::BTreeMap;

use snowmock_catalog::object_types::ObjectType;
use snowmock_catalog::{ColumnDef, CreateMode, TableKind};
use snowmock_core::{SfError, SfResult, SfType, Value};
use sqlparser::ast::{SetExpr, Statement};

pub use aggregates::COPIED_SUM;
pub use binary_literals::check_binary_literals;
pub use calls::{
    BLOCK_FUNCTION, CHANGING_BLOCK_FUNCTION, CallValue, Filling, FunctionBody, FunctionCall, PROBE,
    TABLE_FUNCTION, constant_type_of, default_calls, function_body, function_of_block,
    is_query_in_brackets, is_script, with_default_calls,
};
pub use clauses::{redact_kept, redact_kept_list, refused_as_written};
pub use cluster::{ClusterKey, KeyColumn, TableOptions};
pub use computed_once::ONCE;
pub use connect_by::PATH_FUNCTION;
use ctas_list::CtasList;
pub use ddl::duplicate_column;
pub use ddl_text::{ddl_default, quoted_comment, view_head_comment, view_tail};
pub use default_value::EngineExpr;
pub use dynamic::{PivotValues, pivot_columns_error};
pub use execute_immediate::{FileStatement, StatementText, execute_immediate, file_statements};
pub use first_branch::{BranchColumn, FIRST_BRANCH, set_operation_queries, wrap_first_branches};
pub use functions::{
    CALL, ITEM, LIKE_ESCAPE, LIKE_PATTERN, NO_WINDOW, UNKNOWN, UNPIVOT, WINDOW, WINDOW_ONLY,
    is_function, unknown_function,
};
pub use generic::{ObjectAlter, returns_not_null, routine_reference, unwritten_routine_clause};
pub use getnextval::PER_ROW;
pub use group_keys::{NAMED_KEY, group_by_error, has_group_by_error};
pub use identifier_fn::{Given, Named, resolve_identifiers};
pub use insert_multi::{IntoRows, MultiInsert, MultiInto, MultiRows, SOURCE_ROWS};
pub use key_options::KeyOptions;
pub use limits::{is_large, stack_size};
pub use literal_columns::DIGITS;
pub use marked::mark_arguments;
pub use merge::{ByName, MERGE_VALUE, Merge, MergeClause, MergeStatement, ROW_NUMBER, TARGET};
pub use names::ObjName;
pub use nth_from::FROM_LAST;
pub use old_routine::{UpgradedRoutine, upgraded_routine};
pub use one_key::written_names;
pub use placeholder::Placeholder;
pub use query::{
    BindLiteral, CAST_BINARY_LENGTH, CAST_VARCHAR_LENGTH, COLLATE_FUNCTION, ColumnsOf, Constant,
    LIST_CELL, OWN_CELL, SqlQuery, VariableRef, column_name, engine_expr, is_long_number,
    is_untyped_null, number_in_text, string_constant,
};
pub use recursion_types::{cte_columns, retype_recursion, widen_wildcard_anchor, wildcard_anchor};
pub use redact::{
    is_foreign, redact, redact_encryption, redact_for_log, redact_stored, redact_stored_alert,
    redact_stored_program,
};
pub use relation_places::{RelationPlace, Sampled};
pub use results::{Results, default_with_results};
pub use row_counts::check_row_count_variable;
pub use sequence::{
    NEXTVAL_FUNCTION, Relation, SequenceName, default_reference, engine_expr_with_sequences,
    expr_sequences, nextval_call,
};
pub use session::{SessionChange, SessionValue};
pub use session_functions::{SessionCalls, default_session_calls, default_with_session};
pub use set_cells::{SET_CELL, mark_set_branches};
pub use stage::{changes_rows_of_a_table, first_word};
pub use stream_checks::{
    StreamArgument, StreamCheck, default_stream_checks, default_with_stream_checks, no_stream_name,
    stream_name_not_constant,
};

/// Whether `text` has a `$n`: not one in a string, a quoted name or a comment.
/// A text that can't be read into words has none.
#[must_use]
pub fn writes_a_place(text: &str) -> bool {
    literals::Tokenizer::new(text)
        .tokenize()
        .is_ok_and(|tokens| {
            tokens.iter().any(|token| {
                matches!(token, sqlparser::tokenizer::Token::Placeholder(name)
                if staged::number(name).is_some())
            })
        })
}
pub use staged::{Keys, METADATA as STAGED_METADATA, StagedRead, keys_read};
pub use star::is_own_column;
pub use stored::{
    PolicyClauses, StreamSource, TagClause, TagClauses, TagColumns, TaskClauses, TextAlter,
    altered_text, pipe_body, policy_clauses, stream_mode, stream_source, stream_target,
    tag_clauses, tag_columns, task_clauses,
};
pub use task::TaskAlter;
pub use time_travel::{VersionClause, VersionKey, version_table};
pub use types::sf_type as type_of;
pub use unnamed::{is_hidden_alias, without_hidden};
pub use variable::count_mismatch as variable_count_mismatch;
pub use views::{
    Stars, ViewDefinition, check_view_start, recursive_view_definition, view_comments,
    view_definition, view_query,
};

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
    /// `CURRENT_SECONDARY_ROLES()`
    SecondaryRoles,
    /// `CURRENT_WAREHOUSE()`
    Warehouse,
    /// `CURRENT_DATABASE()`
    Database,
    /// `CURRENT_SCHEMA()`
    Schema,
    /// `CURRENT_SESSION()`
    Session,
    /// `CURRENT_REGION()`
    Region,
    /// `CURRENT_ACCOUNT_NAME()`
    AccountName,
    /// `CURRENT_ORGANIZATION_NAME()`
    OrganizationName,
    /// `CURRENT_CLIENT()`
    Client,
    /// `CURRENT_IP_ADDRESS()`
    IpAddress,
    /// `CURRENT_STATEMENT()`
    Statement,
    /// `CURRENT_TRANSACTION()`
    Transaction,
    /// `LAST_TRANSACTION()`
    LastTransaction,
    /// `CURRENT_AVAILABLE_ROLES()`
    AvailableRoles,
    /// `CURRENT_SCHEMAS()`
    Schemas,
    /// `CURRENT_ROLE_TYPE()`
    RoleType,
    /// `INVOKER_ROLE()`
    InvokerRole,
    /// `SYSTEM$CLIENT_VERSION_INFO()`: what `snowflake.core` asks first.
    ClientVersionInfo,
}

impl ContextFunction {
    /// Only `CURRENT_USER` goes without them (recorded on Snowflake).
    fn may_omit_parentheses(self) -> bool {
        self == Self::User
    }

    /// Whether `name` is one that a version up to v0.21.0 took bare and that
    /// Snowflake doesn't.
    pub(crate) fn needs_parentheses(name: &str) -> bool {
        Self::from_name(name).is_some_and(|f| {
            matches!(
                f,
                Self::Version
                    | Self::Account
                    | Self::Role
                    | Self::SecondaryRoles
                    | Self::Warehouse
                    | Self::Database
                    | Self::Schema
                    | Self::Session
            )
        })
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_uppercase().as_str() {
            "CURRENT_VERSION" => Self::Version,
            "CURRENT_ACCOUNT" => Self::Account,
            "CURRENT_USER" => Self::User,
            "CURRENT_ROLE" => Self::Role,
            "CURRENT_SECONDARY_ROLES" => Self::SecondaryRoles,
            "CURRENT_WAREHOUSE" => Self::Warehouse,
            "CURRENT_DATABASE" => Self::Database,
            "CURRENT_SCHEMA" => Self::Schema,
            "CURRENT_SESSION" => Self::Session,
            "CURRENT_REGION" => Self::Region,
            "CURRENT_ACCOUNT_NAME" => Self::AccountName,
            "CURRENT_ORGANIZATION_NAME" => Self::OrganizationName,
            "CURRENT_CLIENT" => Self::Client,
            "CURRENT_IP_ADDRESS" => Self::IpAddress,
            "CURRENT_STATEMENT" => Self::Statement,
            "CURRENT_TRANSACTION" => Self::Transaction,
            "LAST_TRANSACTION" => Self::LastTransaction,
            "CURRENT_AVAILABLE_ROLES" => Self::AvailableRoles,
            "CURRENT_SCHEMAS" => Self::Schemas,
            "CURRENT_ROLE_TYPE" => Self::RoleType,
            "INVOKER_ROLE" => Self::InvokerRole,
            "SYSTEM$CLIENT_VERSION_INFO" => Self::ClientVersionInfo,
            _ => return None,
        })
    }
}

/// An expression that needs no table data.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstExpr {
    /// A literal value, of the type its value implies ([`Value::literal_type`]).
    Literal(Value),
    /// A literal whose type is not the one its value implies: `+5` is
    /// `NUMBER(2, 0)`.
    Typed {
        /// The value.
        value: Value,
        /// The column type to report.
        ty: SfType,
    },
    /// A value from the session context.
    Context(ContextFunction),
    /// `GET_DDL('type', 'name'[, full])`.
    GetDdl {
        /// The type of the object, as written.
        object_type: String,
        /// Its name; `None` for NULL.
        name: Option<String>,
        /// Whether the text names the object in full.
        full: bool,
    },
    /// What the service has computed already, a text.
    Computed {
        /// The text, or NULL.
        value: Value,
        /// Whether the column is nullable.
        nullable: bool,
    },
    /// `IS_ROLE_IN_SESSION('name')`.
    RoleInSession(String),
    /// `SYSTEM$CANCEL_ALL_QUERIES(<session id>)`; `None` for `NULL`.
    CancelAllQueries(Option<u64>),
    /// `SYSTEM$CANCEL_QUERY('<query id>')`; `None` for `NULL`.
    CancelQuery(Option<String>),
    /// A bind variable, supplied with the request.
    Bind {
        /// 1-based position in the request's bindings.
        position: usize,
        /// As written, and where (for error messages).
        placeholder: Placeholder,
    },
    /// `$name`: the value of a session variable.
    Variable {
        /// Canonical variable name.
        name: String,
        /// As written, and where (for the error when it is not set).
        at: Placeholder,
    },
    /// `GETVARIABLE('name')`: the variable's value as text, NULL when it is
    /// not set. The name is matched exactly: `'a'` is not `A`.
    GetVariable(String),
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
        /// The keys that its definition makes, added with it.
        keys: Vec<NewConstraint>,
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
    /// `ADD [CONSTRAINT <name>] { PRIMARY KEY | UNIQUE | FOREIGN KEY } (…)`
    AddConstraint(NewConstraint),
    /// `RENAME COLUMN [IF EXISTS] <column> TO <name>`
    RenameColumn {
        /// The column as written: its name, behind the table's if the
        /// statement has that.
        column: ObjName,
        /// Its new name.
        to: String,
        /// Skip silently if the column is missing.
        if_exists: bool,
    },
    /// `RENAME CONSTRAINT <old> TO <new>`
    RenameConstraint {
        /// The name it has.
        old: String,
        /// The name it gets.
        new: String,
    },
    /// `ALTER CONSTRAINT <name> RELY`, or by its kind and columns.
    AlterConstraint {
        /// Which one.
        key: AlteredKey,
        /// Whether it gets `RELY` or `NORELY`.
        rely: bool,
    },
    /// `DROP CONSTRAINT <name>`, or `DROP PRIMARY KEY` for `None`.
    DropConstraint(Option<String>),
    /// `SET COMMENT = '…'`, `UNSET COMMENT`, or `COMMENT ON TABLE`.
    SetComment(Option<String>),
    /// `ALTER | MODIFY` with a list of changes of columns, not all comments.
    AlterColumns(Vec<ColumnAlter>),
    /// `ALTER [COLUMN] <c> COMMENT '…' [, …]`, or `COMMENT ON COLUMN`.
    CommentColumns(Vec<ColumnComment>),
    /// The same as `ALTER VIEW` has it, which changes a view or a table.
    ViewColumnComments(Vec<ColumnComment>),
    /// `CLUSTER BY (...)`.
    ClusterBy(ClusterKey),
    /// `DROP CLUSTERING KEY`.
    DropClusteringKey,
    /// `SUSPEND RECLUSTER` or `RESUME RECLUSTER`.
    Recluster {
        /// Which of the two.
        suspend: bool,
    },
    /// `SET DATA_RETENTION_TIME_IN_DAYS = <n>`, or `UNSET` for `None`.
    SetRetention(Option<u64>),
    /// `SET CHANGE_TRACKING = <boolean>`.
    SetChangeTracking(bool),
    /// `SET ENABLE_SCHEMA_EVOLUTION = <boolean>`.
    SetSchemaEvolution(bool),
    /// A `SET` of settings as they are.
    Nothing,
}

/// One change of a column in an `ALTER TABLE … ALTER | MODIFY`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnAlter {
    /// The column.
    pub column: String,
    /// Line and position of its name.
    pub at: (u64, u64),
    /// What changes.
    pub action: ColumnAction,
}

/// What [`ColumnAlter`] does to its column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnAction {
    /// `COMMENT '…'`, or `UNSET COMMENT` for `None`.
    Comment(Option<String>),
    /// `SET NOT NULL` or `NOT NULL`.
    SetNotNull,
    /// `DROP NOT NULL`.
    DropNotNull,
    /// `DROP DEFAULT`.
    DropDefault,
    /// `SET DEFAULT …`.
    SetDefault {
        /// The sequence, when the new default is its next value and nothing
        /// else.
        sequence: Option<ObjName>,
    },
    /// `[SET DATA] TYPE <type>`, or the type alone.
    SetType {
        /// The new type.
        ty: SfType,
        /// The type as written, in upper case.
        declared: String,
    },
}

/// A new comment of a table's column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnComment {
    /// The column.
    pub column: String,
    /// The comment; `None` removes it.
    pub comment: Option<String>,
    /// Line and position of the column's name in an `ALTER TABLE`; `None` for
    /// `COMMENT ON COLUMN`, which has other errors.
    pub at: Option<(u64, u64)>,
}

/// A key that a statement gives a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewConstraint {
    /// The name, if the statement has one.
    pub name: Option<String>,
    /// What it says.
    pub kind: NewKey,
    /// The table's columns, in order.
    pub columns: Vec<String>,
    /// What is written behind it.
    pub options: KeyOptions,
}

/// What a [`NewConstraint`] says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewKey {
    /// `PRIMARY KEY`
    Primary,
    /// `UNIQUE`
    Unique,
    /// `FOREIGN KEY … REFERENCES`
    Foreign {
        /// The table it refers to.
        table: ObjName,
        /// The columns there; empty when the statement names none.
        columns: Vec<String>,
    },
}

/// The key that an `ALTER TABLE … ALTER` means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlteredKey {
    /// `CONSTRAINT <name>`
    Named(String),
    /// `PRIMARY KEY`
    Primary,
    /// `UNIQUE (<columns>)`
    Unique(Vec<String>),
    /// `FOREIGN KEY (<columns>)`
    Foreign(Vec<String>),
}

/// The keys that a `SHOW ... KEYS` lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownKeys {
    /// `SHOW PRIMARY KEYS`
    Primary,
    /// `SHOW UNIQUE KEYS`
    Unique,
    /// `SHOW IMPORTED KEYS`: foreign keys of the table.
    Imported,
    /// `SHOW EXPORTED KEYS`: foreign keys that refer to the table.
    Exported,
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
    /// `USE SECONDARY ROLES ...`
    SecondaryRoles(SecondaryRoles),
}

/// The roles a session uses beside its primary one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecondaryRoles {
    /// `ALL`: every role granted to the user, whenever a statement runs.
    All,
    /// `NONE`
    None,
    /// `r1, r2, ...`
    List(Vec<String>),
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

/// Where `SHOW COLUMNS` looks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShowColumnsIn {
    /// Every table of an account, a database or a schema. Without an `IN`
    /// clause it is the current schema's, else the current database's.
    Scope(ShowScope),
    /// `IN [TABLE | VIEW] [[db.]s.]t`
    Relation(ObjName),
}

/// Where `SHOW PARAMETERS` looks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamScope {
    /// `IN SESSION` (the default).
    Session,
    /// `IN ACCOUNT`.
    Account,
    /// `IN USER [name]`; no name means the current user.
    User(Option<ObjName>),
    /// `IN WAREHOUSE name`.
    Warehouse(ObjName),
}

/// A `CREATE SCHEMA … CLONE` or a `CREATE DATABASE … CLONE`.
#[derive(Debug, Clone, PartialEq)]
pub struct ContainerClone {
    /// The new schema or database.
    pub name: ObjName,
    /// What to do if it exists.
    pub mode: CreateMode,
    /// `TRANSIENT`.
    pub transient: bool,
    /// Comment, which wins over the source's.
    pub comment: Option<String>,
    /// What is cloned.
    pub source: ObjName,
    /// For a schema, a query that reads a table with the `AT` or `BEFORE` behind the
    /// source, which says what version is cloned.
    pub version: Option<Box<SqlQuery>>,
    /// `IGNORE TABLES WITH INSUFFICIENT DATA RETENTION`.
    pub ignore_tables: bool,
}

/// A `CREATE <type> … CLONE` of an object type that can be copied.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectClone {
    /// `FILE FORMAT`, `SEQUENCE` or `STAGE`.
    pub ty: &'static snowmock_catalog::object_types::ObjectType,
    /// The new object.
    pub name: ObjName,
    /// What to do if it exists.
    pub mode: CreateMode,
    /// What is cloned.
    pub source: ObjName,
    /// `TEMPORARY` and the like, of the new object.
    pub modifiers: Vec<String>,
    /// The options written after the source, which win over the source's.
    pub properties: std::collections::BTreeMap<String, String>,
}

/// A compiled statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Compiled {
    /// `EXPLAIN [USING <format>] <statement>`: the statement is not run.
    Explain {
        /// The form of the answer.
        format: ExplainFormat,
        /// The statement it is about.
        statement: Box<Compiled>,
    },
    /// A `CREATE ... COPY GRANTS`: the statement inside, whose object keeps
    /// the grants of the one it replaces, or takes those of its source.
    CopyGrants(Box<Compiled>),
    /// A `CREATE TABLE` with settings that are kept with the table.
    WithOptions(Box<Compiled>, TableOptions),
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
        /// `DATA_RETENTION_TIME_IN_DAYS`.
        retention_days: Option<u64>,
    },
    /// `CREATE [OR REPLACE] SCHEMA [IF NOT EXISTS] [db.]name`
    CreateSchema {
        /// Schema name (one or two parts).
        name: ObjName,
        /// What to do if it exists.
        mode: CreateMode,
        /// `CREATE TRANSIENT SCHEMA`.
        transient: bool,
        /// `COMMENT`
        comment: Option<String>,
        /// `DATA_RETENTION_TIME_IN_DAYS`.
        retention_days: Option<u64>,
    },
    /// `ALTER DATABASE | SCHEMA … SET | UNSET DATA_RETENTION_TIME_IN_DAYS`.
    SetRetention {
        /// The database, or the schema.
        name: ObjName,
        /// Whether it is a schema.
        schema: bool,
        /// `IF EXISTS`.
        if_exists: bool,
        /// The days; `None` unsets them.
        days: Option<u64>,
    },
    /// `CREATE [OR REPLACE] [TRANSIENT] SCHEMA [IF NOT EXISTS] name CLONE source`
    CloneSchema(ContainerClone),
    /// `CREATE <type> … CLONE`.
    CloneObject(Box<ObjectClone>),
    /// `CREATE [OR REPLACE] [TRANSIENT] DATABASE [IF NOT EXISTS] name CLONE source`
    CloneDatabase(ContainerClone),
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
        /// Its keys, in the order of the statement.
        constraints: Vec<NewConstraint>,
        /// Comment.
        comment: Option<String>,
        /// Written `CREATE OR ALTER`: a table that exists is altered.
        or_alter: bool,
    },
    /// `CREATE [OR REPLACE] TABLE [IF NOT EXISTS] name [(names)] AS <query>`
    CreateTableAs {
        /// Table name (one to three parts).
        name: ObjName,
        /// What to do if it exists.
        mode: CreateMode,
        /// Permanent, transient or temporary.
        kind: TableKind,
        /// Column names, canonical; empty means the query's.
        columns: Vec<String>,
        /// The columns with their types, when the list has types; else empty.
        definitions: Vec<ColumnDef>,
        /// The names of such a list that have no type: theirs is the query's.
        untyped: Vec<String>,
        /// The keys that such a list has.
        constraints: Vec<NewConstraint>,
        /// Comment.
        comment: Option<String>,
        /// What gives the table its column types and its rows.
        query: SqlQuery,
    },
    /// `CREATE [OR REPLACE] TABLE [IF NOT EXISTS] name LIKE source`
    CreateTableLike {
        /// Table name (one to three parts).
        name: ObjName,
        /// What to do if it exists.
        mode: CreateMode,
        /// Permanent, transient or temporary.
        kind: TableKind,
        /// Comment.
        comment: Option<String>,
        /// The table whose columns are copied.
        source: ObjName,
    },
    /// `CREATE [OR REPLACE] TABLE [IF NOT EXISTS] name CLONE source`
    CreateTableClone {
        /// Table name (one to three parts).
        name: ObjName,
        /// What to do if it exists.
        mode: CreateMode,
        /// Permanent, transient or temporary.
        kind: TableKind,
        /// Comment, which wins over the source's.
        comment: Option<String>,
        /// The table that is cloned.
        source: ObjName,
        /// A query that reads the source with the `AT` or `BEFORE` behind it, which says
        /// what version is cloned.
        version: Option<Box<SqlQuery>>,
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
    /// `BEGIN` or `START TRANSACTION`: opens a transaction.
    Begin,
    /// `COMMIT` or `ROLLBACK`: ends the transaction, if one is open.
    EndTransaction {
        /// `COMMIT` (true) or `ROLLBACK` (false).
        commit: bool,
    },
    /// `SHOW DATABASES`
    ShowDatabases(ShowFilter),
    /// `SHOW SCHEMAS`
    ShowSchemas {
        /// Where to look.
        scope: ShowScope,
        /// LIKE / STARTS WITH / LIMIT.
        filter: ShowFilter,
    },
    /// `SHOW TABLES [HISTORY]`
    ShowTables {
        /// The dropped ones too.
        history: bool,
        /// Where to look.
        scope: ShowScope,
        /// LIKE / STARTS WITH / LIMIT.
        filter: ShowFilter,
    },
    /// `SHOW OBJECTS`: tables and views.
    ShowRelations {
        /// Where to look.
        scope: ShowScope,
        /// LIKE / STARTS WITH / LIMIT.
        filter: ShowFilter,
    },
    /// `SHOW COLUMNS`
    ShowColumns {
        /// Where to look.
        within: ShowColumnsIn,
        /// LIKE / STARTS WITH / LIMIT, over the columns' names.
        filter: ShowFilter,
    },
    /// `SHOW { PRIMARY | UNIQUE | IMPORTED | EXPORTED } KEYS`
    ShowKeys {
        /// Which keys.
        keys: ShownKeys,
        /// Where to look.
        within: ShowColumnsIn,
    },
    /// `SHOW TERSE ...` for databases, schemas, tables, views and objects:
    /// five columns of what the statement without `TERSE` shows.
    ShowTerse(Box<Compiled>),
    /// `SHOW AS RESOURCE DATABASES | SCHEMAS | TABLES | VIEWS | STAGES`: what the `SHOW` lists, each as
    /// the JSON object of the REST API (#1214).
    ShowAsResource(Box<Compiled>),
    /// `DESCRIBE TABLE name`
    DescribeTable(ObjName),
    /// `DESCRIBE TABLE | VIEW name TYPE = STAGE`
    DescribeTableStage {
        /// The table or view.
        name: ObjName,
        /// `Table` or `View`, as the statement has it.
        named: &'static str,
    },
    /// `CREATE <type> ...` for a generic object type.
    CreateObject {
        /// The object type.
        ty: &'static ObjectType,
        /// Name (parts allowed by the type's scope).
        name: ObjName,
        /// Argument types for functions and procedures, else empty.
        signature: String,
        /// What to do if it exists.
        mode: CreateMode,
        /// `COMMENT = '...'`.
        comment: Option<String>,
        /// Other `KEY = value` properties (secrets masked).
        properties: BTreeMap<String, String>,
        /// The rest of the statement, kept as written.
        definition: Option<String>,
    },
    /// `ALTER <type> ...`
    AlterObject {
        /// The object type.
        ty: &'static ObjectType,
        /// Name.
        name: ObjName,
        /// Argument types, else empty.
        signature: String,
        /// Skip silently if missing.
        if_exists: bool,
        /// What to change.
        action: ObjectAlter,
    },
    /// `DROP <type> ...`
    DropObject {
        /// The object type.
        ty: &'static ObjectType,
        /// Name.
        name: ObjName,
        /// Argument types, else empty.
        signature: String,
        /// Skip silently if missing.
        if_exists: bool,
    },
    /// `UNDROP SCHEMA [db.]name`
    UndropSchema(ObjName),
    /// `UNDROP DATABASE name`
    UndropDatabase(ObjName),
    /// `UNDROP TABLE name`
    UndropTable(ObjName),
    /// `UNDROP <type> name`
    UndropObject {
        /// The object type.
        ty: &'static ObjectType,
        /// Name.
        name: ObjName,
        /// Argument types, else empty.
        signature: String,
    },
    /// `DESCRIBE DATABASE name` and, with `schema`, `DESCRIBE SCHEMA name`.
    DescribeContainer {
        /// Whether it is a schema.
        schema: bool,
        /// Name.
        name: ObjName,
    },
    /// `DESCRIBE <type> name`
    DescribeObject {
        /// The object type.
        ty: &'static ObjectType,
        /// Name.
        name: ObjName,
        /// Argument types, else empty.
        signature: String,
    },
    /// A query over tables (`SELECT ... FROM`), run by the engine.
    Query(SqlQuery),
    /// `INSERT INTO t [(cols)] { VALUES ... | SELECT ... }`
    Insert {
        /// Target table.
        table: ObjName,
        /// Target columns, canonical; empty means all, in table order.
        columns: Vec<String>,
        /// The rows to insert.
        source: SqlQuery,
    },
    /// `INSERT OVERWRITE INTO t [(cols)] { VALUES ... | SELECT ... }`: the rows
    /// replace the table's.
    InsertOverwrite {
        /// Target table.
        table: ObjName,
        /// Target columns, canonical; empty means all, in table order.
        columns: Vec<String>,
        /// The table's new rows. It may read the table, as it was.
        source: SqlQuery,
    },
    /// `MERGE INTO t USING s ON ... WHEN ...`, `UPDATE t SET c = expr [, ...]
    /// [FROM ...] [WHERE ...]` and `DELETE FROM t [USING ...] [WHERE ...]`
    Merge(Box<Merge>),
    /// `INSERT [OVERWRITE] ALL | FIRST`
    MultiInsert(Box<MultiInsert>),
    /// `COMMENT [IF EXISTS] ON DATABASE | SCHEMA name IS '<text>'`
    CommentContainer {
        /// The database, or the schema (one or two parts).
        name: ObjName,
        /// Whether it is a schema.
        schema: bool,
        /// `IF EXISTS`.
        if_exists: bool,
        /// The comment.
        comment: String,
    },
    /// `TRUNCATE [TABLE] [IF EXISTS] t`
    Truncate {
        /// The table to empty.
        table: ObjName,
        /// Skip silently if missing.
        if_exists: bool,
    },
    /// `SHOW PARAMETERS ...`
    ShowParameters {
        /// Where to look.
        scope: ParamScope,
        /// LIKE.
        filter: ShowFilter,
    },
    /// `SET name = value` and `SET (a, b) = (1, 2)`: session variables.
    SetVariables(Vec<(String, ConstExpr)>),
    /// `SET` of a value that is not a constant (`1 + 2`, `(SELECT ...)`,
    /// `CURRENT_DATE()`): the query's one row, one column per name.
    SetVariablesFromQuery {
        /// The variables, in order.
        names: Vec<String>,
        /// What produces their values.
        query: SqlQuery,
    },
    /// `UNSET name` and `UNSET (a, b)`: missing variables are ignored.
    UnsetVariables(Vec<String>),
    /// `SHOW VARIABLES [LIKE '<p>']`: the session's variables.
    ShowVariables(ShowFilter),
    /// `ALTER SESSION SET` and `ALTER SESSION UNSET`: session parameters.
    AlterSession(SessionChange),
    /// `PUT file://<path> <location>`: the driver uploads the files.
    Put(stage::Put),
    /// `GET <location> file://<path>`: the driver downloads the files.
    Get(stage::Get),
    /// `LIST <location>`: the files in a stage.
    List(stage::List),
    /// `REMOVE <location>`: deletes staged files.
    Remove(stage::Remove),
    /// `COPY INTO <table> FROM <location>`: loads staged files.
    CopyInto(stage::CopyInto),
    /// `COPY INTO <location>`.
    Unload(Box<stage::Unload>),
    /// `GRANT` and `REVOKE` of privileges and of roles.
    Grant(grant::Grant),
    /// `SHOW GRANTS` and `SHOW FUTURE GRANTS`.
    ShowGrants(grant::ShowGrants),
    /// `SELECT * FROM TABLE(INFER_SCHEMA(...))`: the columns of staged files.
    InferSchema(stage::InferSchema),
    /// `SHOW <plural>`
    ShowObjects {
        /// The object type (as named in the plural).
        ty: &'static ObjectType,
        /// Where to look.
        scope: ShowScope,
        /// LIKE / STARTS WITH / LIMIT.
        filter: ShowFilter,
    },
}

/// How many bind positions `sql` uses (its highest `?` or `:n` position), as a
/// describe request reports it; 0 when there are none or it does not parse.
#[must_use]
pub fn bind_count(sql: &str) -> usize {
    let unscoped = lexical::without_scoped(sql);
    let Ok(sql) = stage::source::mark(unscoped.as_deref().unwrap_or(sql)) else {
        return 0;
    };
    if !placeholder::may_hold(&sql) {
        return 0;
    }
    limits::parse(&sql).map_or(0, |statements| {
        statements.iter().map(placeholder::count).max().unwrap_or(0)
    })
}

impl Compiled {
    /// This `SHOW` statement as `SHOW TERSE`.
    pub(crate) fn terse(self) -> Self {
        Self::ShowTerse(Box::new(self))
    }

    /// Whether array binding works for this statement: only `INSERT ... VALUES`
    /// with exactly one row, which each array element repeats.
    #[must_use]
    pub fn supports_array_binding(&self) -> bool {
        matches!(self, Compiled::Insert { source, .. } | Compiled::InsertOverwrite { source, .. }
            if source.is_single_row_values())
    }
}

/// The form of an `EXPLAIN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainFormat {
    /// One row for each operator.
    Tabular,
    /// One row with a JSON document.
    Json,
    /// One row with a text.
    Text,
}

/// The statements that are read from their tokens, not by the parser.
fn without_parser(sql: &str) -> Option<SfResult<Compiled>> {
    explain::compile(sql)
        .or_else(|| transaction::compile(sql).map(Ok))
        .or_else(|| stage::compile(sql))
        .or_else(|| generic::compile(sql))
        .or_else(|| clone::compile(sql))
}

/// Where the first word `END` or `ABORT` stands in `sql`.
fn end_or_abort(sql: &str) -> Option<usize> {
    let tokens = dml_errors::Tokens::of(sql);
    let found = [tokens.find("END"), tokens.find("ABORT")];
    found.into_iter().flatten().min()
}

/// The one statement of a text.
fn only_one(mut statements: Vec<Statement>) -> SfResult<Statement> {
    if statements.is_empty() {
        return Err(SfError::new(
            "000900",
            "42601",
            "SQL compilation error:\nEmpty SQL statement.",
        ));
    }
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
    Ok(statements.remove(0))
}

/// `001424`: a property written twice, named as it was written.
fn duplicate_property(name: &str) -> SfError {
    SfError::new(
        "001424",
        "22023",
        format!("SQL compilation error:\nduplicate property '{name}';"),
    )
}

/// A `CREATE SCHEMA` with options that were taken off its text.
fn create_schema(options: schema_options::SchemaOptions) -> SfResult<Compiled> {
    if let Some(name) = options.duplicate {
        return Err(duplicate_property(&name));
    }
    if let Some(option) = options.unkept {
        return Err(SfError::not_supported(format!(
            "CREATE SCHEMA with {option}"
        )));
    }
    // Not again: that would take them one by one, in quadratic time.
    let mut compiled = compile_read(&options.rest, false)?;
    if let Compiled::CreateSchema {
        transient,
        comment,
        retention_days,
        ..
    } = &mut compiled
    {
        (*transient, *comment) = (options.transient, options.comment);
        *retention_days = options.retention_days;
    }
    Ok(compiled)
}

/// Whether `sql` begins with `CREATE OR ALTER`, comments aside.
fn begins_create_or_alter(sql: &str) -> bool {
    let dialect = sqlparser::dialect::SnowflakeDialect {};
    let Ok(tokens) = sqlparser::tokenizer::Tokenizer::new(&dialect, sql).tokenize() else {
        return false;
    };
    let mut words = tokens.iter().filter_map(|token| match token {
        sqlparser::tokenizer::Token::Whitespace(_) => None,
        sqlparser::tokenizer::Token::Word(word) => Some(word.value.to_ascii_uppercase()),
        _ => Some(String::new()),
    });
    ["CREATE", "OR", "ALTER"]
        .into_iter()
        .all(|expected| words.next().as_deref() == Some(expected))
}

/// Compiles one SQL statement.
///
/// # Errors
///
/// `001013` for a `$n` that stands for a result which the statement doesn't have.
/// - `001003` / `42000` when the text does not parse.
/// - `000900` / `42601` for a text without a statement.
/// - `001796` / `42601` for too many conditions in `AND`s and `OR`s.
/// - `000002` / `0A000` for `FOR UPDATE`.
/// - `002044` / `42601` for a written column name such as `"$1"`.
/// - `001003` / `42000` for an unclosed `/*`, or `#`.
/// - `SNOWMOCK-0001` / `0A000` for valid SQL that snowmock cannot run yet.
pub fn compile(sql: &str) -> SfResult<Compiled> {
    let read = compile_read(sql, true).map_err(|error| {
        let reads =
            |named: &str| !matches!(compile_read(named, true), Err(e) if e.code == "001003");
        let pipe = (error.code == "001003").then(|| script::pipe_reference(sql, reads));
        pipe.flatten().unwrap_or(error)
    });
    let mut compiled = read?;
    column_names::check(&compiled)?;
    // The parser drops the words for a table.
    if let Compiled::CreateTable { or_alter, .. } = &mut compiled {
        *or_alter = begins_create_or_alter(sql);
    }
    Ok(compiled)
}

/// Whether `error`, one of [`compile`], refuses the text as it is read: then
/// nothing of a block, a script or a chain that holds it runs.
#[must_use]
pub fn refused_when_read(error: &SfError) -> bool {
    matches!(error.code.as_str(), "001003" | "001013")
}

/// [`compile`], with the options of a `CREATE SCHEMA` still to be taken off the text
/// if `schema_options`.
fn compile_read(sql: &str, schema_options: bool) -> SfResult<Compiled> {
    // Before anything reads the text: none of it runs when this refuses it.
    lexical::check(sql)?;
    let unscoped = lexical::without_scoped(sql);
    let sql = unscoped.as_deref().unwrap_or(sql);
    let typed = sql;
    // `database..name` for every reader that follows.
    let written = double_dot::written_out(sql);
    let sql = written.as_deref().unwrap_or(sql);
    if schema_options && let Some(options) = schema_options::take(sql) {
        return create_schema(options);
    }
    if let Some(compiled) = describe_type::compile(sql) {
        return compiled;
    }
    if let Some(compiled) = alter_retention::compile(sql).or_else(|| without_parser(sql)) {
        // The query of an unload is read apart from the others (#790).
        if matches!(compiled, Ok(Compiled::Unload(_))) {
            dml_errors::Tokens::check_null_treatment(sql)?;
        }
        return compiled;
    }
    let written = sql;
    // Staged locations in a query are no SQL tokens: names stand for them.
    let marked = stage::source::mark(sql)?;
    // The list of names in `CREATE TABLE t (a, b) AS ...` is read here.
    let list = ctas_list::ctas_list(&marked);
    let (sql, ctas_names, ctas_untyped) = CtasList::parts(list.as_ref(), &marked);
    // As is the word `LINEAR` of a `CREATE TABLE ... CLUSTER BY`.
    let unlinear = ddl::without_cluster_linear(sql);
    let sql = unlinear.as_deref().unwrap_or(sql);
    // And the words of a `CREATE TABLE` that the parser doesn't read.
    let worded = table_words::create_table(sql)?;
    let sql = worded.as_deref().unwrap_or(sql);
    // Before the parser, which drops a `CLONE` without a name.
    ddl::check_clone(sql)?;
    let (statements, keys) = match limits::parse_with_keys(sql) {
        Ok(parsed) => parsed,
        Err(e) => {
            // Also where a comma follows the clause, which the parser doesn't read.
            dml_errors::Tokens::check_null_treatment(written)?;
            if let Some(e) = diagnosis::table(sql) {
                return Err(e);
            }
            return merge::unparsed(sql, e);
        }
    };
    let mut stmt = only_one(statements)?;
    // The parser reads most of these, so the tokens are looked at once it has.
    dml_errors::Tokens::check_null_treatment(written)?;
    // Before the clauses that nothing reads are refused.
    time_travel::settle(&mut stmt)?;
    connect_by::rewrite(&mut stmt, written)?;
    ignored::check(&stmt)?;
    truth_tests::check(&stmt, written)?;
    types::check_casts(&stmt)?;
    star::check(&stmt)?;
    qualify::check(&stmt, typed)?;
    check_functions(&stmt)?;
    window_frames::check(&stmt, sql)?;
    positions::check(&stmt)?;
    cte_names::check(&stmt)?;
    match stmt {
        // Engine-free SELECT statements (constants, context functions, binds) first;
        // anything else is a query for the engine.
        Statement::Query(query) => {
            select::reject_sign_stacks(&query)?;
            return match select::compile_query(&query, sql) {
                Ok(c) => Ok(c),
                // Anything else goes to the engine; the service fills in any
                // placeholders from the binds.
                Err(e) if e.code == "SNOWMOCK-0001" => {
                    Ok(Compiled::Query(SqlQuery::new(*query, sql)))
                }
                Err(e) => Err(e),
            };
        }
        Statement::Insert(insert) => return insert_statement(insert, sql),
        Statement::Delete(delete) => return dml::delete(delete, sql),
        Statement::Update(update) => return dml::update(update, sql),
        Statement::Truncate(truncate) => return dml::truncate(&truncate),
        merge @ Statement::Merge(_) => return merge::merge(merge, sql),
        // The parser reads `END` as COMMIT and `ABORT` as ROLLBACK. Snowflake
        // has neither statement (recorded 2027-01-01, #1641).
        // Neither word can stand in a `COMMIT` or a `ROLLBACK`, and the text
        // can begin with empty statements.
        Statement::Commit { .. }
        | Statement::Rollback {
            savepoint: None, ..
        } if end_or_abort(sql).is_some() => {
            let at = end_or_abort(sql).unwrap_or(0);
            return Err(dml_errors::Tokens::of(sql).unexpected(&[at]));
        }
        // Drivers send COMMIT when a connection's context manager exits.
        Statement::Commit { .. } => return Ok(Compiled::EndTransaction { commit: true }),
        Statement::Rollback {
            savepoint: None, ..
        } => return Ok(Compiled::EndTransaction { commit: false }),
        // Snowflake has no savepoints (recorded 2026-12-26).
        Statement::Savepoint { .. } | Statement::ReleaseSavepoint { .. } => {
            return Err(dml_errors::Tokens::of(sql).unexpected(&[0]));
        }
        // `ROLLBACK [WORK] TO …`: the second word is the first that is wrong.
        Statement::Rollback {
            savepoint: Some(_), ..
        } => {
            let tokens = dml_errors::Tokens::of(sql);
            let at = tokens.find("TO").unwrap_or(1);
            return Err(tokens.unexpected(&[at]));
        }
        _ => {}
    }
    let mut compiled = ddl::compile(&stmt, sql, ctas_names, &keys)
        .or_else(|| show::compile(&stmt))
        .unwrap_or_else(|| Err(not_supported(&stmt)))?;
    ddl::keep_untyped(&mut compiled, ctas_untyped);
    if unlinear.is_some() {
        ddl::keep_cluster_linear(&mut compiled, &marked);
    }
    Ok(compiled)
}

fn insert_statement(insert: sqlparser::ast::Insert, sql: &str) -> SfResult<Compiled> {
    if insert.multi_table_insert_type.is_some() {
        return insert_multi::compile(insert, sql);
    }
    let sqlparser::ast::TableObject::TableName(table) = &insert.table else {
        return Err(SfError::not_supported("INSERT INTO TABLE(<function>)"));
    };
    // Clauses of other databases, which would be left out: in the order
    // they are written in, so that the first one is reported.
    let foreign: [(bool, &[&str]); 6] = [
        (insert.or.is_some(), &["OR", "REPLACE"]),
        (insert.partitioned.is_some(), &["PARTITION"]),
        (insert.overriding.is_some(), &["OVERRIDING"]),
        (insert.output.is_some(), &["OUTPUT"]),
        (insert.on.is_some(), &["ON"]),
        (insert.returning.is_some(), &["RETURNING"]),
    ];
    if let Some((_, words)) = foreign.into_iter().find(|(written, _)| *written) {
        return Err(dml_errors::Tokens::of(sql).clause(words));
    }
    // Only `INSERT [OVERWRITE] INTO <table>`, without the word TABLE.
    if !insert.into || insert.has_table_keyword {
        return Err(dml_errors::Tokens::of(sql).insert_target());
    }
    // Snowflake has it in a MERGE only (recorded 2026-12-25).
    if insert.by_name {
        return Err(dml_errors::Tokens::of(sql).insert_by_name());
    }
    let Some(source) = insert.source else {
        return Err(SfError::not_supported("INSERT without VALUES or SELECT"));
    };
    let mut source = *source;
    // Nothing follows the rows of a `VALUES`: the insert took only those, and
    // dropped a `LIMIT` or an `ORDER BY` after them.
    if matches!(source.body.as_ref(), SetExpr::Values(_))
        && (source.order_by.is_some() || source.limit_clause.is_some() || source.fetch.is_some())
    {
        return Err(dml_errors::Tokens::of(sql).after_values());
    }
    default_value::mark_values(&mut source);
    let source = SqlQuery::new(source, sql);
    let columns = insert
        .columns
        .iter()
        .map(|c| names::obj_name(c, 1).map(|n| n.last().to_string()))
        .collect::<SfResult<Vec<_>>>()?;
    let table = names::obj_name(table, 3)?;
    Ok(if insert.overwrite {
        Compiled::InsertOverwrite {
            table,
            columns,
            source,
        }
    } else {
        Compiled::Insert {
            table,
            columns,
            source,
        }
    })
}

/// Fails a statement, or a query that is in one as text, with a call that
/// Snowflake doesn't compile.
pub(crate) fn check_functions(tree: &impl crate::walk::Visit) -> SfResult<()> {
    flatten::check(tree)?;
    getnextval::check(tree)?;
    aggregates::check(tree)?;
    results::check(tree)?;
    // After the results, which have their own name in this.
    source_names::check(tree)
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
    fn a_refused_clone_clause_is_named_whole() {
        for (clause, named) in [
            ("clone d.s with managed access", "WITH MANAGED ACCESS"),
            (
                "clone d.s with managed access comment = 'c'",
                "WITH MANAGED ACCESS",
            ),
            (
                "clone d.s with managed access with tag (t = 'v')",
                "WITH MANAGED ACCESS",
            ),
            ("with managed access clone d.s", "WITH MANAGED ACCESS"),
            ("clone d.s with tag (t = 'v')", "WITH TAG"),
        ] {
            let sql = format!("create schema d.x {clause}");
            let err = compile(&sql).unwrap_err();
            assert_eq!(err.code, "SNOWMOCK-0001", "{sql}");
            let message = format!("CLONE with {named} is not supported");
            assert!(err.message.contains(&message), "{sql}: {err}");
        }
    }

    /// The words were taken out one pair at a time, a compile for each, so a
    /// long row of them ran out of stack and memory.
    #[test]
    fn as_resource_repeated_is_refused_without_recursing() {
        let sql = format!("show {}databases", "as resource ".repeat(500));
        let thread = std::thread::Builder::new().stack_size(512 * 1024);
        let code = thread
            .spawn(move || compile(&sql).unwrap_err().code)
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(code, "SNOWMOCK-0001");
    }

    #[test]
    fn a_temporary_routine_in_python_is_refused() {
        for kind in ["function", "procedure"] {
            let sql = format!(
                "create temporary {kind} f(a int) returns int language python \
                 runtime_version='3.13' handler='f' as $$def f(a): return a$$"
            );
            let error = compile(&sql).unwrap_err();
            assert_eq!(error.code, "SNOWMOCK-0001", "{error}");
            assert!(compile(&sql.replace("temporary ", "")).is_ok(), "{kind}");
        }
    }

    #[test]
    fn scoped_temporary_is_temporary() {
        for (scoped, plain) in [
            (
                "create scoped temporary table t (a int)",
                "create temporary table t (a int)",
            ),
            (
                "create scoped temporary table t as select ? a",
                "create        temporary table t as select ? a",
            ),
            (
                "CREATE OR REPLACE SCOPED TEMP TABLE t AS SELECT 1 a",
                "CREATE OR REPLACE        TEMP TABLE t AS SELECT 1 a",
            ),
            (
                " /* q */ create SCOPED TEMPORARY     stage if not exists s",
                " /* q */ create        TEMPORARY     stage if not exists s",
            ),
            (
                "create scoped temporary file format if not exists f type = csv",
                "create temporary file format if not exists f type = csv",
            ),
            (
                "create scoped temporary view v as select 1",
                "create        temporary view v as select 1",
            ),
        ] {
            assert_eq!(
                format!("{:?}", compile(scoped).unwrap()),
                format!("{:?}", compile(plain).unwrap()),
                "{scoped}"
            );
        }
        for sql in [
            "create scoped table t (a int)",
            "create scoped transient table t (a int)",
            "create temporary scoped table t (a int)",
        ] {
            assert!(compile(sql).is_err(), "{sql}");
        }
        let sql = "create scoped temporary table t as select ? a";
        assert_eq!(bind_count(sql), 1);
        assert!(script::creates_table(sql));
    }

    #[test]
    fn a_group_by_of_a_name_sends_a_constant_select_to_the_engine() {
        // Naming an alias may be ambiguous, which only the engine path checks.
        assert!(matches!(
            compile("select 1 as a, 2 as a group by a").unwrap(),
            Compiled::Query(_)
        ));
        // A GROUP BY of constants leaves it engine-free: context functions,
        // binds and variables still work.
        for sql in [
            "select current_user() group by 1",
            "select $x group by 1",
            "select ? group by 1",
            "select 1 as a, 2 as a",
        ] {
            assert!(
                matches!(compile(sql).unwrap(), Compiled::ConstSelect(_)),
                "{sql}"
            );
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

    /// Recorded on Snowflake in #149.
    #[test]
    fn constant_names_come_from_the_statement_text() {
        let names: Vec<String> =
            items("select  'straße' , 1.50  /* c */, ( 1 ), ? , current_role( )")
                .into_iter()
                .map(|i| i.name)
                .collect();
        assert_eq!(
            names,
            ["'STRASSE'", "1.50", "( 1 )", "?", "CURRENT_ROLE( )"]
        );
    }

    #[test]
    fn numeric_literals_are_exact_values_without_trailing_zeros() {
        let it = items("select 12.50, -0.005, 1e3, -1.5e-3, true, null, 'x'");
        let names: Vec<&str> = it.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            ["12.50", "-0.005", "1E3", "-1.5E-3", "TRUE", "NULL", "'X'"]
        );
        let exprs: Vec<ConstExpr> = it.into_iter().map(|i| i.expr).collect();
        assert_eq!(
            exprs,
            [
                ConstExpr::Literal(Value::Number {
                    unscaled: 125,
                    scale: 1
                }),
                ConstExpr::Literal(Value::Number {
                    unscaled: -5,
                    scale: 3
                }),
                ConstExpr::Literal(Value::Number {
                    unscaled: 1000,
                    scale: 0
                }),
                ConstExpr::Literal(Value::Number {
                    unscaled: -15,
                    scale: 4
                }),
                ConstExpr::Literal(Value::Boolean(true)),
                ConstExpr::Literal(Value::Null),
                ConstExpr::Literal(Value::Text("x".into())),
            ]
        );
    }

    /// Edge cases recorded from Snowflake (#93).
    #[test]
    fn signed_and_parenthesized_numeric_literals() {
        let it = items("select -5, +5, -0.0, (1.50), -(2.50), +2.50, +1e400");
        let names: Vec<&str> = it.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            ["-5", "+5", "-0.0", "(1.50)", "-(2.50)", "+2.50", "+1E400"]
        );
        let exprs: Vec<ConstExpr> = it.into_iter().map(|i| i.expr).collect();
        let num = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            exprs,
            [
                ConstExpr::Literal(num(-5, 0)),
                // The `+` counts as a digit; `-` does not.
                ConstExpr::Typed {
                    value: num(5, 0),
                    ty: SfType::Number {
                        precision: 2,
                        scale: 0
                    }
                },
                ConstExpr::Literal(num(0, 0)),
                ConstExpr::Literal(num(15, 1)),
                ConstExpr::Literal(num(-25, 1)),
                ConstExpr::Typed {
                    value: num(25, 1),
                    ty: SfType::Number {
                        precision: 3,
                        scale: 1
                    }
                },
                ConstExpr::Literal(Value::Float(f64::INFINITY)),
            ]
        );
    }

    /// Recorded from Snowflake (#123, #247): a sign directly before another
    /// sign over a number is `invalid function` naming the outer sign.
    #[test]
    fn stacked_signs_over_a_literal_are_a_compilation_error() {
        for (sql, op) in [
            ("select -+5", "-"),
            ("select +-5", "+"),
            ("select - -5", "-"),
            ("select +-5 from (select 1)", "+"),
            ("select 1 from (select 1) where +-5 = 1", "+"),
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(
                (
                    err.code.as_str(),
                    err.sqlstate.as_str(),
                    err.message.as_str()
                ),
                (
                    "001005",
                    "42P13",
                    format!("SQL compilation error:\ninvalid function '{op}'").as_str()
                ),
                "{sql}"
            );
        }
        // A parenthesis between the signs is fine on Snowflake.
        for sql in ["select -(-5)", "select +(-5)", "select -(+5)"] {
            assert!(compile(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn parenthesized_plus_literal_is_typed_like_plus_literal() {
        assert_eq!(
            items("select +(5)")[0].expr,
            ConstExpr::Typed {
                value: Value::Number {
                    unscaled: 5,
                    scale: 0
                },
                ty: SfType::Number {
                    precision: 2,
                    scale: 0
                }
            }
        );
    }

    #[test]
    fn out_of_range_integer_literal_reports_its_position() {
        let err = compile("select 123456789012345678901234567890123456789").unwrap_err();
        assert_eq!(
            err.message,
            "SQL compilation error: Error line 1 at position 7\nInteger literal is out of representable range: 123456789012345678901234567890123456789"
        );
        let err = compile("select 1,\n  123456789012345678901234567890123456789").unwrap_err();
        assert!(
            err.message
                .starts_with("SQL compilation error: Error line 2 at position 2\n"),
            "{}",
            err.message
        );
    }

    #[test]
    fn numeric_literals_beyond_38_digits() {
        let it = items("select 1e38, 1e-38, 1.23456789012345678901234567890123456789, 1e400");
        let exprs: Vec<ConstExpr> = it.into_iter().map(|i| i.expr).collect();
        assert_eq!(
            exprs,
            [
                ConstExpr::Literal(Value::Float(1e38)),
                ConstExpr::Literal(Value::Float(1e-38)),
                ConstExpr::Literal(Value::Float(1.234_567_890_123_456_7)),
                ConstExpr::Literal(Value::Float(f64::INFINITY)),
            ]
        );
        // 38 digits still fit a NUMBER.
        assert_eq!(
            items("select 99999999999999999999999999999999999999")[0].expr,
            ConstExpr::Literal(Value::Number {
                unscaled: 99_999_999_999_999_999_999_999_999_999_999_999_999,
                scale: 0
            })
        );
        // An integer literal does not fall back to FLOAT: it is an error.
        for sql in [
            "select 123456789012345678901234567890123456789",
            "select -123456789012345678901234567890123456789",
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str()),
                ("001067", "42601"),
                "{sql}"
            );
        }
    }

    #[test]
    fn negating_a_non_number_is_left_to_the_engine() {
        for sql in ["select -'a'", "select -true", "select -current_user()"] {
            assert!(matches!(compiled(sql), Compiled::Query(_)), "{sql}");
        }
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
                retention_days: None,
            }
        );
        assert_eq!(
            compiled("create database if not exists \"MixedCase\""),
            Compiled::CreateDatabase {
                name: name(&["MixedCase"]),
                mode: CreateMode::IfNotExists,
                transient: false,
                comment: None,
                retention_days: None,
            }
        );
        assert_eq!(
            compile("create or replace database if not exists d")
                .unwrap_err()
                .code,
            "001004"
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
                    column: ColumnDef {
                        declared: Some("STRING".into()),
                        ..ColumnDef::new("STATUS", SfType::TEXT)
                    },
                    keys: Vec::new(),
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
        for (sql, roles) in [
            ("use secondary roles all", SecondaryRoles::All),
            ("USE SECONDARY ROLES NONE;", SecondaryRoles::None),
            (
                "use secondary roles r1, \"r 2\"",
                SecondaryRoles::List(vec!["R1".into(), "r 2".into()]),
            ),
        ] {
            assert_eq!(
                compiled(sql),
                Compiled::Use(UseTarget::SecondaryRoles(roles)),
                "{sql}"
            );
        }
        for sql in ["use secondary roles", "use secondary roles all, r1"] {
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
        assert_eq!(
            compiled("show databases like '%prod%' starts with 'P' limit 5"),
            Compiled::ShowDatabases(ShowFilter {
                like: Some("%prod%".into()),
                starts_with: Some("P".into()),
                limit: Some(5),
                after: None,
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
                history: false,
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
    fn bind_placeholders_get_positions() {
        let items = items("select ? as a, ?, :1 as c, (?) d");
        let binds: Vec<(usize, &str)> = items
            .iter()
            .map(|i| match &i.expr {
                ConstExpr::Bind {
                    position,
                    placeholder,
                } => (*position, placeholder.text.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(binds, [(1, "?"), (2, "?"), (1, ":1"), (3, "?")]);
        assert_eq!(items[1].name, "?");
        // `-?` is not a constant SELECT, so it goes to the engine with its bind.
        assert!(matches!(compiled("select -?"), Compiled::Query(_)));
    }

    #[test]
    fn bind_count_is_the_highest_position() {
        assert_eq!(bind_count("select 1"), 0);
        assert_eq!(bind_count("insert into t values (?, ?, ?)"), 3);
        assert_eq!(bind_count("select :2, :1, :2"), 2);
        assert_eq!(bind_count("select * from t where a = ? and b in (?, ?)"), 3);
        assert_eq!(bind_count("create table t (a int)"), 0);
        assert_eq!(bind_count("not sql at all ?"), 0);
        // A mark that is no placeholder, and ones that are written apart.
        assert_eq!(bind_count("select 'a?', '12:30', x::int from t"), 0);
        assert_eq!(bind_count("select 1 /* ? :2 */ -- ?"), 0);
        assert_eq!(bind_count("select v:a.b from t"), 0);
    }

    /// Leaving the statement unparsed answers as parsing it does.
    #[test]
    fn bind_count_is_as_the_parsed_statement_has_it() {
        for sql in [
            "select ?",
            "select :3",
            "select : 3",
            "select :/* c */2",
            "select : -- c\n 2",
            "select ':1', '?' from t",
            "select \"?\", $$:2$$ from t",
            "select x::int, v:a from t",
            "select v:1 from t",
            "select :a",
            "select ??",
            "select * from t where a = ? limit ?",
            "execute immediate 'select ?' using (a)",
            "insert into t values ('12:30', 'why?')",
            "insert into t values ('12:30', ?)",
        ] {
            let parsed = limits::parse(sql).map_or(0, |statements| {
                statements.iter().map(placeholder::count).max().unwrap_or(0)
            });
            assert_eq!(bind_count(sql), parsed, "{sql}");
        }
    }

    #[test]
    fn array_binding_is_for_one_row_inserts() {
        assert!(compiled("insert into t values (?, ?)").supports_array_binding());
        assert!(compiled("insert into t (a) values (:1)").supports_array_binding());
        assert!(!compiled("insert into t values (1), (2)").supports_array_binding());
        assert!(!compiled("insert into t select a from u").supports_array_binding());
        assert!(!compiled("select ?").supports_array_binding());
        assert!(!compiled("create table t (a int)").supports_array_binding());
    }

    #[test]
    fn commit_and_rollback_end_the_transaction() {
        assert_eq!(
            compiled("commit"),
            Compiled::EndTransaction { commit: true }
        );
        assert_eq!(
            compiled("COMMIT WORK"),
            Compiled::EndTransaction { commit: true }
        );
        assert_eq!(
            compiled("rollback"),
            Compiled::EndTransaction { commit: false }
        );
        assert_eq!(compile("begin").unwrap(), Compiled::Begin);
    }

    #[test]
    fn generic_create_with_properties_and_definition() {
        let Compiled::CreateObject {
            ty,
            name: n,
            mode,
            comment,
            properties,
            definition,
            ..
        } = compiled(
            "create or replace warehouse compute_wh warehouse_size = 'XSMALL' auto_suspend = 60 comment = 'etl';",
        )
        else {
            panic!("not generic")
        };
        assert_eq!(ty.name, "WAREHOUSE");
        assert_eq!(n, name(&["COMPUTE_WH"]));
        assert_eq!(mode, CreateMode::Replace);
        assert_eq!(comment.as_deref(), Some("etl"));
        assert_eq!(
            properties.get("WAREHOUSE_SIZE").map(String::as_str),
            Some("XSMALL")
        );
        assert_eq!(
            properties.get("AUTO_SUSPEND").map(String::as_str),
            Some("60")
        );
        assert_eq!(definition, None);

        let Compiled::CreateObject {
            ty,
            properties,
            definition,
            ..
        } = compiled("create secure view db.s.v comment='x' as select 1")
        else {
            panic!("not generic")
        };
        assert_eq!(ty.name, "VIEW");
        assert_eq!(
            properties.get("MODIFIERS").map(String::as_str),
            Some("SECURE")
        );
        assert_eq!(definition.as_deref(), Some("as select 1"));

        let Compiled::CreateObject { properties, .. } =
            compiled("create user bob password = 'hunter2' default_role = analyst")
        else {
            panic!("not generic")
        };
        assert_eq!(
            properties.get("PASSWORD").map(String::as_str),
            Some("********")
        );
        assert_eq!(
            properties.get("DEFAULT_ROLE").map(String::as_str),
            Some("ANALYST")
        );
    }

    /// The facts about a function or view that its text gives, without the
    /// `snowmock.` in front of their names, and its comment.
    fn facts(sql: &str) -> (Vec<String>, Option<String>) {
        let Compiled::CreateObject {
            properties,
            comment,
            ..
        } = compiled(sql)
        else {
            panic!("not generic")
        };
        let facts = properties
            .iter()
            .filter(|(k, _)| {
                use snowmock_catalog::routine::{COLUMNS, PARAMETERS, UNWRITTEN};
                ![COLUMNS, PARAMETERS, UNWRITTEN].contains(&k.as_str())
            })
            .filter_map(|(k, v)| Some(format!("{}={v}", k.strip_prefix("snowmock.")?)));
        (facts.collect(), comment)
    }

    #[test]
    fn a_function_keeps_the_types_and_defaults_of_its_parameters() {
        use snowmock_catalog::routine::{PARAMETERS, parameters};
        let Compiled::CreateObject { properties, .. } = compiled(
            "create function f(x number(10, 2), \"y z\" varchar(3) default 'it''s, \\\\ ok', v array default [1, (2)], \
             d int not null default 1 + 1) returns int as 'x'",
        ) else {
            panic!("not generic")
        };
        let found = parameters(&properties[PARAMETERS]);
        let found: Vec<_> = found
            .iter()
            .map(|p| (p.name.as_str(), p.ty.as_str(), p.default.as_deref()))
            .collect();
        assert_eq!(
            found,
            [
                ("X", "number(10, 2)", None),
                ("y z", "varchar(3)", Some("'it''s, \\\\ ok'")),
                ("V", "array", Some("[1, (2)]")),
                ("D", "int", Some("1 + 1")),
            ]
        );
    }

    #[test]
    fn the_text_of_a_function_says_what_it_is() {
        let (known, comment) = facts(
            "create function f(x int, \"y \"\"z\" string default 'a') returns int as 'x + 1'",
        );
        assert_eq!(
            known,
            [
                "arguments=(X NUMBER, y \"z VARCHAR)",
                "body=x + 1",
                "returns=NUMBER(38,0)",
                "types=(NUMBER, DEFAULT VARCHAR)"
            ]
        );
        assert_eq!(comment, None);
        let (known, comment) = facts(
            "create or replace secure function js(a float) returns varchar(10) not null \
             language javascript returns null on null input immutable memoizable \
             comment = 'c' as $$ return 'as'; $$",
        );
        assert_eq!(
            known,
            [
                "arguments=(A FLOAT)",
                "body= return 'as'; ",
                "language=JAVASCRIPT",
                "memoizable=TRUE",
                "null_call=FALSE",
                "returns=VARCHAR(10)",
                "types=(FLOAT)",
                "volatility=IMMUTABLE"
            ]
        );
        assert_eq!(comment.as_deref(), Some("c"));
        assert_eq!(
            facts(
                "create function t() returns table (a number, b varchar) language python \
                 runtime_version = '3.11' packages = ('numpy') handler = 'f' as 'x'"
            )
            .0,
            [
                "arguments=()",
                "body=x",
                "handler=f",
                "language=PYTHON",
                "packages=('numpy')",
                "returns=TABLE (A NUMBER, B VARCHAR)",
                "runtime_version=3.11",
                "types=()"
            ]
        );
        // A body without quotes, and types of several words.
        assert_eq!(
            facts(
                "create procedure p() returns double precision language sql strict \
                 execute as caller as begin return 1; end"
            )
            .0,
            [
                "arguments=()",
                "body=begin return 1; end",
                "execute_as=CALLER",
                "language=SQL",
                "null_call=FALSE",
                "returns=FLOAT",
                "types=()"
            ]
        );
        assert_eq!(
            facts("create function g() returns string as 'x'").0[2],
            "returns=VARCHAR(134217728)"
        );
        assert_eq!(
            facts(" create view v as\n select 1 ").0,
            ["text=create view v as\n select 1", "text_name=12:13"]
        );
    }

    /// Words that mean nothing are a syntax error where Snowflake's grammar was tried
    /// (recorded 2026-12-30, #1456).
    #[test]
    fn words_that_mean_nothing_are_a_syntax_error() {
        for sql in [
            "create stage s garbage",
            "create or replace stage s url = 's3://b/' garbage here",
            "create file format f type = csv garbage",
            "alter warehouse if exists w suspend garbage",
            "alter warehouse w suspend immediate",
            "alter warehouse w resume if garbage",
            "alter task t suspend garbage",
            "alter task t resume now",
            "alter pipe p refresh garbage",
            "alter stage s refresh garbage",
            "alter dynamic table d suspend garbage",
            "alter alert a resume garbage",
            "create network rule r type = host_port value_list = ('a:443') mode = egress garbage",
            "create password policy p password_min_length = 10 garbage",
            "create session policy p session_idle_timeout_mins = 60 garbage",
            "create image repository r garbage",
            "alter materialized view v suspend garbage",
            "alter compute pool p suspend garbage",
            "alter service s resume garbage",
            "alter external table t refresh garbage",
            // Recorded 2026-12-31.
            "alter warehouse w unset comment garbage",
            "alter warehouse w unset comment auto_suspend",
            "alter warehouse w unset comment,",
            "alter warehouse w unset",
            "alter stage s unset comment, tag t",
            "alter stage s unset tag t garbage",
            "alter stage s set tag t = 'v' garbage",
            "alter stage s set tag t = 'v' u = 'w'",
            "alter stage s set tag t = 'v',",
            "alter view v unset comment garbage",
            "alter sequence q unset tag t",
            "alter password policy p unset password_min_length password_max_length",
        ] {
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
        for sql in [
            "create stage s",
            "create stage s file_format = (type = csv) directory = (enable = true) comment = 'c';",
            "create stage s with tag (a = 'b') comment = 'c'",
            "create file format f type = csv, field_delimiter = ','",
            "alter warehouse w suspend",
            "alter warehouse w resume if suspended;",
            "alter warehouse w abort all queries",
            "alter task t suspend",
            "alter pipe p refresh prefix = 'a/' modified_after = '2026-01-01T00:00:00Z'",
            "alter stage s refresh subpath = 'a/'",
            "alter dynamic table d refresh copy session",
            "alter dynamic table d suspend recluster",
            "alter alert a resume",
            "create network rule r type = host_port value_list = ('a:443') mode = egress",
            "create password policy p password_min_length = 10 comment = 'c'",
            "create session policy p session_idle_timeout_mins = 60 allowed_secondary_roles = ()",
            "create image repository r encryption = (type = 'SNOWFLAKE_SSE')",
            "alter materialized view v resume recluster",
            "alter materialized view v suspend",
            "alter compute pool p suspend",
            "alter compute pool p stop all",
            "alter service s resume",
            "alter external table t refresh",
            "alter external table t refresh 'a/'",
            "alter external table t refresh $$a/$$",
            "alter external table t refresh $x",
            "alter pipe p refresh prefix = $p",
            "create external table t with location = @s file_format = (type = parquet)",
            "create warehouse w with auto_suspend = null warehouse_type = adaptive",
            "alter stage if exists s set tag d.s.t = 'v', u = 'w';",
            "alter stage s unset tag d.s.t, u",
            "alter user u unset password policy",
            "alter user u unset authentication policy",
            "alter warehouse w unset dcm project",
            "alter warehouse w unset comment, auto_suspend;",
            "alter application package p unset release directive d",
        ] {
            assert!(compile(sql).is_ok(), "{sql}: {:?}", compile(sql));
        }
    }

    /// The same for the statements of #1456 whose clauses aren't all `KEY = value`
    /// (recorded 2026-12-31).
    #[test]
    fn more_words_that_mean_nothing_are_a_syntax_error() {
        for sql in [
            "create authentication policy p comment = 'c' garbage",
            "create backup policy p schedule = '60 minute' garbage",
            "create contact c url = 'x' garbage",
            "create git repository g origin = 'https://x' api_integration = i garbage",
            "create database role r garbage",
            "create database role if not exists d.r comment = 'c' garbage",
            "create packages policy p language python garbage",
            "create packages policy p language python, allowlist = ('a')",
            "create backup policy p with retention lock, schedule = '1440 minute'",
            "create backup policy p with tag (a = 'b'), schedule = '1440 minute'",
            "alter user if exists u reset password garbage",
            "alter user u abort all queries garbage",
            "alter alert a modify condition exists (select 1) garbage",
            "alter external table t add files ('a') garbage",
            "alter external table t remove files ('a') garbage",
        ] {
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
        for sql in [
            "create authentication policy p authentication_methods = ('PASSWORD'), \
             client_types = ('ALL'), mfa_policy = (allowed_methods = ('PASSKEY')) comment = 'c'",
            "create backup policy p with tag (a = 'b') with retention lock \
             schedule = '1440 minute' expire_after_days = 1",
            "create backup policy p schedule = '1440 minute', comment = 'c'",
            "create contact c email_distribution_list = 'a@example.com', comment = 'c'",
            "create contact c users = ('u')",
            "create git repository g origin = 'https://x' api_integration = i \
             comment = 'c' with tag (a = 'b')",
            "create database role d.r comment = 'c';",
            "create packages policy p language python allowlist = ('numpy') blocklist = () \
             additional_creation_blocklist = () comment = 'c'",
            "alter user u reset password",
            "alter user u abort all queries;",
            "alter alert a modify condition exists (select 1)",
            "alter external table t add files ('a', 'b')",
            "alter external table t remove files ('a')",
        ] {
            assert!(compile(sql).is_ok(), "{sql}: {:?}", compile(sql));
        }
    }

    /// A tag is no property, also one with the name of one.
    #[test]
    fn unset_tag_unsets_no_property() {
        let sql = "alter stage s unset tag comment";
        let compiled = compile(sql).unwrap();
        let Compiled::AlterObject { action, .. } = compiled else {
            panic!("{sql}: {compiled:?}");
        };
        assert_eq!(action, ObjectAlter::Unset(Vec::new()), "{sql}");
    }

    /// Recorded 2026-12-31.
    #[test]
    fn a_tag_value_is_a_string() {
        for (value, code) in [("5", "001008"), ("abc", "391805"), ("null", "391805")] {
            let sql = format!("alter stage s set tag t = {value}");
            assert_eq!(compile(&sql).unwrap_err().code, code, "{sql}");
        }
        for value in ["'v'", "$$v$$", "?", "$v", ":1"] {
            let sql = format!("alter stage s set tag t = {value}");
            assert!(compile(&sql).is_ok(), "{sql}: {:?}", compile(&sql));
        }
    }

    /// Recorded 2026-12-31.
    #[test]
    fn a_secret_takes_no_words_that_mean_nothing_and_names_no_string() {
        let value = format!("{:p}", &0);
        let base = format!("create secret s type = generic_string secret_string = '{value}'");
        let tails = [
            "garbage".to_string(),
            "garbage here".to_string(),
            format!("'{value}'"),
            format!("$${value}$$"),
            format!("n'{value}'"),
            format!("\"{value}\""),
        ];
        for tail in &tails {
            let error = compile(&format!("{base} {tail}")).unwrap_err();
            assert_eq!(error.code, "001003", "{tail}");
            assert!(!error.message.contains(&value), "{error}");
        }
        for tail in ["", "comment = 'c'", ", comment = 'c'", "with tag (t = 'v')"] {
            let sql = format!("{base} {tail}");
            assert!(compile(&sql).is_ok(), "{sql}: {:?}", compile(&sql));
        }
        let with = "create secret s with type = generic_string secret_string = 'x'";
        let Compiled::CreateObject { properties, .. } = compile(with).unwrap() else {
            panic!("{with}");
        };
        assert_eq!(
            properties.get("TYPE").map(String::as_str),
            Some("GENERIC_STRING")
        );
    }

    #[test]
    fn properties_after_with_and_after_tags_are_read() {
        for (sql, comment) in [
            (
                "create warehouse w with warehouse_size = 'LARGE' comment = 'c'",
                "c",
            ),
            ("create stage s with tag (a = 'b') comment = 'd'", "d"),
            (
                "create packages policy p language python allowlist = ('a') comment = 'e'",
                "e",
            ),
            (
                "create backup policy p with retention lock comment = 'f'",
                "f",
            ),
        ] {
            let compiled = compile(sql).unwrap();
            let Compiled::CreateObject { comment: got, .. } = compiled else {
                panic!("{sql}");
            };
            assert_eq!(got.as_deref(), Some(comment), "{sql}");
        }
    }

    #[test]
    fn secure_is_set_and_unset() {
        for (sql, action) in [
            ("alter view v set secure", ObjectAlter::Secure(true)),
            ("alter view v unset secure", ObjectAlter::Secure(false)),
            (
                "alter function f(int) set secure",
                ObjectAlter::Secure(true),
            ),
        ] {
            let Compiled::AlterObject { action: found, .. } = compiled(sql) else {
                panic!("not generic")
            };
            assert_eq!(found, action, "{sql}");
        }
        assert_eq!(
            compile("alter view v set secure, comment = 'x'")
                .unwrap_err()
                .code,
            "001003"
        );
    }

    #[test]
    fn generic_signatures_and_longest_type_match() {
        let Compiled::CreateObject {
            ty,
            signature,
            definition,
            ..
        } = compiled(
            "create function add_one(x int, label string default 'a') returns int as 'x + 1'",
        )
        else {
            panic!("not generic")
        };
        assert_eq!(ty.name, "FUNCTION");
        assert_eq!(signature, "(NUMBER, VARCHAR)");
        assert_eq!(definition.as_deref(), Some("returns int as 'x + 1'"));
        let Compiled::DropObject { signature, .. } =
            compiled("drop function add_one(number, varchar)")
        else {
            panic!("not generic")
        };
        assert_eq!(signature, "(NUMBER, VARCHAR)");

        let Compiled::CreateObject { ty, .. } =
            compiled("create storage integration s3 type = external_stage")
        else {
            panic!("not generic")
        };
        assert_eq!(
            (ty.name, ty.storage_name()),
            ("STORAGE INTEGRATION", "INTEGRATION")
        );
    }

    #[test]
    fn generic_alter_drop_show_describe() {
        let alter = |sql| match compiled(sql) {
            Compiled::AlterObject { action, .. } => action,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            alter("alter warehouse w rename to w2"),
            ObjectAlter::RenameTo(name(&["W2"]))
        );
        assert_eq!(
            alter("alter warehouse w set warehouse_size = 'SMALL', comment = 'c'"),
            ObjectAlter::Set(
                [
                    ("COMMENT".into(), "c".into()),
                    ("WAREHOUSE_SIZE".into(), "SMALL".into())
                ]
                .into()
            )
        );
        assert_eq!(
            alter("alter warehouse w unset comment, auto_suspend"),
            ObjectAlter::Unset(vec!["COMMENT".into(), "AUTO_SUSPEND".into()])
        );
        assert_eq!(
            alter("alter warehouse if exists w suspend"),
            ObjectAlter::Other("suspend".into())
        );

        assert!(matches!(
            compiled("drop stage if exists s cascade"),
            Compiled::DropObject {
                if_exists: true,
                ..
            }
        ));
        assert!(matches!(
            compiled("undrop tag a.b.t"),
            Compiled::UndropObject { .. }
        ));
        assert!(matches!(
            compiled("desc file format ff"),
            Compiled::DescribeObject { .. }
        ));
        let Compiled::ShowObjects { ty, scope, filter } =
            compiled("show terse file formats like 'csv%' in schema raw starts with 'CSV' limit 3")
        else {
            panic!("not show")
        };
        assert_eq!(ty.name, "FILE FORMAT");
        assert_eq!(scope, ShowScope::Schema(name(&["RAW"])));
        assert_eq!(filter.limit, Some(3));
        assert!(matches!(
            compiled("show warehouses"),
            Compiled::ShowObjects {
                scope: ShowScope::Default,
                ..
            }
        ));
    }

    // Recorded on a real account (#98, #115).
    #[test]
    fn show_without_a_scope_clause_rejects_in() {
        assert!(matches!(
            compiled("show event routing tables like 'x%'"),
            Compiled::ShowObjects {
                scope: ShowScope::Default,
                ..
            }
        ));
        for (sql, line, position) in [
            ("show event routing tables in account", 1, 29),
            ("show event routing tables in database", 1, 29),
            ("show event routing tables in database d", 1, 29),
            ("show event routing tables in schema d.s", 1, 29),
            ("show event routing tables in d", 1, 29),
            ("show event routing tables like 'X%' in account", 1, 39),
            ("show event routing tables\n  in account", 2, 5),
            ("show event routing tables  in account", 1, 30),
            // Positions count the text as written, escapes included.
            (r"show event routing tables like 'a\\b' in account", 1, 41),
            (r"show event routing tables like 'a\nb' in account", 1, 41),
            ("show event routing tables like 'it''s' in account", 1, 42),
            // Characters, not bytes.
            ("show event routing tables like 'éé' in account", 1, 39),
            ("show event routing tables\t-- note\n in account", 2, 4),
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str(), err.message),
                (
                    "000904",
                    "42000",
                    format!(
                        "SQL compilation error: error line {line} at position {position}\ninvalid identifier 'TOK_IN'"
                    )
                ),
                "{sql}"
            );
        }
        let err = compile("show event routing tables in").unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.message.as_str()),
            (
                "001003",
                "SQL compilation error:\nsyntax error line 1 at position 28 unexpected '<EOF>'."
            )
        );
        // Types whose SHOW has a scope clause keep it.
        assert!(matches!(
            compiled("show warehouses in account"),
            Compiled::ShowObjects {
                scope: ShowScope::Account,
                ..
            }
        ));
    }

    // Recorded on a real account (#132).
    #[test]
    fn show_event_routing_tables_rejects_starts_with_and_limit() {
        for (sql, position) in [
            ("show event routing tables starts with 'X'", 38),
            ("show event routing tables like 'x%' starts with 'X'", 48),
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str(), err.message),
                (
                    "000904",
                    "42000",
                    format!(
                        "SQL compilation error: error line 1 at position {position}\ninvalid identifier 'TOK_STARTS_WITH'"
                    )
                ),
                "{sql}"
            );
        }
        let err = compile("show event routing tables limit 5").unwrap_err();
        assert_eq!(
            (
                err.code.as_str(),
                err.sqlstate.as_str(),
                err.message.as_str()
            ),
            (
                "002003",
                "02000",
                "SQL compilation error:\nEvent Routing Table 'LIMIT' does not exist or not authorized."
            )
        );
        // Other types keep both filters.
        assert!(matches!(
            compiled("show warehouses starts with 'a' limit 5"),
            Compiled::ShowObjects { .. }
        ));
    }

    #[test]
    fn show_parameters_scopes() {
        assert_eq!(
            compiled("show parameters"),
            Compiled::ShowParameters {
                scope: ParamScope::Session,
                filter: ShowFilter::default()
            }
        );
        let Compiled::ShowParameters { scope, filter } =
            compiled("show parameters like '%timeout%' in warehouse \"wh\"")
        else {
            panic!("not show parameters")
        };
        assert_eq!(scope, ParamScope::Warehouse(name(&["wh"])));
        assert_eq!(filter.like.as_deref(), Some("%timeout%"));
        assert!(matches!(
            compiled("show parameters for user bob"),
            Compiled::ShowParameters {
                scope: ParamScope::User(Some(_)),
                ..
            }
        ));
        assert!(matches!(
            compiled("show parameters in user"),
            Compiled::ShowParameters {
                scope: ParamScope::User(None),
                ..
            }
        ));
        assert!(matches!(
            compiled("show parameters in account"),
            Compiled::ShowParameters {
                scope: ParamScope::Account,
                ..
            }
        ));
        assert_eq!(
            compile("show parameters in database d").unwrap_err().code,
            "SNOWMOCK-0001"
        );
    }

    #[test]
    fn generic_errors_and_fallthrough() {
        // UNDROP is not documented for warehouses.
        assert_eq!(compile("undrop warehouse w").unwrap_err().code, "001003");
        assert_eq!(compile("create warehouse a.b").unwrap_err().code, "002003");
        assert_eq!(compile("drop stage s extra").unwrap_err().code, "001003");
        // Tables, databases and schemas keep their typed path.
        assert!(matches!(
            compiled("create table t (a int)"),
            Compiled::CreateTable { .. }
        ));
        assert!(matches!(
            compiled("show tables"),
            Compiled::ShowTables { .. }
        ));
        assert!(matches!(compiled("drop database d"), Compiled::Drop { .. }));
    }

    /// `CLONE` is no clause where it is a table's name.
    #[test]
    fn clone_as_a_table_name_compiles() {
        for sql in [
            "create table d..clone (a int)",
            "create table d..t like d..clone",
            "create table t like clone",
        ] {
            assert!(compile(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn unsupported_variants_say_so() {
        for sql in [
            "show databases history",
            "grant database role d.r to share s",
        ] {
            assert_eq!(compile(sql).unwrap_err().code, "SNOWMOCK-0001", "{sql}");
        }
    }

    #[test]
    fn table_queries_and_inserts_compile() {
        assert!(matches!(compiled("select a from t"), Compiled::Query(_)));
        let Compiled::Insert {
            table,
            columns,
            source,
        } = compiled("insert into raw.t (a, \"b\") values (1, 'x'), (2, null)")
        else {
            panic!("not an insert")
        };
        assert_eq!(table, name(&["RAW", "T"]));
        assert_eq!(columns, ["A", "b"]);
        assert!(source.is_values());
        assert!(matches!(
            compiled("insert into t select * from u"),
            Compiled::Insert { .. }
        ));
        let Compiled::InsertOverwrite { table, columns, .. } =
            compiled("insert overwrite into t (a) select a from t")
        else {
            panic!("not an insert overwrite")
        };
        assert_eq!((table, columns), (name(&["T"]), vec!["A".to_string()]));
        for sql in [
            "insert overwrite t values (1)",
            "insert overwrite table t values (1)",
            "insert t values (1)",
            "insert into table t values (1)",
        ] {
            // Recorded: `INTO`, and no `TABLE`.
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
        for (sql, position) in [
            ("insert into t by name select 1 as a", 14),
            ("insert overwrite into t by name select 1 as a", 24),
            ("insert into t (a, b) by name select 1 as a, 2 as b", 21),
            ("insert into t by name values (1)", 14),
            ("insert into \"by\" by name select 1 as a", 17),
        ] {
            let error = compile(sql).unwrap_err();
            assert_eq!(
                (error.code.as_str(), error.sqlstate.as_str()),
                ("001003", "42000")
            );
            assert_eq!(
                error.message,
                format!(
                    "SQL compilation error:\nsyntax error line 1 at position {position} unexpected 'by'."
                ),
                "{sql}"
            );
        }
    }

    #[test]
    fn create_table_as_select_keeps_the_query() {
        let Compiled::CreateTableAs {
            name: table,
            mode,
            kind,
            columns,
            comment,
            query,
            ..
        } = compiled(
            "create or replace transient table raw.t comment = 'c' as select a, b + 1 as c from u",
        )
        else {
            panic!("not a CTAS")
        };
        assert_eq!(table, name(&["RAW", "T"]));
        assert_eq!(mode, CreateMode::Replace);
        assert_eq!(kind, TableKind::Transient);
        assert_eq!(columns, [""; 0]);
        assert_eq!(comment.as_deref(), Some("c"));
        assert_eq!(query.tables(), [name(&["U"])]);
        assert_eq!(
            query.render(&|n| n.clone()),
            "SELECT \"A\" AS \"A\", \"B\" + 1 AS \"C\" FROM \"U\""
        );
        // A list of names renames the query's columns.
        let Compiled::CreateTableAs { columns, mode, .. } =
            compiled("create table if not exists t (x, \"y\") as select 1, 2")
        else {
            panic!("not a CTAS")
        };
        assert_eq!(columns, ["X", "y"]);
        assert_eq!(mode, CreateMode::IfNotExists);
        assert!(matches!(
            compiled("create table t comment = 'c' as (select * from u)"),
            Compiled::CreateTableAs { .. }
        ));
    }

    #[test]
    fn create_table_as_select_needs_a_name_for_every_column() {
        for sql in [
            "create table t as select 1",
            "create table t as select a, a + 1 from u",
            "create table t as (select upper(a) from u)",
            "create table t as with c as (select a from u) select a || 'x' from c",
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str()),
                ("002022", "42601"),
                "{sql}: {err}"
            );
        }
        for sql in [
            "create table t as select 1 as a, (b), u.c, * from u",
            "create table t (a) as select 1",
            "create table t(a , \"b\")as select 1, 2",
            "create table t as select * from values (1, 2)",
            // The names of a set operation do as they are.
            "create table t as select count(*) from u union all select 1 as n",
            "create table t as select 1 union all select 2",
        ] {
            assert!(
                matches!(compiled(sql), Compiled::CreateTableAs { .. }),
                "{sql}"
            );
        }
        let err = compile("create table t (a, A) as select 1, 2").unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("002025", "42S21")
        );
    }

    #[test]
    fn create_table_as_select_with_types_defines_the_columns() {
        // As dbt writes a model with a contract.
        let Compiled::CreateTableAs {
            columns,
            definitions,
            constraints,
            query,
            ..
        } = compiled(
            "create or replace transient table db.s.t (id integer not null, \"n\" varchar(5), \
             primary key (id)) as (select id, n from (select 1 as id, 'a' as n) as model_subq)",
        )
        else {
            panic!("not a CTAS")
        };
        assert_eq!(columns, ["ID", "n"]);
        assert_eq!(definitions[0].ty, SfType::INTEGER);
        assert!(definitions[0].primary_key && !definitions[0].nullable);
        assert_eq!(definitions[1].ty, SfType::Varchar { length: 5 });
        assert_eq!(constraints.len(), 1);
        assert!(query.render(&|n| n.clone()).contains("SELECT \"ID\""));
        // The list names the columns, so the query needn't.
        let Compiled::CreateTableAs { definitions, .. } =
            compiled("create table t (a int) as select b + 1 from u")
        else {
            panic!("not a CTAS")
        };
        assert_eq!(definitions.len(), 1);
        for (sql, code) in [
            ("create table t (a int, a int) as select 1, 2", "002025"),
            (
                "create table t (a int, primary key (b)) as select 1",
                "000904",
            ),
        ] {
            assert_eq!(compile(sql).unwrap_err().code, code, "{sql}");
        }
    }

    /// The query of a CTAS, written out for the engine.
    fn ctas(sql: &str) -> (Vec<String>, String) {
        match compiled(sql) {
            Compiled::CreateTableAs { columns, query, .. } => {
                (columns, query.render(&|n| n.clone()))
            }
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn only_the_list_after_the_table_name_names_the_columns_of_a_ctas() {
        for (sql, rendered) in [
            (
                "create table t as select max(id) as m from orders",
                "SELECT max(\"ID\") AS \"M\" FROM \"ORDERS\"",
            ),
            (
                "create table t as select upper(customer) as c from orders",
                "SELECT upper(\"CUSTOMER\") AS \"C\" FROM \"ORDERS\"",
            ),
            (
                "create table t as select (id) as b from orders",
                "SELECT (\"ID\") AS \"B\" FROM \"ORDERS\"",
            ),
            (
                "create table t as with c (x) as (select 1) select x + 1 as y from c",
                "WITH \"C\" (\"X\") AS (SELECT snowmock_digits(1, 1) AS \"1\") SELECT \"X\" + 1 AS \"Y\" FROM \"C\"",
            ),
            (
                "create table if not exists db.s.t comment = 'c' as (select (a) as b from u)",
                "(SELECT (\"A\") AS \"B\" FROM \"U\")",
            ),
        ] {
            assert_eq!(ctas(sql), (vec![], rendered.to_string()), "{sql}");
        }
        // The list, with clauses between it and the query.
        for sql in [
            "create table t (x, \"y\") as select (a) as b, c from u",
            "create or replace temp table db.s.\"t\"(x,\"y\")comment='c' as select (a) as b, c from u",
            "create table if not exists t\n(x\n, \"y\") comment = '(z) as' as select (a) as b, c from u",
        ] {
            let (columns, rendered) = ctas(sql);
            assert_eq!(columns, ["X", "y"], "{sql}");
            assert_eq!(
                rendered, "SELECT (\"A\") AS \"B\", \"C\" AS \"C\" FROM \"U\"",
                "{sql}"
            );
        }
        // After comments, as tools send them.
        for sql in [
            "/* dbt */ create table t (x, y) as select 1, 2",
            "/*/ dbt */ create table t (x, y) as select 1, 2",
            "-- one\n // two\n /* three */ create table t (x, y) as select 1, 2",
        ] {
            assert_eq!(ctas(sql).0, ["X", "Y"], "{sql}");
        }
        // No query: the parser reports the list.
        for sql in ["create table t (a, b)", "create table t (a) like u"] {
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
    }

    #[test]
    fn the_text_of_a_ctas_stays_as_written_around_the_list_of_names() {
        // Blanks take the place of the list: nothing else moves or changes.
        let sql = "create table t (a,\n \"b\u{e9}\") as select 'it''s', '\\\\d' -- (x) as\n from u";
        let Some(CtasList::Names(text, names)) = ctas_list::ctas_list(sql) else {
            panic!("no list of names: {sql}");
        };
        assert_eq!(names, ["A", "b\u{e9}"]);
        assert_eq!(
            text,
            "create table t    \n       as select 'it''s', '\\\\d' -- (x) as\n from u"
        );
        assert_eq!(text.chars().count(), sql.chars().count());
        let (columns, rendered) = ctas(sql);
        assert_eq!(columns, ["A", "b\u{e9}"]);
        assert_eq!(
            rendered,
            "SELECT 'it''s' AS \"'IT''S'\", '\\\\d' AS \"'\\\\D'\" FROM \"U\""
        );
        // An error after the list is where it is in the statement.
        let listed = compile("create table t (a,\n b) as select 1,\n 2 +").unwrap_err();
        let blank = compile("create table t    \n    as select 1,\n 2 +").unwrap_err();
        assert_eq!(listed, blank);
    }

    #[test]
    fn a_view_definition_is_the_text_as_written() {
        for (sql, expected, literal) in [
            (
                "create view v as select 'it''s' as a",
                "as select 'it''s' as a",
                "SELECT 'it''s' AS \"A\"",
            ),
            (
                "create view v (x) comment = 'c' as select regexp_replace(note, '\\\\d+', '') from t ; ",
                "(x) comment = 'c' as select regexp_replace(note, '\\\\d+', '') from t",
                "(\"NOTE\", '\\\\d+', '')",
            ),
            (
                "create view v as\n  select 'a'' , note from orders --' as x\n  from \"c\"\"d\" -- end\n",
                "as\n  select 'a'' , note from orders --' as x\n  from \"c\"\"d\"",
                "SELECT 'a'' , note from orders --' AS \"X\" FROM \"c\"\"d\"",
            ),
            (
                "create view v as select $$it's$$ a, 'é\\'' b, 1e3 c",
                "as select $$it's$$ a, 'é\\'' b, 1e3 c",
                "'é''' AS \"B\"",
            ),
        ] {
            let Compiled::CreateObject { definition, .. } = compiled(sql) else {
                panic!("{sql}: not a view")
            };
            assert_eq!(definition.as_deref(), Some(expected), "{sql}");
            // Read back, the query is the text after AS, again as written.
            let rendered = view_definition(expected)
                .unwrap()
                .query
                .render(&|n| n.clone());
            assert!(rendered.contains(literal), "{sql}: {rendered}");
        }
        // A definition that an earlier version stored with its literals
        // written out wrongly is an error when read, never more.
        let damaged = view_definition("as select 'it's' as a").unwrap_err();
        assert_eq!(damaged.code, "001003");
    }

    #[test]
    fn create_table_like_names_its_source() {
        assert_eq!(
            compiled("create temporary table t like db.s.u"),
            Compiled::CreateTableLike {
                name: name(&["T"]),
                mode: CreateMode::Fail,
                kind: TableKind::Temporary,
                comment: None,
                source: name(&["DB", "S", "U"]),
            }
        );
    }

    #[test]
    fn create_table_forms_snowmock_cannot_run_are_rejected() {
        for sql in [
            "create table t (a int) like u",
            "create table t with tag (x = 'y') as select 1 as a",
            // Clauses that would be dropped without a word.
            "create table t max_data_extension_time_in_days = 1 as select 1 a",
            "create table t default_ddl_collation = 'de' as select 1 a",
            "create table t with storage lifecycle policy p on (a) as select 1 a",
            "create table t like u change_tracking = true",
            "create table t like u max_data_extension_time_in_days = 1",
            "create table t like u default_ddl_collation = 'de'",
            "create table t like u enable_schema_evolution = true",
            "create table t like u with storage lifecycle policy p on (a)",
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(err.code, "SNOWMOCK-0001", "{sql}: {err}");
        }
        for sql in [
            "create or replace table if not exists t as select 1 a",
            "create or replace view if not exists v as select 1 a",
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str()),
                ("001004", "0A000"),
                "{sql}: {err}"
            );
        }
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
