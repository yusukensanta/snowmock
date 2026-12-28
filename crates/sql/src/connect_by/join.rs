//! `CONNECT BY` over a join (#661): the join becomes a subquery, which the
//! hierarchy reads as its one source.
//!
//! ```sql
//! SELECT h.id, g.tag FROM h, g WHERE g.id = h.id AND h.id <> 2 …
//! -- becomes
//! SELECT j."H.ID" AS "ID", j."G.TAG" AS "TAG"
//!   FROM (SELECT h.id AS "H.ID", g.tag AS "G.TAG", … FROM h, g WHERE g.id = h.id) j
//!  WHERE j."H.ID" <> 2 …
//! ```
//!
//! The tables' columns aren't known here, so each column has to be written with
//! its table's name. Where Snowflake applies a condition of `WHERE` depends on
//! the tables it reads (recorded 2026-12-28): one over several tables before
//! the walk, one over a single table after it, except over a table that a
//! `LEFT JOIN` can fill with `NULL`, which is before.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    ConnectByKind, Expr, Ident, JoinConstraint, JoinOperator, ObjectNamePart, Query, Select,
    SelectItem, SetExpr, Statement, TableFactor, TableWithJoins, VisitorMut,
};

use super::join_names::{self, Output, Read};
use super::{LEVEL, and, canonical, conjuncts, functions, quoted, unsupported};
use crate::limits;
use crate::source::computed_name;
use crate::walk::VisitMut;

/// The alias of the subquery that the join becomes.
const JOINED: &str = "\u{1d}JOIN";

/// Whether the `FROM` of `select` is more than one table or subquery.
pub(super) fn is_join(select: &Select) -> bool {
    !matches!(select.from.as_slice(), [from] if from.joins.is_empty())
}

/// A table of the join: its name in the query, and whether a `LEFT JOIN` can
/// fill its columns with `NULL`.
pub(super) struct Joined {
    name: String,
    nullable: bool,
}

fn joined(relation: &TableFactor, nullable: bool) -> SfResult<Joined> {
    let name = match relation {
        TableFactor::Table {
            name,
            alias,
            args: None,
            sample: None,
            ..
        } => (alias.as_ref().map(|a| canonical(&a.name))).or_else(|| {
            let last = name.0.last().and_then(ObjectNamePart::as_ident);
            last.map(canonical)
        }),
        TableFactor::Derived {
            lateral: false,
            alias: Some(alias),
            sample: None,
            ..
        } => Some(canonical(&alias.name)),
        _ => None,
    };
    let name = name.ok_or_else(|| {
        unsupported("over a join of anything but tables and subqueries with an alias")
    })?;
    Ok(Joined { name, nullable })
}

/// The tables of `from`, joined by a comma, `JOIN`, `CROSS JOIN` or `LEFT JOIN`.
fn tables(from: &[TableWithJoins]) -> SfResult<Vec<Joined>> {
    let mut tables = Vec::new();
    for TableWithJoins { relation, joins } in from {
        tables.push(joined(relation, false)?);
        for join in joins {
            let (constraint, nullable) = match &join.join_operator {
                JoinOperator::Join(c) | JoinOperator::Inner(c) | JoinOperator::CrossJoin(c) => {
                    (c, false)
                }
                JoinOperator::Left(c) | JoinOperator::LeftOuter(c) => (c, true),
                _ => return Err(unsupported("over this kind of join")),
            };
            if !matches!(constraint, JoinConstraint::On(_) | JoinConstraint::None) {
                return Err(unsupported("over a join with USING or NATURAL"));
            }
            tables.push(joined(&join.relation, nullable)?);
        }
    }
    let names: BTreeSet<&str> = tables.iter().map(|t| t.name.as_str()).collect();
    if names.len() != tables.len() {
        return Err(unsupported("over a join with a name twice"));
    }
    Ok(tables)
}

