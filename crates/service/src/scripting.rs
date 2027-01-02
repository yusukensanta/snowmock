//! Runs blocks of Snowflake Scripting
//! ([ADR 0015](../../../docs/adr/0015-snowflake-scripting.md), `docs/internals/scripting.md`).
//!
//! `snowmock_sql::script` is the block as a tree. This walks over it. Each statement
//! goes the way that a client's does, with its own query id; an expression is a
//! `SELECT` that leaves no trace in the session's history.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use snowmock_core::{SfError, SfResult, SfType, Value, stack};
use snowmock_exec::variant::json::{self, Duplicates, Json};
use snowmock_sql::script::NameFrom;
use snowmock_sql::script::{
    self, Block, Declaration, Declared, ExceptionDeclaration, Fragment, Handler, Place, Reference,
    RowsDeclaration, RowsSource, Step,
};
use snowmock_sql::script::{Operator, Simple};

use crate::stage_exec;
use crate::statements::Naming;
use crate::variables::{self, sql_literal};
use crate::{Bind, Column, Mode, QueryError, QueryOutcome, Service, Session, StatementKind};
use crate::{new_query_id, output_formats};

mod function;
mod procedure;
mod simple;

pub(crate) use function::{BlockFunctions, check as check_function, text as function_text};

/// The type of a text without a length.
const TEXT: SfType = SfType::Varchar {
    length: 134_217_728,
};

/// The variables that a statement sets.
const ROW_COUNT: &str = "SQLROWCOUNT";
const FOUND: &str = "SQLFOUND";
const NOT_FOUND: &str = "SQLNOTFOUND";

/// The variables of a handler. The first is NULL elsewhere, and the others unknown.
const CODE: &str = "SQLCODE";
const MESSAGE: &str = "SQLERRM";
const STATE: &str = "SQLSTATE";

/// The names that a block can't declare.
const GIVEN: [&str; 6] = [ROW_COUNT, FOUND, NOT_FOUND, CODE, MESSAGE, STATE];

/// The names of the exceptions that errors raise.
const STATEMENT_ERROR: &str = "STATEMENT_ERROR";
const EXPRESSION_ERROR: &str = "EXPRESSION_ERROR";

/// How many blocks and procedures can run inside each other (recorded).
const DEEPEST: usize = 17;

/// How many steps a block can make. Snowflake stops one after a time instead, which is
/// two days if nothing else is set.
const MOST_STEPS: u32 = 1_000_000;

/// How many values one query converts.
const VALUES_IN_A_QUERY: usize = 1000;

/// The type of the variable of a `FOR`.
const COUNTER: SfType = SfType::Number {
    precision: 9,
    scale: 0,
};

/// How a run of steps ended.
enum End {
    /// At its last step.
    Next,
    /// With a `RETURN`.
    Return(Returned),
    /// With a `BREAK` or, if it `goes_on`, a `CONTINUE`.
    Leave {
        label: Option<String>,
        goes_on: bool,
    },
}

/// What a `RETURN` gives.
struct Returned {
    columns: Vec<Column>,
    rows: Vec<Vec<Value>>,
}

impl Returned {
    fn value(value: Value, ty: SfType) -> Self {
        Self {
            columns: vec![Column {
                name: "anonymous block".to_string(),
                ty,
                nullable: true,
            }],
            rows: vec![vec![value]],
        }
    }
}

/// The answer of a statement, and the place in it. A cursor for a `RESULTSET` has the
/// place in common with it, and each `FOR` over one of them goes on from there
/// (recorded).
#[derive(Debug)]
struct Answer {
    columns: Rc<[Column]>,
    rows: Vec<Vec<Value>>,
    at: usize,
}

/// A row with its columns.
type NextRow = (Rc<[Column]>, Vec<Value>);

/// A `RESULTSET` or a cursor.
#[derive(Debug, Clone)]
struct Held {
    source: RowsSource,
    /// Whether it is a cursor that is open.
    is_open: bool,
    /// `None` before anything was assigned or opened.
    rows: Rc<RefCell<Option<Answer>>>,
}

/// The row of a `FOR`: the one that its cursor or `RESULTSET` is at, also when
/// something else has moved that on meanwhile (recorded).
struct Row {
    name: String,
    of: Rc<RefCell<Option<Answer>>>,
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
    /// Set if it is the variable of a `FOR` over an array or an object, which no
    /// statement can take as a bind (recorded).
    element: Option<Element>,
}

/// What a `FOR` has in one round over an array or an object.
struct Item {
    /// What an expression reads.
    value: Value,
    /// The element itself, if it is a text.
    text: Option<String>,
    /// Why an expression can't read it, if the text is no JSON.
    unread: Option<SfError>,
}

impl Item {
    fn null() -> Self {
        Self {
            value: Value::Null,
            text: None,
            unread: None,
        }
    }

    /// The round of one element of an array. A string, and a date or a time, is read as
    /// JSON.
    fn of(element: Json) -> Self {
        let text = match element {
            Json::Null | Json::Undefined => return Self::null(),
            Json::String(text) => text,
            Json::Typed(typed) => typed.text(),
            other => {
                return Self {
                    value: Value::Text(other.stored()),
                    ..Self::null()
                };
            }
        };
        let (value, unread) = match json::parse(&text, Duplicates::KeepLast) {
            Ok(read) => (Value::opt_text(read.map(|read| read.stored())), None),
            Err(error) => (Value::Null, Some(error)),
        };
        Self {
            value,
            text: Some(text),
            unread,
        }
    }
}

/// The variable of a `FOR` over an array or an object.
#[derive(Debug, Clone)]
struct Element {
    /// Why it can't be read, until something is assigned to it: the element is a text
    /// that is no JSON.
    unread: Option<SfError>,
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

/// What a block or a branch declares, while it is checked.
#[derive(Default)]
struct Names {
    /// The types of the variables.
    variables: BTreeMap<String, SfType>,
    exceptions: BTreeSet<String>,
    /// The variable of a `FOR`, which can't be assigned to.
    counter: Option<String>,
    /// The row of a `FOR` over a cursor or `RESULTSET`.
    row: Option<String>,
    /// The cursors and `RESULTSET`s.
    rows: BTreeSet<String>,
    /// The variables that its handlers can't read, as a `LET` made them: reading one
    /// is an internal error on Snowflake (recorded).
    hidden: BTreeSet<String>,
    /// Whether this is the scope of a block in whose handlers we are.
    handles: bool,
}

type Types = Vec<Names>;

/// What a block or a branch declared, while it runs.
#[derive(Default)]
struct Scope {
    variables: BTreeMap<String, Variable>,
    /// The exceptions, each with a number that no other has: two of one name in two
    /// blocks are two.
    exceptions: BTreeMap<String, (usize, ExceptionDeclaration)>,
    rows: BTreeMap<String, Held>,
    row: Option<Row>,
}

/// What kind of exception an error is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Statement,
    Expression,
    /// One that a block declares, with its number.
    Own(String, usize),
}

/// An error that a handler can take.
#[derive(Debug, Clone)]
struct Raised {
    kind: Kind,
    place: Place,
    code: String,
    sqlstate: String,
    message: Option<String>,
    /// For an error in a handler of the block with this number of blocks around it:
    /// neither it nor a block in it takes the error.
    outside: Option<usize>,
}

/// Why a step ended without a result.
enum Failed {
    Raised(Box<Raised>),
    /// Something that no handler takes: snowmock's own errors, which don't happen on
    /// Snowflake.
    Fatal(SfError),
}

type Ran<T> = Result<T, Failed>;

impl From<SfError> for Failed {
    fn from(error: SfError) -> Self {
        Self::Fatal(error)
    }
}

impl From<Failed> for SfError {
    /// The error of a block that no handler took.
    fn from(failed: Failed) -> Self {
        let raised = match failed {
            Failed::Fatal(error) => return error,
            Failed::Raised(raised) => raised,
        };
        let kind = match &raised.kind {
            Kind::Statement => STATEMENT_ERROR,
            Kind::Expression => EXPRESSION_ERROR,
            Kind::Own(name, _) => name,
        };
        let text = raised
            .message
            .map_or_else(String::new, |m| format!(" : {m}"));
        SfError::new(
            &raised.code,
            &raised.sqlstate,
            format!(
                "Uncaught exception of type '{kind}' on line {} at position {}{text}",
                raised.place.line, raised.place.position
            ),
        )
    }
}

/// A block around the current step that has handlers.
struct Around<'a> {
    handlers: &'a [Handler],
    /// How many scopes there are up to the block's own.
    scopes: usize,
}

struct Run<'a> {
    service: &'a Service,
    session: &'a mut Session,
    scopes: Vec<Scope>,
    /// The blocks whose handlers are asked, the innermost last.
    around: Vec<Around<'a>>,
    /// What the handlers that run now have taken, the innermost last.
    taken: Vec<Raised>,
    /// How many exceptions were declared.
    declared: usize,
    affected: Affected,
    /// The labels of the loops around, while the block is checked.
    loops: Vec<Option<String>>,
    /// How many of them are around the handler with `CONTINUE` that is checked.
    outside: usize,
    /// How many steps the block has made.
    made: u32,
    /// Whether a transaction was open when the block started.
    inside: bool,
    /// Whether the block has opened one that is still open.
    opened: bool,
    /// What the procedure returns that this is the body of.
    returns: Option<Returns>,
    /// Whether there is a `RETURN` with a value, found when the body is checked.
    returns_something: bool,
}

