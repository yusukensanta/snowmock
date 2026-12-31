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

use crate::literals::Tokenizer;
use crate::walk::{Visit, VisitMut, visit_expressions, visit_expressions_mut};
use snowmock_core::{SfError, SfResult, SfType};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Ident,
    JoinConstraint, JoinOperator, LambdaFunction, ObjectName, ObjectNamePart, OneOrManyWithParens,
    OrderBy, OrderByKind, Query, Select, SelectItem, SetExpr, Statement, TableAlias,
    TableAliasColumnDef, TableFactor, TableWithJoins, UnaryOperator, Value, Visitor, VisitorMut,
    WildcardAdditionalOptions, With,
};
use sqlparser::tokenizer::Token;

use crate::functions::{self, is_function};
use crate::names::{ObjName, canon};
use crate::query::{ColumnsOf, SqlQuery, has_new_values, parts};
use crate::{ignored, limits, query, select, stage, star, types};

/// The function that stands for a call whose argument types are asked for: the
/// first argument is the number of the call, the others are its own.
pub const PROBE: &str = "snowmock_probe";

/// The first part of the name of a marked call. The others are what [`Name`] has.
const MARKER: &str = "snowmock_call";

/// The same for the call of a table function, `TABLE(f(…))` or `LATERAL f(…)`.
const TABLE_MARKER: &str = "snowmock_table_call";

/// The names of parameters in a body, with their number behind.
const ARGUMENT: &str = "\u{1e}__SNOWMOCK_ARGUMENT";

/// The suffix of the names of a body, with the number of the call behind.
pub(crate) const BODY_SUFFIX: &str = "\u{1e}__SNOWMOCK_BODY";

/// The function that a marked call names.
#[derive(Debug, Clone, PartialEq)]
struct Name {
    /// Whether it is a table function.
    is_table: bool,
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
    /// What a body's `columns` are asked for the columns of a table function.
    fn table_key(&self) -> Vec<String> {
        let full = self.full.iter().flatten().cloned();
        std::iter::once(TABLE_FUNCTION.to_string())
            .chain(full)
            .collect()
    }

