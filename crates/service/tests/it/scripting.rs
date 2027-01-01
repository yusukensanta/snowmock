//! Blocks of Snowflake Scripting: what the recordings in `recorded_scripting` don't
//! have.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_core::{SfError, Timestamp, Value, VirtualClock};
use snowmock_service::{Bind, Credentials, RequestedContext, Service};

fn session() -> (Service, String) {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
    let svc = Service::new(clock);
    let credentials = Credentials {
        account: Some("acme".into()),
        user: Some("tester".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    svc.execute(&token, "create database d").unwrap();
    (svc, token)
}

fn run(svc: &Service, token: &str, sql: &str) -> Vec<Vec<Value>> {
    svc.execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
        .rows
}

fn fails(svc: &Service, token: &str, sql: &str) -> SfError {
    match svc.execute(token, sql) {
        Ok(out) => panic!("{sql}: {:?}", out.rows),
        Err(failed) => failed.error,
    }
}

fn number(n: i128) -> Value {
    Value::Number {
        unscaled: n,
        scale: 0,
    }
}

/// In a statement a variable has its own type, whatever its value looks like.
#[test]
fn a_variable_has_its_type_in_a_statement() {
    let (svc, token) = session();
    let block = "declare
          i int := 1; n number(5,2) := 1.5; f float := 1.5; d date := '2024-01-02';
          b boolean := true; t timestamp_ntz(3) := '2024-01-02 03:04:05.678'; e int;
          v variant := 1; a array := [1]; x := 7; y := 1.25;
        begin
          create or replace table types as select :i as i, :n as n, :f as f, :d as d, :b as b,
            :t as t, :e as e, :v as v, :a as a, :x as x, :y as y;
          create or replace table more (i int, n number(5,2), d date, t timestamp_ntz, v variant);
          insert into more select :i, :n, :d, :t, :v;
          insert into more values (:i, :n, :d, :t, null);
        end";
    run(&svc, &token, block);
    let out = svc.execute(&token, "select * from types").unwrap();
    let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
    assert_eq!(
        types,
        [
            "NUMBER(38,0)",
            "NUMBER(5,2)",
            "FLOAT",
            "DATE",
            "BOOLEAN",
            "TIMESTAMP_NTZ(3)",
            "NUMBER(38,0)",
            "VARIANT",
            "ARRAY",
            "NUMBER(38,0)",
            "FLOAT"
        ]
    );
    let same = "select count(*) from more m, types t where m.i = t.i and m.n = t.n and m.d = t.d and m.t = t.t";
    assert_eq!(run(&svc, &token, same), [[number(2)]]);
}

/// Texts are values, whatever is in them.
#[test]
fn a_text_changes_no_statement() {
    let (svc, token) = session();
    for text in [
        "it''s",
        "a\\\\b",
        "$$x$$",
        "'' or 1=1 --",
        "?",
        ":x",
        "日本",
    ] {
        let plain = run(&svc, &token, &format!("select '{text}'"));
        for how in [
            "let r varchar; select :x into :r; return r;",
            "return x || '';",
            "create or replace table o as select :x as v; let r varchar; select v into :r from o; return r;",
            "let r varchar; execute immediate 'create or replace table o as select ? as v' using (x); select v into :r from o; return r;",
        ] {
            let sql = format!("begin let x varchar := '{text}'; {how} end");
            assert_eq!(run(&svc, &token, &sql), plain, "{sql}");
        }
        let sql = format!(
            "begin let x varchar := '{text}'; create or replace table c (a int) comment = :x; end"
        );
        run(&svc, &token, &sql);
    }
}

#[test]
fn statements_of_a_block_are_the_sessions() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (a int)");
    run(
        &svc,
        &token,
        "begin create schema other; use schema public; insert into t values (1), (2); select a + 1 as b from t order by a; end",
    );
    // The block's own answer comes after those of its statements.
    let last = "select * from table(result_scan(last_query_id()))";
    assert_eq!(run(&svc, &token, last), [[Value::Null]]);
    run(
        &svc,
        &token,
        "begin select a + 1 as b from t order by a; end",
    );
    let inner = "select b from table(result_scan(last_query_id(-2)))";
    assert_eq!(run(&svc, &token, inner), [[number(2)], [number(3)]]);
}

#[test]
fn a_transaction_belongs_to_one_block() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (a int)");
    let count = |n: i128| assert_eq!(run(&svc, &token, "select count(*) from t"), [[number(n)]]);
    let open = fails(
        &svc,
        &token,
        "begin begin transaction; insert into t values (1); end",
    );
    assert_eq!(open.code, "090232");
    count(0);
    // A failure rolls back too, and one of snowmock's own is told.
    let sql = "begin begin transaction; insert into t values (1); select nosuch; end";
    assert_eq!(fails(&svc, &token, sql).code, "090232");
    count(0);
    // One in the client's transaction writes in it, and can't end it.
    run(&svc, &token, "begin");
    run(&svc, &token, "begin insert into t values (1); end");
    for sql in [
        "begin commit; end",
        "begin rollback; end",
        "begin execute immediate 'commit'; end",
    ] {
        assert_eq!(fails(&svc, &token, sql).code, "090232", "{sql}");
    }
    count(1);
    run(&svc, &token, "rollback");
    count(0);
}

