//! Statements over `VARIANT`, `OBJECT` and `ARRAY` values with the answers
//! that Snowflake gave on 2026-12-25 (docs/internals/semi-structured.md).

#![allow(clippy::unwrap_used, clippy::panic, missing_docs)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

/// A service with the table `w`, whose column `j` has one object.
fn session() -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let svc = Service::new(Arc::new(clock));
    let login = || {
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
    svc.execute(&login(), "create database db").unwrap();
    let token = login();
    for sql in [
        "create table w (j variant)",
        r#"insert into w select parse_json('{"name": "Ada", "n": 1.5, "s": "12", "t": true, "z": null, "o": {"b":1,"a":2}, "l": [1,2]}')"#,
    ] {
        svc.execute(&token, sql).unwrap();
    }
    (svc, token)
}

/// The rows of `sql`, `;` between them and `|` between cells (`-`: NULL), with
/// JSON on one line; or the code of its error.
fn answer(svc: &Service, token: &str, sql: &str) -> String {
    let out = match svc.execute(token, sql) {
        Ok(out) => out,
        Err(e) => return e.error.code,
    };
    let cell = |v: &Value| match v {
        Value::Null => "-".to_string(),
        Value::Text(t) => t.replace(['\n', ' '], ""),
        Value::Boolean(b) => if *b { "T" } else { "F" }.to_string(),
        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
        Value::Float(f) => format!("{f}f"),
        other => format!("{other:?}"),
    };
    let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join("|");
    out.rows.iter().map(row).collect::<Vec<_>>().join(";")
}

fn check(statements: &[(&str, &str)]) {
    let (svc, token) = session();
    for (sql, want) in statements {
        assert_eq!(answer(&svc, &token, sql), *want, "{sql}");
    }
}

#[test]
fn a_variant_compares_as_a_variant() {
    check(&[
        (
            "select j:name = 'Ada', j:n > 1, j:n = 1.50, j:s = 12, j:n = '1.5', j:t = true, j:missing = 1, j:z = 1 from w",
            "T|T|T|F|T|T|-|F",
        ),
        (
            "select j:name = 1, j:t = 1, j:n = true, j:s = true, j:o = 1 from w",
            "F|F|F|F|F",
        ),
        (
            r#"select j:o = 'x', j:l = '[1,2]', j:o = '{"a":2,"b":1}' from w"#,
            "F|T|T",
        ),
        (
            "select j:name = j:name, j:n = j:s, j:n < j:s, j:z = j:z, j:o = j:o, j:l = j:l, j:missing = j:missing from w",
            "T|F|T|T|T|T|-",
        ),
        (
            "select parse_json('null') > 1, parse_json('null') < 1, parse_json('null') <> 1, parse_json('null') = 'x', parse_json('null') = null",
            "T|F|T|-|-",
        ),
        (
            r#"select parse_json('"5"') > 1, parse_json('true') > 1, parse_json('true') < 0, parse_json('[1]') > 1, parse_json('5') > 'abc', 1 = parse_json('1')"#,
            "T|F|T|T|F|T",
        ),
        (
            "select parse_json('0.1e0') = 0.1, parse_json('0.30000000000000004e0') = 0.3, parse_json('0.1') = 0.1::float",
            "T|F|T",
        ),
        (
            "select j:n between 1 and 2, j:n in (1, 1.5), j:n in (1, 2), j:name in ('Ada', 'x'), j:name not in ('Ada') from w",
            "T|T|F|T|F",
        ),
        (
            "select parse_json('1') in (parse_json('1'), parse_json('2')), parse_json('1') in ('1'), 1 in (parse_json('1')), parse_json('null') in (1), parse_json('1') in (select 1), 1 in (select parse_json('1'))",
            "T|T|T|F|T|T",
        ),
        (
            "select j:name like 'A%', j:name ilike 'a%', j:name is distinct from 'Ada', j:missing is not distinct from null, j:z is not distinct from null from w",
            "T|T|F|T|F",
        ),
        (
            "select array_construct(1) = array_construct(1), object_construct('a',1) = object_construct('a',1), array_construct(1) = parse_json('[1]'), array_construct(1) < array_construct(2)",
            "T|T|T|T",
        ),
        ("select 1 from w where not j:t", ""),
        ("select 1 from w where j:t and j:n = 1.5", "1"),
    ]);
}

