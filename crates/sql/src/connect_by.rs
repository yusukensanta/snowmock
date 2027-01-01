//! `START WITH … CONNECT BY`, as a recursive `WITH` query (#661).
//!
//! [`rewrite`] turns a hierarchy over one table into a recursion that the
//! engine runs, after [`join`] has made a join such a table:
//!
//! ```sql
//! WITH RECURSIVE h AS (
//!   SELECT t.*, 1, <path> FROM t WHERE <start>
//!   UNION ALL
//!   SELECT t.*, p.level + 1, <path> FROM h p JOIN t ON t.parent = p.id
//! )
//! SELECT … FROM h t WHERE … ORDER BY …
//! ```
//!
//! Each hierarchy of a statement has its own names. Those of the branches of a
//! set operation have their `WITH` queries in the query of that operation.
//!
//! An `ORDER BY` of more than the result's names sorts a query around the last
//! one, which so reads the result only.
//!
//! The path of a row has the values that `PRIOR` reads of it and of its
//! ancestors. A value that comes again would give the same children again,
//! without an end, so [`PATH_FUNCTION`] fails for it.

mod items;
mod join;
mod join_names;

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use crate::walk::VisitMut;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    BinaryOperator, ConnectByKind, Cte, ExcludeSelectItem, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, GroupByExpr, Ident, InTarget, ObjectName, ObjectNamePart,
    OrderByKind, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetOperator,
    SetQuantifier, Statement, TableAlias, TableFactor, TableWithJoins, UnaryOperator, Value,
    VisitorMut, WildcardAdditionalOptions, With,
};
use sqlparser::tokenizer::Token;

use crate::aliases::{Kind, is_aggregate};
use crate::ambiguous::date_part;
use crate::limits;
use crate::literals::Tokenizer;
use crate::query::{call, canon_ident};
use crate::source::{OnDemand, computed_name};

/// The engine function that adds the values of a row to its path, and fails
/// when they are on it already. Its arguments are the path and the values.
pub const PATH_FUNCTION: &str = "snowmock_connect_path";

const LEVEL: &str = "LEVEL";
/// The columns that the recursion adds. A control character, which no table's
/// column has in its name, keeps them apart from the table's.
const LEVEL_COLUMN: &str = "\u{1d}LEVEL";
const PATH_COLUMN: &str = "\u{1d}PATH";
/// The names of the recursion and of the rows before, in its step.
const RECURSION: &str = "__SNOWMOCK_HIERARCHY";
const PARENT: &str = "__SNOWMOCK_PRIOR";
/// The recursion's name when the SELECT list has an aggregate: the names of the
/// result may repeat then, which `unnamed.rs` refuses for the other name.
const AGGREGATED: &str = "__SNOWMOCK_HIERARCHY_AGGREGATED";
/// The `WITH` query of the rows of the `FROM`.
pub(crate) const SOURCE: &str = "\u{1d}SOURCE";
/// The query around the hierarchy, for an `ORDER BY` of an expression.
const RESULT: &str = "\u{1d}RESULT";
/// The alias of a subquery without one.
const SUBQUERY: &str = "\u{1d}SUBQUERY";

/// Writes each query of `statement` that has `CONNECT BY` as a recursion.
///
/// # Errors
/// `000904` where Snowflake fails so, and `SNOWMOCK-0001` for a form that
/// isn't supported.
pub(crate) fn rewrite(statement: &mut Statement, sql: &str) -> SfResult<()> {
    // The parser drops a `CONNECT_BY_ROOT` in front of a `*`.
    if let Some(error) = root_of_star(sql) {
        return Err(error);
    }
    // The rewrite moves and repeats parts of the statement, so each `?` gets its
    // number while they are in the order of the text.
    if crate::walk::Visit::visit(statement, &mut Hierarchies).is_break() {
        crate::merge::number_placeholders(statement);
    }
    let mut rewrite = Rewrite {
        source: OnDemand::of(sql),
        count: 0,
        error: None,
    };
    let _ = VisitMut::visit(statement, &mut rewrite);
    rewrite.error.map_or(Ok(()), Err)
}

/// What Snowflake fails a `CONNECT_BY_ROOT` in front of a `*` with, where that
/// `*` is all the columns (recorded 2026-12-31 and 2027-01-01). In
/// `connect_by_root * 2` the `*` multiplies.
fn root_of_star(sql: &str) -> Option<SfError> {
    const WORD: &str = "CONNECT_BY_ROOT";
    // Few statements have the word, and only they are read into tokens.
    let written = sql.as_bytes().windows(WORD.len());
    if !written
        .into_iter()
        .any(|w| w.eq_ignore_ascii_case(WORD.as_bytes()))
    {
        return None;
    }
    let mut tokens = Tokenizer::new(sql).tokenize().ok()?;
    tokens.retain(|token| !matches!(token, Token::Whitespace(_)));
    let is = |token: Option<&Token>, word: &str| {
        matches!(token, Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    };
    let of_star = || syntax("CONNECT BY has no CONNECT_BY_ROOT of *");
    (0..tokens.len())
        .filter(|at| is(tokens.get(*at), WORD))
        .find_map(|at| {
            // `(*)` makes it a call, of a function that there isn't.
            if tokens.get(at + 1..at + 4) == Some(&[Token::LParen, Token::Mul, Token::RParen]) {
                return Some(SfError::new(
                    "002139",
                    "02000",
                    format!("SQL compilation error:\nUnknown function {WORD}."),
                ));
            }
            // Behind the names of a qualified `*`.
            let mut star = at + 1;
            while matches!(tokens.get(star), Some(Token::Word(_)))
                && tokens.get(star + 1) == Some(&Token::Period)
            {
                star += 2;
            }
            if tokens.get(star) != Some(&Token::Mul) {
                return None;
            }
            let next = tokens.get(star + 1);
            let ends = matches!(
                next,
                None | Some(Token::Comma | Token::RParen | Token::SemiColon)
            ) || is(next, "FROM");
            // Options are a wildcard's only where an item of a SELECT list
            // starts: elsewhere the `*` multiplies a column `CONNECT_BY_ROOT`.
            let item = at.checked_sub(1).is_some_and(|before| {
                let before = tokens.get(before);
                before == Some(&Token::Comma)
                    || ["SELECT", "DISTINCT", "ALL"]
                        .iter()
                        .any(|word| is(before, word))
            });
            // What an option lists: a name or a bracket.
            let listed = match tokens.get(star + 2) {
                Some(Token::LParen) => true,
                after @ Some(Token::Word(_)) => !is(after, "FROM") && !is(after, "AS"),
                _ => false,
            };
            let excludes = item && is(next, "EXCLUDE") && listed;
            let options = excludes
                || item && (is(next, "REPLACE") || is(next, "RENAME")) && listed
                || item
                    && is(next, "ILIKE")
                    && matches!(tokens.get(star + 2), Some(Token::SingleQuotedString(_)));
            // Without a table's name the `*` before `EXCLUDE` multiplies a
            // column `CONNECT_BY_ROOT` by a column `EXCLUDE`.
            if excludes && star == at + 1 {
                return Some(SfError::new(
                    "000904",
                    "42000",
                    format!("SQL compilation error:\ninvalid identifier '{WORD}'"),
                ));
            }
            (ends || options).then(of_star)
        })
}

/// Without `CONNECT BY`, an item that is `CONNECT_BY_ROOT` of a column is that
/// column, named as the column (recorded 2026-12-31). Snowflake refuses it
/// anywhere else, which the parts that read the query do.
fn without_root(item: &mut SelectItem) {
    let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) = item else {
        return;
    };
    let Expr::Prefixed { prefix, value } = expr else {
        return;
    };
    if !prefix.value.eq_ignore_ascii_case("CONNECT_BY_ROOT") {
        return;
    }
    let mut column = value.as_ref();
    while let Expr::Nested(inner) = column {
        column = inner;
    }
    match column {
        Expr::Identifier(id) if !is_niladic(id) => *expr = column.clone(),
        Expr::CompoundIdentifier(_) => *expr = column.clone(),
        _ => {}
    }
}

/// Finds a SELECT with `CONNECT BY`.
struct Hierarchies;

impl sqlparser::ast::Visitor for Hierarchies {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        if select.connect_by.is_empty() {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }
}

struct Rewrite<'a> {
    source: OnDemand<'a>,
    count: usize,
    error: Option<SfError>,
}

impl VisitorMut for Rewrite<'_> {
    type Break = ();

    fn post_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        if select.connect_by.is_empty() {
            select.projection.iter_mut().for_each(without_root);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let done = match &*query.body {
            SetExpr::Select(select) if !select.connect_by.is_empty() => self.hierarchy(query),
            SetExpr::SetOperation { .. } => self.branches(query),
            _ => Ok(()),
        };
        match done {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => {
                self.error = Some(error);
                ControlFlow::Break(())
            }
        }
    }
}

