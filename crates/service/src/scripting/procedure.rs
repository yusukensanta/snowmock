//! `CALL` of procedures written in SQL: the body is a block, the arguments are its first
//! variables, and what it returns has the declared type.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;

use snowmock_catalog::{CatalogObject, ObjectKey, routine};
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use snowmock_sql::script::{self, Call, Fragment, NameFrom, With};
use snowmock_sql::{Compiled, Given, ObjName, resolve_identifiers};

use super::{Returned, Returns, Run, Scope, TEXT, Variable, not_the_owners};
use crate::function_calls::{self, Procedure};
use crate::{Bind, Column, Mode, QueryError, QueryOutcome, Service, Session, StatementKind};

impl Service {
    /// Runs the `CALL` in `sql`, or gives its shape.
    pub(crate) fn call(
        &self,
        session: &mut Session,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
    ) -> Result<QueryOutcome, QueryError> {
        self.script(session, mode, StatementKind::Call, |session| {
            let call = script::call(sql)?;
            self.answer_of(session, &call, binds, mode, false)
        })
    }

    fn answer_of(
        &self,
        session: &mut Session,
        call: &Call,
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
        in_from: bool,
    ) -> SfResult<Returned> {
        if call.name.0 == ["SYSTEM$WAIT"] && !in_from && call.with.is_none() {
            return self.call_system_wait(session, call, binds, mode);
        }
        if is_snowflakes(&call.name) {
            return Err(SfError::not_supported(format!(
                "a call of Snowflake's own procedure {}",
                call.name
            )));
        }
        let (full, objects) = if let Some(with) = &call.with {
            anonymous(session, with, &call.name)?
        } else {
            let full = full_name(session, &call.name)?;
            let objects = function_calls::procedures(self.catalog.as_ref(), &full)?;
            (full, objects)
        };
        let mut run = Run::new(self, session);
        // Before anything is evaluated: an unknown procedure is told first.
        if objects.is_empty() {
            let takes_defaults = call.with.is_none();
            function_calls::procedure_among(
                (&objects, takes_defaults),
                (&call.name, &full),
                &[],
                &[],
            )?;
        }
        let (mut values, mut types) = (Vec::new(), Vec::new());
        if !call.args.is_empty() {
            let out = run.statement(&call.values(), binds, mode)?;
            types = out.columns.iter().map(|column| column.ty).collect();
            values = out.rows.into_iter().next().unwrap_or_default();
        }
        // A NULL without a type is a text without a length.
        let told: Vec<Option<SfType>> = types
            .iter()
            .map(|ty| Some(*ty).filter(|ty| *ty != SfType::Varchar { length: 0 }))
            .collect();
        let names: Vec<Option<String>> = call.args.iter().map(|(name, _)| name.clone()).collect();
        if call.with.is_some() && names.iter().all(Option::is_none) {
            check_count(call, &objects)?;
        }
        let takes_defaults = call.with.is_none();
        let mut procedure = function_calls::procedure_among(
            (&objects, takes_defaults),
            (&call.name, &full),
            &names,
            &told,
        )?;
        // One of a `WITH` has the rights of its caller.
        procedure.is_owners &= call.with.is_none();
        match &procedure.table {
            None if in_from => return Err(function_calls::no_table(&procedure.name, &told)),
            Some(columns) if in_from && columns.is_empty() => {
                return Err(SfError::new(
                    "001175",
                    "42000",
                    format!(
                        "SQL compilation error: Invalid stored procedure '{}' in FROM clause: Return table must declare a nonzero number of columns.",
                        procedure.name
                    ),
                ));
            }
            _ => {}
        }
        if mode == Mode::Describe {
            return Ok(shape(&procedure));
        }
        let parameters = run.parameters(&procedure, &values, &types)?;
        drop(run);

        // The procedure's own schema is the current one while it runs with the rights of
        // its owner, and nothing that it changes there stays.
        let before = (session.context.clone(), session.owners_rights);
        if procedure.is_owners {
            let [database, schema] = &procedure.home;
            session.context.database = Some(database.clone());
            session.context.schema = Some(schema.clone());
            session.owners_rights = true;
        }
        let done = self.run_procedure(session, &procedure, parameters);
        if procedure.is_owners {
            session.context = before.0;
        }
        session.owners_rights = before.1;
        done
    }

