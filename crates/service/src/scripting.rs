//! Runs blocks of Snowflake Scripting
//! ([ADR 0015](../../../docs/adr/0015-snowflake-scripting.md), `docs/internals/scripting.md`).
//!
//! `snowmock_sql::script` is the block as a tree. This walks over it. Each statement
//! goes the way that a client's does, with its own query id; an expression is a
//! `SELECT` that leaves no trace in the session's history.

use std::collections::BTreeMap;

use snowmock_core::{SfError, SfResult, SfType, Value, stack};
use snowmock_sql::script::{self, Block, Declaration, Fragment, Place, Reference, Step};

use crate::variables::{self, sql_literal};
use crate::{Bind, Column, Mode, QueryError, QueryOutcome, Service, Session, StatementKind};
use crate::{new_query_id, output_formats};

/// The type of a text without a length.
const TEXT: SfType = SfType::Varchar {
    length: 134_217_728,
};

/// The variables that a statement sets.
const ROW_COUNT: &str = "SQLROWCOUNT";
const FOUND: &str = "SQLFOUND";
const NOT_FOUND: &str = "SQLNOTFOUND";

/// How many blocks can run inside each other, through `EXECUTE IMMEDIATE`.
const DEEPEST: usize = 16;

/// How a run of steps ended.
enum End {
    /// At its last step.
    Next,
    /// With a `RETURN`.
    Return(Returned),
}

/// What a `RETURN` gives.
struct Returned {
    value: Value,
    ty: SfType,
}

/// A variable while a block runs.
#[derive(Debug, Clone)]
struct Variable {
    /// The type that it converts values to, and has in a statement.
    ty: SfType,
    value: Value,
    /// What `RETURN` gives instead: the first value of a `LET` without a type keeps
    /// its own (recorded: `LET x := 1.55` returns a `NUMBER(3,2)`, and is a `FLOAT`
    /// elsewhere).
    first: Option<(Value, SfType)>,
}

/// What the last statement did to rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Affected {
    /// It isn't one that changes rows.
    Nothing,
    Rows(i128),
    /// It did, and its answer doesn't say to how many.
    Unknown,
}

/// The types of the variables, scope by scope.
type Types = Vec<BTreeMap<String, SfType>>;

struct Run<'a> {
    service: &'a Service,
    session: &'a mut Session,
    scopes: Vec<BTreeMap<String, Variable>>,
    affected: Affected,
    /// Whether a transaction was open when the block started.
    inside: bool,
    /// Whether the block has opened one that is still open.
    opened: bool,
}

/// Snowflake's error for a transaction that doesn't start and end in one block.
fn incomplete_transaction() -> SfError {
    SfError::new(
        "090232",
        "25000",
        "Stored procedure execution error: Scoped transaction started in stored procedure is incomplete and it was rolled back.",
    )
}

/// An error that no handler took. One of snowmock's own stays as it is.
fn uncaught(kind: &str, place: Place, mut error: SfError) -> SfError {
    if !error.code.starts_with("SNOWMOCK") {
        error.message = format!(
            "Uncaught exception of type '{kind}' on line {} at position {} : {}",
            place.line,
            place.position,
            snowmock_sql::written_names(&error.message)
        );
    }
    error
}

fn in_statement(place: Place) -> impl Fn(SfError) -> SfError {
    move |error| uncaught("STATEMENT_ERROR", place, error)
}

fn in_expression(place: Place) -> impl Fn(SfError) -> SfError {
    move |error| uncaught("EXPRESSION_ERROR", place, error)
}

fn at(code: &str, sqlstate: &str, place: Place, detail: &str) -> SfError {
    SfError::new(
        code,
        sqlstate,
        format!(
            "SQL compilation error: error line {} at position {}\n{detail}",
            place.line, place.position
        ),
    )
}

fn unknown(name: &Reference) -> SfError {
    let detail = format!("invalid identifier '{}'", name.name);
    at("000904", "42000", name.place, &detail)
}