/// As recorded on 2026-12-31 (#1614).
#[test]
fn a_block_that_ends_in_its_transaction_undoes_a_temporary_table() {
    let (svc, token) = session();
    run(&svc, &token, "create temporary table tt (a int)");
    run(&svc, &token, "create table pp (a int)");
    run(&svc, &token, "insert into tt values (0)");
    for sql in [
        "begin begin transaction; insert into tt values (1); insert into pp values (1); end",
        "begin begin transaction; update tt set a = 5; delete from tt where a = 9; end",
        "begin begin transaction; insert into tt values (1); select 1 / 0; end",
        "begin begin transaction; insert overwrite into tt values (7); end",
    ] {
        assert_eq!(fails(&svc, &token, sql).code, "090232", "{sql}");
        assert_eq!(
            run(&svc, &token, "select a from tt"),
            [[number(0)]],
            "{sql}"
        );
        assert_eq!(
            run(&svc, &token, "select count(*) from pp"),
            [[number(0)]],
            "{sql}"
        );
    }
    run(
        &svc,
        &token,
        "begin begin transaction; insert overwrite into tt values (7); commit; end",
    );
    assert_eq!(run(&svc, &token, "select a from tt"), [[number(7)]]);
}

#[test]
fn nothing_runs_when_a_block_has_an_error_that_can_be_told() {
    let (svc, token) = session();
    for (rest, code) in [
        ("return nosuch;", "000904"),
        ("select :nosuch;", "000904"),
        ("nosuch 1;", "001003"),
        ("let x := 1; let x := 2;", "092210"),
        ("let x int; select 1, 2 into :x;", "092216"),
        ("for r in c do null; end for;", "000904"),
        ("let r resultset := (call p() into x);", "001003"),
        ("let r resultset := (selec 1);", "001003"),
        ("let c cursor for selec 1;", "001003"),
        ("open nosuch;", "000904"),
        ("break;", "092208"),
        ("for i in 1 to 3 do i := 2; end for;", "092237"),
        ("loop null; end while;", "001003"),
        ("raise nosuch;", "000904"),
        ("raise;", "092204"),
        (
            "begin null; exception when nosuch then null; end;",
            "000904",
        ),
        (
            "begin null; exception when other then nosuch 1; end;",
            "001003",
        ),
        ("return r.a;", "000904"),
        ("return ?;", "092240"),
        (
            "let x int := 1; create table t (a int default :x);",
            "SNOWMOCK-0001",
        ),
        ("return $nosuch;", "002211"),
        ("grant nosuch;", "001003"),
        ("return 1 end; return 2;", "001003"),
        ("if (1 = 1) then end if;", "001003"),
    ] {
        let sql = format!("begin create table made (a int); {rest} end");
        assert_eq!(fails(&svc, &token, &sql).code, code, "{sql}");
        assert_eq!(
            fails(&svc, &token, "select * from made").code,
            "002003",
            "{sql}"
        );
    }
}

#[test]
fn describing_a_block_runs_nothing() {
    let (svc, token) = session();
    let sql = "begin create table made (a int); return 1; end";
    let out = svc.describe(&token, sql, &BTreeMap::new()).unwrap();
    assert_eq!((out.columns.len(), out.rows.len()), (1, 0));
    assert_eq!(fails(&svc, &token, "select * from made").code, "002003");
}

#[test]
fn blocks_end() {
    let (svc, token) = session();
    run(&svc, &token, "set q = 'begin execute immediate $q; end'");
    assert_eq!(fails(&svc, &token, "execute immediate $q").code, "090235");
    let deep = |n: usize| format!("{}return 1;{}", "begin ".repeat(n), " end;".repeat(n));
    assert_eq!(run(&svc, &token, &deep(50)), [[number(1)]]);
    assert_eq!(fails(&svc, &token, &deep(5000)).code, "SNOWMOCK-0001");
}

/// The session's formats are for what a user writes.
#[test]
fn a_date_in_a_statement_is_the_variables() {
    let (svc, token) = session();
    for (parameter, format) in [
        ("date_input_format", "YYYY-DD-MM"),
        ("timestamp_input_format", "YYYY-DD-MM HH24:MI:SS.FF"),
        ("time_input_format", "HH24.MI"),
    ] {
        run(
            &svc,
            &token,
            &format!("alter session set {parameter} = '{format}'"),
        );
    }
    let sql = "begin
          let d date := to_date('2024-03-04', 'YYYY-MM-DD');
          let n timestamp_ntz := to_timestamp_ntz('2024-03-04 05:06:07', 'YYYY-MM-DD HH24:MI:SS');
          let t time := to_time('05:06:07', 'HH24:MI:SS');
          create or replace table made as select :d as d, :n as n, :t as t;
          let r varchar;
          select to_char(d, 'MM/DD') || to_char(n, 'MM/DD HH24:MI') || to_char(t, 'HH24:MI:SS')
            into :r from made;
          return r;
        end";
    let text = Value::text("03/0403/04 05:0605:06:07");
    assert_eq!(run(&svc, &token, sql), [[text]]);
}