/// What a procedure returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Returns {
    Value(SfType),
    Table,
}

/// Snowflake's error for a transaction that doesn't start and end in one block.
fn incomplete_transaction() -> SfError {
    SfError::new(
        "090232",
        "25000",
        "Stored procedure execution error: Scoped transaction started in stored procedure is incomplete and it was rolled back.",
    )
}

/// Whether `error` is about something that Snowflake has and snowmock doesn't.
fn is_ours(error: &SfError) -> bool {
    // The engine doesn't know which of the functions that it lacks Snowflake has.
    let lacks = || {
        let (_, name) = error.message.split_once("Unknown function ")?;
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        Some(snowmock_sql::is_function(&name))
    };
    error.code.starts_with("SNOWMOCK") || error.code == "002139" && lacks() == Some(true)
}

fn raised(kind: Kind, place: Place, error: SfError) -> Failed {
    if is_ours(&error) {
        return Failed::Fatal(error);
    }
    Failed::Raised(Box::new(Raised {
        kind,
        place,
        code: error.code.clone(),
        sqlstate: error.sqlstate.clone(),
        message: Some(snowmock_sql::written_names(&error.message)),
        outside: None,
    }))
}

fn in_statement(place: Place) -> impl Fn(SfError) -> Failed {
    move |error| raised(Kind::Statement, place, error)
}

fn in_expression(place: Place) -> impl Fn(SfError) -> Failed {
    move |error| raised(Kind::Expression, place, error)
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
    let field = name
        .field
        .as_ref()
        .map_or(String::new(), |f| format!(".{f}"));
    let detail = format!("invalid identifier '{}{field}'", name.name);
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
        self.script(session, mode, StatementKind::Block, |session| {
            self.returned(session, sql, mode)
        })
    }

    /// Runs `script`, a block or the call of a procedure, as a statement of the session.
    fn script(
        &self,
        session: &mut Session,
        mode: Mode,
        kind: StatementKind,
        script: impl FnOnce(&mut Session) -> SfResult<Returned> + Send,
    ) -> Result<QueryOutcome, QueryError> {
        let query_id = session.next_id.take().unwrap_or_else(new_query_id);
        let began = (mode == Mode::Execute).then(|| self.begins(session));
        session.blocks += 1;
        let done = if session.blocks > DEEPEST {
            Err(SfError::new(
                "090235",
                "42601",
                "Stored procedure execution error: Stored procedure exceeds the maximum allowed number of recursive calls.",
            ))
        } else {
            stack::on_stack(stack::STATEMENT, || {
                script(session).map_err(|mut error: SfError| {
                    error.message = snowmock_sql::written_names(&error.message);
                    error
                })
            })
            .and_then(|returned| returned)
        };
        session.blocks -= 1;
        let done = match done {
            Ok(Returned { columns, rows }) => Ok(QueryOutcome {
                query_id,
                kind,
                columns,
                rows: match mode {
                    Mode::Execute => rows,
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
                statements: Vec::new(),
            }),
            Err(error) => Err(QueryError {
                error,
                query_id: Some(query_id),
                after_others: false,
            }),
        };
        if let Some(began) = began {
            self.results.keep(session, &done, self.clock.now());
            // Not what the last one in it was.
            session.naming = Naming::Takes;
            self.ran(session, began, &done);
        }
        done
    }

    fn returned(&self, session: &mut Session, sql: &str, mode: Mode) -> SfResult<Returned> {
        let mut block = script::block(sql)?;
        let mut run = Run::new(self, session);
        run.check(&mut block, &mut Vec::new(), BTreeMap::new())?;
        if mode == Mode::Describe {
            return Ok(Returned::value(Value::Null, TEXT));
        }
        Ok(run
            .run_all(&block)?
            .unwrap_or_else(|| Returned::value(Value::Null, TEXT)))
    }
}

impl<'a> Run<'a> {
    fn new(service: &'a Service, session: &'a mut Session) -> Self {
        Run {
            service,
            inside: session.txn.is_open(),
            session,
            scopes: Vec::new(),
            around: Vec::new(),
            taken: Vec::new(),
            declared: 0,
            affected: Affected::Nothing,
            loops: Vec::new(),
            outside: 0,
            made: 0,
            opened: false,
            returns: None,
            returns_something: false,
        }
    }

    /// Runs the whole block. What it returns, if anything.
    fn run_all(&mut self, block: &'a Block) -> SfResult<Option<Returned>> {
        let end = self.walk(block).map_err(SfError::from);
        if self.opened && self.session.txn.is_open() {
            // The session's store, which has its temporary tables too (#1614).
            let session = &*self.session;
            let by = crate::txn::By::nobody(&self.service.clock);
            let catalog = &self.service.catalog;
            let store = crate::txn::Recording::new(catalog, &session.txn, &session.temporary, by);
            session.txn.close(&store, &self.service.clock)?;
            // Whatever else went wrong (recorded), but for what snowmock doesn't have.
            return match end {
                Err(error) if error.code.starts_with("SNOWMOCK") => Err(error),
                _ => Err(incomplete_transaction()),
            };
        }
        Ok(match end? {
            End::Next | End::Leave { .. } => None,
            End::Return(returned) => Some(returned),
        })
    }
}

