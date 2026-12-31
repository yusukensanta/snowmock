//! `SYSTEM$STREAM_HAS_DATA('<stream>')` inside a query. Its value is settled
//! when the statement is compiled, also where nothing would ask for it, so the
//! service puts it into the query before the engine sees it (recorded
//! 2026-12-31).

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName,
    ObjectNamePart, Value,
};

use crate::SqlQuery;
use crate::query::string_literal;
use crate::walk::{VisitMut, visit_expressions, visit_expressions_mut};

const NAME: &str = "SYSTEM$STREAM_HAS_DATA";

/// What the calls of a view become: with the view's database and schema behind
/// the argument, where the name is looked up whatever its form.
const AT_HOME: &str = "snowmock$stream_has_data";

/// A call of the function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCheck {
    /// What it is given.
    pub argument: StreamArgument,
    /// The database and the schema of the view that has the call.
    pub home: Option<[String; 2]>,
}

/// What a call of the function is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamArgument {
    /// A string.
    Name(String),
    /// Another expression, as SQL. It can still be a constant.
    Expression(String),
}

/// `001046` for what is no stream's name. `value` is it as written.
#[must_use]
pub fn no_stream_name(value: &str) -> SfError {
    SfError::new(
        "001046",
        "22023",
        format!(
            "SQL compilation error:\nInvalid value [{value}] for function '{NAME}', parameter 1: \
             must be a valid stream name"
        ),
    )
}

/// `001015` for an argument that isn't a constant.
#[must_use]
pub fn stream_name_not_constant(found: &str) -> SfError {
    SfError::new(
        "001015",
        "22023",
        format!(
            "SQL compilation error:\nargument 1 to function {NAME} needs to be constant, found \
             '{found}'"
        ),
    )
}

fn call(expr: &Expr) -> Option<&Function> {
    let Expr::Function(f) = expr else {
        return None;
    };
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
        return None;
    };
    let named = if name.quote_style.is_some() {
        name.value == NAME || name.value == AT_HOME
    } else {
        name.value.eq_ignore_ascii_case(NAME)
    };
    named.then_some(f)
}

fn is_at_home(f: &Function) -> bool {
    matches!(f.name.0.as_slice(), [ObjectNamePart::Identifier(name)] if name.value == AT_HOME)
}

fn check(f: &Function) -> SfResult<StreamCheck> {
    let mut home = None;
    let mut args = match &f.args {
        FunctionArguments::List(list) => list.args.as_slice(),
        _ => &[],
    };
    if is_at_home(f)
        && let [argument, database, schema] = args
    {
        let text = |arg: &FunctionArg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) => match &v.value {
                Value::SingleQuotedString(text) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        };
        home = text(database).zip(text(schema)).map(|(d, s)| [d, s]);
        args = std::slice::from_ref(argument);
    }
    if f.over.is_some() {
        return Err(SfError::new(
            "002060",
            "42601",
            format!("SQL compilation error:\nInvalid function type [{NAME}] for window function."),
        ));
    }
    if let FunctionArguments::List(list) = &f.args
        && list.duplicate_treatment.is_some()
    {
        let shown: Vec<String> = args.iter().map(ToString::to_string).collect();
        return Err(SfError::new(
            "001014",
            "42601",
            format!(
                "SQL compilation error:\ninvalid use of 'distinct' for function \
                 '{NAME}(DISTINCT {})'",
                shown.join(", ")
            ),
        ));
    }
    argument(f, args).map(|argument| StreamCheck { argument, home })
}

fn argument(f: &Function, args: &[FunctionArg]) -> SfResult<StreamArgument> {
    let wrong = |code: &str, what: &str, separator: &str| {
        let start = f.name.0.first().and_then(|part| part.as_ident());
        let start = start.map_or((0, -1), |name| {
            let at = name.span.start;
            let column = i64::try_from(at.column).unwrap_or(i64::MAX);
            (at.line, column - 1)
        });
        let shown: Vec<String> = args.iter().map(ToString::to_string).collect();
        SfError::new(
            code,
            "22023",
            format!(
                "SQL compilation error: error line {} at position {}\n{what} arguments for \
                 function [{NAME}({})]{separator} expected 1, got {}",
                start.0,
                start.1,
                shown.join(", "),
                args.len()
            ),
        )
    };
    let arg = match args {
        [] => return Err(wrong("000938", "not enough", ",")),
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))] => arg,
        [other] => return Err(stream_name_not_constant(&other.to_string())),
        _ => return Err(wrong("000939", "too many", "")),
    };
    match arg {
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(name) => Ok(StreamArgument::Name(name.clone())),
            Value::Number(number, _) => Err(no_stream_name(number)),
            Value::Null => Err(stream_name_not_constant("null")),
            Value::Boolean(b) => {
                let cast = format!("CAST({b} AS VARCHAR(134217728))").to_uppercase();
                Err(stream_name_not_constant(&cast))
            }
            _ => Ok(StreamArgument::Expression(arg.to_string())),
        },
        _ => Ok(StreamArgument::Expression(arg.to_string())),
    }
}

