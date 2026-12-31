//! `ALTER TASK` changes the stored task. The errors are as Snowflake answered
//! them (recorded 2026-12-27).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for sql in [
        "create database d",
        "create schema d.other",
        "create task d.other.o schedule = '60 minute' as select 1",
        "use schema d.public",
        "create task a schedule = '60 minute' as select 1",
        "create task b schedule = '60 minute' as select 1",
        "create task c comment = 'x' after a when 1 = 1 as select 2",
    ] {
        run(&svc, &token, sql);
    }
    (svc, token)
}

fn run(svc: &Service, token: &str, sql: &str) -> Vec<Vec<Value>> {
    svc.execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
        .rows
}

/// What `DESCRIBE TASK` shows of the task in the column `name`.
fn described(svc: &Service, token: &str, name: &str) -> String {
    let out = svc.execute(token, "describe task d.public.c").unwrap();
    let at = out.columns.iter().position(|c| c.name == name).unwrap();
    match &out.rows[0][at] {
        Value::Text(text) => text.clone(),
        Value::Null => "-".to_string(),
        other => panic!("{other:?}"),
    }
}

/// The body that `DESCRIBE TASK` shows.
fn definition(svc: &Service, token: &str) -> String {
    described(svc, token, "definition")
}

/// The clauses that `DESCRIBE TASK` shows, all of them.
fn clauses(svc: &Service, token: &str) -> [String; 3] {
    ["predecessors", "condition", "definition"].map(|name| described(svc, token, name))
}

/// What `GET_DDL` writes of the task.
fn ddl(svc: &Service, token: &str) -> String {
    match &run(svc, token, "select get_ddl('task', 'd.public.c')")[0][0] {
        Value::Text(text) => text.clone(),
        other => panic!("{other:?}"),
    }
}

/// The text of `C`, with these lines after its comment.
fn written(clauses: &str) -> String {
    format!("create or replace task C\n\tCOMMENT='x'\n\t{clauses};")
}

#[test]
fn alter_task_changes_what_get_ddl_writes() {
    let (svc, token) = session();
    let after_a = "after D.PUBLIC.A\n\twhen 1 = 1\n\tas select 2";
    let both = "after D.PUBLIC.A, D.PUBLIC.B\n\twhen 1 = 1\n\tas select 2";
    let b = "after D.PUBLIC.B\n\twhen 1 = 1\n\tas select 2";
    assert_eq!(ddl(&svc, &token), written(after_a));
    for (action, then) in [
        ("add after b, b", both),
        ("add after a", both),
        ("remove after a", b),
        ("remove after b, b", "when 1 = 1\n\tas select 2"),
        ("add after d.public.A", after_a),
        (
            "modify as select 3 -- one\n  , 4 /* two */ ;",
            "after D.PUBLIC.A\n\twhen 1 = 1\n\tas select 3 -- one\n  , 4",
        ),
        (
            "modify when /* a */ 1 = 1\n  and cast(2 as int) = 2 -- b\n",
            "after D.PUBLIC.A\n\twhen 1 = 1\n  and cast(2 as int) = 2\n\tas select 3 -- one\n  , 4",
        ),
        (
            r"modify as select 'it''s', 'a\'b'",
            "after D.PUBLIC.A\n\twhen 1 = 1\n  and cast(2 as int) = 2\n\tas select 'it''s', 'a\\'b'",
        ),
        (
            "remove when",
            "after D.PUBLIC.A\n\tas select 'it''s', 'a\\'b'",
        ),
    ] {
        run(&svc, &token, &format!("alter task c {action}"));
        assert_eq!(ddl(&svc, &token), written(then), "{action}");
    }
}

/// A predecessor is what its name meant when it was written, whatever the
/// session's schema is later, and a quoted name stays that name.
#[test]
fn predecessors_keep_their_meaning() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        r#"create task "lower" schedule = '60 minute' as select 1"#,
    );
    run(&svc, &token, r#"alter task c add after "lower""#);
    run(&svc, &token, "use schema d.other");
    run(&svc, &token, "alter task d.public.c modify as select 3");
    let both = "after D.PUBLIC.\"lower\", D.PUBLIC.A\n\twhen 1 = 1\n\tas select 3";
    assert_eq!(ddl(&svc, &token), written(both));
    run(
        &svc,
        &token,
        r#"alter task d.public.c remove after d.public."lower""#,
    );
    let one = "after D.PUBLIC.A\n\twhen 1 = 1\n\tas select 3";
    assert_eq!(ddl(&svc, &token), written(one));
}

