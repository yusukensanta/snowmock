//! Calls of functions that the user made, inside a query.
//!
//! Snowflake puts the body of a function written in SQL in place of each call of
//! it when it compiles a statement (`docs/internals/sql-functions.md`). snowmock
//! does the same on the parsed query. This module knows no catalog: it marks the
//! calls ([`mark`]), reads bodies ([`function_body`]) and puts them in
//! ([`SqlQuery::with_call_values`]). The service finds the functions, picks the
//! overload by the types of the arguments, and says what to put where.
//!
//! Two things keep the names of a body apart from those of the statement:
//!
//! - A parameter becomes a made-up name when the body is read, before anything
//!   else looks at it, so that it wins over a column of its name.
//! - Every other name in a body with a query of its own gets a suffix, and each of
//!   its tables is read through a subquery that renames the columns. So nothing in
//!   an argument can mean a column of the body, nor the other way round.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult, SfType};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Ident,
    JoinConstraint, JoinOperator, ObjectName, ObjectNamePart, OrderBy, OrderByKind, Query, Select,
    SelectItem, SetExpr, Statement, TableAlias, TableFactor, TableWithJoins, UnaryOperator, Value,
    Visit, VisitMut, Visitor, VisitorMut, WildcardAdditionalOptions, With, visit_expressions,
    visit_expressions_mut,
};

use crate::functions::{self, is_function};
use crate::names::{ObjName, canon};
use crate::query::{ColumnsOf, SqlQuery, has_new_values, parts};
use crate::{ignored, limits, query, select, stage, star, types};

/// The function that stands for a call whose argument types are asked for: the
/// first argument is the number of the call, the others are its own.
pub const PROBE: &str = "snowmock_probe";

/// The first part of the name of a marked call. The others are what [`Name`] has.
const MARKER: &str = "snowmock_call";

/// The names of parameters in a body, with their number behind.
const ARGUMENT: &str = "\u{1e}__SNOWMOCK_ARGUMENT";

/// The suffix of the names of a body, with the number of the call behind.
pub(crate) const BODY_SUFFIX: &str = "\u{1e}__SNOWMOCK_BODY";

/// The function that a marked call names.
#[derive(Debug, Clone, PartialEq)]
struct Name {
    /// As written, each part canonical.
    written: Vec<String>,
    /// How many bodies the call is in.
    depth: usize,
    /// The part of the statement it is in ([`SqlQuery::with_units`]).
    unit: usize,
    /// Database, schema and name, once they are known.
    full: Option<[String; 3]>,
    /// The argument types of the overload, once it is known.
    signature: Option<String>,
}

impl Name {
    fn encode(&self, at: sqlparser::tokenizer::Span) -> ObjectName {
        let mut marker = Ident::new(MARKER);
        marker.span = at;
        let words = [
            self.depth.to_string(),
            self.unit.to_string(),
            self.written.len().to_string(),
        ];
        let full = self.full.iter().flatten();
        let texts = words.iter().chain(&self.written).chain(full);
        let texts = texts.chain(&self.signature);
        let parts = texts.map(|text| Ident::with_quote('"', text));
        ObjectName::from(std::iter::once(marker).chain(parts).collect::<Vec<_>>())
    }

    fn decode(name: &ObjectName) -> Option<Self> {
        let all = parts(name);
        let [marker, depth, unit, count, rest @ ..] = all.as_slice() else {
            return None;
        };
        if marker != MARKER {
            return None;
        }
        let (written, rest) = rest.split_at_checked(count.parse().ok()?)?;
        let (full, signature) = match rest {
            [d, s, f] => (Some([d.clone(), s.clone(), f.clone()]), None),
            [d, s, f, signature] => (
                Some([d.clone(), s.clone(), f.clone()]),
                Some(signature.clone()),
            ),
            _ => (None, None),
        };
        Some(Self {
            written: written.to_vec(),
            depth: depth.parse().ok()?,
            unit: unit.parse().ok()?,
            full,
            signature,
        })
    }
}