impl SqlQuery {
    /// The calls of the function in the query, each once.
    ///
    /// # Errors
    /// `000938` and `000939` for another number of arguments than one,
    /// `001046` for a number, `001015` for `NULL` and a boolean, `001014` with
    /// `DISTINCT` and `002060` with `OVER`.
    pub fn stream_checks(&self) -> SfResult<Vec<StreamCheck>> {
        let mut found: Vec<StreamCheck> = Vec::new();
        let failed = visit_expressions(&*self.query, |e| {
            let Some(f) = call(e) else {
                return ControlFlow::Continue(());
            };
            match check(f) {
                Ok(check) if found.contains(&check) => {}
                Ok(check) => found.push(check),
                Err(error) => return ControlFlow::Break(error),
            }
            ControlFlow::Continue(())
        });
        failed.break_value().map_or(Ok(found), Err)
    }

    /// The query with each call replaced by its answer.
    #[must_use]
    pub fn with_stream_checks(&self, answers: &[(StreamCheck, bool)]) -> Self {
        let mut out = self.clone();
        answer(&mut *out.query, answers);
        out
    }

    /// The query with `FALSE` for each call that is given `NULL`: what it is
    /// for a describe request that has no value for a bind.
    #[must_use]
    pub fn without_null_stream_checks(mut self) -> Self {
        let _ = visit_expressions_mut(&mut *self.query, |e| {
            let of_null = call(e).is_some_and(|f| {
                matches!(&f.args, FunctionArguments::List(list) if matches!(
                    list.args.as_slice(),
                    [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v)))]
                        if v.value == Value::Null
                ))
            });
            if of_null {
                *e = Expr::value(Value::Boolean(false));
            }
            ControlFlow::<()>::Continue(())
        });
        self
    }

    /// The query of a view, whose calls look their names up in the view's
    /// database and schema. Those of the views in it have theirs already.
    #[must_use]
    pub fn with_stream_checks_at(mut self, home: [&str; 2]) -> Self {
        let _ = visit_expressions_mut(&mut *self.query, |e| {
            let is_open = call(e).is_some_and(|f| !is_at_home(f) && check(f).is_ok());
            if is_open
                && let Expr::Function(f) = e
                && let FunctionArguments::List(list) = &mut f.args
            {
                f.name = ObjectName::from(vec![Ident::with_quote('"', AT_HOME)]);
                list.args.extend(home.map(|part| {
                    let part = Expr::value(string_literal(part.to_string()));
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(part))
                }));
            }
            ControlFlow::<()>::Continue(())
        });
        self
    }
}

fn answer<T: VisitMut>(tree: &mut T, answers: &[(StreamCheck, bool)]) {
    let _ = visit_expressions_mut(tree, |e| {
        let asked = call(e).and_then(|f| check(f).ok());
        let answer = asked.and_then(|asked| answers.iter().find(|(of, _)| *of == asked));
        if let Some((_, answer)) = answer {
            *e = Expr::value(Value::Boolean(*answer));
        }
        ControlFlow::<()>::Continue(())
    });
}

/// [`SqlQuery::stream_checks`] of a column's DEFAULT, as the catalog keeps it.
///
/// # Errors
/// As there, and for a text that doesn't parse.
pub fn default_stream_checks(text: &str) -> SfResult<Vec<StreamCheck>> {
    let expr = crate::session_functions::default_expr(text)?;
    let mut found = Vec::new();
    let failed = visit_expressions(&expr, |e| match call(e).map(check) {
        Some(Ok(check)) => {
            found.push(check);
            ControlFlow::Continue(())
        }
        Some(Err(error)) => ControlFlow::Break(error),
        None => ControlFlow::Continue(()),
    });
    failed.break_value().map_or(Ok(found), Err)
}

/// A column's DEFAULT with the answers in it.
///
/// # Errors
/// For a text that doesn't parse.
pub fn default_with_stream_checks(text: &str, answers: &[(StreamCheck, bool)]) -> SfResult<String> {
    let mut expr = crate::session_functions::default_expr(text)?;
    answer(&mut expr, answers);
    Ok(crate::print::sql_text(expr))
}