    /// `CALL SYSTEM$WAIT(…)`, which answers as the function does, in a column of its name.
    fn call_system_wait(
        &self,
        session: &mut Session,
        call: &Call,
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
    ) -> SfResult<Returned> {
        if call.args.iter().any(|(name, _)| name.is_some()) {
            return Err(SfError::not_supported("a named argument of SYSTEM$WAIT"));
        }
        let args: Vec<&str> = call.args.iter().map(|(_, arg)| arg.text.as_str()).collect();
        let sql = format!(
            "SELECT SYSTEM$WAIT({}\n) AS \"SYSTEM$WAIT\"",
            args.join(", ")
        );
        let out = Run::new(self, session).statement(&sql, binds, mode)?;
        Ok(Returned {
            columns: out.columns,
            rows: out.rows,
        })
    }

    fn run_procedure(
        &self,
        session: &mut Session,
        procedure: &Procedure,
        parameters: BTreeMap<String, Variable>,
    ) -> SfResult<Returned> {
        let mut block = script::block(&procedure.body)?;
        let mut run = Run::new(self, session);
        run.returns = Some(match procedure.table {
            Some(_) => Returns::Table,
            None => Returns::Value(procedure.returns),
        });
        let types = parameters.iter().map(|(name, v)| (name.clone(), v.ty));
        run.check(&mut block, &mut Vec::new(), types.collect())?;
        if procedure.table.is_some() && !run.returns_something {
            return Err(SfError::new(
                "092222",
                "P0000",
                "SQL compilation error: stored procedure is missing a return statement",
            ));
        }
        run.scopes.push(Scope {
            variables: parameters,
            ..Scope::default()
        });
        let returned = run.run_all(&block)?;
        let mut returned = match (returned, &procedure.table) {
            (Some(returned), Some(columns)) => run.as_declared(returned, columns)?,
            (Some(returned), None) => returned,
            (None, _) => Returned::value(Value::Null, TEXT),
        };
        if procedure.table.is_none()
            && let Some(column) = returned.columns.first_mut()
        {
            column.name.clone_from(&procedure.name);
        }
        Ok(returned)
    }

    /// `sql` with the answer of each procedure that a `FROM` calls (`TABLE(p(1))`) in
    /// place of the call; `None` if there is none.
    pub(crate) fn with_called_tables(
        &self,
        session: &mut Session,
        sql: &str,
        mode: Mode,
    ) -> SfResult<Option<String>> {
        let word = snowmock_sql::first_word(sql);
        let reads = ["SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE"];
        let reads = word.is_none_or(|word| reads.contains(&word.as_str()));
        if !reads && !script::creates_table(sql) {
            return Ok(None);
        }
        let mut calls: Vec<script::TableCall> = Vec::new();
        for mut found in script::table_calls(sql) {
            // The other statements take the name after this.
            if let Some(from @ NameFrom::Session(..)) = &found.call.name_from
                && let Ok(name) = Run::new(self, session).name_from(from)
            {
                found.call.name = name;
            }
            // One in the arguments of another runs when those are computed.
            let is_inside = |outer: &script::TableCall| found.at.start < outer.at.end;
            if !calls.last().is_some_and(is_inside)
                && self.is_table_procedure(session, &found.call.name)?
            {
                calls.push(found);
            }
        }
        if calls.is_empty() {
            return Ok(None);
        }
        // Nothing runs for a statement with wrong syntax, which fails later on.
        let mut outline = sql.to_string();
        for call in calls.iter().rev() {
            outline.replace_range(call.at.clone(), "RESULT_SCAN('')");
        }
        if snowmock_sql::compile(&outline)
            .is_err_and(|error| snowmock_sql::refused_when_read(&error))
        {
            return Ok(None);
        }
        let mut changed: Option<String> = None;
        for found in calls.into_iter().rev() {
            let has_binds = found.call.args.iter().any(|(_, arg)| {
                !arg.names.is_empty()
                    || snowmock_sql::bind_count(&format!("SELECT {}", arg.text)) > 0
            });
            if has_binds || mode == Mode::Describe {
                return Err(SfError::not_supported(
                    "TABLE(<procedure>) with a variable or bind, or only described",
                ));
            }
            // The request's query id is the whole statement's, not the call's.
            let own = session.next_id.take();
            let out = self.script(session, mode, StatementKind::Call, |session| {
                self.answer_of(session, &found.call, &BTreeMap::new(), mode, true)
            });
            session.next_id = own;
            let out = out.map_err(|failed| failed.error)?;
            let scan = format!("RESULT_SCAN('{}')", out.query_id);
            let changed = changed.get_or_insert_with(|| sql.to_string());
            // The columns of a `RESULT_SCAN` keep their names (recorded), those of a
            // procedure don't.
            match found.renamed {
                Some(all) => changed.replace_range(all, &format!("(SELECT * FROM TABLE({scan}))")),
                None => changed.replace_range(found.at, &scan),
            }
        }
        Ok(changed)
    }