fn plain(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Marks `function` if it can be one that the user made: one that Snowflake
/// doesn't have, or one that is named with its schema. An unqualified name of one
/// of Snowflake's own functions always means that one (recorded 2026-12-26). The
/// name of `function` is in lower case unless it is quoted. Returns whether it is
/// marked.
pub(crate) fn mark(function: &mut Function) -> bool {
    let ids = function.name.0.iter().map(ObjectNamePart::as_ident);
    let Some(ids) = ids.collect::<Option<Vec<_>>>() else {
        return false;
    };
    match ids.as_slice() {
        [one] if is_function(&one.value.to_ascii_lowercase()) || function.over.is_some() => {
            return false;
        }
        [_] | [_, _] | [_, _, _] => {}
        _ => return false,
    }
    let at = ids
        .first()
        .map_or_else(sqlparser::tokenizer::Span::empty, |id| id.span);
    let name = Name {
        written: ids.into_iter().map(canon).collect(),
        depth: 0,
        unit: 0,
        full: None,
        signature: None,
    };
    if let FunctionArguments::List(list) = &mut function.args {
        for arg in &mut list.args {
            if let FunctionArg::Named { name, .. } = arg {
                *name = Ident::with_quote('"', canon(name));
            }
        }
    }
    function.name = name.encode(at);
    true
}

/// Gives each call that is still marked the form it has without a function of the
/// user: one that Snowflake refuses.
pub(crate) fn unmark<T: VisitMut>(tree: &mut T) {
    let _ = visit_expressions_mut(tree, |e| {
        if let Expr::Function(function) = e
            && let Some(name) = Name::decode(&function.name)
        {
            let ident = |part: &String| {
                if plain(part) {
                    Ident::new(part.to_ascii_lowercase())
                } else {
                    Ident::with_quote('"', part)
                }
            };
            function.name = ObjectName::from(name.written.iter().map(ident).collect::<Vec<_>>());
            functions::refuse_unknown(function);
        }
        ControlFlow::<()>::Continue(())
    });
}

fn has_calls(tree: &impl sqlparser::ast::Visit) -> bool {
    visit_expressions(tree, |e| match e {
        Expr::Function(f) if Name::decode(&f.name).is_some() => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// A call of a function that Snowflake doesn't have itself.
#[derive(Debug, Clone)]
pub struct FunctionCall {
    function: Function,
    name: Name,
    /// The arguments, each with the name that it was given.
    args: Vec<(Option<String>, Expr)>,
    ready: bool,
    simple: bool,
}

impl FunctionCall {
    fn of(function: &Function) -> Option<Self> {
        let name = Name::decode(&function.name)?;
        let mut args = Vec::new();
        let mut simple = function.filter.is_none()
            && function.over.is_none()
            && function.null_treatment.is_none()
            && function.within_group.is_empty()
            && matches!(function.parameters, FunctionArguments::None);
        match &function.args {
            FunctionArguments::None | FunctionArguments::Subquery(_) => simple = false,
            FunctionArguments::List(list) => {
                simple &= list.duplicate_treatment.is_none() && list.clauses.is_empty();
                for arg in &list.args {
                    match arg {
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                            args.push((None, e.clone()));
                        }
                        FunctionArg::Named {
                            name,
                            arg: FunctionArgExpr::Expr(e),
                            ..
                        } => args.push((Some(name.value.clone()), e.clone())),
                        _ => simple = false,
                    }
                }
            }
        }
        Some(Self {
            ready: !args.iter().any(|(_, arg)| has_calls(arg)),
            function: function.clone(),
            name,
            args,
            simple,
        })
    }

    /// The name as written, each part canonical.
    #[must_use]
    pub fn written(&self) -> ObjName {
        ObjName(self.name.written.clone())
    }

    /// Database, schema and name of the function, if they were given.
    #[must_use]
    pub fn full(&self) -> Option<&[String; 3]> {
        self.name.full.as_ref()
    }

    /// The argument types of the overload that was picked for the call.
    #[must_use]
    pub fn signature(&self) -> Option<&str> {
        self.name.signature.as_deref()
    }

    /// How many bodies the call is in.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.name.depth
    }

    /// The part of the statement that the call is in: the types in it depend on the
    /// calls in parts with lower numbers only.
    #[must_use]
    pub fn unit(&self) -> usize {
        self.name.unit
    }

    /// Whether `other` is the same call, also in another part of the statement.
    #[must_use]
    pub fn is_like(&self, other: &Self) -> bool {
        let same = Name {
            unit: other.name.unit,
            ..self.name.clone()
        };
        same == other.name && self.function.args == other.function.args
    }

    /// Whether an argument has a name in it, which can be a column.
    fn has_names(&self) -> bool {
        self.args.iter().any(|(_, arg)| {
            visit_expressions(arg, |e| match e {
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            })
            .is_break()
        })
    }

    /// Whether no argument has a call of such a function, so that the types of the
    /// arguments can be told.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Whether the call is only a name and its arguments: no `DISTINCT`, `*` or
    /// `FILTER`.
    #[must_use]
    pub fn is_simple(&self) -> bool {
        self.simple
    }

    /// The name that each argument was given.
    #[must_use]
    pub fn argument_names(&self) -> Vec<Option<&str>> {
        self.args.iter().map(|(name, _)| name.as_deref()).collect()
    }

    /// The arguments as text, for an error.
    #[must_use]
    pub fn argument_texts(&self) -> String {
        let texts = self
            .args
            .iter()
            .map(|(_, e)| e.to_string().replace('"', ""));
        texts.collect::<Vec<_>>().join(", ")
    }

    /// `error line 1 at position 7`, where the call is.
    #[must_use]
    pub fn place(&self) -> String {
        let at = self.function.name.0.first().and_then(|p| p.as_ident());
        let at = at.map_or((0, 0), |id| (id.span.start.line, id.span.start.column));
        format!("error line {} at position {}", at.0, at.1.saturating_sub(1))
    }

    /// The call of [`PROBE`] with the arguments, as number `number`.
    #[must_use]
    pub fn probe(&self, number: usize) -> CallValue {
        let id = Expr::value(Value::SingleQuotedString(number.to_string()));
        let args = self.args.iter().map(|(_, e)| e.clone());
        CallValue(query::call(
            PROBE,
            std::iter::once(id).chain(args).collect(),
        ))
    }

    /// The call with an argument for every parameter, in order, of the overload
    /// `signature`.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for a default that is a query.
    pub fn filled(&self, signature: &str, all: &[Filling<'_>]) -> SfResult<CallValue> {
        let args = all.iter().map(|filling| match filling {
            Filling::Given(at) => {
                let given = self.args.get(*at).map(|(_, e)| e.clone());
                given.ok_or_else(|| SfError::internal("a call without the argument"))
            }
            Filling::Default(body) => {
                let expr = body.expr()?;
                if reads(&expr) {
                    return Err(SfError::not_supported("a default argument with a query"));
                }
                Ok(expr)
            }
        });
        let Expr::Function(mut function) = query::call("", args.collect::<SfResult<_>>()?) else {
            return Err(SfError::internal("a call that is none"));
        };
        let at = self.function.name.0.first().and_then(|p| p.as_ident());
        function.name = Name {
            signature: Some(signature.to_string()),
            ..self.name.clone()
        }
        .encode(at.map_or_else(sqlparser::tokenizer::Span::empty, |id| id.span));
        Ok(CallValue(Expr::Function(function)))
    }

    /// `body` with the arguments of the call, each cast to the type that `casts`
    /// has for it. `columns` gives the columns of the tables of the body, which
    /// have their full names. `number` tells the names of this body from those of
    /// others in the statement.
    ///
    /// # Errors
    /// `000904` for a name of the body that is nothing; `002024` for a constant as
    /// a key of an `ORDER BY` in the body; `SNOWMOCK-0001` for an argument with a
    /// new value each time that the body reads twice, and for a body with a query
    /// that snowmock can't keep apart from the statement.
    pub fn expanded(
        &self,
        body: &FunctionBody,
        casts: &[Option<String>],
        columns: &ColumnsOf<'_>,
        number: usize,
    ) -> SfResult<CallValue> {
        let mut args = Vec::with_capacity(self.args.len());
        for (at, (_, arg)) in self.args.iter().enumerate() {
            let arg = match casts.get(at).and_then(Option::as_ref) {
                Some(ty) => cast_over(arg, ty)?,
                None => arg.clone(),
            };
            args.push(Expr::Nested(Box::new(arg)));
        }
        let mut expr = body.expr()?;
        if self.has_names() && has_distinct(&expr) {
            return Err(SfError::not_supported(format!(
                "a call of the function '{}' with columns as arguments, as its body has a DISTINCT in \
                 a subquery",
                self.written()
            )));
        }
        let mut read = vec![0_usize; args.len()];
        let _ = visit_expressions(&expr, |e| {
            if let Some(count) = argument(e).and_then(|at| read.get_mut(at)) {
                *count += 1;
            }
            ControlFlow::<()>::Continue(())
        });
        for (arg, read) in args.iter().zip(read) {
            if read > 1 && is_volatile(arg) {
                return Err(SfError::not_supported(format!(
                    "a call of the function '{}' with an argument that has a new value each time, \
                     which the function reads more than once",
                    self.written()
                )));
            }
        }
        let mut apart = Apart {
            ctes: &body.query.ctes,
            args: &args,
            columns,
            suffix: format!("{BODY_SUFFIX}{number}"),
            known: names_in(&expr, columns),
            queries: 0,
            failure: None,
        };
        let _ = VisitMut::visit(&mut expr, &mut apart);
        if let Some(failure) = apart.failure {
            return Err(failure);
        }
        // Only now, so that no name of an argument is taken for one of the body.
        let _ = visit_expressions_mut(&mut expr, |e| {
            if let Some(arg) = argument(e).and_then(|at| args.get(at)) {
                *e = arg.clone();
            }
            ControlFlow::<()>::Continue(())
        });
        Ok(CallValue(Expr::Nested(Box::new(no_ordinal(expr)?))))
    }
}

/// Whether a query in `body` is a `SELECT DISTINCT`. The engine compares the columns
/// of a condition with an outer column too, and gives rows twice.
fn has_distinct(body: &Expr) -> bool {
    struct Distinct;
    impl Visitor for Distinct {
        type Break = ();
        fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
            match select.distinct {
                Some(_) => ControlFlow::Break(()),
                None => ControlFlow::Continue(()),
            }
        }
    }
    Visit::visit(body, &mut Distinct).is_break()
}

/// A body that is a number alone as a cast to that number's type. As a key of a
/// `GROUP BY` it is a constant (recorded 2026-12-26), where the engine takes a
/// number alone for the place of an item.
fn no_ordinal(body: Expr) -> SfResult<Expr> {
    let mut inner = &body;
    while let Expr::Nested(e) = inner {
        inner = e;
    }
    match (inner, constant_type(inner)) {
        (Expr::Value(_), Some(Some(ty @ SfType::Number { .. }))) => {
            cast_over(inner, &ty.to_string())
        }
        _ => Ok(body),
    }
}

/// What a parameter of an overload gets from a call.
#[derive(Debug, Clone, Copy)]
pub enum Filling<'a> {
    /// The argument at this place of the call.
    Given(usize),
    /// The parameter's default.
    Default(&'a FunctionBody),
}

/// What is put in place of a [`FunctionCall`].
#[derive(Debug, Clone)]
pub struct CallValue(Expr);

/// The number of the parameter that `e` stands for in a body.
fn argument(e: &Expr) -> Option<usize> {
    let Expr::Identifier(id) = e else { return None };
    id.value.strip_prefix(ARGUMENT)?.parse().ok()
}

/// Whether another evaluation of `arg` can give another value.
fn is_volatile(arg: &Expr) -> bool {
    has_new_values(arg)
        || visit_expressions(arg, |e| match e {
            Expr::Function(f)
                if parts(&f.name).last().is_some_and(|name| {
                    name == crate::NEXTVAL_FUNCTION
                        || ["seq1", "seq2", "seq4", "seq8"].contains(&name.as_str())
                }) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        })
        .is_break()
}

/// Whether `expr` has a query in it.
fn reads(expr: &Expr) -> bool {
    struct Queries;
    impl Visitor for Queries {
        type Break = ();
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            ControlFlow::Break(())
        }
    }
    Visit::visit(expr, &mut Queries).is_break()
}

/// `CAST(<value> AS <ty>)` for the engine; `value` is that already.
fn cast_over(value: &Expr, ty: &str) -> SfResult<Expr> {
    let name = format!("{ARGUMENT}0");
    let mut cast = query::engine_expr_of(limits::parse_expr(&format!("CAST(\"{name}\" AS {ty})"))?);
    let _ = visit_expressions_mut(&mut cast.0, |e| {
        if argument(e).is_some() {
            *e = value.clone();
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    Ok(cast.0)
}

/// The body of a function written in SQL, or a default of one of its parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionBody {
    /// `SELECT (<body>)`: a query, so that whatever a query needs to be done to
    /// it (full names, views, session variables) can be done to the body.
    pub query: SqlQuery,
}

impl FunctionBody {
    fn expr(&self) -> SfResult<Expr> {
        let one = match self.query.query.body.as_ref() {
            SetExpr::Select(select) => match select.projection.as_slice() {
                [SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. }] => {
                    Some(e.clone())
                }
                _ => None,
            },
            _ => None,
        };
        one.ok_or_else(|| SfError::internal("a function's body that is no expression"))
    }

    /// Whether the body is `NULL`, which has any type.
    #[must_use]
    pub fn is_null(&self) -> bool {
        let mut expr = self.expr().ok();
        while let Some(Expr::Nested(inner)) = expr {
            expr = Some(*inner);
        }
        matches!(expr, Some(Expr::Value(v)) if v.value == Value::Null)
    }

    /// How many columns the query has that is the body, if that can be told.
    #[must_use]
    pub fn columns(&self) -> Option<usize> {
        let Ok(Expr::Subquery(query)) = self.expr() else {
            return None;
        };
        query::known_columns(&query.body).map(|columns| columns.len())
    }

    /// Fails for a name outside a query: nothing there can have one.
    ///
    /// # Errors
    /// `000904`.
    pub fn check_names(&self) -> SfResult<()> {
        let mut names = Apart {
            ctes: &self.query.ctes,
            args: &[],
            columns: &|_| Some(Vec::new()),
            suffix: String::new(),
            known: BTreeSet::new(),
            queries: 0,
            failure: None,
        };
        let mut expr = self.expr()?;
        if reads(&expr) {
            return Ok(());
        }
        let _ = VisitMut::visit(&mut expr, &mut names);
        names.failure.map_or(Ok(()), Err)
    }

    /// Whether the body, or the default, has a query in it.
    #[must_use]
    pub fn reads(&self) -> bool {
        self.expr().is_ok_and(|e| reads(&e))
    }
}

/// Whether `text`, the body of a function, is a block of Snowflake Scripting, which
/// Snowflake takes too (recorded 2026-12-26).
#[must_use]
pub fn is_script(text: &str) -> bool {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let dialect = sqlparser::dialect::SnowflakeDialect {};
    let Ok(tokens) = Tokenizer::new(&dialect, text).tokenize() else {
        return false;
    };
    let first = tokens.iter().find(|t| !matches!(t, Token::Whitespace(_)));
    matches!(first, Some(Token::Word(word)) if word.quote_style.is_none()
        && ["BEGIN", "DECLARE"].contains(&word.value.to_ascii_uppercase().as_str()))
}

fn wrong_body(detail: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error: {detail}"),
    )
}

/// Makes the body `SELECT <expression>`, without a table, the expression alone: the
/// engine can't plan such a query with columns of the statement around it. An
/// aggregate or window function in it is one of that query, and a function of the
/// user can have one.
fn without_select(query: &mut Query) {
    let SetExpr::Select(outer) = query.body.as_mut() else {
        return;
    };
    let [SelectItem::UnnamedExpr(body)] = outer.projection.as_mut_slice() else {
        return;
    };
    let Expr::Subquery(inner) = body else { return };
    let SetExpr::Select(select) = inner.body.as_ref() else {
        return;
    };
    let [SelectItem::UnnamedExpr(item) | SelectItem::ExprWithAlias { expr: item, .. }] =
        select.projection.as_slice()
    else {
        return;
    };
    let alone = inner.with.is_none()
        && inner.order_by.is_none()
        && inner.limit_clause.is_none()
        && inner.fetch.is_none()
        && select::is_constant_select_shape(select)
        && matches!(&select.group_by, GroupByExpr::Expressions(e, m) if e.is_empty() && m.is_empty())
        && select.qualify.is_none()
        && select.distinct.is_none()
        && select.top.is_none();
    let by_row = visit_expressions(item, |e| match e {
        Expr::Function(f)
            if f.over.is_some()
                || crate::aliases::is_aggregate(f)
                || !matches!(f.name.0.as_slice(), [ObjectNamePart::Identifier(id)]
                    if is_function(&id.value.to_ascii_lowercase())) =>
        {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    });
    if alone && by_row.is_continue() {
        let item = item.clone();
        *body = Expr::Nested(Box::new(item));
    }
}

/// Reads `text`, the body of a function with these parameters, which are in upper
/// case: that is how a body finds them, however they were written (recorded
/// 2026-12-26). As on Snowflake the body is read in parentheses, so that a query
/// is a scalar subquery.
///
/// # Errors
/// `001003` / `42000` when `text` is no expression and no query, `002210` for a
/// bind variable, `000008` for more than one statement, `SNOWMOCK-0001` for what
/// snowmock doesn't have.
pub fn function_body(text: &str, parameters: &[String]) -> SfResult<FunctionBody> {
    if matches!(stage::source::mark(text)?, Cow::Owned(_)) {
        return Err(SfError::not_supported("a function that reads staged files"));
    }
    // A body between `$$` is no text of the statement around it.
    let written = crate::double_dot::written_out(text);
    let text = written.as_deref().unwrap_or(text);
    let sql = format!("SELECT ({text})");
    let mut statements = limits::parse(&sql)?;
    let (Some(Statement::Query(query)), true) = (statements.pop(), statements.is_empty()) else {
        return Err(wrong_body(
            "a function's body needs one expression or query",
        ));
    };
    let is_one = matches!(query.body.as_ref(), SetExpr::Select(select)
    if select.from.is_empty()
        && select.selection.is_none()
        && select.having.is_none()
        && select.qualify.is_none()
        && select.distinct.is_none()
        && matches!(&select.group_by, GroupByExpr::Expressions(e, m) if e.is_empty() && m.is_empty())
        && matches!(
            select.projection.as_slice(),
            [SelectItem::UnnamedExpr(Expr::Nested(_) | Expr::Subquery(_))]
        ))
        && query.with.is_none()
        && query.order_by.is_none()
        && query.limit_clause.is_none();
    if !is_one {
        return Err(wrong_body(
            "a function's body needs one expression or query",
        ));
    }
    ignored::check(&query)?;
    types::check_casts(&query)?;
    crate::check_functions(&query)?;
    let statement = Statement::Query(query);
    star::check(&statement)?;
    crate::cte_names::check(&statement)?;
    let Statement::Query(query) = statement else {
        return Err(SfError::internal("a query that is none"));
    };
    select::reject_sign_stacks(&query)?;
    let bound = visit_expressions(&*query, |e| match e {
        Expr::Value(v) if matches!(&v.value, Value::Placeholder(p) if !p.starts_with('$')) => {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    });
    if bound.is_break() {
        return Err(SfError::new(
            "002210",
            "0A000",
            "SQL compilation error: error line 0 at position 0\nBind variables not allowed in view and UDF definitions.",
        ));
    }
    let mut query = query;
    without_select(&mut query);
    let mut query = SqlQuery::new(*query, &sql);
    if !query.sequence_candidates().is_empty() || !query.required_sequences().is_empty() {
        return Err(SfError::not_supported("a function that reads a sequence"));
    }
    let mut parameters = Parameters {
        names: parameters,
        failure: None,
    };
    let _ = VisitMut::visit(query.query_mut(), &mut parameters);
    match parameters.failure {
        Some(failure) => Err(failure),
        None => Ok(FunctionBody { query }),
    }
}

/// The place of the argument that is the name of a date part, in the functions
/// that take one without quotes. That of `TRUNC` can be a column too.
fn date_part_at(function: &str) -> Option<usize> {
    match function {
        "dateadd" | "timeadd" | "timestampadd" | "datediff" | "timediff" | "timestampdiff"
        | "date_trunc" | "date_part" | "datetrunc" => Some(0),
        "last_day" | "trunc" | "truncate" => Some(1),
        "time_slice" => Some(2),
        _ => None,
    }
}

/// The names of date parts; any other name in such a place is a column.
const DATE_PARTS: &[&str] = &[
    "YEAR",
    "Y",
    "YY",
    "YYY",
    "YYYY",
    "YR",
    "YEARS",
    "YRS",
    "MONTH",
    "MM",
    "MON",
    "MONS",
    "MONTHS",
    "DAY",
    "D",
    "DD",
    "DAYS",
    "DAYOFMONTH",
    "DAYOFWEEK",
    "WEEKDAY",
    "DOW",
    "DW",
    "DAYOFWEEKISO",
    "WEEKDAY_ISO",
    "DOW_ISO",
    "DW_ISO",
    "DAYOFWEEK_ISO",
    "DAYOFYEAR",
    "YEARDAY",
    "DOY",
    "DY",
    "WEEK",
    "W",
    "WK",
    "WEEKOFYEAR",
    "WOY",
    "WY",
    "WEEKISO",
    "WEEK_ISO",
    "WEEKOFYEARISO",
    "WEEKOFYEAR_ISO",
    "QUARTER",
    "Q",
    "QTR",
    "QTRS",
    "QUARTERS",
    "YEAROFWEEK",
    "YEAROFWEEKISO",
    "HOUR",
    "H",
    "HH",
    "HR",
    "HOURS",
    "HRS",
    "MINUTE",
    "M",
    "MI",
    "MIN",
    "MINUTES",
    "MINS",
    "SECOND",
    "S",
    "SEC",
    "SECONDS",
    "SECS",
    "MILLISECOND",
    "MS",
    "MSEC",
    "MILLISECONDS",
    "MICROSECOND",
    "US",
    "USEC",
    "MICROSECONDS",
    "NANOSECOND",
    "NS",
    "NSEC",
    "NANOSEC",
    "NSECOND",
    "NANOSECONDS",
    "NANOSECS",
    "NSECONDS",
    "EPOCH_SECOND",
    "EPOCH",
    "EPOCH_SECONDS",
    "EPOCH_MILLISECOND",
    "EPOCH_MILLISECONDS",
    "EPOCH_MICROSECOND",
    "EPOCH_MICROSECONDS",
    "EPOCH_NANOSECOND",
    "EPOCH_NANOSECONDS",
    "TIMEZONE_HOUR",
    "TZH",
    "TIMEZONE_MINUTE",
    "TZM",
    "WEEKS",
];

/// Writes the date part that a function's argument names as a string, which the
/// function takes too. So it is no name any more. `others` tells which names are
/// something else in a `TRUNC`.
///
/// # Errors
/// `002150` for a parameter there, which Snowflake doesn't take (recorded
/// 2026-12-26).
fn quote_date_part(
    e: &mut Expr,
    parameters: &[String],
    others: &dyn Fn(&str) -> bool,
) -> SfResult<()> {
    let Expr::Function(f) = e else { return Ok(()) };
    let function = match f.name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => id.value.to_ascii_lowercase(),
        _ => return Ok(()),
    };
    if let (Some(at), FunctionArguments::List(list)) = (date_part_at(&function), &mut f.args)
        && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))) = list.args.get_mut(at)
        && let Expr::Identifier(id) = arg
    {
        let name = canon(id);
        let is_trunc = function.starts_with("trunc");
        if parameters.contains(&name) {
            if is_trunc {
                return Ok(());
            }
            return Err(SfError::new(
                "002150",
                "42601",
                format!(
                    "SQL compilation error: Date/time component [{name}] for function {} needs to \
                     be an identifier or a string literal.",
                    function.to_uppercase()
                ),
            ));
        }
        if DATE_PARTS.contains(&name.as_str()) && !(is_trunc && others(&name)) {
            *arg = Expr::value(Value::SingleQuotedString(name));
        }
    }
    Ok(())
}