#[test]
fn a_case_computes_its_operand_once() {
    let (svc, token) = session();
    run(&svc, &token, "create sequence s");
    let sql = "begin case ((select s.nextval)) when 5 then return 5; when 2 then return 2; else return 0; end; end";
    assert_eq!(run(&svc, &token, sql), [[number(0)]]);
}

#[test]
fn a_colon_behind_a_value_opens_a_path() {
    let (svc, token) = session();
    for sql in [
        "create stage s1 file_format = (type = json)",
        "copy into @s1 from (select object_construct('a', 5))",
        "create table t (a int)",
        "begin copy into t from (select $1:a::int from @s1); end",
        "begin let a int := 9; copy into t from (select $1:a::int from @s1) force = true; end",
    ] {
        run(&svc, &token, sql);
    }
    assert_eq!(
        run(&svc, &token, "select a from t"),
        [[number(5)], [number(5)]]
    );
}

/// Snowflake's answer isn't recorded, so a bind of the client isn't taken for one.
#[test]
fn a_block_takes_no_binds() {
    let (svc, token) = session();
    let binds = BTreeMap::from([(1, Bind::new("TEXT", Some("a")))]);
    let failed = svc.execute_with_binds(&token, "begin return :1; end", &binds);
    assert!(failed.is_err());
}

/// `;` and the words of the language in strings, comments, names and `CASE`.
#[test]
fn a_block_is_cut_where_it_should_be() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (a int, \"end\" int)");
    let sql = "DECLARE -- begin
          \"End\" int := 1; /* ; end */
        BEGIN
          INSERT INTO t (a, \"end\") SELECT CASE WHEN 1 = 1 THEN 5 END, CASE 1 WHEN 1 THEN 6 ELSE 7 END;
          IF ((SELECT COUNT(*) FROM t WHERE a = 5) = 1 AND NOT (1 = 2)) THEN
            LET s := 'end; begin';
            RETURN s || ';' || \"End\" || $$;end;$$;
          END IF;
        END;";
    let text = Value::text("end; begin;1;end;");
    assert_eq!(run(&svc, &token, sql), [[text]]);
}

/// Else the block would go on as if Snowflake had failed.
#[test]
fn what_snowmock_lacks_is_not_caught() {
    let (svc, token) = session();
    for how in ["", "continue"] {
        for lacks in [
            "execute immediate 'call system$send_email()'",
            "execute immediate 'begin await all; end'",
            "select to_geography('x')",
            "let d := to_geography('x')",
        ] {
            let sql = format!(
                "begin {lacks}; return 1; exception when statement_error or expression_error {how} then return 2; when other {how} then return 3; end"
            );
            let code = fails(&svc, &token, &sql).code;
            let expected = if lacks.contains("to_geography") {
                "002139"
            } else {
                "SNOWMOCK-0001"
            };
            assert_eq!(code, expected, "{sql}");
        }
    }
}

#[test]
fn ddl_that_fails_has_ended_the_transaction() {
    let (svc, token) = session();
    run(&svc, &token, "create table tt (a int)");
    run(&svc, &token, "alter session set autocommit = false");
    let sql = "begin begin transaction; create table tt (a int); return 1;
         exception when other then insert into tt values (5); return 'ok'; end";
    assert_eq!(run(&svc, &token, sql), [[Value::text("ok")]]);
    assert_eq!(run(&svc, &token, "select a from tt"), [[number(5)]]);
}

#[test]
fn a_loop_without_an_end_is_stopped() {
    let (svc, token) = session();
    for sql in [
        "begin loop null; end loop; end",
        "begin loop loop break; end loop; end loop; end",
        "begin for i in 1 to 999999999 do null; end for; end",
        "begin loop null; end loop; exception when other then return 1; end",
    ] {
        assert_eq!(fails(&svc, &token, sql).code, "SNOWMOCK-0001", "{sql}");
    }
    assert_eq!(run(&svc, &token, "begin return 1; end"), [[number(1)]]);
}

#[test]
fn a_handler_does_not_leave_the_loop_around_it() {
    let (svc, token) = session();
    for (leave, code) in [
        ("break", "SNOWMOCK-0001"),
        ("continue", "SNOWMOCK-0001"),
        ("break l", "SNOWMOCK-0001"),
        ("loop break l; end loop", "SNOWMOCK-0001"),
        ("break k", "092209"),
    ] {
        let sql = format!(
            "begin for i in 1 to 2 do
               begin for j in 1 to 3 do select 1/0; end for l;
               exception when other continue then {leave}; end;
             end for l; end"
        );
        assert_eq!(fails(&svc, &token, &sql).code, code, "{sql}");
    }
    let sql = "declare s varchar := ''; begin
         begin select 1/0; s := s || 'n';
         exception when other continue then for i in 1 to 3 do s := s || i; break; end for; end;
         return s; end";
    assert_eq!(run(&svc, &token, sql), [[Value::text("1n")]]);
}