#[test]
fn a_task_that_get_ddl_cant_write_is_not_altered() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "create or replace task c execute as user bob as select 1",
    );
    for action in ["add after a", "modify as select 2"] {
        let sql = format!("alter task c {action}");
        let error = svc.execute(&token, &sql).err().unwrap().error;
        assert_eq!(error.code, "SNOWMOCK-0001", "{}", error.message);
        assert!(error.message.contains("EXECUTE"), "{}", error.message);
    }
    assert_eq!(definition(&svc, &token), "execute as user bob as select 1");
}

#[test]
fn what_snowflake_refuses_changes_nothing() {
    let (svc, token) = session();
    let before = clauses(&svc, &token);
    for (sql, code, message) in [
        (
            "c add after nope",
            "091085",
            "Invalid predecessor NOPE was specified.",
        ),
        (
            "c add after b, nope",
            "091085",
            "Invalid predecessor NOPE was specified.",
        ),
        (
            "c add after \"b\"",
            "091085",
            "Invalid predecessor \"b\" was specified.",
        ),
        (
            "c remove after nope",
            "091085",
            "Invalid predecessor NOPE was specified.",
        ),
        (
            "c add after b, c",
            "091402",
            "Task C cannot use itself as its predecessor.",
        ),
        (
            "a add after c",
            "091400",
            "Task A cannot have both a schedule and a predecessor.",
        ),
        (
            "a add after nope",
            "091085",
            "Invalid predecessor NOPE was specified.",
        ),
        (
            "c add after other.o",
            "091413",
            "Cannot have predecessor O from a different schema.",
        ),
        (
            "c remove after a, b",
            "091417",
            "Task C does not have predecessor B.",
        ),
        ("c add after", "001003", "position 22 unexpected '<EOF>'"),
        ("c add after b x", "001003", "position 25 unexpected 'x'"),
        ("c add after b,", "001003", "position 25 unexpected '<EOF>'"),
        ("c modify as", "001003", "position 22 unexpected '<EOF>'"),
        ("c modify when", "001003", "position 24 unexpected '<EOF>'"),
        (
            "c modify when 1 = 1 as select 99",
            "001003",
            "position 31 unexpected 'as'",
        ),
        (
            "c modify when (1 = 1",
            "001003",
            "position 31 unexpected '<EOF>'",
        ),
        (
            "c modify when 1 = 1)",
            "001003",
            "position 30 unexpected ')'",
        ),
        ("c modify foo", "001003", "position 20 unexpected 'foo'"),
        ("c remove when 1", "001003", "position 25 unexpected '1'"),
        (
            "c modify as $$select 1$$",
            "001003",
            "unexpected '$$select 1$$'",
        ),
        (
            "nope modify as select 1",
            "002003",
            "does not exist or not authorized",
        ),
    ] {
        let sql = format!("alter task {sql}");
        let error = match svc.execute(&token, &sql) {
            Ok(out) => panic!("{sql}: {:?}", out.rows),
            Err(failed) => failed.error,
        };
        assert_eq!(error.code, code, "{sql}: {}", error.message);
        assert!(error.message.contains(message), "{sql}: {}", error.message);
        assert_eq!(clauses(&svc, &token), before, "{sql}");
    }
    run(&svc, &token, "alter task if exists nope modify as select 1");
}

