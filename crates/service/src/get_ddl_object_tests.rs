//! `GET_DDL` of streams, tasks and pipes, compared with what a real Snowflake
//! account answered to the same statements on 2026-12-27 (the names of database
//! and schema changed). snowmock keeps these objects and runs none of them.

use std::sync::Arc;

use snowmock_catalog::{MemoryStore, MetadataStore, typed};
use snowmock_core::Value;

use crate::get_ddl_tests::{check, ddl, run, session, session_on};

/// `setup` gives `want`, and so does `want` run again.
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
fn streams() {
    // As `again`, with what the streams are on.
    let again = |setup: &str, args: &str, want: &str| {
        let sources = || {
            let s = session();
            for sql in [
                "create table t (a int)",
                "create table \"a t\" (a int)",
                "create view vw as select a from t",
                "create schema d.other",
                "create table d.other.t (a int)",
                "use schema d.s",
            ] {
                run(&s, sql);
            }
            s
        };
        let s = sources();
        run(&s, setup);
        check(&s, args, want);
        let copy = sources();
        run(&copy, want);
        check(&copy, args, want);
    };
    again(
        "create stream st on table d.s.t append_only = true comment = 'st'",
        "'stream', 'st'",
        "create or replace stream ST on table T append_only = true;",
    );
    // Neither a default nor `SHOW_INITIAL_ROWS` is written, and no grants.
    again(
        "create or replace stream \"s s\" copy grants on table \"a t\" append_only = false \
         show_initial_rows = true",
        "'stream', '\"s s\"'",
        "create or replace stream \"s s\" on table \"a t\";",
    );
    again(
        "create stream st2 on view vw",
        "'stream', 'st2', true",
        "create or replace stream D.S.ST2 on view VW;",
    );
    // A source in another schema keeps what names it.
    again(
        "create stream st3 on table other.t",
        "'stream', 'st3'",
        "create or replace stream ST3 on table OTHER.T;",
    );
}

#[test]
fn a_task_with_its_parameters() {
    again(
        "create task tk warehouse = w suspend_task_after_num_failures = 3 \
         allow_overlapping_execution = false user_task_timeout_ms = 1000 timezone = 'UTC' \
         schedule = 'USING CRON 0 9 * * * UTC' config = '{\"a\": 1}' as\n  select 1\n  -- c\n",
        "'task', 'tk'",
        "create or replace task TK\n\twarehouse=W\n\tschedule='USING CRON 0 9 * * * UTC'\n\tconfig='{\"a\": 1}'\n\tSUSPEND_TASK_AFTER_NUM_FAILURES=3\n\tTIMEZONE='UTC'\n\tUSER_TASK_TIMEOUT_MS=1000\n\tas select 1;",
    );
    again(
        "create task k warehouse = w schedule = '1 HOUR' comment = 'c' user_task_timeout_ms = 5 \
         suspend_task_after_num_failures = 2 allow_overlapping_execution = true \
         task_auto_retry_attempts = 1 user_task_minimum_trigger_interval_in_seconds = 30 \
         when FALSE as\n    select 1",
        "'task', 'k'",
        "create or replace task K\n\twarehouse=W\n\tschedule='1 HOUR'\n\tSUSPEND_TASK_AFTER_NUM_FAILURES=2\n\tTASK_AUTO_RETRY_ATTEMPTS=1\n\tUSER_TASK_MINIMUM_TRIGGER_INTERVAL_IN_SECONDS=30\n\tUSER_TASK_TIMEOUT_MS=5\n\tCOMMENT='c'\n\tallow_overlapping_execution=true\n\twhen FALSE\n\tas select 1;",
    );
    // The strings of the body stay as written.
    again(
        "create task z comment = 'it''s\\n2' config = '{\"a\":\"b''c\"}' warehouse = w \
         as select 'it''s \\\\ x'",
        "'task', 'z'",
        "create or replace task Z\n\twarehouse=W\n\tconfig='{\"a\":\"b''c\"}'\n\tCOMMENT='it''s\\n2'\n\tas select 'it''s \\\\ x';",
    );
}

#[test]
fn a_task_after_others() {
    let setup = |s: &_| {
        run(s, "create task a as select 1");
        run(s, "create task b as select 1");
    };
    let want = "create or replace task D.S.C\n\twarehouse=W\n\tafter D.S.A, D.S.B\n\twhen system$stream_has_data('D.S.ST')\n\tas select 1;";
    let s = session();
    setup(&s);
    run(
        &s,
        "create task c warehouse = w after d.s.b, a when system$stream_has_data('D.S.ST') \
         as select 1",
    );
    check(&s, "'task', 'd.s.c', true", want);
    let copy = session();
    setup(&copy);
    run(&copy, want);
    check(&copy, "'task', 'd.s.c', true", want);
}

#[test]
fn pipes() {
    again(
        "create pipe pp comment = 'pp' as COPY INTO d.s.u FROM @d.s.sg",
        "'pipe', 'pp'",
        "create or replace pipe PP auto_ingest=false comment='pp' as COPY INTO d.s.u FROM @d.s.sg;",
    );
    again(
        "create pipe pp auto_ingest = false as\n  copy into d.s.u from @d.s.sg file_format = (type = csv)",
        "'pipe', 'pp', true",
        "create or replace pipe D.S.PP auto_ingest=false as copy into d.s.u from @d.s.sg file_format = (type = csv);",
    );
}

