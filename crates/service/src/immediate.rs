//! `EXECUTE IMMEDIATE`: finds the statement that a text holds.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use snowmock_core::stack::on_stack;
use snowmock_core::{SfError, SfResult, Value};
use snowmock_sql::stage::StageLocation;
use snowmock_sql::{FileStatement, StatementText, execute_immediate, file_statements, stack_size};

use crate::catalog_exec::CatalogExec;
use crate::variables::{self, Variables};
use crate::{Bind, Mode, QueryError, QueryOutcome, Service, Session, context, txn};

/// How many texts can be inside each other. More are a variable that runs itself.
const DEEPEST: usize = 100;

/// The statement that `sql`, an `EXECUTE IMMEDIATE`, runs, also when that is another
/// one; `None` when `sql` is something else. The binds of the request are those of
/// every text.
pub(crate) fn text(
    sql: &str,
    binds: &BTreeMap<usize, Bind>,
    variables: &Variables,
) -> SfResult<Option<String>> {
    let mut found: Option<String> = None;
    for _ in 0..DEEPEST {
        let next = match execute_immediate(found.as_deref().unwrap_or(sql))? {
            // A file runs statement by statement; see `Service::run_file`.
            None | Some(StatementText::File(_)) => {
                return found.map_or(Ok(None), |sql| check(&sql).map(|()| Some(sql)));
            }
            Some(StatementText::Given(text)) => text,
            // One that is NULL doesn't exist here (recorded).
            Some(StatementText::Variable { name, at }) => variables
                .get(&name)
                .and_then(|v| variables::text(&v.value))
                .ok_or_else(|| at.missing_variable(at.text.trim_start_matches('$')))?,
            Some(StatementText::Bind { position, at }) => {
                let bind = binds.get(&position).ok_or_else(|| at.missing_bind())?;
                let (_, value) = bind.to_value()?;
                let is_null = matches!(value, Value::Null);
                match variables::text(&value) {
                    Some(text) if !is_null && !text.is_empty() => text,
                    _ => return Err(empty()),
                }
            }
        };
        snowmock_sql::script::empty_statement_first(&next)?;
        found = Some(next);
    }
    Err(SfError::new(
        "001796",
        "42601",
        "SQL compilation error: error line 1 at position 0\nstatement is too large",
    ))
}

impl Service {
    /// `EXECUTE IMMEDIATE FROM`: runs the statements of the staged file at
    /// `location` in the session, and gives the result of the last one. All of
    /// the file is parsed before the first one runs (recorded 2026-12-26).
    pub(crate) fn run_file(
        &self,
        session: &mut Session,
        location: &str,
        mode: Mode,
    ) -> Result<QueryOutcome, QueryError> {
        if mode != Mode::Execute {
            let error = SfError::not_supported("a description of EXECUTE IMMEDIATE FROM");
            return Err(self.failed_early(session, error, mode));
        }
        // The statements of a file aren't held to what a block or a procedure
        // may not do, such as the rights of an owner.
        if session.running_texts.file || session.blocks > 0 {
            let error = SfError::not_supported(
                "EXECUTE IMMEDIATE FROM in a script file, a block or a procedure",
            );
            return Err(self.failed_early(session, error, mode));
        }
        let (name, statements) = match self.script_file(session, location) {
            Ok(found) => found,
            Err(error) => return Err(self.failed_early(session, error, mode)),
        };
        session.running_texts.file = true;
        let mut last = Err(QueryError::from(SfError::internal("no statement")));
        // The request's query id is that of the last statement, whose result the
        // request has. One that fails before it leaves the id unused.
        let mut own = session.next_id.take();
        let mut statements = statements.into_iter().peekable();
        while let Some(statement) = statements.next() {
            if statements.peek().is_none() {
                session.next_id = own.take();
            }
            last = self
                .run_in(session, None, &statement.text, &BTreeMap::new(), None, mode)
                .map_err(|mut failed| {
                    let at = format!(
                        " on line {} at position {}",
                        statement.line, statement.position
                    );
                    failed.error.message = uncaught(&name, &at, &failed.error.message);
                    failed
                });
            if last.is_err() {
                break;
            }
        }
        session.running_texts.file = false;
        last
    }