/// A block that isn't in `$$` is one statement, and `GET_DDL` writes it as it
/// was written, with a `;` after it (recorded 2026-12-27).
#[test]
fn a_block_without_quotes_is_the_body() {
    let (svc, token) = session();
    for (sql, body) in [
        (
            "create or replace task c as begin select 1; end",
            "begin select 1; end",
        ),
        (
            "create or replace task c as\nbegin\n  select 'a;b';\nend ; -- tail",
            "begin\n  select 'a;b';\nend",
        ),
        (
            "create or replace task c as declare x int := 1; begin return x; end;",
            "declare x int := 1; begin return x; end",
        ),
        (
            "alter task c modify as\nbegin\n  select 3;\nend;",
            "begin\n  select 3;\nend",
        ),
        (
            "alter task c modify as declare y int; begin select 4; end",
            "declare y int; begin select 4; end",
        ),
    ] {
        run(&svc, &token, sql);
        let then = format!("create or replace task C\n\tas {body};");
        assert_eq!(ddl(&svc, &token), then, "{sql}");
    }
}

#[test]
fn a_block_that_does_not_end_is_refused() {
    let (svc, token) = session();
    let before = definition(&svc, &token);
    for (sql, code) in [
        ("create or replace task c as begin select 1 end", "001003"),
        ("create or replace task c as begin end", "001003"),
        (
            "create or replace task c as begin select 1; end; select case when true then 1 end",
            "000008",
        ),
        ("alter task c modify as begin select 1 end", "001003"),
        ("alter task c modify as begin end", "001003"),
    ] {
        let error = match svc.execute(&token, sql) {
            Ok(out) => panic!("{sql}: {:?}", out.rows),
            Err(failed) => failed.error,
        };
        assert_eq!(error.code, code, "{sql}: {}", error.message);
        assert_eq!(definition(&svc, &token), before, "{sql}");
    }
}

/// `IDENTIFIER` in a task's block is left for when the task runs.
#[test]
fn a_block_is_kept_as_written() {
    let (svc, token) = session();
    let body = "begin let n string := 'x'; select * from identifier(:n); select * from identifier($v); end";
    for sql in [
        format!("create or replace task c as {body}"),
        format!("alter task c modify as {body}"),
    ] {
        run(&svc, &token, &sql);
        let then = format!("create or replace task C\n\tas {body};");
        assert_eq!(ddl(&svc, &token), then, "{sql}");
    }
}

/// The order of the errors and who can overlap, recorded 2026-12-31.
#[test]
fn a_schedule_and_overlapping_are_refused_as_on_snowflake() {
    let (svc, token) = session();
    let code = |sql: &str| {
        svc.execute(&token, sql)
            .map_or_else(|e| e.error.code, |_| "ok".into())
    };
    for (sql, expected) in [
        ("create task e schedule = 'bad' as select 1", "091086"),
        ("create task e schedule = 5 as select 1", "001008"),
        (
            "create task e schedule = 'bad' after a as select 1",
            "091086",
        ),
        (
            "create task e schedule = 'bad' after nope as select 1",
            "091086",
        ),
        (
            "create task e schedule = 'bad' finalize = a as select 1",
            "091086",
        ),
        (
            "create task if not exists a schedule = 'bad' as select 1",
            "ok",
        ),
        ("create task a schedule = 'bad' as select 1", "002002"),
        ("alter task c set schedule = 'bad'", "091086"),
        ("alter task c set schedule = ''", "091086"),
        ("alter task a set schedule = 5", "001008"),
        ("alter task a set schedule = null", "ok"),
        ("alter task if exists nope set schedule = 'bad'", "ok"),
        (
            "alter task c set allow_overlapping_execution = true",
            "091434",
        ),
        ("alter task c set allow_overlapping_execution = false", "ok"),
        (
            "create task e allow_overlapping_execution = true after a as select 1",
            "091434",
        ),
        (
            "create task e allow_overlapping_execution = false after a as select 1",
            "ok",
        ),
        (
            "create task f allow_overlapping_execution = true finalize = a as select 1",
            "091434",
        ),
        (
            "create task g allow_overlapping_execution = true as select 1",
            "ok",
        ),
        ("alter task g add after a", "ok"),
    ] {
        assert_eq!(code(sql), expected, "{sql}");
    }
}