#[test]
fn a_schema_with_streams_pipes_and_tasks() {
    let s = session();
    for sql in [
        "create task z_root as select 1",
        "create task a_child after z_root as select 2",
        "create pipe pp as copy into u from @sg",
        "create table t (a int)",
        "create stream st on table t",
        "create procedure pr() returns int as 'begin return 1; end'",
    ] {
        run(&s, sql);
    }
    let text = ddl(&s, "'schema', 's'").unwrap();
    let order = [
        "PROCEDURE \"PR\"",
        "stream ST ",
        "pipe PP ",
        "task A_CHILD",
        "task Z_ROOT",
    ];
    let places: Vec<usize> = order.iter().map(|o| text.find(o).unwrap()).collect();
    assert!(places.is_sorted(), "{text}");
}

/// What the statement named is what it meant in its session, whatever the
/// object's own schema is.
#[test]
fn names_mean_what_they_did_when_the_object_was_made() {
    let catalog = Arc::new(MemoryStore::default());
    let s = session_on(Arc::clone(&catalog));
    for sql in [
        "create schema d.other",
        "use schema d.s",
        "create table t (a int)",
        "create stream d.other.st on table t",
        "create task d.other.a as select 1",
        "use schema d.other",
        "create task c after a as select 1",
        "use schema d.s",
        "create stream moved on table t",
    ] {
        run(&s, sql);
    }
    // No statement renames a stream (#1654), but v0.25.0 and earlier could move one.
    let key = snowmock_catalog::ObjectKey {
        kind: "STREAM".into(),
        database: Some("D".into()),
        schema: Some("S".into()),
        name: "MOVED".into(),
        signature: String::new(),
    };
    let mut moved = catalog.object(&key).unwrap().unwrap();
    moved.key.schema = Some("OTHER".into());
    catalog.update_object(&key, moved).unwrap();
    check(
        &s,
        "'stream', 'd.other.st', true",
        "create or replace stream D.OTHER.ST on table S.T;",
    );
    check(
        &s,
        "'stream', 'd.other.moved'",
        "create or replace stream MOVED on table S.T;",
    );
    check(
        &s,
        "'task', 'd.other.c'",
        "create or replace task C\n\tafter D.OTHER.A\n\tas select 1;",
    );
}

#[test]
fn a_paused_pipe_is_written_without_that_and_credentials_are_not() {
    let s = session();
    run(&s, "create pipe pp as copy into u from @sg");
    run(&s, "alter pipe pp set pipe_execution_paused = true");
    check(
        &s,
        "'pipe', 'pp'",
        "create or replace pipe PP auto_ingest=false as copy into u from @sg;",
    );
    run(
        &s,
        "create pipe k as copy into u from 's3://b/' credentials = (aws_key_id = 'a' aws_secret_key = 'b')",
    );
    let err = ddl(&s, "'pipe', 'k'").unwrap_err();
    assert_eq!(err.code, "SNOWMOCK-0001", "{err}");
    assert!(err.message.contains("credentials"), "{err}");
}

#[test]
fn a_stream_task_or_pipe_that_is_not_there_or_cant_be_written() {
    let s = session();
    for kind in ["stream", "task", "pipe"] {
        let err = ddl(&s, &format!("'{kind}', 'nope'")).unwrap_err();
        assert!(err.message.contains("'D.S.NOPE' does not exist"), "{err}");
    }
    run(&s, "create stage sg directory = (enable = true)");
    run(&s, "create table t (a int)");
    for (create, args, what) in [
        ("create stream a on stage sg", "'stream', 'a'", "STAGE"),
        (
            "create stream b on table t at (offset => -60)",
            "'stream', 'b'",
            "AT",
        ),
        (
            "create task c error_integration = e as select 1",
            "'task', 'c'",
            "ERROR_INTEGRATION",
        ),
        (
            "create pipe e auto_ingest = true integration = 'i' as copy into u from @sg",
            "'pipe', 'e'",
            "INTEGRATION",
        ),
    ] {
        run(&s, create);
        let err = ddl(&s, args).unwrap_err();
        assert_eq!(err.code, "SNOWMOCK-0001", "{create}: {err}");
        assert!(err.message.contains(what), "{create}: {err}");
    }
}