#[test]
fn loops_run_statements_with_their_variables() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (i int, j int)");
    let sql = "declare total int := 0; begin
          for i in 1 to 20 do
            for j in reverse 1 to 3 do
              if (j = 2) then continue; end if;
              insert into t values (:i, :j);
            end for;
            exit when_ten;
          end for when_ten;
          select count(*) into :total from t;
          return total;
        end";
    assert_eq!(run(&svc, &token, sql), [[number(2)]]);
}

/// The columns and types of the statement are those of the block.
#[test]
fn a_block_returns_a_table() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "create table t (a int, b varchar(5), c number(5,2))",
    );
    run(
        &svc,
        &token,
        "insert into t values (1, 'x', 1.5), (2, null, 2.25)",
    );
    let plain = svc.execute(&token, "select * from t order by a").unwrap();
    for sql in [
        "begin let r resultset := (select * from t order by a); return table(r); end",
        "declare c cursor for select * from t order by a; begin open c; return table(resultset_from_cursor(c)); end",
        "begin let r resultset := (execute immediate 'select * from t order by a'); let s int := 0; for x in r do s := s + x.a; end for; return table(r); end",
    ] {
        let out = svc.execute(&token, sql).unwrap();
        assert_eq!(
            (&out.columns, &out.rows),
            (&plain.columns, &plain.rows),
            "{sql}"
        );
        let kept = svc.execute(&token, "select * from table(result_scan(last_query_id()))");
        assert_eq!(kept.unwrap().rows, plain.rows, "{sql}");
    }
}

#[test]
fn a_statement_of_a_result_set_runs_once() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (a int)");
    let sql = "declare r resultset; n int := 1; begin
          r := (insert into t values (:n));
          for i in 1 to 2 do r := (insert into t select max(a) + 1 from t); end for;
          let s int := 0;
          for x in r do s := s + x.\"number of rows inserted\"; end for;
          return s || ',' || (select count(*) from t);
        end";
    assert_eq!(run(&svc, &token, sql), [[Value::text("1,3")]]);
}

#[test]
fn a_procedure_is_called_with_binds() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "create procedure p(a int, b varchar, c date default '2024-01-02'::date) returns varchar language sql as 'begin return a || b || c; end'",
    );
    let binds = |values: &[(&str, &str)]| {
        let binds = values.iter().map(|(kind, v)| Bind::new(*kind, Some(v)));
        (1..).zip(binds).collect::<BTreeMap<usize, Bind>>()
    };
    let call = |sql: &str, values: &[(&str, &str)]| {
        svc.execute_with_binds(&token, sql, &binds(values))
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
            .rows
    };
    let is = |text: &str| vec![vec![Value::text(text)]];
    let both = [("FIXED", "7"), ("TEXT", "x")];
    assert_eq!(call("call p(?, ?)", &both), is("7x2024-01-02"));
    assert_eq!(
        call("call p(:2::int, :1)", &[("TEXT", "y"), ("TEXT", "8")]),
        is("8y2024-01-02")
    );
    assert_eq!(
        call(
            "call p(b => ?, a => 1 + ?)",
            &[("TEXT", "z"), ("FIXED", "1")]
        ),
        is("2z2024-01-02")
    );
    let sql = "begin let n int := 3; let r varchar; call p(:n * 2, 'in') into r; return r; end";
    assert_eq!(call(sql, &[]), is("6in2024-01-02"));
    // Described, it runs nothing and has the declared type.
    let out = svc.describe(&token, "call p(?, ?)", &binds(&both)).unwrap();
    assert_eq!((out.columns[0].name.as_str(), out.rows.len()), ("P", 0));
}