#[test]
fn variants_are_ordered_and_grouped() {
    check(&[
        (
            r#"select to_json(array_agg(value) within group (order by value)) from table(flatten(parse_json('[3, "10", 2, "9", true, false, null, 1.5, {"a":1}, [2], [1,5], {"a":0}, "abc", "Abc", 1e1]')))"#,
            r#"[false,true,1.5,2,3,1.000000000000000e+01,"10","9","Abc","abc",{"a":0},{"a":1},[1,5],[2],null]"#,
        ),
        (
            r#"select value from table(flatten(parse_json('[3, "10", 2, null, "9"]'))) order by value desc"#,
            r#"null;"9";"10";3;2"#,
        ),
        (
            r#"select value, count(*) from table(flatten(parse_json('[1, 1.0, "1", 1e0, true, null, null, {"a":1,"b":2}, {"b":2,"a":1}, [1], [1]]'))) group by value order by 2 desc, to_json(value)"#,
            r#"1|3;[1]|2;null|2;{"a":1,"b":2}|2;"1"|1;true|1"#,
        ),
        // A group shows its first value.
        (
            "select typeof(value), count(*) from table(flatten(parse_json('[1e0,1,1e0]'))) group by value",
            "DOUBLE|3",
        ),
        (
            r#"select count(distinct value) from table(flatten(parse_json('[1, 1, "a", "a", null]')))"#,
            "2",
        ),
        (
            r#"select max(value), min(value) from table(flatten(parse_json('[3, "10", 2, null]')))"#,
            "null|2",
        ),
        ("select max(array_construct(1))", "002016"),
        (
            r#"select a.value from table(flatten(parse_json('[1, "1", "x", null]'))) a join table(flatten(parse_json('[1, "x", null]'))) b on a.value = b.value order by 1"#,
            r#"1;"x";null"#,
        ),
        (
            "select value from table(flatten(parse_json('[1,2]'))) except select value from table(flatten(parse_json('[2]')))",
            "1",
        ),
        (
            "select value from table(flatten(parse_json('[1,2,null]'))) intersect select value from table(flatten(parse_json('[2.0e0,null]'))) order by 1",
            "2;null",
        ),
        (
            "select distinct v from (select value v from table(flatten(parse_json('[1]'))) union all select 5 union all select 1) order by v",
            "1;5",
        ),
        (
            "select value, lag(value) over (order by value), first_value(value) over (order by value desc), max(value) over (), rank() over (order by value) from table(flatten(parse_json('[3,1,2]'))) order by value",
            "1|-|3|3|1;2|1|3|3|2;3|2|3|3|3",
        ),
        (
            "select row_number() over (partition by value order by index), value from table(flatten(parse_json('[1, 1, 2]'))) order by index",
            "1|1;2|1;1|2",
        ),
    ]);
}