/// Writes the date parts in an expression as strings.
struct DateParts<'a>(&'a [String], &'a mut Option<SfError>);

impl VisitorMut for DateParts<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<()> {
        if let Err(e) = quote_date_part(e, self.0, &|_| false) {
            *self.1 = Some(e);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// Gives the parameters in a body their made-up names.
struct Parameters<'a> {
    names: &'a [String],
    failure: Option<SfError>,
}

impl VisitorMut for Parameters<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<()> {
        // What a `TRUNC` names is told when the body is put in.
        if let Err(e) = quote_date_part(e, self.names, &|_| true) {
            self.failure = Some(e);
            return ControlFlow::Break(());
        }
        if matches!(e, Expr::Lambda(_)) {
            self.failure = Some(SfError::not_supported("a function with a lambda in it"));
            return ControlFlow::Break(());
        }
        if let Expr::Identifier(id) = e
            && let Some(at) = self.names.iter().position(|name| *name == id.value)
        {
            *id = Ident::with_quote('"', format!("{ARGUMENT}{at}"));
        }
        ControlFlow::Continue(())
    }
}

/// Keeps the names of a body apart from those of the statement it is put in.
struct Apart<'a> {
    ctes: &'a BTreeSet<String>,
    args: &'a [Expr],
    columns: &'a ColumnsOf<'a>,
    suffix: String,
    /// The names that columns of the body's tables and queries have.
    known: BTreeSet<String>,
    /// The queries around the current place.
    queries: usize,
    failure: Option<SfError>,
}