    /// Whether a `FROM` can call `name`. A procedure that returns a value isn't found
    /// there, as on Snowflake.
    fn is_table_procedure(&self, session: &Session, name: &ObjName) -> SfResult<bool> {
        let Ok(full) = full_name(session, name) else {
            return Ok(false);
        };
        let procedures = function_calls::procedures(self.catalog.as_ref(), &full)?;
        let has_table = procedures.iter().any(|procedure| {
            let returns = (procedure.properties).get(snowmock_catalog::routine::RETURNS);
            returns.is_some_and(|returns| returns.starts_with("TABLE "))
        });
        let [database, schema, name] = &full;
        let functions = self
            .catalog
            .objects("FUNCTION", Some(database), Some(schema))?;
        Ok(has_table && !functions.iter().any(|f| f.key.name == *name))
    }
}

impl Run<'_> {
    /// Fails if a variable of the block is an argument of a procedure in a
    /// `FROM` (`001155`, recorded 2026-12-27).
    pub(super) fn no_variable_for_a_table(&self, statement: &Fragment) -> SfResult<()> {
        for found in script::table_calls(&statement.text) {
            let Some((name, place)) = statement.variable_in(&found.at) else {
                continue;
            };
            if found.call.name_from.is_none()
                && self
                    .service
                    .is_table_procedure(self.session, &found.call.name)?
            {
                return Err(SfError::new(
                    "001155",
                    "22023",
                    format!(
                        "SQL compilation error: error line {} at position {}: Invalid argument :{} for procedure in FROM clause",
                        place.line, place.position, name.written
                    ),
                ));
            }
        }
        Ok(())
    }

    /// The name that `IDENTIFIER(:x)` or `IDENTIFIER($x)` gives (errors recorded).
    fn name_from(&self, from: &NameFrom) -> SfResult<ObjName> {
        let (name, value) = match from {
            NameFrom::Variable(name) => {
                if self.no_elements_bound(std::slice::from_ref(name)).is_err() {
                    return Err(SfError::new(
                        "002129",
                        "42601",
                        format!(
                            "SQL compilation error: error line 0 at position -1\nBind variable for object \"{}\"() not set",
                            name.name.to_lowercase()
                        ),
                    ));
                }
                (name.name.clone(), self.variable(name)?.value)
            }
            NameFrom::Session(name, at) => {
                if self.session.owners_rights {
                    return Err(not_the_owners(name));
                }
                let Some(variable) = self.session.variables.get(name) else {
                    return Err(at.missing_variable(name));
                };
                (name.clone(), variable.value.clone())
            }
        };
        let text = match value {
            Value::Text(text) if !text.is_empty() => text,
            Value::Text(_) => {
                return Err(SfError::new(
                    "000904",
                    "42000",
                    "SQL compilation error: error line 1 at position 16\ninvalid identifier ''",
                ));
            }
            Value::Null => {
                return Err(SfError::new(
                    "002139",
                    "02000",
                    format!(
                        "SQL compilation error:\nUnknown function \"{}\".",
                        name.to_lowercase()
                    ),
                ));
            }
            _ => {
                return Err(SfError::new(
                    "000002",
                    "0A000",
                    "Unsupported feature 'Bind by Object ID'.",
                ));
            }
        };
        let bind = |_| Ok(Some(text.clone()));
        let given = Given {
            bind: &bind,
            variable: &|_| None,
        };
        let named = resolve_identifiers("IDENTIFIER(?)", given)?;
        let name = named.map(|named| named.sql).unwrap_or_default();
        Ok(script::call(&format!("CALL {name}()"))?.name)
    }

    /// Runs a `CALL` of a block.
    pub(super) fn call(&mut self, call: &Call) -> SfResult<QueryOutcome> {
        let mut call = Cow::Borrowed(call);
        if let Some(from) = &call.name_from {
            let name = self.name_from(from)?;
            call.to_mut().name = name;
        }
        let call = call.as_ref();
        self.no_elements_bound(&call.names())?;
        let binds = self.binds(&call.names())?;
        if self.session.owners_rights
            && let Some(name) = script::reads_session_variables(&call.values())
        {
            return Err(not_the_owners(&name));
        }
        let service = self.service;
        let out = service
            .script(
                self.session,
                Mode::Execute,
                StatementKind::Call,
                |session| service.answer_of(session, call, &binds, Mode::Execute, false),
            )
            .map_err(|failed| failed.error)?;
        self.affected = super::Affected::Nothing;
        Ok(out)
    }

    /// The first variables of the body.
    fn parameters(
        &mut self,
        procedure: &Procedure,
        values: &[Value],
        types: &[SfType],
    ) -> SfResult<BTreeMap<String, Variable>> {
        let mut variables = BTreeMap::new();
        for parameter in &procedure.parameters {
            let given = parameter.argument.and_then(|at| {
                let value = values.get(at)?.clone();
                Some((value, *types.get(at)?))
            });
            let (value, from) = match (given, &parameter.default) {
                (Some(given), _) => given,
                (None, Some(text)) => {
                    self.value(&format!("SELECT ({text}\n)"), &BTreeMap::new())?
                }
                (None, None) => return Err(SfError::internal("a parameter without a value")),
            };
            if procedure.is_strict && value == Value::Null {
                return Err(SfError::new(
                    "100072",
                    "22000",
                    "NULL result in a non-nullable column",
                ));
            }
            // A text keeps its length, whatever is declared (recorded).
            let ty = match parameter.ty {
                SfType::Varchar { .. } => TEXT,
                other => other,
            };
            let variable = Variable {
                ty,
                value: self.converted(value, from, ty)?,
                first: None,
                element: None,
            };
            variables.insert(parameter.name.clone(), variable);
        }
        Ok(variables)
    }

    /// The returned table with the declared names and types. Without declared columns
    /// (`RETURNS TABLE ()`) it stays as it is.
    fn as_declared(
        &mut self,
        returned: Returned,
        declared: &[(String, SfType)],
    ) -> SfResult<Returned> {
        if declared.is_empty() {
            return Ok(returned);
        }
        let alike = returned.columns.len() == declared.len()
            && (returned.columns.iter())
                .zip(declared)
                .all(|(column, (_, ty))| function_calls::are_alike(column.ty, *ty));
        if !alike {
            return Err(SfError::new(
                "092230",
                "42804",
                "Stored procedure execution error: data type of returned table does not match expected returned table type",
            ));
        }
        let types = |columns: &[Column]| columns.iter().map(|c| c.ty).collect::<Vec<_>>();
        let from = types(&returned.columns);
        let rows = if let Ok(rows) = self.by_columns(&returned.rows, &from, declared) {
            rows
        } else {
            // The error is that of the first value by rows, and in its own words.
            let mut rows = Vec::with_capacity(returned.rows.len());
            for row in returned.rows {
                let mut converted = Vec::with_capacity(row.len());
                for ((value, from), (_, to)) in row.into_iter().zip(&from).zip(declared) {
                    converted.push(self.converted(value, *from, *to)?);
                }
                rows.push(converted);
            }
            rows
        };
        Ok(Returned {
            columns: declared_columns(declared),
            rows,
        })
    }

    /// `rows`, of the types `from`, as the `declared` columns have them, converted column
    /// by column.
    fn by_columns(
        &mut self,
        rows: &[Vec<Value>],
        from: &[SfType],
        declared: &[(String, SfType)],
    ) -> SfResult<Vec<Vec<Value>>> {
        let mut converted: Vec<Vec<Value>> = rows
            .iter()
            .map(|_| Vec::with_capacity(declared.len()))
            .collect();
        for (at, (from, (_, to))) in from.iter().zip(declared).enumerate() {
            let values = rows
                .iter()
                .map(|row| row.get(at).cloned().unwrap_or(Value::Null));
            let values = self.converted_column(values.collect(), *from, *to)?;
            for (row, value) in converted.iter_mut().zip(values) {
                row.push(value);
            }
        }
        Ok(converted)
    }
}

