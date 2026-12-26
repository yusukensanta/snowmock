//! `SHOW [USER] FUNCTIONS` and `PROCEDURES`. dbt sends `show user functions in
//! <schema>` before every run. The rows and columns are those that Snowflake
//! gave on 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    let svc = Service::new(Arc::new(clock));
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let token = svc
        .login(&credentials, &RequestedContext::default())
        .unwrap()
        .session_token;
    for sql in ["create database d", "create schema s"] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// Each row but its `created_on`, the values separated by `|`.
fn rows(out: &QueryOutcome) -> Vec<String> {
    let cell = |value: &Value| match value {
        Value::Text(text) => text.clone(),
        Value::Number { unscaled, .. } => unscaled.to_string(),
        other => format!("{other:?}"),
    };
    out.rows
        .iter()
        .map(|row| row[1..].iter().map(cell).collect::<Vec<_>>().join("|"))
        .collect()
}

#[test]
fn functions_are_listed_as_recorded() {
    let (svc, token) = session();
    let run = |sql: &str| svc.execute(&token, sql).unwrap();
    let empty = run("show user functions in d.s");
    assert_eq!(empty.rows.len(), 0);
    let names: Vec<String> = empty
        .columns
        .iter()
        .map(|c| format!("{} {}", c.name, c.ty))
        .collect();
    assert_eq!(
        names.join(", ").replace(" VARCHAR(16777216)", ""),
        "created_on TIMESTAMP_LTZ(3), name, schema_name, is_builtin, is_aggregate, is_ansi, \
         min_num_arguments NUMBER(9,0), max_num_arguments NUMBER(9,0), arguments, description, \
         catalog_name, is_table_function, valid_for_clustering, is_secure, secrets, \
         external_access_integrations, is_external_function, language, is_memoizable, \
         is_data_metric, is_ai_function"
    );
    for sql in [
        "create function uf1 (a int, b varchar default 'x') returns int comment = 'c' as 'a'",
        "create function uf2 () returns table (x int) as 'select 1'",
        "create secure function uf3 (a float) returns float language javascript as 'return A;'",
        "create function ug1 (a number(10,2), b timestamp_ntz(3), c array, d variant, e binary, \
         f date, g boolean, h char(3)) returns number(5,2) as '1'",
        "create function \"ug lower\" () returns timestamp_ltz as 'current_timestamp()'",
        "create function uv1 (a vector(float, 3), b array(number)) returns vector(float, 3) as 'a'",
    ] {
        run(sql);
    }
    let all = [
        "UF1|S|N|N|N|2|2|UF1(NUMBER, DEFAULT VARCHAR) RETURN NUMBER|c|D|N|N|N|||N|SQL|N|N|N",
        "UF2|S|N|N|N|0|0|UF2() RETURN TABLE (X NUMBER)|user-defined function|D|Y|N|N|||N|SQL|N|N|N",
        "UF3|S|N|N|N|1|1|UF3(FLOAT) RETURN FLOAT|user-defined function|D|N|N|Y|||N|JAVASCRIPT|N|N|N",
        "UG1|S|N|N|N|8|8|UG1(NUMBER, TIMESTAMP_NTZ, ARRAY, VARIANT, BINARY, DATE, BOOLEAN, VARCHAR) \
         RETURN NUMBER|user-defined function|D|N|N|N|||N|SQL|N|N|N",
        "UV1|S|N|N|N|2|2|UV1(VECTOR(FLOAT, 3), ARRAY(NUMBER)) RETURN VECTOR(FLOAT, 3)|user-defined \
         function|D|N|N|N|||N|SQL|N|N|N",
        "ug lower|S|N|N|N|0|0|ug lower() RETURN TIMESTAMP_LTZ|user-defined function|D|N|N|N|||N|SQL|N|N|N",
    ];
    for sql in [
        "show user functions in schema d.s",
        "show user functions in d.s",
        "show user functions in s",
        "show user functions in database d",
        "show user functions in account",
        "show user functions like 'u%'",
        "show terse user functions in schema s",
        "/* dbt */ show functions in schema s",
        // Read, and ignored.
        "show user functions in schema s starts with 'zz' limit 1",
    ] {
        assert_eq!(rows(&run(sql)), all, "{sql}");
    }
    assert_eq!(
        rows(&run("show user functions like 'UF1' in schema s")),
        all[..1]
    );
    let missing = svc.execute(&token, "show user functions in nothere");
    let error = missing.map(|_| ()).unwrap_err().error;
    assert_eq!(
        (error.code.as_str(), error.sqlstate.as_str()),
        ("002003", "02000")
    );
}