/// Recorded on 2026-12-28: each type of file format has its own options, in
/// Snowflake's order.
#[test]
fn file_formats_of_every_type() {
    for (name, options, want) in [
        (
            "p",
            "comment = 'c ''q''' replace_invalid_characters = true null_if = ('n', '') \
             trim_space = true use_vectorized_scanner = true use_logical_type = true \
             binary_as_text = false compression = 'snappy' type = parquet",
            "\tTYPE = PARQUET\n\tTRIM_SPACE = TRUE\n\tNULL_IF = ('n', '')\n\tCOMPRESSION = snappy\n\
             \tBINARY_AS_TEXT = FALSE\n\tREPLACE_INVALID_CHARACTERS = TRUE\n\tUSE_LOGICAL_TYPE = TRUE\n\
             \tUSE_VECTORIZED_SCANNER = TRUE\nCOMMENT='c ''q'''\n",
        ),
        (
            "pd",
            "type = parquet compression = auto binary_as_text = true use_logical_type = false \
             use_vectorized_scanner = false trim_space = false null_if = ()",
            "\tTYPE = PARQUET\n\tNULL_IF = ()\n",
        ),
        (
            "a",
            "type = avro replace_invalid_characters = true null_if = ('n') trim_space = true \
             compression = 'gzip'",
            "\tTYPE = AVRO\n\tTRIM_SPACE = TRUE\n\tNULL_IF = ('n')\n\tCOMPRESSION = gzip\n\
             \tREPLACE_INVALID_CHARACTERS = TRUE\n",
        ),
        (
            "o",
            "type = orc replace_invalid_characters = true null_if = ('n') trim_space = true",
            "\tTYPE = ORC\n\tTRIM_SPACE = TRUE\n\tNULL_IF = ('n')\n\tREPLACE_INVALID_CHARACTERS = TRUE\n",
        ),
        (
            "x",
            "type = xml skip_byte_order_mark = false disable_auto_convert = true \
             disable_snowflake_data = true strip_outer_element = true preserve_space = true \
             ignore_utf8_errors = true compression = 'gzip'",
            "\tTYPE = XML\n\tCOMPRESSION = gzip\n\tIGNORE_UTF8_ERRORS = TRUE\n\tPRESERVE_SPACE = TRUE\n\
             \tSTRIP_OUTER_ELEMENT = TRUE\n\tDISABLE_SNOWFLAKE_DATA = TRUE\n\tDISABLE_AUTO_CONVERT = TRUE\n\
             \tSKIP_BYTE_ORDER_MARK = FALSE\n",
        ),
        (
            "j",
            "type = json skip_byte_order_mark = false ignore_utf8_errors = true strip_null_values = true \
             strip_outer_array = true allow_duplicate = true enable_octal = true file_extension = 'js' \
             null_if = ('n') multi_line = false trim_space = true binary_format = base64 \
             timestamp_format = 'YYYY' time_format = 'HH24' date_format = 'DD' compression = 'gzip'",
            "\tTYPE = JSON\n\tFILE_EXTENSION = 'js'\n\tDATE_FORMAT = 'DD'\n\tTIME_FORMAT = 'HH24'\n\
             \tTIMESTAMP_FORMAT = 'YYYY'\n\tBINARY_FORMAT = 'BASE64'\n\tTRIM_SPACE = TRUE\n\
             \tNULL_IF = ('n')\n\tCOMPRESSION = gzip\n\tENABLE_OCTAL = TRUE\n\tALLOW_DUPLICATE = TRUE\n\
             \tSTRIP_OUTER_ARRAY = TRUE\n\tSTRIP_NULL_VALUES = TRUE\n\tIGNORE_UTF8_ERRORS = TRUE\n\
             \tSKIP_BYTE_ORDER_MARK = FALSE\n\tMULTI_LINE = FALSE\n",
        ),
        (
            "jr",
            "type = json replace_invalid_characters = true date_format = 'auto' binary_format = 'hex' \
             file_extension = '' compression = 'auto'",
            "\tTYPE = JSON\n\tFILE_EXTENSION = ''\n\tDATE_FORMAT = 'auto'\n\tBINARY_FORMAT = 'hex'\n\
             \tNULL_IF = ()\n\tCOMPRESSION = auto\n\tREPLACE_INVALID_CHARACTERS = TRUE\n",
        ),
        (
            "c",
            "type = 'csv' compression = auto binary_format = 'Hex' date_format = 'auto' \
             timestamp_format = 'Auto' escape = 'none' field_optionally_enclosed_by = 'none' \
             encoding = 'utf-8' file_extension = '' multi_line = false",
            "\tTYPE = csv\n\tFILE_EXTENSION = ''\n\tDATE_FORMAT = 'auto'\n\tTIMESTAMP_FORMAT = 'Auto'\n\
             \tBINARY_FORMAT = 'Hex'\n\tENCODING = 'utf-8'\n\tMULTI_LINE = FALSE\n",
        ),
    ] {
        let s = session();
        run(&s, &format!("create file format {name} {options}"));
        let want = format!(
            "CREATE OR REPLACE FILE FORMAT {}\n{want};",
            name.to_uppercase()
        );
        check(&s, &format!("'file_format', '{name}'"), &want);
        // The text runs. A word without quotes comes back in upper case
        // here (a difference), so its text isn't compared again.
        run(&session(), &want);
    }
}

/// Recorded on 2026-12-30.
#[test]
fn tags() {
    for (setup, args, want) in [
        ("create tag tg", "'tag', 'tg'", "create or replace tag TG ;"),
        (
            "create tag tg",
            "'tag', 'tg', true",
            "create or replace tag D.S.TG ;",
        ),
        (
            "create tag t1 allowed_values 'b', 'a', 'it''s', 'x\\\\y', 'l1\\nl2' \
             comment = 'c ''q'' \\\\ z'",
            "'tag', 't1'",
            "create or replace tag T1  allowed_values  'b' , 'a' , 'it''s' , 'x\\\\y' , 'l1\\nl2' \
             COMMENT='c ''q'' \\\\ z'\n;",
        ),
        (
            "create tag \"a b\" comment = 'only'",
            "'tag', '\"a b\"', true",
            "create or replace tag D.S.\"a b\" COMMENT='only'\n;",
        ),
        (
            "create tag d3 Allowed_Values 'It''s', /* c */ 'x\\\\y',\n  'l1\nl2' -- c\n  \
             Comment = 'C ''q'' \\\\ z' ;",
            "'tag', 'd3'",
            "create or replace tag D3  allowed_values  'It''s' , 'x\\\\y' , 'l1\\nl2' \
             COMMENT='C ''q'' \\\\ z'\n;",
        ),
        // Each value once.
        (
            "create tag t4 allowed_values $$d'd$$, 'a', 'a'",
            "'tag', 't4'",
            "create or replace tag T4  allowed_values  'd''d' , 'a' ;",
        ),
        (
            "create tag t5 comment = ''",
            "'tag', 't5'",
            "create or replace tag T5 ;",
        ),
        (
            "create tag e1 allowed_values '', 'a\\tb', 'c\\rd', 'é', ' s ' comment = 'l1\\nl2\\tz'",
            "'tag', 'e1'",
            "create or replace tag E1  allowed_values  '' , 'a\\tb' , 'c\\rd' , 'é' , ' s ' \
             COMMENT='l1\\nl2\\tz'\n;",
        ),
    ] {
        again(setup, args, want);
    }
}