/// The type that a variable gets from its first value, which has type `ty`.
fn inferred(ty: SfType) -> Option<SfType> {
    Some(match ty {
        SfType::Number { scale: 0, .. } => SfType::INTEGER,
        SfType::Number { .. } | SfType::Float => SfType::Float,
        SfType::Varchar { length: 0 } | SfType::Variant => return None,
        SfType::Varchar { .. } => TEXT,
        other => other,
    })
}

impl Service {
    /// Runs the block in `sql`, or gives its shape.
    pub(crate) fn block(
        &self,
        session: &mut Session,
        sql: &str,
        mode: Mode,
    ) -> Result<QueryOutcome, QueryError> {
        let query_id = new_query_id();
        session.blocks += 1;
        let done = stack::on_stack(stack::STATEMENT, || {
            self.returned(session, sql, mode)
                .map_err(|mut error: SfError| {
                    error.message = snowmock_sql::written_names(&error.message);
                    error
                })
        });
        session.blocks -= 1;
        let done = done.and_then(|returned| returned);
        let done = match done {
            Ok(Returned { value, ty }) => Ok(QueryOutcome {
                query_id,
                kind: StatementKind::Script,
                columns: vec![Column {
                    name: "anonymous block".to_string(),
                    ty,
                    nullable: true,
                }],
                rows: match mode {
                    Mode::Execute => vec![vec![value]],
                    Mode::Describe => Vec::new(),
                },
                context: session.context.clone(),
                finished_at: self.clock.now(),
                scan: None,
                bind_count: 0,
                array_bind_supported: false,
                time_zone: session.time_zone(),
                output_formats: output_formats(&session.parameters),
                autocommit: session.autocommit(),
                transfer: None,
            }),
            Err(error) => Err(QueryError {
                error,
                query_id: Some(query_id),
            }),
        };
        if mode == Mode::Execute {
            self.results.keep(session, &done, self.clock.now());
        }
        done
    }

    fn returned(&self, session: &mut Session, sql: &str, mode: Mode) -> SfResult<Returned> {
        if session.blocks > DEEPEST {
            return Err(SfError::not_supported(format!(
                "more than {DEEPEST} blocks that run each other"
            )));
        }
        let mut block = script::block(sql)?;
        let inside = session.txn.is_open();
        let mut run = Run {
            service: self,
            session,
            scopes: vec![BTreeMap::new()],
            affected: Affected::Nothing,
            inside,
            opened: false,
        };
        run.check(&mut block, &mut Vec::new())?;
        let nothing = Returned {
            value: Value::Null,
            ty: TEXT,
        };
        if mode == Mode::Describe {
            return Ok(nothing);
        }
        let end = run.walk(&block);
        if run.opened && run.session.txn.is_open() {
            let store = std::sync::Arc::clone(&self.catalog);
            run.session.txn.rollback(store.as_ref())?;
            // Whatever else went wrong (recorded), but for what snowmock doesn't have.
            return match end {
                Err(error) if error.code.starts_with("SNOWMOCK") => Err(error),
                _ => Err(incomplete_transaction()),
            };
        }
        Ok(match end? {
            End::Next => nothing,
            End::Return(returned) => returned,
        })
    }
}