impl Rewrite<'_> {
    fn hierarchy(&mut self, query: &mut Query) -> SfResult<()> {
        self.count += 1;
        hierarchy(query, self.count, &self.source)
    }

    /// The hierarchies of the branches of a set operation. A branch in
    /// parentheses is a query, which has been seen.
    fn branches(&mut self, query: &mut Query) -> SfResult<()> {
        if !has_branch(&query.body) {
            return Ok(());
        }
        // The body is taken out, so that a branch's copy of the query is
        // without the other branches.
        let empty = Box::new(SetExpr::Select(Box::new(part_of_nothing()?)));
        let mut body = std::mem::replace(&mut query.body, empty);
        let mut ctes = Vec::new();
        let done = self.branch(&mut body, query, &mut ctes);
        query.body = body;
        done?;
        add_ctes(query, ctes);
        Ok(())
    }

    fn branch(&mut self, body: &mut SetExpr, of: &Query, ctes: &mut Vec<Cte>) -> SfResult<()> {
        match body {
            SetExpr::SetOperation { left, right, .. } => {
                self.branch(left, of, ctes)?;
                self.branch(right, of, ctes)
            }
            SetExpr::Select(select) if !select.connect_by.is_empty() => {
                let mut alone = of.clone();
                alone.with = None;
                alone.order_by = None;
                alone.limit_clause = None;
                alone.fetch = None;
                *alone.body = SetExpr::Select(select.clone());
                self.hierarchy(&mut alone)?;
                ctes.extend(alone.with.into_iter().flat_map(|with| with.cte_tables));
                *body = *alone.body;
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Whether a branch of `body`, not one in parentheses, has `CONNECT BY`.
fn has_branch(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => !select.connect_by.is_empty(),
        SetExpr::SetOperation { left, right, .. } => has_branch(left) || has_branch(right),
        _ => false,
    }
}

/// A SELECT that stands where one is taken out.
fn part_of_nothing() -> SfResult<Select> {
    let mut statements = limits::parse("SELECT 1")?;
    let Some(Statement::Query(query)) = statements.pop() else {
        return Err(SfError::internal("no SELECT"));
    };
    match *query.body {
        SetExpr::Select(select) => Ok(*select),
        _ => Err(SfError::internal("no SELECT")),
    }
}

/// Adds `ctes`, recursions among them, to the `WITH` of `query`.
fn add_ctes(query: &mut Query, ctes: Vec<Cte>) {
    match &mut query.with {
        Some(with) => {
            with.recursive = true;
            with.cte_tables.extend(ctes);
        }
        None => {
            query.with = Some(With {
                with_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
                recursive: true,
                cte_tables: ctes,
            });
        }
    }
}

/// Whether `name` is that of a recursion, whose names may repeat or not.
pub(crate) fn is_any_recursion(name: &str) -> bool {
    name.starts_with(RECURSION)
}

pub(crate) use items::HIDDEN_COLUMN;

/// Whether `name` is that of a recursion whose result's names mustn't repeat.
pub(crate) fn is_recursion(name: &str) -> bool {
    name.strip_prefix(RECURSION).is_some_and(|rest| {
        rest.is_empty()
            || rest
                .strip_prefix('_')
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Finds a query that was rewritten as a hierarchy.
struct Rewritten;

impl sqlparser::ast::Visitor for Rewritten {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let recursion = query.with.iter().any(|with| {
            with.cte_tables
                .iter()
                .any(|cte| cte.alias.name.value.starts_with(RECURSION))
        });
        if recursion {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

fn unsupported(what: &str) -> SfError {
    SfError::not_supported(format!("CONNECT BY {what}"))
}

fn invalid(name: &str) -> SfError {
    SfError::new(
        "000904",
        "42000",
        format!("SQL compilation error:\ninvalid identifier '{name}'"),
    )
}

/// `001003` for a clause that Snowflake's grammar has no place for in a
/// hierarchical query.
fn syntax(what: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error: {what}."),
    )
}

/// `001109` for a condition that never reads the row before.
fn no_prior() -> SfError {
    SfError::new(
        "001109",
        "42601",
        "SQL compilation error:\nPRIOR keyword is missing in Connect By statement.",
    )
}

/// `001108` for a condition that is no comparison with the row before as a
/// whole.
fn invalid_statement() -> SfError {
    SfError::new(
        "001108",
        "42601",
        "SQL compilation error:\ninvalid Connect By statement.",
    )
}

/// Whether the whole of a condition that has `PRIOR` is a `NOT`, a `BETWEEN`, a
/// test for `NULL`, a `CASE` or one of some functions, which Snowflake refuses
/// (recorded 2026-12-31). Beside another condition, by `AND` or `OR`, or as a
/// side of a comparison, each of them runs there.
fn is_no_connection(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_no_connection(inner),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            ..
        }
        | Expr::Between { .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::Case { .. } => true,
        Expr::Function(function) => ["IFF", "EQUAL_NULL", "NVL", "BOOLOR"]
            .iter()
            .any(|name| function.name.to_string().eq_ignore_ascii_case(name)),
        _ => false,
    }
}

fn canonical(id: &Ident) -> String {
    let mut id = id.clone();
    canon_ident(&mut id);
    id.value
}

fn quoted(name: &str) -> Ident {
    Ident::with_quote('"', name)
}

fn column(table: &str, name: &str) -> Expr {
    Expr::CompoundIdentifier(vec![quoted(table), quoted(name)])
}

/// The table of the `FROM`: what the query calls it, and what reads its rows.
struct Table {
    factor: TableFactor,
    alias: String,
}

/// The one source of the `FROM`, a table or a subquery, and its alias.
fn source_of(select: &Select) -> SfResult<(TableFactor, String)> {
    let [TableWithJoins { relation, joins }] = select.from.as_slice() else {
        return Err(unsupported("over more than one table"));
    };
    if !joins.is_empty() {
        return Err(unsupported("over a join; put it in a subquery"));
    }
    let (alias, default) = match relation {
        TableFactor::Table {
            name,
            alias,
            args: None,
            sample: None,
            ..
        } => {
            let last = name.0.last().and_then(ObjectNamePart::as_ident);
            (alias, last.map(canonical))
        }
        TableFactor::Derived {
            lateral: false,
            subquery,
            alias,
            sample: None,
        } => {
            // The recursion reads it twice, and these can then give other rows.
            if crate::walk::Visit::visit(&**subquery, &mut Cuts).is_break() {
                return Err(unsupported(
                    "over a subquery with LIMIT, TOP, FETCH or SAMPLE",
                ));
            }
            (alias, Some(SUBQUERY.to_string()))
        }
        _ => return Err(unsupported("over anything but a table or a subquery")),
    };
    let alias = alias
        .as_ref()
        .map(|a| canonical(&a.name))
        .or(default)
        .ok_or_else(|| unsupported("over this table"))?;
    let mut factor = relation.clone();
    // A table's alias is that of what reads its rows, unless it renames the
    // columns, which is done where they are read.
    if let TableFactor::Table { alias, .. } = &mut factor
        && alias.as_ref().is_some_and(|a| a.columns.is_empty())
    {
        *alias = None;
    }
    Ok((factor, alias))
}

/// Finds what gives only some of a query's rows.
struct Cuts;

impl sqlparser::ast::Visitor for Cuts {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if query.limit_clause.is_some() || query.fetch.is_some() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        if select.top.is_some() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Table {
                sample: Some(_), ..
            }
            | TableFactor::Derived {
                sample: Some(_), ..
            } => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        }
    }
}

/// The `WITH` query that reads `factor`. The recursion reads it twice, so what
/// has other values each time is refused as in any `WITH` query
/// ([`crate::computed_once`]), also inside a view.
fn read_once(name: &str, factor: TableFactor) -> SfResult<Cte> {
    let mut statements = limits::parse("SELECT * FROM t")?;
    let Some(Statement::Query(mut query)) = statements.pop() else {
        return Err(SfError::internal("no SELECT"));
    };
    let SetExpr::Select(select) = &mut *query.body else {
        return Err(SfError::internal("no SELECT"));
    };
    select.from = vec![TableWithJoins {
        relation: factor,
        joins: Vec::new(),
    }];
    Ok(cte(name, *query))
}

/// The `WITH` query `name AS (query)`.
fn cte(name: &str, query: Query) -> Cte {
    Cte {
        alias: TableAlias {
            // Written before the CTE's own `AS`.
            explicit: false,
            name: quoted(name),
            columns: Vec::new(),
            at: None,
        },
        query: Box::new(query),
        from: None,
        materialized: None,
        closing_paren_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
    }
}

/// The column that `expr` names, of the hierarchy's table.
fn own_column(expr: &Expr, table: &str) -> Option<Ident> {
    match expr {
        Expr::Identifier(id) if canonical(id) != LEVEL => Some(id.clone()),
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [of, id] if canonical(of) == table => Some(id.clone()),
            _ => None,
        },
        Expr::Nested(inner) => own_column(inner, table),
        _ => None,
    }
}

/// The condition of a `CONNECT BY` for the join of its step, and the columns
/// that `PRIOR` reads in it.
struct Condition {
    join: Expr,
    /// What has a subquery, which the step reads in its `WHERE`.
    filter: Option<Expr>,
    keys: Vec<Ident>,
    /// The first column of the child, which Snowflake names in `000979`.
    child: Option<Ident>,
    /// The `WITH` queries that hold the subqueries of the condition.
    subqueries: Vec<Cte>,
}

/// The functions that a condition can call: their arguments are all values, and
/// the same ones give the same result.
const FUNCTIONS: &[&str] = &[
    "ABS",
    "ARRAY_SIZE",
    "ASCII",
    "BASE64_ENCODE",
    "BITAND",
    "BITOR",
    "BITXOR",
    "BIT_LENGTH",
    "CBRT",
    "CEIL",
    "CHARINDEX",
    "CHR",
    "COALESCE",
    "CONCAT",
    "CONCAT_WS",
    "CONTAINS",
    "CURRENT_ACCOUNT",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "CURRENT_WAREHOUSE",
    "DAY",
    "DAYOFWEEK",
    "DECODE",
    "DIV0",
    "DIV0NULL",
    "EDITDISTANCE",
    "ENDSWITH",
    "EQUAL_NULL",
    "EXP",
    "FLOOR",
    "GETDATE",
    "GREATEST",
    "HEX_ENCODE",
    "IFF",
    "IFNULL",
    "INITCAP",
    "INSERT",
    "LEAST",
    "LEFT",
    "LEN",
    "LENGTH",
    "LN",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "LOG",
    "LOWER",
    "LPAD",
    "LTRIM",
    "MD5",
    "MOD",
    "MONTH",
    "NULLIF",
    "NULLIFZERO",
    "NVL",
    "NVL2",
    "OCTET_LENGTH",
    "POWER",
    "QUARTER",
    "REGEXP_COUNT",
    "REGEXP_INSTR",
    "REGEXP_LIKE",
    "REGEXP_REPLACE",
    "REGEXP_SUBSTR",
    "REPEAT",
    "REPLACE",
    "REVERSE",
    "RIGHT",
    "ROUND",
    "RPAD",
    "RTRIM",
    "SHA1",
    "SHA2",
    "SIGN",
    "SPACE",
    "SPLIT",
    "SPLIT_PART",
    "SQRT",
    "SQUARE",
    "STARTSWITH",
    "STRTOK",
    "SUBSTR",
    "SUBSTRING",
    "SYSDATE",
    "SYSTIMESTAMP",
    "TO_CHAR",
    "TO_DATE",
    "TO_DECIMAL",
    "TO_DOUBLE",
    "TO_NUMBER",
    "TO_NUMERIC",
    "TO_VARCHAR",
    "TRANSLATE",
    "TRIM",
    "TRUNC",
    "TRY_TO_DATE",
    "TRY_TO_DECIMAL",
    "TRY_TO_DOUBLE",
    "TRY_TO_NUMBER",
    "UNICODE",
    "UPPER",
    "WIDTH_BUCKET",
    "YEAR",
    "ZEROIFNULL",
];

/// Whether `args` suit `name` if that is a function of the time or the user.
fn context_arguments(name: &ObjectNamePart, args: &FunctionArguments) -> bool {
    let name = name.as_ident().map(canonical).unwrap_or_default();
    let precise = matches!(
        name.as_str(),
        "CURRENT_TIME" | "CURRENT_TIMESTAMP" | "LOCALTIME" | "LOCALTIMESTAMP"
    );
    let context = precise
        || matches!(
            name.as_str(),
            "CURRENT_ACCOUNT"
                | "CURRENT_DATE"
                | "CURRENT_USER"
                | "CURRENT_WAREHOUSE"
                | "GETDATE"
                | "SYSDATE"
                | "SYSTIMESTAMP"
        );
    let FunctionArguments::List(list) = args else {
        return true;
    };
    !context
        || match list.args.as_slice() {
            [] => true,
            [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(value)))] => {
                precise
                    && matches!(&value.value, Value::Number(n, _)
                        if n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
            }
            _ => false,
        }
}

/// The values of a plain call of one of [`FUNCTIONS`].
fn arguments(function: &mut Function) -> Option<Vec<&mut Expr>> {
    let [name] = function.name.0.as_slice() else {
        return None;
    };
    let known = name
        .as_ident()
        .is_some_and(|name| FUNCTIONS.contains(&canonical(name).as_str()));
    if !known
        || function.over.is_some()
        || function.filter.is_some()
        || !function.within_group.is_empty()
        || !matches!(function.parameters, FunctionArguments::None)
    {
        return None;
    }
    // The engine drops the arguments of a time function, which Snowflake
    // refuses, so only a precision is taken.
    if !context_arguments(name, &function.args) {
        return None;
    }
    let list = match &mut function.args {
        FunctionArguments::List(list) => list,
        // `CURRENT_TIMESTAMP` and its like without brackets.
        FunctionArguments::None => return Some(Vec::new()),
        FunctionArguments::Subquery(_) => return None,
    };
    if !list.clauses.is_empty() || list.duplicate_treatment.is_some() {
        return None;
    }
    list.args
        .iter_mut()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) => Some(value),
            _ => None,
        })
        .collect()
}

