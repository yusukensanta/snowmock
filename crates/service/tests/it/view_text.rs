//! `VIEW_DEFINITION` and the `text` of `SHOW VIEWS`, as recorded on Snowflake
//! on 2026-12-26 (#417).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

fn texts(svc: &Service, token: &str, name: &str) -> (String, String) {
    let cell = |sql: &str, column: &str| -> String {
        let out = svc.execute(token, sql).unwrap();
        let at = out.columns.iter().position(|c| c.name == column).unwrap();
        match &out.rows[0][at] {
            Value::Text(text) => text.clone(),
            other => format!("{other:?}"),
        }
    };
    (
        cell(&format!("show views like '{name}'"), "text"),
        cell(
            &format!(
                "select view_definition from information_schema.views where table_name = '{name}'"
            ),
            "VIEW_DEFINITION",
        ),
    )
}

#[test]
fn the_text_of_a_view_is_snowflakes() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("views".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error.message));
    };
    run("create database d");
    run("use schema d.public");
    let check = |name: &str, show: &str, definition: &str| {
        let got = texts(&svc, &token, name);
        assert_eq!(got, (show.to_string(), definition.to_string()), "{name}");
    };
    // The statement, and the texts of `SHOW VIEWS` and `VIEW_DEFINITION`.
    for (name, sql, show, definition) in [
        (
            "W1",
            "CREATE OR REPLACE VIEW d.public.W1 COMMENT = 'c1' AS SELECT 1 a",
            "CREATE OR REPLACE VIEW d.public.W1 comment = 'c1' AS SELECT 1 a",
            "CREATE OR REPLACE VIEW d.public.W1 AS SELECT 1 a",
        ),
        (
            "W2",
            "CREATE OR REPLACE VIEW d.public.W2 (a COMMENT 'x') comment='c2' AS SELECT 1",
            "CREATE OR REPLACE VIEW d.public.W2 (a COMMENT 'x') comment = 'c2' AS SELECT 1",
            "CREATE OR REPLACE VIEW d.public.W2 (a COMMENT 'x') AS SELECT 1",
        ),
        (
            "X1",
            "CREATE OR REPLACE SECURE VIEW d.public.X1 COPY GRANTS COMMENT = 'it''s' AS SELECT 1 a",
            "CREATE OR REPLACE SECURE VIEW d.public.X1 COPY GRANTS comment = 'it''s' AS SELECT 1 a",
            "CREATE OR REPLACE SECURE VIEW d.public.X1 COPY GRANTS AS SELECT 1 a",
        ),
        (
            "X2",
            "CREATE OR REPLACE VIEW d.public.X2 /* c */ comment='a'\n    AS\n    SELECT 'comment = 1' a",
            "CREATE OR REPLACE VIEW d.public.X2 /* c */ comment = 'a' \n    AS\n    SELECT 'comment = 1' a",
            "CREATE OR REPLACE VIEW d.public.X2 /* c */ \n    AS\n    SELECT 'comment = 1' a",
        ),
        (
            "X6",
            "CREATE OR REPLACE VIEW d.public.X6 COMMENT=$$d$$  AS SELECT 1 a",
            "CREATE OR REPLACE VIEW d.public.X6 comment = 'd'  AS SELECT 1 a",
            "CREATE OR REPLACE VIEW d.public.X6  AS SELECT 1 a",
        ),
    ] {
        run(sql);
        check(name, show, definition);
    }

    run("alter view w1 set comment = 'new'");
    check(
        "W1",
        "CREATE OR REPLACE VIEW d.public.W1 comment = 'new' AS SELECT 1 a",
        "CREATE OR REPLACE VIEW d.public.W1 AS SELECT 1 a",
    );
    run("alter view w1 unset comment");
    let plain = "CREATE OR REPLACE VIEW d.public.W1 AS SELECT 1 a";
    check("W1", plain, plain);

    // A view created without the clause gets none.
    run("create or replace view d.public.w5 as select 1 a");
    run("alter view w5 set comment = 'later'");
    let plain = "create or replace view d.public.w5 as select 1 a";
    check("W5", plain, plain);

    run("alter view w5 rename to d.public.w4");
    let renamed = "create or replace view W4 as select 1 a";
    check("W4", renamed, renamed);
    run("create view d.public.\"x3\" comment = 'k' as select 1 a");
    run("alter view \"x3\" rename to \"y 3\"");
    check(
        "y 3",
        "create view \"y 3\" comment = 'k' as select 1 a",
        "create view \"y 3\" as select 1 a",
    );

    // A view can be called `if`, and a value that is no string stays.
    run("create view if comment = 'c' as select 1 a");
    run("alter view if rename to zz");
    check(
        "ZZ",
        "create view ZZ comment = 'c' as select 1 a",
        "create view ZZ as select 1 a",
    );
    let numbered = "create view num (a) comment = 5 as select 1";
    run(numbered);
    check("NUM", numbered, numbered);
}

/// The comment of `SHOW VIEWS`' `text` is escaped as a Java string, and a
/// reserved word that a view is renamed to is quoted (recorded 2026-12-30).
#[test]
fn the_comment_in_the_text_is_escaped() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_600_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("views".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error.message));
    };
    run("create database d");
    run("use schema d.public");
    for (written, shown) in [
        (r"'tab[\t]cr[\r]nl[\n]'", r"'tab[\t]cr[\r]nl[\n]'"),
        (r"'bs[\b]ff[\f]'", r"'bs[\b]ff[\f]'"),
        (
            // `\x` isn't read in a literal yet (#1401).
            "'nul[\\0]soh[\u{1}]vt[\u{b}]'",
            r"'nul[\u0000]soh[\u0001]vt[\u000B]'",
        ),
        (r#"'dq["]q['']back[\\]'"#, r#"'dq[\"]q['']back[\\]'"#),
        ("'del[\u{7f}] a/b $y %z'", "'del[\u{7f}] a/b $y %z'"),
        ("'é 日本 😀'", r"'\u00E9 \u65E5\u672C \uD83D\uDE00'"),
    ] {
        run(&format!(
            "create or replace view v comment = {written} as select 1 a"
        ));
        let (show, _) = texts(&svc, &token, "V");
        assert_eq!(
            show,
            format!("create or replace view v comment = {shown} as select 1 a"),
            "{written}"
        );
    }
    run("create or replace view v as select 1 a");
    for (new, shown) in [
        ("\"SELECT\"", "\"SELECT\""),
        ("\"select\"", "\"select\""),
        ("w", "W"),
    ] {
        run(&format!("alter view d.public.v rename to d.public.{new}"));
        let name = new.trim_matches('"');
        let name = if new.starts_with('"') {
            name.to_string()
        } else {
            name.to_uppercase()
        };
        let (show, _) = texts(&svc, &token, &name);
        assert_eq!(
            show,
            format!("create or replace view {shown} as select 1 a")
        );
        run(&format!("alter view d.public.{new} rename to d.public.v"));
    }
}