impl Apart<'_> {
    fn name(&self, name: &str) -> String {
        // A repeated name has its number behind it (`column_name`).
        match name.split_once('\u{1f}') {
            Some((name, count)) => format!("{name}{}\u{1f}{count}", self.suffix),
            None => format!("{name}{}", self.suffix),
        }
    }

    fn rename(&self, id: &mut Ident) {
        // The place stays: it says that a user wrote the name.
        id.value = self.name(&id.value);
        id.quote_style = Some('"');
    }

    fn rename_alias(&self, alias: &mut TableAlias) {
        self.rename(&mut alias.name);
        for column in &mut alias.columns {
            self.rename(&mut column.name);
        }
    }

    fn refuse(&mut self, what: &str) -> ControlFlow<()> {
        self.failure = Some(SfError::not_supported(format!(
            "a call of a function whose body has a query with {what}"
        )));
        ControlFlow::Break(())
    }

    /// The names in the `USING` of joins, which a visitor doesn't get to see.
    fn joins(&mut self, tables: &mut TableWithJoins) -> ControlFlow<()> {
        for join in &mut tables.joins {
            let (JoinOperator::Join(constraint)
            | JoinOperator::Inner(constraint)
            | JoinOperator::Left(constraint)
            | JoinOperator::LeftOuter(constraint)
            | JoinOperator::Right(constraint)
            | JoinOperator::RightOuter(constraint)
            | JoinOperator::FullOuter(constraint)
            | JoinOperator::CrossJoin(constraint)) = &mut join.join_operator
            else {
                return self.refuse("such a join");
            };
            match constraint {
                JoinConstraint::Using(names) => {
                    for part in names.iter_mut().flat_map(|name| &mut name.0) {
                        if let ObjectNamePart::Identifier(id) = part {
                            self.rename(id);
                        }
                    }
                }
                JoinConstraint::UsingAlias(..) => return self.refuse("such a join"),
                _ => {}
            }
        }
        ControlFlow::Continue(())
    }

    /// Whether `key` is an argument without a column in it.
    fn constant_key(&self, key: &Expr) -> Option<&Expr> {
        let mut key = key;
        while let Expr::Nested(inner) = key {
            key = inner;
        }
        let arg = self.args.get(argument(key)?)?;
        let has_names = visit_expressions(arg, |e| match e {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        });
        (!has_names.is_break()).then_some(arg)
    }
}