fn declared_columns(declared: &[(String, SfType)]) -> Vec<Column> {
    let columns = declared.iter().map(|(name, ty)| Column {
        name: name.clone(),
        ty: match ty {
            // One without a length has none, as elsewhere in a script.
            SfType::Varchar { .. } if *ty == SfType::TEXT => TEXT,
            other => *other,
        },
        nullable: true,
    });
    columns.collect()
}

/// What a `CALL` that is only described gives.
fn shape(procedure: &Procedure) -> Returned {
    if let Some(columns) = &procedure.table {
        return Returned {
            columns: declared_columns(columns),
            rows: Vec::new(),
        };
    }
    let ty = match procedure.returns {
        SfType::Varchar { .. } => TEXT,
        other => other,
    };
    let mut returned = Returned::value(Value::Null, ty);
    returned.columns[0].name.clone_from(&procedure.name);
    returned
}

/// The procedure of a `WITH` that `name` calls, as an object of the catalog, and the
/// name that it goes by: no other can be called (recorded).
fn anonymous(
    session: &Session,
    with: &With,
    name: &ObjName,
) -> SfResult<([String; 3], Vec<CatalogObject>)> {
    let unknown = |code: &str, sqlstate: &str, what: &str| {
        let detail = format!("SQL compilation error:\nUnknown {what} {name}.");
        SfError::new(code, sqlstate, detail)
    };
    let [one] = name.0.as_slice() else {
        return Err(unknown("002141", "42601", "user-defined function"));
    };
    let Some(found) = with.procedures.iter().find(|p| p.name == *one) else {
        return Err(unknown("002139", "02000", "function"));
    };
    let Compiled::CreateObject {
        comment,
        properties,
        definition,
        ..
    } = snowmock_sql::compile(&found.create)?
    else {
        return Err(SfError::internal("a procedure that isn't one to create"));
    };
    let context = &session.context;
    let database = context.database.clone().unwrap_or_default();
    let schema = context.schema.clone().unwrap_or_default();
    let object = CatalogObject {
        key: ObjectKey {
            kind: "PROCEDURE".to_string(),
            database: Some(database.clone()),
            schema: Some(schema.clone()),
            name: one.clone(),
            signature: String::new(),
        },
        subtype: None,
        created_on: Timestamp::from_micros(0),
        owner: context.role.clone(),
        comment,
        properties,
        definition,
    };
    Ok(([database, schema, one.clone()], vec![object]))
}