/// The comment is the one that the tag has now (recorded on 2026-12-30).
#[test]
fn a_tag_after_alter() {
    let s = session();
    run(&s, "create tag t allowed_values 'a' comment = 'c'");
    run(&s, "alter tag t set comment = 'new'");
    let new = "create or replace tag T  allowed_values  'a' COMMENT='new'\n;";
    check(&s, "'tag', 't'", new);
    run(&s, "alter tag t unset comment");
    run(&s, "alter tag t rename to u");
    let bare = "create or replace tag U  allowed_values  'a' ;";
    check(&s, "'tag', 'u'", bare);
    run(&s, "drop tag u");
    run(&s, "undrop tag u");
    check(&s, "'tag', 'u'", bare);
}

/// The old text would be a wrong answer.
#[test]
fn a_tag_after_an_alter_that_is_not_applied_is_refused() {
    for change in [
        "set masking policy p",
        "set propagate = on_dependency",
        "unset propagate",
    ] {
        let s = session();
        run(
            &s,
            "create tag t allowed_values 'a', 'b' propagate = on_data_movement",
        );
        run(&s, &format!("alter tag t {change}"));
        let err = ddl(&s, "'tag', 't'").unwrap_err();
        assert_eq!(err.code, "SNOWMOCK-0001", "{change}: {err}");
        // So is its clone, and a new one is written.
        run(&s, "create schema d.c clone d.s");
        let err = ddl(&s, "'tag', 'd.c.t'").unwrap_err();
        assert_eq!(err.code, "SNOWMOCK-0001", "{change}: {err}");
        run(&s, "create or replace tag d.s.t allowed_values 'n'");
        let new = "create or replace tag T  allowed_values  'n' ;";
        check(&s, "'tag', 'd.s.t'", new);
    }
}

#[test]
fn a_tag_that_is_not_there_or_cant_be_written() {
    let s = session();
    let err = ddl(&s, "'tag', 'nope'").unwrap_err();
    assert_eq!(err.code, "002003", "{err}");
    let missing = "Tag 'D.S.NOPE' does not exist or not authorized.";
    assert!(err.message.contains(missing), "{err}");
    for create in [
        "create tag a allowed_values ('a', 'b')",
        "create tag b allowed_values 'a' propagate = on_dependency",
        "create tag c propagate = on_dependency",
    ] {
        run(&s, create);
        let args = format!("'tag', '{}'", &create[11..12]);
        let err = ddl(&s, &args).unwrap_err();
        assert_eq!(err.code, "SNOWMOCK-0001", "{create}: {err}");
    }
}

/// `SHOW TAGS` has the comment that stands behind the values (recorded on
/// 2026-12-30).
#[test]
fn show_tags_has_the_comment_behind_the_values() {
    let s = session();
    run(
        &s,
        "create tag t allowed_values 'a' -- c\n  Comment = 'C ''q'' \\\\ z' ;",
    );
    let shown = s.0.execute(&s.1, "show tags").unwrap();
    let at = shown.columns.iter().position(|c| c.name == "comment");
    assert_eq!(shown.rows[0][at.unwrap()], Value::Text("C 'q' \\ z".into()));
}

/// v0.22.0 kept `'it's'` for `'it''s'`, and no mark.
#[test]
fn a_tag_that_an_older_version_made_is_refused() {
    let store = Arc::new(MemoryStore::default());
    let s = session_on(store.clone());
    run(&s, "create tag t allowed_values 'it''s'");
    let mut old = store.objects("TAG", None, None).unwrap().remove(0);
    old.properties.remove(typed::AS_WRITTEN).unwrap();
    old.definition = Some("allowed_values 'it's'".into());
    store.update_object(&old.key.clone(), old).unwrap();
    // Its text can't be trusted, so it isn't changed either.
    run(&s, "alter tag t add allowed_values 'n'");
    let err = ddl(&s, "'tag', 't'").unwrap_err();
    assert_eq!(err.code, "SNOWMOCK-0001", "{err}");
    assert!(err.message.contains("older version"), "{err}");
}
/// What `DESCRIBE` answers: the names of the columns, and the row.
fn described(s: &(crate::Service, String), what: &str) -> (Vec<String>, Vec<Value>) {
    let mut found = s.0.execute(&s.1, &format!("describe {what}")).unwrap();
    let names = found.columns.iter().map(|c| c.name.clone()).collect();
    (names, found.rows.remove(0))
}

