//! `PIVOT` over `ANY` and over a subquery, whose values come from the data.
//!
//! The service asks for the query that gives them, runs it and puts them in as
//! a list ([`SqlQuery::pivot_values`], [`SqlQuery::with_pivot_values`]), which
//! `pivot.rs` then writes like any other. It does so each time the statement
//! runs or is described.

use std::ops::ControlFlow;

use crate::walk::{Visit, VisitMut, visit_expressions};
use snowmock_core::civil::{OWN_TEXT, date_text, hex_text, time_text, timestamp_text};
use snowmock_core::{SfError, SfResult, Value};
use sqlparser::ast::{
    Cte, Distinct, Expr, ExprWithAlias, Ident, OrderByExpr, OrderByKind, PivotValueSource, Query,
    SelectItem, SetExpr, TableFactor, TableWithJoins, Visitor, VisitorMut, WindowType, With,
};

use crate::calls::PROBE;
use crate::ctes::Ctes;
use crate::merge::is_volatile;
use crate::pivot::{number, string_name, template};
use crate::pivot_values::EXPRESSION;
use crate::query::{SqlQuery, engine_expr_of};

/// The quote style of the alias that holds how a value is written in the name of
/// its column. No statement has it: Snowflake's dialect has no backquotes.
pub(crate) const WRITTEN: char = '`';

/// The query that gives the values of a `PIVOT`.
pub struct PivotValues {
    /// Its one column holds them.
    pub query: SqlQuery,
    /// Whether it gives them in their order already. Else the caller sorts them.
    pub ordered: bool,
    /// Whether it has a call of [`PROBE`], which can't run.
    pub probes: bool,
}

/// `001145` for a subquery of a `PIVOT` with `count` columns.
#[must_use]
pub fn pivot_columns_error(count: usize) -> SfError {
    SfError::new(
        "001145",
        "42601",
        format!(
            "SQL compilation error: Pivot subquery must select single column, but selected {count} \
             instead."
        ),
    )
}

/// Finds the first `PIVOT`, inner ones before those around them, whose values
/// aren't listed, and builds the query for them.
struct Find {
    ctes: Ctes<Cte>,
    /// Kept here and not in what a visit returns: every level of a deep tree
    /// would have room for it on the stack.
    found: Option<Box<Found>>,
}

struct Found {
    query: SfResult<(Query, bool)>,
    ctes: Vec<Cte>,
}

impl Visitor for Find {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.ctes.enter(query, Clone::clone);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.ctes.leave(query);
        ControlFlow::Continue(())
    }

    fn post_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        let TableFactor::Pivot {
            table,
            value_column,
            value_source,
            ..
        } = factor
        else {
            return ControlFlow::Continue(());
        };
        let query = match value_source {
            PivotValueSource::List(_) => return ControlFlow::Continue(()),
            PivotValueSource::Any(order_by) => any(table, value_column, order_by),
            PivotValueSource::Subquery(query) => subquery(query),
        };
        let ctes = self.ctes.visible().map(|entry| entry.known.clone());
        self.found = Some(Box::new(Found {
            query,
            ctes: ctes.collect(),
        }));
        ControlFlow::Break(())
    }
}

/// Stops at a `PIVOT` whose values aren't listed.
struct Has;