/// A caller's session is as before when a procedure with its owner's rights ends, also
/// with an error.
#[test]
fn a_function_runs_its_block_for_each_row() {
    let (svc, token) = session();
    for sql in [
        "create table t (a int, s varchar)",
        "insert into t values (1, 'it''s \\\\ \"q\"'), (2, null), (3, 'z')",
        "create function twice(s varchar) returns varchar as 'begin if (s is null) then return ''none''; end if; return s || s; end'",
        "create function fails(a int) returns int as 'begin return 1 / (a - 2); end'",
        "create function home() returns varchar as 'begin return current_schema(); end'",
        "create function zone() returns varchar as 'begin return to_varchar(current_timestamp(), ''TZH''); end'",
        "create function longer(n int) returns int as 'declare i int := 0; begin while (i < n) do i := i + 1; end while; return i; end'",
    ] {
        run(&svc, &token, sql);
    }
    let rows = run(&svc, &token, "select twice(s) from t order by a");
    let text = r#"it's \ "q""#;
    assert_eq!(
        rows,
        [text.repeat(2).as_str(), "none", "zz"].map(|t| vec![Value::text(t)])
    );
    // A row that isn't asked for has no error.
    let sql = "select case when a = 2 then 0 else fails(a) end from t order by a";
    assert_eq!(
        run(&svc, &token, sql),
        [[number(-1)], [number(0)], [number(1)]]
    );
    let error = fails(&svc, &token, "select fails(a) from t");
    assert_eq!(error.code, "100051");
    assert_eq!(
        run(&svc, &token, "select longer(5), longer(0)"),
        [[number(5), number(0)]]
    );
    assert_eq!(
        fails(&svc, &token, "select longer(2000000)").code,
        "SNOWMOCK-0001"
    );
    // Two calls inside each other, and in all kinds of statements.
    assert_eq!(
        run(
            &svc,
            &token,
            "select longer(longer(a)) from t where longer(a) = 3"
        ),
        [[number(3)]]
    );
    run(
        &svc,
        &token,
        "insert into t select longer(a) + 10, twice('i') from t where a = 1",
    );
    run(
        &svc,
        &token,
        "update t set s = twice(s) where longer(a) = 11",
    );
    run(&svc, &token, "delete from t where longer(a) < 11");
    assert_eq!(
        run(&svc, &token, "select * from t"),
        [[number(11), Value::text("iiii")]]
    );
    // The session's settings hold in it, and its own schema is the current one.
    run(&svc, &token, "alter session set timezone = 'Asia/Tokyo'");
    assert_eq!(run(&svc, &token, "select zone()"), [[Value::text("+09")]]);
    run(&svc, &token, "create schema other");
    assert_eq!(
        run(&svc, &token, "select public.home()"),
        [[Value::text("PUBLIC")]]
    );
    // One that gives new values isn't computed twice.
    run(
        &svc,
        &token,
        "create function public.r() returns int as 'begin return abs(mod(random(), 3)); end'",
    );
    run(
        &svc,
        &token,
        "create function public.same(a int) returns boolean as 'a = a'",
    );
    let twice = "select count(*) from (select public.r() x from public.t where x = 1) where x <> 1";
    for sql in [twice, "select public.same(public.r())"] {
        assert_eq!(fails(&svc, &token, sql).code, "SNOWMOCK-0001", "{sql}");
    }
    let sql = "select public.same(public.longer(1))";
    assert_eq!(run(&svc, &token, sql), [[Value::Boolean(true)]]);
    // A block can call it.
    let sql = "begin let n int := public.longer(4); return n; end";
    assert_eq!(run(&svc, &token, sql), [[number(4)]]);
}

#[test]
fn a_procedure_leaves_the_session_alone() {
    let (svc, token) = session();
    for sql in [
        "create schema other",
        "use schema other",
        "create table t (a int)",
        "insert into t values (5)",
        "create procedure mine() returns int language sql as 'begin return (select max(a) from t); end'",
        "create procedure broken() returns int language sql as 'begin select 1/0; end'",
        "create procedure callers() returns varchar language sql execute as caller as 'begin set v = 7; return 1; end'",
        "create procedure nested() returns int language sql as 'begin let r int; call other.callers() into r; return r; end'",
        "use schema public",
    ] {
        run(&svc, &token, sql);
    }
    assert_eq!(run(&svc, &token, "call other.mine()"), [[number(5)]]);
    assert_eq!(fails(&svc, &token, "call other.broken()").code, "100051");
    // What an owner's procedure calls has no more rights than it.
    assert_eq!(fails(&svc, &token, "call other.nested()").code, "090236");
    let schema = "select current_schema()";
    assert_eq!(run(&svc, &token, schema), [[Value::text("PUBLIC")]]);
    run(&svc, &token, "call other.callers()");
    assert_eq!(run(&svc, &token, "select $v"), [[number(7)]]);
}

#[test]
fn a_procedures_table_stands_in_a_from() {
    let (svc, token) = session();
    for sql in [
        "create table t (a int, b varchar)",
        "insert into t values (1, 'x'), (2, 'y')",
        "create procedure rows_of(n int) returns table (k number(10,2), v varchar) language sql as 'declare r resultset; begin r := (select a, b from t where a >= :n order by a); return table(r); end'",
        "create table copied as select 0 as k, 'z' as v",
        "insert into copied select * from table(rows_of(1))",
    ] {
        run(&svc, &token, sql);
    }
    let sql = "select x.v, y.k::int from table(rows_of(1)) x join table(public.rows_of(2)) y on x.k <= y.k order by 1";
    let y = |v: &str| vec![Value::text(v), number(2)];
    assert_eq!(run(&svc, &token, sql), [y("x"), y("y")]);
    assert_eq!(
        run(&svc, &token, "select count(*) from copied"),
        [[number(3)]]
    );
}

/// A body is checked for its shape only: a statement that snowmock can't read may be
/// one of Snowflake's.
#[test]
fn a_table_of_a_procedure_is_read_in_an_expression() {
    let (svc, token) = session();
    for sql in [
        "create table log (a int)",
        "create procedure p() returns table (x int) language sql as
           'declare r resultset; begin insert into log values (1); r := (select 5); return table(r); end'",
    ] {
        run(&svc, &token, sql);
    }
    let sql = "begin let n int := (select max(x) from table(p())); return n; end";
    assert_eq!(run(&svc, &token, sql), [[number(5)]]);
    run(
        &svc,
        &token,
        "create temporary table t as select * from table(p()) as q(m)",
    );
    assert_eq!(run(&svc, &token, "select m from t"), [[number(5)]]);
    let logged = "select count(*) from log";
    assert_eq!(run(&svc, &token, logged), [[number(2)]]);
    run(
        &svc,
        &token,
        "create procedure q(n int) returns table (x int) language sql as
           'declare r resultset; begin r := (select :n + 1); return table(r); end'",
    );
    let sql = "select a.x, b.x from table(q((select max(x) from table(q(1))))) a, table(q(5)) b";
    assert_eq!(run(&svc, &token, sql), [[number(3), number(6)]]);
    // A statement that can't be read runs no procedure.
    assert_eq!(
        fails(&svc, &token, "select * from table(p()) where").code,
        "001003"
    );
    assert_eq!(run(&svc, &token, logged), [[number(2)]]);
}