/// What stands behind `WITH TAG` is read (#1538), and `GET_DDL` still refuses to
/// write a task that has a tag.
#[test]
fn properties_behind_a_tag_are_kept() {
    let (svc, token) = session();
    run(&svc, &token, "create tag g");
    for sql in [
        "create task t with tag (g = 'v') schedule = '1 hour' comment = 'c' as select 1",
        "create task u tag (g = 'v') comment = 'c' after a as select 1",
        "create role r with tag (g = 'v') comment = 'c'",
        "create stream s with tag (g = 'v') on table x comment = 'c'",
    ] {
        if sql.contains("stream") {
            run(&svc, &token, "create table x (n int)");
        }
        run(&svc, &token, sql);
    }
    for (sql, column, expected) in [
        ("describe task t", "schedule", "1 hour"),
        ("describe task t", "comment", "c"),
        ("describe task t", "definition", "select 1"),
        ("describe task u", "definition", "select 1"),
        ("show roles like 'r'", "comment", "c"),
    ] {
        let out = svc.execute(&token, sql).unwrap();
        let at = out.columns.iter().position(|c| c.name == column).unwrap();
        assert_eq!(
            out.rows[0][at],
            Value::Text(expected.into()),
            "{sql} {column}"
        );
    }
    for (sql, code) in [
        (
            "create task v comment = 'c' with tag (g = 'v') as select 1",
            "001003",
        ),
        (
            "create task v with tag (g = 'v') schedule = 'bad' as select 1",
            "091086",
        ),
        ("select get_ddl('task', 't')", "SNOWMOCK-0001"),
        ("select get_ddl('stream', 's')", "SNOWMOCK-0001"),
    ] {
        let error = svc.execute(&token, sql).map(|_| ()).unwrap_err().error;
        assert_eq!(error.code, code, "{sql}: {error}");
    }
}

/// A stream's comment stands behind its source (#1545), and what Snowflake refuses
/// there is refused (recorded 2026-12-31).
#[test]
fn a_streams_comment_behind_its_source_is_kept() {
    let (svc, token) = session();
    run(&svc, &token, "create table src (n int)");
    let comment = |name: &str| {
        let out = svc
            .execute(&token, &format!("show streams like '{name}'"))
            .unwrap();
        let at = out
            .columns
            .iter()
            .position(|c| c.name == "comment")
            .unwrap();
        out.rows[0][at].clone()
    };
    for (name, clauses, expected) in [
        ("s0", "comment = 'sc'", "sc"),
        ("s1", "append_only = true, comment = 'it''s'", "it's"),
        ("s2", "comment = $$x$$ append_only = true", "x"),
        (
            "s3",
            "at (offset => 0) show_initial_rows = true comment = abc",
            "ABC",
        ),
        ("s4", "comment = null", ""),
    ] {
        run(
            &svc,
            &token,
            &format!("create stream {name} on table src {clauses}"),
        );
        assert_eq!(comment(name), Value::Text(expected.into()), "{name}");
        let ddl = format!("select get_ddl('stream', '{name}')");
        assert!(svc.execute(&token, &ddl).is_ok() || name == "s3", "{name}");
    }
    let copied = "create or replace stream g copy grants on table src comment = 'c'";
    run(&svc, &token, copied);
    assert_eq!(comment("g"), Value::Text("c".into()));
    for (sql, code) in [
        ("create stream x comment = 'c' on table src", "001003"),
        ("create stream x append_only = true on table src", "001003"),
        ("create stream x on table src garbage", "001003"),
        ("create stream x on table src comment 'c'", "001003"),
        ("create stream x on table src, comment = 'c'", "001003"),
        (
            "create or replace stream x on table src copy grants",
            "001003",
        ),
        ("create stream x on table src at", "001003"),
        ("create stream x on table src before )", "001003"),
        ("create stream x on table src at (", "001003"),
        ("create stream x on table src with tag (g = 'v')", "001003"),
        ("create stream x on table src comment = 5", "001008"),
        ("create stream x on table src foo = 1", "001420"),
        (
            "create stream x on table src comment = 'a' comment = 'b'",
            "001424",
        ),
    ] {
        let error = svc.execute(&token, sql).map(|_| ()).unwrap_err().error;
        assert_eq!(error.code, code, "{sql}: {error}");
    }
}

