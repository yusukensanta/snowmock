//! `GET_DDL` of functions and procedures, compared with what a real Snowflake
//! account answered to the same statements on 2026-12-27 (the names of database
//! and schema changed).

use crate::get_ddl_tests::{check, ddl, run, session};

/// The text runs again and gives the same text.
#[track_caller]
fn again(setup: &str, args: &str, want: &str) {
    let s = session();
    run(&s, setup);
    check(&s, args, want);
    let copy = session();
    run(&copy, want);
    check(&copy, args, want);
}

#[test]
fn a_sql_function_with_arguments_that_have_defaults() {
    let setup = "create function f1(a number(10,2), b varchar(5) default 'x') \
                 returns varchar(20) as 'a || b || ''q\\\\n'''";
    again(
        setup,
        "'function', 'f1(number, varchar)'",
        "CREATE OR REPLACE FUNCTION \"F1\"(\"A\" NUMBER(10,2), \"B\" VARCHAR(5) DEFAULT 'x')\nRETURNS VARCHAR(20)\nLANGUAGE SQL\nAS 'a || b || ''q\\\\n''';",
    );
    again(
        setup,
        "'function', 'd.s.f1(number, varchar)', true",
        "CREATE OR REPLACE FUNCTION D.S.F1(\"A\" NUMBER(10,2), \"B\" VARCHAR(5) DEFAULT 'x')\nRETURNS VARCHAR(20)\nLANGUAGE SQL\nAS 'a || b || ''q\\\\n''';",
    );
    again(
        "create function d(a int default 1+2, b string default 'it''s', c date default current_date()) \
         returns int as 'a'",
        "'function', 'D( INTEGER,TEXT , DATE)'",
        "CREATE OR REPLACE FUNCTION \"D\"(\"A\" NUMBER(38,0) DEFAULT 1 + 2, \"B\" VARCHAR DEFAULT 'it''s', \"C\" DATE DEFAULT CURRENT_DATE())\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nAS 'a';",
    );
}

#[test]
fn the_clauses_of_a_function() {
    again(
        "create secure function \"my fn\"(x int) returns int not null strict immutable memoizable \
         comment = 'it''s a \\\\ comment' as '\n  x + 1 -- ''quoted'' \\\\ back\n'",
        "'function', '\"my fn\"(int)'",
        "CREATE OR REPLACE SECURE FUNCTION \"my fn\"(\"X\" NUMBER(38,0))\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nSTRICT\nIMMUTABLE\nMEMOIZABLE COMMENT='it''s a \\\\ comment'\nAS '\n  x + 1 -- ''quoted'' \\\\ back\n';",
    );
    again(
        "create function memo() returns int memoizable as '1'",
        "'function', 'memo()'",
        "CREATE OR REPLACE FUNCTION \"MEMO\"()\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nMEMOIZABLE AS '1';",
    );
    again(
        "create function c1() returns int comment = 'only a comment' as '1'",
        "'function', 'c1()'",
        "CREATE OR REPLACE FUNCTION \"C1\"()\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nCOMMENT='only a comment'\nAS '1';",
    );
    // Neither `TEMPORARY` nor `VOLATILE` nor `CALLED ON NULL INPUT` is written.
    again(
        "create temporary function tmp() returns char(3) null called on null input volatile \
         as '''abc'''",
        "'function', 'tmp()'",
        "CREATE OR REPLACE FUNCTION \"TMP\"()\nRETURNS VARCHAR(3)\nLANGUAGE SQL\nAS '''abc''';",
    );
    again(
        "create function \"a.B\"\"c\"() returns string as '''abc'''",
        "'function', 'd.s.\"a.B\"\"c\"()', true",
        "CREATE OR REPLACE FUNCTION D.S.\"a.B\"\"c\"()\nRETURNS VARCHAR\nLANGUAGE SQL\nAS '''abc''';",
    );
}