/// Statements, texts and answers of `DESCRIBE` (signature, type, body), recorded on
/// 2026-12-30.
#[test]
fn policies() {
    for (create, name, want, signature, returns, body) in [
        (
            "create masking policy d1 as (Val string) returns String ->\n  /* lead */ Case\n    When Val = 'it''s\\n' -- inner\n      Then 'x\\\\y'   -- tail one\n    Else $$d'q$$ End -- last\n;",
            "d1",
            "masking policy D1 as (VAL VARCHAR) \nreturns VARCHAR ->\nCase\n    When Val = 'it''s\\n' -- inner\n      Then 'x\\\\y'   -- tail one\n    Else $$d'q$$ End\n;",
            "(VAL VARCHAR)",
            "VARCHAR",
            "Case\n    When Val = 'it''s\\n' -- inner\n      Then 'x\\\\y'   -- tail one\n    Else $$d'q$$ End",
        ),
        (
            "create row access policy d2 as (Val string, n int) returns Boolean ->\n  Val = 'it''s'\n  /* mid */ Or   N > 1   ;",
            "d2",
            "row access policy D2 as (VAL VARCHAR, N NUMBER(38,0)) \nreturns BOOLEAN ->\nVal = 'it''s'\n  /* mid */ Or   N > 1\n;",
            "(VAL VARCHAR, N NUMBER)",
            "BOOLEAN",
            "Val = 'it''s'\n  /* mid */ Or   N > 1",
        ),
        // The name of an argument is written without its quotes.
        (
            "create masking policy m2 as (v string, \"b c\" int, n number(10,2), ts timestamp_ntz) returns string(20) ->\n  -- a comment\n  CASE WHEN current_role() = 'A'\n       THEN v ELSE '***' END comment = 'c ''q''' exempt_other_policies = true",
            "m2",
            "masking policy M2 as (V VARCHAR, b c NUMBER(38,0), N NUMBER(10,2), TS TIMESTAMP_NTZ(9)) \nreturns VARCHAR(20) ->\nCASE WHEN current_role() = 'A'\n       THEN v ELSE '***' END\nCOMMENT='c ''q'''\nEXEMPT_OTHER_POLICIES=TRUE\n;",
            "(V VARCHAR, b c NUMBER, N NUMBER, TS TIMESTAMP_NTZ)",
            "VARCHAR(20)",
            "CASE WHEN current_role() = 'A'\n       THEN v ELSE '***' END",
        ),
        (
            "create masking policy m4 as (v variant, a array, o object, b binary, d date, f float, t time, bo boolean, tz timestamp_tz(3), ltz timestamp_ltz) returns variant -> v",
            "m4",
            "masking policy M4 as (V VARIANT, A ARRAY, O OBJECT, B BINARY, D DATE, F FLOAT, T TIME(9), BO BOOLEAN, TZ TIMESTAMP_TZ(3), LTZ TIMESTAMP_LTZ(9)) \nreturns VARIANT ->\nv\n;",
            "(V VARIANT, A ARRAY, O OBJECT, B BINARY, D DATE, F FLOAT, T TIME, BO BOOLEAN, TZ TIMESTAMP_TZ, LTZ TIMESTAMP_LTZ)",
            "VARIANT",
            "v",
        ),
        (
            "create masking policy p7 as (n int, d decimal(5), v char, s text(7), t datetime, z timestamp_tz, b binary(5), r real, i bigint) returns int -> n exempt_other_policies = false comment = 'after'",
            "p7",
            "masking policy P7 as (N NUMBER(38,0), D NUMBER(5,0), V VARCHAR(1), S VARCHAR(7), T TIMESTAMP_NTZ(9), Z TIMESTAMP_TZ(9), B BINARY(5), R FLOAT, I NUMBER(38,0)) \nreturns NUMBER(38,0) ->\nn\nCOMMENT='after'\n;",
            "(N NUMBER, D NUMBER, V VARCHAR, S VARCHAR, T TIMESTAMP_NTZ, Z TIMESTAMP_TZ, B BINARY, R FLOAT, I NUMBER)",
            "NUMBER(38,0)",
            "n",
        ),
        (
            "create masking policy q1 as (b binary, \"Lo w\" varchar) returns binary -> b comment = 'a\\rb'",
            "q1",
            "masking policy Q1 as (B BINARY, Lo w VARCHAR) \nreturns BINARY ->\nb\nCOMMENT='a\\rb'\n;",
            "(B BINARY, Lo w VARCHAR)",
            "BINARY",
            "b",
        ),
        (
            "create masking policy p3 as (t timestamp_ntz) returns timestamp_ntz -> t comment = ''",
            "p3",
            "masking policy P3 as (T TIMESTAMP_NTZ(9)) \nreturns TIMESTAMP_NTZ(9) ->\nt\n;",
            "(T TIMESTAMP_NTZ)",
            "TIMESTAMP_NTZ(9)",
            "t",
        ),
        (
            "create row access policy p1 as (comment varchar) returns boolean -> comment = 'x'",
            "p1",
            "row access policy P1 as (COMMENT VARCHAR) \nreturns BOOLEAN ->\ncomment = 'x'\n;",
            "(COMMENT VARCHAR)",
            "BOOLEAN",
            "comment = 'x'",
        ),
        (
            "create row access policy q2 as (v varchar, comment varchar) returns boolean -> v = 'a' and comment = 'x' comment = 'real'",
            "q2",
            "row access policy Q2 as (V VARCHAR, COMMENT VARCHAR) \nreturns BOOLEAN ->\nv = 'a' and comment = 'x'\nCOMMENT='real'\n;",
            "(V VARCHAR, COMMENT VARCHAR)",
            "BOOLEAN",
            "v = 'a' and comment = 'x'",
        ),
    ] {
        let s = session();
        run(&s, create);
        let args = format!("'policy', '{name}'");
        check(&s, &args, &format!("create or replace {want}"));
        let kind = want.split(" policy").next().unwrap();
        let (columns, row) = described(&s, &format!("{kind} policy {name}"));
        assert_eq!(columns, ["name", "signature", "return_type", "body"]);
        let upper = name.to_uppercase();
        let expected = [upper.as_str(), signature, returns, body];
        assert_eq!(row, expected.map(|v| Value::Text(v.into())), "{create}");
    }
}

/// The name in full, one that needs quotes, and the comment that it has now
/// (recorded on 2026-12-30).
#[test]
fn a_policy_after_alter() {
    let s = session();
    run(
        &s,
        "create masking policy \"m 3\" as (v varchar(5)) returns varchar(5) ->   upper( v )   comment = 'l1\\nl2'",
    );
    let text = |name: &str, comment: &str| {
        format!(
            "create or replace masking policy {name} as (V VARCHAR(5)) \nreturns VARCHAR(5) ->\nupper( v )\n{comment};"
        )
    };
    let args = "'policy', '\"m 3\"'";
    check(&s, args, &text("\"m 3\"", "COMMENT='l1\\nl2'\n"));
    run(&s, "alter masking policy \"m 3\" set comment = 'n'");
    check(
        &s,
        "'policy', '\"m 3\"', true",
        &text("D.S.\"m 3\"", "COMMENT='n'\n"),
    );
    run(&s, "alter masking policy \"m 3\" unset comment");
    run(&s, "alter masking policy \"m 3\" rename to m");
    check(&s, "'policy', 'm'", &text("M", ""));
}

