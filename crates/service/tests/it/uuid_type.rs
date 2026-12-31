//! The `UUID` type (#1447, ADR 0019). What isn't marked as snowmock's own was
//! recorded on Snowflake 10.44, 2026-12-30 and 2026-12-31.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

const U: &str = "'0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'::uuid";
const LOWER: &str = "0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f";

struct Session(Service, String);

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
        let svc = Service::new(Arc::new(clock));
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let login = svc.login(&credentials, &RequestedContext::default());
        let this = Self(svc, login.unwrap().session_token);
        this.shown("create database d");
        this.shown("use schema d.public");
        this
    }

    /// The rows, `|` between the cells and `/` between rows, or the error.
    fn shown(&self, sql: &str) -> String {
        let out = match self.0.execute(&self.1, &sql.replace("$U", U)) {
            Ok(out) => out,
            Err(e) => return format!("{} {} {}", e.error.code, e.error.sqlstate, e.error.message),
        };
        let cell = |v: &Value| match v {
            Value::Null => "NULL".to_string(),
            Value::Text(t) => t.clone(),
            Value::Boolean(b) => b.to_string(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let row = |r: &Vec<Value>| r.iter().map(cell).collect::<Vec<_>>().join("|");
        out.rows.iter().map(row).collect::<Vec<_>>().join("/")
    }

    fn all(&self, cases: &[(&str, &str)]) {
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(sql, expected)| {
                let got = self.shown(sql);
                (got != *expected)
                    .then(|| format!("{sql}\n  got      {got}\n  expected {expected}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}

fn invalid(text: &str) -> String {
    format!(
        "260024 22018 UUID '{text}' is invalid, expected format is \
         xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx (8-4-4-4-12 hexadecimal digits with hyphens)"
    )
}

/// A text function, `||` and `LIKE` take a `UUID` as the text of it, with the type and
/// length of `x::VARCHAR` (recorded 2026-12-31, #1447).
#[test]
fn text_functions_take_a_uuid_as_its_text() {
    let s = Session::new();
    s.all(&[
        ("create table w (id uuid)", "Table W successfully created."),
        ("insert into w values ($U), (null)", "2"),
    ]);
    let forms = [
        "upper(@)",
        "lower(@)",
        "length(@)",
        "len(@)",
        "@ || 'x'",
        "'x' || @",
        "@ || @",
        "@ || 'x' || @",
        "@ || 1",
        "concat(@, 'x', @)",
        "concat_ws('-', @, @)",
        "substr(@, 1, 8)",
        "substring(@, 3)",
        "trim(@)",
        "trim(@, '0')",
        "left(@, 4)",
        "right(@, 4)",
        "replace(@, '-', '')",
        "split_part(@, '-', 1)",
        "ltrim(@, '0')",
        "rtrim(@, 'f')",
        "lpad(@, 40, '*')",
        "rpad(@, 40, '*')",
        "position('7b', @)",
        "charindex('7b', @)",
        "position(@, @)",
        "contains(@, '7b')",
        "contains('x', @)",
        "startswith(@, '019')",
        "endswith(@, 'e6f')",
        "reverse(@)",
        "repeat(@, 2)",
        "initcap(@)",
        "translate(@, '-', '_')",
        "insert(@, 1, 2, 'zz')",
        "split(@, '-')",
        "md5(@)",
        "md5_hex(@)",
        "md5_binary(@)",
        "sha1(@)",
        "sha2(@)",
        "hex_encode(@)",
        "base64_encode(@)",
        "regexp_like(@, '019.*')",
        "regexp_substr(@, '[0-9a-f]+')",
        "regexp_replace(@, '-', '')",
        "regexp_count(@, '-')",
        "regexp_instr(@, '-')",
        "octet_length(@)",
        "bit_length(@)",
        "ascii(@)",
        "strtok(@, '-')",
        "strtok_to_array(@, '-')",
        "soundex(@)",
        "editdistance(@, 'x')",
        "@ like '019%'",
        "@ ilike '019%'",
        "@ not like '019%'",
        "@ rlike '.*-.*'",
        "'0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f' like @",
        "@ like @",
        "@ like any ('019%', 'x')",
        "@ like all ('019%')",
    ];
    for form in forms {
        let of = |value: &str| {
            let sql = format!(
                "select x, system$typeof(x) from (select {} x from w) order by 1",
                form.replace('@', value)
            );
            s.shown(&sql)
        };
        let want = of("id::varchar");
        assert_eq!(of("id"), want, "{form}");
    }
    s.all(&[
        (
            "select upper(id) from w where id is not null",
            &LOWER.to_uppercase(),
        ),
        ("select length(uuidv7())", "36"),
        // Beside a `VARIANT` too.
        ("select id like to_variant('019%'), to_variant('019%') like id from w where id is not null", "true|false"),
        ("select id || to_variant('a') from w where id is not null", &format!("{LOWER}a")),
        ("select concat(id, to_variant('x')), contains(id, to_variant('7b')) from w where id is not null", &format!("{LOWER}x|true")),
    ]);
}

/// The aggregates that only take a `UUID` as a value, and the functions that rank by one
/// (recorded 2026-12-31, #1447).
#[test]
fn a_uuid_is_aggregated_and_ranked() {
    let s = Session::new();
    let a = "a0000000-0000-0000-0000-000000000000";
    let f = "0f000000-0000-0000-0000-000000000000";
    s.all(&[
        ("create table u (g int, id uuid, k int)", "Table U successfully created."),
        (
            &format!("insert into u values (1, '{LOWER}', 2), (1, '{a}', 1), (1, null, 3), (2, null, 1), (3, '{f}', 1), (3, '{f}', 2)"),
            "6",
        ),
        (
            "select any_value(id), system$typeof(any_value(id)) from u where g = 3",
            &format!("{f}|UUID[SB16]"),
        ),
        (
            "select approx_count_distinct(id), hll(id) from u group by g order by g",
            "2|2/0|0/1|1",
        ),
        (
            "select min_by(id, k), max_by(id, k) from u group by g order by g",
            &format!("{a}|NULL/NULL|NULL/{f}|{f}"),
        ),
        (
            "select min_by(k, id), max_by(k, id) from u group by g order by g",
            "2|1/NULL|NULL/1|1",
        ),
        (
            "select rank() over (order by id), dense_rank() over (order by id), \
             row_number() over (order by id, g, k), ntile(2) over (order by id, g, k) \
             from u order by g, k",
            "4|3|4|2/1|1|1|1/5|4|5|2/5|4|6|2/2|2|2|1/2|2|3|1",
        ),
        (
            "select rank() over (order by id desc), rank() over (order by id nulls first) \
             from u order by g, k",
            "3|6/6|3/1|1/1|1/4|4/4|4",
        ),
        (
            "select percent_rank() over (order by id)::varchar, \
             round(cume_dist() over (order by id), 4)::varchar from u order by g, k limit 2",
            "0.6|0.6667/0|0.1667",
        ),
        (
            "select any_value(id) over (partition by g) from u where g = 3",
            &format!("{f}/{f}"),
        ),
    ]);
}

/// A conditional of a `UUID` and text is a `UUID`, and reads the text as one (recorded 2026-12-31, #1447).
#[test]
fn a_uuid_beside_text_in_a_conditional() {
    let s = Session::new();
    let upper = LOWER.to_uppercase();
    let f = "ffffffff-ffff-ffff-ffff-ffffffffffff";
    let a = "a0000000-0000-0000-0000-000000000000";
    s.all(&[
        (
            "create table c (n int, id uuid, s varchar)",
            "Table C successfully created.",
        ),
        (
            &format!(
                "insert into c values (1, '{LOWER}', '{upper}'), (2, null, '{f}'), (3, '{a}', null)"
            ),
            "3",
        ),
    ]);
    // By the rows 1, 2 and 3.
    for (of, want) in [
        ("iff(n > 1, id, s)", [LOWER, "NULL", a]),
        (
            "case when n = 1 then s when n = 2 then id else s end",
            [LOWER, "NULL", "NULL"],
        ),
        ("decode(n, 1, id, 2, s, id)", [LOWER, f, a]),
        ("coalesce(id, s)", [LOWER, f, a]),
        ("coalesce(s, id)", [LOWER, f, a]),
        ("nvl(id, s)", [LOWER, f, a]),
        ("ifnull(s, id)", [LOWER, f, a]),
        ("nvl2(n, id, s)", [LOWER, "NULL", a]),
        ("greatest(id, s)", [LOWER, "NULL", "NULL"]),
        ("least(s, id)", [LOWER, "NULL", "NULL"]),
        ("greatest_ignore_nulls(id, s)", [LOWER, f, a]),
        ("nullif(id, s)", ["NULL", "NULL", a]),
        (
            "iff(n = 1, id, 'FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF')",
            [LOWER, f, f],
        ),
    ] {
        let sql = format!("select {of}, system$typeof({of}) from c order by n");
        let want = want.map(|v| format!("{v}|UUID[SB16]")).join("/");
        assert_eq!(s.shown(&sql), want, "{of}");
    }
    let bad = invalid("abc");
    s.all(&[
        ("select coalesce(id, 'abc') from c where n = 2", &bad),
        (
            "create view w as select coalesce(s, id) x from c",
            "View W successfully created.",
        ),
        ("select distinct system$typeof(x) from w", "UUID[SB16]"),
    ]);
}

#[test]
fn casts_from_and_to_text() {
    let s = Session::new();
    let bad = invalid("abc");
    s.all(&[
        ("select $U", LOWER),
        ("select uuid '0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'", LOWER),
        ("select cast('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F' as uuid)", LOWER),
        ("select 'abc'::uuid", &bad),
        ("select uuid 'abc'", &bad),
        ("select c::uuid from (select column1 c from values ('abc'))", &bad),
        ("select ''::uuid", "NULL"),
        ("select c::uuid from (select column1 c from values (''))", "NULL"),
        ("select null::uuid", "NULL"),
        ("select null::varchar::uuid", "NULL"),
        ("select try_cast('abc' as uuid)", "NULL"),
        ("select try_cast('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F' as uuid)", LOWER),
        ("select try_cast('{0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f}' as uuid)", "NULL"),
        ("select try_cast('0190f3c27b1e7a3c8f2d1a2b3c4d5e6f' as uuid)", "NULL"),
        ("select try_cast(' 0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f' as uuid)", "NULL"),
        ("select $U::uuid", LOWER),
        ("select $U::varchar", LOWER),
        ("select $U::varchar(36), system$typeof($U::varchar(36))", &format!("{LOWER}|VARCHAR(36)[LOB]")),
        ("select system$typeof($U::varchar)", "VARCHAR(134217728)[LOB]"),
        ("select system$typeof(to_varchar($U))", "VARCHAR(134217728)[LOB]"),
        ("select system$typeof($U::varchar || 'a')", "VARCHAR(134217728)[LOB]"),
        ("select try_cast(null as uuid)", "NULL"),
        ("select try_cast($U as uuid)", LOWER),
        (
            "select try_cast($U as varchar)",
            "001065 22023 SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of types UUID and VARCHAR(134217728)",
        ),
        ("select listagg($U)", LOWER),
        ("select to_char($U)", LOWER),
        ("select system$typeof($U)", "UUID[SB16]"),
        ("select system$typeof(''::uuid)", "UUID[SB16]"),
        ("select system$typeof(uuid_string())", "VARCHAR(36)[LOB]"),
        (
            "select 1::uuid",
            "001007 22023 SQL compilation error:\ninvalid type [CAST(1 AS UUID)] for parameter 'TO_UUID'",
        ),
        (
            "select try_cast(1 as uuid)",
            "001007 22023 SQL compilation error:\ninvalid type [TRY_CAST(1)] for parameter 'TO_UUID'",
        ),
    ]);
    for (ty, function) in [
        ("int", "TO_NUMBER"),
        ("boolean", "TO_BOOLEAN"),
        ("date", "TO_DATE"),
        ("binary", "TO_BINARY"),
    ] {
        let got = s.shown(&format!("select $U::{ty}"));
        assert!(got.starts_with("001007 22023"), "{ty}: {got}");
        assert!(
            got.ends_with(&format!("for parameter '{function}'")),
            "{ty}: {got}"
        );
    }
}

#[test]
fn a_column_keeps_its_values() {
    let s = Session::new();
    let bad = |text| {
        let error = invalid(text);
        error.replacen(
            "UUID '",
            "DML operation to table D.PUBLIC.T failed on column ID with error: UUID '",
            1,
        )
    };
    s.shown("create table t (id uuid, n int, nn uuid not null default '00000000-0000-0000-0000-000000000001')");
    s.all(&[
        ("insert into t (id, n) values ('F0000000-0000-0000-0000-000000000000', 1), (null, 2)", "2"),
        ("insert into t (id, n) select $U, 3", "1"),
        ("insert into t (id, n) select 'A0000000-0000-0000-0000-000000000000', 4", "1"),
        ("insert into t (id) values ('abc')", &bad("abc")),
        ("insert into t (id) values ('')", &bad("")),
        ("insert into t (id) select 'abc'", &bad("abc")),
        // Snowflake says NUMBER(1,0), as for a column of any type.
        (
            "insert into t (id) values (1)",
            "002023 22000 SQL compilation error:\nExpression type does not match column data type, expecting UUID but got NUMBER(38,0) for column ID",
        ),
        (
            "insert into t (n) select $U",
            "002023 22000 SQL compilation error:\nExpression type does not match column data type, expecting NUMBER(38,0) but got UUID for column N",
        ),
        (
            "select id, n from t order by id",
            &format!("{LOWER}|3/a0000000-0000-0000-0000-000000000000|4/f0000000-0000-0000-0000-000000000000|1/NULL|2"),
        ),
        ("select distinct nn from t", "00000000-0000-0000-0000-000000000001"),
        ("select n from t where id = '0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'", "3"),
        ("select n from t where id is null", "2"),
        ("update t set id = '0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F' where n = 4", "1|0"),
        ("select count(*), count(id), count(distinct id) from t", "4|3|2"),
        ("select id, count(*) from t group by id order by id", &format!("{LOWER}|2/f0000000-0000-0000-0000-000000000000|1/NULL|1")),
        ("select count(*) from t a join t b on a.id = b.id", "5"),
        ("delete from t where id > $U", "1"),
        ("create table c as select id from t where n = 3", "Table C successfully created."),
        ("select system$typeof(id), id from c", &format!("UUID[SB16]|{LOWER}")),
        ("create table l like t", "Table L successfully created."),
        ("create table k clone t", "Table K successfully created."),
        ("select count(id) from k", "2"),
        ("select get_ddl('table', 'd.public.l')", "create or replace TABLE L (\n\tID UUID,\n\tN NUMBER(38,0),\n\tNN UUID NOT NULL DEFAULT '00000000-0000-0000-0000-000000000001'\n);"),
        ("select data_type, character_maximum_length, numeric_precision from information_schema.columns where table_name = 'C'", "UUID|NULL|NULL"),
    ]);
    let out = s.0.execute(&s.1, "select id, nn from t").unwrap();
    assert!(out.columns.iter().all(|c| c.ty == SfType::Uuid));
    assert!(s.shown("describe table t").starts_with("ID|UUID|COLUMN|Y|"));
    assert!(
        s.shown("show columns in table t")
            .contains(r#"{"type":"UUID","nullable":true}"#)
    );
}

#[test]
fn text_beside_a_uuid_is_read_as_one() {
    let s = Session::new();
    let bad = invalid("abc");
    let number = "001038 22023 SQL compilation error:\nCan not convert parameter '1' of type [NUMBER(1,0)] into expected type [UUID]";
    s.all(&[
        ("select $U = '0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'", "true"),
        ("select '0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f' = $U", "true"),
        ("select $U < 'F190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'", "true"),
        ("select $U in ('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F')", "true"),
        ("select $U between '00000000-0000-0000-0000-000000000000' and 'F0000000-0000-0000-0000-000000000000'", "true"),
        ("select c = d from (select $U c, column1 d from values ('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'))", "true"),
        ("select $U = uuid_string()", "false"),
        ("select $U = null", "NULL"),
        ("select $U = ''", "NULL"),
        ("select $U = 'abc'", &bad),
        ("select $U in ('abc')", &bad),
        ("select $U between 'abc' and 'b'", &bad),
        ("select $U = 1", number),
        ("select nullif($U, $U)", "NULL"),
        ("select coalesce(null, $U)", LOWER),
        ("select case when true then null else $U end", "NULL"),
    ]);
}

#[test]
fn what_is_not_checked_is_refused() {
    let s = Session::new();
    s.shown("create table t (id uuid, s varchar)");
    s.shown("insert into t select $U, 'a'");
    s.all(&[
        (
            "select min(id) from t",
            "002016 22000 SQL compilation error:\nFunction MIN does not support UUID argument type",
        ),
        (
            "select max(id) from t",
            "002016 22000 SQL compilation error:\nFunction MAX does not support UUID argument type",
        ),
    ]);
    // Snowflake takes most of these, so the error is snowmock's own.
    for sql in [
        "select hash(id) from t",
        "select hash(uuidv7())",
        "select rank() over (order by id range between current row and unbounded following) from t",
        "select iff(true, id, 5) from t",
        "select id from t union all select s from t",
        "select nullif(s, id) from t",
        "select rank() over (order by id range between current row and unbounded following) from t",
        "select iff(true, id, 5) from t",
        "select id from t union all select s from t",
        "select nullif(s, id) from t",
        "select hash(to_uuid('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'))",
        "select hash(id::variant) from t",
        "select hash_agg(id::variant) from t",
        "select hash([id]) from t",
        "select hash(object_construct('a', [id])) from t",
        "select iff(true, id, id::variant) from t",
        "select coalesce(id::variant, id) from t",
        "select id = [1] from t",
        "select id from t union all select to_variant(1)",
        "select to_variant(1) union select id from t",
        "select id from t except select to_variant(1)",
        "select greatest(id, id::variant) from t",
        "select nvl(id, id::variant) from t",
        "select hash_agg(id) from t",
        "select id + 1 from t",
        "select -id from t",
        "select $U::varchar(10)",
        "select $U::char(5)",
        "select object_agg(id, 1) from t",
    ] {
        let got = s.shown(sql);
        assert!(got.starts_with("SNOWMOCK-0001"), "{sql}: {got}");
    }
    for (sql, code) in [
        ("select to_binary(id) from t", "001007 22023"),
        ("select try_cast(id as binary) from t", "001007 22023"),
        (
            "select id::varchar(10) from t",
            "100078 22000 String '0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f' is too long",
        ),
        (
            "select a.s from t a asof join t b match_condition (a.id >= b.id)",
            "010003 42601",
        ),
    ] {
        let got = s.shown(sql);
        assert!(got.starts_with(code), "{sql}: {got}");
    }
}

#[test]
fn functions_views_and_blocks_take_one() {
    let s = Session::new();
    let bad = invalid("abc");
    for sql in [
        "create function h(x uuid) returns uuid as 'x'",
        "create function o(x uuid) returns varchar as '''uuid'''",
        "create function o(x varchar) returns varchar as '''varchar'''",
        "create function v1(x varchar) returns varchar as 'x'",
        "create function v3(x binary) returns varchar as '''b'''",
        "create function v6(x uuid) returns varchar as '''u'''",
        "create function v6(x date) returns varchar as '''d'''",
        "create view vv as select $U c",
        "create procedure p(x uuid) returns uuid language sql as 'begin return x; end'",
    ] {
        let got = s.shown(sql);
        assert!(got.ends_with("successfully created."), "{sql}: {got}");
    }
    s.all(&[
        ("select h('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F')", LOWER),
        ("select h($U), system$typeof(h($U))", &format!("{LOWER}|UUID[SB16]")),
        ("select h(null)", "NULL"),
        ("select h('abc')", &bad),
        ("select o($U), o('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F')", "uuid|varchar"),
        ("select v1($U)", LOWER),
        ("select v6('2020-01-01')", "u"),
        ("select c, system$typeof(c) from vv", &format!("{LOWER}|UUID[SB16]")),
        ("call p('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F')", LOWER),
        (
            "execute immediate 'declare u uuid := ''0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F''; begin return u; end'",
            LOWER,
        ),
        ("set v = $U", "Statement executed successfully."),
        ("select $v, system$typeof($v)", &format!("{LOWER}|UUID[SB16]")),
        ("select $v = '0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'", "true"),
    ]);
    // Beside a parameter of another type, which text and NULL go to.
    for (ty, text, null) in [
        ("boolean", "other", "other"),
        ("float", "uuid", "other"),
        ("int", "uuid", "other"),
        ("timestamp_ntz", "uuid", "other"),
        ("time", "uuid", "other"),
        ("varchar", "other", "other"),
        ("variant", "uuid", "uuid"),
    ] {
        s.shown("create or replace function w(x uuid) returns varchar as '''uuid'''");
        s.shown(&format!(
            "create function w(x {ty}) returns varchar as '''other'''"
        ));
        assert_eq!(s.shown("select w('1')"), text, "{ty}");
        assert_eq!(s.shown("select w(null)"), null, "{ty}");
        s.shown(&format!("drop function w({ty})"));
    }
    for call in ["v3($U)", "h(1)"] {
        let got = s.shown(&format!("select {call}"));
        assert!(got.starts_with("001044 42P13"), "{call}: {got}");
    }
}

/// A value that leaves the engine and comes back keeps its type.
#[test]
fn a_value_that_comes_back_is_still_one() {
    let s = Session::new();
    s.shown("create table t (id uuid, n int)");
    s.shown("insert into t select $U, 1 union all select null, 2");
    s.all(&[
        ("select id from t order by n", &format!("{LOWER}/NULL")),
        (
            "select id, system$typeof(id), id = $U from table(result_scan(last_query_id())) order by id",
            &format!("{LOWER}|UUID[SB16]|true/NULL|UUID[SB16]|NULL"),
        ),
        (
            "execute immediate 'declare r boolean; c cursor for select id from t where n = 1; \
             begin for x in c do let u uuid := x.id; \
             r := (select :u = upper(id::varchar) from t where n = 1); end for; return r; end'",
            "true",
        ),
        (
            "execute immediate 'begin let u uuid := ''0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F''; \
             insert into t values (:u, 3); return (select system$typeof(:u)); end'",
            "UUID[SB16]",
        ),
        ("select count(*) from t where id = '0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'", "2"),
        ("set v = (select id from t where n = 1)", "Statement executed successfully."),
        ("select n from t where id = $v order by n", "1/3"),
        ("with c as (select id from t) select count(*) from c a join c b using (id)", "4"),
        ("select count(*) from t where id in (select id from t)", "2"),
        ("select count(*) from t where id in (select upper(id::varchar) from t where id is not null)", "2"),
        ("select count(*) from t where upper(id::varchar) in (select id from t)", "2"),
        ("select count(*) from t where id in (select 'abc')", &invalid("abc")),
        ("merge into t using (select $U id) s on t.id = s.id when matched then update set n = 9", "2"),
        ("select n from t where id = (select max(id::varchar) from t where n = 9)", "9/9"),
        ("insert into t values ($U, 5), ('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F', 6), (null, 7)", "3"),
        ("select id from t where n in (5, 6, 7) order by n", &format!("{LOWER}/{LOWER}/NULL")),
    ]);
    assert!(s.shown("show variables").contains("uuid"));
    for sql in [
        "select count(*) from t where id in (select 1)",
        "select count(*) from t where id = any (select id from t)",
        "insert into t values ($U, 1), (1, 2)",
        "select * from values ($U), ('a')",
    ] {
        let got = s.shown(sql);
        let refused = ["SNOWMOCK-0001", "0", "260024 22018"]
            .iter()
            .any(|c| got.starts_with(c));
        assert!(refused && got.contains(' '), "{sql}: {got}");
    }
}

#[test]
fn a_column_of_text_and_a_file_take_one() {
    let s = Session::new();
    let failed = |column: &str, text: &str| {
        let to = format!(
            "DML operation to table D.PUBLIC.V failed on column {column} with error: UUID '"
        );
        invalid(text).replacen("UUID '", &to, 1)
    };
    let long = format!(
        "100078 22000 DML operation to table D.PUBLIC.V failed on column T with error: String '{LOWER}' is too long and would be truncated"
    );
    s.shown("create table t (id uuid, n int)");
    s.shown("insert into t select $U, 1 union all select null, 2");
    s.shown("create table v (s varchar, t varchar(10))");
    s.shown("create stage st");
    s.all(&[
        ("insert into v (s) values ($U)", "1"),
        ("insert into v (s) values (null), ($U)", "2"),
        ("insert into v (s) select id from t where n = 1", "1"),
        ("update v set s = $U", "4|0"),
        ("select distinct s from v", LOWER),
        ("insert into v (t) values ($U)", &long),
        ("insert into v (t) select id from t where n = 1", &long),
        ("create table w (s varchar) as select id from t", "Table W successfully created."),
        ("select s, system$typeof(s) from w order by s", &format!("{LOWER}|VARCHAR(16777216)[LOB]/NULL|VARCHAR(16777216)[LOB]")),
        ("copy into @st/q/d.csv from t file_format = (type = csv field_optionally_enclosed_by = '\"' compression = none) single = true", "2|45|45"),
        ("create file format line type = csv field_delimiter = '~'", "File format LINE successfully created."),
        // Not in quotes.
        ("select $1 from @st/q (file_format => 'line') where $1 like '0190%'", &format!("{LOWER},1")),
        ("select $1, $2 from @st/q order by 2", &format!("{LOWER}|1/NULL|2")),
        ("select count(*) from t", "2"),
    ]);
    // Text beside a `UUID` is one, whatever the column.
    for text in ["x", ""] {
        let sql = format!("insert into v (s) values ($U), ('{text}')");
        assert!(
            s.shown(&sql)
                .ends_with(&invalid(text)["260024 22018 ".len()..]),
            "{}",
            s.shown(&sql)
        );
        assert_eq!(s.shown(&sql).get(..12), failed("S", text).get(..12));
    }
    assert_eq!(s.shown("select count(*) from v"), "4");
    s.shown("create table l (id uuid, n int)");
    assert!(
        s.shown("copy into l from @st/q file_format = (type = csv)")
            .contains("LOADED")
    );
    s.all(&[(
        "select id, n from l order by n",
        &format!("{LOWER}|1/NULL|2"),
    )]);
}

/// In a `VARIANT` a `UUID` keeps its type, and isn't the same text.
#[test]
fn a_variant_holds_one() {
    let s = Session::new();
    let cast =
        |text: &str, to: &str| format!("100071 22000 Failed to cast variant value {text} to {to}");
    let quoted = format!("\"{LOWER}\"");
    let into = |text: &str| {
        cast(text, "UUID").replacen(
            "Failed",
            "DML operation to table D.PUBLIC.X failed on column ID with error: Failed",
            1,
        )
    };
    s.shown("create table x (id uuid, v variant, o object, a array, n int)");
    s.all(&[
        ("insert into x select u, u::variant, object_construct('k', u), array_construct(u, 1), 1 from (select $U u)", "1"),
        ("insert into x (v, n) select to_variant('0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f'), 2 union all select to_variant('abc'), 3 union all select parse_json('null'), 4 union all select to_variant(''), 6 union all select to_variant(1), 7", "5"),
        ("insert into x (v, n) values ($U, 8)", "1"),
        ("insert into x (v, n) select id, 9 from x where n = 1", "1"),
        ("insert into x (id, n) select v, 10 from x where n = 1", "1"),
        ("insert into x (id, n) select v, 11 from x where n = 2", "1"),
        ("insert into x (id, n) select v, 13 from x where n = 4", "1"),
        ("insert into x (id) select v from x where n = 3", &into("\"abc\"")),
        ("insert into x (id) select v from x where n = 6", &into("\"\"")),
        ("insert into x (id) select v from x where n = 7", &into("1")),
        ("select n from x where id = $U order by n", "1/10/11"),
        ("select n from x where typeof(v) = 'UUID' order by n", "1/8/9"),
        ("select v::uuid from x where n = 2", LOWER),
        ("select v::uuid from x where n = 4", "NULL"),
        ("select v::uuid from x where n = 3", &cast("\"abc\"", "UUID")),
        ("select v::uuid from x where n = 6", &cast("\"\"", "UUID")),
        ("select v::uuid from x where n = 7", &cast("1", "UUID")),
        ("select system$typeof(v::uuid) from x where n = 1", "UUID[SB16]"),
        ("select try_cast(v as uuid) from x", "001065 22023 SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of types VARIANT and UUID"),
        ("select id = v from x where n = 1", "true"),
        ("select id in (v), equal_null(id, v), equal_null(id, to_variant(1)) from x where n = 1", "true|true|false"),
        ("select a.id = b.v from x a, x b where a.n = 1 and b.n in (2, 3, 4, 7)", "false/false/false/false"),
        ("select v = '0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f', v = '0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F', v < 'f', v like '0190%' from x where n = 1", "true|false|true|true"),
        ("select upper(v), length(v), v || 'x' from x where n = 1", &format!("{}|36|{LOWER}x", LOWER.to_uppercase())),
        ("select o:k::uuid, typeof(o:k), typeof(a[0]), o:k = id from x where n = 1", &format!("{LOWER}|UUID|UUID|true")),
        ("select is_varchar(v), is_binary(v), is_object(v), as_varchar(v) from x where n = 1", "false|false|false|NULL"),
        ("select to_json(id), to_json(o), v::varchar, o::varchar from x where n = 1", &format!("{quoted}|{{\"k\":{quoted}}}|{LOWER}|{{\"k\":{quoted}}}")),
        ("select typeof(parse_json(to_json(v))) from x where n = 1", "VARCHAR"),
        ("select count(distinct v) from x where n in (1, 2, 8, 9)", "2"),
        ("select n from x where n in (1, 2, 4, 7) order by v, n", "7/2/4/1"),
        ("select typeof(max(v)), typeof(min(v)) from x where n in (1, 4)", "UUID|NULL_VALUE"),
        ("select array_contains(id, a), array_contains(v, a), array_contains(to_variant('0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f'), a) from x where n = 1", "true|true|false"),
        ("select typeof(array_append([1], id)[1]), typeof(array_prepend([1], id)[0]), typeof(array_insert([1], 0, id)[0]) from x where n = 1", "UUID|UUID|UUID"),
        ("select array_position(id, a), array_to_string(array_remove(a, id), ','), typeof(object_construct_keep_null('a', id):a), typeof(id) from x where n = 1", "0|1|UUID|UUID"),
        ("select array_position(v, a), array_to_string(a, ',') from x where n = 1", &format!("0|{LOWER},1")),
        ("select typeof(array_agg(id)[0]), typeof(array_unique_agg(id)[0]), typeof(object_agg('k', id):k) from x where n = 1", "UUID|UUID|UUID"),
        ("select typeof(f.value) from x, lateral flatten(a) f where n = 1 and f.index = 0", "UUID"),
        ("select v::int from x where n = 1", &cast(&quoted, "FIXED")),
        ("select v::binary from x where n = 1", &cast(&quoted, "BINARY")),
        ("select v::date from x where n = 1", &cast(&quoted, "DATE")),
        ("select v::boolean from x where n = 1", &cast(&quoted, "BOOLEAN")),
        ("select object_construct(id, 1) from x", "002270 22000 SQL compilation error:\nFunction OBJECT_CONSTRUCT does not support UUID argument type for keys"),
        ("select object_insert(object_construct(), id, 1) = object_construct(id::varchar, 1) from x where n = 1", "true"),
        ("select object_construct('0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f', 1) p, array_size(object_keys(object_pick(p, a))), array_size(object_keys(object_pick(p, v))), array_size(object_keys(object_delete(p, v))) from x where n = 1", "{\n  \"0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f\": 1\n}|0|1|0"),
        ("select [id] < array_construct(null) from x where n = 1", "false"),
        ("insert into x (v) values ($U), (1)", "002013 22000 SQL compilation error:\nInvalid data type [NUMBER(1,0)] in VALUES clause"),
        ("insert into x (v) values (true), ($U)", "002013 22000 SQL compilation error:\nInvalid data type [UUID] in VALUES clause"),
        ("insert into x (v, n) values ($U, 20), (null, 20)", "2"),
        ("update x set v = id, o = object_insert(o, 'z', id) where n = 1", "1|0"),
        ("select typeof(v), typeof(o:z) from x where n = 1", "UUID|UUID"),
    ]);
    for sql in ["select o::uuid from x", "select a::uuid from x"] {
        let got = s.shown(sql);
        assert!(
            got.starts_with("001007 22023") && got.ends_with("parameter 'TO_UUID'"),
            "{sql}: {got}"
        );
    }
}

/// A block, a procedure and `RESULT_SCAN` have a `VARIANT` as its JSON, so a
/// `UUID` in it is a string there, on Snowflake too (recorded 2026-12-31).
#[test]
fn a_variant_loses_it_on_the_way() {
    let s = Session::new();
    s.shown("create table x (id uuid, v variant)");
    s.shown("insert into x select u, u::variant from (select $U u)");
    let block = |body: &str| {
        format!(
            "execute immediate 'declare w variant; q uuid; k int; begin select v, id into :w, :q from x; {body} end'"
        )
    };
    s.all(&[
        (&block("return (select typeof(:w));"), "VARCHAR"),
        (&block("select count(*) into :k from x where v = :w; return k;"), "0"),
        (&block("select count(*) into :k from x where id = :w; return k;"), "0"),
        (&block("select count(*) into :k from x where v <> :w; return k;"), "1"),
        (&block("select count(*) into :k from x where v = :q; return k;"), "1"),
        (&block("w := q; return (select typeof(:w));"), "VARCHAR"),
        ("create procedure pv(p variant) returns varchar language sql as 'begin return typeof(p); end'", "Procedure PV successfully created."),
        ("call pv($U)", "VARCHAR"),
        ("create function fb(p variant) returns varchar language sql as 'begin return typeof(p); end'", "Function FB successfully created."),
        ("select fb(v) from x", "VARCHAR"),
        ("create function fs(p variant) returns varchar as 'typeof(p)'", "Function FS successfully created."),
        ("select fs(v), fs(id) from x", "UUID|UUID"),
        ("select v, id from x", &format!("\"{LOWER}\"|{LOWER}")),
        ("select typeof(v), system$typeof(id) from table(result_scan(last_query_id()))", "VARCHAR|UUID[SB16]"),
    ]);
}

#[test]
fn to_uuid_and_try_to_uuid_convert_as_the_casts() {
    let s = Session::new();
    let bad = invalid("abc");
    let no = |shown: &str| {
        format!(
            "001007 22023 SQL compilation error:\ninvalid type [{shown}] for parameter 'TO_UUID'"
        )
    };
    let not_tried = |from: &str| {
        format!(
            "001065 22023 SQL compilation error:\nFunction TRY_CAST cannot be used with arguments of types {from} and UUID"
        )
    };
    s.shown("create table x as select $U id, $U::variant v, object_construct() o");
    s.all(&[
        ("select to_uuid('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'), system$typeof(to_uuid('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'))", &format!("{LOWER}|UUID[SB16]")),
        ("select try_to_uuid('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'), try_to_uuid('abc'), try_to_uuid('{0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f}'), try_to_uuid('')", &format!("{LOWER}|NULL|NULL|NULL")),
        ("select to_uuid('abc')", &bad),
        ("select to_uuid(''), to_uuid(null), to_uuid(null::varchar), try_to_uuid(null::varchar)", "NULL|NULL|NULL|NULL"),
        ("select to_uuid(id), try_to_uuid(id), to_uuid(v) from x", &format!("{LOWER}|{LOWER}|{LOWER}")),
        ("select to_uuid(1)", &no("TO_UUID(1)")),
        ("select try_to_uuid(1)", &no("TRY_TO_UUID(1)")),
        ("select try_to_uuid(null)", &not_tried("NULL")),
        ("select try_to_uuid(v) from x", &not_tried("VARIANT")),
        ("select id from x where id = to_uuid('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F')", LOWER),
        // What can be NULL from a text that isn't.
        ("create table e as select to_uuid('') id, 1 n", "Table E successfully created."),
        ("insert into e select to_uuid(column1), 2 from values (''), ('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F')", "2"),
        ("select count(*), count(id) from e", "3|1"),
        // A function of the user's own is another one.
        ("create function to_uuid(x varchar) returns varchar as '''own ''||x'", "Function TO_UUID successfully created."),
        ("select d.public.to_uuid('q')", "own q"),
    ]);
    for (sql, code) in [
        ("select to_uuid(true)", "001007 22023"),
        ("select try_to_uuid(true)", "001007 22023"),
        ("select to_uuid(to_binary('00'))", "001007 22023"),
        ("select to_uuid(o) from x", "001007 22023"),
        ("select to_uuid()", "000938 22023"),
        ("select try_to_uuid()", "000938 22023"),
        ("select to_uuid('a', 1)", "000939 22023"),
        ("select uuidv7(1)", "000939 22023"),
    ] {
        let got = s.shown(sql);
        assert!(got.starts_with(code), "{sql}: {got}");
    }
}

/// The clock of these tests stands still at 1798200000000 ms.
#[test]
fn uuidv7_counts_up() {
    let s = Session::new();
    let part = |part: &str| {
        format!(
            "001008 22023 SQL compilation error:\ninvalid value [{part}] for parameter 'EXTRACT date/time part'"
        )
    };
    s.all(&[
        ("select system$typeof(uuidv7()), length(uuidv7()::varchar), uuidv7() = uuidv7()", "UUID[SB16]|36|false"),
        ("create table g (id uuid default uuidv7(), n int)", "Table G successfully created."),
        ("insert into g (n) values (1), (2), (3)", "3"),
        ("insert into g (n) select 4", "1"),
        ("insert into g select uuidv7(), seq4() + 5 from table(generator(rowcount => 3000))", "3000"),
        ("select count(distinct id), count(distinct substr(id::varchar, 15, 1)), max(substr(id::varchar, 15, 1)) from g", "3004|1|7"),
        ("select count(*) from (select id, lag(id) over (order by n) b from g) where id <= b", "0"),
        ("select distinct extract(epoch_millisecond from id), date_part('EPOCH_MILLISECONDS', id), date_part(epoch_millisecond, id) from g", "1798200000000|1798200000000|1798200000000"),
        ("select system$typeof(extract(epoch_millisecond from $U)), extract(epoch_millisecond from $U)", "NUMBER(38,0)|1722076527390"),
        ("select extract(epoch_millisecond from uuid_string()::uuid), extract(epoch_millisecond from null::uuid)", "NULL|NULL"),
        ("select extract(epoch_second from $U)", &part("epoch_second")),
        ("select date_part('epoch', $U)", &part("epoch")),
        ("insert into g values (null, 9000)", "1"),
        ("select id from g where n = 9000", "NULL"),
        ("with c as (select uuidv7() u) select a.u = b.u from c a, c b", "true"),
        ("select count(distinct u) from (select uuidv7() u from table(generator(rowcount => 5)))", "5"),
        ("select typeof(uuidv7()::variant), typeof([uuidv7()][0]), uuidv7() > $U", "UUID|UUID|true"),
        ("select get_ddl('table', 'g')", "create or replace TABLE G (\n\tID UUID DEFAULT UUIDV7(),\n\tN NUMBER(38,0)\n);"),
        ("create table g2 (n int, id uuid default uuid_string(), s varchar default uuidv7()::varchar, f uuid default to_uuid('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'))", "Table G2 successfully created."),
        ("insert into g2 (n) values (1)", "1"),
        ("select count(id), max(length(s)), max(f::varchar) from g2", &format!("1|36|{LOWER}")),
        ("create table g3 (s varchar default uuidv7())", "002262 22000 SQL compilation error:\nDefault value data type does not match data type for column S"),
        ("alter table g2 add column w uuid default '0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F'", "002023 22000 SQL compilation error:\nExpression type does not match column data type, expecting UUID but got VARCHAR(36) for column W"),
        ("create table g4 (id uuid default 'abc', n int)", "Table G4 successfully created."),
        ("merge into g2 using (select 7 n) s on g2.n = s.n when not matched then insert (n) values (s.n)", "1"),
        ("select count(distinct id), count(distinct s) from g2", "2|2"),
        ("update g set id = uuidv7()", "3005|0"),
        ("select count(distinct id) from g", "3005"),
    ]);
    for (sql, code) in [
        (
            "alter table g2 add column v uuid default uuidv7()",
            "002263 22000",
        ),
        ("insert into g4 (n) values (1)", "260024 22018"),
    ] {
        let got = s.shown(sql);
        assert!(got.starts_with(code), "{sql}: {got}");
    }
}

/// Recorded 2026-12-31: each written call has its own values, and a `VALUES` list takes none.
#[test]
fn each_written_uuidv7_is_another() {
    let s = Session::new();
    let refused =
        "002014 22000 SQL compilation error:\nInvalid expression [UUIDV7()] in VALUES clause";
    s.shown(
        "create table t (id uuid default uuidv7(), n int, s varchar default uuidv7()::varchar)",
    );
    s.shown("insert into t (n) values (1), (2)");
    s.shown("create view v as select uuidv7() u");
    s.all(&[
        ("select array_agg(uuidv7())[0] = array_agg(uuidv7())[0]", "false"),
        ("select listagg(uuidv7()::varchar) = listagg(uuidv7()::varchar)", "false"),
        ("select any_value(uuidv7()::varchar) = any_value(uuidv7()::varchar)", "false"),
        ("select (select uuidv7()) = (select uuidv7())", "false"),
        ("select (select u from v) = (select u from v)", "false"),
        ("select (select u from (select uuidv7() u, 1)) = (select u from (select uuidv7() u, 1))", "false"),
        ("select distinct max(uuidv7()::varchar) over () = max(uuidv7()::varchar) over () from t", "false"),
        ("select count(*) from (select uuidv7() a, count(*) c from t group by uuidv7())", "2"),
        ("select count(*) from (select uuidv7()::varchar a, count(*) c from t group by 1)", "2"),
        ("select u = u from (select (select uuidv7()) u)", "true"),
        ("insert into t (id, n) values (uuidv7(), 3)", refused),
        ("insert into t (id, n) values (default, 3)", refused),
        ("select * from values (uuidv7())", refused),
        ("update t set id = default where n = 1", "1|0"),
        ("select count(distinct id) from t", "2"),
    ]);
    let got = s.shown("insert into t (s) values (default)");
    assert!(got.starts_with("002014 22000"), "{got}");
}

/// Recorded 2026-12-31. Snowflake writes the 16 bytes and doesn't say what they are.
#[test]
fn a_parquet_file_has_the_bytes() {
    const HEX: &str = "0190F3C27B1E7A3C8F2D1A2B3C4D5E6F";
    let s = Session::new();
    let bad =
        |value: &str| format!("100071 22000 Failed to cast variant value \"{value}\" to UUID");
    for sql in [
        "create stage st",
        "create file format pq type = parquet",
        "create table t (id uuid, n int)",
        "insert into t values ($U, 1), (null, 2)",
        "copy into @st/a/ from t file_format = (type = parquet) header = true",
        "copy into @st/i/x.parquet from (select id from t) file_format = (type = parquet) header = true single = true",
        "copy into @st/v/ from (select id::variant v, object_construct('k', id) o from t where n = 1) file_format = (type = parquet) header = true",
        "copy into @st/hex/ from (select '0190F3C27B1E7A3C8F2D1A2B3C4D5E6F' id) file_format = (type = parquet) header = true",
        "copy into @st/empty/ from (select '' id) file_format = (type = parquet) header = true",
        "copy into @st/short/ from (select to_binary('0190F3') id) file_format = (type = parquet) header = true",
        "create table u (id uuid, n int)",
    ] {
        let got = s.shown(sql);
        assert!(
            !got.contains("SQL compilation") && !got.contains("SNOWMOCK"),
            "{sql}: {got}"
        );
    }
    s.all(&[
("select * from table(infer_schema(location => '@st/i', file_format => 'pq'))", "ID|BINARY|true|$1:ID::BINARY|i/x.parquet|0"),
        ("select typeof($1:ID), $1:ID::varchar, $1:ID::uuid from @st/a (file_format => 'pq') where $1:N = 1", &format!("BINARY|{HEX}|{LOWER}")),
        ("select $1:V::varchar, $1:O::varchar from @st/v (file_format => 'pq')", &format!("{LOWER}|{{\"k\":\"{LOWER}\"}}")),
        ("select to_binary('0190F3C27B1E7A3C8F2D1A2B3C4D5E6F')::variant::uuid, to_uuid(to_binary('0190F3C27B1E7A3C8F2D1A2B3C4D5E6F')::variant)", &format!("{LOWER}|{LOWER}")),
        ("select to_binary('0190F3C27B1E7A3C8F2D1A2B3C4D5E6F')::variant = $U", "false"),
    ]);
    for (ty, want) in [
        ("uuid", LOWER),
        ("varchar", HEX),
        ("binary", HEX),
        ("variant", HEX),
    ] {
        s.shown(&format!("create or replace table back (id {ty}, n int)"));
        let copy = "copy into back from @st/a file_format = (type = parquet) match_by_column_name = case_insensitive";
        for option in ["", " use_logical_type = true"] {
            s.shown("truncate table back");
            let got = s.shown(&copy.replace("parquet)", &format!("parquet{option})")));
            assert!(got.contains("LOADED"), "{ty}{option}: {got}");
            let read = "select count(*), max(id::varchar) from back";
            assert_eq!(s.shown(read), format!("2|{want}"), "{ty}{option}");
        }
    }
    // Its digits are those of a number, and a file can have others.
    s.shown("copy into @st/z/ from (select '00000000-0000-0000-0000-000000001e05'::uuid id) file_format = (type = parquet) header = true");
    for (ty, name) in [
        ("number", "FIXED"),
        ("float", "REAL"),
        ("boolean", "BOOLEAN"),
        ("date", "DATE"),
        ("time", "TIME"),
        ("timestamp_ntz", "TIMESTAMP_NTZ"),
        ("timestamp_ltz", "TIMESTAMP_LTZ"),
        ("timestamp_tz", "TIMESTAMP_TZ"),
        ("object", "OBJECT"),
    ] {
        s.shown(&format!("create or replace table back (id {ty})"));
        let want = format!(
            "100071 22000 Failed to cast variant value \"00000000000000000000000000001E05\" to {name}"
        );
        for copy in [
            "copy into back from @st/z file_format = (type = parquet) match_by_column_name = case_insensitive",
            "copy into back from (select $1:ID from @st/z) file_format = (type = parquet)",
        ] {
            assert_eq!(s.shown(copy), want, "{ty}: {copy}");
        }
    }
    for item in ["$1:ID", "$1:ID::uuid"] {
        s.shown(&format!("copy into u from (select {item}, $1:N from @st/a) file_format = (type = parquet) force = true"));
    }
    s.all(&[
        ("select count(*), count(id), max(id::varchar) from u", &format!("4|2|{LOWER}")),
        ("copy into u from @st/hex file_format = (type = parquet) match_by_column_name = case_insensitive", &bad(HEX)),
        ("copy into u from @st/empty file_format = (type = parquet) match_by_column_name = case_insensitive", &bad("")),
    ]);
    s.shown("copy into @st/k/ from (select 5 i, 1.5 d, true b, '2020-01-01'::date a, '2020-01-01'::timestamp_ntz t, 'abcdefghijklmnop' s, 'x\"y' q) file_format = (type = parquet) header = true");
    for (column, shown) in [
        ("I", "5"),
        ("D", "1.5"),
        ("B", "true"),
        ("A", "\"2020-01-01\""),
        ("T", "\"2020-01-01 00:00:00.000\""),
        ("S", "\"abcdefghijklmnop\""),
        ("Q", "\"x\\\"y\""),
    ] {
        let sql = format!(
            "copy into u (id) from (select $1:{column} from @st/k) file_format = (type = parquet use_logical_type = true)"
        );
        let want = format!("100071 22000 Failed to cast variant value {shown} to UUID");
        assert_eq!(s.shown(&sql), want, "{column}");
    }
    for sql in [
        "copy into u from @st/short file_format = (type = parquet binary_as_text = false) match_by_column_name = case_insensitive",
        "select to_binary('0190F3')::variant::uuid",
    ] {
        let got = s.shown(sql);
        assert!(got.starts_with("SNOWMOCK-0001"), "{sql}: {got}");
    }
}

/// Recorded 2026-12-31 (#1566).
#[test]
fn each_written_call_that_gives_new_values_has_its_own() {
    let s = Session::new();
    s.shown("create table t (g int)");
    s.shown("insert into t values (1), (1), (2)");
    s.all(&[
        (
            "select any_value(uuid_string()) = any_value(uuid_string()), \
             (select uuid_string()) = (select uuid_string()), \
             any_value(random()) = any_value(random()), (select random()) = (select random())",
            "false|false|false|false",
        ),
        (
            "select g, array_agg(uuid_string()) = array_agg(uuid_string()), \
             listagg(uuid_string(), ',') = listagg(uuid_string(), ','), \
             min(uuid_string()) over (partition by g) = min(uuid_string()) over (partition by g) \
             from t group by g having max(uuid_string()) <> max(uuid_string()) order by g",
            "1|false|false|false/2|false|false|false",
        ),
        (
            "select (select max(uuid_string()) from t) = (select max(uuid_string()) from t), \
             (select uuid_string() || 'x') = (select uuid_string() || 'x'), \
             coalesce((select uuid_string()), '') = coalesce((select uuid_string()), '')",
            "false|false|false",
        ),
        // One written call keeps its value.
        (
            "select u = u from (select (select uuid_string()) u)",
            "true",
        ),
        (
            "with w as (select max(uuid_string()) u from t) select a.u = b.u from w a, w b",
            "true",
        ),
        (
            "select count_if(c) from (select (select mod(abs(random()), 10)) between 0 and 9 c \
             from table(generator(rowcount => 50)))",
            "50",
        ),
        // Its argument is written twice for the engine, which is still one call (snowmock's
        // own: the account gives 1.000000 too).
        (
            "select ratio_to_report(sum(abs(random()))) over () from t",
            "1000000",
        ),
        // Written by hand, such a division changes nothing.
        (
            "select any_value(uuid_string()) = any_value(uuid_string()), \
             max(uuidv7()::varchar) = max(uuidv7()::varchar), 1 / nullif(sum(g), 0) from t",
            "false|false|250000",
        ),
        (
            "select any_value(uuid_string('fe971b24-9572-4005-b22f-351e9c09274d', 'x')) \
             = any_value(uuid_string('fe971b24-9572-4005-b22f-351e9c09274d', 'x'))",
            "true",
        ),
    ]);
}