impl VisitorMut for Apart<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.queries += 1;
        for cte in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
            self.rename_alias(&mut cte.alias);
        }
        if let Some(order_by) = &query.order_by
            && let OrderByKind::Expressions(keys) = &order_by.kind
        {
            // A number there is the place of an item.
            let items = query::known_columns(&query.body).map(|items| items.len());
            for key in keys {
                let Some(mut constant) = self.constant_key(&key.expr) else {
                    continue;
                };
                while let Expr::Nested(inner) = constant {
                    constant = inner;
                }
                let place = constant.to_string().parse::<usize>().ok();
                let outside = |items| place.is_some_and(|place| place == 0 || place > items);
                self.failure = Some(if items.is_some_and(outside) {
                    SfError::new(
                        "002024",
                        "42601",
                        format!(
                            "SQL compilation error:\n[{constant}] is not a valid order by expression"
                        ),
                    )
                } else {
                    SfError::not_supported(
                        "a function whose body has a constant argument as a key of an ORDER BY",
                    )
                });
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        if !select.named_window.is_empty() {
            return self.refuse("a WINDOW clause");
        }
        for item in &mut select.projection {
            match item {
                SelectItem::ExprWithAlias { alias, .. } => self.rename(alias),
                SelectItem::UnnamedExpr(_) => {}
                SelectItem::Wildcard(options)
                    if *options == WildcardAdditionalOptions::default() => {}
                _ => return self.refuse("such a wildcard"),
            }
        }
        for from in &mut select.from {
            self.joins(from)?;
        }
        ControlFlow::Continue(())
    }

    // After what is in the factor: the subquery that is put in has its names.
    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Derived { alias, sample, .. } => {
                if sample.is_some() {
                    return self.refuse("SAMPLE");
                }
                if let Some(alias) = alias {
                    self.rename_alias(alias);
                }
            }
            TableFactor::NestedJoin {
                alias,
                table_with_joins,
            } => {
                if let Some(alias) = alias {
                    self.rename_alias(alias);
                }
                return self.joins(table_with_joins);
            }
            TableFactor::Table {
                name,
                alias,
                args: None,
                with_hints,
                version: None,
                with_ordinality: false,
                partitions,
                json_path: None,
                sample: None,
                index_directives,
                inheritance: None,
            } if with_hints.is_empty() && partitions.is_empty() && index_directives.is_empty() => {
                if let Some(alias) = alias.as_mut() {
                    self.rename_alias(alias);
                }
                let full = parts(name);
                if let [one] = full.as_slice()
                    && self.ctes.contains(one)
                {
                    *name = ObjectName::from(vec![Ident::with_quote('"', self.name(one))]);
                    return ControlFlow::Continue(());
                }
                let Some(columns) = (self.columns)(&full) else {
                    return self.refuse(&format!("the table '{}'", full.join(".")));
                };
                let quoted = |name: &str| Ident::with_quote('"', name).to_string();
                let items = columns
                    .iter()
                    .map(|c| format!("{} AS {}", quoted(c), quoted(&self.name(c))));
                let table: Vec<String> = full.iter().map(|part| quoted(part)).collect();
                let sql = format!(
                    "SELECT {} FROM {}",
                    items.collect::<Vec<_>>().join(", "),
                    table.join(".")
                );
                let mut statements = match limits::parse(&sql) {
                    Ok(statements) => statements,
                    Err(e) => {
                        self.failure = Some(e);
                        return ControlFlow::Break(());
                    }
                };
                let Some(Statement::Query(subquery)) = statements.pop() else {
                    return self.refuse("such a table");
                };
                let last = full.last().map_or("", String::as_str);
                *factor = TableFactor::Derived {
                    lateral: false,
                    subquery,
                    alias: Some(alias.take().unwrap_or_else(|| TableAlias {
                        explicit: true,
                        name: Ident::with_quote('"', self.name(last)),
                        columns: Vec::new(),
                        at: None,
                    })),
                    sample: None,
                };
            }
            _ => return self.refuse("a table function, SAMPLE or AT"),
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<()> {
        // Without parameters it can't fail.
        let _ = quote_date_part(e, &[], &|name| self.known.contains(name));
        match e {
            Expr::Identifier(_) if argument(e).is_some() => {}
            Expr::Identifier(id) => {
                if self.queries == 0 {
                    self.failure = Some(invalid_identifier(&id.value));
                    return ControlFlow::Break(());
                }
                self.rename(id);
            }
            Expr::CompoundIdentifier(ids) => {
                if self.queries == 0 {
                    let written: Vec<_> = ids.iter().map(|id| id.value.as_str()).collect();
                    self.failure = Some(invalid_identifier(&written.join(".")));
                    return ControlFlow::Break(());
                }
                // Each table is a subquery with a name of one part now.
                let from = ids.len().saturating_sub(2);
                ids.drain(..from);
                for id in ids {
                    self.rename(id);
                }
            }
            Expr::Function(f) => {
                let counts = parts(&f.name).last().is_some_and(|name| name == "count");
                if let FunctionArguments::List(list) = &f.args
                    && list.args.iter().any(|arg| {
                        matches!(
                            arg,
                            FunctionArg::Unnamed(
                                FunctionArgExpr::QualifiedWildcard(_)
                                    | FunctionArgExpr::WildcardWithOptions(_)
                            )
                        ) || !counts
                            && matches!(arg, FunctionArg::Unnamed(FunctionArgExpr::Wildcard))
                    })
                {
                    return self.refuse("a wildcard as an argument");
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// The names of the columns that `body` can have: those of its tables, and those
/// that its queries give.
fn names_in(body: &Expr, columns: &ColumnsOf<'_>) -> BTreeSet<String> {
    struct Names<'a>(BTreeSet<String>, &'a ColumnsOf<'a>);
    impl Names<'_> {
        fn aliases(&mut self, alias: Option<&TableAlias>) {
            let columns = alias.into_iter().flat_map(|a| &a.columns);
            self.0.extend(columns.map(|c| c.name.value.clone()));
        }
    }
    impl Visitor for Names<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
                self.aliases(Some(&cte.alias));
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
            for item in &select.projection {
                if let SelectItem::ExprWithAlias { alias, .. } = item {
                    self.0.insert(alias.value.clone());
                }
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            if let TableFactor::Table { name, .. } = factor {
                self.0.extend((self.1)(&parts(name)).into_iter().flatten());
            }
            if let TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. } = factor {
                self.aliases(alias.as_ref());
            }
            ControlFlow::Continue(())
        }
    }
    let mut names = Names(BTreeSet::new(), columns);
    let _ = Visit::visit(body, &mut names);
    names.0
}

fn invalid_identifier(name: &str) -> SfError {
    let name = if name.split('.').all(plain) {
        name.to_string()
    } else {
        format!("\"{name}\"")
    };
    SfError::new(
        "000904",
        "42000",
        format!("SQL compilation error: error line 0 at position 0\ninvalid identifier '{name}'"),
    )
}

fn span_of(function: &Function) -> sqlparser::tokenizer::Span {
    let first = function.name.0.first().and_then(|part| part.as_ident());
    first.map_or_else(sqlparser::tokenizer::Span::empty, |id| id.span)
}

/// Finds the parts of a statement ([`SqlQuery::with_units`]). It looks at the
/// clauses of a query in the order in which their columns can be told, so it takes
/// the others out for that time.
struct Units {
    /// The parts around the current place.
    open: Vec<usize>,
    made: usize,
    /// The parts in the order in which they ended.
    closed: Vec<usize>,
    with: Vec<Option<With>>,
    order_by: Vec<Option<OrderBy>>,
    selects: Vec<Clauses>,
}

/// The clauses of a SELECT that are looked at before or after its list.
struct Clauses {
    from: Vec<TableWithJoins>,
    having: Option<Expr>,
    qualify: Option<Expr>,
}

impl Units {
    fn part<T: VisitMut>(&mut self, tree: &mut T) {
        self.made += 1;
        self.open.push(self.made);
        let _ = VisitMut::visit(tree, self);
        self.closed.extend(self.open.pop());
    }

    fn is_part(factor: &TableFactor) -> bool {
        matches!(
            factor,
            TableFactor::Derived { .. } | TableFactor::TableFunction { .. }
        )
    }
}

impl VisitorMut for Units {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let mut with = query.with.take();
        if let Some(with) = &mut with {
            for cte in &mut with.cte_tables {
                // The columns of a recursive one have the types of its first side.
                let first = match cte.query.body.as_mut() {
                    SetExpr::SetOperation { left, .. } if with.recursive => {
                        self.part(&mut **left);
                        let empty = SetExpr::Values(sqlparser::ast::Values {
                            explicit_row: false,
                            value_keyword: false,
                            rows: Vec::new(),
                        });
                        Some(std::mem::replace(left, Box::new(empty)))
                    }
                    _ => None,
                };
                self.part(&mut cte.query);
                if let (Some(first), SetExpr::SetOperation { left, .. }) =
                    (first, cte.query.body.as_mut())
                {
                    *left = first;
                }
            }
        }
        self.with.push(with);
        self.order_by.push(query.order_by.take());
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        // So can this, and only after both sides of a set operation.
        let mut order_by = self.order_by.pop().flatten();
        if let Some(order_by) = &mut order_by {
            self.part(order_by);
        }
        query.order_by = order_by;
        query.with = self.with.pop().flatten();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        let mut from = std::mem::take(&mut select.from);
        for table in &mut from {
            let _ = VisitMut::visit(table, self);
        }
        self.selects.push(Clauses {
            from,
            having: select.having.take(),
            qualify: select.qualify.take(),
        });
        self.made += 1;
        self.open.push(self.made);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        self.closed.extend(self.open.pop());
        // They can name what the items of the list compute.
        if let Some(mut clauses) = self.selects.pop() {
            for clause in [&mut clauses.having, &mut clauses.qualify]
                .into_iter()
                .flatten()
            {
                self.part(clause);
            }
            select.from = clauses.from;
            select.having = clauses.having;
            select.qualify = clauses.qualify;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if Self::is_part(factor) {
            self.made += 1;
            self.open.push(self.made);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if Self::is_part(factor) {
            self.closed.extend(self.open.pop());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<()> {
        if let Expr::Function(function) = e
            && let Some(mut name) = Name::decode(&function.name)
        {
            name.unit = self.open.last().copied().unwrap_or_default();
            function.name = name.encode(span_of(function));
        }
        ControlFlow::Continue(())
    }
}

impl SqlQuery {
    /// The query with the number of its part in each call. A subquery in a `FROM`, a
    /// CTE and the list of a SELECT are parts of their own, and so are `HAVING`,
    /// `QUALIFY` and `ORDER BY`, which come after the list. A part reads
    /// columns that calls in parts with lower numbers compute, and no others.
    #[must_use]
    pub fn with_units(&self) -> Self {
        let mut out = self.clone();
        let mut units = Units {
            open: vec![0],
            made: 0,
            closed: Vec::new(),
            with: Vec::new(),
            order_by: Vec::new(),
            selects: Vec::new(),
        };
        let _ = VisitMut::visit(out.query_mut(), &mut units);
        // In the order in which they ended.
        units.closed.push(0);
        let order: BTreeMap<usize, usize> = units.closed.into_iter().zip(1..).collect();
        let _ = visit_expressions_mut(out.query_mut(), |e| {
            if let Expr::Function(function) = e
                && let Some(mut name) = Name::decode(&function.name)
            {
                name.unit = order.get(&name.unit).copied().unwrap_or_default();
                function.name = name.encode(span_of(function));
            }
            ControlFlow::<()>::Continue(())
        });
        out
    }

    /// The calls of functions that Snowflake doesn't have itself, each once
    /// however often it is written.
    #[must_use]
    pub fn function_calls(&self) -> Vec<FunctionCall> {
        let mut found: Vec<FunctionCall> = Vec::new();
        let mut seen: HashSet<Function> = HashSet::new();
        let _ = visit_expressions(self.query(), |e| {
            if let Expr::Function(function) = e
                && Name::decode(&function.name).is_some()
                && !seen.contains(function)
            {
                seen.insert(function.clone());
                found.extend(FunctionCall::of(function));
            }
            ControlFlow::<()>::Continue(())
        });
        found
    }

    /// The query with the full name that `resolve` gives for each function whose
    /// name isn't known yet. The calls are in `depth` bodies.
    #[must_use]
    pub fn with_function_names(
        &self,
        resolve: &dyn Fn(&ObjName) -> Option<[String; 3]>,
        depth: usize,
    ) -> Self {
        let mut out = self.clone();
        let _ = visit_expressions_mut(out.query_mut(), |e| {
            if let Expr::Function(f) = e
                && let Some(mut name) = Name::decode(&f.name)
                && name.full.is_none()
            {
                name.full = resolve(&ObjName(name.written.clone()));
                name.depth = depth;
                let at = f.name.0.first().and_then(|p| p.as_ident());
                f.name = name.encode(at.map_or_else(sqlparser::tokenizer::Span::empty, |i| i.span));
            }
            ControlFlow::<()>::Continue(())
        });
        out
    }

    /// The query with each value in place of the call beside it. `left` is how many
    /// expressions the values may have in all, and becomes what is left of that: a
    /// body that reads its argument twice doubles it with each call around it.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` when the query gets too deep or too large.
    pub fn with_call_values(
        &self,
        values: &[(FunctionCall, CallValue)],
        left: &mut usize,
    ) -> SfResult<Self> {
        /// Puts the values in, from the outside in: what a value is made of can
        /// have such calls too.
        struct PutIn<'a> {
            values: &'a [(FunctionCall, CallValue)],
            sizes: Vec<usize>,
            left: &'a mut usize,
        }
        impl VisitorMut for PutIn<'_> {
            type Break = ();
            fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<()> {
                if let Expr::Function(function) = e
                    && let Some(at) = self
                        .values
                        .iter()
                        .position(|(c, _)| c.function == *function)
                {
                    let Some(left) = self.left.checked_sub(self.sizes[at]) else {
                        return ControlFlow::Break(());
                    };
                    *self.left = left;
                    *e = self.values[at].1.0.clone();
                }
                ControlFlow::Continue(())
            }
        }
        let size = |value: &CallValue| {
            let mut size = 0;
            let _ = visit_expressions(&value.0, |_| {
                size += 1;
                ControlFlow::<()>::Continue(())
            });
            size
        };
        let mut out = self.clone();
        let mut put_in = PutIn {
            values,
            sizes: values.iter().map(|(_, value)| size(value)).collect(),
            left,
        };
        if VisitMut::visit(out.query_mut(), &mut put_in).is_break() {
            return Err(SfError::not_supported(
                "a statement that the bodies of its functions make so large",
            ));
        }
        out.note_ctes();
        limits::check(out.query_mut())?;
        Ok(out)
    }

    /// The query with the calls that are no function of the user, as Snowflake
    /// refuses them.
    #[must_use]
    pub fn without_calls(&self) -> Cow<'_, Self> {
        if !has_calls(self.query()) {
            return Cow::Borrowed(self);
        }
        let mut out = self.clone();
        unmark(out.query_mut());
        Cow::Owned(out)
    }
}

/// The calls in `text`, the DEFAULT of a column, of functions that Snowflake
/// doesn't have itself.
///
/// # Errors
/// `001003` when the text is not an expression.
pub fn default_calls(text: &str) -> SfResult<Vec<FunctionCall>> {
    let expr = marked_default(text)?;
    let mut found = Vec::new();
    let _ = visit_expressions(&expr, |e| {
        if let Expr::Function(function) = e {
            found.extend(FunctionCall::of(function));
        }
        ControlFlow::<()>::Continue(())
    });
    Ok(found)
}

/// Whether `expr` calls a function that Snowflake doesn't have itself.
pub(crate) fn calls_others(expr: &Expr) -> bool {
    visit_expressions(expr, |e| match e {
        Expr::Function(function) if mark(&mut function.clone()) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

fn marked_default(text: &str) -> SfResult<Expr> {
    let mut expr = limits::parse_expr(text)?;
    let _ = visit_expressions_mut(&mut expr, |e| {
        if let Expr::Function(function) = e {
            mark(function);
        }
        ControlFlow::<()>::Continue(())
    });
    Ok(expr)
}

/// `text`, the DEFAULT of a column, with each of `values` in place of the call
/// beside it. Snowflake stores a DEFAULT like that (recorded 2026-12-26).
///
/// # Errors
/// `001003` when the text is not an expression.
pub fn with_default_calls(text: &str, values: &[(FunctionCall, CallValue)]) -> SfResult<String> {
    let mut expr = marked_default(text)?;
    let _ = visit_expressions_mut(&mut expr, |e| {
        if let Expr::Function(function) = e
            && let Some((_, value)) = values.iter().find(|(c, _)| c.function == *function)
        {
            *e = value.0.clone();
        }
        ControlFlow::<()>::Continue(())
    });
    while let Expr::Nested(inner) = expr {
        expr = *inner;
    }
    Ok(crate::print::sql_text(expr))
}

/// The type of a constant as Snowflake types it: `Some(None)` for NULL, `None` for
/// anything but a constant.
#[allow(clippy::option_option)] // as above
fn constant_type(expr: &Expr) -> Option<Option<SfType>> {
    match expr {
        Expr::Nested(inner) => constant_type(inner),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => constant_type(expr).filter(|ty| matches!(ty, Some(SfType::Number { .. }))),
        Expr::Value(v) => match &v.value {
            Value::Null => Some(None),
            Value::Boolean(_) => Some(Some(SfType::Boolean)),
            Value::SingleQuotedString(text) => Some(Some(SfType::Varchar {
                length: u32::try_from(text.chars().count()).ok()?,
            })),
            Value::Number(text, _) => {
                let (digits, scale) = query::canonical_number(text)?;
                let scale = u8::try_from(scale).ok()?;
                Some(Some(SfType::Number {
                    precision: u8::try_from(digits.len()).ok()?.max(scale).max(1),
                    scale,
                }))
            }
            _ => None,
        },
        _ => None,
    }
}

/// The type of `text` when it is a constant, `Some(None)` for NULL.
///
/// # Errors
/// `001003` when the text is not an expression.
#[allow(clippy::option_option)] // no constant, and one without a type
pub fn constant_type_of(text: &str) -> SfResult<Option<Option<SfType>>> {
    Ok(constant_type(&limits::parse_expr(text)?))
}

impl FunctionCall {
    /// The types of the arguments when all are constants.
    #[must_use]
    pub fn constant_types(&self) -> Option<Vec<Option<SfType>>> {
        self.args.iter().map(|(_, e)| constant_type(e)).collect()
    }

    /// The body `text` with the arguments of the call, for the DEFAULT of a
    /// column: as written, not as the engine reads it. `names` are the parameters,
    /// `slots` the arguments they get, else the default beside it; `casts` the
    /// types to cast to.
    ///
    /// # Errors
    /// `001003` for a body that is no expression; `SNOWMOCK-0001` for one with a
    /// query, a sequence or a call of another function, and for an argument with a
    /// new value each time that is read twice.
    pub fn in_default(
        &self,
        text: &str,
        names: &[String],
        slots: &[(Option<usize>, Option<&str>)],
        casts: &[Option<String>],
    ) -> SfResult<CallValue> {
        let mut args = Vec::new();
        for (at, (slot, default)) in slots.iter().enumerate() {
            let arg = match (slot, default) {
                (Some(at), _) => self.args.get(*at).map(|(_, e)| e.clone()),
                (None, Some(text)) => Some(limits::parse_expr(text)?),
                (None, None) => None,
            };
            let mut arg = arg.ok_or_else(|| SfError::internal("a call without the argument"))?;
            while let Expr::Nested(inner) = arg {
                arg = *inner;
            }
            args.push(match casts.get(at).and_then(Option::as_ref) {
                Some(ty) => {
                    limits::parse_expr(&format!("CAST({} AS {ty})", crate::print::sql_text(arg)))?
                }
                None if matches!(arg, Expr::Value(_)) => arg,
                None => Expr::Nested(Box::new(arg)),
            });
        }
        let mut body = marked_default(&format!("({text})"))?;
        if reads(&body) || has_calls(&body) || !crate::sequence::candidates(&body).is_empty() {
            return Err(SfError::not_supported(format!(
                "the function '{}' in the DEFAULT of a column, as its body has a query, a sequence \
                 or a call of another function",
                self.written()
            )));
        }
        let mut read = vec![0_usize; args.len()];
        let mut unknown = None;
        let mut failure = None;
        // Before the parameters, as an inner expression comes before the one around it.
        let _ = VisitMut::visit(&mut body, &mut DateParts(names, &mut failure));
        if let Some(failure) = failure {
            return Err(failure);
        }
        let _ = visit_expressions_mut(&mut body, |e| {
            if let Expr::Identifier(id) = e {
                let name = canon(id);
                match names
                    .iter()
                    .position(|n| *n == name)
                    .and_then(|at| Some((at, args.get(at)?)))
                {
                    Some((at, arg)) => {
                        read[at] += 1;
                        *e = arg.clone();
                    }
                    None => unknown = Some(name),
                }
            }
            ControlFlow::<()>::Continue(())
        });
        if let Some(name) = unknown {
            return Err(invalid_identifier(&name));
        }
        if args
            .iter()
            .zip(read)
            .any(|(arg, read)| read > 1 && is_volatile(arg))
        {
            return Err(SfError::not_supported(
                "a function in the DEFAULT of a column that reads an argument with a new value \
                 each time more than once",
            ));
        }
        Ok(CallValue(body))
    }
}