#[test]
fn a_procedure_runs_with_the_rights_that_alter_gave_it() {
    let (svc, token) = session();
    for sql in [
        "create procedure p() returns varchar language sql as 'begin return current_schema(); end'",
        "create procedure restricted() returns int language sql execute as restricted caller as 'begin return 1; end'",
        "create procedure points() returns geography language sql as 'begin return 1; end'",
        "create schema other",
    ] {
        run(&svc, &token, sql);
    }
    let call = |expected: &str| {
        let rows = run(&svc, &token, "call public.p()");
        assert_eq!(rows, [[Value::text(expected)]]);
    };
    call("PUBLIC");
    run(&svc, &token, "alter procedure public.p() execute as caller");
    call("OTHER");
    run(&svc, &token, "alter procedure public.p() execute as owner");
    call("PUBLIC");
    for name in ["restricted", "points"] {
        let error = fails(&svc, &token, &format!("call public.{name}()"));
        assert_eq!(error.code, "SNOWMOCK-0001", "{name}");
    }
}

#[test]
fn a_procedure_with_unknown_statements_is_created() {
    let (svc, token) = session();
    for body in [
        "begin alter task x resume; call system$wait(1); return 1; end",
        "begin copy files into @a from @b; let r := async (select 1); await r; return 1; end",
        "declare x vector(float, 3); begin for i in 1 to 3 do something new; end for; end",
        "begin create or replace dynamic table d target_lag = '1 minute' warehouse = w as select 1 as a; return 'x'; end",
    ] {
        let body = body.replace('\'', "''");
        let sql =
            format!("create or replace procedure p() returns varchar language sql as '{body}'");
        run(&svc, &token, &sql);
    }
    for body in [
        "select 1",
        "begin return 1;",
        "begin if (true) then return 1; end; end",
    ] {
        let sql = format!("create procedure q() returns varchar language sql as '{body}'");
        assert_eq!(fails(&svc, &token, &sql).code, "001003", "{body}");
    }
}

#[test]
fn a_function_with_a_block_reads_the_session() {
    let (svc, token) = session();
    for (name, what) in [
        (
            "whose",
            "current_account() || current_user() || current_role()",
        ),
        ("told", "current_statement()"),
        ("roles", "current_available_roles()"),
        ("txn", "current_transaction()"),
    ] {
        let sql = format!(
            "create function {name}() returns string language sql as 'begin return {what}; end'"
        );
        run(&svc, &token, &sql);
    }
    let outside = run(
        &svc,
        &token,
        "select current_account() || current_user() || current_role()",
    );
    assert_eq!(run(&svc, &token, "select whose()"), outside);
    let told = vec![vec![Value::Text("select told()".into())]];
    assert_eq!(run(&svc, &token, "select told()"), told);
    // What the block can't see is refused, not answered wrongly.
    for sql in ["select roles()", "select txn()"] {
        assert_eq!(fails(&svc, &token, sql).code, "SNOWMOCK-0001", "{sql}");
    }
}

/// A text that is appended to in place has what computing it anew would give (#828).
#[test]
fn appending_to_a_text_is_concatenating_it() {
    let (svc, token) = session();
    let value = |body: &str| run(&svc, &token, body).remove(0).remove(0);
    for (body, want) in [
        (
            "declare s varchar default 'a'; n int default 2; begin s := s || 'b' || n || 3; return s; end",
            "ab23",
        ),
        // The variable again, on the right.
        (
            "declare s varchar default 'ab'; begin s := s || s || '.' || s; return s; end",
            "abab.ab",
        ),
        (
            "declare s varchar(4) default 'é'; begin s := s || 'éé'; s := s || 'é'; return s; end",
            "éééé",
        ),
        ("begin let s := 'x'; s := s || 'y'; return s; end", "xy"),
    ] {
        assert_eq!(value(body), Value::text(want), "{body}");
    }
    let null = "declare s varchar default 'a'; t varchar; begin s := s || t; return s; end";
    assert_eq!(value(null), Value::Null);
    let too_long = "declare s varchar(2) default 'a'; begin s := s || 'bc'; return s; end";
    assert_eq!(fails(&svc, &token, too_long).code, "100078");
}