impl Visitor for Has {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Pivot { value_source, .. }
                if !matches!(value_source, PivotValueSource::List(_)) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

/// `SELECT DISTINCT <key> FROM <source> ORDER BY …`, or by another column
/// [`first_rows`].
fn any(table: &TableFactor, key: &[Expr], order_by: &[OrderByExpr]) -> SfResult<(Query, bool)> {
    let [key] = key else {
        return Err(SfError::not_supported("PIVOT over several columns"));
    };
    let mut query = template("SELECT DISTINCT a FROM t ORDER BY a")?;
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(SfError::internal("a PIVOT template that is no SELECT"));
    };
    select.projection = vec![sqlparser::ast::SelectItem::UnnamedExpr(key.clone())];
    select.from = vec![TableWithJoins {
        relation: table.clone(),
        joins: Vec::new(),
    }];
    let column = |expr: &Expr| match expr {
        Expr::Identifier(id) => Some(id.value.clone()),
        Expr::CompoundIdentifier(ids) => ids.last().map(|id| id.value.clone()),
        _ => None,
    };
    let Some(OrderByKind::Expressions(by)) = query.order_by.as_mut().map(|o| &mut o.kind) else {
        return Err(SfError::internal("a PIVOT template without ORDER BY"));
    };
    let Some(first) = by.first().cloned() else {
        return Err(SfError::internal("a PIVOT template without ORDER BY"));
    };
    let mut keys = Vec::new();
    let mut other = false;
    for item in order_by {
        let Some(name) = column(&item.expr) else {
            return Err(SfError::new(
                "001149",
                "42601",
                format!(
                    "SQL compilation error: Invalid ANY pivot order by must be column name in \
                     'order by {}'",
                    item.expr
                ),
            ));
        };
        let of_key = Some(name) == column(key);
        other |= !of_key;
        keys.push(if of_key {
            OrderByExpr {
                expr: key.clone(),
                ..item.clone()
            }
        } else {
            item.clone()
        });
    }
    if other {
        return Ok((first_rows(table, key, keys)?, true));
    }
    if keys.is_empty() {
        keys.push(OrderByExpr {
            expr: key.clone(),
            ..first
        });
    }
    *by = keys;
    Ok((query, true))
}

/// The values in the order of their first rows, when the source is sorted by
/// `order_by` (recorded 2026-12-27).
fn first_rows(table: &TableFactor, key: &Expr, order_by: Vec<OrderByExpr>) -> SfResult<Query> {
    let mut query = template(
        "SELECT snowmock_value FROM (SELECT a AS snowmock_value, \
         ROW_NUMBER() OVER (ORDER BY a) AS snowmock_place FROM t) AS snowmock_rows \
         GROUP BY snowmock_value ORDER BY MIN(snowmock_place)",
    )?;
    let internal = || SfError::internal("a PIVOT template of another shape");
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(internal());
    };
    let [from] = select.from.as_mut_slice() else {
        return Err(internal());
    };
    let TableFactor::Derived { subquery, .. } = &mut from.relation else {
        return Err(internal());
    };
    let SetExpr::Select(rows) = subquery.body.as_mut() else {
        return Err(internal());
    };
    let [
        SelectItem::ExprWithAlias { expr, .. },
        SelectItem::ExprWithAlias {
            expr: Expr::Function(number),
            ..
        },
    ] = rows.projection.as_mut_slice()
    else {
        return Err(internal());
    };
    *expr = key.clone();
    let Some(WindowType::WindowSpec(window)) = &mut number.over else {
        return Err(internal());
    };
    window.order_by = order_by;
    rows.from = vec![TableWithJoins {
        relation: table.clone(),
        joins: Vec::new(),
    }];
    Ok(query)
}

/// The subquery of `IN (<query>)`.
fn subquery(query: &Query) -> SfResult<(Query, bool)> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err(SfError::not_supported(
            "PIVOT over a subquery that is no single SELECT",
        ));
    };
    let ordered = query.order_by.is_some();
    if ordered && !matches!(select.distinct, Some(Distinct::Distinct)) {
        return Err(SfError::new(
            "001150",
            "42601",
            format!(
                "SQL compilation error: Invalid subquery pivot order by must be distinct query in \
                 '{query}'"
            ),
        ));
    }
    Ok((query.clone(), ordered))
}

/// Puts the list in the place of the first values that [`Find`] would report.
struct Fill(Option<Vec<ExprWithAlias>>);

