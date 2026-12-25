//! `VARIANT`, `OBJECT` and `ARRAY` values from a statement to its result
//! (docs/internals/semi-structured.md).

#![allow(clippy::unwrap_used, clippy::panic, missing_docs)]

use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

fn session() -> (Service, String) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let login = |svc: &Service| {
        svc.login(
            &Credentials {
                account: Some("acme".into()),
                user: Some("alice".into()),
            },
            &RequestedContext {
                database: Some("db".into()),
                schema: Some("public".into()),
                ..RequestedContext::default()
            },
        )
        .unwrap()
        .session_token
    };
    let token = login(&svc);
    svc.execute(&token, "create database db").unwrap();
    let token = login(&svc);
    (svc, token)
}

fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
    svc.execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
}

/// The first row of `sql`, each value as text (`None`: NULL).
fn row(svc: &Service, token: &str, sql: &str) -> Vec<Option<String>> {
    cells(&run(svc, token, sql).rows[0])
}

fn cells(row: &[Value]) -> Vec<Option<String>> {
    row.iter()
        .map(|v| match v {
            Value::Null => None,
            Value::Text(t) => Some(t.clone()),
            Value::Boolean(b) => Some(b.to_string()),
            Value::Number { unscaled, scale } => Some(format!("{unscaled}e-{scale}")),
            Value::Float(f) => Some(f.to_string()),
            other => Some(format!("{other:?}")),
        })
        .collect()
}

fn some(texts: &[&str]) -> Vec<Option<String>> {
    texts.iter().map(|t| Some((*t).to_string())).collect()
}

fn code(svc: &Service, token: &str, sql: &str) -> String {
    match svc.execute(token, sql) {
        Ok(out) => panic!("{sql}: ran, {:?}", out.rows),
        Err(e) => e.error.code,
    }
}

#[test]
fn parse_json_gives_a_variant_in_snowflake_s_text() {
    let (svc, t) = session();
    let out = run(
        &svc,
        &t,
        r#"select parse_json('{"b": [1, "x", null], "a": 1.50}') as v, parse_json('1.912e2'), parse_json(' "s" '), parse_json('null'), parse_json(''), parse_json(null)"#,
    );
    assert!(out.columns.iter().all(|c| c.ty == SfType::Variant));
    assert_eq!(out.columns[0].name, "V");
    assert_eq!(
        cells(&out.rows[0]),
        [
            Some("{\n  \"a\": 1.5,\n  \"b\": [\n    1,\n    \"x\",\n    null\n  ]\n}".into()),
            Some("1.912000000000000e+02".into()),
            Some("\"s\"".into()),
            Some("null".into()),
            None,
            None,
        ]
    );
    // JSON null is a value; SQL NULL is not.
    assert_eq!(
        row(
            &svc,
            &t,
            "select parse_json('null') is null, parse_json('') is null"
        ),
        some(&["false", "true"])
    );
}