#[test]
fn a_variant_is_converted_where_another_type_is_needed() {
    check(&[
        (
            "select j:n + 1, j:s + 1, j:n * j:n, -j:n, j:n || 'x', j:name || '!' from w",
            "2.5f|13f|2.25f|-1.5f|1.5x|Ada!",
        ),
        ("select parse_json('true') + 1", "2f"),
        (r#"select parse_json('"x"') + 1"#, "100071"),
        (
            "select parse_json('null') + 1, parse_json('null') || 'x', upper(parse_json('null')), length(parse_json('null'))",
            "-|-|-|-",
        ),
        (
            "select upper(j:name), length(j:name), substr(j:name, 1, 2), abs(j:n), round(j:n), replace(j:name, 'A', 'b'), trim(j:name), concat(j:name, 'x') from w",
            "ADA|3|Ad|1.5f|2f|bda|Ada|Adax",
        ),
        (
            "select coalesce(j:missing, j:name), nvl(j:missing, 'x'), iff(true, j:name, 'x'), nullif(j:name, 'Ada'), nvl2(j:n, 1, 2), case when true then j:n else 0 end from w",
            r#""Ada"|x|Ada|-|1|1.5"#,
        ),
        (
            r#"select case parse_json('1') when 1 then 'y' else 'n' end, decode(parse_json('"a"'), 'a', 1, 2)"#,
            "y|1",
        ),
        (
            r#"select sum(value), sum(value::int), count(value), avg(value), max(value) from table(flatten(parse_json('[1,2,"3"]')))"#,
            r#"6f|6|3|2f|"3""#,
        ),
        (
            r#"select sum(value) from table(flatten(parse_json('[1,"x"]')))"#,
            "100071",
        ),
    ]);
}

#[test]
fn casts_from_a_variant() {
    check(&[
        (
            "select parse_json('1.5e0')::varchar, parse_json('1e22')::varchar, parse_json('0.30000000000000004e0')::varchar, parse_json('[1.5e0]')::varchar",
            "1.5|1e+22|0.3|[1.500000000000000e+00]",
        ),
        (
            r#"select parse_json('1.5')::int, parse_json('"1.5"')::int, parse_json('" 12 "')::int, parse_json('true')::int, parse_json('true')::float"#,
            "2|2|12|1|1f",
        ),
        ("select 0::variant::boolean", "100071"),
        (r#"select parse_json('"zz"')::date"#, "100071"),
        (r#"select parse_json('""')::int"#, "100071"),
        ("select parse_json('1e40')::int", "100046"),
        (
            "select parse_json('123456789012345678901234567890123456789')::number(38,0)",
            "100046",
        ),
        ("select try_cast(parse_json('1') as int)", "001065"),
        ("select array_construct(1)::int", "001007"),
        (
            r#"select parse_json('"00"')::binary = to_binary('00')"#,
            "T",
        ),
    ]);
}

#[test]
fn values_written_to_semi_structured_columns() {
    check(&[
        (
            "create table vi (id int, v variant, a array)",
            "TableVIsuccessfullycreated.",
        ),
        (
            "insert into vi (id, v) values (1, 1), (2, null), (3, 2.5)",
            "3",
        ),
        (
            "insert into vi (id, v) values (1, null), (2, 'x')",
            "002023",
        ),
        ("insert into vi (id, v) values (4, true), (5, 1)", "2"),
        ("insert into vi (id, v) values (1, 'a'), (2, 1)", "100038"),
        ("insert into vi (id, v) values (6, '1.50'), (7, 1)", "2"),
        (
            "insert into vi (id, v) values (1, parse_json('1'))",
            "002014",
        ),
        ("insert into vi (id, a) values (8, null)", "1"),
        ("insert into vi (id, a) values (1, 1)", "002023"),
        ("insert into vi (id, v) select 1, 'abc'", "002023"),
        ("update vi set v = 'x' where id = 1", "100069"),
        (r#"update vi set v = '{"a": 2}' where id = 1"#, "1|0"),
        ("update vi set a = parse_json('1') where id = 3", "1|0"),
        ("update vi set a = 1 where id = 3", "002023"),
        (
            "select id, v, typeof(v), a from vi order by id",
            r#"1|{"a":2}|OBJECT|-;2|-|-|-;3|2.5|DECIMAL|[1];4|true|BOOLEAN|-;5|true|BOOLEAN|-;6|1.5|DECIMAL|-;7|1|INTEGER|-;8|-|-|-"#,
        ),
        (
            "create table sd (n number(3,1), s varchar(2), b boolean)",
            "TableSDsuccessfullycreated.",
        ),
        ("insert into sd (n) select parse_json('1.25')", "1"),
        ("insert into sd (n) select parse_json('100')", "100046"),
        (r#"insert into sd (s) select parse_json('"abc"')"#, "100078"),
        ("insert into sd (b) select parse_json('1')", "100071"),
        ("insert into sd (s) select array_construct(1)", "002023"),
        ("select n = 1.3 from sd", "T"),
    ]);
}

#[test]
fn messages() {
    let (svc, token) = session();
    for (sql, want) in [
        (
            "insert into w values ('text')",
            "SQL compilation error:\nExpression type does not match column data type, expecting VARIANT but got VARCHAR(4) for column J",
        ),
        (
            "insert into w values (1), ('b')",
            "DML operation to table DB.PUBLIC.W failed on column J with error: Numeric value 'b' is not recognized",
        ),
        (
            "insert into w values (parse_json('1'))",
            "SQL compilation error:\nInvalid expression [PARSE_JSON('1')] in VALUES clause",
        ),
        (
            "insert into w values (1::variant)",
            "SQL compilation error:\nInvalid expression [CAST(1 AS VARIANT)] in VALUES clause",
        ),
        (
            r#"select parse_json('"abc"')::int"#,
            "Failed to cast variant value \"abc\" to FIXED",
        ),
        (
            "select try_cast(parse_json('1') as int)",
            "SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of types VARIANT and NUMBER(38,0)",
        ),
        (
            "select * from table(flatten(input => 'x'))",
            "SQL compilation error:\ninvalid type [VARCHAR(1)] for parameter 'input'",
        ),
        (
            "select * from table(flatten(input => parse_json('[1]'), nonsense => true))",
            "SQL compilation error: error line 1 at position 20\ninvalid argument for function [flatten] unexpected argument [NONSENSE] at position 2,",
        ),
    ] {
        assert_eq!(svc.execute(&token, sql).unwrap_err().error.message, want);
    }
}

#[test]
#[allow(clippy::too_many_lines)] // a list of statements
fn functions_over_arrays() {
    check(&[
        (
            "select array_append(parse_json('1'), 2), array_prepend([1], 0), array_append(null::array, 1), array_append([1], null)",
            "[1,2]|[0,1]|-|[1,undefined]",
        ),
        (
            "select array_cat(array_construct(1), array_construct(2, null)), array_cat(array_construct(1), null)",
            "[1,2,undefined]|-",
        ),
        (
            "select array_cat(parse_json('[1]'), parse_json('1'))",
            "100098",
        ),
        (
            "select array_contains(1::variant, [1,2]), array_contains('x'::variant, [1,2]), array_contains(null::variant, array_construct(1,null)), array_contains(null::variant, [1]), array_contains(1::variant, array_construct('1')), array_contains(1, [1])",
            "T|F|T|-|F|T",
        ),
        ("select array_contains('a', array_construct('a'))", "001044"),
        (
            "select array_position(2::variant, [1,2]), array_position(9::variant, [1]), array_position(null::variant, array_construct(1,null))",
            "1|-|1",
        ),
        (
            "select array_insert([1,2], 5, 9), array_insert([1,2], -5, 9), array_insert([1,2], 2, 9), array_insert([1,2], null, 9), array_insert([1,2], -2, 9)",
            "[1,2,undefined,undefined,undefined,9]|[9,undefined,undefined,undefined,1,2]|[1,2,9]|-|[9,1,2]",
        ),
        (
            "select array_slice([0,1,2,3], 1, 3), array_slice([0,1,2,3], -2, 4), array_slice([0,1,2,3], 1, -1), array_slice([0,1,2], 5, 9), array_slice([0,1], 1, null), array_slice([0,1,2,3], 3, 1), array_slice([0,1,2,3], -10, 2)",
            "[1,2]|[2,3]|[1,2]|[]|-|[]|[0,1]",
        ),
        // Recorded 2026-12-30, over constants and columns: none of these takes a
        // JSON `null`, and ARRAY_COMPACT takes no value that isn't an array. A SQL
        // NULL argument makes the result NULL first.
        ("select array_compact(j:n) from w", "100098"),
        ("select array_compact(j:s) from w", "100098"),
        ("select array_compact(j:o) from w", "100098"),
        ("select array_compact(j:z) from w", "100098"),
        ("select array_compact(j:t) from w", "100098"),
        ("select array_compact(parse_json('null'))", "100098"),
        ("select array_compact(5::variant)", "100098"),
        ("select array_cat(j:z, [1]) from w", "100098"),
        ("select array_cat([1], j:z) from w", "100098"),
        (
            "select array_cat(parse_json('null'), parse_json('null'))",
            "100098",
        ),
        ("select array_to_string(j:z, ',') from w", "100098"),
        ("select array_to_string(parse_json('null'), ',')", "100098"),
        (
            "select array_compact(j:missing), array_compact(null::variant), array_cat(j:z, null), array_cat(null, j:n), array_to_string(j:z, null), array_to_string(j:n, null), array_to_string(j:missing, ','), array_to_string(j:n, parse_json('null')) from w",
            "-|-|-|-|-|-|-|-",
        ),
        (
            "select array_compact(j:l), array_to_string(j:l, ',') from w",
            "[1,2]|1,2",
        ),
        (
            "select array_compact(array_construct(1, null, parse_json('null'), 2)), array_construct_compact(1, null, 2), array_reverse(array_construct(1,null,2)), array_repeat(1, 3)",
            "[1,2]|[1,2]|[2,undefined,1]|[1,1,1]",
        ),
        (
            "select array_distinct(array_construct(1, 1.0, 1e0::float, parse_json('null'), null, parse_json('null'))), array_distinct(array_construct('b','a','b','c','a'))",
            r#"[1,null,undefined]|["b","a","c"]"#,
        ),
        (
            "select array_intersection(array_construct(1,2,2,3), array_construct(2,2,3,4)), array_intersection(array_construct('b','a',null), array_construct(null,'a','b')), array_except(array_construct('b','a',null,'b'), array_construct('b')), arrays_overlap([1,2], [2]), arrays_overlap([1], array_construct('1'))",
            r#"[2,2,3]|["a","b",undefined]|["a",undefined,"b"]|T|F"#,
        ),
        // Recorded 2026-12-30: ARRAY_INTERSECTION has the order, and the values, of
        // the longer array (the second of two of one length), SQL NULLs last.
        (
            "select array_intersection([3,1,1], [3,1,1]), array_intersection([3,1,2,1,3], [1,3,3]), array_intersection([1,2,3], [3,2,1]), array_intersection([1,2,3,0], [3,2,1]), array_intersection([1,2], [9,8,7,2,1]), array_intersection([1,1,1,1,2], [2,3,1])",
            "[3,1,1]|[3,1,3]|[3,2,1]|[1,2,3]|[2,1]|[1,2]",
        ),
        (
            "select array_intersection(array_construct(null,1,2,null,3), array_construct(3,null,2)), array_intersection([parse_json('null'),null,1], [1,null,parse_json('null')]), array_intersection([null], [parse_json('null')]), array_intersection(array_construct(null,null), array_construct(null,1,null))",
            "[2,3,undefined]|[1,null,undefined]|[]|[undefined,undefined]",
        ),
        (
            "select typeof(array_intersection([1.0::float], [1,7])[0]), typeof(array_intersection([1,7], [1.0::float])[0]), typeof(array_intersection([1], [1.0::float])[0])",
            "INTEGER|INTEGER|DOUBLE",
        ),
        (
            "select array_max([]), array_min(array_construct(null)), array_max(array_construct(1,'a')), array_min(array_construct(parse_json('null'), 1)), array_max(array_construct(parse_json('null'), 1))",
            r#"-|-|"a"|1|null"#,
        ),
        (
            "select array_sort(array_construct(3, 1, null, 2)), array_sort(array_construct(3,1,null), false), array_sort(array_construct(3,1,null), true, true), array_sort(array_construct(3, 'a', 1, true))",
            r#"[1,2,3,undefined]|[undefined,3,1]|[undefined,1,3]|[true,1,3,"a"]"#,
        ),
        (
            "select array_flatten([[1],[2,[3]]]), array_flatten(array_construct([1], null)), array_generate_range(0, 5), array_generate_range(5, 0, -2), array_generate_range(0, 5, -1)",
            "[1,2,[3]]|-|[0,1,2,3,4]|[5,3,1]|[]",
        ),
        ("select array_flatten([1])", "100107"),
        ("select array_generate_range(0, 5, 0)", "100050"),
        (
            "select array_remove(array_construct(1,2,1,null), 1), array_remove([1], null), array_remove_at([1,2,3], 1), array_remove_at([1,2,3], -1), array_remove_at([1], 5)",
            "[2,undefined]|-|[1,3]|[1,2]|[1]",
        ),
        (
            r#"select array_to_string(array_construct(1, 'a', null, 1.5, true, parse_json('{"k":1}')), ','), array_to_string([1], null), array_to_string(array_construct(1e1::float), ',')"#,
            r#"1,a,,1.5,true,{"k":1}|-|10"#,
        ),
        // Recorded 2027-01-01. Up to then this was 100071 here.
        ("select array_to_string([[1,2], 3], '-')", "[1,2]-3"),
        // Recorded 2026-12-30: a key twice fails whatever the values, and the
        // keys are read in order, so the first wrong one decides.
        ("select arrays_to_object(['a', 'a'], [1, 2])", "100103"),
        (
            "select arrays_to_object(['a', 'a'], [null, null])",
            "100103",
        ),
        (
            "select arrays_to_object([null, 'a', null, 'a'], [1, 2, 3, 4])",
            "100103",
        ),
        (
            "select arrays_to_object(['a', 'a', 1], [1, 2, 3])",
            "100103",
        ),
        (
            "select arrays_to_object([1, 'a', 'a'], [1, 2, 3])",
            "215002",
        ),
        (
            "select arrays_to_object(['a', 'A'], [1, 2]), arrays_to_object([null, null], [1, 2])",
            r#"{"A":2,"a":1}|{}"#,
        ),
        // Recorded 2026-12-30: ARRAYS_TO_OBJECT takes arrays of one length, which
        // it checks before the keys; a NULL for either array makes NULL.
        ("select arrays_to_object([], [1])", "215001"),
        ("select arrays_to_object(['a'], [])", "215001"),
        ("select arrays_to_object([1, 2], [1])", "215001"),
        ("select arrays_to_object(['a', 'a'], [1])", "215001"),
        ("select arrays_to_object(j:l, [1]) from w", "215001"),
        ("select arrays_to_object(['a'], j:l) from w", "215001"),
        (
            "select arrays_to_object([], []), arrays_to_object(null, [1, 2]), arrays_to_object(['a', 'b'], null), arrays_to_object([], null), arrays_to_object(j:z, [1, 2]), arrays_to_object(['a', 'b'], j:z), arrays_to_object(['a'], j:n), arrays_to_object(['a', 'b'], array_construct(null, null)) from w",
            r#"{}|-|-|-|-|-|{"a":1.5}|{"a":null,"b":null}"#,
        ),
        (
            "select iff(array_size(j:l) = 1, arrays_to_object(j:l, [1]), null) from w",
            "-",
        ),
        // The keys of ARRAYS_TO_OBJECT are strings; a SQL
        // NULL key leaves its value out, and a JSON `null` is no string.
        ("select arrays_to_object([1], [1])", "215002"),
        ("select arrays_to_object([true], [1])", "215002"),
        (
            "select arrays_to_object([parse_json('null')], [1])",
            "215002",
        ),
        ("select arrays_to_object(['a', 1], [1, 2])", "215002"),
        ("select arrays_to_object([['a']], [1])", "215002"),
        ("select arrays_to_object([{'a': 1}], [1])", "215002"),
        (
            "select arrays_to_object(['2026-01-02'::date], [1])",
            "215002",
        ),
        (
            "select arrays_to_object(['2026-01-02'::timestamp_ltz], [1])",
            "215002",
        ),
        ("select arrays_to_object(j:l, [1, 2]) from w", "215002"),
        ("select arrays_to_object(j:n, [1]) from w", "215002"),
        (
            "select arrays_to_object([null], [1]), arrays_to_object([null, 'a'], [1, 2]), arrays_to_object(['a'], [parse_json('null')]), arrays_to_object(j:s, [1]) from w",
            r#"{}|{"a":2}|{"a":null}|{"12":1}"#,
        ),
        (
            "select iff(is_varchar(j:n), arrays_to_object(j:n, [1]), null) from w",
            "-",
        ),
        (
            "select arrays_zip([1,2], array_construct('a')), arrays_to_object(array_construct('a','b'), array_construct(1,null))",
            r#"[{"$1":1,"$2":"a"},{"$1":2,"$2":null}]|{"a":1,"b":null}"#,
        ),
        (
            "select array_size(object_construct()), array_size([1,2])",
            "-|2",
        ),
        ("select array_size('x')", "001044"),
    ]);
}

#[test]
fn functions_over_objects_and_strings() {
    check(&[
        (
            "select object_insert(object_construct('a',1), 'b', 2), object_insert(object_construct('a',1), 'a', 2, true), object_insert(object_construct('a',1), 'b', null), object_insert(object_construct('a',1), 'b', parse_json('null')), object_insert(object_construct('a',1), null, 2), object_insert(object_construct('a',1), 'a', null, true)",
            r#"{"a":1,"b":2}|{"a":2}|{"a":1}|{"a":1,"b":null}|{"a":1}|{}"#,
        ),
        (
            "select object_insert(object_construct('a',1), 'a', 2)",
            "100103",
        ),
        (
            "select object_delete(object_construct('a',1,'b',2), 'a', 'zz'), object_pick(object_construct('a',1,'b',2), 'a', 'zz'), object_pick(object_construct('a',1,'b',2), array_construct('b'))",
            r#"{"b":2}|{"a":1}|{"b":2}"#,
        ),
        (
            "select object_construct_keep_null('a', null, null, 1), object_construct('a', null, 'b', parse_json('null'))",
            r#"{"a":null}|{"b":null}"#,
        ),
        ("select object_construct('a', 1, 'a', 2)", "100103"),
        ("select object_construct('a')", "000909"),
        ("select object_construct(1, 2)", "002270"),
        (
            "select object_construct(*), object_construct_keep_null(*) from (select 1 a, null b, 'x' c)",
            r#"{"A":1,"C":"x"}|{"A":1,"B":null,"C":"x"}"#,
        ),
        (
            "select {'a': 1, 'b': [1, 2]}, [1, 'x', null], [], {}, {'a': {'b': 1}}:a.b, [1, 2][0]",
            r#"{"a":1,"b":[1,2]}|[1,"x",undefined]|[]|{}|1|1"#,
        ),
        (
            "select object_agg(column1, column2) from values ('a', 1), ('b', null), (null, 3)",
            r#"{"a":1}"#,
        ),
        (
            "select object_agg(column1, column2) from values ('a', 1), ('a', 1)",
            "100103",
        ),
        ("select object_keys(parse_json('1'))", "100071"),
        (
            "select split('a,b,,c', ','), split('abc', ''), split('', ','), split(null, ','), split('a||b', '||'), split(123, 2)",
            r#"["a","b","","c"]|["abc"]|[""]|-|["a","b"]|["1","3"]"#,
        ),
        (
            "select strtok_to_array('a.b@c', '.@'), strtok_to_array('a b'), strtok_to_array('', ' '), strtok_to_array('..a..', '.'), strtok('a.b.c', '.', 2)",
            r#"["a","b","c"]|["a","b"]|[]|["a"]|b"#,
        ),
        (
            r#"select get_ignore_case(parse_json('{"a":1,"A":2}'), 'A'), get_ignore_case(parse_json('{"Ab":1}'), 'aB'), json_extract_path_text('{"a":{"b":"c"}}', 'a.b'), json_extract_path_text('{"a":[1,2]}', 'a')"#,
            "2|1|c|[1,2]",
        ),
        (
            "select check_json('{'), check_json('1'), check_json(''), strip_null_value(parse_json('null')), strip_null_value(parse_json('1'))",
            "incompleteobjectvalue,pos2|-|-|-|1",
        ),
        (
            r#"select as_integer(parse_json('1')), as_varchar(parse_json('"q"')), as_varchar(parse_json('1')), as_array(parse_json('[1]')), as_object(parse_json('1')), as_double(parse_json('1.5')), as_boolean(parse_json('1')), as_integer(parse_json('1.5'))"#,
            "1|q|-|[1]|-|1.5f|-|-",
        ),
        (
            "select typeof(1), is_array(1), is_double(parse_json('1'))",
            "INTEGER|F|T",
        ),
        (
            r#"select try_parse_json('{"a":1,"a":2}', 'd'), try_parse_json('{')"#,
            r#"{"a":2}|-"#,
        ),
        ("select parse_json('1', 'x')", "100050"),
    ]);
}

#[test]
fn a_second_plan_keeps_the_constants() {
    check(&[
        // NOT and an aggregate make the engine plan the statement again.
        (
            r"select not j:t, 'a\\b''c\n' = 'a\\b''c' || chr(10), length('\\') from w",
            "F|T|1",
        ),
        (r"select sum(j:n), max('it''s \\') from w", r"1.5f|it's\"),
    ]);
}

#[test]
fn times_from_a_variant_use_the_sessions_zone() {
    check(&[
        (
            "alter session set timezone = 'America/Los_Angeles'",
            "Statementexecutedsuccessfully.",
        ),
        // A number is shown in the session's zone, a string of digits in UTC.
        (
            "create table tm (n variant, s variant, ms variant, m variant, f variant)",
            "TableTMsuccessfullycreated.",
        ),
        (
            "insert into tm select parse_json('1700000000') n, parse_json('\"1700000000\"') s, parse_json('\"1700000000000\"') ms, parse_json('\"-5\"') m, parse_json('\"1700000000.5\"') f",
            "1",
        ),
        (
            "select n::timestamp_ntz::varchar, s::timestamp_ntz::varchar, ms::timestamp_ntz::varchar, m::timestamp_ntz::varchar, s::date::varchar from tm",
            "2023-11-1414:13:20.000|2023-11-1422:13:20.000|2023-11-1422:13:20.000|1969-12-3123:59:55.000|2023-11-14",
        ),
        (
            "select s::timestamp_ltz = '2023-11-14 14:13:20'::timestamp_ltz from tm",
            "T",
        ),
        ("select f::timestamp_ntz from tm", "100071"),
        // Two instants of an hour that the clock repeats.
        (
            "select parse_json('\"1699173000\"')::timestamp_ltz = parse_json('\"1699176600\"')::timestamp_ltz, parse_json('1699173000')::timestamp_ltz = parse_json('1699176600')::timestamp_ltz, parse_json('1699173000')::timestamp_ltz = parse_json('\"1699173000\"')::timestamp_ltz",
            "F|F|T",
        ),
        // Each of these reads the number inside a comparison.
        (
            "select n = '2023-11-14 14:13:20'::timestamp_ntz, n between '2023-11-14 14:13:19'::timestamp_ntz and '2023-11-14 14:13:21'::timestamp_ntz, n in ('2023-11-14 14:13:20'::timestamp_ntz) from tm",
            "T|T|T",
        ),
        (
            "select count(*) from tm where n in (select '2023-11-14 14:13:20'::timestamp_ntz)",
            "1",
        ),
        (
            "select count(*) from tm join (select '2023-11-14 14:13:20'::timestamp_ntz t) u on tm.n = u.t",
            "1",
        ),
    ]);
}

#[test]
fn string_constants_for_a_column() {
    check(&[
        (
            "create table dv (id int, v variant default 'x'::variant, o object default '{\"a\": 1}')",
            "TableDVsuccessfullycreated.",
        ),
        ("insert into dv (id) values (1)", "1"),
        ("select v, o from dv", r#""x"|{"a":1}"#),
        ("update dv set v = '[1]'", "1|0"),
        ("update dv set v = ('[1, 2]')", "1|0"),
        ("select v from dv", "[1,2]"),
        // Only a constant is read as JSON.
        ("update dv set v = id::varchar", "002023"),
        ("update dv set v = '[3]'::varchar", "1|0"),
        ("select v from dv", "[3]"),
        (
            "update dv set v = '[4]' from (select 1 i) q where q.i = dv.id",
            "1|0",
        ),
        ("select v from dv", "[4]"),
        (
            "merge into dv using (select 1 i) q on q.i = dv.id when matched then update set v = '[5]'",
            "1",
        ),
        (
            "merge into dv using (select 2 i) q on q.i = dv.id when not matched then insert (id, v) values (q.i, '[6]')",
            "1",
        ),
        (
            "merge into dv using (select 3 i) q on q.i = dv.id when not matched then insert (id) values (q.i)",
            "1",
        ),
        (
            "select id, v, o from dv order by id",
            r#"1|[5]|{"a":1};2|[6]|{"a":1};3|"x"|{"a":1}"#,
        ),
        // The type counts, also where no row is written.
        ("update dv set v = current_date() where id = 99", "002023"),
        (
            "insert into dv (v) select id::varchar from dv where false",
            "002023",
        ),
        // An OBJECT column stores any JSON of a constant.
        ("update dv set o = '[1]' where id = 1", "1|0"),
        ("update dv set o = parse_json('[1]') where id = 1", "100071"),
        ("update dv set v = s.x from (select '1' x) s", "002023"),
    ]);
}

#[test]
fn a_subquery_with_a_column_of_the_same_name() {
    check(&[
        ("create table na (a int)", "TableNAsuccessfullycreated."),
        ("insert into na values (12), (3)", "2"),
        ("create table nb (a variant)", "TableNBsuccessfullycreated."),
        ("insert into nb select parse_json('12')", "1"),
        ("select a from na where a in (select a from nb)", "12"),
        ("select a from nb where a in (select a from na)", "12"),
        ("select a from nb where a not in (select a from na)", ""),
        ("select a from nb where a in (select a from nb)", "12"),
    ]);
}

#[test]
fn groups_and_windows_count_and_refuse_as_elsewhere() {
    check(&[(
        "select count(distinct value) over () from w, lateral flatten(parse_json('[1, 1e0, null]'))",
        "1;1;1",
    )]);
}

#[test]
fn numbers_at_the_end_of_the_range() {
    check(&[
        (
            "select as_integer(parse_json('123456789012345678901234567890123456789'))",
            "100071",
        ),
        (
            "select array_slice([1, 2], 0, parse_json('170141183460469231731687303715884105727'))",
            "100046",
        ),
        (
            "select array_size(array_repeat(1, 3)), array_repeat('ab', 2)",
            r#"3|["ab","ab"]"#,
        ),
        (
            "select array_repeat(repeat('x', 1000000), 1000)",
            "SNOWMOCK-0001",
        ),
    ]);
}

#[test]
fn a_failed_write_names_the_column() {
    let (svc, token) = session();
    let run = |sql: &str| svc.execute(&token, sql);
    run("create table ux (id int, v variant, o object, b boolean, n number(3,1), s varchar(2))")
        .unwrap();
    run("insert into ux (id) values (1)").unwrap();
    for (sql, column, reason) in [
        (
            "update ux set v = 'x'",
            "V",
            "Error parsing JSON: unknown keyword \"x\", pos 2",
        ),
        (
            "update ux set o = parse_json('[1]')",
            "O",
            "Failed to cast variant value [1] to OBJECT",
        ),
        (
            "insert into ux (o) select parse_json('1')",
            "O",
            "Failed to cast variant value 1 to OBJECT",
        ),
        (
            "update ux set b = parse_json('1')",
            "B",
            "Failed to cast variant value 1 to BOOLEAN",
        ),
        (
            "update ux set n = parse_json('100')",
            "N",
            "Number out of representable range: type FIXED, value 100.0",
        ),
        (
            "update ux set s = parse_json('\"abc\"')",
            "S",
            "String 'abc' is too long and would be truncated",
        ),
    ] {
        let message = run(sql).unwrap_err().error.message;
        assert_eq!(
            message,
            format!(
                "DML operation to table DB.PUBLIC.UX failed on column {column} with error: {reason}"
            ),
            "{sql}"
        );
    }
}

#[test]
fn flattened_columns_beside_a_using_join() {
    check(&[
        (
            "create table ja (value varchar, a int)",
            "TableJAsuccessfullycreated.",
        ),
        (
            "create table jb (value varchar, b int)",
            "TableJBsuccessfullycreated.",
        ),
        ("insert into ja values ('[1,2]', 1)", "1"),
        ("insert into jb values ('[1,2]', 1)", "1"),
        (
            "select f.value from ja join jb using (value), lateral flatten(input => parse_json(value)) f order by f.index",
            "1;2",
        ),
    ]);
}

#[test]
fn the_keyword_default_in_a_values_list_is_the_text_of_the_default() {
    check(&[
        (
            "create table dk (id int, v variant default '{\"a\": 1}', o object default object_construct('k', 1), w variant)",
            "TableDKsuccessfullycreated.",
        ),
        ("insert into dk (id) values (1)", "1"),
        ("insert into dk (id, v) values (2, default)", "002023"),
        ("insert into dk (id, o) values (3, default)", "002014"),
        (
            "insert into dk (id, v) values (4, default), (5, 7)",
            "100038",
        ),
        (
            "insert into dk (id, v, w) values (6, default, default)",
            "002023",
        ),
        ("select id, v, o, w from dk", r#"1|{"a":1}|{"k":1}|-"#),
    ]);
}

#[test]
fn a_default_has_to_be_of_the_columns_kind() {
    let (svc, token) = session();
    for (n, (column, message)) in [
        ("o object default '[1]'", "Not an object: '[1]'"),
        ("a array default '{\"a\":1}'", "Not an array: '{\"a\":1}'"),
        ("a array default 'null'", "Not an array: 'null'"),
        (
            "a array default ''",
            "Error parsing JSON: no JSON document, pos 0",
        ),
        (
            "v variant default 'x y'",
            "Error parsing JSON: unknown keyword \"x\", pos 2",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        svc.execute(&token, &format!("create table bad{n} (id int, {column})"))
            .unwrap();
        for sql in [
            format!("insert into bad{n} (id) values (1)"),
            format!(
                "merge into bad{n} t using (select 1 i) q on q.i = t.id when not matched then insert (id) values (q.i)"
            ),
        ] {
            let error = svc.execute(&token, &sql).unwrap_err().error;
            assert_eq!(error.message, message, "{sql}");
        }
    }
}

#[test]
fn a_string_in_a_variant_is_a_date_as_any_string() {
    check(&[
        (
            r#"select parse_json('"12/25/2026"')::date::varchar, parse_json('"25-Dec-2026"')::date::varchar, parse_json('"20240102"')::date::varchar, parse_json('"2024-01-02 03:04"')::date::varchar"#,
            "2026-12-25|2026-12-25|1970-08-23|2024-01-02",
        ),
        (
            r#"select parse_json('"12/25/2026 01:02:03"')::timestamp_ntz::varchar, parse_json('" 1700000000"')::timestamp_ntz::varchar, parse_json('"1700000000000000"')::timestamp_ntz::varchar, parse_json('"2024-01-02T03:04:05Z"')::timestamp_ntz::varchar"#,
            "2026-12-2501:02:03.000|2023-11-1422:13:20.000|2023-11-1422:13:20.000|2024-01-0203:04:05.000",
        ),
        (
            r#"select parse_json('"1700000000"')::time::varchar, parse_json('"01:02 PM"')::time::varchar"#,
            "22:13:20|13:02:00",
        ),
        (
            r#"select parse_json('"+1700000000"')::timestamp_ntz"#,
            "100071",
        ),
        (r#"select parse_json('"25/12/2026"')::date"#, "100071"),
        (r#"select parse_json('"Dec 25 2026"')::date"#, "100071"),
        (r#"select parse_json('""')::date"#, "100071"),
    ]);
}

#[test]
fn a_string_in_a_variant_as_a_timestamp_tz() {
    let (svc, token) = session();
    // Digits are an instant, at the offset 0.
    for text in ["1700000000", "2024-01-02 03:04:05 +0900"] {
        let sql = format!(r#"select parse_json('"{text}"')::timestamp_tz"#);
        let plain = format!("select '{text}'::timestamp_tz");
        let got = answer(&svc, &token, &sql);
        assert!(!got.starts_with("SNOWMOCK"), "{sql}: {got}");
        assert_eq!(got, answer(&svc, &token, &plain), "{sql}");
    }
    let digits = r#"select parse_json('"1700000000"')::timestamp_tz"#;
    let same = "select '2023-11-14 22:13:20 +0000'::timestamp_tz";
    assert_eq!(answer(&svc, &token, digits), answer(&svc, &token, same));
}

#[test]
fn conversion_functions_take_a_variant_without_a_format() {
    check(&[
        (
            r#"select to_date(parse_json('"12/25/2026"'))::varchar, to_char(parse_json('"x"')), to_varchar(parse_json('1.5')), to_char(parse_json('{"a":1}'))"#,
            r#"2026-12-25|x|1.5|{"a":1}"#,
        ),
        (
            r#"select to_timestamp(parse_json('1700000000'))::varchar, to_timestamp_ntz(parse_json('"1700000000"'))::varchar, to_time(parse_json('"01:02"'))::varchar"#,
            "2023-11-1414:13:20.000|2023-11-1422:13:20.000|01:02:00",
        ),
        (
            r#"select to_date(parse_json('"25.12.2026"'), 'DD.MM.YYYY')"#,
            "000939",
        ),
        ("select to_char(parse_json('1.5'), '999.99')", "000939"),
        (r#"select to_date(parse_json('"zz"'))"#, "100071"),
        (
            "create table bn (b binary(2))",
            "TableBNsuccessfullycreated.",
        ),
        (r#"insert into bn select parse_json('"00FF"')"#, "002023"),
    ]);
}

/// Recorded 2026-12-30 (#1300): a condition keeps the rows that it excludes away
/// from a function that would fail on them.
#[test]
fn a_guard_keeps_rows_from_functions_that_take_arrays_only() {
    let (svc, token) = session();
    for sql in [
        "create table g (i int, v variant)",
        r#"insert into g select column1, parse_json(column2) from values (1,'5'),(2,'"a"'),(3,'true'),(4,'{"a":1}'),(5,'null'),(6,null),(7,'[1,null]')"#,
    ] {
        svc.execute(&token, sql).unwrap();
    }
    for (sql, want) in [
        (
            "select count(iff(is_array(v), array_compact(v), null)) from g",
            "1",
        ),
        (
            "select count(*) from g where is_array(v) and array_size(array_compact(v)) > 0",
            "1",
        ),
        (
            "select count(case when is_array(v) then array_cat(v, [1]) end), count(case when is_array(v) then array_to_string(v, ',') end) from g where i <> 7",
            "0|0",
        ),
        (
            "with c as (select v from g where i = 7) select count(*) from c where array_size(array_compact(v)) > 0",
            "1",
        ),
        ("select count(array_compact(v)) from g where i > 100", "0"),
    ] {
        assert_eq!(answer(&svc, &token, sql), want, "{sql}");
    }
}