#[test]
fn the_types_of_a_function() {
    again(
        "create function ty(a integer, b float, c string, d text, e varchar(16777216), f boolean, \
         g date, h time, i timestamp, j timestamp_tz(3), k variant, l object, m array, n binary, \
         o decimal(5), p char, q double, r timestamp_ltz) returns text as '''x'''",
        "'function', 'ty(int, float, string, text, varchar, boolean, date, time, timestamp, \
         timestamp_tz, variant, object, array, binary, number, char, double, timestamp_ltz)'",
        "CREATE OR REPLACE FUNCTION \"TY\"(\"A\" NUMBER(38,0), \"B\" FLOAT, \"C\" VARCHAR, \"D\" VARCHAR, \"E\" VARCHAR(16777216), \"F\" BOOLEAN, \"G\" DATE, \"H\" TIME(9), \"I\" TIMESTAMP_NTZ(9), \"J\" TIMESTAMP_TZ(3), \"K\" VARIANT, \"L\" OBJECT, \"M\" ARRAY, \"N\" BINARY, \"O\" NUMBER(5,0), \"P\" VARCHAR(1), \"Q\" FLOAT, \"R\" TIMESTAMP_LTZ(9))\nRETURNS VARCHAR\nLANGUAGE SQL\nAS '''x''';",
    );
    again(
        "create function bn(x binary(20), y varchar(10)) returns binary as 'x'",
        "'function', 'bn(binary, varchar)'",
        "CREATE OR REPLACE FUNCTION \"BN\"(\"X\" BINARY(20), \"Y\" VARCHAR(10))\nRETURNS BINARY\nLANGUAGE SQL\nAS 'x';",
    );
    again(
        "create function tf(n int) returns table (a number, \"b\" varchar) as 'select n, ''x'''",
        "'function', 'tf(number)'",
        "CREATE OR REPLACE FUNCTION \"TF\"(\"N\" NUMBER(38,0))\nRETURNS TABLE (\"A\" NUMBER(38,0), \"b\" VARCHAR)\nLANGUAGE SQL\nAS 'select n, ''x''';",
    );
}

#[test]
fn functions_of_other_languages() {
    again(
        "create function js(x float) returns float language javascript strict as 'return X * 2;'",
        "'function', 'js(float)'",
        "CREATE OR REPLACE FUNCTION \"JS\"(\"X\" FLOAT)\nRETURNS FLOAT\nLANGUAGE JAVASCRIPT\nSTRICT\nAS 'return X * 2;';",
    );
    again(
        "create function py(x int) returns int language python immutable runtime_version = '3.11' \
         packages = ('numpy', 'pandas') handler = 'h' comment = 'c' as '\ndef h(x):\n    return x\n'",
        "'function', 'py(number)'",
        "CREATE OR REPLACE FUNCTION \"PY\"(\"X\" NUMBER(38,0))\nRETURNS NUMBER(38,0)\nLANGUAGE PYTHON\nIMMUTABLE\nRUNTIME_VERSION = '3.11'\nARTIFACT_REPOSITORY = snowflake.snowpark.pypi_shared_repository\nPACKAGES = ('numpy','pandas')\nHANDLER = 'h'\nCOMMENT='c'\nAS '\ndef h(x):\n    return x\n';",
    );
}