impl VisitorMut for Fill {
    type Break = ();

    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if let TableFactor::Pivot { value_source, .. } = factor
            && !matches!(value_source, PivotValueSource::List(_))
            && let Some(list) = self.0.take()
        {
            *value_source = PivotValueSource::List(list);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// A float as Snowflake writes it in a name (recorded 2026-12-27), which is as
/// Java writes a double.
fn float_name(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        let sign = if value < 0.0 { "-" } else { "" };
        return format!("{sign}Infinity");
    }
    if value == 0.0 {
        // Also for -0.0.
        return "0.0".to_string();
    }
    let decimals = |mut digits: String| {
        if !digits.contains('.') {
            digits.push_str(".0");
        }
        digits
    };
    if (1e-3..1e7).contains(&value.abs()) {
        return decimals(value.to_string());
    }
    let scientific = format!("{value:e}");
    match scientific.split_once('e') {
        Some((mantissa, exponent)) => format!("{}E{exponent}", decimals(mantissa.to_string())),
        None => scientific,
    }
}

/// A value that the data holds, as an expression for the engine and as
/// Snowflake writes it in a name.
fn listed(value: &Value) -> SfResult<ExprWithAlias> {
    use sqlparser::ast::Value as Literal;
    // The alias of the aggregate goes into the quotes of a name that ends with
    // one, but not into those of `X'...'` (recorded).
    let mut quote = WRITTEN;
    let (expr, written) = match value {
        Value::Null => (Expr::value(Literal::Null), "NULL".to_string()),
        Value::Boolean(b) => (
            Expr::value(Literal::Boolean(*b)),
            if *b { "TRUE" } else { "FALSE" }.to_string(),
        ),
        Value::Text(text) => (
            Expr::value(Literal::SingleQuotedString(text.clone())),
            string_name(text),
        ),
        Value::Date(days) => {
            let text = date_text(*days);
            let name = string_name(&text);
            (own_cast(&text, "DATE")?, name)
        }
        Value::Number { unscaled, scale } => {
            let width = usize::from(*scale);
            let digits = format!("{:0>1$}", unscaled.unsigned_abs(), width + 1);
            let (whole, fraction) = digits.split_at(digits.len() - width);
            let sign = if *unscaled < 0 { "-" } else { "" };
            let text = format!("{sign}{whole}.{fraction}");
            let Some(name) = number(&format!("{whole}.{fraction}")) else {
                return Err(SfError::internal("a number that can't be written"));
            };
            (
                cast(&text, &format!("DECIMAL(38, {scale})"))?,
                format!("{sign}{name}"),
            )
        }
        Value::Float(float) => {
            let name = float_name(*float);
            // The engine tells -0.0 from 0.0, which are written alike.
            let text = match *float {
                zero if zero == 0.0 && zero.is_sign_negative() => "-0.0",
                _ => &name,
            };
            (cast(text, "DOUBLE")?, name)
        }
        Value::Time(nanos) => {
            let text = time_text(*nanos);
            let name = string_name(&text);
            (own_cast(&text, "TIME")?, name)
        }
        Value::TimestampNtz(nanos) => {
            let text = timestamp_text(*nanos);
            let name = format!("'{text}Z'");
            (own_cast(&text, "TIMESTAMP_NTZ")?, name)
        }
        // The instant in UTC, whatever the session's zone is.
        Value::TimestampLtz(nanos) => {
            let text = timestamp_text(*nanos);
            let name = format!("'{text}Z'");
            let instant = own_cast(&format!("{text} +0000"), "TIMESTAMP_TZ")?;
            (to(instant, "TIMESTAMP_LTZ")?, name)
        }
        // With the offset in minutes, a day added (recorded).
        Value::TimestampTz {
            nanos,
            offset_minutes,
        } => {
            let offset = i128::from(*offset_minutes);
            let wall = timestamp_text(nanos + offset * 60 * 1_000_000_000);
            let sign = if offset < 0 { '-' } else { '+' };
            let (hours, minutes) = (offset.abs() / 60, offset.abs() % 60);
            let written = format!("{wall} {sign}{hours:02}{minutes:02}");
            let name = format!("'{}Ztz={}'", timestamp_text(*nanos), offset + 1440);
            (own_cast(&written, "TIMESTAMP_TZ")?, name)
        }
        Value::Binary(bytes) => {
            quote = EXPRESSION;
            let hex = hex_text(bytes);
            (hex_literal(&hex)?, format!("X'{hex}'"))
        }
    };
    Ok(ExprWithAlias {
        expr,
        alias: Some(Ident::with_quote(quote, written)),
    })
}

/// `CAST('<text>' AS <ty>)` for the engine; neither has a quote.
fn cast(text: &str, ty: &str) -> SfResult<Expr> {
    for_engine(&format!("SELECT CAST('{text}' AS {ty})"))
}

/// [`cast`] of the text of a date, time or timestamp, which no input format of
/// the session is to read.
fn own_cast(text: &str, ty: &str) -> SfResult<Expr> {
    cast(&format!("{OWN_TEXT}{text}"), ty)
}

/// `CAST(<value> AS <ty>)` for the engine, of a value that is that already.
fn to(value: Expr, ty: &str) -> SfResult<Expr> {
    let mut cast = template_expr(&format!("SELECT CAST(NULL AS {ty})"))?;
    if let Expr::Cast { expr, .. } = &mut cast {
        **expr = value;
    }
    Ok(engine_expr_of(cast).0)
}

fn hex_literal(hex: &str) -> SfResult<Expr> {
    for_engine(&format!("SELECT X'{hex}'"))
}

/// The expression that `sql` selects, rewritten as one of a statement is: what
/// is put into a compiled one gets no rewrite of its own.
fn for_engine(sql: &str) -> SfResult<Expr> {
    Ok(engine_expr_of(template_expr(sql)?).0)
}

fn template_expr(sql: &str) -> SfResult<Expr> {
    let query = template(sql)?;
    if let SetExpr::Select(select) = *query.body
        && let Some(sqlparser::ast::SelectItem::UnnamedExpr(expr)) =
            select.projection.into_iter().next()
    {
        return Ok(expr);
    }
    Err(SfError::internal("a template that is no expression"))
}

impl SqlQuery {
    /// The query for the values of a `PIVOT` over `ANY` or a subquery, if there
    /// is one left. It reads the `WITH` queries that the clause can.
    ///
    /// # Errors
    /// `001149` for `ANY` ordered by no column, `001150` for an ordered subquery
    /// without `DISTINCT`.
    pub fn pivot_values(&self) -> SfResult<Option<PivotValues>> {
        // `Find` copies the `WITH` queries that it passes.
        if Visit::visit(self.query(), &mut Has).is_continue() {
            return Ok(None);
        }
        let mut find = Find {
            ctes: Ctes::new(),
            found: None,
        };
        let _ = Visit::visit(self.query(), &mut find);
        let Some(found) = find.found else {
            return Ok(None);
        };
        let Found { query, ctes } = *found;
        let (mut query, ordered) = query?;
        if !ctes.is_empty() {
            let mut all = ctes;
            let mut recursive = self.query().with.as_ref().is_some_and(|w| w.recursive);
            if let Some(own) = query.with.take() {
                recursive |= own.recursive;
                all.extend(own.cte_tables);
            }
            let mut with: With = template("WITH a AS (SELECT 1) SELECT 1")?
                .with
                .ok_or_else(|| SfError::internal("a template without WITH"))?;
            with.recursive = recursive;
            with.cte_tables = all;
            query.with = Some(with);
        }
        // The values are read apart from the rows, so both have to be the same.
        if is_volatile(&query) || crate::sample::is_in(&query) {
            return Err(SfError::not_supported(
                "PIVOT over ANY or a subquery with random values, samples or sequences",
            ));
        }
        let probes = visit_expressions(&query, |e| match e {
            Expr::Function(f) if matches!(f.name.0.as_slice(), [one] if one.to_string() == PROBE) => {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        })
        .is_break();
        let mut values = self.clone();
        *values.query_mut() = query;
        Ok(Some(PivotValues {
            query: values,
            ordered,
            probes,
        }))
    }

    /// The query with `values` as the list that [`Self::pivot_values`] asked for.
    ///
    /// # Errors
    /// Not supported for a value of a type whose name isn't known.
    pub fn with_pivot_values(&self, values: &[Value]) -> SfResult<Self> {
        let list = values.iter().map(listed).collect::<SfResult<Vec<_>>>()?;
        let mut filled = self.clone();
        let _ = VisitMut::visit(filled.query_mut(), &mut Fill(Some(list)));
        Ok(filled)
    }
}
