//! A password or key written in the text of a task or a procedure is masked
//! before it is kept (#1180, ADR 0017).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// Runs statements in a session of its own, with a database, a schema and a
/// user.
fn session() -> impl Fn(&str) -> Result<Vec<Vec<Value>>, SfError> {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    let run = move |sql: &str| {
        svc.execute(&token, sql)
            .map(|out| out.rows)
            .map_err(|e| e.error)
    };
    for sql in ["create database d", "use schema d.public", "create user u"] {
        run(sql).unwrap();
    }
    run
}

/// Built here, so that no text in the repository looks like a key.
fn dummy() -> String {
    format!(
        "dummy{:08x}",
        std::process::id().wrapping_mul(2_654_435_761)
    )
}

fn text(rows: &[Vec<Value>]) -> String {
    format!("{rows:?}")
}

#[test]
fn a_procedure_whose_text_is_masked_does_what_it_did() {
    let (run, s) = (session(), dummy());
    run("create table t (password string)").unwrap();
    run(&format!(
        "create procedure p() returns string language sql as $$ begin \
           alter user u set password = '{s}'; \
           create user v password = '{s}'; \
           create secret c type = generic_string secret_string = '{s}'; \
           insert into t values ('kept'); \
           update t set password = 'changed' where password = 'kept'; \
           return 'done'; end $$"
    ))
    .unwrap();
    for shown in [
        "select get_ddl('procedure', 'p()')",
        "describe procedure p()",
    ] {
        let shown = text(&run(shown).unwrap());
        assert!(!shown.contains(&s), "{shown}");
        assert!(shown.contains("********"), "{shown}");
        assert!(shown.contains("changed"), "{shown}");
    }
    assert_eq!(run("call p()").unwrap(), [[Value::Text("done".into())]]);
    assert_eq!(
        run("select * from t").unwrap(),
        [[Value::Text("changed".into())]]
    );
    for made in ["describe user v", "describe user u"] {
        let shown = text(&run(made).unwrap());
        assert!(shown.contains("********") && !shown.contains(&s), "{shown}");
    }
    run("describe secret c").unwrap();
}

#[test]
fn a_task_and_a_pipe_show_the_mask() {
    let (run, s) = (session(), dummy());
    run(&format!(
        "create task k as alter user u set password = '{s}'"
    ))
    .unwrap();
    // Also one that a block or a variable's text makes.
    run(&format!(
        "begin create task b as alter user u set password = '{s}'; end"
    ))
    .unwrap();
    run(&format!(
        "execute immediate 'create task i as alter user u set password = ''{s}'''"
    ))
    .unwrap();
    run("create task m as select 1").unwrap();
    run(&format!(
        "alter task m modify as alter user u set password = '{s}'"
    ))
    .unwrap();
    for shown in ["show tasks", "select get_ddl('task', 'k')"] {
        let shown = text(&run(shown).unwrap());
        assert!(!shown.contains(&s), "{shown}");
        assert!(shown.contains("********"), "{shown}");
    }
    // snowmock runs no task, so only the text of one changes.
    assert_eq!(run("execute task k").unwrap_err().code, "SNOWMOCK-0001");
}

#[test]
fn a_function_returns_the_text_it_is_given() {
    let run = session();
    let value = "alter user u set password = 'x'";
    run("create function f() returns string as $$ 'alter user u set password = ''x''' $$").unwrap();
    assert_eq!(run("select f()").unwrap(), [[Value::Text(value.into())]]);
}

/// So that what is masked in them changes their text only.
#[test]
fn no_body_in_another_language_runs() {
    let (run, s) = (session(), dummy());
    for (name, language, handler, body) in [
        (
            "j",
            "javascript",
            "",
            "return \"alter user u set password = '{s}'\";",
        ),
        (
            "y",
            "python",
            "runtime_version = '3.11' packages = ('snowflake-snowpark-python') handler = 'h'",
            "def h(x):\n    return \"alter user u set password = '{s}'\"",
        ),
    ] {
        let body = body.replace("{s}", &s);
        for kind in ["procedure", "function"] {
            run(&format!(
                "create {kind} {name}() returns string language {language} {handler} \
                 as $$ {body} $$"
            ))
            .unwrap();
        }
        let shown = text(&run(&format!("select get_ddl('function', '{name}()')")).unwrap());
        assert!(!shown.contains(&s) && shown.contains("********"), "{shown}");
        for call in [format!("call {name}()"), format!("select {name}()")] {
            let error = run(&call).unwrap_err();
            assert_eq!(error.code, "SNOWMOCK-0001", "{call}: {}", error.message);
        }
    }
}