/// The values of a column that is converted share queries of the engine (#828).
#[test]
fn a_table_of_more_rows_than_one_query_converts() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "create procedure p(bad int) returns table (a number(10,2)) language sql as \
         'declare r resultset; begin r := (select iff(n = :bad, 1e9, n + 0.005)::number(20,3) \
         from (select seq4() n from table(generator(rowcount => 2500))) order by n); return table(r); end'",
    );
    let rows = run(&svc, &token, "call p(-1)");
    let cents = |n: i128| Value::Number {
        unscaled: n,
        scale: 2,
    };
    assert_eq!(rows.len(), 2500);
    assert_eq!(rows[0], [cents(1)]);
    assert_eq!(rows[1001], [cents(100_101)]);
    assert_eq!(rows[2499], [cents(249_901)]);
    // A value that doesn't fit, behind the first query's.
    assert_eq!(fails(&svc, &token, "call p(1500)").code, "100046");
}

/// Batched conversions fail as converting value by value does: for the first row (#828).
#[test]
fn the_error_of_a_returned_table_is_that_of_its_first_row() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "create procedure p() returns table (a number(3,0), b number(3,0)) language sql as \
         'declare r resultset; begin r := (select column1::number(10,0), column2::number(10,0) \
         from values (1, 20000, 1), (30000, 1, 2) order by column3); return table(r); end'",
    );
    let error = fails(&svc, &token, "call p()");
    assert_eq!(error.code, "100046");
    assert!(error.message.contains("value 20000"), "{error}");
}

/// A procedure in a `FROM` takes no variable of the block, a function does
/// (recorded 2026-12-27).
#[test]
fn a_variable_is_no_argument_of_a_procedure_in_a_from() {
    let (svc, token) = session();
    run(
        &svc,
        &token,
        "create procedure p(n int) returns table (a int) language sql as begin let r resultset := (select :n); return table(r); end",
    );
    run(
        &svc,
        &token,
        "create function f(n int) returns table (a int) as 'select n'",
    );
    for (statement, at) in [
        (
            "create table t as select * from table(p(:MyVar))",
            "line 1 at position 40: Invalid argument :MyVar",
        ),
        (
            "create table t as\nselect * from table(p(1 + :X))",
            "line 2 at position 26: Invalid argument :X",
        ),
    ] {
        let block = format!("declare x int := 7; myvar int := 1; begin {statement}; return 1; end");
        let error = fails(&svc, &token, &block);
        assert_eq!(error.code, "001155", "{}", error.message);
        assert!(error.message.contains(at), "{}", error.message);
    }
    let block = "declare x int := 7; r resultset; begin r := (select * from table(f(:x))); return table(r); end";
    assert_eq!(run(&svc, &token, block), [[number(7)]]);
}

/// A variable that names a table has to hold a name (recorded 2026-12-27).
#[test]
fn a_table_is_not_named_by_a_variable_without_a_name() {
    let (svc, token) = session();
    for (declared, code, message) in [
        ("MyVar text", "002003", "Object '\"MyVar\"' does not exist"),
        ("MyVar int", "002003", "Object '\"MyVar\"' does not exist"),
        (
            "MyVar boolean := true",
            "002003",
            "Object '\"MyVar\"' does not exist",
        ),
        (
            "MyVar float := 1.5",
            "002003",
            "Object '\"MyVar\"' does not exist",
        ),
        (
            "MyVar int := 5",
            "000002",
            "Unsupported feature 'Bind by Object ID'.",
        ),
        ("MyVar text := ''", "000904", "invalid identifier ''"),
    ] {
        let block = format!(
            "declare {declared}; r resultset; begin r := (select * from table(:MyVar)); return table(r); end"
        );
        let error = fails(&svc, &token, &block);
        assert_eq!(error.code, code, "{declared}: {}", error.message);
        assert!(error.message.contains(message), "{}", error.message);
    }
}