/// What Snowflake tells before a block runs: unknown names, names that are declared
/// twice, and variables without a type.
impl Run<'_> {
    /// `parameters` are those of the procedure that `block` is the body of: a variable of
    /// it can't have the same name.
    fn check(
        &mut self,
        block: &mut Block,
        types: &mut Types,
        parameters: BTreeMap<String, SfType>,
    ) -> SfResult<()> {
        types.push(Names {
            variables: parameters,
            ..Names::default()
        });
        for declared in &mut block.declared {
            self.declare(declared, types)?;
        }
        let own = types.last().map(|names| names.variables.clone());
        self.check_steps(&mut block.steps, types)?;
        if let (Some(names), Some(own)) = (types.last_mut(), own) {
            let all = std::mem::replace(&mut names.variables, own);
            names.hidden = all.into_keys().collect();
            names
                .hidden
                .retain(|name| !names.variables.contains_key(name));
            names.handles = true;
        }
        for handler in &mut block.handlers {
            for name in &handler.names {
                exception(name, types)?;
            }
            let outside = self.outside;
            if handler.goes_on {
                self.outside = self.loops.len();
            }
            self.check_branch(&mut handler.steps, types)?;
            self.outside = outside;
        }
        types.pop();
        Ok(())
    }

    /// The steps of a branch have a scope of their own.
    fn check_branch(&mut self, steps: &mut [Step], types: &mut Types) -> SfResult<()> {
        types.push(Names::default());
        self.check_steps(steps, types)?;
        types.pop();
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // one arm for each kind of step
    fn check_steps(&mut self, steps: &mut [Step], types: &mut Types) -> SfResult<()> {
        for step in steps {
            match step {
                Step::Let(declared) => self.declare(declared, types)?,
                Step::For {
                    name,
                    from,
                    to,
                    steps,
                    label,
                    ..
                } => {
                    self.check_names(from, types)?;
                    self.check_names(to, types)?;
                    types.push(Names {
                        variables: BTreeMap::from([(name.clone(), COUNTER)]),
                        counter: Some(name.clone()),
                        ..Names::default()
                    });
                    self.check_loop(steps, label.as_ref(), types)?;
                    types.pop();
                }
                Step::ForEach {
                    name,
                    values,
                    steps,
                    label,
                    ..
                } => {
                    types.push(Names {
                        variables: BTreeMap::from([(name.clone(), SfType::Variant)]),
                        ..Names::default()
                    });
                    self.check_names(values, types)?;
                    // The names in the body come first (recorded).
                    self.check_loop(steps, label.as_ref(), types)?;
                    let ty = self.raw_type(values, SfType::Variant, types)?;
                    if !matches!(
                        ty,
                        None | Some(SfType::Variant | SfType::Array | SfType::Object)
                    ) {
                        return Err(no_elements());
                    }
                    types.pop();
                }
                Step::ForRows {
                    name,
                    over,
                    steps,
                    label,
                    ..
                } => {
                    find_rows(over, types)?;
                    types.push(Names {
                        row: Some(name.clone()),
                        ..Names::default()
                    });
                    self.check_loop(steps, label.as_ref(), types)?;
                    types.pop();
                }
                Step::AssignRows { to, value } => {
                    find_rows(to, types)?;
                    self.check_steps(std::slice::from_mut(&mut **value), types)?;
                }
                Step::Open {
                    name, using: names, ..
                }
                | Step::Fetch {
                    name, into: names, ..
                } => {
                    find_rows(name, types)?;
                    for name in names {
                        type_of(name, types)?;
                    }
                }
                Step::Close { name, .. } => find_rows(name, types)?,
                Step::ReturnTable { name, .. } => {
                    find_rows(name, types)?;
                    self.returns_something = true;
                    if matches!(self.returns, Some(Returns::Value(_))) {
                        return Err(returns_other(name.place, "SCALAR", "TABLE"));
                    }
                }
                Step::Call { call, into, .. } => {
                    match &call.name_from {
                        Some(NameFrom::Variable(name)) => {
                            type_of(name, types)?;
                        }
                        Some(NameFrom::Session(name, at))
                            if !self.session.owners_rights
                                && !self.session.variables.contains_key(name) =>
                        {
                            return Err(at.missing_variable(name));
                        }
                        _ => {}
                    }
                    for (_, arg) in &call.args {
                        self.check_names(arg, types)?;
                    }
                    for name in into {
                        type_of(name, types)?;
                    }
                }
                Step::Loop {
                    condition,
                    steps,
                    until,
                    label,
                } => {
                    for condition in [condition, until].into_iter().flatten() {
                        self.check_names(condition, types)?;
                    }
                    self.check_loop(steps, label.as_ref(), types)?;
                }
                Step::Leave { label, place, .. } => {
                    if self.loops.is_empty() {
                        return Err(at("092208", "P0000", *place, " Break used outside of loop"));
                    }
                    if label.is_some() && !self.loops.contains(label) {
                        let label = label.as_deref().unwrap_or_default();
                        let detail = format!(" Label '{label}' not found");
                        return Err(at("092209", "P0000", *place, &detail));
                    }
                    let mut loops = self.loops.iter();
                    let of = loops.rposition(|name| label.is_none() || name == label);
                    if of.is_some_and(|of| of < self.outside) {
                        // An internal error on Snowflake (recorded).
                        return Err(SfError::not_supported(
                            "leaving a loop from a handler with CONTINUE inside it",
                        ));
                    }
                }
                Step::Assign { to, value, place } => {
                    type_of(to, types)?;
                    let mut scopes = types.iter().rev();
                    let owner = scopes.find(|names| names.variables.contains_key(&to.name));
                    if owner.is_some_and(|names| names.counter.as_ref() == Some(&to.name)) {
                        let detail =
                            format!(" Assignment to variable '{}' is not permitted.", to.name);
                        return Err(at("092237", "P0000", *place, &detail));
                    }
                    self.check_names(value, types)?;
                }
                Step::Return(value) => {
                    if let Some(value) = value {
                        self.returns_something = true;
                        if self.returns == Some(Returns::Table) {
                            return Err(returns_other(value.place, "TABLE", "SCALAR"));
                        }
                        self.check_names(value, types)?;
                    }
                }
                Step::Raise {
                    name: Some(name), ..
                } => exception(name, types)?,
                Step::Raise { name: None, place } => {
                    if !types.iter().any(|names| names.handles) {
                        let detail =
                            "RAISE without specifying exception only allowed inside a handler.";
                        return Err(at("092204", "P0000", *place, detail));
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
                Step::Block(block) => self.check(block, types, BTreeMap::new())?,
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

    fn check_loop(
        &mut self,
        steps: &mut [Step],
        label: Option<&String>,
        types: &mut Types,
    ) -> SfResult<()> {
        self.loops.push(label.cloned());
        self.check_branch(steps, types)?;
        self.loops.pop();
        Ok(())
    }

    fn check_names(&self, fragment: &Fragment, types: &Types) -> SfResult<()> {
        for name in &fragment.names {
            type_of(name, types)?;
        }
        for (name, at) in &fragment.session {
            // Reading one fails later in a procedure with its owner's rights.
            if !self.session.owners_rights && !self.session.variables.contains_key(name) {
                return Err(at.missing_variable(name));
            }
        }
        Ok(())
    }

    fn declare(&mut self, declared: &mut Declared, types: &mut Types) -> SfResult<()> {
        let declared = match declared {
            Declared::Variable(variable) => variable,
            Declared::Rows(rows) => {
                match &mut rows.source {
                    RowsSource::Statement(step) => {
                        self.check_steps(std::slice::from_mut(&mut **step), types)?;
                    }
                    RowsSource::Of(of) => find_rows(of, types)?,
                    RowsSource::Nothing | RowsSource::Query { .. } => {}
                }
                let Some(names) = types.last_mut() else {
                    return Err(SfError::internal("a block without a scope"));
                };
                let new = !names.variables.contains_key(&rows.name)
                    && !GIVEN.contains(&rows.name.as_str())
                    && names.rows.insert(rows.name.clone());
                return if new {
                    Ok(())
                } else {
                    Err(declared_twice(&rows.name, rows.place))
                };
            }
            Declared::Exception(exception) => {
                let name = &exception.name;
                let taken = [STATEMENT_ERROR, EXPRESSION_ERROR, "OTHER"].contains(&name.as_str());
                let new = types
                    .last_mut()
                    .is_some_and(|names| names.exceptions.insert(name.clone()));
                return if taken || !new {
                    Err(declared_twice(name, exception.place))
                } else {
                    Ok(())
                };
            }
        };
        let twice = types.last().is_some_and(|names| {
            names.variables.contains_key(&declared.name) || names.rows.contains(&declared.name)
        });
        if twice || GIVEN.contains(&declared.name.as_str()) {
            return Err(declared_twice(&declared.name, declared.place));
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
        if let Some(names) = types.last_mut() {
            names.variables.insert(declared.name.clone(), ty);
        }
        Ok(())
    }

    /// The type that a variable with this first value gets.
    fn type_of_expression(&mut self, value: &Fragment, types: &Types) -> SfResult<Option<SfType>> {
        if let Some(name) = value.variable() {
            return Ok(inferred(type_of(name, types)?));
        }
        let text = self.type_with(value, TEXT, types);
        if value.names.iter().all(|name| name.field.is_none()) {
            return text;
        }
        // A value of a row has no type before the block runs, and Snowflake takes it for
        // a whole number where that is possible: a variable that starts as `r.a + 1` is
        // `NUMBER(38,0)` whatever `r.a` is (recorded).
        let whole = self.type_with(value, SfType::INTEGER, types);
        match (text, whole) {
            // The value of the row decides nothing here, so the rest of the expression
            // does, as if it were a NULL: `COALESCE(r.a, 0)` is a number, and
            // `COALESCE(r.a, r.b)` has no type (recorded).
            (Ok(Some(TEXT)), Ok(Some(SfType::INTEGER))) => self.type_without_rows(value, types),
            (Ok(Some(SfType::Float)) | Err(_), Ok(Some(ty))) => Ok(Some(ty)),
            (text, _) => text,
        }
    }

    /// The type that a variable with this first value gets if each value of a row in it
    /// is a NULL.
    fn type_without_rows(&mut self, value: &Fragment, types: &Types) -> SfResult<Option<SfType>> {
        let mut binds = BTreeMap::new();
        let mut written = Vec::with_capacity(value.names.len());
        for name in &value.names {
            written.push(if name.field.is_some() {
                "NULL".to_string()
            } else {
                let ty = type_of(name, types)?;
                binds.insert(binds.len() + 1, Bind::typed(ty, Value::Null));
                "?".to_string()
            });
        }
        let sql = format!("SELECT ({}\n)", as_coalesce(&value.with(&written)));
        let out = self.statement(&sql, &binds, Mode::Describe)?;
        Ok(out.columns.first().and_then(|column| inferred(column.ty)))
    }

    /// The type that a variable with this first value gets if the values of rows in it
    /// have type `of_rows`.
    fn type_with(
        &mut self,
        value: &Fragment,
        of_rows: SfType,
        types: &Types,
    ) -> SfResult<Option<SfType>> {
        Ok(self.raw_type(value, of_rows, types)?.and_then(inferred))
    }

    /// The type of the expression `value`, with `of_rows` for the values of rows.
    fn raw_type(
        &mut self,
        value: &Fragment,
        of_rows: SfType,
        types: &Types,
    ) -> SfResult<Option<SfType>> {
        let mut binds = BTreeMap::new();
        for (n, name) in (1..).zip(&value.names) {
            let ty = match type_of(name, types)? {
                _ if name.field.is_some() => of_rows,
                ty => ty,
            };
            binds.insert(n, Bind::typed(ty, Value::Null));
        }
        let out = self.statement(&select(value), &binds, Mode::Describe)?;
        Ok(out.columns.first().map(|column| column.ty))
    }
}

/// `SELECT (<expression>)`; the bracket is on a line of its own, behind a comment.
fn select(expression: &Fragment) -> String {
    format!("SELECT ({}\n)", expression.text)
}

/// Snowflake's error for a `RETURN` of the other kind than the procedure declares.
fn returns_other(place: Place, declared: &str, actual: &str) -> SfError {
    let detail = format!(
        " Declared return type '{declared}' is incompatible with actual return type '{actual}'"
    );
    at("092225", "P0000", place, &detail)
}

/// Snowflake's error for a session variable where the owner's rights hold.
fn not_the_owners(name: &str) -> SfError {
    SfError::new(
        "090244",
        "42601",
        format!(
            "Use of session variable '${name}' is not allowed in owners rights stored procedure"
        ),
    )
}

/// The scope of one round of a `FOR` over an array or an object.
fn element_scope(name: &str, item: Item) -> Scope {
    let mut scope = Scope::default();
    let variable = Variable {
        ty: SfType::Variant,
        value: item.value,
        // `RETURN v` and `USING (v)` pass a text on as it is (recorded).
        first: item.text.map(|text| (Value::Text(text), TEXT)),
        element: Some(Element {
            unread: item.unread,
        }),
    };
    scope.variables.insert(name.to_string(), variable);
    scope
}

/// Snowflake's error for a `FOR` over what is neither an array nor an object.
fn no_elements() -> SfError {
    SfError::new(
        "092234",
        "P0000",
        "Expression in variant for loop does not evaluate to an array or an object",
    )
}

/// Snowflake's error for a variable that a statement can't take.
fn not_set(name: &str) -> SfError {
    SfError::new(
        "002049",
        "42601",
        format!(
            "SQL compilation error: error line 1 at position 0\nBind variable {} not set.",
            if name == "?" {
                name.to_string()
            } else {
                format!(":{}", name.to_lowercase())
            }
        ),
    )
}

/// `text` behind the white space and comments that it starts with.
fn past_comments(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        let end = if let Some(rest) = text.strip_prefix("/*") {
            rest.find("*/").map(|at| at + 4)
        } else if text.starts_with("--") || text.starts_with("//") {
            text.find('\n')
        } else {
            return text;
        };
        text = end.map_or("", |end| &text[end..]);
    }
}

/// `text` with `COALESCE` for `NVL` and `IFNULL`, which the engine types as a boolean
/// where both values are NULL.
fn as_coalesce(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let word = rest.find(|c| !is_name(c)).unwrap_or(rest.len());
        if word == 0 {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let (name, after) = rest.split_at(word);
        let is_nvl = name.eq_ignore_ascii_case("NVL") || name.eq_ignore_ascii_case("IFNULL");
        if is_nvl && past_comments(after).starts_with('(') {
            out.push_str("COALESCE");
        } else {
            out.push_str(name);
        }
        rest = after;
    }
    out
}

fn declared_twice(name: &str, place: Place) -> SfError {
    let detail = format!(" Variable with name '{name}' declared twice.");
    at("092210", "P0000", place, &detail)
}

fn find(types: &Types, name: &str) -> Option<SfType> {
    let mut scopes = types.iter().rev();
    scopes.find_map(|names| names.variables.get(name)).copied()
}

/// Fails unless there is a cursor or `RESULTSET` of this name.
fn find_rows(name: &Reference, types: &Types) -> SfResult<()> {
    for names in types.iter().rev() {
        if names.rows.contains(&name.name) {
            return Ok(());
        }
        if names.variables.contains_key(&name.name) {
            break;
        }
    }
    Err(unknown(name))
}

fn type_of(name: &Reference, types: &Types) -> SfResult<SfType> {
    if name.field.is_some() {
        // Its columns are known when the loop runs.
        let is_row = types
            .iter()
            .any(|names| names.row.as_ref() == Some(&name.name));
        return if is_row {
            Ok(SfType::Variant)
        } else {
            Err(unknown(name))
        };
    }
    match name.name.as_str() {
        ROW_COUNT | FOUND | NOT_FOUND => return Ok(TEXT),
        CODE => return Ok(SfType::INTEGER),
        MESSAGE | STATE if types.iter().any(|names| names.handles) => return Ok(TEXT),
        _ => {}
    }
    for names in types.iter().rev() {
        if let Some(ty) = names.variables.get(&name.name) {
            return Ok(*ty);
        }
        if names.row.as_ref() == Some(&name.name) || names.rows.contains(&name.name) {
            return Err(SfError::not_supported(format!(
                "{} as a value: a row, a cursor or a RESULTSET",
                name.name
            )));
        }
        if names.hidden.contains(&name.name) {
            return Err(SfError::not_supported(format!(
                "reading {}, which a LET of the block made, in a handler of it",
                name.name
            )));
        }
    }
    Err(unknown(name))
}

/// Fails unless there is an exception of this name.
fn exception(name: &Reference, types: &Types) -> SfResult<()> {
    let is_known = [STATEMENT_ERROR, EXPRESSION_ERROR].contains(&name.name.as_str())
        || types
            .iter()
            .any(|names| names.exceptions.contains(&name.name));
    if is_known { Ok(()) } else { Err(unknown(name)) }
}

impl<'a> Run<'a> {
    fn walk(&mut self, block: &'a Block) -> Ran<End> {
        self.scopes.push(Scope::default());
        let end = self.walk_in_scope(block);
        self.scopes.pop();
        end
    }

    fn walk_in_scope(&mut self, block: &'a Block) -> Ran<End> {
        // The block's own handlers aren't for these (recorded).
        for declared in &block.declared {
            match self.declare_now(declared) {
                Err(Failed::Raised(raised)) => match self.go_on(raised)? {
                    End::Next => {}
                    end => return Ok(end),
                },
                other => other?,
            }
        }
        self.around.push(Around {
            handlers: &block.handlers,
            scopes: self.scopes.len(),
        });
        let end = self.steps(&block.steps);
        self.around.pop();
        let raised = match end {
            Err(Failed::Raised(raised)) => raised,
            other => return other,
        };
        let is_ours = raised.outside.is_none_or(|count| self.around.len() < count);
        let scopes = self.scopes.len();
        let handler = is_ours.then(|| self.handler(&block.handlers, scopes, &raised));
        match handler.flatten() {
            Some(handler) => self.handle(handler, *raised),
            None => Err(Failed::Raised(raised)),
        }
    }

    /// The first of `handlers` that takes `raised`. Its names are those of the first
    /// `scopes` scopes.
    fn handler(
        &self,
        handlers: &'a [Handler],
        scopes: usize,
        raised: &Raised,
    ) -> Option<&'a Handler> {
        handlers.iter().find(|handler| {
            handler.names.is_empty()
                || handler.names.iter().any(|name| match &raised.kind {
                    Kind::Statement => name.name == STATEMENT_ERROR,
                    Kind::Expression => name.name == EXPRESSION_ERROR,
                    Kind::Own(_, number) => self
                        .exception(&name.name, scopes)
                        .is_some_and(|(own, _)| own == number),
                })
        })
    }

    fn exception(&self, name: &str, scopes: usize) -> Option<&(usize, ExceptionDeclaration)> {
        let mut scopes = self.scopes.iter().take(scopes).rev();
        scopes.find_map(|scope| scope.exceptions.get(name))
    }

    fn handle(&mut self, handler: &'a Handler, raised: Raised) -> Ran<End> {
        self.taken.push(raised);
        let end = self.branch(&handler.steps);
        self.taken.pop();
        end
    }

    /// Asks the blocks around a step that failed for a handler with `CONTINUE`: then
    /// the step after it is next.
    fn go_on(&mut self, raised: Box<Raised>) -> Ran<End> {
        let count = raised.outside.unwrap_or(usize::MAX).min(self.around.len());
        let found = (0..count).rev().find_map(|at| {
            let around = &self.around[at];
            self.handler(around.handlers, around.scopes, &raised)
                .map(|handler| (at, handler))
        });
        let Some((at, handler)) = found.filter(|(_, handler)| handler.goes_on) else {
            return Err(Failed::Raised(raised));
        };
        // The handler is in its block's scope, and none for what fails in itself.
        let scopes = self.scopes.split_off(self.around[at].scopes);
        let around = self.around.split_off(at);
        let end = self.handle(handler, *raised);
        self.scopes.extend(scopes);
        self.around.extend(around);
        end.map_err(|failed| match failed {
            Failed::Raised(mut raised) => {
                raised.outside = Some(raised.outside.map_or(at, |count| count.min(at)));
                Failed::Raised(raised)
            }
            fatal @ Failed::Fatal(_) => fatal,
        })
    }

    fn branch(&mut self, steps: &'a [Step]) -> Ran<End> {
        self.scopes.push(Scope::default());
        let end = self.steps(steps);
        self.scopes.pop();
        end
    }

    fn steps(&mut self, steps: &'a [Step]) -> Ran<End> {
        for step in steps {
            self.count_step()?;
            let end = match self.step(step) {
                Err(Failed::Raised(raised)) => self.go_on(raised)?,
                other => other?,
            };
            if !matches!(end, End::Next) {
                return Ok(end);
            }
        }
        Ok(End::Next)
    }

    fn count_step(&mut self) -> SfResult<()> {
        self.made += 1;
        if self.made > MOST_STEPS {
            return Err(SfError::not_supported(format!(
                "a block that makes more than {MOST_STEPS} steps"
            )));
        }
        Ok(())
    }

    /// One round of a loop: `None` if the loop goes on.
    fn round(&mut self, steps: &'a [Step], label: Option<&String>) -> Ran<Option<End>> {
        self.count_step()?;
        Ok(match self.branch(steps)? {
            End::Next => None,
            End::Leave { label: to, goes_on } if to.is_none() || to.as_ref() == label => {
                (!goes_on).then_some(End::Next)
            }
            end => Some(end),
        })
    }

    fn is_met(&mut self, condition: &Fragment) -> Ran<bool> {
        let (value, _) = self
            .evaluated(&select(condition), condition)
            .map_err(in_expression(condition.place))?;
        Ok(is_true(&value))
    }

    /// A bound of a `FOR`. No handler takes an error in one (recorded).
    fn bound(&mut self, bound: &Fragment, place: Place) -> Ran<Bound> {
        let value = self.evaluated(&select(bound), bound);
        let found = match value {
            Err(error) if error.code.starts_with("SNOWMOCK") => return Err(error.into()),
            Err(_) => None,
            Ok((value, _)) => Bound::of(&value),
        };
        found.ok_or_else(|| {
            let failed = in_statement(place)(SfError::new(
                "092235",
                "P0000",
                "Expressions in range for loop do not evaluate to numbers",
            ));
            Failed::Fatal(failed.into())
        })
    }

    fn count_through(
        &mut self,
        (name, reverse, label): (&str, bool, Option<&String>),
        (from, to): (&Fragment, &Fragment),
        steps: &'a [Step],
        place: Place,
    ) -> Ran<End> {
        let (first, last) = (self.bound(from, place)?, self.bound(to, place)?);
        if reverse && !(first.is_whole && last.is_whole) {
            let error = SfError::not_supported("FOR … IN REVERSE with a bound that isn't whole");
            return Err(error.into());
        }
        let (mut at, end) = if reverse {
            (last.below, first.below)
        } else {
            (first.nearest, last.below)
        };
        while if reverse { at >= end } else { at <= end } {
            if at.abs() > 999_999_999 {
                return Err(in_expression(from.place)(SfError::new(
                    "100046",
                    "22003",
                    format!("Number out of representable range: type {COUNTER}, value {at}"),
                )));
            }
            let mut scope = Scope::default();
            let counter = Variable {
                ty: COUNTER,
                value: whole(at),
                // Recorded: `RETURN i` gives a text.
                first: Some((Value::text(at.to_string()), TEXT)),
                element: None,
            };
            scope.variables.insert(name.to_string(), counter);
            self.scopes.push(scope);
            let end = self.round(steps, label);
            self.scopes.pop();
            if let Some(end) = end? {
                return Ok(end);
            }
            at += if reverse { -1 } else { 1 };
        }
        Ok(End::Next)
    }

    fn declare_now(&mut self, declared: &'a Declared) -> Ran<()> {
        match declared {
            Declared::Variable(variable) => self.set_first(variable),
            Declared::Rows(rows) => self.hold(rows),
            Declared::Exception(exception) => {
                self.declared += 1;
                let numbered = (self.declared, exception.clone());
                if let Some(scope) = self.scopes.last_mut() {
                    scope.exceptions.insert(exception.name.clone(), numbered);
                }
                Ok(())
            }
        }
    }

    /// Declares a cursor or `RESULTSET`.
    fn hold(&mut self, declared: &'a RowsDeclaration) -> Ran<()> {
        let mut held = Held {
            source: declared.source.clone(),
            is_open: false,
            rows: Rc::default(),
        };
        let mut done = Ok(());
        match &declared.source {
            RowsSource::Of(of) => held.rows = Rc::clone(&self.held(of)?.rows),
            RowsSource::Statement(step) => match self.answer(step) {
                Ok(rows) => *held.rows.borrow_mut() = Some(rows),
                Err(failed) => done = Err(failed),
            },
            RowsSource::Nothing | RowsSource::Query { .. } => {}
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.rows.insert(declared.name.clone(), held);
        }
        done
    }

    fn held(&mut self, name: &Reference) -> SfResult<&mut Held> {
        let mut scopes = self.scopes.iter_mut().rev();
        scopes
            .find_map(|scope| scope.rows.get_mut(&name.name))
            .ok_or_else(|| unknown(name))
    }

    /// Runs the statement of a `RESULTSET`.
    fn answer(&mut self, step: &Step) -> Ran<Answer> {
        let out = match step {
            Step::Sql { statement, .. } => self.sql_answer(statement)?,
            Step::Execute { text, using, place } => self.execute(text, using, *place)?,
            Step::Call { call, place, .. } => self.call(call).map_err(in_statement(*place))?,
            _ => return Err(SfError::internal("the value of a RESULTSET").into()),
        };
        Ok(Answer {
            columns: out.columns.into(),
            rows: out.rows,
            at: 0,
        })
    }

    fn open(&mut self, name: &Reference, using: &[Reference], place: Place) -> Ran<()> {
        let failed = in_statement(place);
        let held = self.held(name)?.clone();
        if held.is_open {
            return Err(failed(SfError::new(
                "092215",
                "P0000",
                format!(
                    "Stored procedure execution error: CURSOR '{}' is already open.",
                    name.name
                ),
            )));
        }
        if let RowsSource::Query { text, variable } = &held.source {
            if let Some(variable) = variable {
                return Err(failed(not_set(variable)));
            }
            let binds = self.texts(using)?;
            let out = self.run(text, &binds).map_err(&failed)?;
            *held.rows.borrow_mut() = Some(Answer {
                columns: out.columns.into(),
                rows: out.rows,
                at: 0,
            });
        } else if held.rows.borrow().is_none() {
            return Err(uninitialized(name, place));
        }
        self.held(name)?.is_open = true;
        Ok(())
    }

    fn close(&mut self, name: &Reference, place: Place) -> Ran<()> {
        let held = self.held(name)?;
        if !held.is_open {
            return Err(in_statement(place)(not_open(name)));
        }
        held.is_open = false;
        if matches!(held.source, RowsSource::Query { .. }) {
            *held.rows.borrow_mut() = None;
        }
        Ok(())
    }

    /// The next row of a cursor or `RESULTSET`, with its columns.
    fn next(&mut self, name: &Reference) -> SfResult<Option<NextRow>> {
        let held = Rc::clone(&self.held(name)?.rows);
        let mut held = held.borrow_mut();
        Ok(held.as_mut().and_then(|rows| {
            let row = rows.rows.get(rows.at)?.clone();
            rows.at += 1;
            Some((Rc::clone(&rows.columns), row))
        }))
    }

    fn fetch(&mut self, name: &Reference, into: &[Reference]) -> Ran<()> {
        if !self.held(name)?.is_open {
            // Not worded as an uncaught exception (recorded).
            return Err(not_open(name).into());
        }
        let Some((columns, row)) = self.next(name)? else {
            for to in into {
                self.assign(to, Value::Null, Some(TEXT))?;
            }
            return Ok(());
        };
        // Those that have no column stay as they are (recorded).
        for ((to, value), column) in into.iter().zip(row).zip(columns.iter()) {
            let ty = self.declared_variable(to)?.ty;
            let value = self
                .converted(value, column.ty, ty)
                .map_err(in_expression(name.place))?;
            self.assign(to, value, None)?;
        }
        Ok(())
    }

    /// Runs `x := x || …` by adding to the text that `x` has, where computing it anew
    /// would copy the whole text in each round of a loop. `false` if it has to be
    /// computed like any other value.
    fn appended(&mut self, to: &Reference, value: &Fragment) -> bool {
        let Some(mut at) = value.simple.as_ref() else {
            return false;
        };
        // What is behind the variable, from the right.
        let mut parts = Vec::new();
        while let Simple::Two(left, Operator::Concat, right) = at {
            parts.push(&**right);
            at = left;
        }
        let is_target = |n: &usize| {
            let name = value.names.get(*n);
            name.is_some_and(|name| name.name == to.name && name.field.is_none())
        };
        if parts.is_empty() || !matches!(at, Simple::Name(n) if is_target(n)) {
            return false;
        }
        let mut added = String::new();
        for part in parts.into_iter().rev() {
            let plain = match part {
                Simple::Name(n) => !is_target(n),
                Simple::Text(_) | Simple::Number(_) => true,
                _ => false,
            };
            let found = plain.then(|| {
                simple::value(part, &|n| {
                    let variable = self.variable(value.names.get(n)?).ok()?;
                    Some((variable.value, variable.ty))
                })
            });
            let Some(text) = found.flatten().and_then(simple::appendable) else {
                return false;
            };
            added.push_str(&text);
        }
        let mut scopes = self.scopes.iter_mut().rev();
        let Some(variable) = scopes.find_map(|scope| scope.variables.get_mut(&to.name)) else {
            return false;
        };
        // A text of as many bytes as the type has characters fits; the usual way counts
        // them where it may not.
        match (&mut variable.value, variable.ty) {
            (Value::Text(text), SfType::Varchar { length })
                if text.len() + added.len()
                    <= simple::LONGEST.min(usize::try_from(length).unwrap_or(0)) =>
            {
                text.push_str(&added);
                variable.first = None;
                true
            }
            _ => false,
        }
    }

    fn for_rows(
        &mut self,
        (name, label): (&str, Option<&String>),
        over: &Reference,
        steps: &'a [Step],
        place: Place,
    ) -> Ran<End> {
        let held = self.held(over)?;
        if held.source.is_cursor() {
            if !held.is_open {
                self.open(over, &[], place)?;
            }
        } else if held.rows.borrow().is_none() {
            return Err(uninitialized(over, place));
        }
        let rows = Rc::clone(&self.held(over)?.rows);
        while self.next(over)?.is_some() {
            self.scopes.push(Scope {
                row: Some(Row {
                    name: name.to_string(),
                    of: Rc::clone(&rows),
                }),
                ..Scope::default()
            });
            let end = self.round(steps, label);
            self.scopes.pop();
            if let Some(end) = end? {
                return Ok(end);
            }
        }
        Ok(End::Next)
    }

    fn for_each(
        &mut self,
        (name, label): (&str, Option<&String>),
        values: &Fragment,
        steps: &'a [Step],
        place: Place,
    ) -> Ran<End> {
        // The expression reads the new variable, which is NULL (recorded).
        self.scopes.push(element_scope(name, Item::null()));
        let items = self.elements(values, place);
        self.scopes.pop();
        for item in items? {
            self.scopes.push(element_scope(name, item));
            let end = self.round(steps, label);
            self.scopes.pop();
            if let Some(end) = end? {
                return Ok(end);
            }
        }
        Ok(End::Next)
    }

    /// What a `FOR` over the array or object `values` has in each round (all recorded).
    fn elements(&mut self, values: &Fragment, place: Place) -> Ran<Vec<Item>> {
        let (value, _) = self
            .evaluated(&select(values), values)
            .map_err(in_expression(values.place))?;
        // An array or object is its JSON here, which is taken apart without the
        // engine: that would copy all of it for each element.
        let read = match &value {
            Value::Text(text) => json::parse(text, Duplicates::KeepLast)?,
            _ => None,
        };
        match read {
            Some(Json::Array(items)) => Ok(items.into_iter().map(Item::of).collect()),
            // One round for each key, without a value.
            Some(Json::Object(pairs)) => Ok(pairs.iter().map(|_| Item::null()).collect()),
            _ => Err(in_statement(place)(no_elements())),
        }
    }

    fn return_table(&mut self, name: &Reference, from_cursor: bool) -> Ran<End> {
        let held = self.held(name)?;
        if from_cursor && !held.is_open {
            return Err(not_open(name).into());
        }
        match held.rows.borrow().as_ref() {
            Some(rows) => Ok(End::Return(Returned {
                columns: rows.columns.to_vec(),
                rows: rows.rows.clone(),
            })),
            None => Err(uninitialized(name, name.place)),
        }
    }

    fn raise(&self, name: Option<&Reference>, place: Place) -> Failed {
        let Some(name) = name else {
            return match self.taken.last() {
                Some(raised) => Failed::Raised(Box::new(Raised {
                    outside: None,
                    ..raised.clone()
                })),
                None => SfError::internal("RAISE outside a handler").into(),
            };
        };
        let (kind, number, message) = match name.name.as_str() {
            STATEMENT_ERROR => (Kind::Statement, -20_000, None),
            EXPRESSION_ERROR => (Kind::Expression, -20_000, None),
            own => match self.exception(own, self.scopes.len()) {
                Some((id, exception)) => (
                    Kind::Own(own.to_string(), *id),
                    exception.number,
                    exception.message.clone(),
                ),
                None => return unknown(name).into(),
            },
        };
        Failed::Raised(Box::new(Raised {
            kind,
            place,
            code: number.to_string(),
            sqlstate: "P0001".to_string(),
            message,
            outside: None,
        }))
    }

    #[allow(clippy::too_many_lines)] // one arm for each kind of step
    fn step(&mut self, step: &'a Step) -> Ran<End> {
        // Between two steps a block can be cancelled, also one that only goes around in a
        // loop.
        self.session.between_statements()?;
        match step {
            Step::Let(declared) => self.declare_now(declared)?,
            Step::For {
                name,
                reverse,
                from,
                to,
                steps,
                label,
                place,
            } => {
                let what = (name.as_str(), *reverse, label.as_ref());
                return self.count_through(what, (from, to), steps, *place);
            }
            Step::Loop {
                condition,
                steps,
                until,
                label,
            } => loop {
                if let Some(condition) = condition
                    && !self.is_met(condition)?
                {
                    return Ok(End::Next);
                }
                if let Some(end) = self.round(steps, label.as_ref())? {
                    return Ok(end);
                }
                if let Some(until) = until
                    && self.is_met(until)?
                {
                    return Ok(End::Next);
                }
            },
            Step::Leave { label, goes_on, .. } => {
                return Ok(End::Leave {
                    label: label.clone(),
                    goes_on: *goes_on,
                });
            }
            Step::ForEach {
                name,
                values,
                steps,
                label,
                place,
            } => return self.for_each((name, label.as_ref()), values, steps, *place),
            Step::ForRows {
                name,
                over,
                steps,
                label,
                place,
            } => return self.for_rows((name, label.as_ref()), over, steps, *place),
            Step::AssignRows { to, value } => {
                let rows = self.answer(value)?;
                // A cursor for it has the new rows too.
                *self.held(to)?.rows.borrow_mut() = Some(rows);
            }
            Step::Call { call, into, place } => {
                let out = self.call(call).map_err(in_statement(*place))?;
                self.into(out, into, *place)?;
            }
            Step::Open { name, using, place } => self.open(name, using, *place)?,
            Step::Fetch { name, into } => self.fetch(name, into)?,
            Step::Close { name, place } => self.close(name, *place)?,
            Step::ReturnTable { name, from_cursor } => {
                return self.return_table(name, *from_cursor);
            }
            Step::Raise { name, place } => return Err(self.raise(name.as_ref(), *place)),
            Step::Assign { to, value, .. } => {
                if self.appended(to, value) {
                    return Ok(End::Next);
                }
                let ty = self.declared_variable(to)?.ty;
                let failed = in_expression(value.place);
                let (new, own) = self.evaluated(&select(value), value).map_err(&failed)?;
                let new = self.converted(new, own, ty).map_err(&failed)?;
                self.assign(to, new, None)?;
            }
            Step::Return(None) => {
                return Ok(End::Return(Returned::value(Value::Null, TEXT)));
            }
            Step::Return(Some(value)) => return self.returns(value).map(End::Return),
            Step::Nothing => {}
            Step::If {
                branches,
                otherwise,
            } => {
                for (condition, steps) in branches {
                    if self.is_met(condition)? {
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
            Step::Execute { text, using, place } => {
                self.execute(text, using, *place)?;
            }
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

    fn returns(&mut self, value: &Fragment) -> Ran<Returned> {
        let place = value.place;
        let (value, ty) = match value.variable() {
            Some(name) if name.name == ROW_COUNT => match self.count()? {
                Some(rows) => (whole(rows), SfType::INTEGER),
                None => (Value::Null, TEXT),
            },
            Some(name) if name.name == CODE => {
                let code = variables::text(&self.variable(name)?.value);
                (Value::opt_text(code), TEXT)
            }
            Some(name) => {
                if let Some(first) = self.declared_variable(name)?.first {
                    first
                } else {
                    let variable = self.variable(name).map_err(in_expression(value.place))?;
                    (variable.value, variable.ty)
                }
            }
            None => self
                .evaluated(&select(value), value)
                .map_err(in_expression(value.place))?,
        };
        let (value, ty) = match self.returns {
            Some(Returns::Value(declared)) => {
                let value = self
                    .converted(value, ty, declared)
                    .map_err(in_expression(place))?;
                (value, declared)
            }
            _ => (value, ty),
        };
        let ty = match ty {
            SfType::Varchar { .. } => TEXT,
            other => other,
        };
        Ok(Returned::value(value, ty))
    }

    /// Makes a variable and gives it its first value.
    fn set_first(&mut self, declared: &Declaration) -> Ran<()> {
        let Some(ty) = declared.ty else {
            return Err(SfError::internal("a variable without a type").into());
        };
        let mut variable = Variable {
            ty,
            value: Value::Null,
            first: None,
            element: None,
        };
        let done = match &declared.value {
            Some(value) => self.first_value(value, declared.is_inferred, &mut variable),
            None => Ok(()),
        };
        // It is there, and NULL, also if its value failed: a handler can go on.
        if let Some(scope) = self.scopes.last_mut() {
            scope.variables.insert(declared.name.clone(), variable);
        }
        done
    }

    fn first_value(
        &mut self,
        value: &Fragment,
        is_inferred: bool,
        variable: &mut Variable,
    ) -> Ran<()> {
        let failed = in_expression(value.place);
        let (first, own) = self.evaluated(&select(value), value).map_err(&failed)?;
        // Taken for a whole number, and a date after all: `r.d + 1`.
        if is_inferred
            && variable.ty == SfType::INTEGER
            && !matches!(
                own,
                SfType::Number { .. } | SfType::Float | SfType::Varchar { .. }
            )
            && first != Value::Null
        {
            variable.ty = own;
        }
        let converted = self
            .converted(first.clone(), own, variable.ty)
            .map_err(&failed)?;
        variable.value = converted;
        variable.first = is_inferred.then_some((first, own));
        Ok(())
    }

    fn assign(&mut self, to: &Reference, value: Value, first: Option<SfType>) -> SfResult<()> {
        let variable = self
            .scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.variables.get_mut(&to.name))
            .ok_or_else(|| unknown(to))?;
        if let Some(element) = &mut variable.element {
            element.unread = None;
        }
        variable.first = first.map(|ty| (value.clone(), ty));
        variable.value = value;
        Ok(())
    }

    /// The variable that `name` reads.
    fn variable(&self, name: &Reference) -> SfResult<Variable> {
        let found = self.declared_variable(name)?;
        match found
            .element
            .as_ref()
            .and_then(|element| element.unread.as_ref())
        {
            Some(error) => Err(error.clone()),
            None => Ok(found),
        }
    }

    /// Fails for a variable of a `FOR` over an array or an object among the binds of a
    /// statement: it isn't set there (recorded).
    fn no_elements_bound(&self, names: &[Reference]) -> SfResult<()> {
        for name in names.iter().filter(|name| name.field.is_none()) {
            if self.declared_variable(name)?.element.is_some() {
                return Err(not_set(&name.name));
            }
        }
        Ok(())
    }

    /// The variable of `name`, also if it can't be read.
    fn declared_variable(&self, name: &Reference) -> SfResult<Variable> {
        let text = |value: Option<String>| Variable {
            ty: TEXT,
            value: Value::opt_text(value),
            first: None,
            element: None,
        };
        let found = |yes: bool| Some(yes.to_string());
        if let Some(field) = &name.field {
            let mut scopes = self.scopes.iter().rev();
            let row = scopes
                .find_map(|scope| scope.row.as_ref().filter(|row| row.name == name.name))
                .ok_or_else(|| unknown(name))?;
            let rows = row.of.borrow();
            let found = rows.as_ref().and_then(|rows| {
                let at = rows.columns.iter().position(|c| c.name == *field)?;
                let row = rows.rows.get(rows.at.checked_sub(1)?)?;
                Some((rows.columns.get(at)?.ty, row.get(at)?.clone()))
            });
            let Some((ty, value)) = found else {
                return Err(SfError::new(
                    "100183",
                    "P0000",
                    format!("Given column name/index does not exist: {field}"),
                ));
            };
            return Ok(Variable {
                ty,
                value,
                first: None,
                element: None,
            });
        }
        // These are texts, whatever they look like (recorded).
        Ok(match name.name.as_str() {
            CODE => Variable {
                ty: SfType::INTEGER,
                value: (self.taken.last())
                    .and_then(|raised| raised.code.parse().ok())
                    .map_or(Value::Null, whole),
                first: None,
                element: None,
            },
            MESSAGE => text(self.taken.last().and_then(|raised| raised.message.clone())),
            STATE => text(self.taken.last().map(|raised| raised.sqlstate.clone())),
            ROW_COUNT => text(self.count()?.map(|rows| rows.to_string())),
            FOUND => text(self.count()?.and_then(|rows| found(rows > 0))),
            NOT_FOUND => text(self.count()?.and_then(|rows| found(rows == 0))),
            other => self
                .scopes
                .iter()
                .rev()
                .find_map(|scope| scope.variables.get(other))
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
                if let (Some(offset), Value::Number { unscaled, scale: 0 }) =
                    (name.offsets, &variable.value)
                {
                    snowmock_sql::check_row_count_variable(offset, &name.name, *unscaled)?;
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
        let called = service.with_called_tables(session, sql, mode)?;
        let sql = called.as_deref().unwrap_or(sql);
        // A query in an expression can name a table by a variable. A description has no
        // values to take a name from.
        let named = match mode {
            Mode::Execute => stage_exec::named(sql, binds, &session.variables)?,
            Mode::Describe => None,
        };
        let (sql, binds) = match &named {
            Some((sql, binds)) => (sql.as_str(), binds),
            None => (sql, binds),
        };
        stack::on_stack(snowmock_sql::stack_size(sql), || {
            service.statement(session, sql, binds, mode, None)
        })?
        .map_err(|failed| failed.error)
    }

    /// The value of the query `sql`, which has `expression` in it.
    fn evaluated(&mut self, sql: &str, expression: &Fragment) -> SfResult<(Value, SfType)> {
        if self.session.owners_rights
            && let Some((name, _)) = expression.session.first()
        {
            return Err(not_the_owners(name));
        }
        if let Some(simple) = &expression.simple
            && let Some(value) = simple::value(simple, &|name| {
                let variable = self.variable(expression.names.get(name)?).ok()?;
                Some((variable.value, variable.ty))
            })
        {
            return Ok(value);
        }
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
        if let Some(value) = rescaled(&value, to) {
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

    /// The values of one column, of type `from`, as [`Self::converted`] makes each. Those
    /// that need the engine share queries, which would else take seconds for thousands.
    fn converted_column(
        &mut self,
        mut values: Vec<Value>,
        from: SfType,
        to: SfType,
    ) -> SfResult<Vec<Value>> {
        // What the engine casts as it is; the others go one by one.
        let shares = |value: &Value| {
            from != to
                && *value != Value::Null
                && rescaled(value, to).is_none()
                && !matches!(value, Value::Boolean(_) | Value::Binary(_))
                && !matches!(to, SfType::Varchar { .. } | SfType::Binary { .. })
                && !(from == SfType::Date || to == SfType::Date)
        };
        let places: Vec<usize> = (0..values.len())
            .filter(|at| shares(&values[*at]))
            .collect();
        for chunk in places.chunks(VALUES_IN_A_QUERY) {
            let rows = (0..chunk.len()).map(|n| format!("({n}, ?)"));
            let sql = format!(
                "SELECT CAST(column2 AS {to}) FROM VALUES {} ORDER BY column1",
                rows.collect::<Vec<_>>().join(", ")
            );
            let binds = (1..)
                .zip(chunk)
                .map(|(n, at)| (n, Bind::typed(from, values[*at].clone())))
                .collect();
            let out = self.statement(&sql, &binds, Mode::Execute)?;
            if out.rows.len() != chunk.len() {
                return Err(SfError::internal("the values of a converted column"));
            }
            for (at, row) in chunk.iter().zip(out.rows) {
                values[*at] = row.into_iter().next().unwrap_or(Value::Null);
            }
        }
        for (at, value) in values.iter_mut().enumerate() {
            if places.binary_search(&at).is_err() {
                *value = self.converted(std::mem::replace(value, Value::Null), from, to)?;
            }
        }
        Ok(values)
    }

    fn execute(&mut self, text: &Fragment, using: &[Reference], place: Place) -> Ran<QueryOutcome> {
        let (value, _) = self
            .evaluated(&select(text), text)
            .map_err(in_expression(text.place))?;
        let sql = match variables::text(&value) {
            Some(sql) if !sql.is_empty() => sql,
            _ => return Err(in_statement(place)(crate::immediate::empty())),
        };
        let behind_comments = snowmock_sql::script::without_leading_comments(&sql);
        snowmock_sql::script::empty_statement_first(behind_comments)
            .map_err(in_statement(place))?;
        // Snowflake names the `?` of the text and not the variable (recorded).
        self.no_elements_bound(using)
            .map_err(|_| in_statement(place)(not_set("?")))?;
        let binds = self.texts(using)?;
        self.run(&sql, &binds).map_err(in_statement(place))
    }

    /// The variables of a `USING`.
    fn texts(&self, using: &[Reference]) -> Ran<BTreeMap<usize, Bind>> {
        let mut binds = BTreeMap::new();
        for (n, name) in (1..).zip(using) {
            // The values are texts in the statement (recorded).
            let found = self.declared_variable(name)?;
            let value = match found.first {
                // A loop's text is passed on as it is (recorded).
                Some((text, _)) if found.element.is_some() => text,
                _ => {
                    self.variable(name)
                        .map_err(in_expression(name.place))?
                        .value
                }
            };
            let text = match value {
                Value::Boolean(yes) => Some(yes.to_string()),
                Value::TimestampNtz(nanos) => Some(snowmock_core::civil::timestamp_text(nanos)),
                Value::TimestampLtz(_) | Value::TimestampTz { .. } => {
                    return Err(Failed::Fatal(SfError::not_supported(
                        "USING with a timestamp with a time zone",
                    )));
                }
                value => variables::text(&value),
            };
            binds.insert(n, Bind::new("TEXT", text.as_deref()));
        }
        Ok(binds)
    }

    /// Fails for a variable in `FROM TABLE(:t)` that holds no name, as on
    /// Snowflake (recorded 2026-12-27).
    fn variables_name_tables(&self, statement: &Fragment) -> SfResult<()> {
        for name in statement.table_names() {
            let variable = self.variable(name)?;
            let error = match variable.value {
                Value::Text(text) if !text.is_empty() => continue,
                Value::Text(_) => SfError::new(
                    "000904",
                    "42000",
                    "SQL compilation error: error line 0 at position -1\ninvalid identifier ''",
                ),
                Value::Number { scale: 0, .. } => SfError::new(
                    "000002",
                    "0A000",
                    "Unsupported feature 'Bind by Object ID'.",
                ),
                _ => SfError::new(
                    "002003",
                    "42S02",
                    format!(
                        "SQL compilation error:\nObject '\"{}\"' does not exist or not authorized.",
                        name.written
                    ),
                ),
            };
            return Err(error);
        }
        Ok(())
    }

    fn sql_answer(&mut self, statement: &Fragment) -> Ran<QueryOutcome> {
        let failed = in_statement(statement.place);
        if script::is_view_of_variables(statement) {
            return Err(failed(SfError::new(
                "002210",
                "0A000",
                "SQL compilation error: error line 1 at position 0\nBind variables not allowed in view and UDF definitions.",
            )));
        }
        self.no_elements_bound(&statement.names).map_err(&failed)?;
        self.no_variable_for_a_table(statement).map_err(&failed)?;
        self.variables_name_tables(statement).map_err(&failed)?;
        // Snowflake takes no variable of the block in a chain (recorded 2026-12-30).
        if let Some(name) = statement.names.first()
            && script::pipe(&statement.text).is_some()
        {
            return Err(failed(no_bind_in_a_chain(name.name.as_str())));
        }
        if script::takes_binds(&statement.text) {
            let binds = self.binds(&statement.names).map_err(&failed)?;
            self.run(&statement.text, &binds).map_err(&failed)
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
            self.run(&sql, &BTreeMap::new()).map_err(&failed)
        }
    }

    fn sql(&mut self, statement: &Fragment, into: &[Reference]) -> Ran<()> {
        let out = self.sql_answer(statement)?;
        self.into(out, into, statement.place)
    }

    /// Puts the one row of `out` into the variables `into`.
    fn into(&mut self, out: QueryOutcome, into: &[Reference], place: Place) -> Ran<()> {
        let failed = in_statement(place);
        if into.is_empty() {
            return Ok(());
        }
        if out.columns.len() != into.len() {
            return Err(script::into_mismatch(place, out.columns.len(), into.len()).into());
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
            let ty = self.declared_variable(to)?.ty;
            let value = self
                .converted(value, column.ty, ty)
                .map_err(in_expression(place))?;
            self.assign(to, value, None)?;
        }
        Ok(())
    }

    /// Runs a statement of the block as one of the session's.
    fn run(&mut self, sql: &str, binds: &BTreeMap<usize, Bind>) -> SfResult<QueryOutcome> {
        // A text can hold another text, and one of them a transaction's statement.
        let text = crate::immediate::text(sql, binds, &self.session.variables)?;
        let inner = text.as_deref().unwrap_or(sql);
        // Each statement of the pipe operator is held to what one alone is.
        let chain: Option<Vec<String>> =
            script::pipe(inner).map(|links| links.iter().map(script::Link::outline).collect());
        // `BEGIN ->> …` begins a transaction.
        let is_block = chain.is_none() && script::is_block(inner);
        let (mut begins, mut ends) = (false, false);
        for part in chain
            .iter()
            .flatten()
            .map(String::as_str)
            .chain(chain.is_none().then_some(inner))
        {
            let word = snowmock_sql::first_word(part);
            // The text that it runs would get none of the checks here.
            if chain.is_some() && word.as_deref() == Some("EXECUTE") {
                return Err(SfError::not_supported(
                    "EXECUTE IMMEDIATE with the pipe operator in a block",
                ));
            }
            if self.session.owners_rights && !is_block {
                self::procedure::check_owners(part, word.as_deref())?;
            }
            match word.as_deref() {
                Some("BEGIN" | "START") if !is_block => begins = true,
                Some("COMMIT" | "ROLLBACK") => ends = true,
                _ => {}
            }
        }
        if chain.is_some() && (begins || ends) {
            return Err(SfError::not_supported(
                "a transaction's statement with the pipe operator in a block",
            ));
        }
        // Nor a bind of `USING` (recorded 2026-12-30).
        if !binds.is_empty()
            && chain
                .iter()
                .flatten()
                .any(|part| snowmock_sql::bind_count(part) > 0)
        {
            return Err(no_bind_in_a_chain("1"));
        }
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
            .run_chain(self.session, None, inner, binds, None, Mode::Execute)
            .map_err(|failed| failed.error);
        // DDL ends one too, also if it fails, and without autocommit the next statement
        // opens another.
        self.opened &= self.session.txn.is_open();
        let out = out?;
        self.opened = (self.opened || begins) && !ends && self.session.txn.is_open();
        let last = chain.as_ref().and_then(|parts| parts.last());
        self.affected = affected(last.map_or(inner, |part| part.trim_start()), &out);
        Ok(out)
    }
}

/// Snowflake's error for a variable or a bind in a chain of the pipe operator.
fn no_bind_in_a_chain(name: &str) -> SfError {
    SfError::new(
        "000904",
        "42000",
        format!("SQL compilation error:\ninvalid identifier '{name}'"),
    )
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

fn not_open(name: &Reference) -> SfError {
    let message = format!("CURSOR {} is not open", name.name);
    SfError::new("092201", "P0000", message)
}

fn uninitialized(name: &Reference, place: Place) -> Failed {
    in_statement(place)(SfError::new(
        "092212",
        "P0000",
        format!(
            "Stored procedure execution error: uninitialized resultSet '{}'",
            name.name
        ),
    ))
}

/// A number that `ty` holds exactly, with its scale: most need no engine.
fn rescaled(value: &Value, ty: SfType) -> Option<Value> {
    let (
        Value::Number { unscaled, scale },
        SfType::Number {
            precision,
            scale: to,
        },
    ) = (value, ty)
    else {
        return None;
    };
    let more = to.checked_sub(*scale)?;
    let unscaled = unscaled.checked_mul(10_i128.checked_pow(u32::from(more))?)?;
    let fits = unscaled.unsigned_abs() < 10_u128.checked_pow(u32::from(precision))?;
    fits.then_some(Value::Number {
        unscaled,
        scale: to,
    })
}

fn whole(rows: i128) -> Value {
    Value::Number {
        unscaled: rows,
        scale: 0,
    }
}

/// A bound of a `FOR`.
struct Bound {
    /// The nearest whole number, where the loop starts.
    nearest: i128,
    /// The largest one that isn't above it, where it ends.
    below: i128,
    is_whole: bool,
}

impl Bound {
    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Number { unscaled, scale } => {
                let one = 10_i128.checked_pow(u32::from(*scale))?;
                let below = unscaled.div_euclid(one);
                let rest = unscaled.rem_euclid(one);
                // Halves go away from zero.
                let up = match (rest * 2).cmp(&one) {
                    std::cmp::Ordering::Less => false,
                    std::cmp::Ordering::Equal => *unscaled > 0,
                    std::cmp::Ordering::Greater => true,
                };
                Some(Self {
                    nearest: below + i128::from(up),
                    below,
                    is_whole: rest == 0,
                })
            }
            Value::Float(f) => Self::of(&Value::parse_number(&f.to_string())?),
            Value::Text(text) => match Value::parse_number(text.trim())? {
                number @ Value::Number { .. } => Self::of(&number),
                _ => None,
            },
            _ => None,
        }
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use snowmock_core::{SfType, Timestamp, Value, VirtualClock};

    use super::script::{self, Step};
    use super::{TEXT, simple, whole};
    use crate::{Bind, Credentials, RequestedContext, Service};

    /// The short way gives what the engine gives, value and type.
    #[test]
    fn the_short_way_is_the_engines() {
        let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
            0,
        ))));
        let who = Credentials {
            account: Some("acme".into()),
            user: Some("tester".into()),
        };
        let token = svc
            .login(&who, &RequestedContext::default())
            .unwrap()
            .session_token;
        let small = SfType::Number {
            precision: 9,
            scale: 0,
        };
        let variables = [
            ("I", whole(7), SfType::INTEGER),
            ("M", whole(-12), small),
            ("N", Value::Null, SfType::INTEGER),
            ("L", whole(10_i128.pow(37)), SfType::INTEGER),
            ("S", Value::text("ab"), TEXT),
            ("E", Value::text(""), TEXT),
            ("U", Value::Null, TEXT),
            ("T", Value::Boolean(true), SfType::Boolean),
            ("F", Value::Boolean(false), SfType::Boolean),
            ("B", Value::Null, SfType::Boolean),
        ];
        let numbers = ["i", "m", "n", "l", "0", "12"];
        let texts = ["s", "e", "u", "'b'", "'Ab'", "'é'"];
        let truths = ["t", "f", "b", "true"];
        let mut all: Vec<String> = Vec::new();
        for (operands, operators) in [
            (
                &numbers[..],
                &["=", "<>", "<", "<=", ">", ">=", "+", "-", "*"][..],
            ),
            (&texts[..], &["=", "<>", "<", "<=", ">", ">=", "||"][..]),
            (&truths[..], &["and", "or"][..]),
        ] {
            for a in operands {
                all.extend([
                    a.to_string(),
                    format!("{a} is null"),
                    format!("({a}) is not null"),
                ]);
                for op in operators {
                    all.extend(operands.iter().map(|b| format!("{a} {op} {b}")));
                }
            }
        }
        all.extend(truths.map(|a| format!("not {a}")));
        all.extend(numbers.map(|a| format!("s || {a} || 'x'")));
        all.extend(
            [
                "i + 1 < 8 or t and not f",
                "i - m - 3",
                "i - (m - 3)",
                "i + 2 * m",
                "(i + 2) * m",
                "n > 1 or i = 7",
                "l * 100",
                "l * l",
            ]
            .map(String::from),
        );
        let mut short = 0;
        for text in &all {
            let block = script::block(&format!("begin return {text}; end")).unwrap();
            let [Step::Return(Some(expression))] = block.steps.as_slice() else {
                panic!("{text}");
            };
            let variable = |at: usize| {
                let name = &expression.names[at].name;
                let found = variables.iter().find(|(own, ..)| own == name).unwrap();
                (found.1.clone(), found.2)
            };
            let Some((value, ty)) = simple::value(expression.simple.as_ref().unwrap(), &|at| {
                Some(variable(at))
            }) else {
                continue;
            };
            short += 1;
            let binds: BTreeMap<usize, Bind> = (0..expression.names.len())
                .map(|at| {
                    let (value, ty) = variable(at);
                    (at + 1, Bind::typed(ty, value))
                })
                .collect();
            let out = svc
                .execute_with_binds(&token, &super::select(expression), &binds)
                .unwrap_or_else(|e| panic!("{text}: {}", e.error));
            let same = |ty: SfType| match ty {
                SfType::Varchar { .. } => TEXT,
                other => other,
            };
            let engine = (out.rows[0][0].clone(), same(out.columns[0].ty));
            assert_eq!((value, same(ty)), engine, "{text}");
        }
        assert!(short + 10 >= all.len(), "{short} of {}", all.len());
    }
}