/// The booleans of a stream are `TRUE` or `FALSE` as words (#1561, recorded
/// 2026-12-31). The message has the key and the value as written.
#[test]
fn a_streams_booleans_are_true_or_false() {
    let (svc, token) = session();
    run(&svc, &token, "create table src (n int)");
    for (clauses, value, key) in [
        ("append_only = maybe", "maybe", "append_only"),
        ("APPEND_ONLY = 'true'", "'true'", "APPEND_ONLY"),
        ("append_only = $$true$$", "$$true$$", "append_only"),
        ("append_only = \"TRUE\"", "\"TRUE\"", "append_only"),
        ("Append_Only = -1", "-1", "Append_Only"),
        ("append_only = 1", "1", "append_only"),
        ("show_initial_rows = maybe", "maybe", "show_initial_rows"),
        ("insert_only = maybe", "maybe", "insert_only"),
        // Of several, not the one written first.
        (
            "insert_only = a show_initial_rows = b",
            "b",
            "show_initial_rows",
        ),
        ("show_initial_rows = b, append_only = c", "c", "append_only"),
        ("append_only = maybe comment = 'x'", "maybe", "append_only"),
    ] {
        let sql = format!("create stream x on table src {clauses}");
        let error = svc.execute(&token, &sql).map(|_| ()).unwrap_err().error;
        assert_eq!(error.code, "001008", "{sql}: {error}");
        let expected =
            format!("SQL compilation error:\ninvalid value [{value}] for parameter '{key}'");
        assert_eq!(error.message, expected, "{sql}");
    }
    for (clauses, code) in [
        ("append_only = maybe append_only = true", "001424"),
        ("append_only = maybe comment = 5", "001008"),
        ("append_only = maybe foo = 1", "001420"),
        ("append_only = maybe garbage", "001003"),
        ("append_only = , show_initial_rows = true", "001003"),
        ("append_only = -", "001003"),
        ("append_only = )", "001003"),
    ] {
        let sql = format!("create stream x on table src {clauses}");
        let error = svc.execute(&token, &sql).map(|_| ()).unwrap_err().error;
        assert_eq!(error.code, code, "{sql}: {error}");
    }
    // Snowflake fails inside on `NULL`, which isn't copied.
    for (name, clauses) in [
        ("t", "append_only = True show_initial_rows = False"),
        ("n", "append_only = null"),
        ("v", "append_only = $flag"),
    ] {
        let sql = format!("create stream {name} on table src {clauses}");
        run(&svc, &token, &sql);
    }
    // A boolean variable of a script runs, as on Snowflake; a text one doesn't.
    let script = |ty: &str| {
        format!(
            "execute immediate $$ declare f {ty} default true; begin \
             create or replace stream s on table src append_only = :f; return 'ok'; end $$"
        )
    };
    run(&svc, &token, &script("boolean"));
    let error = svc.execute(&token, &script("text")).map(|_| ());
    assert_eq!(error.unwrap_err().error.code, "001008");
}