#[test]
fn procedures() {
    again(
        "create procedure p1(a int, b string default 'z') returns string not null language sql \
         comment = 'proc' execute as caller as 'begin return b; end'",
        "'procedure', 'p1(number, string)'",
        "CREATE OR REPLACE PROCEDURE \"P1\"(\"A\" NUMBER(38,0), \"B\" VARCHAR DEFAULT 'z')\nRETURNS VARCHAR\nLANGUAGE SQL\nCOMMENT='proc'\nEXECUTE AS CALLER\nAS 'begin return b; end';",
    );
    again(
        "create procedure p2() returns table (a int) language sql \
         as 'declare r resultset default (select 1 a); begin return table(r); end'",
        "'procedure', 'p2()'",
        "CREATE OR REPLACE PROCEDURE \"P2\"()\nRETURNS TABLE (\"A\" NUMBER(38,0))\nLANGUAGE SQL\nEXECUTE AS OWNER\nAS 'declare r resultset default (select 1 a); begin return table(r); end';",
    );
    again(
        "create procedure p3() returns float language javascript called on null input volatile \
         execute as owner as 'return 1;'",
        "'procedure', 'p3()'",
        "CREATE OR REPLACE PROCEDURE \"P3\"()\nRETURNS FLOAT\nLANGUAGE JAVASCRIPT\nEXECUTE AS OWNER\nAS 'return 1;';",
    );
    again(
        "create procedure p4(x int) returns int strict immutable as 'begin return x; end'",
        "'procedure', 'd.s.p4(int)', true",
        "CREATE OR REPLACE PROCEDURE D.S.P4(\"X\" NUMBER(38,0))\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nSTRICT\nIMMUTABLE\nEXECUTE AS OWNER\nAS 'begin return x; end';",
    );
    again(
        "create secure procedure rc() returns varchar(5) execute as restricted caller \
         as 'begin return ''a''; end'",
        "'procedure', 'rc()'",
        "CREATE OR REPLACE SECURE PROCEDURE \"RC\"()\nRETURNS VARCHAR(5)\nLANGUAGE SQL\nEXECUTE AS RESTRICTED CALLER\nAS 'begin return ''a''; end';",
    );
}

#[test]
fn a_schema_and_a_database_with_functions_and_procedures() {
    let s = session();
    for sql in [
        "create function b_fn(x int) returns int as 'x'",
        "create function a_fn(x string) returns int as '1'",
        "create function a_fn(x int) returns int as '1'",
        "create procedure pr() returns int as 'begin return 1; end'",
        "create file format ff type = csv",
    ] {
        run(&s, sql);
    }
    let function = |name: &str, ty: &str, body: &str| {
        format!(
            "CREATE OR REPLACE FUNCTION \"{name}\"(\"X\" {ty})\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nAS '{body}';"
        )
    };
    let schema = format!(
        "create or replace schema S;\n\nCREATE OR REPLACE FILE FORMAT FF\n;\n{}\n{}\n{}\n\
         CREATE OR REPLACE PROCEDURE \"PR\"()\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nEXECUTE AS OWNER\nAS 'begin return 1; end';",
        function("A_FN", "NUMBER(38,0)", "1"),
        function("A_FN", "VARCHAR", "1"),
        function("B_FN", "NUMBER(38,0)", "x"),
    );
    check(&s, "'schema', 's'", &schema);
    assert!(ddl(&s, "'database', 'd'").unwrap().contains("\"B_FN\""));
}

#[test]
fn a_return_type_with_words_after_its_scale() {
    let s = session();
    run(
        &s,
        "create function z() returns timestamp(3) with time zone \
         as '''2024-01-02''::timestamp_tz(3)'",
    );
    check(
        &s,
        "'function', 'z()'",
        "CREATE OR REPLACE FUNCTION \"Z\"()\nRETURNS TIMESTAMP_TZ(3)\nLANGUAGE SQL\nAS '''2024-01-02''::timestamp_tz(3)';",
    );
}

#[test]
fn a_function_with_structured_arguments_is_found_by_its_signature() {
    again(
        "create function f(a array(varchar)) returns int as '1'",
        "'function', 'f(array(varchar))'",
        "CREATE OR REPLACE FUNCTION \"F\"(\"A\" ARRAY(VARCHAR))\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nAS '1';",
    );
}