    /// The name of a staged script for messages, and its bytes.
    fn staged_script(
        &self,
        session: &mut Session,
        location: &StageLocation,
    ) -> SfResult<(String, Vec<u8>)> {
        let by = txn::By::nobody(&self.clock);
        let store = txn::Recording::new(&self.catalog, &session.txn, &session.temporary, by);
        let exec = CatalogExec {
            store: &store,
            temporary: &session.temporary.tables,
            engine: &self.engine,
            numbers: None,
            binds: &BTreeMap::new(),
            context: &mut session.context,
            facts: context::facts!(session),
            session_parameters: &session.parameters,
            texts: snowmock_exec::Texts::Session,
            variables: &session.variables,
            history: crate::history(&self.results, &session.queries, &session.user),
            now: self.clock.now(),
            large: &self.large,
            turn: Cell::new(None),
            held: RefCell::default(),
            versions: RefCell::default(),
            staging: None,
            copy_grants: false,
            table_options: snowmock_sql::TableOptions::default(),
            streams: crate::streams::Reads::No.into(),
        };
        exec.script_bytes(&self.stages, location, &session.user)
    }

    /// The name of a staged script for messages, and its statements.
    fn script_file(
        &self,
        session: &mut Session,
        location: &str,
    ) -> SfResult<(String, Vec<FileStatement>)> {
        if !location.starts_with('@') {
            return Err(SfError::new(
                "001503",
                "42601",
                format!(
                    "Relative file references like '{location}' cannot be used in top-level \
                     EXECUTE IMMEDIATE calls."
                ),
            ));
        }
        let (name, bytes) =
            self.staged_script(session, &snowmock_sql::stage::location(location)?)?;
        let script = String::from_utf8(bytes)
            .map_err(|_| SfError::not_supported("a script file that is not UTF-8"))?;
        let script = script.strip_prefix('\u{feff}').unwrap_or(&script);
        let parsed = file_statements(script).and_then(|statements| {
            for statement in &statements {
                // A driver does these when it reads the statement it sent.
                check(&statement.text)?;
                syntax(statement)?;
            }
            Ok(statements)
        });
        match parsed {
            Ok(statements) => Ok((name, statements)),
            Err(mut e) => {
                if e.code != "SNOWMOCK-0001" {
                    e.message = uncaught(&name, "", &e.message);
                }
                Err(e)
            }
        }
    }
}

/// The syntax error of a statement of a file, at its place in the file.
fn syntax(statement: &FileStatement) -> SfResult<()> {
    let text = statement.text.as_str();
    // These are rewritten, or read elsewhere, before they are compiled.
    let word = snowmock_sql::first_word(text);
    if matches!(word.as_deref(), Some("CALL" | "EXECUTE"))
        || snowmock_sql::script::is_with_call(text)
        || text.to_ascii_uppercase().contains("IDENTIFIER")
        || text.contains('@') && text.contains("=>")
    {
        return Ok(());
    }
    // A deeply nested statement needs as much stack here as when it runs.
    let compiled = |sql: &str| -> SfResult<()> {
        on_stack(stack_size(sql), || snowmock_sql::compile(sql).map(drop))?
    };
    match compiled(text) {
        Err(e) if snowmock_sql::refused_when_read(&e) => {
            // Once more where it stands, for the place in the message.
            let padded = format!(
                "{}{}{text}",
                "\n".repeat(usize::try_from(statement.line - 1).unwrap_or(0)),
                " ".repeat(usize::try_from(statement.position).unwrap_or(0)),
            );
            compiled(&padded)
        }
        _ => Ok(()),
    }
}

/// Snowflake's message for an error in a script file.
fn uncaught(file: &str, place: &str, message: &str) -> String {
    format!("Uncaught exception of type 'STATEMENT_ERROR' in file {file}{place}: \n{message}")
}

/// Snowflake's error for a text that is NULL or empty.
pub(crate) fn empty() -> SfError {
    SfError::new(
        "092238",
        "P0000",
        "Executing NULL or empty statement is not permitted.",
    )
}