/// Qualifies the columns of a condition: those of `PRIOR` with the rows before,
/// the others with the table. It takes only what has known columns and the same
/// value each time.
struct Qualify<'a> {
    table: &'a str,
    /// The name of the `WITH` query of the rows of the `FROM`, which those of
    /// the subqueries begin with.
    source: &'a str,
    keys: Vec<Ident>,
    subqueries: Vec<Cte>,
}

impl<'a> Qualify<'a> {
    fn new(table: &'a str, source: &'a str) -> Self {
        Self {
            table,
            source,
            keys: Vec::new(),
            subqueries: Vec::new(),
        }
    }

    fn all<'e>(&mut self, exprs: impl IntoIterator<Item = &'e mut Expr>) -> SfResult<()> {
        exprs.into_iter().try_for_each(|expr| self.expr(expr))
    }

    fn expr(&mut self, expr: &mut Expr) -> SfResult<()> {
        let other = || unsupported("with this condition");
        match expr {
            // One value for the whole statement.
            Expr::Identifier(id) if is_context(id) => {}
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let column = own_column(expr, self.table).ok_or_else(other)?;
                *expr = Expr::CompoundIdentifier(vec![quoted(self.table), column]);
            }
            Expr::Prior(inner) if matches!(&**inner, Expr::Identifier(id) if id.value == items::PRIOR_LEVEL) =>
            {
                *expr = column(PARENT, LEVEL_COLUMN);
            }
            Expr::Prior(inner) => {
                // `PRIOR id::VARCHAR` is the cast of the parent's `id`.
                let mut read = inner.as_mut();
                while let Expr::Cast { expr, .. } = read {
                    read = expr;
                }
                let column = own_column(read, self.table).ok_or_else(other)?;
                if !self.keys.iter().any(|k| canonical(k) == canonical(&column)) {
                    self.keys.push(column.clone());
                }
                *read = Expr::CompoundIdentifier(vec![quoted(PARENT), column]);
                *expr = std::mem::replace(inner.as_mut(), Expr::value(Value::Null));
            }
            Expr::Value(_) => {}
            Expr::Nested(inner)
            | Expr::IsNull(inner)
            | Expr::IsNotNull(inner)
            | Expr::UnaryOp { expr: inner, .. }
            | Expr::Cast { expr: inner, .. }
            | Expr::Ceil { expr: inner, .. }
            | Expr::Floor { expr: inner, .. } => self.expr(inner)?,
            Expr::BinaryOp { left, right, .. } => self.all([&mut **left, right])?,
            Expr::Between {
                expr, low, high, ..
            } => self.all([&mut **expr, low, high])?,
            Expr::In {
                expr,
                target: InTarget::List(list),
                ..
            } => {
                self.expr(expr)?;
                self.all(list)?;
            }
            Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => {
                self.all([&mut **expr, pattern])?;
            }
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                self.all(operand.iter_mut().chain(else_result).map(|e| &mut **e))?;
                for when in conditions {
                    self.all([&mut when.condition, &mut when.result])?;
                }
            }
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                ..
            } => {
                let rest = substring_from.iter_mut().chain(substring_for);
                self.all(std::iter::once(&mut **expr).chain(rest.map(|e| &mut **e)))?;
            }
            Expr::Trim {
                expr,
                trim_what: None,
                trim_characters: None,
                ..
            } => self.expr(expr)?,
            Expr::Function(function) => self.all(arguments(function).ok_or_else(other)?)?,
            Expr::In {
                expr,
                target: InTarget::Subquery(subquery),
                ..
            } => {
                self.expr(expr)?;
                self.subquery(subquery)?;
            }
            _ => return Err(other()),
        }
        Ok(())
    }

    /// Puts `query` in a `WITH` query, which can't read the columns outside it,
    /// and which is refused as any other when its values differ each time.
    fn subquery(&mut self, query: &mut Query) -> SfResult<()> {
        if crate::walk::Visit::visit(query, &mut Cuts).is_break() {
            return Err(unsupported(
                "with LIMIT, TOP, FETCH or SAMPLE in a subquery of its condition",
            ));
        }
        let name = format!("{}.{}", self.source, self.subqueries.len());
        let mut statements = limits::parse("SELECT * FROM t")?;
        let Some(Statement::Query(mut read)) = statements.pop() else {
            return Err(SfError::internal("no SELECT"));
        };
        let SetExpr::Select(select) = &mut *read.body else {
            return Err(SfError::internal("no SELECT"));
        };
        select.from = vec![TableWithJoins {
            relation: first_relation(&format!("SELECT 1 FROM {}", quoted(&name)))?,
            joins: Vec::new(),
        }];
        let subquery = std::mem::replace(query, *read);
        self.subqueries.push(cte(&name, subquery));
        Ok(())
    }
}