/// The table, by its place, and the column that `expr` names, in brackets or
/// not.
pub(super) fn column_of(mut expr: &Expr, tables: &[Joined]) -> Option<(usize, Ident)> {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    let Expr::CompoundIdentifier(parts) = expr else {
        return None;
    };
    let [table, column] = parts.as_slice() else {
        return None;
    };
    let table = canonical(table);
    let at = tables.iter().position(|t| t.name == table)?;
    Some((at, column.clone()))
}

impl Joined {
    pub(super) fn name(&self) -> &str {
        &self.name
    }
}

/// Gives each column of an expression the name it has in the subquery.
struct Rename<'a> {
    tables: &'a [Joined],
    /// The columns read, by table and name: what the subquery selects.
    columns: &'a mut BTreeMap<(usize, String), (Ident, Ident)>,
    /// The tables that the expression reads.
    read: BTreeSet<usize>,
    /// How many queries the walk is in.
    depth: usize,
    error: Option<SfError>,
}

impl Rename<'_> {
    fn table(&self, name: &Ident) -> Option<usize> {
        let name = canonical(name);
        self.tables.iter().position(|t| t.name == name)
    }

    fn fail(&mut self, what: &str) -> ControlFlow<()> {
        self.error = Some(unsupported(what));
        ControlFlow::Break(())
    }
}

fn name_in_subquery(table: &str, column: &str) -> String {
    format!("{table}\u{1d}{column}")
}