#[test]
fn a_policy_that_is_not_there_or_cant_be_written() {
    let s = session();
    let err = ddl(&s, "'policy', 'nope'").unwrap_err();
    assert_eq!(err.code, "002003", "{err}");
    let missing = "Policy 'D.S.NOPE' does not exist or not authorized.";
    assert!(err.message.contains(missing), "{err}");
    // Snowflake doesn't let two kinds share a name.
    run(&s, "create masking policy b as (v int) returns int -> v");
    run(
        &s,
        "create row access policy b as (v int) returns boolean -> true",
    );
    run(
        &s,
        "create aggregation policy e as () returns aggregation_constraint -> no_aggregation_constraint()",
    );
    for name in ["b", "e"] {
        let err = ddl(&s, &format!("'policy', '{name}'")).unwrap_err();
        assert_eq!(err.code, "SNOWMOCK-0001", "{name}: {err}");
    }
}

/// `MASKING` and `ACCESS` stand for the head of a policy.
const UNKNOWN: &[(&str, &str, &str)] = &[
    ("create tag g allowed_values 'a' foo = bar", "foo", "TAG"),
    ("create tag g owner = 'x'", "owner", "TAG"),
    ("create tag g allowed_values = 'a'", "allowed_values", "TAG"),
    ("create tag g \"foo\" = 1", "\"foo\"", "TAG"),
    (
        "create tag g \"FOO\" = 1 \"COMMENT\" = 'x'",
        "\"COMMENT\"",
        "TAG",
    ),
    // Of several, the first by the alphabet.
    ("create tag g foo = 1 bar = 2 baz = 3", "bar", "TAG"),
    ("create tag g b = 1 a = 2 c = 3", "a", "TAG"),
    ("create tag g Foo = 1 FOO = 2", "Foo", "TAG"),
    ("create tag nope.x.g foo = 1", "foo", "TAG"),
    ("create stream g on table base foo == 1", "foo", "STREAM"),
    ("create stream g on table nope foo = 1", "foo", "STREAM"),
    (
        "create stream g on table base at (offset => 0) foo = 1",
        "foo",
        "STREAM",
    ),
    (
        "create stream g on table base append_only = maybe foo = 1",
        "foo",
        "STREAM",
    ),
    (
        "create stream g on stage base directory = (enable = true)",
        "directory",
        "STREAM",
    ),
    ("MASKING v foo = v", "foo", "MASKING_POLICY"),
    ("MASKING v foo = 1 comment = 'c'", "foo", "MASKING_POLICY"),
    ("MASKING v comment = 'c' foo = 1", "foo", "MASKING_POLICY"),
    ("MASKING v timezone = 'UTC'", "timezone", "MASKING_POLICY"),
    ("MASKING v \"a b\" = 1", "\"a b\"", "MASKING_POLICY"),
    (
        "MASKING case when v = 'a' then v else 'b' end foo = 1",
        "foo",
        "MASKING_POLICY",
    ),
    ("ACCESS v is null foo = 1", "foo", "ROW_ACCESS_POLICY"),
    (
        "ACCESS case when v='a' then 1 else 2 end = 1 foo = 2",
        "foo",
        "ROW_ACCESS_POLICY",
    ),
    ("ACCESS v = 'a' end = 1", "end", "ROW_ACCESS_POLICY"),
    ("ACCESS v precision = 1", "precision", "ROW_ACCESS_POLICY"),
    ("ACCESS v in ('a') foo = 1", "foo", "ROW_ACCESS_POLICY"),
    (
        "ACCESS v = 'a' and v = 'b' comment = 'c' foo = (x = 1)",
        "foo",
        "ROW_ACCESS_POLICY",
    ),
];

/// Every answer is recorded (2026-12-30).
#[test]
fn a_property_that_the_type_does_not_have() {
    let s = session();
    run(&s, "create table base (a int)");
    let masking = "create masking policy p as (v varchar) returns varchar ->";
    let access = "create row access policy p as (v varchar) returns boolean ->";
    for (create, property, kind) in UNKNOWN {
        let create = create.replace("MASKING", masking).replace("ACCESS", access);
        let err = s.0.execute(&s.1, &create).unwrap_err().error;
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("001420", "22023"),
            "{create}"
        );
        let want = format!("SQL compilation error:\ninvalid property '{property}' for '{kind}'");
        assert_eq!(err.message, want, "{create}");
    }
}

/// All of these run on Snowflake, but for the one with a parameter, which the recording
/// role lacks a privilege for.
#[test]
fn properties_that_the_types_have() {
    let s = session();
    run(&s, "create table base (a int)");
    run(&s, "create view user_token as select a from base");
    for create in [
        "create tag g1 allowed_values 'a' comment = 'c' multi_value = true",
        "create stream g3 on table base append_only = true comment = 'c' show_initial_rows = false insert_only = false",
        "create stream g4 on table base max_data_extension_time_in_days = 1",
        "create masking policy g5 as (v varchar) returns varchar -> v exempt_other_policies = true comment = 'c'",
        "create masking policy k1 as (password varchar) returns varchar -> password comment = 'c'",
        "create tag k2 allowed_values 'public', 'secret' comment = 'c'",
        "create stream k3 on view user_token append_only = true",
        "create row access policy a1 as (v varchar) returns boolean -> case when v='a' then 1 else 2 end = 1 comment='c'",
        "create row access policy a2 as (n double) returns boolean -> n::double precision = 1.5",
        "create row access policy a3 as (v varchar) returns boolean -> v::char varying = 'a'",
        "create row access policy a4 as (ts timestamp_tz) returns boolean -> ts::timestamp with time zone = ts",
        "create row access policy a7 as (v varchar) returns boolean -> interval '1' day = interval '1' day",
        "create row access policy g6 as (v varchar) returns boolean -> v = 'a' exempt_other_policies = true",
    ] {
        run(&s, create);
    }
}