/// The first column in `expr` that `PRIOR` doesn't read.
fn child_column(expr: &Expr, table: &str) -> Option<Ident> {
    struct Child<'a>(&'a str);

    impl sqlparser::ast::Visitor for Child<'_> {
        type Break = Option<Ident>;

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Option<Ident>> {
            if matches!(expr, Expr::Identifier(id) if is_context(id)) {
                return ControlFlow::Continue(());
            }
            match own_column(expr, self.0) {
                Some(column) => ControlFlow::Break(Some(column)),
                None => ControlFlow::Continue(()),
            }
        }
    }

    // `PRIOR id` has its column inside, which would be found as well, as would
    // the columns of a subquery.
    let mut expr = expr.clone();
    let _ = crate::walk::visit_expressions_mut(&mut expr, |e| {
        if matches!(e, Expr::Prior(_) | Expr::Subquery(_)) {
            *e = Expr::value(Value::Null);
        }
        ControlFlow::<()>::Continue(())
    });
    match crate::walk::Visit::visit(&expr, &mut Child(table)) {
        ControlFlow::Break(column) => column,
        ControlFlow::Continue(()) => None,
    }
}

/// The conditions that `AND` joins in `expr`.
fn conjuncts(expr: Expr, into: &mut Vec<Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            conjuncts(*left, into);
            conjuncts(*right, into);
        }
        Expr::Nested(inner) => conjuncts(*inner, into),
        other => into.push(other),
    }
}

fn and(exprs: impl IntoIterator<Item = Expr>) -> Option<Expr> {
    exprs
        .into_iter()
        .map(|expr| Expr::Nested(Box::new(expr)))
        .reduce(|left, right| Expr::BinaryOp {
            left: Box::new(left),
            op: BinaryOperator::And,
            right: Box::new(right),
        })
}

fn condition(
    exprs: &[Expr],
    table: &str,
    source: &str,
    renaming: &[items::Item],
) -> SfResult<Condition> {
    if !exprs.iter().any(has_prior) {
        return Err(no_prior());
    }
    if let [whole] = exprs
        && is_no_connection(whole)
    {
        return Err(invalid_statement());
    }
    let child = exprs.iter().find_map(|expr| child_column(expr, table));
    let mut qualify = Qualify::new(table, source);
    let mut all = Vec::new();
    for expr in exprs {
        if reads_level(expr) {
            return Err(invalid(LEVEL));
        }
        let mut expr = expr.clone();
        items::read_priors(&mut expr, renaming, table)?;
        qualify.expr(&mut expr)?;
        conjuncts(expr, &mut all);
    }
    // The engine has no subquery in the condition of a join.
    let (filter, join): (Vec<Expr>, Vec<Expr>) = all
        .into_iter()
        .partition(|expr| crate::walk::Visit::visit(expr, &mut Subqueries).is_break());
    Ok(Condition {
        join: and(join).unwrap_or_else(|| Expr::value(Value::Boolean(true))),
        filter: and(filter),
        keys: qualify.keys,
        child,
        subqueries: qualify.subqueries,
    })
}

/// What the SELECT list reads of a row's ancestors.
#[derive(Default)]
struct Carried {
    /// The columns of `CONNECT_BY_ROOT`.
    roots: Vec<Ident>,
    /// The values and separators of `SYS_CONNECT_BY_PATH`.
    paths: Vec<(Expr, Expr)>,
}

fn root_column(n: usize) -> String {
    format!("\u{1d}ROOT{n}")
}

fn path_column(n: usize) -> String {
    format!("\u{1d}PATH{n}")
}

fn value_column(n: usize) -> String {
    format!("\u{1d}VALUE{n}")
}

impl Carried {
    /// Every column that the recursion adds.
    fn added(&self) -> Vec<String> {
        let mut names = vec![LEVEL_COLUMN.to_string(), PATH_COLUMN.to_string()];
        names.extend((0..self.roots.len()).map(root_column));
        names.extend((0..self.paths.len()).map(path_column));
        names.extend((0..self.paths.len()).map(value_column));
        names
    }

    /// Puts the recursion's columns in the place of `LEVEL`, `CONNECT_BY_ROOT`
    /// and `SYS_CONNECT_BY_PATH` in `expr`.
    fn replace(&mut self, expr: &mut Expr, table: &str) -> SfResult<()> {
        // The value of a path reads the table's columns only, so it is taken
        // out before a `LEVEL` in it is replaced (recorded 2026-12-28).
        self.replace_with(expr, |carried, e| carried.path(e, table))?;
        self.replace_with(expr, |carried, e| carried.replacement(e, table))
    }