impl VisitorMut for Rename<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        // A subquery's names are its own, but for those of the join.
        if self.depth > 0 {
            return match expr {
                Expr::CompoundIdentifier(parts)
                    if parts.len() > 1 && self.table(&parts[parts.len() - 2]).is_some() =>
                {
                    self.fail("over a join with a subquery that reads its columns")
                }
                _ => ControlFlow::Continue(()),
            };
        }
        match expr {
            Expr::Identifier(id) if canonical(id) == LEVEL => ControlFlow::Continue(()),
            Expr::Identifier(_) => self.fail("over a join with a column without its table's name"),
            Expr::CompoundIdentifier(parts) => {
                let found = match parts.as_slice() {
                    [table, column] if canonical(column) != LEVEL => self
                        .table(table)
                        .map(|t| (t, table.clone(), column.clone())),
                    _ => None,
                };
                let Some((at, table, column)) = found else {
                    return self.fail("over a join with this name");
                };
                let name = name_in_subquery(&self.tables[at].name, &canonical(&column));
                self.read.insert(at);
                *expr = Expr::CompoundIdentifier(vec![quoted(JOINED), quoted(&name)]);
                self.columns
                    .entry((at, canonical(&column)))
                    .or_insert((table, column));
                ControlFlow::Continue(())
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

/// Renames the columns of `expr` and returns the tables it reads.
fn rename(
    expr: &mut impl VisitMut,
    tables: &[Joined],
    columns: &mut BTreeMap<(usize, String), (Ident, Ident)>,
) -> SfResult<BTreeSet<usize>> {
    let mut rename = Rename {
        tables,
        columns,
        read: BTreeSet::new(),
        depth: 0,
        error: None,
    };
    let _ = VisitMut::visit(expr, &mut rename);
    match rename.error {
        Some(error) => Err(error),
        None => Ok(rename.read),
    }
}

/// The name of an unaliased item, which the renaming would change.
fn item_name(expr: &Expr, text: Option<&str>) -> Option<String> {
    // Brackets don't change a column's name (recorded 2026-12-28).
    fn column(mut expr: &Expr) -> Option<String> {
        while let Expr::Nested(inner) = expr {
            expr = inner;
        }
        match expr {
            Expr::CompoundIdentifier(parts) => parts.last().map(canonical),
            _ => None,
        }
    }
    let root = match expr {
        Expr::Prefixed { prefix, value }
            if prefix.value.eq_ignore_ascii_case("CONNECT_BY_ROOT") =>
        {
            column(value)
        }
        _ => None,
    };
    let mut names_column = expr.clone();
    let qualified = crate::walk::visit_expressions_mut(&mut names_column, |e| match e {
        Expr::CompoundIdentifier(_) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break();
    column(expr).or(root).or_else(|| {
        qualified.then(|| computed_name(&text.map_or_else(|| expr.to_string(), str::to_string)))
    })
}

/// The tables that `expr`, of an `ON`, can read: all of them where it has a
/// column without its table's name.
fn reads(expr: &Expr, tables: &[Joined]) -> BTreeSet<usize> {
    let mut read = BTreeSet::new();
    let mut expr = expr.clone();
    let _ = crate::walk::visit_expressions_mut(&mut expr, |e| {
        match e {
            Expr::Identifier(_) => read.extend(0..tables.len()),
            Expr::CompoundIdentifier(parts) if parts.len() > 1 => {
                let name = canonical(&parts[parts.len() - 2]);
                read.extend(tables.iter().position(|t| t.name == name));
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    read
}

/// The tables that a join other than a `LEFT JOIN` reads in its `ON`.
fn read_by_inner_joins(from: &[TableWithJoins], tables: &[Joined]) -> BTreeSet<usize> {
    let mut read = BTreeSet::new();
    for join in from.iter().flat_map(|from| &from.joins) {
        if let JoinOperator::Join(JoinConstraint::On(on))
        | JoinOperator::Inner(JoinConstraint::On(on))
        | JoinOperator::CrossJoin(JoinConstraint::On(on)) = &join.join_operator
        {
            read.extend(reads(on, tables));
        }
    }
    read
}

/// The subquery that the hierarchy reads: the columns in `columns` of the
/// `joins`, with the conditions that go `before` the walk.
fn source(
    joins: Vec<TableWithJoins>,
    before: Option<Expr>,
    tables: &[Joined],
    columns: BTreeMap<(usize, String), (Ident, Ident)>,
    bare: Vec<Ident>,
) -> SfResult<TableWithJoins> {
    let mut statements = limits::parse("SELECT * FROM (SELECT 1) AS j")?;
    let Some(Statement::Query(query)) = statements.pop() else {
        return Err(SfError::internal("no SELECT"));
    };
    let SetExpr::Select(mut outer) = *query.body else {
        return Err(SfError::internal("no SELECT"));
    };
    let Some(mut from) = outer.from.pop() else {
        return Err(SfError::internal("no FROM"));
    };
    let TableFactor::Derived {
        subquery,
        alias: Some(alias),
        ..
    } = &mut from.relation
    else {
        return Err(SfError::internal("no subquery"));
    };
    alias.name = quoted(JOINED);
    let SetExpr::Select(source) = &mut *subquery.body else {
        return Err(SfError::internal("no SELECT"));
    };
    source.projection = columns
        .into_iter()
        .map(
            |((at, column), (table, written))| SelectItem::ExprWithAlias {
                expr: Expr::CompoundIdentifier(vec![table, written]),
                alias: quoted(&name_in_subquery(&tables[at].name, &column)),
            },
        )
        // Without its table's name, which the engine fails when several tables
        // have the column. Nothing reads these.
        .chain(
            bare.into_iter()
                .enumerate()
                .map(|(n, column)| SelectItem::ExprWithAlias {
                    expr: Expr::Identifier(column),
                    alias: quoted(&format!("\u{1d}BARE{n}")),
                }),
        )
        .collect();
    source.from = joins;
    source.selection = before;
    Ok(from)
}

/// Renames the columns of `START WITH` and `CONNECT BY`, once it is known what
/// their names read beside the result's, what `WHERE` reads after the walk and
/// what the paths read. Returns the names that several tables mustn't have.
fn hierarchy_clauses(
    clauses: &mut [ConnectByKind],
    tables: &[Joined],
    columns: &mut BTreeMap<(usize, String), (Ident, Ident)>,
    (outputs, after, paths): (&[Output], &[Read], &[Read]),
) -> SfResult<Vec<Ident>> {
    let mut start = Vec::new();
    let mut linked = Vec::new();
    for clause in clauses.iter() {
        match clause {
            ConnectByKind::StartWith { condition, .. } => {
                start.extend(join_names::reads(condition, tables));
            }
            ConnectByKind::ConnectBy { relationships, .. } => {
                for expr in relationships {
                    linked.extend(join_names::reads(expr, tables));
                }
            }
        }
    }
    let names = join_names::check(outputs, &start, &linked, after, paths)?;
    for clause in clauses {
        match clause {
            ConnectByKind::StartWith { condition, .. } => {
                rename(&mut **condition, tables, columns)?;
            }
            ConnectByKind::ConnectBy { relationships, .. } => {
                for expr in relationships {
                    names.read_priors(expr, tables);
                    rename(expr, tables, columns)?;
                }
            }
        }
    }
    Ok(names.bare)
}

/// Makes the join of `select` a subquery, and its clauses read that. `texts`
/// are those of its items as written.
pub(super) fn flatten(select: &mut Select, texts: Option<&[&str]>) -> SfResult<()> {
    let tables = tables(&select.from)?;
    let mut columns = BTreeMap::new();
    let mut outputs: Vec<Output> = Vec::new();
    let mut paths = Vec::new();

    for (i, item) in select.projection.iter_mut().enumerate() {
        // Snowflake fails an aggregate here with `002025` where the tables
        // share a column (recorded 2026-12-28).
        if functions(item).aggregate {
            return Err(unsupported("over a join with an aggregate"));
        }
        if let SelectItem::UnnamedExpr(expr) = item
            && let Some(name) = item_name(expr, texts.and_then(|t| t.get(i)).copied())
        {
            *item = SelectItem::ExprWithAlias {
                expr: expr.clone(),
                alias: quoted(&name),
            };
        }
        match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                paths.extend(join_names::path_reads(expr, &tables));
                let of = column_of(expr, &tables);
                let of = of.map(|(at, column)| (at, canonical(&column)));
                rename(expr, &tables, &mut columns)?;
                if let SelectItem::ExprWithAlias { alias, .. } = item {
                    outputs.push((canonical(alias), of));
                }
            }
            _ => return Err(unsupported("over a join with a wildcard")),
        }
    }

    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut all = Vec::new();
    if let Some(selection) = select.selection.take() {
        conjuncts(selection, &mut all);
    }
    // The tables whose rows with `NULL` a join can drop again.
    let mut matched = read_by_inner_joins(&select.from, &tables);
    let mut single_nullable = BTreeSet::new();
    let mut read_after = Vec::new();
    for mut expr in all {
        if crate::walk::Visit::visit(&expr, &mut super::Subqueries).is_break() {
            return Err(unsupported("over a join with a subquery in WHERE"));
        }
        let written = expr.clone();
        let read = rename(&mut expr, &tables, &mut columns)?;
        if read.len() > 1 {
            matched.extend(&read);
        } else {
            single_nullable.extend(read.iter().filter(|&&t| tables[t].nullable));
        }
        if read.len() > 1 || read.iter().any(|&t| tables[t].nullable) {
            if super::reads_level(&written) {
                return Err(unsupported(
                    "over a join with LEVEL in a condition that applies before the walk",
                ));
            }
            before.push(written);
        } else {
            read_after.extend(join_names::reads(&written, &tables));
            after.push(expr);
        }
    }
    // Snowflake has an internal error for such a condition (seen 2026-12-28),
    // so where it would apply isn't known.
    if single_nullable.iter().any(|t| matched.contains(t)) {
        return Err(unsupported(
            "over a LEFT JOIN that another join makes an inner one, with a condition in WHERE on its table",
        ));
    }
    select.selection = and(after);

    let bare = hierarchy_clauses(
        &mut select.connect_by,
        &tables,
        &mut columns,
        (&outputs, &read_after, &paths),
    )?;
    let from = source(
        std::mem::take(&mut select.from),
        and(before),
        &tables,
        columns,
        bare,
    )?;
    select.from = vec![from];
    Ok(())
}