#[test]
fn parse_json_fails_on_text_that_is_not_json() {
    let (svc, t) = session();
    for sql in [
        "select parse_json('{a 1}')",
        "select parse_json('[1, 2')",
        "select parse_json('nonsense')",
        r#"select parse_json('{"a": 1, "a": 2}')"#,
        r#"select parse_json('{"a": 1, "a": 2}', 's')"#,
    ] {
        assert_eq!(code(&svc, &t, sql), "100069", "{sql}");
    }
    assert_eq!(
        row(
            &svc,
            &t,
            r#"select to_json(parse_json('{"a": 1, "a": 2}', 'd'))"#
        ),
        some(&[r#"{"a":2}"#])
    );
    assert_eq!(code(&svc, &t, "select parse_json()"), "000938");
    assert_eq!(code(&svc, &t, "select parse_json('1', 'd', 3)"), "000939");
    // Not settled by the documentation: refused.
    assert_eq!(code(&svc, &t, "select parse_json(1)"), "SNOWMOCK-0001");
    assert_eq!(
        code(&svc, &t, "select parse_json('1', 'x')"),
        "SNOWMOCK-0001"
    );
}

#[test]
fn to_json_and_casts_to_variant() {
    let (svc, t) = session();
    let out = run(
        &svc,
        &t,
        r#"select to_json(parse_json('{"b":1,"a":2}')), to_json(null), to_json(parse_json('null')), to_json(parse_json('"s"'))"#,
    );
    assert!(matches!(out.columns[0].ty, SfType::Varchar { .. }));
    assert_eq!(
        cells(&out.rows[0]),
        [
            Some(r#"{"a":2,"b":1}"#.into()),
            None,
            Some("null".into()),
            Some("\"s\"".into())
        ]
    );
    let out = run(
        &svc,
        &t,
        "select 'Sample'::variant, to_variant(1.50), 2::variant, true::variant, 1.5::float::variant, to_variant(null), '{\"a\":1}'::variant, cast(7 as variant)",
    );
    assert!(out.columns.iter().all(|c| c.ty == SfType::Variant));
    assert_eq!(
        cells(&out.rows[0]),
        [
            Some("\"Sample\"".into()),
            Some("1.5".into()),
            Some("2".into()),
            Some("true".into()),
            Some("1.500000000000000e+00".into()),
            None,
            // A string stays a string: it is not parsed.
            Some("\"{\\\"a\\\":1}\"".into()),
            Some("7".into()),
        ]
    );
    for sql in [
        "select to_variant(current_date)",
        "select to_variant('12:00'::time)",
        "select 'nan'::float::variant",
        "select try_cast('1' as variant)",
        "select to_json('x')",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
}

#[test]
fn object_and_array_casts() {
    let (svc, t) = session();
    let out = run(
        &svc,
        &t,
        r#"select parse_json('{"a":1}')::object, parse_json('[1,2]')::array, parse_json('null')::object, parse_json('null')::array, 1::array, 'x'::array, parse_json('{"a":1}')::array, to_array(parse_json('[]')), to_object(parse_json('{}'))"#,
    );
    let types: Vec<SfType> = out.columns.iter().map(|c| c.ty).collect();
    assert_eq!(
        types,
        [
            SfType::Object,
            SfType::Array,
            SfType::Object,
            SfType::Array,
            SfType::Array,
            SfType::Array,
            SfType::Array,
            SfType::Array,
            SfType::Object
        ]
    );
    assert_eq!(
        cells(&out.rows[0]),
        [
            Some("{\n  \"a\": 1\n}".into()),
            Some("[\n  1,\n  2\n]".into()),
            None,
            None,
            Some("[\n  1\n]".into()),
            Some("[\n  \"x\"\n]".into()),
            Some("[\n  {\n    \"a\": 1\n  }\n]".into()),
            Some("[]".into()),
            Some("{}".into()),
        ]
    );
    assert_eq!(code(&svc, &t, "select parse_json('[1]')::object"), "100071");
    assert_eq!(code(&svc, &t, "select 'x'::object"), "SNOWMOCK-0001");
    assert_eq!(code(&svc, &t, "select 1::object"), "SNOWMOCK-0001");
}

#[test]
#[allow(clippy::too_many_lines)] // a list of statements
fn a_variant_casts_to_the_scalar_types() {
    let (svc, t) = session();
    run(&svc, &t, "create table j (id int, v variant)");
    run(
        &svc,
        &t,
        r#"insert into j select 1, parse_json('{"s": "Ada", "n": 1.5, "i": "12", "t": true, "d": "2024-02-29", "ts": "2024-02-29 01:02:03", "nil": null, "f": 2.5e0, "o": {"k": [1]}}')"#,
    );
    run(&svc, &t, "insert into j select 2, null");
    // Path access comes later, so each value is its own VARIANT here.
    let out = run(
        &svc,
        &t,
        r#"select parse_json('"Ada"')::varchar, parse_json('1.5')::varchar, parse_json('true')::varchar, parse_json('null')::varchar, parse_json('{"k": [1, "x"]}')::varchar, parse_json('[1]')::string, parse_json('"abc"')::varchar(3)"#,
    );
    assert!(matches!(out.columns[0].ty, SfType::Varchar { .. }));
    assert_eq!(
        cells(&out.rows[0]),
        [
            Some("Ada".into()),
            Some("1.5".into()),
            Some("true".into()),
            None,
            Some(r#"{"k":[1,"x"]}"#.into()),
            Some("[1]".into()),
            Some("abc".into()),
        ]
    );
    let out = run(
        &svc,
        &t,
        r#"select parse_json('1.5')::int, parse_json('"12"')::int, parse_json('1.5')::number(5,2), parse_json('2.5e0')::number(5,1), parse_json('null')::int, parse_json('1.5')::float, parse_json('2.5e0')::float, parse_json('"1e2"')::float"#,
    );
    assert_eq!(out.columns[0].ty, SfType::INTEGER);
    assert_eq!(
        out.columns[2].ty,
        SfType::Number {
            precision: 5,
            scale: 2
        }
    );
    assert_eq!(out.columns[5].ty, SfType::Float);
    assert_eq!(
        cells(&out.rows[0]),
        [
            Some("2e-0".into()),
            Some("12e-0".into()),
            Some("150e-2".into()),
            Some("25e-1".into()),
            None,
            Some("1.5".into()),
            Some("2.5".into()),
            Some("100".into()),
        ]
    );
    let out = run(
        &svc,
        &t,
        r#"select parse_json('true')::boolean, parse_json('"false"')::boolean, parse_json('0')::boolean, parse_json('2')::boolean, parse_json('null')::boolean, parse_json('"2024-02-29"')::date, parse_json('"2024-02-29 01:02:03"')::timestamp, parse_json('"01:02:03"')::time"#,
    );
    assert_eq!(out.columns[0].ty, SfType::Boolean);
    assert_eq!(out.columns[5].ty, SfType::Date);
    assert_eq!(out.columns[6].ty, SfType::TimestampNtz { scale: 9 });
    assert_eq!(
        cells(&out.rows[0])[..5],
        [
            Some("true".into()),
            Some("false".into()),
            Some("false".into()),
            Some("true".into()),
            None
        ]
    );
    assert_eq!(out.rows[0][5], Value::Date(19782));
    assert_eq!(out.rows[0][7], Value::Time(3_723_000_000_000));
    // From a table, NULL stays NULL.
    let out = run(
        &svc,
        &t,
        "select v::varchar is null, v is null from j order by id",
    );
    assert_eq!(cells(&out.rows[0]), some(&["false", "false"]));
    assert_eq!(cells(&out.rows[1]), some(&["true", "true"]));

    assert_eq!(
        code(&svc, &t, r#"select parse_json('"abc"')::varchar(2)"#),
        "100078"
    );
    assert_eq!(
        code(&svc, &t, r#"select parse_json('"abc"')::int"#),
        "100038"
    );
    assert_eq!(code(&svc, &t, "select parse_json('[1]')::int"), "100071");
    assert_eq!(
        code(&svc, &t, r#"select parse_json('{"a":1}')::boolean"#),
        "100071"
    );
    assert_eq!(code(&svc, &t, "select parse_json('true')::date"), "100071");
    for sql in [
        "select parse_json('true')::int",
        "select parse_json('1')::date",
        "select parse_json('1')::binary",
        "select parse_json('1')::timestamp_tz",
        "select try_cast(parse_json('1') as int)",
        "select try_cast(parse_json('1') as varchar)",
        "select parse_json('[1]')::array::int",
        r#"select parse_json('{"a":1}')::object::boolean"#,
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
}

#[test]
#[allow(clippy::too_many_lines)] // a list of statements
fn tables_hold_semi_structured_columns() {
    let (svc, t) = session();
    run(
        &svc,
        &t,
        "create table s (id int, v variant, o object, a array)",
    );
    let out = run(&svc, &t, "describe table s");
    let types: Vec<Option<String>> = out.rows.iter().map(|r| cells(r)[1].clone()).collect();
    assert_eq!(types, some(&["NUMBER(38,0)", "VARIANT", "OBJECT", "ARRAY"]));

    run(
        &svc,
        &t,
        r#"insert into s select 1, parse_json('{"k": [1, 2]}'), parse_json('{"k": 1}'), parse_json('[1, "a"]')"#,
    );
    // What a plain value becomes in a VARIANT column: a string stays a string.
    run(
        &svc,
        &t,
        "insert into s (id, v) values (2, 'text'), (3, '{\"a\": 1}')",
    );
    run(&svc, &t, "insert into s (id, v) values (4, 1.50)");
    run(&svc, &t, "insert into s (id, v) select 5, true");
    run(
        &svc,
        &t,
        "insert into s (id, v, o, a) values (6, null, null, null)",
    );
    run(&svc, &t, "insert into s (id, a) select 7, 'x'::array");
    run(
        &svc,
        &t,
        "insert into s (id, o, a) select 8, parse_json('null'), parse_json('null')",
    );

    let out = run(&svc, &t, "select * from s order by id");
    let types: Vec<SfType> = out.columns.iter().map(|c| c.ty).collect();
    assert_eq!(
        types,
        [
            SfType::INTEGER,
            SfType::Variant,
            SfType::Object,
            SfType::Array
        ]
    );
    let got: Vec<Vec<Option<String>>> = out.rows.iter().map(|r| cells(r)[1..].to_vec()).collect();
    assert_eq!(
        got,
        [
            vec![
                Some("{\n  \"k\": [\n    1,\n    2\n  ]\n}".into()),
                Some("{\n  \"k\": 1\n}".into()),
                Some("[\n  1,\n  \"a\"\n]".into()),
            ],
            vec![Some("\"text\"".into()), None, None],
            vec![Some("\"{\\\"a\\\": 1}\"".into()), None, None],
            vec![Some("1.5".into()), None, None],
            vec![Some("true".into()), None, None],
            vec![None, None, None],
            vec![None, None, Some("[\n  \"x\"\n]".into())],
            vec![None, None, None],
        ]
    );
    assert_eq!(
        row(&svc, &t, "select count(v), count(*), count(o) from s"),
        some(&["5e-0", "8e-0", "1e-0"])
    );
    assert_eq!(
        row(
            &svc,
            &t,
            "select id from s where v is not null and a is not null"
        ),
        some(&["1e-0"])
    );

    // UPDATE and DELETE write the table again.
    run(
        &svc,
        &t,
        "update s set v = parse_json('[true]'), a = null where id = 1",
    );
    run(&svc, &t, "delete from s where id > 1");
    assert_eq!(
        row(&svc, &t, "select to_json(v), to_json(o), a from s"),
        [Some("[true]".into()), Some(r#"{"k":1}"#.into()), None]
    );

    assert_eq!(
        code(&svc, &t, "insert into s (o) select parse_json('[1]')"),
        "SNOWMOCK-0001"
    );
    // A column takes less than a cast does: nothing is wrapped in an array.
    for sql in [
        "insert into s (o) select 'x'",
        "insert into s (a) select 'x'",
        "insert into s (a) values (1)",
        "insert into s (a) select parse_json('{\"a\": 1}')",
        "insert into s (o) values ('{}')",
        "insert into s (a) select parse_json('{\"a\":1}')::object",
        "insert into s (o) select parse_json('[1]')::array",
        "update s set a = o",
        "insert into s (a) select 'x' from s where false",
        "insert into s (o) select null::varchar",
        "update s set a = 1",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
    assert_eq!(
        code(&svc, &t, "insert into s (v) select current_date"),
        "SNOWMOCK-0001"
    );
    assert_eq!(
        code(&svc, &t, "insert into s (id) select parse_json('1')"),
        "SNOWMOCK-0001"
    );
    assert_eq!(
        code(&svc, &t, "insert into s (v) values (parse_json('1'))"),
        "002014"
    );
    assert_eq!(
        code(&svc, &t, "insert into s (v) values (to_variant(1))"),
        "002014"
    );
}

#[test]
fn uses_that_are_not_emulated_fail() {
    let (svc, t) = session();
    run(
        &svc,
        &t,
        "create table u (id int, v variant, w variant, a array, s varchar)",
    );
    run(
        &svc,
        &t,
        "insert into u select 1, parse_json('1'), parse_json('2'), parse_json('[1]'), 'x'",
    );
    for sql in [
        "select id from u order by v",
        "select v, count(*) from u group by v",
        "select distinct v from u",
        "select count(distinct v) from u",
        "select min(v) from u",
        "select id from u where v = w",
        "select id from u where v in (1, 2)",
        "select id from u where v",
        "select v + 1 from u",
        "select v || 'x' from u",
        "select upper(v) from u",
        "select coalesce(v, w) from u",
        "select x.id from u x join u y on x.v = y.v",
        "select x.id from u x join u y using (v)",
        "select v from u union select w from u",
        "select v from u intersect select w from u",
        "select v from u union all select a from u",
        "select v from u union all select s from u",
        "select iff(id = 1, v, a) from u",
        "select iff(id = 1, v, s) from u",
        "select case v when w then 1 end from u",
        "select row_number() over (order by v) from u",
        "select v.variant from u",
        "select id from u where v in (select w from u)",
        "with recursive r as (select v from u union select v from r) select to_json(v) from r",
        "select named_struct('variant', '[1, 2]')",
        "select to_json(named_struct('variant', 'x'))",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
    // These don't compare or convert a value.
    assert_eq!(
        row(
            &svc,
            &t,
            "select to_json(iff(id = 1, v, w)), to_json(case when id = 2 then v end), to_json(x.xv) from u, (select v as xv from u union all select w from u) x where to_json(x.xv) = '2'"
        ),
        [Some("1".into()), None, Some("2".into())]
    );
    assert_eq!(
        row(&svc, &t, "select (select v from u), to_json(true::variant)"),
        some(&["1", "true"])
    );
}

/// Recorded from Snowflake 2026-12-25.
#[test]
fn parse_json_reads_more_than_json() {
    let (svc, t) = session();
    assert_eq!(
        row(
            &svc,
            &t,
            "select to_json(parse_json('[1E400, nan, 01, , {a: 1,}]')), parse_json('undefined') is null, parse_json(',') is null, typeof(parse_json('NaN')), parse_json('1e999')::float = 'inf'::float"
        ),
        some(&[
            "[Infinity,NaN,1,undefined,{\"a\":1}]",
            "true",
            "false",
            "DOUBLE",
            "true"
        ])
    );
}

/// The answers that docs/internals/semi-structured.md lists as not verified.
#[test]
fn choices_the_note_lists() {
    let (svc, t) = session();
    assert_eq!(
        row(
            &svc,
            &t,
            "select parse_json('1.0'), parse_json('-0'), parse_json('1e3'), parse_json('1E-3'), parse_json('123456789012345678901234567890123456789'), parse_json('-1e-400'), 3::float::variant, to_variant(1.50::number(10,2))"
        ),
        some(&[
            "1",
            "0",
            "1.000000000000000e+03",
            "1.000000000000000e-03",
            "1.234567890123457e+38",
            "-0.000000000000000e+00",
            "3.000000000000000e+00",
            "1.5"
        ])
    );
    let e = svc
        .execute(&t, r#"select parse_json('{"a": 1, "a": 2}')"#)
        .unwrap_err();
    assert_eq!(
        e.error.message,
        "Error parsing JSON: duplicate object attribute \"a\", pos 12"
    );
    assert_eq!(e.error.sqlstate, "22P02");
    let e = svc
        .execute(&t, "select parse_json('[1]')::int")
        .unwrap_err();
    assert_eq!(e.error.message, "Failed to cast variant value [1] to FIXED");
    assert_eq!(
        row(
            &svc,
            &t,
            r#"select parse_json('"1.5"')::int, parse_json('"yes"')::boolean, parse_json('0.0e0')::boolean, parse_json('1.5e0')::varchar, parse_json('{"a":1}')::object::varchar, parse_json('[1,2]')::array::varchar, to_json(1.5::float::variant)"#
        ),
        some(&[
            "2e-0",
            "true",
            "false",
            // Recorded 2026-12-25 in a task (#394).
            "1.5",
            r#"{"a":1}"#,
            "[1,2]",
            "1.500000000000000e+00"
        ])
    );
    for sql in [
        "select parse_json(true)",
        "select parse_json('1', null)",
        "select * from values (parse_json('1'))",
    ] {
        assert_ne!(code(&svc, &t, sql), "", "{sql}");
    }
    assert_eq!(
        code(&svc, &t, "select * from values ('x'::variant)"),
        "002014"
    );
    // A double keeps all its digits, though it prints with 16.
    assert_eq!(
        row(
            &svc,
            &t,
            "select (0.1::float + 0.2::float)::variant::float = 0.1::float + 0.2::float, parse_json('1.7976931348623157e308'), parse_json('1.7976931348623157e308')::float = 1.7976931348623157e308::float"
        ),
        some(&["true", "1.797693134862316e+308", "true"])
    );
    // 1,000 levels are the most, also for the array that TO_ARRAY adds.
    let deep = |levels: usize| {
        format!("parse_json(repeat('{{\"a\":', {levels}) || '1' || repeat('}}', {levels}))")
    };
    run(&svc, &t, &format!("select {}", deep(1000)));
    assert_eq!(code(&svc, &t, &format!("select {}", deep(1001))), "100069");
    assert_eq!(
        code(&svc, &t, &format!("select to_array({})", deep(1000))),
        "SNOWMOCK-0001"
    );
    run(&svc, &t, &format!("select to_array({})", deep(999)));
    // A DEFAULT is converted like an inserted value.
    run(
        &svc,
        &t,
        "create table d (id int, v variant default 'x', a array default 1::array)",
    );
    run(&svc, &t, "insert into d (id) values (1)");
    assert_eq!(
        row(&svc, &t, "select to_json(v), to_json(a) from d"),
        some(&["\"x\"", "[1]"])
    );
    // A column added later is NULL in the rows that were there; with a DEFAULT
    // it is refused when those rows are read.
    run(&svc, &t, "alter table d add column w variant");
    run(&svc, &t, "alter table d add column x variant default 'y'");
    assert_eq!(row(&svc, &t, "select w from d"), [None]);
    assert_eq!(code(&svc, &t, "select x from d"), "SNOWMOCK-0001");
    let out = run(
        &svc,
        &t,
        "select parse_json('1') as pj, parse_json('{}')::object as o, to_json(parse_json('1')) as tj, iff(true, parse_json('1'), null) as i",
    );
    let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
    assert_eq!(types, ["VARIANT", "OBJECT", "VARCHAR(16777216)", "VARIANT"]);
    assert!(out.columns.iter().all(|c| c.nullable));
}

#[test]
#[allow(clippy::too_many_lines)] // a list of statements
fn paths_read_into_a_value() {
    let (svc, t) = session();
    run(
        &svc,
        &t,
        "create table p (id int, v variant, o object, a array)",
    );
    run(
        &svc,
        &t,
        r#"insert into p select 1, parse_json('{"name": "Ada", "Name": "upper", "n": 1.5, "tags": ["x", "y"], "nested": {"k": {"deep": true}}, "nil": null, "a b": 1}'), parse_json('{"k": [1, 2]}'), parse_json('[10, {"x": 1}]')"#,
    );
    run(
        &svc,
        &t,
        "insert into p (id, v) select 2, parse_json('[10, 20, 30]')",
    );
    run(&svc, &t, "insert into p (id) values (3)");
    let out = run(
        &svc,
        &t,
        r#"select v:name, v:Name, v:NAME, v:"name", v['name'], get(v, 'name'), get_path(v, 'nested.k.deep'), v:nested.k.deep, v:tags[0], v:tags[5], v[0], v:missing, v:nil, v:"a b", p.v:n, v:nested['k'].deep, v['tags'][1] from p order by id"#,
    );
    assert!(out.columns.iter().all(|c| c.ty == SfType::Variant));
    assert_eq!(out.columns[0].name, "V:NAME");
    assert_eq!(
        cells(&out.rows[0]),
        [
            Some("\"Ada\"".into()),
            Some("\"upper\"".into()),
            None,
            Some("\"Ada\"".into()),
            Some("\"Ada\"".into()),
            Some("\"Ada\"".into()),
            Some("true".into()),
            Some("true".into()),
            Some("\"x\"".into()),
            None,
            None,
            None,
            Some("null".into()),
            Some("1".into()),
            Some("1.5".into()),
            Some("true".into()),
            Some("\"y\"".into()),
        ]
    );
    let second = cells(&out.rows[1]);
    assert_eq!(second[10], Some("10".into()));
    assert!(
        second
            .iter()
            .enumerate()
            .all(|(i, c)| i == 10 || c.is_none())
    );
    assert!(cells(&out.rows[2]).iter().all(Option::is_none));

    // OBJECT and ARRAY columns, keys from a column, and the casts of what comes out.
    assert_eq!(
        row(
            &svc,
            &t,
            "select o:k[1], o['k'], a[0], a[1].x, a[id], get(a, 5), get(o, 'zz'), get(v, null), v:tags[id]::varchar, v:n::int, v:name::varchar, v:nil::varchar, v:nested.k.deep::boolean, get_path(a, '[1].x'), get_path(v, 'tags[1]'), get_path(v, null) from p where id = 1"
        ),
        [
            Some("2".into()),
            Some("[\n  1,\n  2\n]".into()),
            Some("10".into()),
            Some("1".into()),
            Some("{\n  \"x\": 1\n}".into()),
            None,
            None,
            None,
            Some("y".into()),
            Some("2e-0".into()),
            Some("Ada".into()),
            None,
            Some("true".into()),
            Some("1".into()),
            Some("\"y\"".into()),
            None,
        ]
    );
    assert_eq!(
        row(
            &svc,
            &t,
            "select v:name is null, v:missing is null, v:nil is null from p where id = 1"
        ),
        some(&["false", "true", "false"])
    );
    // A qualified column, and a constant index written with a fraction of zeros.
    assert_eq!(
        row(
            &svc,
            &t,
            "select p.v['name'], p.a[0], db.public.p.a[1].x, p.v['tags'][1], x.v['nested'].k.deep, get(a, 1.0):x, a[0.0] from p, (select v from p where id = 1) x where p.id = 1"
        ),
        some(&["\"Ada\"", "10", "1", "\"y\"", "true", "1", "10"])
    );
    assert_eq!(
        code(&svc, &t, "select p.v['variant'], p.zz[0] from p"),
        "000904"
    );
    assert_eq!(code(&svc, &t, "select get(v) from p"), "000938");
    assert_eq!(code(&svc, &t, "select get(v, 'a', 'b') from p"), "000939");
    for sql in [
        "select o[0] from p",
        "select a['x'] from p",
        "select a:x from p",
        "select get(v, 1.5) from p",
        "select get(v, true) from p",
        "select get('x', 0)",
        "select id[0] from p",
        "select get_path(v, '') from p",
        "select get_path(v, 'a..b') from p",
        "select get_path(v, v:name::varchar) from p",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
}

#[test]
fn a_variant_compares_with_a_scalar_by_its_value() {
    let (svc, t) = session();
    run(&svc, &t, "create table c (id int, v variant)");
    run(
        &svc,
        &t,
        r#"insert into c select column1, parse_json(column2) from values (1, '{"name": "Ada", "n": 1.5, "s": "12", "t": true, "nil": null, "big": 12345678901234567890123456789012345678, "f": 2.5e0, "o": {"a": 1}}'), (2, '{"name": "Bob", "n": 2, "s": "x", "t": false}'), (3, '{}')"#,
    );
    let ids = |sql: &str| -> Vec<String> {
        run(&svc, &t, sql)
            .rows
            .iter()
            .map(|r| cells(r)[0].clone().unwrap())
            .collect()
    };
    assert_eq!(ids("select id from c where v:name = 'Ada'"), ["1e-0"]);
    assert_eq!(
        ids("select id from c where 'Ada' <> v:name order by id"),
        ["2e-0"]
    );
    assert_eq!(
        ids("select id from c where v:name > 'Ada' order by id"),
        ["2e-0"]
    );
    assert_eq!(
        ids("select id from c where v:n > 1 order by id"),
        ["1e-0", "2e-0"]
    );
    assert_eq!(ids("select id from c where v:n = 1.50"), ["1e-0"]);
    assert_eq!(ids("select id from c where 1.5 < v:n"), ["2e-0"]);
    assert_eq!(ids("select id from c where v:n <= 1.5::float"), ["1e-0"]);
    assert_eq!(
        ids("select id from c where v:n >= id order by id"),
        ["1e-0", "2e-0"]
    );
    assert_eq!(ids("select id from c where v:f = 2.5"), ["1e-0"]);
    assert_eq!(ids("select id from c where v:t = true"), ["1e-0"]);
    assert_eq!(ids("select id from c where v:t != true"), ["2e-0"]);
    // A string inside is read as the scalar's type; a number prints as text.
    assert_eq!(ids("select id from c where v:s = 12 and id = 1"), ["1e-0"]);
    assert_eq!(ids("select id from c where v:n = '1.5'"), ["1e-0"]);
    // Every digit counts.
    assert_eq!(
        ids("select id from c where v:big = 12345678901234567890123456789012345678"),
        ["1e-0"]
    );
    assert_eq!(
        ids("select id from c where v:big = 12345678901234567890123456789012345679"),
        [""; 0]
    );
    // JSON null, a missing key and NULL compare as NULL.
    assert_eq!(
        ids("select id from c where v:nil = 'x' or v:nil <> 'x' or v:missing = 1 or v:name = null"),
        [""; 0]
    );
    assert_eq!(
        row(
            &svc,
            &t,
            "select v:n = 1.5, v:nil = 1, v:name = 'Ada' and v:n < 2 from c where id = 1"
        ),
        [Some("true".into()), None, Some("true".into())]
    );
    assert_eq!(
        ids("select a.id from c a join c b on a.v:n > b.id and b.id = 1 order by 1"),
        ["1e-0", "2e-0"]
    );
    assert_eq!(code(&svc, &t, "select id from c where v:s = 1"), "100038");
    assert_eq!(code(&svc, &t, "select id from c where v:o = 1"), "100071");
    assert_eq!(
        code(&svc, &t, "select id from c where v:o = true"),
        "100071"
    );
    for sql in [
        "select id from c where v:name = v:name",
        "select id from c where v:t = 1",
        "select id from c where v:n = true",
        "select id from c where v:name = current_date",
        "select id from c where v:n between 1 and 2",
        "select id from c where v:n in (1, 2)",
        "select id from c where v:name like 'A%'",
        "select id from c where v:n is distinct from 1",
        "select id from c where v:t",
        "select id from c order by v:n",
        "select v:name, count(*) from c group by v:name",
        "select a.id from c a join c b on a.v:n = b.v:n",
        "select id from c where v:n + 1 > 2",
        "select id from c where parse_json('[1]')::array = 1",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
    // Casts make the rest possible today.
    assert_eq!(
        ids("select v:name::varchar from c where v:name is not null order by v:n::float desc"),
        ["Bob", "Ada"]
    );
}

#[test]
#[allow(clippy::too_many_lines)] // a list of statements
fn values_are_built_and_asked_what_they_hold() {
    let (svc, t) = session();
    let out = run(
        &svc,
        &t,
        r#"select array_construct(), array_construct(1, null, 'a', 1.50, true, parse_json('null'), parse_json('[2]')), object_construct(), object_construct('b', 1, 'a', 'x', 'c', null, null, 2, 'd', parse_json('null'), 'e', array_construct(1)), object_keys(object_construct('b', 1, 'a', 2)), try_parse_json('[1, 2'), try_parse_json('{"a": 1}'), try_parse_json(null), try_parse_json('')"#,
    );
    let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
    assert_eq!(
        types,
        [
            "ARRAY", "ARRAY", "OBJECT", "OBJECT", "ARRAY", "VARIANT", "VARIANT", "VARIANT",
            "VARIANT"
        ]
    );
    assert_eq!(
        cells(&out.rows[0]),
        [
            Some("[]".into()),
            Some(
                "[\n  1,\n  undefined,\n  \"a\",\n  1.5,\n  true,\n  null,\n  [\n    2\n  ]\n]"
                    .into()
            ),
            Some("{}".into()),
            Some(
                "{\n  \"a\": \"x\",\n  \"b\": 1,\n  \"d\": null,\n  \"e\": [\n    1\n  ]\n}".into()
            ),
            Some("[\n  \"a\",\n  \"b\"\n]".into()),
            None,
            Some("{\n  \"a\": 1\n}".into()),
            None,
            None,
        ]
    );
    assert_eq!(
        row(
            &svc,
            &t,
            r#"select array_size(array_construct()), array_size(array_construct(1, null)), array_size(parse_json('[1,2,3]')), array_size(parse_json('{"a":1}')), array_size(parse_json('1')), array_size(null), to_json(array_construct(1, null, 'a')), array_construct(1, 2)[1], array_construct(1, null)[1], object_construct('a', 1):a, object_construct('a', 1)['b'], get(array_construct(1), 0)::int"#
        ),
        [
            Some("0e-0".into()),
            Some("2e-0".into()),
            Some("3e-0".into()),
            None,
            None,
            None,
            Some("[1,undefined,\"a\"]".into()),
            Some("2".into()),
            None,
            Some("1".into()),
            None,
            Some("1e-0".into()),
        ]
    );
    assert_eq!(
        row(
            &svc,
            &t,
            r#"select typeof(parse_json('-17')), typeof(parse_json('123.12')), typeof(parse_json('1.912e2')), typeof(parse_json('"x"')), typeof(parse_json('true')), typeof(parse_json('null')), typeof(parse_json('[1]')), typeof(parse_json('{}')), typeof(parse_json('')), typeof(array_construct()), typeof(object_construct()), typeof(to_variant('x')), typeof(1.5::float::variant), typeof(parse_json('1.0'))"#
        ),
        [
            Some("INTEGER".into()),
            Some("DECIMAL".into()),
            Some("DOUBLE".into()),
            Some("VARCHAR".into()),
            Some("BOOLEAN".into()),
            Some("NULL_VALUE".into()),
            Some("ARRAY".into()),
            Some("OBJECT".into()),
            None,
            Some("ARRAY".into()),
            Some("OBJECT".into()),
            Some("VARCHAR".into()),
            Some("DOUBLE".into()),
            Some("INTEGER".into()),
        ]
    );
    assert_eq!(
        row(
            &svc,
            &t,
            r#"select is_array(parse_json('[1]')), is_array(parse_json('1')), is_object(parse_json('{}')), is_boolean(parse_json('true')), is_varchar(parse_json('"x"')), is_char(parse_json('1')), is_integer(parse_json('1')), is_integer(parse_json('1.5')), is_decimal(parse_json('1')), is_decimal(parse_json('1.5e0')), is_double(parse_json('1')), is_real(parse_json('1.5e0')), is_null_value(parse_json('null')), is_null_value(parse_json('1')), is_null_value(parse_json('')), is_array(array_construct()), is_object(null)"#
        ),
        [
            Some("true".into()),
            Some("false".into()),
            Some("true".into()),
            Some("true".into()),
            Some("true".into()),
            Some("false".into()),
            Some("true".into()),
            Some("false".into()),
            Some("true".into()),
            Some("false".into()),
            Some("true".into()),
            Some("true".into()),
            Some("true".into()),
            Some("false".into()),
            None,
            Some("true".into()),
            None,
        ]
    );
    // A built value goes into a column, and a path reads it back.
    run(
        &svc,
        &t,
        "create table b (id int, o object, a array, v variant)",
    );
    run(
        &svc,
        &t,
        "insert into b select 1, object_construct('k', 1, 'n', object_construct('x', 'y')), array_construct(1, 'a', null), array_construct(1)",
    );
    assert_eq!(
        row(
            &svc,
            &t,
            "select o:n.x::varchar, a[1]::varchar, array_size(a), typeof(v), to_json(object_keys(o)) from b"
        ),
        some(&["y", "a", "3e-0", "ARRAY", "[\"k\",\"n\"]"])
    );
    assert_eq!(code(&svc, &t, "select typeof()"), "000938");
    assert_eq!(code(&svc, &t, "select try_parse_json('1', 'd')"), "000939");
    assert_eq!(
        code(&svc, &t, "select array_size(array_construct(), 1)"),
        "000939"
    );
    for sql in [
        "select object_construct('a')",
        "select object_construct(1, 2)",
        "select object_construct('a', 1, 'a', 2)",
        "select object_construct('a', current_date)",
        "select array_construct(current_date)",
        "select array_size(object_construct())",
        "select array_size('x')",
        "select object_keys(array_construct())",
        "select object_keys(parse_json('1'))",
        "select typeof(1)",
        "select is_array(1)",
        "select try_parse_json(1)",
        "select array_construct(1) = array_construct(1)",
        "select id from b order by a",
        "select object_construct(*) from b",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
    assert_eq!(
        code(&svc, &t, "insert into b (a) values (array_construct(1))"),
        "002014"
    );
}

#[test]
fn array_agg_collects_a_group() {
    let (svc, t) = session();
    run(&svc, &t, "create table g (k varchar, n int, v variant)");
    run(
        &svc,
        &t,
        r#"insert into g select column1, column2, parse_json(column3) from values ('a', 2, '{"x": 2}'), ('a', 1, 'null'), ('a', null, null), ('b', 3, '"s"'), ('c', null, null)"#,
    );
    let out = run(
        &svc,
        &t,
        "select k, to_json(array_agg(n) within group (order by n)), to_json(array_agg(n) within group (order by n desc)), to_json(array_agg(v) within group (order by n)), to_json(array_agg(k) within group (order by n)) from g group by k order by k",
    );
    let got: Vec<Vec<Option<String>>> = out.rows.iter().map(|r| cells(r)).collect();
    assert_eq!(
        got,
        [
            some(&[
                "a",
                "[1,2]",
                "[2,1]",
                r#"[null,{"x":2}]"#,
                r#"["a","a","a"]"#
            ]),
            some(&["b", "[3]", "[3]", r#"["s"]"#, r#"["b"]"#]),
            some(&["c", "[]", "[]", "[]", r#"["c"]"#]),
        ]
    );
    let out = run(
        &svc,
        &t,
        "select array_agg(n), array_agg(n) from g where k = 'zz'",
    );
    assert_eq!(out.columns[0].ty, SfType::Array);
    assert_eq!(cells(&out.rows[0]), some(&["[]", "[]"]));
    assert_eq!(
        row(
            &svc,
            &t,
            "select array_size(array_agg(n)), to_json(array_agg(n order by n)) from g"
        ),
        some(&["3e-0", "[1,2,3]"])
    );
    for sql in [
        "select array_agg(distinct v) from g",
        "select n, array_agg(n) over (order by n) from g",
        "select n, array_agg(n) over (partition by k) from g",
        "select array_agg(n) within group (order by n) over (partition by k) from g",
        "select array_agg(distinct n) from g",
        "select array_agg(distinct n), array_agg(distinct k) from g",
        "select array_agg(n) within group (order by v) from g",
        "select array_agg(current_date) from g",
        "select k from g group by k order by array_agg(n)",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
}

/// Each row of `sql`, its cells joined with `|` (`-`: NULL), JSON compact.
fn lines(svc: &Service, token: &str, sql: &str) -> Vec<String> {
    run(svc, token, sql)
        .rows
        .iter()
        .map(|r| {
            cells(r)
                .into_iter()
                .map(|c| c.map_or_else(|| "-".to_string(), |c| c.replace(['\n', ' '], "")))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
#[allow(clippy::too_many_lines)] // a list of statements
fn flatten_gives_a_row_for_each_part() {
    let (svc, t) = session();
    let out = run(
        &svc,
        &t,
        r#"select * from table(flatten(input => parse_json('[10, "a", null, [1, 2], {"k": 1}]'))) order by index"#,
    );
    let columns: Vec<(String, String)> = out
        .columns
        .iter()
        .map(|c| (c.name.clone(), c.ty.to_string()))
        .collect();
    let expected = [
        ("SEQ", "NUMBER(38,0)"),
        ("KEY", "VARCHAR(16777216)"),
        ("PATH", "VARCHAR(16777216)"),
        ("INDEX", "NUMBER(38,0)"),
        ("VALUE", "VARIANT"),
        ("THIS", "VARIANT"),
    ];
    assert_eq!(
        columns,
        expected.map(|(n, t)| (n.to_string(), t.to_string()))
    );
    let this = r#"[10,"a",null,[1,2],{"k":1}]"#;
    assert_eq!(
        lines(
            &svc,
            &t,
            r#"select * from table(flatten(input => parse_json('[10, "a", null, [1, 2], {"k": 1}]'))) order by index"#
        ),
        [
            format!("1e-0|-|[0]|0e-0|10|{this}"),
            format!("1e-0|-|[1]|1e-0|\"a\"|{this}"),
            format!("1e-0|-|[2]|2e-0|null|{this}"),
            format!("1e-0|-|[3]|3e-0|[1,2]|{this}"),
            format!("1e-0|-|[4]|4e-0|{{\"k\":1}}|{this}"),
        ]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            r#"select key, path, index, value from table(flatten(input => parse_json('{"b": 1, "a": [1, 2], "c": null}'))) order by key"#
        ),
        ["a|a|-|[1,2]", "b|b|-|1", "c|c|-|null"]
    );
    for empty in ["'1'", "'[]'", "'{}'", "'null'", "''"] {
        let sql = format!("select * from table(flatten(input => parse_json({empty})))");
        assert_eq!(lines(&svc, &t, &sql), [""; 0], "{empty}");
        let sql = format!(
            "select key, path, index, value, this from table(flatten(input => parse_json({empty}), outer => true))"
        );
        assert_eq!(lines(&svc, &t, &sql), ["-|-|-|-|-"], "{empty}");
    }
    // The other ways to write it, and the options.
    assert_eq!(
        lines(
            &svc,
            &t,
            "select value from table(flatten(parse_json('[1, 2]'))) order by index"
        ),
        ["1", "2"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select f.value, f.index from lateral flatten(input => parse_json('[1, 2]')) f order by f.index"
        ),
        ["1|0e-0", "2|1e-0"]
    );
    let doc = r#"parse_json('{"a": [1, {"b": 2}], "c": {"d": 3}}')"#;
    assert_eq!(
        lines(
            &svc,
            &t,
            &format!(
                "select key, path, index, value from table(flatten(input => {doc}, recursive => true)) order by path"
            )
        ),
        [
            "a|a|-|[1,{\"b\":2}]",
            "-|a[0]|0e-0|1",
            "-|a[1]|1e-0|{\"b\":2}",
            "b|a[1].b|-|2",
            "c|c|-|{\"d\":3}",
            "d|c.d|-|3"
        ]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            &format!(
                "select key, path, index, value from table(flatten(input => {doc}, path => 'a')) order by path"
            )
        ),
        ["-|a[0]|0e-0|1", "-|a[1]|1e-0|{\"b\":2}"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            &format!(
                "select path from table(flatten(input => {doc}, mode => 'object', path => 'c'))"
            )
        ),
        ["c.d"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            &format!("select path from table(flatten(input => {doc}, mode => 'ARRAY'))")
        ),
        [""; 0]
    );
    for sql in [
        "select * from table(flatten(input => parse_json('[1]'), mode => 'NONSENSE'))",
        "select * from table(flatten(input => parse_json('[1]'), nonsense => true))",
        "select * from table(flatten(input => parse_json('[1]'), outer => 1))",
        "select * from table(flatten(input => parse_json('[1]'), path => 'a..b'))",
        "select * from table(flatten(input => 'x'))",
        "select * from table(flatten(input => 1))",
        "select * from table(flatten())",
        "select * from table(flatten(parse_json('[1]'), 'a'))",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
}

#[test]
#[allow(clippy::too_many_lines)] // a list of statements
fn lateral_flatten_reads_the_row_beside_it() {
    let (svc, t) = session();
    run(&svc, &t, "create table fl (id int, j variant)");
    run(
        &svc,
        &t,
        r#"insert into fl select column1, parse_json(column2) from values (1, '[10, 20]'), (2, '[]'), (3, null), (4, '{"a": 1}'), (5, '[30]')"#,
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select fl.id, f.index, f.key, f.value from fl, lateral flatten(input => fl.j) f order by fl.id, f.index"
        ),
        [
            "1e-0|0e-0|-|10",
            "1e-0|1e-0|-|20",
            "4e-0|-|a|1",
            "5e-0|0e-0|-|30"
        ]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select id, value from fl, table(flatten(input => j, outer => true)) order by id, index"
        ),
        [
            "1e-0|10", "1e-0|20", "2e-0|-", "3e-0|-", "4e-0|1", "5e-0|30"
        ]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select id, value::int + 1 from fl cross join lateral flatten(j) where value > 10 order by 1, 2"
        ),
        ["1e-0|21e-0", "5e-0|31e-0"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select id, count(*), sum(f.value::int) from fl, lateral flatten(input => j, mode => 'ARRAY') f group by id order by id"
        ),
        ["1e-0|2e-0|30e-0", "5e-0|1e-0|30e-0"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select a.id, f.value from fl a inner join lateral flatten(input => a.j) f on f.index = 1 order by 1"
        ),
        ["1e-0|20"]
    );
    // Every input row has its own SEQ.
    assert_eq!(
        lines(
            &svc,
            &t,
            "select count(distinct seq), count(*) from fl, lateral flatten(input => j)"
        ),
        ["3e-0|4e-0"]
    );
    // One FLATTEN over another, and two side by side.
    run(&svc, &t, "create table nest (id int, j variant)");
    run(
        &svc,
        &t,
        r#"insert into nest select 1, parse_json('{"groups": [{"name": "g1", "tags": ["x", "y"]}, {"name": "g2", "tags": []}, {"name": "g3", "tags": ["z"]}]}')"#,
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select g.value:name::varchar, tag.value::varchar from nest, lateral flatten(input => nest.j:groups) g, lateral flatten(input => g.value:tags) tag order by 1, 2"
        ),
        ["g1|x", "g1|y", "g3|z"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select a.value, b.value from table(flatten(parse_json('[1, 2]'))) a, table(flatten(parse_json('[\"x\"]'))) b order by a.index"
        ),
        ["1|\"x\"", "2|\"x\""]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select to_json(array_agg(f.value) within group (order by f.index)) from nest, lateral flatten(input => j:groups[0].tags) f"
        ),
        ["[\"x\",\"y\"]"]
    );
    // Into a table, and under another query.
    run(&svc, &t, "create table tags (id int, tag varchar)");
    run(
        &svc,
        &t,
        "insert into tags select id, value::varchar from fl, lateral flatten(input => j) where id = 1",
    );
    assert_eq!(
        lines(&svc, &t, "select * from tags order by tag"),
        ["1e-0|10", "1e-0|20"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select n from (select id, count(*) as n from fl, lateral flatten(input => j) group by id) where id = 1"
        ),
        ["2e-0"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "with x as (select id, value as v from fl, lateral flatten(input => j)) select max(v::int) from x"
        ),
        ["30e-0"]
    );
    // Before a join with another table, and inside a subquery that reads no other row.
    assert_eq!(
        lines(
            &svc,
            &t,
            "select fl.id, f.value, u.tag from fl, lateral flatten(input => fl.j) f join tags u on u.tag = f.value::varchar order by 3"
        ),
        ["1e-0|10|10", "1e-0|20|20"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select fl.id, u.tag from fl, lateral flatten(input => fl.j) f cross join tags u where f.index = 1 order by 2"
        ),
        ["1e-0|10", "1e-0|20"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select id from fl where id in (select value::int / 10 from table(flatten(input => parse_json('[10, 50]')))) order by id"
        ),
        ["1e-0", "5e-0"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select (select count(*) from table(flatten(input => parse_json('[1, 2]'))))"
        ),
        ["2e-0"]
    );
    let bound = svc.execute_with_binds(
        &t,
        "select value from table(flatten(input => parse_json(?)))",
        &[(1, snowmock_service::Bind::new("TEXT", Some("[1]")))].into(),
    );
    assert_eq!(bound.unwrap_err().error.code, "SNOWMOCK-0001");
    for sql in [
        "select (select count(*) from table(flatten(input => fl.j))) from fl",
        "select fl.id from fl where exists (select 1 from tags, lateral flatten(input => fl.j) f)",
        "select fl.id from fl, lateral flatten(input => fl.j) f left join tags u on u.id = f.index",
        "select id from fl, table(flatten(input => fl.j) within group (order by 1)) f",
        "select id from fl, table(flatten(fl.j) ignore nulls) f",
        "select * from table(flatten(input => (select array_agg(value) from table(flatten(input => parse_json('[1]'))))))",
        "select f.k from fl, lateral flatten(input => fl.j) f(s, k, p, i, val, t)",
        "select * from table(flatten(input => iff(random() < 0.5, parse_json('[1]'), parse_json('[1,2,3]'))))",
        "select id from fl left join lateral flatten(input => fl.j) f on true",
        "select id from fl, lateral flatten(input => fl.id) f",
        "select id from fl, lateral flatten(input => fl.j, path => fl.id::varchar) f",
        "select id from fl, lateral flatten(input => fl.j) f order by f.value",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
}

/// Recorded 2026-12-25, but for the forms with `ON` after a `FLATTEN` that reads
/// another table: Snowflake refuses those.
#[test]
fn flatten_among_other_joins() {
    let (svc, t) = session();
    run(&svc, &t, "create table t (j variant)");
    run(&svc, &t, "insert into t select parse_json('[[1, 2], [3]]')");
    run(&svc, &t, "create table u (k int)");
    run(&svc, &t, "insert into u values (1), (3)");
    for from in [
        "t, lateral flatten(input => t.j) f, lateral flatten(input => f.value) g",
        "t, lateral flatten(input => t.j) f, lateral flatten(input => value) g",
        "t, lateral flatten(input => t.j) f join lateral flatten(input => f.value) g",
        "t, lateral flatten(input => t.j) f join lateral flatten(input => f.value) g on true",
        "t cross join lateral flatten(input => t.j) f cross join lateral flatten(input => f.value) g",
    ] {
        assert_eq!(
            lines(
                &svc,
                &t,
                &format!("select f.index, g.value from {from} order by 1, g.index")
            ),
            ["0e-0|1", "0e-0|2", "1e-0|3"],
            "{from}"
        );
    }
    for from in [
        "t, lateral flatten(input => t.j[0]) f join u on u.k = f.value join u w on w.k = u.k",
        "t cross join lateral flatten(input => t.j[0]) f join u on u.k = f.value join u w on w.k = u.k",
        "t, u join lateral flatten(input => t.j[0]) f where u.k = f.value",
        "t, u left join u w on w.k = u.k cross join lateral flatten(input => t.j[0]) f where u.k = f.value",
    ] {
        assert_eq!(
            lines(&svc, &t, &format!("select f.value, u.k from {from}")),
            ["1|1e-0"],
            "{from}"
        );
    }
    assert_eq!(
        lines(
            &svc,
            &t,
            "select f.value, u.k from t cross join lateral flatten(input => t.j[0]) f left join u on u.k = f.value order by f.index"
        ),
        ["1|1e-0", "2|-"]
    );
}

/// The first two are recorded (2026-12-25).
#[test]
fn a_flatten_of_a_name_that_two_tables_have_is_ambiguous() {
    let (svc, t) = session();
    let two = |name: &str| {
        format!(
            "(select parse_json('[1]') as {name}) t, (select 1 as k, parse_json('[2, 3]') as {name}) u"
        )
    };
    let unnamed = "(select parse_json('[1]') as j), (select parse_json('[2, 3]') as j) u";
    for from in [
        format!("{}, lateral flatten(input => j) f", two("j")),
        format!("{} join lateral flatten(input => j) f on true", two("j")),
        format!("{unnamed} join lateral flatten(input => j) f on true"),
        // Also when it is the name of one of FLATTEN's own columns.
        format!("{}, lateral flatten(input => value) f", two("value")),
        format!("{} join lateral flatten(input => key) f", two("key")),
    ] {
        let sql = format!("select f.value from {from}");
        assert_eq!(code(&svc, &t, &sql), "002028", "{sql}");
    }
}

#[test]
fn flatten_takes_values_that_can_be_repeated() {
    let (svc, t) = session();
    run(&svc, &t, "set doc = '{\"a\": [1, 2]}'");
    run(&svc, &t, "set place = 'a'");
    assert_eq!(
        lines(
            &svc,
            &t,
            "select path, value from table(flatten(input => parse_json($doc), path => $place)) order by index"
        ),
        ["a[0]|1", "a[1]|2"]
    );
    let bound = svc
        .execute_with_binds(
            &t,
            "select value from table(flatten(input => parse_json(:1))) where value > :2",
            &[
                (1, snowmock_service::Bind::new("TEXT", Some("[1, 2]"))),
                (2, snowmock_service::Bind::new("FIXED", Some("1"))),
            ]
            .into(),
        )
        .unwrap();
    assert_eq!(cells(&bound.rows[0]), some(&["2"]));
    assert_eq!(bound.rows.len(), 1);
}