/// Refuses what a driver does itself when it reads the statement: it doesn't see
/// this one, and would take it for done.
fn check(sql: &str) -> SfResult<()> {
    match snowmock_sql::first_word(sql).as_deref() {
        Some(verb @ ("PUT" | "GET")) => Err(SfError::not_supported(format!(
            "{verb} in EXECUTE IMMEDIATE"
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::stage_exec::tests::Fixture;

    fn staged() -> Fixture {
        let f = Fixture::new();
        for (name, content) in [
            (
                "two.sql",
                "create or replace table e1 (x int);\ninsert into e1 values (1), (2); -- a; comment\n\
                 select x * 10 y from e1 order by 1;\n",
            ),
            (
                "bad.sql",
                "insert into e1 values (3);\nselect * from nope;\ninsert into e1 values (4);\n",
            ),
            ("syn.sql", "insert into e1 values (9);\nselec 1;\n"),
            ("empty.sql", "-- only a comment\n"),
            ("ctx.sql", "set v = 'a;b';\nselect $v v"),
            ("deep.sql", "execute immediate from @s/x/two.sql;"),
        ] {
            f.put("PUT file:///x @s/x", name, content);
        }
        f
    }

    #[test]
    fn a_staged_file_runs_and_gives_its_last_result() {
        let f = staged();
        assert_eq!(
            f.texts("execute immediate from @s/x/two.sql").concat(),
            ["10", "20"]
        );
        assert_eq!(
            f.texts("EXECUTE IMMEDIATE FROM '@s/x/ctx.sql';").concat(),
            ["a;b"]
        );
        // The file's variables stay (recorded).
        assert_eq!(f.texts("select $v").concat(), ["a;b"]);
    }

    #[test]
    fn a_file_can_do_no_more_than_its_statements() {
        let f = staged();
        for (name, content) in [
            ("put.sql", "select 1;\nput file:///tmp/x.csv @s;\n"),
            ("set.sql", "set made = 1;"),
            (
                "name.sql",
                "set t = 'named';\ncreate table identifier($t) (x int);\n",
            ),
        ] {
            f.put("PUT file:///x @s/y", name, content);
        }
        // Nothing runs of a file with what only a driver does.
        assert_eq!(
            f.error("execute immediate from @s/y/put.sql").code,
            "SNOWMOCK-0001"
        );
        // A block or a procedure could get around what it may not do itself.
        let e = f.error(
            "execute immediate $$ begin execute immediate 'execute immediate from @s/y/set.sql'; \
             end $$",
        );
        assert!(
            e.message
                .contains("EXECUTE IMMEDIATE FROM in a script file, a block or a procedure"),
            "{}",
            e.message
        );
        assert_eq!(f.error("select $made").code, "002211");
        f.run("execute immediate from @s/y/name.sql");
        f.run("select * from named");
        f.run("execute immediate 'execute immediate from @s/y/set.sql -- once /* more */'");
        f.run("execute immediate from @s/y/set.sql /* {\"app\": \"x\"} */;");
        assert_eq!(f.texts("select $made").concat(), ["1"]);
    }

    #[test]
    fn errors_name_the_file_as_recorded() {
        let f = staged();
        f.run("execute immediate from @s/x/two.sql");
        let e = f.error("execute immediate from @s/x/bad.sql");
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("002003", "42S02"));
        assert!(
            e.message.starts_with(
                "Uncaught exception of type 'STATEMENT_ERROR' in file @S/x/bad.sql on line 2 at \
                 position 0: \nSQL compilation error:\n"
            ),
            "{}",
            e.message
        );
        // The statements before it ran.
        assert_eq!(
            f.texts("select count(*) from e1 where x = 3").concat(),
            ["1"]
        );
        // A file is parsed before any of it runs.
        let e = f.error("execute immediate from @s/x/syn.sql");
        assert_eq!(e.code, "001003");
        let start = "Uncaught exception of type 'STATEMENT_ERROR' in file @S/x/syn.sql: \n\
                     SQL compilation error:\n";
        assert!(e.message.starts_with(start), "{}", e.message);
        // The line in the file.
        assert!(e.message.contains("Line: 2"), "{}", e.message);
        assert_eq!(
            f.texts("select count(*) from e1 where x = 9").concat(),
            ["0"]
        );
        let e = f.error("execute immediate from @s/x/empty.sql");
        assert_eq!(e.code, "000900");
        let e = f.error("execute immediate from @s/x/nothing.sql");
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("001501", "02000"));
        let e = f.error("execute immediate from './two.sql'");
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("001503", "42601"));
        assert_eq!(f.error("execute immediate from @nope/a.sql").code, "002003");
        for refused in [
            "execute immediate from @s/x/two.sql using (a => 1)",
            "execute immediate from @s/x/deep.sql",
        ] {
            assert_eq!(f.error(refused).code, "SNOWMOCK-0001", "{refused}");
        }
    }
}