/// The statement that asks is short, and the text that it reads is not.
#[test]
fn a_policy_with_a_long_body() {
    let s = session();
    let body = vec!["v"; 200_000].join(" || ");
    run(
        &s,
        &format!("create masking policy m as (v varchar) returns varchar -> {body}"),
    );
    let text = ddl(&s, "'policy', 'm'").unwrap();
    assert_eq!(
        text,
        format!(
            "create or replace masking policy M as (V VARCHAR) \nreturns VARCHAR ->\n{body}\n;"
        )
    );
    let (_, row) = described(&s, "masking policy m");
    assert_eq!(row[3], Value::Text(body));
}

/// Recorded on 2026-12-30.
#[test]
fn the_tags_of_a_policy_are_no_part_of_its_text() {
    let s = session();
    run(&s, "create masking policy m as (v int) returns int -> v");
    let text =
        "create or replace masking policy M as (V NUMBER(38,0)) \nreturns NUMBER(38,0) ->\nv\n;";
    check(&s, "'policy', 'm'", text);
    for tags in ["set tag t = 'x', d.s.u = 'y'", "unset tag t, d.s.u"] {
        run(&s, &format!("alter masking policy m {tags}"));
        check(&s, "'policy', 'm'", text);
        let (columns, _) = described(&s, "masking policy m");
        assert_eq!(columns, ["name", "signature", "return_type", "body"]);
    }
}

/// Recorded on 2026-12-30.
#[test]
fn a_tag_with_values_that_were_set() {
    let s = session();
    run(&s, "create tag t allowed_values 'a' comment = 'c'");
    run(&s, "alter tag t set allowed_values 'z'");
    let text = "create or replace tag T  allowed_values  'z' COMMENT='c'\n;";
    check(&s, "'tag', 't'", text);
    run(&s, "alter tag t unset propagate");
    check(&s, "'tag', 't'", text);
    let err = s.0.execute(&s.1, "alter tag t foo").unwrap_err().error;
    assert_eq!(err.code, "001003");
    check(&s, "'tag', 't'", text);
}

/// Recorded on 2026-12-30: tags first and policies last, those of both kinds together
/// by name.
#[test]
fn a_schema_with_tags_and_policies() {
    let s = session();
    for sql in [
        "create schema d.x",
        "use schema d.x",
        "create table t (a int)",
        "create sequence sq",
        "create tag z_tag allowed_values 'it''s' comment = 'c'",
        "create tag a_tag",
        "create view vw as select a from d.x.t",
        "create file format ff type = 'csv'",
        "create function fn() returns int as '1'",
        "create task tk warehouse = w as select 1",
        "create stream st on table d.x.t",
        "create masking policy p_c as (v int) returns int -> v",
        "create row access policy p_b as (v int) returns boolean -> v > 0",
        "create masking policy p_a as (v varchar) returns varchar -> 'x' comment = 'pc'",
    ] {
        run(&s, sql);
    }
    let want = "create or replace schema X;\n\ncreate or replace tag A_TAG ;\ncreate or replace tag Z_TAG  allowed_values  'it''s' COMMENT='c'\n;\ncreate or replace sequence SQ start with 1 increment by 1 noorder;\ncreate or replace TABLE T (\n\tA NUMBER(38,0)\n);\ncreate or replace view VW(\n\tA\n) as select a from d.x.t;\nCREATE OR REPLACE FILE FORMAT FF\n\tTYPE = csv\n;\nCREATE OR REPLACE FUNCTION \"FN\"()\nRETURNS NUMBER(38,0)\nLANGUAGE SQL\nAS '1';\ncreate or replace stream ST on table T;\ncreate or replace task TK\n\twarehouse=W\n\tas select 1;\ncreate or replace masking policy P_A as (V VARCHAR) \nreturns VARCHAR ->\n'x'\nCOMMENT='pc'\n;\ncreate or replace row access policy P_B as (V NUMBER(38,0)) \nreturns BOOLEAN ->\nv > 0\n;\ncreate or replace masking policy P_C as (V NUMBER(38,0)) \nreturns NUMBER(38,0) ->\nv\n;";
    check(&s, "'schema', 'x'", want);
    let full = ddl(&s, "'schema', 'x', true").unwrap();
    for name in [
        "tag D.X.A_TAG ;",
        "masking policy D.X.P_A as",
        "row access policy D.X.P_B as",
    ] {
        assert!(full.contains(name), "{full}");
    }
    // Two that Snowflake can't have side by side.
    run(&s, "create masking policy p_b as (v int) returns int -> v");
    let err = ddl(&s, "'schema', 'x'").unwrap_err();
    assert_eq!(err.code, "SNOWMOCK-0001", "{err}");
    run(&s, "drop masking policy p_b");
    check(&s, "'schema', 'x'", want);
    // One that can't be written makes the whole of it refused.
    run(&s, "alter tag a_tag set masking policy p_a");
    let err = ddl(&s, "'schema', 'x'").unwrap_err();
    assert_eq!(err.code, "SNOWMOCK-0001", "{err}");
}