/// An empty statement before another one in a text that `EXECUTE IMMEDIATE`
/// runs (#1618). The messages are recorded (2027-01-01).
#[test]
fn an_empty_statement_stands_before_no_other_in_a_text() {
    let (svc, token) = session();
    let refused = |text: &str, line: u64, position: u64, found: &str| {
        let e = fails(&svc, &token, &format!("execute immediate $${text}$$"));
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("001003", "42000"));
        assert_eq!(
            e.message,
            format!(
                "SQL compilation error:\nsyntax error line {line} at position {position} \
                 unexpected '{found}'."
            ),
            "{text:?}"
        );
    };
    refused(";select 1", 1, 1, "select");
    refused("  ;  select 1", 1, 5, "select");
    refused("\n; select 1", 2, 2, "select");
    refused(";\nselect 1", 2, 0, "select");
    // A client's statement counts the comments that its text begins with.
    refused("/* c */ ; select 1", 1, 10, "select");
    refused("-- c\n;select 1", 2, 1, "select");
    refused(";;;select 1", 1, 3, "select");
    refused("; rollback; select 1", 1, 2, "rollback");
    refused("; 1", 1, 2, "1");
    refused("; (select 1)", 1, 2, "(");
    refused("; begin return 1; end", 1, 2, "begin");
    refused("; select (", 1, 2, "select");
    refused("; execute immediate 'select 1'", 1, 2, "execute");
    refused("; select 1 ->> select 2", 1, 2, "select");
    refused("select 1 ->> ; select 2", 1, 13, ";");
    refused("select 1 ->> ;", 1, 13, ";");
    // What looks like a comment in the path of a stage is none.
    refused("list @~/* ->> ; rollback", 1, 14, ";");
    refused("; list @~/*", 1, 2, "list");
    // A block's `EXECUTE IMMEDIATE` doesn't, but one in its text does (recorded).
    for (text, line, position) in [
        ("/* c */ ; select 1", 1, 2),
        ("-- c\n;select 1", 1, 1),
        ("execute immediate '/* c */ ; select 1'", 1, 10),
    ] {
        let quoted = text.replace('\'', "''");
        let e = fails(
            &svc,
            &token,
            &format!("begin execute immediate '{quoted}'; end"),
        );
        let at = format!("syntax error line {line} at position {position} unexpected 'select'");
        assert!(e.message.contains(&at), "{text:?}: {}", e.message);
    }
    // Also in a text that a text runs, and in one from a variable.
    let e = fails(
        &svc,
        &token,
        "execute immediate 'execute immediate ''; select 1'''",
    );
    assert_eq!(e.code, "001003");
    run(&svc, &token, "set t = '; select 1'");
    assert_eq!(fails(&svc, &token, "execute immediate $t").code, "001003");

    // What holds only empty statements, and empty ones behind a statement.
    for text in [";", "; ;", " ; ", "; -- c"] {
        let e = fails(&svc, &token, &format!("execute immediate $${text}$$"));
        assert_eq!(e.code, "000900", "{text:?}");
    }
    for text in ["select 1;;", "select 1; ;", "select 1 ->> select 2;;"] {
        run(&svc, &token, &format!("execute immediate $${text}$$"));
    }
    // Only a text of `EXECUTE IMMEDIATE`: a client's statement is read as before.
    run(&svc, &token, "; select 1");
}

/// It got past what a block may not do with its caller's transaction (#1618).
#[test]
fn an_empty_statement_ends_no_outer_transaction() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (i int)");
    run(&svc, &token, "begin");
    run(&svc, &token, "insert into t values (1)");
    for text in [
        "; rollback",
        "; commit",
        "select 1 ->> ; rollback",
        "list @~/* ->> ; rollback",
    ] {
        let e = fails(
            &svc,
            &token,
            &format!("begin execute immediate '{text}'; end"),
        );
        assert!(e.message.contains("syntax error"), "{text}: {}", e.message);
        assert_eq!(run(&svc, &token, "select count(*) from t"), [[number(1)]]);
    }
    run(&svc, &token, "rollback");
    assert_eq!(run(&svc, &token, "select count(*) from t"), [[number(0)]]);
}

/// snowmock read `END` as `COMMIT` and `ABORT` as `ROLLBACK`, which got past
/// what a block may not do with its caller's transaction (#1641). Snowflake has
/// neither statement (recorded 2027-01-01).
#[test]
fn end_and_abort_are_no_statements() {
    let (svc, token) = session();
    run(&svc, &token, "create table t (i int)");
    run(&svc, &token, "begin");
    run(&svc, &token, "insert into t values (1)");
    let refused = |sql: &str, position: u64, found: &str| {
        let e = fails(&svc, &token, sql);
        assert_eq!(
            (e.code.as_str(), e.sqlstate.as_str()),
            ("001003", "42000"),
            "{sql}"
        );
        let at = format!("syntax error line 1 at position {position} unexpected '{found}'.");
        assert!(e.message.contains(&at), "{sql}: {}", e.message);
    };
    for word in ["abort", "end"] {
        for rest in ["", ";", " work", " transaction"] {
            if word == "abort" && rest == " transaction" {
                continue;
            }
            refused(&format!("{word}{rest}"), 0, word);
        }
        refused(&format!("/* c */ {word}"), 8, word);
        refused(&format!("execute immediate '{word}'"), 0, word);
        refused(&format!("begin execute immediate '{word}'; end"), 0, word);
        refused(&format!("select 1 ->> {word}"), 13, word);
        refused(
            &format!("begin execute immediate 'select 1 ->> {word}'; end"),
            13,
            word,
        );
    }
    refused("ABORT", 0, "ABORT");
    refused("abort transaction", 0, "abort");
    // Behind empty statements, which a client's text may begin with.
    refused("; abort", 2, "abort");
    refused(";;end", 2, "end");
    refused("; abort ->> select 1", 2, "abort");
    // The transaction is as it was.
    assert_eq!(run(&svc, &token, "select count(*) from t"), [[number(1)]]);
    run(&svc, &token, "rollback");
    assert_eq!(run(&svc, &token, "select count(*) from t"), [[number(0)]]);
    // The word where it ends something else.
    run(&svc, &token, "begin if (true) then return 1; end if; end");
    run(
        &svc,
        &token,
        "select case when true then 1 end as \"END\", 2 as \"ABORT\"",
    );
    run(
        &svc,
        &token,
        "alter session set abort_detached_query = true",
    );
    run(&svc, &token, "; commit");
}
