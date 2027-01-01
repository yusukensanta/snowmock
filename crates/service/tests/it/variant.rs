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
    assert_eq!(code(&svc, &t, "select parse_json('1', 'x')"), "100050");
    // A number or a boolean is read as its text.
    assert_eq!(
        row(
            &svc,
            &t,
            "select parse_json(1), parse_json(true), parse_json(1.50)"
        ),
        some(&["1", "true", "1.5"])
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
    assert_eq!(
        code(&svc, &t, "select try_cast('1' as variant)"),
        "SNOWMOCK-0001"
    );
    assert_eq!(code(&svc, &t, "select to_json('x')"), "001044");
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
    assert_eq!(code(&svc, &t, "select 'x'::object"), "001007");
    assert_eq!(code(&svc, &t, "select 1::object"), "001007");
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
        r#"select parse_json('true')::boolean, parse_json('"false"')::boolean, parse_json('"no"')::boolean, parse_json('"1"')::boolean, parse_json('null')::boolean, parse_json('"2024-02-29"')::date, parse_json('"2024-02-29 01:02:03"')::timestamp, parse_json('"01:02:03"')::time"#,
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
        "100071"
    );
    assert_eq!(code(&svc, &t, "select parse_json('[1]')::int"), "100071");
    assert_eq!(
        code(&svc, &t, r#"select parse_json('{"a":1}')::boolean"#),
        "100071"
    );
    assert_eq!(code(&svc, &t, "select parse_json('true')::date"), "100071");
    for (sql, want) in [
        ("select parse_json('0')::boolean", "100071"),
        ("select parse_json('1')::date", "100071"),
        ("select parse_json('1')::binary", "100071"),
        ("select try_cast(parse_json('1') as int)", "001065"),
        ("select try_cast(parse_json('1') as varchar)", "001065"),
        ("select parse_json('[1]')::array::int", "001007"),
        (r#"select parse_json('{"a":1}')::object::boolean"#, "001007"),
    ] {
        assert_eq!(code(&svc, &t, sql), want, "{sql}");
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
    // A string goes into a VARIANT column only as a VARIANT.
    run(
        &svc,
        &t,
        "insert into s (id, v) select column1, column2::variant from values (2, 'text'), (3, '{\"a\": 1}')",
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
        "100071"
    );
    // A column takes less than a cast does: nothing is wrapped in an array.
    for sql in [
        "insert into s (o) select 'x'",
        "insert into s (a) select 'x'",
        "insert into s (a) values (1)",
        "insert into s (v) values ('x')",
        "insert into s (v) select 'x'",
        "insert into s (v) select current_date",
        "insert into s (o) values ('{}')",
        "insert into s (a) select parse_json('{\"a\":1}')::object",
        "insert into s (o) select parse_json('[1]')::array",
        "update s set a = o",
        "insert into s (a) select 'x' from s where false",
        "insert into s (o) select null::varchar",
        "update s set a = 1",
        "insert into s (id) select parse_json('[1]')::array",
    ] {
        assert_eq!(code(&svc, &t, sql), "002023", "{sql}");
    }
    // A VARIANT goes into a column of any type that it can be cast to.
    run(
        &svc,
        &t,
        "insert into s (id, a) select parse_json('12'), parse_json('{\"a\": 1}')",
    );
    assert_eq!(
        row(&svc, &t, "select id, to_json(a) from s where id = 12"),
        some(&["12e-0", "[{\"a\":1}]"])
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
        "select id from u where v",
        "select v.variant from u",
        "with recursive r as (select v from u union select v from r) select to_json(v) from r",
    ] {
        assert_eq!(code(&svc, &t, sql), "SNOWMOCK-0001", "{sql}");
    }
    // Snowflake refuses it too (#760).
    assert_eq!(code(&svc, &t, "select id from u where a = 1"), "001038");
    assert_eq!(
        code(&svc, &t, "select v from u union all select s from u"),
        "001790"
    );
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

#[test]
fn values_keep_their_digits_and_have_a_depth() {
    let (svc, t) = session();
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
    // A string as a DEFAULT is read as JSON.
    run(
        &svc,
        &t,
        "create table d (id int, v variant default '{\"k\": 1}', a array default 1::array)",
    );
    run(&svc, &t, "insert into d (id) values (1)");
    assert_eq!(
        row(&svc, &t, "select to_json(v), to_json(a) from d"),
        some(&["{\"k\":1}", "[1]"])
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
    assert_eq!(
        types,
        ["VARIANT", "OBJECT", "VARCHAR(134217728)", "VARIANT"]
    );
    assert!(out.columns.iter().all(|c| c.nullable));
    // Only what can't be NULL isn't.
    let out = run(
        &svc,
        &t,
        "select 1::variant, to_json(1.5::variant), array_construct(1), object_construct('a', 1)",
    );
    let nullable: Vec<bool> = out.columns.iter().map(|c| c.nullable).collect();
    assert_eq!(nullable, [false, false, true, true]);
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
    // A key of the other kind finds nothing, and an index is rounded.
    assert_eq!(
        row(
            &svc,
            &t,
            "select o[0], a['x'], a:x, get(v, 1.5), get(v, true), get(a, 0.4) from p where id = 1"
        ),
        [None, None, None, None, None, Some("10".into())]
    );
    // A number is taken for a VARIANT, in which a path leads nowhere (recorded
    // 2027-01-01, `recorded_bulk/operators.txt`).
    assert_eq!(row(&svc, &t, "select id[0] from p where id = 1"), [None]);
    for (sql, want) in [
        ("select get('x', 0)", "001044"),
        ("select get(a, -1) from p", "001852"),
        ("select get_path(v, '') from p", "100073"),
        ("select get_path(v, 'a..b') from p", "001842"),
    ] {
        assert_eq!(code(&svc, &t, sql), want, "{sql}");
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
    // A string inside is no number; beside a string, a number is its text.
    assert_eq!(ids("select id from c where v:s = 12"), [""; 0]);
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
    // A missing key and NULL compare as NULL, and so does JSON null with a string.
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
        some(&["true", "false", "true"])
    );
    assert_eq!(
        ids("select a.id from c a join c b on a.v:n > b.id and b.id = 1 order by 1"),
        ["1e-0", "2e-0"]
    );
    for nothing in ["v:s = 1", "v:o = 1", "v:o = true", "v:t = 1", "v:n = true"] {
        let sql = format!("select id from c where {nothing}");
        assert_eq!(ids(&sql), [""; 0], "{sql}");
    }
    assert_eq!(
        code(&svc, &t, "select id from c where v:name = current_date"),
        "100071"
    );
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
    assert_eq!(
        code(&svc, &t, "select try_parse_json('1', 'd', 1)"),
        "000939"
    );
    assert_eq!(
        code(&svc, &t, "select array_size(array_construct(), 1)"),
        "000939"
    );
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
    assert_eq!(
        lines(
            &svc,
            &t,
            "select n, array_agg(n) over (order by n), array_agg(n) over (partition by k) from g where k = 'a' and n > 0 order by n"
        ),
        ["1e-0|[1]|[2,1]", "2e-0|[1,2]|[2,1]"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select array_agg(distinct k) within group (order by k), array_unique_agg(iff(n > 1, 'x', 'x')), array_agg(n) within group (order by v) from g"
        ),
        ["[\"a\",\"b\",\"c\"]|[\"x\"]|[3,2,1]"]
    );
    assert_eq!(
        code(
            &svc,
            &t,
            "select array_agg(n) within group (order by n) over (partition by k) from g"
        ),
        "SNOWMOCK-0001"
    );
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
    for (empty, outer) in [
        ("'1'", "-|-|-|-|-"),
        ("'null'", "-|-|-|-|-"),
        ("''", "-|-|-|-|-"),
        ("'[]'", "-||-|-|[]"),
        ("'{}'", "-||-|-|{}"),
    ] {
        let sql = format!("select * from table(flatten(input => parse_json({empty})))");
        assert_eq!(lines(&svc, &t, &sql), [""; 0], "{empty}");
        let sql = format!(
            "select key, path, index, value, this from table(flatten(input => parse_json({empty}), outer => true))"
        );
        assert_eq!(lines(&svc, &t, &sql), [outer], "{empty}");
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
    for (args, want) in [
        ("input => parse_json('[1]'), mode => 'NONSENSE'", "001043"),
        ("input => parse_json('[1]'), nonsense => true", "000937"),
        ("input => parse_json('[1]'), outer => 1", "001007"),
        ("input => parse_json('[1]'), path => 'a..b'", "100073"),
        ("input => 'x'", "001007"),
        ("input => 1", "001007"),
        ("", "000938"),
    ] {
        let sql = format!("select * from table(flatten({args}))");
        assert_eq!(code(&svc, &t, &sql), want, "{sql}");
    }
    // Without names the arguments are in their order; NULL is the default.
    assert_eq!(
        lines(
            &svc,
            &t,
            "select path from table(flatten(parse_json('{\"a\":[1]}'), 'a', null))"
        ),
        ["a[0]"]
    );
}

/// Recorded 2026-12-30 (#1300): `RECURSIVE` gives a row for a scalar where
/// `FLATTEN` starts.
#[test]
fn a_recursive_flatten_of_a_scalar_is_one_row() {
    let (svc, t) = session();
    let select = "select key, path, index, value, this from table(flatten";
    for (args, rows) in [
        ("input => parse_json('5')", vec!["-||-|5|5"]),
        ("input => parse_json('null')", vec!["-||-|null|null"]),
        (
            "input => parse_json('\"abc\"'), mode => 'ARRAY'",
            vec![r#"-||-|"abc"|"abc""#],
        ),
        (
            "input => parse_json('{\"a\":{\"b\":5}}'), path => 'a.b'",
            vec!["b|a.b|-|5|5"],
        ),
        (
            "input => parse_json('{\"a\":[7,8]}'), path => 'a[1]', outer => true",
            vec!["-|a[1]|1e-0|8|8"],
        ),
        ("input => null::variant", vec![]),
    ] {
        let sql = format!("{select}({args}, recursive => true))");
        assert_eq!(lines(&svc, &t, &sql), rows, "{sql}");
    }
    // Each input row has its own.
    assert_eq!(
        lines(
            &svc,
            &t,
            "select value, typeof(value) from (select parse_json(column1) v from values ('1'), ('[2]'), ('\"c\"')), lateral flatten(input => v, recursive => true) order by seq"
        ),
        ["1|INTEGER", "2|INTEGER", "\"c\"|VARCHAR"]
    );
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
            "select a.id, f.value from fl a inner join lateral flatten(input => a.j) f where f.index = 1 order by 1"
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
            "select fl.id, u.tag from fl, table(flatten(input => fl.j)) f cross join tags u where f.index = 1 order by 2"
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
    let bound = svc
        .execute_with_binds(
            &t,
            "select value from fl, table(flatten(input => parse_json(?), path => ?)) f where id = ?",
            &[
                (1, snowmock_service::Bind::new("TEXT", Some("{\"a\":[7]}"))),
                (2, snowmock_service::Bind::new("TEXT", Some("a"))),
                (3, snowmock_service::Bind::new("FIXED", Some("1"))),
            ]
            .into(),
        )
        .unwrap();
    assert_eq!(
        bound.rows.iter().map(|r| cells(r)).collect::<Vec<_>>(),
        [some(&["7"])]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select f.k, val from fl, lateral flatten(input => fl.j) f(s, k, p, i, val, t) where id = 4"
        ),
        ["a|1"]
    );
    assert_eq!(
        lines(
            &svc,
            &t,
            "select value from table(flatten(input => (select j from fl where id = 1))) order by index"
        ),
        ["10", "20"]
    );
    for (sql, want) in [
        (
            "select id from fl, lateral flatten(input => fl.id) f",
            "001007",
        ),
        (
            "select id from fl, lateral flatten(input => fl.j, path => fl.id::varchar) f",
            "001015",
        ),
        (
            "select id from fl, table(flatten(input => fl.j) within group (order by 1)) f",
            "SNOWMOCK-0001",
        ),
        (
            "select id from fl, table(flatten(fl.j) ignore nulls) f",
            "SNOWMOCK-0001",
        ),
        (
            "select * from table(flatten(input => (select array_agg(value) from table(flatten(input => parse_json('[1]'))))))",
            "SNOWMOCK-0001",
        ),
        (
            "select * from table(flatten(input => iff(random() < 0.5, parse_json('[1]'), parse_json('[1,2,3]'))))",
            "SNOWMOCK-0001",
        ),
    ] {
        assert_eq!(code(&svc, &t, sql), want, "{sql}");
    }
}

/// Recorded 2026-12-25.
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
    for (sql, want) in [
        (
            "select 1 from t join lateral flatten(input => t.j) f on true",
            "000002",
        ),
        (
            "select 1 from t left join table(flatten(input => t.j)) f on f.index = 0",
            "000002",
        ),
        (
            "select 1 from t, lateral flatten(input => t.j) f left join u on u.k = f.value",
            "001072",
        ),
        (
            "select 1 from t, lateral flatten(input => t.j) f join u on u.k = f.value cross join u w",
            "001072",
        ),
        (
            "select (select count(*) from table(flatten(input => t.j))) from t",
            "002031",
        ),
        (
            "select 1 from t where exists (select 1 from table(flatten(input => t.j)) f where f.index = 1)",
            "002031",
        ),
    ] {
        assert_eq!(code(&svc, &t, sql), want, "{sql}");
    }
    // LEFT adds nothing without a condition.
    run(&svc, &t, "insert into t select parse_json('[]')");
    assert_eq!(
        lines(
            &svc,
            &t,
            "select f.index from t left join lateral flatten(input => t.j) f order by 1"
        ),
        ["0e-0", "1e-0"]
    );
    run(&svc, &t, "delete from t where array_size(j) = 0");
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

/// A column of a `FLATTEN` that nothing reads isn't built, and one that is read, in
/// whatever place, still is (#1010).
#[test]
fn flatten_builds_the_columns_that_are_read() {
    let (svc, token) = session();
    let one = |sql: &str| row(&svc, &token, sql);
    run(
        &svc,
        &token,
        "create table arr as select array_generate_range(0, 30000) v",
    );
    // Each element had a copy of the whole array beside it, which was too much.
    for sql in [
        "select count(f.value) from arr, lateral flatten(input => arr.v) f",
        "select count(*) from arr, lateral flatten(input => arr.v) f",
        "select count(value) from table(flatten(input => array_generate_range(0, 30000)))",
        "select count(f.path) from arr, lateral flatten(input => arr.v, outer => true) f",
        "select count(f.index) from arr, lateral flatten(input => arr.v, recursive => true) f",
    ] {
        assert_eq!(one(sql), some(&["30000e-0"]), "{sql}");
    }
    run(
        &svc,
        &token,
        "create table small as select parse_json('{\"a\":[1,2]}') v",
    );
    run(
        &svc,
        &token,
        "create view flat as select f.key, f.this from small, lateral flatten(input => small.v) f",
    );
    for (sql, want) in [
        ("select to_json(this) from flat", "{\"a\":[1,2]}"),
        ("select key from flat", "a"),
        (
            "select f.key from small, lateral flatten(input => small.v) f where f.this is not null",
            "a",
        ),
        (
            "select count(*) from small, lateral flatten(input => small.v) f \
             group by to_json(f.this), f.path",
            "1e-0",
        ),
        (
            "select f.seq from small, lateral flatten(input => small.v) f \
             order by to_json(f.value)",
            "1e-0",
        ),
        (
            "select 'y' from small where '7' in \
             (select to_json(this[0]) from table(flatten(input => parse_json('[7]'))))",
            "y",
        ),
        (
            "select to_json(x.t) from (select * from table(flatten(input => parse_json('[7]')))) \
             as x(a, b, c, d, e, t)",
            "[7]",
        ),
    ] {
        assert_eq!(one(sql), some(&[want]), "{sql}");
    }
}

/// `{*}` is `OBJECT_CONSTRUCT(*)` (recorded 2026-12-27).
#[test]
fn braces_around_a_star_make_an_object() {
    let (svc, token) = session();
    let from = "from (select 1 a, null b, 2 c) t";
    for (braced, written) in [
        ("{*}", "object_construct(*)"),
        ("{ t.* }", "object_construct(t.*)"),
        ("{* exclude (a)}", "object_construct(* exclude (a))"),
        ("{* ilike 'c%'}", "object_construct(* ilike 'c%')"),
        ("{'n': {*}}", "{'n': object_construct(*)}"),
    ] {
        let value = |of: &str| row(&svc, &token, &format!("select to_json({of}) {from}"));
        assert_eq!(value(braced), value(written), "{braced}");
    }
    assert_eq!(
        row(
            &svc,
            &token,
            "select to_json({*}), to_json({'*': 1}), to_json({})"
        ),
        ["{}", r#"{"*":1}"#, "{}"].map(|s| Some(s.to_string()))
    );
    // As on Snowflake, keys don't stand beside the star.
    let both = svc.execute(&token, &format!("select {{t.*, 'k': 1}} {from}"));
    assert_eq!(both.unwrap_err().error.code, "001003");
}

/// Columns are named as written, also beside `{*}` or a sampled `TABLE(...)`.
#[test]
fn braces_keep_the_names_of_the_columns() {
    let (svc, token) = session();
    let names = |sql: &str| -> Vec<String> {
        let columns = run(&svc, &token, sql).columns;
        columns.into_iter().map(|c| c.name).collect()
    };
    let from = "from (select 1 a) t";
    assert_eq!(
        names(&format!("select a+1, {{*}}, {{t.*}}, {{'k':a}} {from}")),
        ["A+1", "{*}", "{T.*}", "{'K':A}"]
    );
    let sampled = "(select count(*) from table(split_to_table('a', ' ')) sample (100))";
    assert_eq!(names(&format!("select a+1, {sampled} {from}"))[0], "A+1");
}