/// Recorded on 2026-12-30.
#[test]
fn the_allowed_values_of_a_tag_are_altered() {
    let s = session();
    let text = |name: &str| ddl(&s, &format!("'tag', '{name}'")).unwrap();
    run(&s, "create tag tg");
    run(&s, "alter tag tg add allowed_values 'z', 'y'");
    assert_eq!(
        text("tg"),
        "create or replace tag TG  allowed_values  'z' , 'y' ;"
    );
    run(&s, "alter tag tg add allowed_values 'y', 'x';");
    assert_eq!(
        text("tg"),
        "create or replace tag TG  allowed_values  'z' , 'y' , 'x' ;"
    );
    run(
        &s,
        "create tag t1 allowed_values 'b', 'a', 'it''s', 'x\\\\y', 'l1\\nl2' comment = 'c ''q'' \\\\ z'",
    );
    run(&s, "alter tag t1 drop allowed_values 'a', 'nope'");
    assert_eq!(
        text("t1"),
        "create or replace tag T1  allowed_values  'b' , 'it''s' , 'x\\\\y' , 'l1\\nl2' COMMENT='c ''q'' \\\\ z'\n;"
    );
    run(&s, "create tag t4 allowed_values $$d'd$$, 'a', 'a'");
    run(&s, "alter tag t4 unset allowed_values");
    assert_eq!(text("t4"), "create or replace tag T4 ;");
    run(&s, "alter tag t4 drop allowed_values 'q'");
    assert_eq!(text("t4"), "create or replace tag T4 ;");
    run(&s, "create tag one allowed_values 'only'");
    run(&s, "alter tag one drop allowed_values 'only'");
    assert_eq!(text("one"), "create or replace tag ONE  allowed_values ;");
    // Snowflake doesn't run this text, and snowmock does.
    run(&s, "create tag g allowed_values 'q' comment = 'c3'");
    run(&s, "alter tag g drop allowed_values 'q'");
    let empty = "create or replace tag G  allowed_values COMMENT='c3'\n;";
    assert_eq!(text("g"), empty);
    run(&s, empty);
    assert_eq!(text("g"), empty);
    run(&s, "alter tag if exists g add allowed_values 'n'");
    assert_eq!(
        text("g"),
        "create or replace tag G  allowed_values  'n' COMMENT='c3'\n;"
    );
    run(&s, "alter tag if exists nope add allowed_values 'n'");
}

/// Recorded on 2026-12-30.
#[test]
fn the_body_of_a_policy_is_altered() {
    let s = session();
    run(
        &s,
        "create masking policy m1 as (v varchar) returns varchar -> case when v = 'it''s' then v else 'x\\\\y' end",
    );
    run(&s, "alter masking policy m1 set body -> 'z' || v");
    check(
        &s,
        "'policy', 'm1'",
        "create or replace masking policy M1 as (V VARCHAR) \nreturns VARCHAR ->\n'z' || v\n;",
    );
    let (columns, row) = described(&s, "masking policy m1");
    assert_eq!(columns, ["name", "signature", "return_type", "body"]);
    assert_eq!(row[3], Value::Text("'z' || v".into()));
    // The comment and the option stay.
    run(
        &s,
        "create masking policy b as (v varchar) returns varchar -> v comment = 'k' exempt_other_policies = true",
    );
    run(&s, "alter masking policy b set body -> 'n' || v");
    check(
        &s,
        "'policy', 'b'",
        "create or replace masking policy B as (V VARCHAR) \nreturns VARCHAR ->\n'n' || v\nCOMMENT='k'\nEXEMPT_OTHER_POLICIES=TRUE\n;",
    );
    run(
        &s,
        "create row access policy r1 as (v varchar) returns boolean -> v = 'it''s'",
    );
    run(
        &s,
        "alter row access policy r1 set body ->\n  -- c\n  v <> 'it''s'  ",
    );
    check(
        &s,
        "'policy', 'r1'",
        "create or replace row access policy R1 as (V VARCHAR) \nreturns BOOLEAN ->\nv <> 'it''s'\n;",
    );
}

/// Masking gives a string that doesn't end an end, and must not make the statement a
/// right one (#1400).
#[test]
fn a_secret_that_does_not_end_is_refused() {
    let s = session();
    let secret = format!("dummy{}", std::process::id());
    run(&s, "create user u0");
    for (sql, code) in [
        (format!("create user u1 password = '{secret}"), "001003"),
        (format!("alter user u0 set password = $${secret}"), "001003"),
        (format!("create user u1 password = \"{secret}"), "001003"),
        (
            format!("create user u1 password = '{secret}' /* c"),
            "001003",
        ),
        (
            format!("create user u1 password = ? comment = '{secret}'"),
            "001003",
        ),
        (format!("create user u1 password = x'{secret}'"), "001832"),
        (
            format!("create user identifier('u1') password = ('{secret}'"),
            "001003",
        ),
        (
            format!("create user identifier('u1') password = $v comment = '{secret}'"),
            "001003",
        ),
        (
            format!("create catalog integration i a = (oauth_client_secret = '{secret}'"),
            "001003",
        ),
        (
            format!("execute immediate $$create user u1 password = '{secret}$$"),
            "001003",
        ),
        (
            format!("begin execute immediate 'create user u1 password = ''{secret}'; end"),
            "001003",
        ),
    ] {
        let error = s.0.execute(&s.1, &sql).unwrap_err().error;
        assert_eq!(error.code, code, "{sql}: {error}");
        assert!(!error.message.contains(&secret), "{error}");
    }
    let users = s.0.execute(&s.1, "show users like 'u1'").unwrap();
    assert_eq!(users.rows.len(), 0);
    run(&s, &format!("create user u1 password = '{secret}'"));
}