    fn replace_with(
        &mut self,
        expr: &mut Expr,
        replacement: impl Fn(&mut Self, &Expr) -> SfResult<Option<String>>,
    ) -> SfResult<()> {
        let mut failed = None;
        let _ = crate::walk::visit_expressions_mut(expr, |e| {
            match replacement(self, e) {
                Ok(Some(column)) => *e = Expr::Identifier(quoted(&column)),
                Ok(None) => {}
                Err(error) => {
                    failed = Some(error);
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        failed.map_or(Ok(()), Err)
    }

    fn path(&mut self, expr: &Expr, table: &str) -> SfResult<Option<String>> {
        let Expr::Function(function) = expr else {
            return Ok(None);
        };
        if !is_path(function) {
            return Ok(None);
        }
        let (value, separator) = path_arguments(function)
            .filter(|(_, separator)| steady(separator, table))
            .ok_or_else(|| unsupported("with these arguments of SYS_CONNECT_BY_PATH"))?;
        self.paths.push((value, separator));
        Ok(Some(path_column(self.paths.len() - 1)))
    }

    fn replacement(&mut self, expr: &Expr, table: &str) -> SfResult<Option<String>> {
        match expr {
            Expr::Identifier(id) if canonical(id) == LEVEL => Ok(Some(LEVEL_COLUMN.to_string())),
            _ if is_qualified_level(expr, table) => Ok(Some(LEVEL_COLUMN.to_string())),
            Expr::Prefixed { prefix, value }
                if prefix.value.eq_ignore_ascii_case("CONNECT_BY_ROOT") =>
            {
                // The row's own level, not the root's (recorded 2026-12-28).
                // The value inside has been replaced by now.
                if is_level_column(value) {
                    return Ok(Some(LEVEL_COLUMN.to_string()));
                }
                let column = own_column(value, table)
                    .ok_or_else(|| unsupported("with CONNECT_BY_ROOT of no column"))?;
                self.roots.push(column);
                Ok(Some(root_column(self.roots.len() - 1)))
            }
            _ => Ok(None),
        }
    }
}

fn is_path(function: &Function) -> bool {
    let name = function.name.0.last().and_then(ObjectNamePart::as_ident);
    name.is_some_and(|name| canonical(name) == "SYS_CONNECT_BY_PATH")
}

/// Whether `expr`, a separator, has the same value each time for a row.
fn steady(expr: &Expr, table: &str) -> bool {
    // A separator has no subquery, so no name is taken.
    let mut qualify = Qualify::new(table, SOURCE);
    let mut expr = expr.clone();
    // `LEVEL` here is a column of the table, as in the value.
    let _ = crate::walk::visit_expressions_mut(&mut expr, |e| {
        if matches!(e, Expr::Identifier(id) if canonical(id) == LEVEL) {
            *e = Expr::value(Value::Null);
        }
        ControlFlow::<()>::Continue(())
    });
    qualify.expr(&mut expr).is_ok() && qualify.keys.is_empty() && qualify.subqueries.is_empty()
}

/// The value and the separator of a plain call.
fn path_arguments(function: &Function) -> Option<(Expr, Expr)> {
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    if function.over.is_some() || !list.clauses.is_empty() || list.duplicate_treatment.is_some() {
        return None;
    }
    let [
        FunctionArg::Unnamed(FunctionArgExpr::Expr(value)),
        FunctionArg::Unnamed(FunctionArgExpr::Expr(separator)),
    ] = list.args.as_slice()
    else {
        return None;
    };
    Some((value.clone(), separator.clone()))
}

fn is_level_column(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(id) => id.value == LEVEL_COLUMN,
        Expr::Nested(inner) => is_level_column(inner),
        _ => false,
    }
}

/// Whether `expr` is `t.LEVEL` of the hierarchy's table: the row's level, also
/// where the table has a column of that name.
fn is_qualified_level(expr: &Expr, table: &str) -> bool {
    match expr {
        Expr::CompoundIdentifier(parts) => matches!(parts.as_slice(), [of, id]
            if canonical(of) == table && canonical(id) == LEVEL),
        Expr::Nested(inner) => is_qualified_level(inner, table),
        _ => false,
    }
}

/// Whether `expr` names `LEVEL`, outside the queries in it, which have their
/// own columns.
fn reads_level(expr: &Expr) -> bool {
    struct Level(usize);

    impl sqlparser::ast::Visitor for Level {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Identifier(id) if self.0 == 0 && canonical(id) == LEVEL => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }

    crate::walk::Visit::visit(expr, &mut Level(0)).is_break()
}

/// Whether `expr` calls `CONNECT_BY_ROOT` or `SYS_CONNECT_BY_PATH` anywhere.
fn has_hierarchy_function(expr: &Expr) -> bool {
    let mut expr = expr.clone();
    crate::walk::visit_expressions_mut(&mut expr, |e| match e {
        Expr::Prefixed { prefix, .. } if prefix.value.eq_ignore_ascii_case("CONNECT_BY_ROOT") => {
            ControlFlow::Break(())
        }
        Expr::Function(function) if is_path(function) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// Whether a function of `item` has `*` or `t.*` among its arguments, other than
/// `COUNT(*)`, which counts rows.
fn has_wildcard_argument(item: &SelectItem) -> bool {
    let mut item = item.clone();
    crate::walk::visit_expressions_mut(&mut item, |expr| {
        let found = match expr {
            Expr::Function(Function {
                name,
                args: FunctionArguments::List(list),
                ..
            }) => {
                let count = name
                    .0
                    .last()
                    .and_then(ObjectNamePart::as_ident)
                    .is_some_and(|name| canonical(name) == "COUNT");
                list.args.iter().any(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => !count,
                    FunctionArg::Unnamed(
                        FunctionArgExpr::QualifiedWildcard(_)
                        | FunctionArgExpr::WildcardWithOptions(_),
                    ) => true,
                    _ => false,
                })
            }
            _ => false,
        };
        if found {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

fn has_subquery(item: &SelectItem) -> bool {
    crate::walk::Visit::visit(item, &mut Subqueries).is_break()
}

struct Subqueries;

impl sqlparser::ast::Visitor for Subqueries {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        ControlFlow::Break(())
    }
}

/// Whether `item` has something that [`Carried::replace`] replaces.
fn reads_hierarchy<T: VisitMut + Clone>(tree: &T) -> bool {
    let mut tree = tree.clone();
    crate::walk::visit_expressions_mut(&mut tree, |expr| {
        let found = match expr {
            Expr::Identifier(id) => canonical(id) == LEVEL,
            Expr::Prefixed { prefix, .. } => prefix.value.eq_ignore_ascii_case("CONNECT_BY_ROOT"),
            Expr::Function(f) => is_path(f),
            _ => false,
        };
        if found {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// Whether `tree` has `PRIOR`, which Snowflake has in no SELECT list.
fn has_prior<T: VisitMut + Clone>(tree: &T) -> bool {
    let mut tree = tree.clone();
    crate::walk::visit_expressions_mut(&mut tree, |expr| match expr {
        Expr::Prior(_) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// The aggregate and window functions of `item`, outside the queries in it.
fn functions(item: &SelectItem) -> Kind {
    let mut kind = Kind::default();
    let _ = crate::walk::Visit::visit(item, &mut kind);
    kind
}

/// Whether `expr` calls `SYS_CONNECT_BY_PATH` anywhere.
fn has_path(expr: &Expr) -> bool {
    let mut expr = expr.clone();
    crate::walk::visit_expressions_mut(&mut expr, |e| match e {
        Expr::Function(function) if is_path(function) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// Refuses what Snowflake refuses of window and aggregate functions in the
/// SELECT list (recorded 2026-12-28), where an aggregate stands alone in its
/// item. Returns whether there is an aggregate.
fn check_calls(items: &[SelectItem], table: &Table, child: Option<&Ident>) -> SfResult<bool> {
    let found: Vec<Kind> = items.iter().map(functions).collect();
    if found.iter().any(|kind| kind.window) {
        return Err(SfError::new(
            "001123",
            "42601",
            "SQL compilation error:\nWindow functions are not allowed in a CTEs recursive term.",
        ));
    }
    for (item, kind) in items.iter().zip(&found) {
        if !kind.aggregate {
            continue;
        }
        let call = match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                Some(expr).filter(|expr| is_aggregate_call(expr))
            }
            // In a `REPLACE`.
            _ => None,
        };
        let Some(call) = call else {
            let of = if table.alias == SUBQUERY {
                "\"values\""
            } else {
                &table.alias
            };
            let column = child.map_or_else(|| LEVEL.to_string(), canonical);
            return Err(SfError::new(
                "000979",
                "42601",
                format!(
                    "SQL compilation error:\n[{of}.{column}] is not a valid group by expression"
                ),
            ));
        };
        if has_path(call) {
            return Err(crate::functions::unknown_function("SYS_CONNECT_BY_PATH"));
        }
        if reads_qualified_level(call, &table.alias) {
            return Err(invalid(&format!("{}.{LEVEL}", table.alias)));
        }
    }
    Ok(found.iter().any(|kind| kind.aggregate))
}

fn is_aggregate_call(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_aggregate_call(inner),
        Expr::Function(function) => function.over.is_none() && is_aggregate(function),
        _ => false,
    }
}

/// Whether `tree` has `t.LEVEL` of the hierarchy's table.
fn reads_qualified_level<T: VisitMut + Clone>(tree: &T, table: &str) -> bool {
    let mut tree = tree.clone();
    crate::walk::visit_expressions_mut(&mut tree, |expr| {
        if is_qualified_level(expr, table) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// The item of the outer SELECT list for `item`, written as `text`.
fn item(
    item: &SelectItem,
    text: Option<&str>,
    table: &str,
    joined: bool,
    carried: &mut Carried,
) -> SfResult<SelectItem> {
    let mut item = item.clone();
    if has_prior(&item) {
        return Err(unsupported("with PRIOR in the SELECT list"));
    }
    // A wildcard would take in the columns that the recursion adds, which
    // `exclude` leaves out once they are all known. Over a join the columns
    // have other names, and an aggregate reads its rows another way.
    let starred = has_wildcard_argument(&item);
    if starred
        && (joined || functions(&item).aggregate || has_subquery(&item) || !stars_alone(&item))
    {
        return Err(unsupported(
            "with a wildcard in a function other than COUNT(*)",
        ));
    }
    // An aggregate reads the table's columns only, so `LEVEL` in it is one of
    // them, or unknown (recorded 2026-12-28).
    if functions(&item).aggregate {
        return Ok(item);
    }
    if starred {
        unqualify_stars(&mut item, table)?;
        // Named by its text, which `exclude` changes.
        if let SelectItem::UnnamedExpr(expr) = &item {
            let name = computed_name(&text.map_or_else(|| expr.to_string(), str::to_string));
            item = SelectItem::ExprWithAlias {
                expr: expr.clone(),
                alias: quoted(&name),
            };
        }
    }
    let hierarchy = reads_hierarchy(&item) || reads_qualified_level(&item, table);
    // A subquery's `LEVEL` is its own, which the replacement below would take.
    if hierarchy && has_subquery(&item) {
        return Err(unsupported("with LEVEL beside a subquery"));
    }
    match &mut item {
        SelectItem::UnnamedExpr(expr) if hierarchy => {
            // `CONNECT_BY_ROOT c` is named `C`, anything else by its text.
            let name = match &*expr {
                Expr::Prefixed { value, .. } if !is_qualified_level(value, table) => {
                    own_column(value, table).map(|c| canonical(&c))
                }
                Expr::Identifier(_) => Some(LEVEL.to_string()),
                _ => None,
            };
            let name = name.unwrap_or_else(|| {
                computed_name(&text.map_or_else(|| expr.to_string(), str::to_string))
            });
            carried.replace(expr, table)?;
            item = SelectItem::ExprWithAlias {
                expr: expr.clone(),
                alias: quoted(&name),
            };
        }
        SelectItem::UnnamedExpr(_) => {}
        SelectItem::ExprWithAlias { expr, .. } => carried.replace(expr, table)?,
        SelectItem::Wildcard(options) => check_options(options)?,
        SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(of), options)
            if matches!(of.0.as_slice(), [of]
            if of.as_ident().is_some_and(|of| canonical(of) == table)) =>
        {
            check_options(options)?;
        }
        SelectItem::QualifiedWildcard(..) => return Err(unsupported("with a qualified wildcard")),
        SelectItem::ExprWithAliases { .. } => {
            return Err(unsupported("with more than one name for an item"));
        }
    }
    Ok(item)
}

/// Refuses the options of a wildcard other than `EXCLUDE`.
fn check_options(options: &WildcardAdditionalOptions) -> SfResult<()> {
    let mut rest = options.clone();
    rest.opt_exclude = None;
    if rest != WildcardAdditionalOptions::default() {
        return Err(unsupported("with options of a wildcard"));
    }
    Ok(())
}

/// The options of an item that is a wildcard.
fn wildcard(item: &mut SelectItem) -> Option<&mut WildcardAdditionalOptions> {
    match item {
        SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) => Some(options),
        _ => None,
    }
}

/// Whether each `*` of `item` is all that an `OBJECT_CONSTRUCT` or a `HASH`
/// takes, which is where `exclude` can leave columns out. `ILIKE` would drop
/// them before that, so it stays refused.
fn stars_alone(item: &SelectItem) -> bool {
    let mut item = item.clone();
    crate::walk::visit_expressions_mut(&mut item, |expr| {
        let Expr::Function(function) = expr else {
            return ControlFlow::Continue(());
        };
        let FunctionArguments::List(list) = &function.args else {
            return ControlFlow::Continue(());
        };
        let starred = |argument: &FunctionArg| {
            matches!(
                argument,
                FunctionArg::Unnamed(
                    FunctionArgExpr::Wildcard
                        | FunctionArgExpr::WildcardWithOptions(_)
                        | FunctionArgExpr::QualifiedWildcard(_)
                )
            )
        };
        let name = canonical_name(function);
        if name == "COUNT" || !list.args.iter().any(starred) {
            return ControlFlow::Continue(());
        }
        let takes = ["OBJECT_CONSTRUCT", "OBJECT_CONSTRUCT_KEEP_NULL", "HASH"];
        let filtered = matches!(
            list.args.as_slice(),
            [FunctionArg::Unnamed(FunctionArgExpr::WildcardWithOptions(o))] if o.opt_ilike.is_some()
        );
        if list.args.len() == 1 && takes.contains(&name.as_str()) && !filtered {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    })
    .is_continue()
}

fn canonical_name(function: &Function) -> String {
    let name = function.name.0.last().and_then(ObjectNamePart::as_ident);
    name.map(canonical).unwrap_or_default()
}

/// Writes each `t.*` argument in `item` as `*`: the same columns, and a form
/// that can leave some out. A qualifier other than the table stays refused.
fn unqualify_stars(item: &mut SelectItem, table: &str) -> SfResult<()> {
    let mut other = false;
    for_each_argument(item, |argument| {
        if let FunctionArgExpr::QualifiedWildcard(of) = argument {
            if matches!(of.0.as_slice(), [of]
                if of.as_ident().is_some_and(|of| canonical(of) == table))
            {
                *argument = FunctionArgExpr::Wildcard;
            } else {
                other = true;
            }
        }
    });
    if other {
        return Err(unsupported("with a qualified wildcard"));
    }
    Ok(())
}

fn for_each_argument(item: &mut SelectItem, mut change: impl FnMut(&mut FunctionArgExpr)) {
    let _ = crate::walk::visit_expressions_mut(item, |expr| {
        if let Expr::Function(Function {
            name,
            args: FunctionArguments::List(list),
            ..
        }) = expr
        {
            // `COUNT(*)` counts rows.
            let counts = name
                .0
                .last()
                .and_then(ObjectNamePart::as_ident)
                .is_some_and(|name| canonical(name) == "COUNT");
            for argument in &mut list.args {
                if let FunctionArg::Unnamed(argument) = argument
                    && !(counts && *argument == FunctionArgExpr::Wildcard)
                {
                    change(argument);
                }
            }
        }
        ControlFlow::<()>::Continue(())
    });
}

/// `*` without the columns that the recursion added.
fn exclude(items: &mut [SelectItem], carried: &Carried) {
    for item in items.iter_mut() {
        for_each_argument(item, |argument| {
            let mut options = match argument {
                FunctionArgExpr::Wildcard => WildcardAdditionalOptions::default(),
                FunctionArgExpr::WildcardWithOptions(options) => options.clone(),
                _ => return,
            };
            leave_out(&mut options, carried);
            *argument = FunctionArgExpr::WildcardWithOptions(options);
        });
    }
    for options in items.iter_mut().filter_map(wildcard) {
        leave_out(options, carried);
    }
}

fn leave_out(options: &mut WildcardAdditionalOptions, carried: &Carried) {
    let mut names = match options.opt_exclude.take() {
        Some(ExcludeSelectItem::Single(name)) => vec![name],
        Some(ExcludeSelectItem::Multiple(names)) => names,
        None => Vec::new(),
    };
    let added = carried.added();
    names.extend(
        added
            .iter()
            .map(|name| ObjectName::from(vec![quoted(name)])),
    );
    options.opt_exclude = Some(ExcludeSelectItem::Multiple(names));
}

/// Whether `item` reads the level that the recursion counts.
fn reads_level_column(item: &SelectItem) -> bool {
    let mut item = item.clone();
    crate::walk::visit_expressions_mut(&mut item, |expr| match expr {
        Expr::Identifier(id) if id.value == LEVEL_COLUMN => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// The name of an item's column, when it has one that `ORDER BY` can give.
fn name_of(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(canonical(alias)),
        SelectItem::UnnamedExpr(Expr::Identifier(id)) => Some(canonical(id)),
        SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => parts.last().map(canonical),
        _ => None,
    }
}

/// `000904` for a name with a table's before it, which Snowflake's `ORDER BY`
/// after `CONNECT BY` has not, not even the query's own.
fn check_unqualified(expr: &Expr) -> SfResult<()> {
    let mut expr = expr.clone();
    let mut found = None;
    let _ = crate::walk::visit_expressions_mut(&mut expr, |e| match e {
        Expr::CompoundIdentifier(parts) => {
            found = Some(parts.iter().map(canonical).collect::<Vec<_>>().join("."));
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    });
    found.map_or(Ok(()), |name| Err(invalid(&name)))
}

/// The columns that `WHERE` and `CONNECT BY` read by name, outside subqueries.
/// Those of `START WITH` alone aren't among them.
struct Read<'a> {
    table: &'a str,
    depth: usize,
    names: Vec<String>,
    /// The `DAY` of `DATEADD(DAY, …)` and its like, which are no columns.
    date_parts: BTreeSet<*const Expr>,
}

impl sqlparser::ast::Visitor for Read<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Function(function) = expr {
            // `TIME_SLICE(x, 1, DAY)` too, which `date_part` leaves to the
            // check for names that repeat.
            let part = date_part(function).or_else(|| slice_part(function));
            self.date_parts.extend(part.map(std::ptr::from_ref));
        }
        if self.depth == 0
            && !self.date_parts.contains(&std::ptr::from_ref(expr))
            && let Some(id) = own_column(expr, self.table)
            && !is_niladic(&id)
        {
            self.names.push(canonical(&id));
        }
        ControlFlow::Continue(())
    }
}

/// The argument of `TIME_SLICE` that names a part of a date.
fn slice_part(function: &Function) -> Option<&Expr> {
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    match list.args.get(2)? {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(part))
            if canonical_name(function) == "TIME_SLICE" =>
        {
            Some(part)
        }
        _ => None,
    }
}

/// A time or the user, written without brackets.
fn is_context(id: &Ident) -> bool {
    id.quote_style.is_none() && (is_niladic(id) || canonical(id).starts_with("LOCALTIME"))
}

/// `CURRENT_USER` and its like, which parse as names and are no columns.
fn is_niladic(id: &Ident) -> bool {
    id.quote_style.is_none()
        && matches!(
            canonical(id).as_str(),
            "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_TIMESTAMP" | "CURRENT_USER"
        )
}

fn read_by_conditions(select: &Select, table: &str) -> Vec<String> {
    let mut read = Read {
        table,
        depth: 0,
        names: Vec::new(),
        date_parts: BTreeSet::new(),
    };
    let connect = select.connect_by.iter().filter_map(|clause| match clause {
        ConnectByKind::ConnectBy { relationships, .. } => Some(relationships),
        ConnectByKind::StartWith { .. } => None,
    });
    for condition in connect.flatten().chain(&select.selection) {
        let _ = crate::walk::Visit::visit(condition, &mut read);
    }
    read.names
}

/// What `ORDER BY` can read beside the result: nothing over a join, beside
/// `DISTINCT` or beside an aggregate.
fn orderable(select: &Select, table: &str, joined: bool) -> Vec<String> {
    let aggregated = select.projection.iter().any(|i| functions(i).aggregate);
    if joined || aggregated || select.distinct.is_some() {
        return Vec::new();
    }
    read_by_conditions(select, table)
}

/// The names in `expr` without a table's before them.
fn plain_names(expr: &Expr) -> Vec<String> {
    let mut expr = expr.clone();
    let mut names = Vec::new();
    let _ = crate::walk::visit_expressions_mut(&mut expr, |e| {
        if let Expr::Identifier(id) = e {
            names.push(canonical(id));
        }
        ControlFlow::<()>::Continue(())
    });
    names
}

/// The names that the one `*` of `items` leaves out. With two, one can give what
/// the other leaves out, so none count.
fn excluded_names(items: &[SelectItem]) -> Vec<String> {
    let mut wildcards = items.iter().filter_map(|item| match item {
        SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) => Some(options),
        _ => None,
    });
    let (Some(one), None) = (wildcards.next(), wildcards.next()) else {
        return Vec::new();
    };
    let names = match &one.opt_exclude {
        Some(ExcludeSelectItem::Single(name)) => std::slice::from_ref(name),
        Some(ExcludeSelectItem::Multiple(names)) => names,
        None => &[],
    };
    names
        .iter()
        .filter_map(|name| {
            name.0
                .last()
                .and_then(ObjectNamePart::as_ident)
                .map(canonical)
        })
        .collect()
}

/// Snowflake's `ORDER BY` after `CONNECT BY` reads the result, and the columns
/// in `read`, which its conditions read (recorded 2026-12-26, 2026-12-28 and
/// 2026-12-31). Returns `None` where the hierarchy's own `ORDER BY` does that,
/// and otherwise the columns that a query around the hierarchy sorts by and
/// leaves out of its result.
fn check_order(
    query: &Query,
    items: &[SelectItem],
    read: &[String],
) -> SfResult<Option<Vec<String>>> {
    let Some(order_by) = &query.order_by else {
        return Ok(None);
    };
    let OrderByKind::Expressions(exprs) = &order_by.kind else {
        return Ok(None);
    };
    let mut wildcard = false;
    let mut excluded = false;
    for item in items {
        if let SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) = item {
            wildcard = true;
            excluded |= options.opt_exclude.is_some();
        }
    }
    let left_out = excluded_names(items);
    let listed = |name: &str| items.iter().filter_map(name_of).any(|n| n == name);
    let carried = |name: &str| {
        !listed(name)
            && name != LEVEL
            && (!wildcard || left_out.iter().any(|n| n == name))
            && read.iter().any(|n| n == name)
    };
    let mut around = false;
    let mut hidden: Vec<String> = Vec::new();
    let mut hide = |name: String| {
        if !hidden.contains(&name) {
            hidden.push(name);
        }
    };
    for order in exprs {
        match &order.expr {
            Expr::Value(v) if matches!(v.value, Value::Number(..)) => {}
            Expr::Identifier(id) => {
                let name = canonical(id);
                if carried(&name) {
                    around = true;
                    hide(name);
                    continue;
                }
                if !listed(&name) && !wildcard {
                    return Err(invalid(&name));
                }
                // The hierarchy's level and what a wildcard excludes aren't
                // in the result.
                around |= !listed(&name) && (excluded || name == LEVEL);
            }
            expr => {
                check_unqualified(expr)?;
                let item = SelectItem::UnnamedExpr(expr.clone());
                let kind = functions(&item);
                if kind.aggregate
                    || kind.window
                    || has_subquery(&item)
                    || has_prior(&item)
                    || has_hierarchy_function(expr)
                {
                    return Err(unsupported(
                        "with ORDER BY of more than the columns of the result",
                    ));
                }
                around = true;
                plain_names(expr)
                    .into_iter()
                    .filter(|name| carried(name))
                    .for_each(&mut hide);
            }
        }
    }
    Ok(around.then_some(hidden))
}

/// `SELECT * FROM (select)`, whose `ORDER BY` reads the columns of `select`,
/// and those in `hidden` of `table`, which the result doesn't have.
fn around(mut select: Select, table: &str, hidden: &[String]) -> SfResult<Select> {
    let mut statements = limits::parse("SELECT * FROM (SELECT 1) AS r")?;
    let Some(Statement::Query(query)) = statements.pop() else {
        return Err(SfError::internal("no SELECT"));
    };
    let SetExpr::Select(mut outer) = *query.body else {
        return Err(SfError::internal("no SELECT"));
    };
    let Some(TableFactor::Derived {
        subquery, alias, ..
    }) = outer.from.first_mut().map(|from| &mut from.relation)
    else {
        return Err(SfError::internal("no subquery"));
    };
    select
        .projection
        .extend(hidden.iter().map(|name| SelectItem::ExprWithAlias {
            expr: column(table, name),
            alias: quoted(name),
        }));
    *subquery.body = SetExpr::Select(Box::new(select));
    if let Some(alias) = alias {
        alias.name = quoted(RESULT);
    }
    if !hidden.is_empty()
        && let Some(SelectItem::Wildcard(options)) = outer.projection.first_mut()
    {
        let names = hidden.iter().map(|n| ObjectName::from(vec![quoted(n)]));
        options.opt_exclude = Some(ExcludeSelectItem::Multiple(names.collect()));
    }
    Ok(*outer)
}

/// One SELECT of the recursion.
fn part(
    projection: Vec<SelectItem>,
    from: TableWithJoins,
    selection: Option<Expr>,
) -> SfResult<Select> {
    let mut select = part_of_nothing()?;
    select.projection = projection;
    select.from = vec![from];
    select.selection = selection;
    Ok(select)
}

/// `join` of the step: the rows before with the table's.
fn joined(name: &str, source: TableFactor, condition: Expr) -> SfResult<TableWithJoins> {
    let mut statements = limits::parse("SELECT 1 FROM a JOIN b ON true")?;
    let Some(Statement::Query(query)) = statements.pop() else {
        return Err(SfError::internal("no SELECT"));
    };
    let SetExpr::Select(mut select) = *query.body else {
        return Err(SfError::internal("no SELECT"));
    };
    let mut from = select
        .from
        .pop()
        .ok_or_else(|| SfError::internal("no FROM"))?;
    from.relation = named(name, PARENT)?;
    let join = from
        .joins
        .first_mut()
        .ok_or_else(|| SfError::internal("no JOIN"))?;
    join.relation = source;
    let sqlparser::ast::JoinOperator::Join(constraint) = &mut join.join_operator else {
        return Err(SfError::internal("no JOIN"));
    };
    *constraint = sqlparser::ast::JoinConstraint::On(condition);
    Ok(from)
}

/// The table `name` with the alias `alias`.
fn named(name: &str, alias: &str) -> SfResult<TableFactor> {
    let mut factor = first_relation(&format!(
        "SELECT 1 FROM t AS {}",
        crate::print::quoted_name(alias)
    ))?;
    if let TableFactor::Table { name: written, .. } = &mut factor {
        *written = ObjectName::from(vec![quoted(name)]);
    }
    Ok(factor)
}

fn first_relation(sql: &str) -> SfResult<TableFactor> {
    let mut statements = limits::parse(sql)?;
    let Some(Statement::Query(query)) = statements.pop() else {
        return Err(SfError::internal("no SELECT"));
    };
    let SetExpr::Select(mut select) = *query.body else {
        return Err(SfError::internal("no SELECT"));
    };
    let from = select
        .from
        .pop()
        .ok_or_else(|| SfError::internal("no FROM"))?;
    Ok(from.relation)
}

/// The items of one SELECT of the recursion: the table's columns, the level,
/// the values that `PRIOR` reads and what the SELECT list reads of the
/// ancestors. The first SELECT has no rows before it.
fn columns(table: &Table, keys: &[Ident], carried: &Carried, first: bool) -> Vec<SelectItem> {
    let own = |name: &Ident| Expr::CompoundIdentifier(vec![quoted(&table.alias), name.clone()]);
    let named = |expr, name: String| SelectItem::ExprWithAlias {
        expr,
        alias: quoted(&name),
    };
    let plus = |left, right| Expr::BinaryOp {
        left: Box::new(left),
        op: BinaryOperator::Plus,
        right: Box::new(right),
    };
    let one = Expr::value(Value::Number("1".into(), false));
    let level = if first {
        one.clone()
    } else {
        plus(column(PARENT, LEVEL_COLUMN), one)
    };
    let mut values = vec![if first {
        Expr::value(Value::SingleQuotedString(String::new()))
    } else {
        column(PARENT, PATH_COLUMN)
    }];
    values.extend(keys.iter().map(&own));
    let mut items = vec![
        SelectItem::QualifiedWildcard(
            SelectItemQualifiedWildcardKind::ObjectName(ObjectName::from(vec![quoted(
                &table.alias,
            )])),
            WildcardAdditionalOptions::default(),
        ),
        named(level, LEVEL_COLUMN.to_string()),
        named(call(PATH_FUNCTION, values), PATH_COLUMN.to_string()),
    ];
    for (n, root) in carried.roots.iter().enumerate() {
        let value = if first {
            own(root)
        } else {
            column(PARENT, &root_column(n))
        };
        items.push(named(value, root_column(n)));
    }
    for n in 0..carried.paths.len() {
        let joined = |left, right| Expr::BinaryOp {
            left: Box::new(left),
            op: BinaryOperator::StringConcat,
            right: Box::new(right),
        };
        let value = own(&quoted(&value_column(n)));
        let path = if first {
            value
        } else {
            joined(column(PARENT, &path_column(n)), value)
        };
        items.push(named(path, path_column(n)));
    }
    items
}

/// The table that the recursion reads: with what each path adds for a row, the
/// row's own separator and value, computed over the table alone.
fn source(table: &Table, carried: &Carried) -> SfResult<TableFactor> {
    if carried.paths.is_empty() {
        return Ok(table.factor.clone());
    }
    let mut factor = first_relation(&format!(
        "SELECT 1 FROM (SELECT 1) AS {}",
        crate::print::quoted_name(&table.alias)
    ))?;
    let TableFactor::Derived { subquery, .. } = &mut factor else {
        return Err(SfError::internal("no subquery"));
    };
    let SetExpr::Select(select) = &mut *subquery.body else {
        return Err(SfError::internal("no SELECT"));
    };
    select.projection = vec![SelectItem::Wildcard(WildcardAdditionalOptions::default())];
    for (n, (value, separator)) in carried.paths.iter().enumerate() {
        select.projection.push(SelectItem::ExprWithAlias {
            expr: Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(separator.clone()))),
                op: BinaryOperator::StringConcat,
                right: Box::new(Expr::Nested(Box::new(value.clone()))),
            },
            alias: quoted(&value_column(n)),
        });
    }
    select.from = vec![TableWithJoins {
        relation: table.factor.clone(),
        joins: Vec::new(),
    }];
    Ok(factor)
}

/// The conditions of `START WITH` and `CONNECT BY`.
fn clauses(
    select: &Select,
    table: &Table,
    source: &str,
    renaming: &[items::Item],
) -> SfResult<(Option<Expr>, Condition)> {
    let mut start = None;
    let mut found = None;
    for clause in &select.connect_by {
        match clause {
            ConnectByKind::StartWith { condition, .. } if start.is_none() => {
                start = Some((**condition).clone());
            }
            ConnectByKind::ConnectBy {
                nocycle: false,
                relationships: exprs,
                ..
            } if found.is_none() => found = Some(condition(exprs, &table.alias, source, renaming)?),
            ConnectByKind::ConnectBy { nocycle: true, .. } => {
                return Err(syntax("CONNECT BY has no NOCYCLE"));
            }
            _ => return Err(syntax("START WITH or CONNECT BY is given twice")),
        }
    }
    let found = found.ok_or_else(|| syntax("START WITH needs a CONNECT BY"))?;
    Ok((start, found))
}

/// The query of the recursion, made like `query`, which has its own clauses.
fn recursion(
    name: &str,
    query: &Query,
    table: &Table,
    start: Option<Expr>,
    condition: Condition,
    carried: &Carried,
) -> SfResult<Query> {
    let source = source(table, carried)?;
    let anchor = part(
        columns(table, &condition.keys, carried, true),
        TableWithJoins {
            relation: source.clone(),
            joins: Vec::new(),
        },
        start,
    )?;
    let step = part(
        columns(table, &condition.keys, carried, false),
        joined(name, source, condition.join)?,
        condition.filter,
    )?;
    let mut recursion = query.clone();
    recursion.with = None;
    recursion.order_by = None;
    recursion.limit_clause = None;
    recursion.fetch = None;
    recursion.body = Box::new(SetExpr::SetOperation {
        op: SetOperator::Union,
        set_quantifier: SetQuantifier::All,
        left: Box::new(SetExpr::Select(Box::new(anchor))),
        right: Box::new(SetExpr::Select(Box::new(step))),
    });
    Ok(recursion)
}

/// Whether `WHERE` reads the list's item named `LEVEL`, and `000904` for a
/// `LEVEL` there that it can't read.
fn level_of_the_list(select: &Select, items: &[SelectItem], joined: bool) -> SfResult<bool> {
    // `LEVEL` in `WHERE` is the table's column, or unknown, which the engine
    // finds. Beside a list that reads the level, Snowflake reads the list's
    // item named `LEVEL` there, whatever it is, and fails with `000904` without
    // one (recorded 2026-12-30).
    if !(select.selection.iter().any(reads_level) && items.iter().any(reads_level_column)) {
        return Ok(false);
    }
    // Over a join the tables' columns aren't known, and a column `LEVEL` of one
    // of them is `002025`.
    let named = |i| name_of(i).is_some_and(|name| name == LEVEL);
    if joined || !items.iter().any(named) {
        return Err(invalid(LEVEL));
    }
    Ok(true)
}

/// Writes `query`, a SELECT with `CONNECT BY`, as a recursion.
fn hierarchy(query: &mut Query, number: usize, source: &OnDemand) -> SfResult<()> {
    let SetExpr::Select(select) = &*query.body else {
        return Ok(());
    };
    let mut select = select.clone();
    // Snowflake fails a hierarchy in a condition of another (recorded
    // 2026-12-28).
    let mut rest = select.clone();
    rest.from.clear();
    if crate::walk::Visit::visit(&*rest, &mut Rewritten).is_break() {
        return Err(unsupported(
            "with another one in its SELECT list or conditions",
        ));
    }
    // The names of items without one are their texts as written.
    let texts = source.get().and_then(|source| source.items(&select));
    let joined = join::is_join(&select);
    if joined {
        join::flatten(&mut select, texts.as_deref())?;
    }
    // Each hierarchy of a statement has its own names.
    let suffix = match number {
        1 => String::new(),
        n => format!("_{n}"),
    };
    let source_name = format!("{SOURCE}{suffix}");
    let (factor, alias) = source_of(&select)?;
    let table = Table {
        factor: named(&source_name, &alias)?,
        alias,
    };
    // Over a join, `join.rs` has done this by the tables' names.
    let renaming = if joined {
        Vec::new()
    } else {
        let aggregated = select.projection.iter().any(|i| functions(i).aggregate);
        items::renaming(&select, &table.alias, aggregated)
    };
    let (start, condition) = clauses(&select, &table, &source_name, &renaming)?;
    if !matches!(&select.group_by, GroupByExpr::Expressions(e, m) if e.is_empty() && m.is_empty())
        || select.having.is_some()
        || select.qualify.is_some()
    {
        return Err(syntax(
            "a query with CONNECT BY has no GROUP BY, HAVING or QUALIFY",
        ));
    }
    if start
        .iter()
        .chain(&select.selection)
        .any(has_hierarchy_function)
    {
        return Err(unsupported("with a hierarchy function in a condition"));
    }
    let name = if check_calls(&select.projection, &table, condition.child.as_ref())? {
        format!("{AGGREGATED}{suffix}")
    } else {
        format!("{RECURSION}{suffix}")
    };
    let name = name.as_str();
    let mut carried = Carried::default();
    let mut items = select
        .projection
        .iter()
        .enumerate()
        .map(|(i, listed)| {
            let text = texts.as_ref().and_then(|t| t.get(i)).copied();
            item(listed, text, &table.alias, joined, &mut carried)
        })
        .collect::<SfResult<Vec<_>>>()?;
    let read = orderable(&select, &table.alias, joined);
    let sorted_around = check_order(query, &items, &read)?;
    let level_in_where = level_of_the_list(&select, &items, joined)?;
    exclude(&mut items, &carried);

    let mut condition = condition;
    let subqueries = std::mem::take(&mut condition.subqueries);
    let recursion = recursion(name, query, &table, start, condition, &carried)?;
    let mut body = select;
    if let Some(selection) = &mut body.selection {
        items::mark_where(selection, &renaming, &table.alias)?;
        // The item's name is marked as others are, to be `002025` beside a
        // column of the table.
        if level_in_where {
            items::mark_level(selection);
        }
    }
    body.projection = items;
    body.connect_by = Vec::new();
    // Snowflake reads `TOP` here and returns every row (recorded 2026-12-28).
    body.top = None;
    body.top_before_distinct = false;
    body.from = vec![TableWithJoins {
        relation: named(name, &table.alias)?,
        joins: Vec::new(),
    }];
    let mut ctes = vec![read_once(&source_name, factor)?];
    ctes.extend(subqueries);
    ctes.push(cte(name, recursion));
    if let Some(hidden) = sorted_around {
        body = Box::new(around(*body, &table.alias, &hidden)?);
    }
    *query.body = SetExpr::Select(body);
    add_ctes(query, ctes);
    Ok(())
}
