//! `START WITH … CONNECT BY`, as a recursive `WITH` query (#661).
//!
//! [`rewrite`] turns the one form that is supported, a hierarchy over one
//! table with `PRIOR` equalities, into a recursion that the engine runs:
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
//! The path of a row has the values that `PRIOR` reads of it and of its
//! ancestors. A value that comes again would give the same children again,
//! without an end, so [`PATH_FUNCTION`] fails for it.

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    BinaryOperator, ConnectByKind, Cte, ExcludeSelectItem, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, GroupByExpr, Ident, ObjectName, ObjectNamePart,
    OrderByKind, Query, Select, SelectItem, SetExpr, SetOperator, SetQuantifier, Statement,
    TableAlias, TableFactor, TableWithJoins, Value, VisitMut, VisitorMut,
    WildcardAdditionalOptions, With,
};

use crate::limits;
use crate::query::{call, canon_ident};
use crate::source::{Source, computed_name};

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

/// Writes each query of `statement` that has `CONNECT BY` as a recursion.
///
/// # Errors
/// `000904` where Snowflake fails so, and `SNOWMOCK-0001` for a form that
/// isn't supported.
pub(crate) fn rewrite(statement: &mut Statement, sql: &str) -> SfResult<()> {
    let mut rewrite = Rewrite {
        source: Source::new(sql),
        count: 0,
        error: None,
    };
    let _ = VisitMut::visit(statement, &mut rewrite);
    rewrite.error.map_or(Ok(()), Err)
}

struct Rewrite<'a> {
    source: Option<Source<'a>>,
    count: usize,
    error: Option<SfError>,
}

impl VisitorMut for Rewrite<'_> {
    type Break = ();

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let SetExpr::Select(select) = &*query.body else {
            return ControlFlow::Continue(());
        };
        if select.connect_by.is_empty() {
            return ControlFlow::Continue(());
        }
        self.count += 1;
        match hierarchy(query, self.count, self.source.as_ref()) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => {
                self.error = Some(error);
                ControlFlow::Break(())
            }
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

/// The table of the `FROM`: what the query calls it, and the name of its columns.
struct Table {
    factor: TableFactor,
    alias: String,
}

fn table(select: &Select) -> SfResult<Table> {
    let [TableWithJoins { relation, joins }] = select.from.as_slice() else {
        return Err(unsupported("over more than one table"));
    };
    let TableFactor::Table {
        name,
        alias,
        args: None,
        sample: None,
        ..
    } = relation
    else {
        return Err(unsupported("over anything but a table"));
    };
    if !joins.is_empty() {
        return Err(unsupported("over a join"));
    }
    if alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
        return Err(unsupported("over a table with column names in its alias"));
    }
    let last = name.0.last().and_then(ObjectNamePart::as_ident);
    let alias = alias
        .as_ref()
        .map(|a| canonical(&a.name))
        .or_else(|| last.map(canonical))
        .ok_or_else(|| unsupported("over this table"))?;
    Ok(Table {
        factor: relation.clone(),
        alias,
    })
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

/// `child = PRIOR parent` for each condition: the pairs of columns.
fn relationships(exprs: &[Expr], table: &str) -> SfResult<Vec<(Ident, Ident)>> {
    let mut pairs = Vec::new();
    let mut rest: Vec<&Expr> = exprs.iter().collect();
    rest.reverse();
    while let Some(expr) = rest.pop() {
        let Expr::BinaryOp { left, op, right } = expr else {
            if let Expr::Nested(inner) = expr {
                rest.push(inner);
                continue;
            }
            return Err(unsupported("with a condition other than a PRIOR equality"));
        };
        if *op == BinaryOperator::And {
            rest.push(right);
            rest.push(left);
            continue;
        }
        let pair = match (&**left, &**right) {
            _ if *op != BinaryOperator::Eq => None,
            (Expr::Prior(parent), child) | (child, Expr::Prior(parent)) => {
                own_column(child, table).zip(own_column(parent, table))
            }
            _ => None,
        };
        let pair =
            pair.ok_or_else(|| unsupported("with a condition other than a PRIOR equality"))?;
        pairs.push(pair);
    }
    Ok(pairs)
}

