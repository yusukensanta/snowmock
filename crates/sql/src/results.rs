//! `LAST_QUERY_ID` and `TABLE(RESULT_SCAN(…))`: what a query reads of the
//! statements before it.
//!
//! Both are gone before the engine sees the query. A query's id is a constant
//! of the statement, and an earlier result is a table that the service holds
//! ([`SqlQuery::with_results`]). Their arguments are constants on Snowflake
//! too (recorded 2026-12-26, `docs/internals/query-results.md`).

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, Select,
    TableAlias, TableFactor, UnaryOperator, Value, VisitMut, VisitorMut,
};

use crate::names::ObjName;
use crate::query::{BindLiteral, SqlQuery, constant_text};

const LAST_QUERY_ID: &str = "LAST_QUERY_ID";
const RESULT_SCAN: &str = "RESULT_SCAN";

/// The service's side of [`SqlQuery::with_results`].
pub trait Results {
    /// The id of a statement of the session: 1 is its first, -1 its last.
    fn query_id(&self, index: i128) -> Option<String>;

    /// The name of the table that holds the result of the query `id`; `None`
    /// is the id NULL.
    ///
    /// # Errors
    /// For a query without a result that can be read.
    fn result(&self, id: Option<&str>) -> SfResult<ObjName>;
}

fn compilation(code: &str, sqlstate: &str, what: &str) -> SfError {
    SfError::new(code, sqlstate, format!("SQL compilation error:\n{what}"))
}

/// The arguments if `expr` is a call of `name`.
fn call<'a>(expr: &'a Expr, name: &str) -> Option<&'a Function> {
    match expr {
        Expr::Function(f)
            if f.name.0.len() == 1
                && f.name.0[0].as_ident().is_some_and(|id| {
                    id.value.eq_ignore_ascii_case(name)
                        && (id.quote_style.is_none() || id.value == name)
                }) =>
        {
            Some(f)
        }
        _ => None,
    }
}

fn arguments(f: &Function) -> Vec<&FunctionArg> {
    match &f.args {
        FunctionArguments::List(list) => list.args.iter().collect(),
        _ => Vec::new(),
    }
}

/// The value of a whole number, with its signs.
fn whole(expr: &Expr) -> Option<i128> {
    match expr {
        Expr::Value(v) => match &v.value {
            Value::Number(n, _) => n.parse().ok(),
            _ => None,
        },
        Expr::UnaryOp { op, expr } => match op {
            UnaryOperator::Minus => whole(expr)?.checked_neg(),
            UnaryOperator::Plus => whole(expr),
            _ => None,
        },
        Expr::Nested(expr) => whole(expr),
        _ => None,
    }
}

fn is_null(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(v) if v.value == Value::Null)
}

/// The id that a call of `LAST_QUERY_ID` gives.
fn last_query_id(f: &Function, results: &dyn Results) -> SfResult<Option<String>> {
    let args = arguments(f);
    let arg = match args.as_slice() {
        [] => return Ok(results.query_id(-1)),
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))] => arg,
        [_] => return Err(SfError::not_supported(format!("the argument of {f}"))),
        many => {
            let shown: Vec<String> = many.iter().map(ToString::to_string).collect();
            return Err(compilation(
                "000939",
                "22023",
                &format!(
                    "too many arguments for function [{LAST_QUERY_ID}({})] expected 1, got {}",
                    shown.join(", "),
                    many.len()
                ),
            ));
        }
    };
    if is_null(arg) {
        return Ok(None);
    }
    if let Some(index) = whole(arg) {
        return Ok(results.query_id(index));
    }
    let found = match (arg, constant_text(arg)) {
        (_, Some(text)) => format!("TO_NUMBER('{text}', 18, 0)"),
        (Expr::Value(v), None) if matches!(v.value, Value::Number(..)) => {
            format!("CAST({arg} AS NUMBER(18,0))")
        }
        _ => arg.to_string(),
    };
    Err(compilation(
        "001015",
        "22023",
        &format!("argument 1 to function {LAST_QUERY_ID} needs to be constant, found '{found}'"),
    ))
}