/// The source of a stream has to exist (#1560, recorded 2026-12-31).
#[test]
fn a_streams_source_has_to_exist() {
    let (svc, token) = session();
    for sql in [
        "create table src (a int)",
        "create temporary table tmp (a int)",
        "create view v as select a from src",
        "create materialized view mv as select a from src",
        "create dynamic table dt target_lag = '1 minute' warehouse = w as select a from src",
        "create event table ev",
        "create hybrid table hy (a int primary key)",
        "create iceberg table ic (a int) external_volume = 'v' catalog = 'SNOWFLAKE' \
         base_location = 'x'",
        "create external table ex with location = @st file_format = (type = parquet)",
        "create stage st directory = (enable = true)",
        "create stream kept on table src",
    ] {
        run(&svc, &token, sql);
    }
    let missing = |kind: &str, name: &str| {
        format!("SQL compilation error:\n{kind} '{name}' does not exist or not authorized.")
    };
    let of_type = |found: &str, named: &str| {
        format!(
            "SQL compilation error: Object found is of type '{found}', not specified type '{named}'."
        )
    };
    let refused = |sql: &str, code: &str, state: &str, message: String| {
        let error = svc.execute(&token, sql).map(|_| ()).unwrap_err().error;
        assert_eq!(
            (error.code.as_str(), error.sqlstate.as_str(), &error.message),
            (code, state, &message),
            "{sql}"
        );
    };
    for (on, state, kind) in [
        ("table", "42S02", "Table"),
        ("view", "02000", "View"),
        ("stage", "02000", "Stage"),
        ("external table", "02000", "External table"),
        ("dynamic table", "02000", "Dynamic table"),
        ("event table", "02000", "Event table"),
        ("directory table", "02000", "Directory table"),
    ] {
        let sql = format!("create stream x on {on} nosuch");
        refused(&sql, "002003", state, missing(kind, "D.PUBLIC.NOSUCH"));
    }
    for (sql, found, named) in [
        ("create stream x on table v", "VIEW", "TABLE"),
        ("create stream x on view src", "TABLE", "VIEW"),
        ("create stream x on table mv", "MATERIALIZED_VIEW", "TABLE"),
        ("create stream x on view mv", "MATERIALIZED_VIEW", "VIEW"),
    ] {
        refused(sql, "002203", "02000", of_type(found, named));
    }
    for (sql, kind, name) in [
        ("create stream x on table nosuch.src", "Schema", "D.NOSUCH"),
        ("create stream x on table nodb.s.src", "Database", "NODB"),
        // The stream's own schema comes first.
        ("create stream nosuch.x on table nope", "Schema", "D.NOSUCH"),
    ] {
        refused(sql, "002003", "02000", missing(kind, name));
    }
    // Where the name is taken, only a plain `CREATE` fails for that.
    refused(
        "create stream kept on table nosuch",
        "002002",
        "42710",
        "SQL compilation error:\nObject 'D.PUBLIC.KEPT' already exists.".into(),
    );
    for sql in [
        "create stream if not exists kept on table nosuch",
        "create or replace stream kept on table nosuch",
    ] {
        refused(sql, "002003", "42S02", missing("Table", "D.PUBLIC.NOSUCH"));
    }
    for (i, on) in [
        "table src",
        "table tmp",
        "table d.public.src",
        "view v",
        "dynamic table dt",
        "table dt",
        "event table ev",
        "table hy",
        "table ic",
        "external table ex",
        "stage st",
        "directory table st",
    ]
    .into_iter()
    .enumerate()
    {
        run(&svc, &token, &format!("create stream ok{i} on {on}"));
    }
    // A stream that has lost its source, as v0.23.0 could make one, stays.
    run(&svc, &token, "drop table src");
    assert_eq!(run(&svc, &token, "show streams like 'kept'").len(), 1);
    for sql in [
        "describe stream kept",
        "select get_ddl('stream', 'kept')",
        "drop stream d.public.kept",
    ] {
        run(&svc, &token, sql);
    }
}