/// What stands in an argument's default, or between the arguments, is no
/// argument, and the type before it is read however it is written.
#[test]
fn arguments_are_read_whatever_their_defaults_hold() {
    let (svc, token) = session();
    let run = |sql: &str| svc.execute(&token, sql).unwrap();
    for (arguments, shown, count) in [
        ("b number(10, 2) default 5", "DEFAULT NUMBER", "1"),
        ("b varchar  \n default 'x'", "DEFAULT VARCHAR", "1"),
        ("c double precision default 1", "DEFAULT FLOAT", "1"),
        ("a int not null", "NUMBER", "1"),
        (
            "b varchar default 'a,b', c int default 2",
            "DEFAULT VARCHAR, DEFAULT NUMBER",
            "2",
        ),
        (
            "b varchar default ')', c int default 2",
            "DEFAULT VARCHAR, DEFAULT NUMBER",
            "2",
        ),
        ("/* first */ a int, -- c, d\n b int", "NUMBER, NUMBER", "2"),
        (
            "a timestamp with time zone, \"b c\" float",
            "TIMESTAMP_TZ, FLOAT",
            "2",
        ),
        ("", "", "0"),
    ] {
        run(&format!(
            "create or replace function f ({arguments}) returns int as '1'"
        ));
        let row = rows(&run("show user functions")).remove(0);
        let fields: Vec<&str> = row.split('|').collect();
        assert_eq!(
            (fields[5], fields[7]),
            (count, format!("F({shown}) RETURN NUMBER").as_str()),
            "{arguments}"
        );
        let types = shown.replace("DEFAULT ", "");
        run(&format!("drop function f ({types})"));
    }
}

#[test]
fn procedures_are_listed_as_recorded() {
    let (svc, token) = session();
    let run = |sql: &str| svc.execute(&token, sql).unwrap();
    run("create procedure run (s varchar) returns varchar language javascript as 'return S;'");
    run("create function not_one () returns int as '1'");
    let out = run("show user procedures in schema d.s");
    assert_eq!(out.columns.len(), 16);
    assert_eq!(out.columns[15].name, "external_access_integrations");
    assert_eq!(
        rows(&out),
        ["RUN|S|N|N|N|1|1|RUN(VARCHAR) RETURN VARCHAR|user-defined procedure|D|N|N|N||"]
    );
    assert_eq!(rows(&run("show procedures")).len(), 1);
}

/// Commas in the brackets of a default don't end an argument, and the blanks of
/// a type don't count (issue #564, recorded 2026-12-26).
#[test]
fn brackets_in_a_default_and_blanks_in_a_type() {
    let (svc, token) = session();
    let run = |sql: &str| {
        svc.execute(&token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    };
    run(
        "create function d.s.g(a vector( float ,  3 ), b array default [1, 2], \
         c object default {'a': 1, 'b': 2}) returns int as '1'",
    );
    let shown = rows(&run("show user functions like 'g' in schema d.s"));
    assert!(
        shown[0].contains("|G(VECTOR(FLOAT, 3), DEFAULT ARRAY, DEFAULT OBJECT) RETURN NUMBER|"),
        "{shown:?}"
    );
    assert!(shown[0].starts_with("G|S|N|N|N|3|3|"), "{shown:?}");
    run("drop function d.s.g(vector(float,3), array, object)");
    run("create function d.s.h(a vector(float,3)) returns int as '1'");
    run("drop function d.s.h(VECTOR(FLOAT, 3))");
    run(
        "create function d.s.i(a double   precision, b object(\"a,  b\" int ,c int)) returns int as '1'",
    );
    let shown = rows(&run("show user functions like 'i' in schema d.s"));
    assert!(
        shown[0].contains("|I(FLOAT, OBJECT(\"A,  B\" "),
        "{shown:?}"
    );
    run("drop function d.s.i(double precision, object(\"a,  b\" int, c int))");
}