/// The table that a call of `RESULT_SCAN` reads. Snowflake ignores a second
/// argument.
fn result(f: &Function, results: &dyn Results) -> SfResult<ObjName> {
    let args = arguments(f);
    let arg = match args.first() {
        None => return results.result(results.query_id(-1).as_deref()),
        Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))) => arg,
        Some(_) => return Err(SfError::not_supported(format!("the argument of {f}"))),
    };
    if let Some(call) = call(arg, LAST_QUERY_ID) {
        return results.result(last_query_id(call, results)?.as_deref());
    }
    if let Some(id) = constant_text(arg) {
        return results.result(Some(id));
    }
    if let Some(index) = whole(arg) {
        return results.result(results.query_id(index).as_deref());
    }
    if is_null(arg) {
        return Err(compilation(
            "001045",
            "22023",
            "argument needs to be a string: '1'",
        ));
    }
    let found = match arg {
        Expr::Function(f) => f.name.to_string().to_lowercase(),
        other => other.to_string(),
    };
    Err(compilation(
        "001015",
        "22023",
        &format!("argument 1 to function 48 needs to be constant, found '{found}'"),
    ))
}

/// The call if `factor` is `TABLE(RESULT_SCAN(…))`.
fn scan(factor: &TableFactor) -> Option<(&Function, Option<&TableAlias>)> {
    match factor {
        TableFactor::TableFunction { expr, alias } => {
            call(expr, RESULT_SCAN).map(|f| (f, alias.as_ref()))
        }
        _ => None,
    }
}

struct Replace<'a>(&'a dyn Results);

impl Replace<'_> {
    fn table(&self, factor: &mut TableFactor) -> SfResult<()> {
        let Some((f, alias)) = scan(factor) else {
            return Ok(());
        };
        let name = result(f, self.0)?;
        let name = |alias: Option<&TableAlias>| match alias {
            // One name for a column changes nothing, as recorded.
            Some(alias) if alias.columns.len() > 1 => Err(compilation(
                "001087",
                "42601",
                "Mismatch between number of columns produced by 'RESULT_SCAN_T' and the number of aliases specified.",
            )),
            Some(alias) => Ok((alias.name.clone(), name)),
            None => Ok((Ident::with_quote('"', RESULT_SCAN), name)),
        };
        let (alias, name) = name(alias)?;
        let parts = name.0.into_iter().map(|part| Ident::with_quote('"', part));
        *factor = TableFactor::Table {
            name: ObjectName::from(parts.collect::<Vec<_>>()),
            alias: Some(TableAlias {
                explicit: true,
                name: alias,
                columns: Vec::new(),
                at: None,
            }),
            args: None,
            with_hints: Vec::new(),
            version: None,
            with_ordinality: false,
            partitions: Vec::new(),
            json_path: None,
            sample: None,
            index_directives: Vec::new(),
            inheritance: None,
        };
        Ok(())
    }

    fn id(&self, expr: &mut Expr) -> SfResult<()> {
        if let Some(f) = call(expr, LAST_QUERY_ID) {
            *expr = BindLiteral::Cast {
                text: last_query_id(f, self.0)?,
                ty: "VARCHAR".to_string(),
            }
            .into_expr()?;
        } else if call(expr, RESULT_SCAN).is_some() {
            // Those in a `FROM` are tables by now.
            return Err(compilation(
                "002139",
                "02000",
                &format!("Unknown function {RESULT_SCAN}."),
            ));
        }
        Ok(())
    }
}

fn flow(done: SfResult<()>) -> ControlFlow<SfError> {
    done.map_or_else(ControlFlow::Break, ControlFlow::Continue)
}

/// Fails for two results without an alias in one `FROM`: both have the
/// function's name.
fn check_names(select: &Select) -> SfResult<()> {
    let factors = select.from.iter().flat_map(|from| {
        std::iter::once(&from.relation).chain(from.joins.iter().map(|join| &join.relation))
    });
    if factors
        .filter(|factor| matches!(scan(factor), Some((_, None))))
        .count()
        > 1
    {
        return Err(compilation(
            "002027",
            "42601",
            &format!("duplicate alias '{RESULT_SCAN}'"),
        ));
    }
    Ok(())
}

impl VisitorMut for Replace<'_> {
    type Break = SfError;

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<SfError> {
        flow(check_names(select))
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<SfError> {
        flow(self.table(factor))
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<SfError> {
        flow(self.id(expr))
    }
}

impl SqlQuery {
    /// The query with `LAST_QUERY_ID` replaced by the id, and each
    /// `TABLE(RESULT_SCAN(…))` by the table that `results` holds for it. Binds
    /// and variables are in the query already: they can be arguments.
    ///
    /// # Errors
    /// Those of [`Results::result`], and Snowflake's for an argument that is no
    /// constant of the right kind.
    pub fn with_results(mut self, results: &dyn Results) -> SfResult<Self> {
        match VisitMut::visit(self.query_mut(), &mut Replace(results)) {
            ControlFlow::Break(error) => Err(error),
            ControlFlow::Continue(()) => Ok(self),
        }
    }
}