/// What Snowflake tells before a block runs: unknown names, names that are declared
/// twice, and variables without a type.
impl Run<'_> {
    fn check(&mut self, block: &mut Block, types: &mut Types) -> SfResult<()> {
        types.push(BTreeMap::new());
        for declared in &mut block.declared {
            self.declare(declared, types)?;
        }
        self.check_steps(&mut block.steps, types)?;
        types.pop();
        Ok(())
    }

    /// The steps of a branch have a scope of their own.
    fn check_branch(&mut self, steps: &mut [Step], types: &mut Types) -> SfResult<()> {
        types.push(BTreeMap::new());
        self.check_steps(steps, types)?;
        types.pop();
        Ok(())
    }

    fn check_steps(&mut self, steps: &mut [Step], types: &mut Types) -> SfResult<()> {
        for step in steps {
            match step {
                Step::Let(declared) => self.declare(declared, types)?,
                Step::Assign { to, value } => {
                    type_of(to, types)?;
                    self.check_names(value, types)?;
                }
                Step::Return(value) => {
                    if let Some(value) = value {
                        self.check_names(value, types)?;
                    }
                }
                Step::Nothing => {}
                Step::If {
                    branches,
                    otherwise,
                } => {
                    for (condition, steps) in branches {
                        self.check_names(condition, types)?;
                        self.check_branch(steps, types)?;
                    }
                    self.check_branch(otherwise, types)?;
                }
                Step::Case {
                    operand,
                    branches,
                    otherwise,
                } => {
                    self.check_names(operand, types)?;
                    for (value, steps) in branches {
                        self.check_names(value, types)?;
                        self.check_branch(steps, types)?;
                    }
                    self.check_branch(otherwise, types)?;
                }
                Step::Block(block) => self.check(block, types)?,
                Step::Execute { text, using, .. } => {
                    self.check_names(text, types)?;
                    for name in using {
                        type_of(name, types)?;
                    }
                }
                Step::Sql { statement, into } => {
                    self.check_names(statement, types)?;
                    for name in into {
                        type_of(name, types)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn check_names(&self, fragment: &Fragment, types: &Types) -> SfResult<()> {
        for name in &fragment.names {
            type_of(name, types)?;
        }
        for (name, at) in &fragment.session {
            if !self.session.variables.contains_key(name) {
                return Err(at.missing_variable(name));
            }
        }
        Ok(())
    }

    fn declare(&mut self, declared: &mut Declaration, types: &mut Types) -> SfResult<()> {
        let twice = types
            .last()
            .is_some_and(|scope| scope.contains_key(&declared.name));
        if twice || [ROW_COUNT, FOUND, NOT_FOUND].contains(&declared.name.as_str()) {
            let detail = format!(" Variable with name '{}' declared twice.", declared.name);
            return Err(at("092210", "P0000", declared.place, &detail));
        }
        let ty = match (&declared.ty, &declared.value) {
            (Some(ty), value) => {
                if let Some(value) = value {
                    self.check_names(value, types)?;
                }
                *ty
            }
            (None, None) => {
                let detail = format!(
                    " variable '{}' must have either a type or an initializer to infer a type from",
                    declared.name
                );
                return Err(at("092229", "P0000", declared.place, &detail));
            }
            (None, Some(value)) => {
                // It can't read itself.
                let own = value.names.iter().any(|n| n.name == declared.name)
                    && find(types, &declared.name).is_none();
                let ty = if own || value.has_query {
                    None
                } else {
                    self.check_names(value, types)?;
                    self.type_of_expression(value, types)?
                };
                ty.ok_or_else(|| {
                    let detail = format!(
                        " variable '{}' cannot have its type inferred from initializer",
                        declared.name
                    );
                    at("092228", "P0000", declared.place, &detail)
                })?
            }
        };
        declared.is_inferred = declared.ty.is_none();
        declared.ty = Some(ty);
        if let Some(scope) = types.last_mut() {
            scope.insert(declared.name.clone(), ty);
        }
        Ok(())
    }

    /// The type that a variable with this first value gets.
    fn type_of_expression(&mut self, value: &Fragment, types: &Types) -> SfResult<Option<SfType>> {
        if let Some(name) = value.variable() {
            return Ok(inferred(type_of(name, types)?));
        }
        let mut binds = BTreeMap::new();
        for (n, name) in (1..).zip(&value.names) {
            binds.insert(n, Bind::typed(type_of(name, types)?, Value::Null));
        }
        let sql = select(value);
        let out = self.statement(&sql, &binds, Mode::Describe)?;
        Ok(out.columns.first().and_then(|column| inferred(column.ty)))
    }
}

/// `SELECT (<expression>)`; the bracket is on a line of its own, behind a comment.
fn select(expression: &Fragment) -> String {
    format!("SELECT ({}\n)", expression.text)
}

fn find(types: &Types, name: &str) -> Option<SfType> {
    types
        .iter()
        .rev()
        .find_map(|scope| scope.get(name))
        .copied()
}

fn type_of(name: &Reference, types: &Types) -> SfResult<SfType> {
    if [ROW_COUNT, FOUND, NOT_FOUND].contains(&name.name.as_str()) {
        return Ok(TEXT);
    }
    find(types, &name.name).ok_or_else(|| unknown(name))
}

impl Run<'_> {
    fn walk(&mut self, block: &Block) -> SfResult<End> {
        self.scopes.push(BTreeMap::new());
        let mut end = Ok(End::Next);
        for declared in &block.declared {
            if let Err(error) = self.set_first(declared) {
                end = Err(error);
                break;
            }
        }
        if end.is_ok() {
            end = self.steps(&block.steps);
        }
        self.scopes.pop();
        end
    }

    fn branch(&mut self, steps: &[Step]) -> SfResult<End> {
        self.scopes.push(BTreeMap::new());
        let end = self.steps(steps);
        self.scopes.pop();
        end
    }

    fn steps(&mut self, steps: &[Step]) -> SfResult<End> {
        for step in steps {
            if let End::Return(value) = self.step(step)? {
                return Ok(End::Return(value));
            }
        }
        Ok(End::Next)
    }

    fn step(&mut self, step: &Step) -> SfResult<End> {
        match step {
            Step::Let(declared) => self.set_first(declared)?,
            Step::Assign { to, value } => {
                let ty = self.variable(to)?.ty;
                let failed = in_expression(value.place);
                let (new, own) = self.evaluated(&select(value), value).map_err(&failed)?;
                let new = self.converted(new, own, ty).map_err(&failed)?;
                self.assign(to, new, None)?;
            }
            Step::Return(None) => {
                return Ok(End::Return(Returned {
                    value: Value::Null,
                    ty: TEXT,
                }));
            }
            Step::Return(Some(value)) => return self.returns(value).map(End::Return),
            Step::Nothing => {}
            Step::If {
                branches,
                otherwise,
            } => {
                for (condition, steps) in branches {
                    let (value, _) = self
                        .evaluated(&select(condition), condition)
                        .map_err(in_expression(condition.place))?;
                    if is_true(&value) {
                        return self.branch(steps);
                    }
                }
                return self.branch(otherwise);
            }
            Step::Case {
                operand,
                branches,
                otherwise,
            } => {
                // Once, whatever it is.
                let (compared, ty) = self
                    .evaluated(&select(operand), operand)
                    .map_err(in_expression(operand.place))?;
                for (value, steps) in branches {
                    let (equal, _) = self
                        .is_equal((&compared, ty), value)
                        .map_err(in_expression(value.place))?;
                    if is_true(&equal) {
                        return self.branch(steps);
                    }
                }
                return self.branch(otherwise);
            }
            Step::Block(block) => return self.walk(block),
            Step::Execute { text, using, place } => self.execute(text, using, *place)?,
            Step::Sql { statement, into } => self.sql(statement, into)?,
        }
        Ok(End::Next)
    }

    /// `<compared> = <value>`
    fn is_equal(
        &mut self,
        (compared, ty): (&Value, SfType),
        value: &Fragment,
    ) -> SfResult<(Value, SfType)> {
        let names = (2..).zip(self.binds(&value.names)?.into_values());
        let mut binds: BTreeMap<usize, Bind> = names.collect();
        binds.insert(1, Bind::typed(ty, compared.clone()));
        self.value(&format!("SELECT ? = ({}\n)", value.text), &binds)
    }

    fn returns(&mut self, value: &Fragment) -> SfResult<Returned> {
        let (value, ty) = match value.variable() {
            Some(name) if name.name == ROW_COUNT => match self.count()? {
                Some(rows) => (whole(rows), SfType::INTEGER),
                None => (Value::Null, TEXT),
            },
            Some(name) => {
                let variable = self.variable(name)?;
                variable.first.unwrap_or((variable.value, variable.ty))
            }
            None => self
                .evaluated(&select(value), value)
                .map_err(in_expression(value.place))?,
        };
        let ty = match ty {
            SfType::Varchar { .. } => TEXT,
            other => other,
        };
        Ok(Returned { value, ty })
    }

    /// Makes a variable and gives it its first value.
    fn set_first(&mut self, declared: &Declaration) -> SfResult<()> {
        let Some(ty) = declared.ty else {
            return Err(SfError::internal("a variable without a type"));
        };
        let mut variable = Variable {
            ty,
            value: Value::Null,
            first: None,
        };
        if let Some(value) = &declared.value {
            let failed = in_expression(value.place);
            let (first, own) = self.evaluated(&select(value), value).map_err(&failed)?;
            if declared.is_inferred {
                variable.first = Some((first.clone(), own));
            }
            variable.value = self.converted(first, own, ty).map_err(&failed)?;
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(declared.name.clone(), variable);
        }
        Ok(())
    }

    fn assign(&mut self, to: &Reference, value: Value, first: Option<SfType>) -> SfResult<()> {
        let variable = self
            .scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.get_mut(&to.name))
            .ok_or_else(|| unknown(to))?;
        variable.first = first.map(|ty| (value.clone(), ty));
        variable.value = value;
        Ok(())
    }

    fn variable(&self, name: &Reference) -> SfResult<Variable> {
        let text = |value: Option<String>| Variable {
            ty: TEXT,
            value: Value::opt_text(value),
            first: None,
        };
        let found = |yes: bool| Some(yes.to_string());
        // These are texts, whatever they look like (recorded).
        Ok(match name.name.as_str() {
            ROW_COUNT => text(self.count()?.map(|rows| rows.to_string())),
            FOUND => text(self.count()?.and_then(|rows| found(rows > 0))),
            NOT_FOUND => text(self.count()?.and_then(|rows| found(rows == 0))),
            other => self
                .scopes
                .iter()
                .rev()
                .find_map(|scope| scope.get(other))
                .ok_or_else(|| unknown(name))?
                .clone(),
        })
    }

    /// The rows that the last statement changed.
    fn count(&self) -> SfResult<Option<i128>> {
        match self.affected {
            Affected::Nothing => Ok(None),
            Affected::Rows(rows) => Ok(Some(rows)),
            Affected::Unknown => Err(SfError::not_supported(
                "SQLROWCOUNT, SQLFOUND and SQLNOTFOUND after this statement",
            )),
        }
    }

    fn binds(&self, names: &[Reference]) -> SfResult<BTreeMap<usize, Bind>> {
        (1..)
            .zip(names)
            .map(|(n, name)| {
                let variable = self.variable(name)?;
                if !name.is_count {
                    return Ok((n, Bind::typed(variable.ty, variable.value)));
                }
                // A plain number has to be there.
                match &variable.value {
                    Value::Null | Value::Number { scale: 0, .. } => {
                        let text = variables::text(&variable.value);
                        Ok((n, Bind::new("FIXED", text.as_deref())))
                    }
                    _ => Err(SfError::new(
                        "002010",
                        "2201W",
                        format!(
                            "SQL compilation error:\nInvalid row count ':{}' in limit clause",
                            name.name.to_lowercase()
                        ),
                    )),
                }
            })
            .collect()
    }

    /// Runs or describes a statement that isn't one of the session's.
    fn statement(
        &mut self,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
    ) -> SfResult<QueryOutcome> {
        let (service, session) = (self.service, &mut *self.session);
        stack::on_stack(snowmock_sql::stack_size(sql), || {
            service.statement(session, sql, binds, mode, None)
        })?
        .map_err(|failed| failed.error)
    }

    /// The value of the query `sql`, which has `expression` in it.
    fn evaluated(&mut self, sql: &str, expression: &Fragment) -> SfResult<(Value, SfType)> {
        if let Some(name) = expression.variable()
            && sql == select(expression)
        {
            let variable = self.variable(name)?;
            return Ok((variable.value, variable.ty));
        }
        let binds = self.binds(&expression.names)?;
        self.value(sql, &binds)
    }

    fn value(&mut self, sql: &str, binds: &BTreeMap<usize, Bind>) -> SfResult<(Value, SfType)> {
        let out = self.statement(sql, binds, Mode::Execute)?;
        let ty = out.columns.first().map_or(TEXT, |column| column.ty);
        let value = out.rows.into_iter().next().and_then(|mut row| row.pop());
        Ok((value.unwrap_or(Value::Null), ty))
    }

    /// `value`, of type `from`, as a variable of type `to` has it.
    fn converted(&mut self, value: Value, from: SfType, to: SfType) -> SfResult<Value> {
        if from == to || value == Value::Null {
            return Ok(value);
        }
        if let SfType::Varchar { length } = to {
            let text = match value {
                Value::Text(text) if matches!(from, SfType::Varchar { .. }) => text,
                value => {
                    let binds = BTreeMap::from([(1, Bind::typed(from, value))]);
                    match self.value("SELECT CAST(? AS VARCHAR)", &binds)?.0 {
                        Value::Text(text) => text,
                        other => return Ok(other),
                    }
                }
            };
            if text.chars().count() > usize::try_from(length).unwrap_or(usize::MAX) {
                return Err(SfError::new(
                    "100078",
                    "22000",
                    format!("String '{text}' is too long and would be truncated"),
                ));
            }
            return Ok(Value::Text(text));
        }
        if let (Value::Binary(bytes), SfType::Binary { length }) = (&value, to) {
            if bytes.len() > usize::try_from(length).unwrap_or(usize::MAX) {
                return Err(SfError::new(
                    "100145",
                    "22000",
                    format!(
                        "Binary value '{}' is too long and would be truncated",
                        snowmock_core::civil::hex_text(bytes)
                    ),
                ));
            }
            return Ok(value);
        }
        let is_number = |ty| matches!(ty, SfType::Number { .. });
        if from == SfType::Date && is_number(to) || is_number(from) && to == SfType::Date {
            return Err(SfError::new(
                "001007",
                "22023",
                format!("SQL compilation error:\ninvalid type [CAST({from} AS {to})]"),
            ));
        }
        let (value, from) = match value {
            // The engine has no such cast.
            Value::Boolean(yes) if is_number(to) => (whole(yes.into()), SfType::INTEGER),
            value => (value, from),
        };
        let binds = BTreeMap::from([(1, Bind::typed(from, value))]);
        Ok(self.value(&format!("SELECT CAST(? AS {to})"), &binds)?.0)
    }

    fn execute(&mut self, text: &Fragment, using: &[Reference], place: Place) -> SfResult<()> {
        let (value, _) = self
            .evaluated(&select(text), text)
            .map_err(in_expression(text.place))?;
        let sql = match variables::text(&value) {
            Some(sql) if !sql.is_empty() => sql,
            _ => return Err(in_statement(place)(crate::immediate::empty())),
        };
        let mut binds = BTreeMap::new();
        for (n, name) in (1..).zip(using) {
            // The values are texts in the statement (recorded).
            let text = match self.variable(name)?.value {
                Value::Boolean(yes) => Some(yes.to_string()),
                Value::TimestampNtz(nanos) => Some(snowmock_core::civil::timestamp_text(nanos)),
                Value::TimestampLtz(_) | Value::TimestampTz { .. } => {
                    return Err(SfError::not_supported(
                        "USING with a timestamp with a time zone",
                    ));
                }
                value => variables::text(&value),
            };
            binds.insert(n, Bind::new("TEXT", text.as_deref()));
        }
        self.run(&sql, &binds).map_err(in_statement(place))?;
        Ok(())
    }

    fn sql(&mut self, statement: &Fragment, into: &[Reference]) -> SfResult<()> {
        let failed = in_statement(statement.place);
        if script::is_view_of_variables(statement) {
            return Err(failed(SfError::new(
                "002210",
                "0A000",
                "SQL compilation error: error line 1 at position 0\nBind variables not allowed in view and UDF definitions.",
            )));
        }
        let out = if script::takes_binds(&statement.text) {
            let binds = self.binds(&statement.names).map_err(&failed)?;
            self.run(&statement.text, &binds).map_err(&failed)?
        } else {
            // These have no place for a bind, so the values are written into the text.
            let has_select = statement.has_select();
            let values = statement
                .names
                .iter()
                .map(|name| {
                    let variable = self.variable(name)?;
                    sql_literal(&variable.value, variable.ty, has_select)
                })
                .collect::<SfResult<Vec<_>>>()?;
            let sql = statement.with(&values);
            self.run(&sql, &BTreeMap::new()).map_err(&failed)?
        };
        if into.is_empty() {
            return Ok(());
        }
        if out.columns.len() != into.len() {
            return Err(script::into_mismatch(
                statement.place,
                out.columns.len(),
                into.len(),
            ));
        }
        let count = out.rows.len();
        let mut rows = out.rows.into_iter();
        let (Some(row), None) = (rows.next(), rows.next()) else {
            if count > 0 {
                return Err(failed(SfError::new(
                    "092219",
                    "22000",
                    format!(
                        "A SELECT INTO statement expects exactly 1 returned row, but got {count}."
                    ),
                )));
            }
            for to in into {
                self.assign(to, Value::Null, Some(TEXT))?;
            }
            return Ok(());
        };
        for ((to, value), column) in into.iter().zip(row).zip(out.columns) {
            let ty = self.variable(to)?.ty;
            let value = self
                .converted(value, column.ty, ty)
                .map_err(in_expression(statement.place))?;
            self.assign(to, value, None)?;
        }
        Ok(())
    }

    /// Runs a statement of the block as one of the session's.
    fn run(&mut self, sql: &str, binds: &BTreeMap<usize, Bind>) -> SfResult<QueryOutcome> {
        // A text can hold another text, and one of them a transaction's statement.
        let text = crate::immediate::text(sql, binds, &self.session.variables)?;
        let inner = text.as_deref().unwrap_or(sql);
        let word = snowmock_sql::first_word(inner);
        let is_block = script::is_block(inner);
        let (begins, ends) = match word.as_deref() {
            Some("BEGIN" | "START") if !is_block => (true, false),
            Some("COMMIT" | "ROLLBACK") => (false, true),
            _ => (false, false),
        };
        if begins && self.inside {
            return Err(SfError::not_supported(
                "a transaction in a block that runs in another transaction",
            ));
        }
        if ends && self.inside {
            return Err(incomplete_transaction());
        }
        let out = self
            .service
            .run_in(self.session, inner, binds, None, Mode::Execute)
            .map_err(|failed| failed.error)?;
        // DDL ends one too, and without autocommit the next statement opens another.
        self.opened = (self.opened || begins) && !ends && self.session.txn.is_open();
        self.affected = affected(inner, &out);
        Ok(out)
    }
}

/// What `out`, the answer of `sql`, says about changed rows.
fn affected(sql: &str, out: &QueryOutcome) -> Affected {
    let sum = |counts: &dyn Fn(&str) -> bool| {
        let mut sum = None;
        for row in &out.rows {
            for (value, column) in row.iter().zip(&out.columns) {
                if counts(&column.name.to_ascii_lowercase())
                    && let Value::Number { unscaled, scale: 0 } = value
                {
                    *sum.get_or_insert(0) += unscaled;
                }
            }
        }
        sum.map_or(Affected::Unknown, Affected::Rows)
    };
    match out.kind {
        StatementKind::Insert if script::overwrites(sql) => Affected::Unknown,
        StatementKind::Insert
        | StatementKind::Update
        | StatementKind::Delete
        | StatementKind::Merge => {
            sum(&|name| name.starts_with("number of rows") && !name.contains("multi-joined"))
        }
        StatementKind::CopyInto => sum(&|name| name == "rows_loaded"),
        StatementKind::Unload => Affected::Rows(0),
        _ => Affected::Nothing,
    }
}

fn whole(rows: i128) -> Value {
    Value::Number {
        unscaled: rows,
        scale: 0,
    }
}

/// Whether a condition holds: if its value is written `true` or `1`. Any other
/// number, `'yes'` and a date are false (recorded).
fn is_true(value: &Value) -> bool {
    variables::text(value)
        .is_some_and(|text| text.eq_ignore_ascii_case("true") || is_one(value, &text))
}

fn is_one(value: &Value, text: &str) -> bool {
    match value {
        // `1.0` is written `1` on Snowflake.
        Value::Number { unscaled, scale } => {
            10_i128.checked_pow(u32::from(*scale)) == Some(*unscaled)
        }
        _ => text == "1",
    }
}