#[test]
fn an_artifact_repository_of_ones_own_is_not_replaced() {
    let s = session();
    let python = "returns int language python runtime_version = '3.11' handler = 'h' as 'x'";
    for (name, clauses) in [
        ("own", "artifact_repository = my_db.s.repo packages = ('x')"),
        (
            "alone",
            "artifact_repository = snowflake.snowpark.pypi_shared_repository",
        ),
    ] {
        let (before, after) = python.split_once("handler").unwrap();
        run(
            &s,
            &format!("create function {name}() {before} {clauses} handler{after}"),
        );
        let err = ddl(&s, &format!("'function', '{name}()'")).unwrap_err();
        assert_eq!(err.code, "SNOWMOCK-0001", "{name}: {err}");
        assert!(err.message.contains("ARTIFACT_REPOSITORY"), "{name}: {err}");
    }
}

#[test]
fn a_function_that_is_not_there_or_cant_be_written() {
    let s = session();
    run(&s, "create function c1() returns int as '1'");
    for name in ["c1", "c1(int)", "nope()", "c1(number(5,1))", "c1(x number)"] {
        let err = ddl(&s, &format!("'function', '{name}'")).unwrap_err();
        assert_eq!(err.code, "002001", "{name}: {err}");
        let want = format!("Object '{name}' does not exist or not authorized.");
        assert!(err.message.contains(&want), "{name}: {err}");
    }
    let err = ddl(&s, "'procedure', 'c1()'").unwrap_err();
    assert_eq!(err.code, "002001", "{err}");

    // A clause that snowmock keeps no facts of would be left out.
    run(
        &s,
        "create function far() returns int language python runtime_version = '3.11' \
         imports = ('@stage/x.py') handler = 'x.f'",
    );
    let err = ddl(&s, "'function', 'far()'").unwrap_err();
    assert_eq!(err.code, "SNOWMOCK-0001", "{err}");
    assert!(err.message.contains("IMPORTS"), "{err}");
    run(
        &s,
        "create function j() returns int language java handler = 'a.b' as 'x'",
    );
    let err = ddl(&s, "'function', 'j()'").unwrap_err();
    assert!(err.message.contains("JAVA"), "{err}");
}

/// Recorded on 2026-12-28: what `ALTER` changed is written like the rest.
#[test]
fn what_alter_changed_is_written() {
    let s = session();
    run(&s, "create function f2(a int) returns int immutable as 'A'");
    run(&s, "alter function f2(int) set comment = 'later ''c'''");
    run(&s, "alter function f2(int) set secure");
    check(
        &s,
        "'function', 'f2(int)'",
        "CREATE OR REPLACE SECURE FUNCTION \"F2\"(\"A\" NUMBER(38,0))\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nIMMUTABLE\nCOMMENT='later ''c'''\nAS 'A';",
    );
    run(&s, "alter function f2(int) unset secure");
    run(&s, "alter function f2(int) unset comment");
    check(
        &s,
        "'function', 'f2(int)'",
        "CREATE OR REPLACE FUNCTION \"F2\"(\"A\" NUMBER(38,0))\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nIMMUTABLE\nAS 'A';",
    );
    run(
        &s,
        "create procedure p1(a int) returns int language sql as 'BEGIN RETURN A; END'",
    );
    run(&s, "alter procedure p1(int) set comment = 'pc'");
    run(&s, "alter procedure p1(int) execute as caller");
    check(
        &s,
        "'procedure', 'p1(int)'",
        "CREATE OR REPLACE PROCEDURE \"P1\"(\"A\" NUMBER(38,0))\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nCOMMENT='pc'\nEXECUTE AS CALLER\nAS 'BEGIN RETURN A; END';",
    );
    run(
        &s,
        "create secure procedure p2() returns int language sql comment='x' as 'BEGIN RETURN 1; END'",
    );
    check(
        &s,
        "'procedure', 'p2()'",
        "CREATE OR REPLACE SECURE PROCEDURE \"P2\"()\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nCOMMENT='x'\nEXECUTE AS OWNER\nAS 'BEGIN RETURN 1; END';",
    );
}