/// What can't be the source of a stream (#1570, recorded 2026-12-31).
#[test]
fn what_cant_be_a_streams_source() {
    let (svc, token) = session();
    for sql in [
        "create table src (a int)",
        "create materialized view mv as select a from src",
        "create stage plain",
        "create stage off directory = (enable = false auto_refresh = true)",
        "create stage st directory = (enable = true)",
        "create stream s on table src",
    ] {
        run(&svc, &token, sql);
    }
    let error = |sql: &str| svc.execute(&token, sql).map(|_| ()).unwrap_err().error;
    let unsupported = |kind: &str| {
        format!(
            "Stream target type \"{kind}\" unsupported. Expected one of the following: Table, View, \
             External Table, Directory Table, Event Table, Dynamic Table, Interactive Table."
        )
    };
    for (on, kind) in [
        ("table s", "STREAM"),
        ("view s", "STREAM"),
        ("materialized view mv", "Materialized View"),
    ] {
        let found = error(&format!("create stream x on {on}"));
        assert_eq!(
            (found.code.as_str(), found.sqlstate.as_str(), found.message),
            ("091063", "42601", unsupported(kind)),
            "{on}"
        );
    }
    for (clauses, code, state) in [
        ("on stage plain", "393901", "55000"),
        ("on stage off", "393901", "55000"),
        ("on directory table plain", "002003", "02000"),
        ("", "091062", "42601"),
        ("comment = 'c'", "091062", "42601"),
        ("copy grants", "091062", "42601"),
        ("zzz = 1", "001420", "22023"),
        ("garbage", "001003", "42000"),
        ("on", "001003", "42000"),
        ("on stream s", "001003", "42000"),
        ("on sequence q", "001003", "42000"),
        ("on secure view v", "001003", "42000"),
        ("on transient table src", "001003", "42000"),
        ("on iceberg table src", "001003", "42000"),
        ("on hybrid table src", "001003", "42000"),
        ("on interactive table src", "001003", "42000"),
        ("on table", "001003", "42000"),
        ("on table;", "001003", "42000"),
        (
            "copy grants with tag (g = 'v') on table src",
            "001003",
            "42000",
        ),
        ("copy grants comment = 'c' on table src", "001003", "42000"),
    ] {
        let sql = format!("create or replace stream x {clauses}");
        let found = error(&sql);
        assert_eq!(
            (found.code.as_str(), found.sqlstate.as_str()),
            (code, state),
            "{sql}: {found}"
        );
    }
    let message = error("create stream x on stage plain").message;
    assert_eq!(message, "DIRECTORY not enabled for the stage PLAIN");
    // The name is not looked at first.
    assert_eq!(error("create stream s").code, "091062");
    // The option that an `ALTER` of another property leaves has no `ENABLE`.
    run(
        &svc,
        &token,
        "alter stage st set directory = (auto_refresh = false)",
    );
    for (i, on) in ["stage st", "directory table st"].into_iter().enumerate() {
        run(&svc, &token, &format!("create stream ok{i} on {on}"));
    }
}

/// A query of a stream says that snowmock can't read it, not that it isn't there
/// (#1562).
#[test]
fn a_query_of_a_stream_says_that_it_cant_be_read() {
    let (svc, token) = session();
    for sql in [
        "create table src (a int)",
        "create stream s on table src",
        "create table t (a int)",
        "create view w as select * from src",
        // Taken, as other queries that only snowmock can't plan.
        "create view v as select * from s",
    ] {
        run(&svc, &token, sql);
    }
    let error = |sql: &str| svc.execute(&token, sql).map(|_| ()).unwrap_err().error;
    for sql in [
        "select * from s",
        "select count(*) from d.public.s",
        "select * from t join s on t.a = s.a",
        "with c as (select * from s) select * from c",
        "select (select max(a) from s)",
        "select * from w, s",
        "select * from v",
        "insert into t select a from s",
        "create table t2 as select * from s",
        "merge into t using s on t.a = s.a when not matched then insert values (s.a)",
        "update t set a = s.a from s",
        "delete from t using s where t.a = s.a",
    ] {
        let found = error(sql);
        assert_eq!(found.code, "SNOWMOCK-0001", "{sql}: {found}");
        assert!(
            found
                .message
                .contains("snowmock keeps the definition of stream D.PUBLIC.S and can't read it"),
            "{sql}: {found}"
        );
    }
    // What is no stream, and what a stream is no table for, is as before.
    for sql in [
        "select * from nosuch",
        "select * from w, nosuch",
        "insert into s values (1)",
        "truncate table s",
        "delete from s",
    ] {
        assert_eq!(error(sql).code, "002003", "{sql}");
    }
    // A function over a stream is created, as a view is, and fails when called.
    run(
        &svc,
        &token,
        "create function f() returns int as 'select max(a) from s'",
    );
    assert_eq!(error("select f()").code, "SNOWMOCK-0001");
    // No handler of a script catches it, as with the rest that snowmock can't do.
    let script = "execute immediate $$ begin select * from s; return 'ok'; \
                  exception when other then return 'caught'; end $$";
    assert_eq!(error(script).code, "SNOWMOCK-0001");
    // A table of the stream's name is read.
    run(&svc, &token, "create table s (a int)");
    run(&svc, &token, "select * from s");
}