/// Whether `expr` names `LEVEL` anywhere.
fn has_level<T: VisitMut + Clone>(tree: &T) -> bool {
    let mut tree = tree.clone();
    sqlparser::ast::visit_expressions_mut(&mut tree, |expr| match expr {
        Expr::Identifier(id) if canonical(id) == LEVEL => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

fn has_hierarchy_function(item: &SelectItem) -> bool {
    let mut item = item.clone();
    sqlparser::ast::visit_expressions_mut(&mut item, |expr| {
        let found = match expr {
            Expr::Prior(_) => true,
            Expr::Function(f) => f
                .name
                .0
                .last()
                .and_then(ObjectNamePart::as_ident)
                .is_some_and(|name| canonical(name) == "SYS_CONNECT_BY_PATH"),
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

/// Whether a function of `item` has `*` or `t.*` among its arguments, other than
/// `COUNT(*)`, which counts rows.
fn has_wildcard_argument(item: &SelectItem) -> bool {
    let mut item = item.clone();
    sqlparser::ast::visit_expressions_mut(&mut item, |expr| {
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
    sqlparser::ast::Visit::visit(item, &mut Subqueries).is_break()
}

struct Subqueries;

impl sqlparser::ast::Visitor for Subqueries {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        ControlFlow::Break(())
    }
}

/// The item of the outer SELECT list for `item`: `LEVEL` is a column of the
/// recursion, and `*` leaves out the columns that it added.
fn item(item: &SelectItem, text: Option<&str>) -> SfResult<SelectItem> {
    let level = |expr: &mut Expr| {
        let _ = sqlparser::ast::visit_expressions_mut(expr, |e| {
            if matches!(e, Expr::Identifier(id) if canonical(id) == LEVEL) {
                *e = Expr::Identifier(quoted(LEVEL_COLUMN));
            }
            ControlFlow::<()>::Continue(())
        });
    };
    let mut item = item.clone();
    if has_hierarchy_function(&item) {
        return Err(unsupported(
            "with SYS_CONNECT_BY_PATH or PRIOR in the SELECT list",
        ));
    }
    // It would take in the columns that the recursion adds.
    if has_wildcard_argument(&item) {
        return Err(unsupported(
            "with a wildcard in a function other than COUNT(*)",
        ));
    }
    // A subquery's `LEVEL` is its own, which the replacement below would take.
    if has_level(&item) && has_subquery(&item) {
        return Err(unsupported("with LEVEL beside a subquery"));
    }
    match &mut item {
        SelectItem::UnnamedExpr(expr @ Expr::Identifier(_)) if has_level(expr) => {
            item = SelectItem::ExprWithAlias {
                expr: Expr::Identifier(quoted(LEVEL_COLUMN)),
                alias: quoted(LEVEL),
            };
        }
        SelectItem::UnnamedExpr(expr) if has_level(expr) => {
            let name = computed_name(&text.map_or_else(|| expr.to_string(), str::to_string));
            level(expr);
            item = SelectItem::ExprWithAlias {
                expr: expr.clone(),
                alias: quoted(&name),
            };
        }
        SelectItem::UnnamedExpr(_) => {}
        SelectItem::ExprWithAlias { expr, .. } => level(expr),
        SelectItem::Wildcard(options) => {
            if *options != WildcardAdditionalOptions::default() {
                return Err(unsupported("with options of a wildcard"));
            }
            options.opt_exclude = Some(ExcludeSelectItem::Multiple(
                [LEVEL_COLUMN, PATH_COLUMN]
                    .map(|name| ObjectName::from(vec![quoted(name)]))
                    .to_vec(),
            ));
        }
        SelectItem::QualifiedWildcard(..) => return Err(unsupported("with a qualified wildcard")),
        SelectItem::ExprWithAliases { .. } => {
            return Err(unsupported("with more than one name for an item"));
        }
    }
    Ok(item)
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

/// Snowflake's `ORDER BY` after `CONNECT BY` reads the result only (recorded
/// 2026-12-26).
fn check_order(query: &Query, items: &[SelectItem]) -> SfResult<()> {
    let Some(order_by) = &query.order_by else {
        return Ok(());
    };
    let OrderByKind::Expressions(exprs) = &order_by.kind else {
        return Ok(());
    };
    let wildcard = items.iter().any(|i| matches!(i, SelectItem::Wildcard(_)));
    for order in exprs {
        match &order.expr {
            Expr::Value(v) if matches!(v.value, Value::Number(..)) => {}
            Expr::Identifier(id) => {
                let name = canonical(id);
                let listed = items.iter().filter_map(name_of).any(|n| n == name);
                if !listed && (!wildcard || name == LEVEL) {
                    return Err(invalid(&name));
                }
            }
            _ => {
                return Err(unsupported(
                    "with ORDER BY other than a column of the result",
                ));
            }
        }
    }
    Ok(())
}

/// One SELECT of the recursion.
fn part(
    projection: Vec<SelectItem>,
    from: TableWithJoins,
    selection: Option<Expr>,
) -> SfResult<Select> {
    let mut statements = limits::parse("SELECT 1")?;
    let Some(Statement::Query(query)) = statements.pop() else {
        return Err(SfError::internal("no SELECT"));
    };
    let SetExpr::Select(mut select) = *query.body else {
        return Err(SfError::internal("no SELECT"));
    };
    select.projection = projection;
    select.from = vec![from];
    select.selection = selection;
    Ok(*select)
}

/// `join` of the step: the rows before with the table's.
fn joined(table: &Table, pairs: &[(Ident, Ident)]) -> SfResult<TableWithJoins> {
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
    from.relation = named(RECURSION, PARENT)?;
    let condition = pairs
        .iter()
        .map(|(child, parent)| Expr::BinaryOp {
            left: Box::new(Expr::CompoundIdentifier(vec![
                quoted(&table.alias),
                child.clone(),
            ])),
            op: BinaryOperator::Eq,
            right: Box::new(Expr::CompoundIdentifier(vec![
                quoted(PARENT),
                parent.clone(),
            ])),
        })
        .reduce(|left, right| Expr::BinaryOp {
            left: Box::new(left),
            op: BinaryOperator::And,
            right: Box::new(right),
        })
        .ok_or_else(|| unsupported("without a condition"))?;
    let join = from
        .joins
        .first_mut()
        .ok_or_else(|| SfError::internal("no JOIN"))?;
    join.relation = table.factor.clone();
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

/// The items of one SELECT of the recursion: the table's columns, the level and
/// the path.
fn columns(table: &Table, level: Expr, path: Expr, keys: &[(Ident, Ident)]) -> Vec<SelectItem> {
    let mut values = vec![path];
    values.extend(
        keys.iter().map(|(_, parent)| {
            Expr::CompoundIdentifier(vec![quoted(&table.alias), parent.clone()])
        }),
    );
    let named = |expr, name| SelectItem::ExprWithAlias {
        expr,
        alias: quoted(name),
    };
    vec![
        SelectItem::QualifiedWildcard(
            sqlparser::ast::SelectItemQualifiedWildcardKind::ObjectName(ObjectName::from(vec![
                quoted(&table.alias),
            ])),
            WildcardAdditionalOptions::default(),
        ),
        named(level, LEVEL_COLUMN),
        named(call(PATH_FUNCTION, values), PATH_COLUMN),
    ]
}

/// A child's column and the parent's column that it equals.
type Pairs = Vec<(Ident, Ident)>;

/// The condition of `START WITH` and the pairs of `CONNECT BY`.
fn clauses(select: &Select, table: &Table) -> SfResult<(Option<Expr>, Pairs)> {
    let mut start = None;
    let mut pairs = None;
    for clause in &select.connect_by {
        match clause {
            ConnectByKind::StartWith { condition, .. } if start.is_none() => {
                start = Some((**condition).clone());
            }
            ConnectByKind::ConnectBy {
                nocycle: false,
                relationships: exprs,
                ..
            } if pairs.is_none() => pairs = Some(relationships(exprs, &table.alias)?),
            _ => return Err(unsupported("with NOCYCLE or a clause given twice")),
        }
    }
    let pairs = pairs.ok_or_else(|| unsupported("without CONNECT BY"))?;
    Ok((start, pairs))
}

/// The query of the recursion, made like `query`, which has its own clauses.
fn recursion(
    query: &Query,
    table: &Table,
    start: Option<Expr>,
    pairs: &[(Ident, Ident)],
) -> SfResult<Query> {
    let number_of = |n: &str| Expr::value(Value::Number(n.into(), false));
    let text = |t: &str| Expr::value(Value::SingleQuotedString(t.to_string()));
    let anchor = part(
        columns(table, number_of("1"), text(""), pairs),
        TableWithJoins {
            relation: table.factor.clone(),
            joins: Vec::new(),
        },
        start,
    )?;
    let step = part(
        columns(
            table,
            Expr::BinaryOp {
                left: Box::new(column(PARENT, LEVEL_COLUMN)),
                op: BinaryOperator::Plus,
                right: Box::new(number_of("1")),
            },
            column(PARENT, PATH_COLUMN),
            pairs,
        ),
        joined(table, pairs)?,
        None,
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

/// Writes `query`, a SELECT with `CONNECT BY`, as a recursion.
fn hierarchy(query: &mut Query, number: usize, source: Option<&Source>) -> SfResult<()> {
    let SetExpr::Select(select) = &*query.body else {
        return Ok(());
    };
    let select = select.clone();
    if number > 1 {
        return Err(unsupported("more than once in a statement"));
    }
    let table = table(&select)?;
    let (start, pairs) = clauses(&select, &table)?;
    if !matches!(&select.group_by, GroupByExpr::Expressions(e, m) if e.is_empty() && m.is_empty())
        || select.having.is_some()
        || select.qualify.is_some()
    {
        return Err(unsupported("with GROUP BY, HAVING or QUALIFY"));
    }
    if start.iter().chain(&select.selection).any(has_level) {
        return Err(invalid(LEVEL));
    }
    check_order(query, &select.projection)?;
    // The names of items without one are their texts as written.
    let texts = source.and_then(|source| source.items(&select));
    let items = select
        .projection
        .iter()
        .enumerate()
        .map(|(i, listed)| item(listed, texts.as_ref().and_then(|t| t.get(i)).copied()))
        .collect::<SfResult<Vec<_>>>()?;

    let recursion = recursion(query, &table, start, &pairs)?;
    let mut body = select;
    body.projection = items;
    body.connect_by = Vec::new();
    body.from = vec![TableWithJoins {
        relation: named(RECURSION, &table.alias)?,
        joins: Vec::new(),
    }];
    let cte = Cte {
        alias: TableAlias {
            // Written before the CTE's own `AS`.
            explicit: false,
            name: quoted(RECURSION),
            columns: Vec::new(),
            at: None,
        },
        query: Box::new(recursion),
        from: None,
        materialized: None,
        closing_paren_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
    };
    *query.body = SetExpr::Select(body);
    match &mut query.with {
        Some(with) => {
            with.recursive = true;
            with.cte_tables.push(cte);
        }
        None => {
            query.with = Some(With {
                with_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
                recursive: true,
                cte_tables: vec![cte],
            });
        }
    }
    Ok(())
}