    fn encode(&self, at: sqlparser::tokenizer::Span) -> ObjectName {
        let mut marker = Ident::new(if self.is_table { TABLE_MARKER } else { MARKER });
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
        let is_table = marker == TABLE_MARKER;
        if marker != MARKER && !is_table {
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
            is_table,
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
    mark_as(function, false)
}

/// Whether `function` is marked already.
pub(crate) fn is_marked(function: &Function) -> bool {
    Name::decode(&function.name).is_some()
}

/// Marks the call of `factor`, `TABLE(f(…))` or `LATERAL f(…)`, if it can be a
/// table function that the user made. Both become the first form.
pub(crate) fn mark_table(factor: &mut TableFactor) {
    let mut function = match factor {
        TableFactor::TableFunction {
            expr: Expr::Function(function),
            ..
        } => function.clone(),
        TableFactor::Function {
            lateral: true,
            name,
            args,
            with_ordinality: false,
            ..
        } => {
            let Expr::Function(mut function) = query::call("", Vec::new()) else {
                return;
            };
            function.name = name.clone();
            if let FunctionArguments::List(list) = &mut function.args {
                list.args.clone_from(args);
            }
            function
        }
        _ => return,
    };
    if !mark_as(&mut function, true) {
        return;
    }
    let (TableFactor::TableFunction { alias, .. } | TableFactor::Function { alias, .. }) = factor
    else {
        return;
    };
    *factor = TableFactor::TableFunction {
        expr: Expr::Function(function),
        alias: alias.take(),
    };
}

/// `t JOIN TABLE(f(…))` without a condition as the `CROSS JOIN` that it is.
pub(crate) fn joins(tables: &mut TableWithJoins) {
    for join in &mut tables.joins {
        let called = match &join.relation {
            TableFactor::TableFunction {
                expr: Expr::Function(function),
                ..
            } => mark_as(&mut function.clone(), true),
            TableFactor::Function {
                lateral: true,
                name,
                ..
            } => !matches!(parts(name).as_slice(), [one] if is_function(&one.to_ascii_lowercase())),
            _ => false,
        };
        if called
            && matches!(
                &join.join_operator,
                JoinOperator::Join(JoinConstraint::None)
                    | JoinOperator::Inner(JoinConstraint::None)
            )
        {
            join.join_operator = JoinOperator::CrossJoin(JoinConstraint::None);
        }
    }
}

fn mark_as(function: &mut Function, is_table: bool) -> bool {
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
        is_table,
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

fn has_calls(tree: &impl crate::walk::Visit) -> bool {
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
    /// The call of a procedure whose arguments have these names.
    ///
    /// # Errors
    /// None that a caller could see.
    pub fn of_procedure(name: &ObjName, names: &[Option<String>]) -> SfResult<Self> {
        let Expr::Function(function) = limits::parse_expr("F()")? else {
            return Err(SfError::internal("a call that is none"));
        };
        let null = limits::parse_expr("NULL")?;
        Ok(Self {
            function,
            name: Name {
                is_table: false,
                written: name.0.clone(),
                depth: 0,
                unit: 0,
                full: None,
                signature: None,
            },
            args: names.iter().map(|n| (n.clone(), null.clone())).collect(),
            ready: true,
            simple: true,
        })
    }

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

    /// Whether the call is one of a table function in a `FROM`.
    #[must_use]
    pub fn is_table(&self) -> bool {
        self.name.is_table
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
    /// Whether an argument has a column by its place, `$1` or `t.$1`, which is one
    /// of the statement around the function.
    pub(crate) fn has_places(&self) -> bool {
        self.args.iter().any(|(_, arg)| has_place(arg))
    }

    /// Whether the body reads, in a query with a `FROM` of its own, a parameter
    /// whose argument has a `$n` that is still no column of the statement, and
    /// that `FROM` may have an n-th column, which the engine would take (#1476).
    /// `columns` gives those of the body's tables, which have their full names.
    fn takes_a_place(&self, body: &Expr, columns: &ColumnsOf<'_>) -> bool {
        struct Takes<'a> {
            call: &'a FunctionCall,
            columns: &'a ColumnsOf<'a>,
            /// For each query around: the most columns that a `FROM` on the way
            /// to it has, `0` for none and [`usize::MAX`] where that isn't told.
            from: Vec<usize>,
        }
        impl Visitor for Takes<'_> {
            type Break = ();
            fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
                let around = self.from.last().copied().unwrap_or(0);
                self.from
                    .push(around.max(columns_read(&query.body, self.columns)));
                ControlFlow::Continue(())
            }
            fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
                self.from.pop();
                ControlFlow::Continue(())
            }
            fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
                let arg = argument(expr).and_then(|at| self.call.args.get(at));
                let most = self.from.last().copied().unwrap_or(0);
                if arg.is_some_and(|(_, a)| first_place(a).is_some_and(|n| n <= most)) {
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            }
        }
        let mut takes = Takes {
            call: self,
            columns,
            from: Vec::new(),
        };
        Visit::visit(body, &mut takes).is_break()
    }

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
        CallValue::Expr(Box::new(self.probe_call(number)))
    }

    fn probe_call(&self, number: usize) -> Expr {
        let id = Expr::value(Value::SingleQuotedString(number.to_string()));
        let args = self.args.iter().map(|(_, e)| e.clone());
        query::call(PROBE, std::iter::once(id).chain(args).collect())
    }

    /// The same for a table function: a subquery with these columns, each a name
    /// and a type, that has the call of [`PROBE`] as its condition.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for a type that snowmock doesn't have.
    pub fn table_probe(&self, number: usize, columns: &[(String, String)]) -> SfResult<CallValue> {
        let null = Expr::value(Value::Null);
        let items = columns
            .iter()
            .map(|(name, ty)| Ok((name.clone(), cast_over(&null, ty)?)))
            .collect::<SfResult<_>>()?;
        let mut query = select_of(items)?;
        if let SetExpr::Select(select) = query.body.as_mut() {
            let mut probe = self.probe_call(number);
            unwritten(&mut probe);
            select.selection = Some(Expr::IsNotNull(Box::new(probe)));
        }
        Ok(CallValue::Table {
            query: Box::new(query),
            lateral: self.is_correlated(),
        })
    }

    /// Whether an argument has a name outside a query of its own, which can only be
    /// one of the relations before the call. The part of a date is none.
    fn is_correlated(&self) -> bool {
        struct Outside(usize);
        impl Visitor for Outside {
            type Break = ();
            fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
                self.0 += 1;
                ControlFlow::Continue(())
            }
            fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
                self.0 -= 1;
                ControlFlow::Continue(())
            }
            fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<()> {
                match e {
                    Expr::Identifier(_) | Expr::CompoundIdentifier(_) if self.0 == 0 => {
                        ControlFlow::Break(())
                    }
                    _ => ControlFlow::Continue(()),
                }
            }
        }
        self.args.iter().any(|(_, arg)| {
            let mut arg = arg.clone();
            let _ = VisitMut::visit(&mut arg, &mut DateParts(&[], &mut None));
            Visit::visit(&arg, &mut Outside(0)).is_break()
        })
    }

    /// `body`, a query, in place of the call of a table function. It has the
    /// `columns` of the function, each a name and a type, whose values are cast to
    /// that type; without them it stays as it is, to see what types it has. The
    /// rest is as for [`Self::expanded`].
    ///
    /// # Errors
    /// Those of [`Self::expanded`].
    pub fn expanded_table(
        &self,
        body: &FunctionBody,
        columns: Option<&[(String, String)]>,
        tables: &ColumnsOf<'_>,
        number: usize,
    ) -> SfResult<CallValue> {
        let mut call = self.clone();
        for (_, arg) in &mut call.args {
            unwritten(arg);
        }
        let CallValue::Expr(expr) = call.expanded(body, &[], tables, number)? else {
            return Err(SfError::internal("a body that is a table"));
        };
        let mut expr = *expr;
        while let Expr::Nested(inner) = expr {
            expr = *inner;
        }
        let Expr::Subquery(subquery) = expr else {
            return Err(SfError::internal("a table function without a query"));
        };
        let lateral = self.is_correlated();
        let Some(columns) = columns else {
            return Ok(CallValue::Table {
                query: subquery,
                lateral,
            });
        };
        let mut subquery = subquery;
        if cast_in_place(&mut subquery, columns, lateral)? {
            return Ok(CallValue::Table {
                query: subquery,
                lateral,
            });
        }
        // The engine can't tell the columns of the relations before it any more.
        if lateral {
            return Err(SfError::not_supported(format!(
                "the table function '{}' with columns of other tables as arguments, as its body is \
                 more than a SELECT with a WHERE",
                self.written()
            )));
        }
        let inner = |at: usize| format!("COLUMN{at}{BODY_SUFFIX}{number}");
        let quoted = |name: &str| Ident::with_quote('"', name);
        let items = columns
            .iter()
            .enumerate()
            .map(|(at, (name, ty))| {
                let column = Expr::Identifier(quoted(&inner(at)));
                Ok((name.clone(), cast_over(&column, ty)?))
            })
            .collect::<SfResult<_>>()?;
        let mut query = select_of(items)?;
        if let SetExpr::Select(select) = query.body.as_mut() {
            select.from = vec![TableWithJoins {
                relation: TableFactor::Derived {
                    lateral: false,
                    subquery,
                    alias: Some(TableAlias {
                        explicit: true,
                        name: quoted(&format!("BODY{BODY_SUFFIX}{number}")),
                        columns: (0..columns.len())
                            .map(|at| TableAliasColumnDef {
                                name: quoted(&inner(at)),
                                data_type: None,
                            })
                            .collect(),
                        at: None,
                    }),
                    sample: None,
                },
                joins: Vec::new(),
            }];
        }
        Ok(CallValue::Table {
            query: Box::new(query),
            lateral,
        })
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
        Ok(CallValue::Expr(Box::new(Expr::Function(function))))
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
        // A column of the statement can be taken for one of the body, which
        // names them by place or otherwise (#743).
        if self.has_names() && body.query.places {
            return Err(SfError::not_supported(format!(
                "a call of the function '{}' with a name in its arguments, as its body names a \
                 column by its place",
                self.written()
            )));
        }
        if self.takes_a_place(&expr, columns) {
            return Err(place_taken(&expr));
        }
        let mut read = vec![0_usize; args.len()];
        let _ = visit_expressions(&expr, |e| {
            if let Some(count) = argument(e).and_then(|at| read.get_mut(at)) {
                *count += 1;
            }
            ControlFlow::<()>::Continue(())
        });
        // A lambda reads it once for each element, which Snowflake refuses.
        let _ = visit_expressions(&expr, |e| {
            if let Expr::Lambda(lambda) = e {
                let _ = visit_expressions(&*lambda.body, |e| {
                    if let Some(count) = argument(e).and_then(|at| read.get_mut(at)) {
                        *count += 1;
                    }
                    ControlFlow::<()>::Continue(())
                });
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
        Ok(CallValue::Expr(Box::new(Expr::Nested(Box::new(
            no_ordinal(expr)?,
        )))))
    }
}

/// Whether `expr` has a column by its place, `$1` or `t.$1`.
fn has_place(expr: &Expr) -> bool {
    first_place(expr).is_some()
}

/// The lowest n of the `$n` in `expr`.
fn first_place(expr: &Expr) -> Option<usize> {
    let mut first: Option<usize> = None;
    let _ = visit_expressions(expr, |e| {
        let place = |id: &sqlparser::ast::Ident| crate::staged::number(&id.value);
        let found = match e {
            Expr::Value(v) => match &v.value {
                Value::Placeholder(p) => crate::staged::number(p),
                _ => None,
            },
            Expr::Identifier(id) => place(id),
            Expr::CompoundIdentifier(ids) => ids.last().and_then(place),
            _ => None,
        };
        if let Some(n) = found {
            first = Some(first.map_or(n, |first| first.min(n)));
        }
        ControlFlow::<()>::Continue(())
    });
    first
}

/// How many columns the `FROM`s of `body` have: `0` without one, and
/// [`usize::MAX`] where one has more than tables whose columns are told.
fn columns_read(body: &SetExpr, columns: &ColumnsOf<'_>) -> usize {
    match body {
        SetExpr::Select(select) => select
            .from
            .iter()
            .map(|from| {
                let TableFactor::Table {
                    name, args: None, ..
                } = &from.relation
                else {
                    return usize::MAX;
                };
                let listed = columns(&parts(name)).filter(|_| from.joins.is_empty());
                listed.map_or(usize::MAX, |listed| listed.len())
            })
            .fold(0, usize::saturating_add),
        SetExpr::SetOperation { left, right, .. } => {
            columns_read(left, columns).max(columns_read(right, columns))
        }
        _ => 0,
    }
}

/// The refusal of a call that [`FunctionCall::takes_a_place`], with the codes
/// that such a body gives over a table whose column the statement names.
fn place_taken(body: &Expr) -> SfError {
    let aggregates = visit_expressions(body, |e| match e {
        Expr::Function(f) if crate::aliases::is_aggregate(f) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break();
    if aggregates {
        return SfError::not_supported(
            "$n as an argument of a function whose body reads a table, beside a source whose \
             columns aren't listed",
        );
    }
    SfError::new(
        "002031",
        "42601",
        "SQL compilation error:\nUnsupported subquery type cannot be evaluated at line 0, position 0",
    )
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
pub enum CallValue {
    /// The value of the call.
    Expr(Box<Expr>),
    /// The rows of the call of a table function.
    Table {
        /// The rows.
        query: Box<Query>,
        /// Whether it reads the relations before it.
        lateral: bool,
    },
}

/// Takes the places of the names in `arg` away, so that none is taken for an item
/// of the SELECT list that it is put beside: those have the declared names of the
/// function's columns. A name with a place is one that a user wrote there.
fn unwritten(arg: &mut Expr) {
    let _ = visit_expressions_mut(arg, |e| {
        let ids = match e {
            Expr::Identifier(id) => std::slice::from_mut(id),
            Expr::CompoundIdentifier(ids) => ids.as_mut_slice(),
            _ => &mut [],
        };
        for id in ids {
            id.span = sqlparser::tokenizer::Span::empty();
        }
        ControlFlow::<()>::Continue(())
    });
}

/// Gives the items of `query` the names and types of `columns`, if it is a plain
/// SELECT that names each: no grouping, order or limit, which can mean an item.
/// Returns whether it is one.
///
/// The engine plans a query with columns of the relations before it (`lateral`) only
/// if they are in its WHERE, or if it has no table and no WHERE.
fn cast_in_place(query: &mut Query, columns: &[(String, String)], lateral: bool) -> SfResult<bool> {
    let plain = query.with.is_none()
        && query.order_by.is_none()
        && query.limit_clause.is_none()
        && query.fetch.is_none();
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Ok(false);
    };
    let grouped = |item: &SelectItem| {
        visit_expressions(item, |e| match e {
            Expr::Function(f) if f.over.is_some() || crate::aliases::is_aggregate(f) => {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        })
        .is_break()
    };
    let is_plain = plain
        && select.distinct.is_none()
        && select.top.is_none()
        && select.having.is_none()
        && select.qualify.is_none()
        && matches!(&select.group_by, GroupByExpr::Expressions(e, m) if e.is_empty() && m.is_empty())
        && select.projection.len() == columns.len()
        && !select.projection.iter().any(|item| {
            grouped(item)
                || !matches!(
                    item,
                    SelectItem::ExprWithAlias { .. } | SelectItem::UnnamedExpr(_)
                )
        });
    let without_table = select.from.is_empty();
    let condition = select.selection.as_ref();
    if !is_plain || lateral && condition.is_some_and(|e| without_table || reads(e)) {
        return Ok(false);
    }
    // An alias of the body can be read in it, so its name has to stay for that.
    let read = select.projection.iter().any(|item| {
        let SelectItem::ExprWithAlias { alias, .. } = item else {
            return false;
        };
        let reads = |e: &Expr| match e {
            Expr::Identifier(id) if id == alias => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        };
        // `x AS x` names the column itself.
        let in_items = select.projection.iter().any(|other| {
            !matches!(other, SelectItem::ExprWithAlias { expr, .. } if matches!(expr, Expr::Identifier(id) if id == alias))
                && visit_expressions(other, reads).is_break()
        });
        let in_where = select.selection.as_ref().is_some_and(|e| visit_expressions(e, reads).is_break());
        let is_own = matches!(item, SelectItem::ExprWithAlias { expr, .. } if matches!(expr, Expr::Identifier(id) if id == alias));
        (in_items || in_where) && !is_own
    });
    if read {
        return Ok(false);
    }
    for (item, (name, ty)) in select.projection.iter_mut().zip(columns) {
        let (SelectItem::ExprWithAlias { expr, .. } | SelectItem::UnnamedExpr(expr)) = item else {
            continue;
        };
        let value = cast_over(expr, ty)?;
        *item = SelectItem::ExprWithAlias {
            expr: value,
            alias: Ident::with_quote('"', name),
        };
    }
    Ok(true)
}

/// `SELECT <expression> AS <name>, …` for the engine.
fn select_of(items: Vec<(String, Expr)>) -> SfResult<Query> {
    let mut statements = limits::parse("SELECT 1")?;
    let Some(Statement::Query(mut query)) = statements.pop() else {
        return Err(SfError::internal("a query that is none"));
    };
    if let SetExpr::Select(select) = query.body.as_mut() {
        select.projection = items
            .into_iter()
            .map(|(name, expr)| SelectItem::ExprWithAlias {
                expr,
                alias: Ident::with_quote('"', name),
            })
            .collect();
    }
    Ok(*query)
}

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

    /// The body with each `$n` made the column of its own sources that it
    /// names, before anything of the calling statement is around it (#743).
    /// `columns` is as for [`SqlQuery::with_staged`], of tables that the body
    /// has by their full names.
    ///
    /// # Errors
    /// Those of [`SqlQuery::with_staged`]: `000904` for a place that no source
    /// of the body has, `002028` for one that several have.
    pub fn with_places(mut self, columns: &ColumnsOf<'_>) -> SfResult<Self> {
        if self.query.places {
            let (query, _) = self.query.with_staged(&Clone::clone, columns)?;
            self.query = query;
        }
        Ok(self)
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

    /// Whether the body is a query, as a table function needs one.
    #[must_use]
    pub fn is_query(&self) -> bool {
        let mut expr = self.expr().ok();
        while let Some(Expr::Nested(inner)) = expr {
            expr = Some(*inner);
        }
        matches!(expr, Some(Expr::Subquery(_)))
    }

    /// Which columns of the body, a query, are the constant `NULL`, as far as it
    /// names them.
    #[must_use]
    pub fn null_columns(&self) -> Vec<bool> {
        let mut expr = self.expr().ok();
        while let Some(Expr::Nested(inner)) = expr {
            expr = Some(*inner);
        }
        let Some(Expr::Subquery(query)) = expr else {
            return Vec::new();
        };
        let SetExpr::Select(select) = *query.body else {
            return Vec::new();
        };
        let is_null = |item: &SelectItem| {
            matches!(item, SelectItem::ExprWithAlias { expr: Expr::Value(v), .. }
                | SelectItem::UnnamedExpr(Expr::Value(v)) if v.value == Value::Null)
        };
        select.projection.iter().map(is_null).collect()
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
    use crate::literals::Tokenizer;
    use sqlparser::tokenizer::Token;
    let Ok(tokens) = Tokenizer::new(text).tokenize() else {
        return false;
    };
    let first = tokens.iter().find(|t| !matches!(t, Token::Whitespace(_)));
    matches!(first, Some(Token::Word(word)) if word.quote_style.is_none()
        && ["BEGIN", "DECLARE"].contains(&word.value.to_ascii_uppercase().as_str()))
}

/// The engine function that runs a [`function_of_block`].
pub const BLOCK_FUNCTION: &str = "snowmock_block_function";

/// [`BLOCK_FUNCTION`] for a block that can give another value each time, for example with
/// `RANDOM()`. Such a call must not be written twice.
pub const CHANGING_BLOCK_FUNCTION: &str = "snowmock_changing_block_function";

/// The body in SQL of a function whose own is a block: a call of [`BLOCK_FUNCTION`] with
/// `function`, which the engine hands to whatever runs it, and the parameters, each a name
/// and the type that a call casts it to.
#[must_use]
pub fn function_of_block(
    function: &str,
    returns: &str,
    parameters: &[(String, Option<String>)],
    changes: bool,
) -> String {
    let literal = |text: &str| format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"));
    let mut args = vec![literal(function), literal(returns)];
    args.extend(parameters.iter().map(|(name, ty)| {
        let name = format!("\"{}\"", name.replace('"', "\"\""));
        match ty {
            Some(ty) => format!("CAST({name} AS {ty})"),
            None => name,
        }
    }));
    let name = if changes {
        CHANGING_BLOCK_FUNCTION
    } else {
        BLOCK_FUNCTION
    };
    format!("CAST({name}({}) AS {returns})", args.join(", "))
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

/// Whether `text` reads the directory table of a stage, which the parser takes for a
/// function of a bind variable.
fn reads_directory(text: &str) -> bool {
    let Ok(tokens) = Tokenizer::new(text).tokenize() else {
        return false;
    };
    let tokens: Vec<_> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    tokens.windows(3).any(|t| {
        matches!(t[0], Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("DIRECTORY"))
            && *t[1] == Token::LParen
            && t[2].to_string().starts_with('@')
    })
}

/// Whether `text`, a body in brackets, is a query that is right by itself, such as
/// `(SELECT 1) UNION ALL (SELECT 2)`, which the parser doesn't read in the brackets
/// around a body.
#[must_use]
pub fn is_query_in_brackets(text: &str) -> bool {
    text.trim_start().starts_with('(')
        && limits::parse(text)
            .is_ok_and(|parsed| matches!(parsed.as_slice(), [Statement::Query(_)]))
}

/// Reads `text`, the body of a function with these parameters, which are in upper
/// case: that is how a body finds them, however they were written (recorded
/// 2026-12-26). As on Snowflake the body is read in parentheses, so that a query
/// is a scalar subquery; for a table function (`is_table`) it stays a query.
///
/// # Errors
/// `001003` / `42000` when `text` is no expression and no query, `002210` for a
/// bind variable, `000008` for more than one statement, `SNOWMOCK-0001` for what
/// snowmock doesn't have.
pub fn function_body(text: &str, parameters: &[String], is_table: bool) -> SfResult<FunctionBody> {
    if matches!(stage::source::mark(text)?, Cow::Owned(_)) {
        return Err(SfError::not_supported("a function that reads staged files"));
    }
    if reads_directory(text) {
        return Err(SfError::not_supported(
            "a function that reads DIRECTORY(@<stage>)",
        ));
    }
    // A body between `$$` is no text of the statement around it.
    let written = crate::double_dot::written_out(text);
    let text = written.as_deref().unwrap_or(text);
    let sql = format!("SELECT ({text})");
    // A table function's query can start with a bracket and go on behind it, which is no
    // expression in brackets of its own.
    let mut statements = match limits::parse(&sql) {
        Err(_) if is_table && is_query_in_brackets(text) => vec![in_brackets(text)?],
        parsed => parsed?,
    };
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
    if !is_table {
        without_select(&mut query);
    }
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

/// `SELECT (<text>)` for a `text` that is a query, read without the words around it.
/// Blanks stand for those in front, so that each place in the text stays.
fn in_brackets(text: &str) -> SfResult<Statement> {
    let alone = format!("{}{text}", " ".repeat("SELECT (".len()));
    let mut inner = limits::parse(&alone)?;
    if inner.len() != 1 {
        return Err(wrong_body(
            "a function's body needs one expression or query",
        ));
    }
    let inner = inner.pop();
    let outer = limits::parse("SELECT (SELECT 1)")?.pop();
    let (Some(Statement::Query(inner)), Some(Statement::Query(mut outer))) = (inner, outer) else {
        return Err(SfError::internal("a query in brackets that is none"));
    };
    let SetExpr::Select(select) = outer.body.as_mut() else {
        return Err(SfError::internal("a SELECT that is none"));
    };
    let [SelectItem::UnnamedExpr(Expr::Subquery(place))] = select.projection.as_mut_slice() else {
        return Err(SfError::internal("a SELECT without its subquery"));
    };
    *place = inner;
    Ok(Statement::Query(outer))
}

/// The parts of a name that asks a body's `columns` for those of the table function
/// that follows.
pub const TABLE_FUNCTION: &str = TABLE_MARKER;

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

/// Writes the date parts in `expr` as strings, so that no name in it is one.
pub(crate) fn date_parts_as_text(expr: &mut Expr) {
    let _ = VisitMut::visit(expr, &mut DateParts(&[], &mut None));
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
        if let Expr::Lambda(lambda) = e
            && let Err(e) = variables_apart(lambda, self.names)
        {
            self.failure = Some(e);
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

/// What the variables of a body's lambdas are renamed with.
const VARIABLE: &str = "__SNOWMOCK_LAMBDA_";

/// Gives the variables of a lambda in a body names of their own, so that no
/// argument put in the lambda, and no column of the body's tables, is one of
/// them. A variable named like a parameter keeps what reads it: Snowflake reads
/// the argument there (recorded 2026-12-28, #827).
fn variables_apart(lambda: &mut LambdaFunction, parameters: &[String]) -> SfResult<()> {
    // Before the renaming, so that a variable named like a date part, as `day`,
    // doesn't rename the part.
    let mut failure = None;
    let _ = visit_expressions_mut(&mut *lambda.body, |expr| {
        if let Err(e) = quote_date_part(expr, parameters, &|_| true) {
            failure = Some(e);
        }
        ControlFlow::<()>::Continue(())
    });
    if let Some(failure) = failure {
        return Err(failure);
    }
    let variables = match &mut lambda.params {
        OneOrManyWithParens::One(variable) => std::slice::from_mut(variable),
        OneOrManyWithParens::Many(variables) => variables.as_mut_slice(),
    };
    for variable in variables {
        let old = variable.name.value.clone();
        let new = Ident::with_quote('"', format!("{VARIABLE}{old}"));
        variable.name = new.clone();
        if parameters.contains(&old) {
            continue;
        }
        let _ = visit_expressions_mut(&mut *lambda.body, |expr| {
            if let Expr::Identifier(id) = expr
                && id.value == old
            {
                *id = new.clone();
            }
            ControlFlow::<()>::Continue(())
        });
    }
    Ok(())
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

    #[allow(clippy::too_many_lines)] // one arm for each kind of relation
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
            TableFactor::TableFunction {
                expr: Expr::Function(function),
                alias,
            } => {
                let Some(name) = Name::decode(&function.name) else {
                    return self.refuse("such a table function");
                };
                // As it is a call still, its columns are those of the function.
                let Some(columns) = (self.columns)(&name.table_key()) else {
                    return self.refuse("such a table function");
                };
                let last = name.written.last().map_or("", |name| name);
                let mut own = alias.take().unwrap_or_else(|| TableAlias {
                    explicit: true,
                    name: Ident::with_quote('"', last),
                    columns: Vec::new(),
                    at: None,
                });
                if own.columns.is_empty() {
                    own.columns = columns
                        .iter()
                        .map(|name| TableAliasColumnDef {
                            name: Ident::with_quote('"', name),
                            data_type: None,
                        })
                        .collect();
                }
                self.rename_alias(&mut own);
                *alias = Some(own);
            }
            _ => return self.refuse("such a table function, SAMPLE or AT"),
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<()> {
        // Without parameters it can't fail.
        let _ = quote_date_part(e, &[], &|name| self.known.contains(name));
        match e {
            Expr::Identifier(_) if argument(e).is_some() => {}
            // A lambda's variable is no column. Each call has its own, so that
            // one of a function around it, passed in, isn't taken for it.
            Expr::Identifier(id) if id.value.starts_with(VARIABLE) => self.rename(id),
            Expr::Lambda(lambda) => match &mut lambda.params {
                OneOrManyWithParens::One(variable) => self.rename(&mut variable.name),
                OneOrManyWithParens::Many(variables) => {
                    for variable in variables {
                        self.rename(&mut variable.name);
                    }
                }
            },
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
            if let TableFactor::TableFunction {
                expr: Expr::Function(function),
                alias,
            } = factor
                && let Some(name) = Name::decode(&function.name)
            {
                self.0
                    .extend((self.1)(&name.table_key()).into_iter().flatten());
                self.aliases(alias.as_ref());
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
                    && let Some(at) = self.at(function)?
                    && let CallValue::Expr(value) = &self.values[at].1
                {
                    *e = Expr::clone(value);
                }
                ControlFlow::Continue(())
            }

            fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
                if let TableFactor::TableFunction {
                    expr: Expr::Function(function),
                    alias,
                } = factor
                    && let Some(name) = Name::decode(&function.name)
                    && let Some((_, CallValue::Table { query, lateral })) =
                        self.values.iter().find(|(c, _)| c.function == *function)
                {
                    self.at(function)?;
                    // Without an alias the function's name is one.
                    let own = || TableAlias {
                        explicit: true,
                        name: Ident::with_quote('"', name.written.last().map_or("", |n| n)),
                        columns: Vec::new(),
                        at: None,
                    };
                    *factor = TableFactor::Derived {
                        lateral: *lateral,
                        subquery: query.clone(),
                        alias: Some(alias.take().unwrap_or_else(own)),
                        sample: None,
                    };
                }
                ControlFlow::Continue(())
            }
        }
        impl PutIn<'_> {
            /// The place of the value for `function`, if what is left has room for it.
            fn at(&mut self, function: &Function) -> ControlFlow<(), Option<usize>> {
                let mut values = self.values.iter();
                let Some(at) = values.position(|(c, _)| c.function == *function) else {
                    return ControlFlow::Continue(None);
                };
                match self.left.checked_sub(self.sizes[at]) {
                    Some(left) => {
                        *self.left = left;
                        ControlFlow::Continue(Some(at))
                    }
                    None => ControlFlow::Break(()),
                }
            }
        }
        let size = |value: &CallValue| {
            let mut size = 0;
            let mut count = |_: &Expr| {
                size += 1;
                ControlFlow::<()>::Continue(())
            };
            let _ = match value {
                CallValue::Expr(expr) => visit_expressions(&**expr, &mut count),
                CallValue::Table { query, .. } => visit_expressions(&**query, &mut count),
            };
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
            && let Some((_, CallValue::Expr(value))) =
                values.iter().find(|(c, _)| c.function == *function)
        {
            *e = Expr::clone(value);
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
        Ok(CallValue::Expr(Box::new(body)))
    }
}