/// `000938` and `000939` for a procedure of a `WITH` that takes another number of
/// arguments than it is given by their places (recorded).
fn check_count(call: &Call, objects: &[CatalogObject]) -> SfResult<()> {
    let parameters = objects
        .first()
        .and_then(|o| o.properties.get(routine::PARAMETERS));
    let (want, got) = (
        parameters.map_or(0, |text| routine::parameters(text).len()),
        call.args.len(),
    );
    let (code, what, comma) = match got.cmp(&want) {
        Ordering::Less => ("000938", "not enough", ","),
        Ordering::Greater => ("000939", "too many", ""),
        Ordering::Equal => return Ok(()),
    };
    let args = call.args.iter().map(|(_, arg)| arg.text.as_str());
    Err(SfError::new(
        code,
        "22023",
        format!(
            "SQL compilation error: error line 0 at position -1\n{what} arguments for function [{}({})]{comma} expected {want}, got {got}",
            call.name,
            args.collect::<Vec<_>>().join(", ")
        ),
    ))
}

/// Database, schema and name of the procedure `name`.
fn full_name(session: &Session, name: &ObjName) -> SfResult<[String; 3]> {
    let missing = |code: &str, what: &str| {
        SfError::new(
            code,
            "22000",
            format!(
                "Cannot perform CALL. This session does not have a current {what}. Call 'USE {}', or use a qualified name.",
                what.to_uppercase()
            ),
        )
    };
    let context = &session.context;
    let database = || (context.database.clone()).ok_or_else(|| missing("090105", "database"));
    let schema = || (context.schema.clone()).ok_or_else(|| missing("090106", "schema"));
    Ok(match name.0.as_slice() {
        [database, schema, name] => [database.clone(), schema.clone(), name.clone()],
        [schema, name] => [database()?, schema.clone(), name.clone()],
        other => [
            database()?,
            schema()?,
            other.last().cloned().unwrap_or_default(),
        ],
    })
}

/// Whether `name` is one of Snowflake's own, which would be no unknown procedure there.
fn is_snowflakes(name: &ObjName) -> bool {
    match name.0.as_slice() {
        [name] => {
            name.contains('$') && name.starts_with("SYSTEM") || snowmock_sql::is_function(name)
        }
        [database, ..] => database == "SNOWFLAKE",
        [] => false,
    }
}

/// Fails for a statement that a procedure can't run with the rights of its owner.
pub(super) fn check_owners(sql: &str, word: Option<&str>) -> SfResult<()> {
    let kind = match word {
        Some(word @ ("SET" | "UNSET" | "USE")) => Some(word),
        Some("ALTER") if script::alters_session(sql) => Some("ALTER_SESSION"),
        _ => None,
    };
    if let Some(kind) = kind {
        return Err(SfError::new(
            "090236",
            "42601",
            format!("Stored procedure execution error: Unsupported statement type '{kind}'."),
        ));
    }
    match script::reads_session_variables(sql) {
        Some(name) => Err(not_the_owners(&name)),
        None => Ok(()),
    }
}
