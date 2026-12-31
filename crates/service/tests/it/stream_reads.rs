//! Reading an append-only stream, beyond the recorded files
//! `append_only_streams.txt` and `append_only_stream_reads.txt`. What Snowflake
//! answers was recorded on 2026-12-31, unless a test says that it is snowmock's
//! own.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{SfError, SfType, Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

struct Fixture {
    svc: Service,
    clock: Arc<VirtualClock>,
    token: String,
}

impl Fixture {
    /// `t` with a row from before its stream `s`, and two views of that.
    fn new() -> Self {
        let start = Timestamp::from_micros(1_798_200_000_000_000);
        let clock = Arc::new(VirtualClock::starting_at(start));
        let svc = Service::new(clock.clone());
        let token = login(&svc);
        let this = Self { svc, clock, token };
        for sql in [
            "create database if not exists d",
            "create table t (id int not null, v varchar(5))",
            "insert into t values (1, 'a')",
            "create stream s on table t append_only = true",
            "create view w as select * from s",
            "create view w2 as select id, metadata$action act from s",
        ] {
            this.run(sql);
        }
        this
    }

    fn try_as(&self, token: &str, sql: &str) -> Result<Vec<String>, SfError> {
        self.clock.advance_micros(1_000);
        let out = self.svc.execute(token, sql).map_err(|e| e.error)?;
        let cell = |value: &Value| match value {
            Value::Null => "null".to_string(),
            Value::Text(text) => text.clone(),
            Value::Boolean(b) => b.to_string(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let row = |row: &Vec<Value>| row.iter().map(cell).collect::<Vec<_>>().join("|");
        Ok(out.rows.iter().map(row).collect())
    }

    fn run_as(&self, token: &str, sql: &str) -> Vec<String> {
        (self.try_as(token, sql)).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn run(&self, sql: &str) -> Vec<String> {
        self.run_as(&self.token, sql)
    }

    /// The code and the message.
    fn fails(&self, sql: &str) -> (String, String) {
        let failed = self.try_as(&self.token, sql);
        let e = failed.err().unwrap_or_else(|| panic!("{sql}: works"));
        (e.code, e.message)
    }
}

fn login(svc: &Service) -> String {
    let credentials = Credentials {
        account: None,
        user: Some("tester".into()),
    };
    let context = RequestedContext {
        database: Some("D".into()),
        ..RequestedContext::default()
    };
    svc.login(&credentials, &context).unwrap().session_token
}

#[test]
fn the_columns_of_a_stream() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b'), (3, 'c')");
    for from in ["s", "w"] {
        let sql = format!("select * from {from} order by id");
        let out = f.svc.execute(&f.token, &sql).unwrap();
        let columns: Vec<_> = out.columns.iter().map(|c| (&*c.name, c.nullable)).collect();
        assert_eq!(
            columns,
            [
                ("ID", false),
                ("V", true),
                ("METADATA$ACTION", false),
                // Not on Snowflake; so here with each BOOLEAN column.
                ("METADATA$ISUPDATE", true),
                ("METADATA$ROW_ID", true)
            ],
            "{from}"
        );
        let text = SfType::Varchar {
            length: 134_217_728,
        };
        assert_eq!((out.columns[2].ty, out.columns[4].ty), (text, text));
        assert_eq!(out.rows.len(), 2);
    }
    let described: Vec<String> = f.run("describe view w");
    let types: Vec<_> = described.iter().map(|row| row.split('|')).collect();
    let types: Vec<String> = types
        .into_iter()
        .map(|mut row| {
            let (name, ty) = (row.next().unwrap(), row.next().unwrap());
            format!("{name} {ty} {}", row.nth(1).unwrap())
        })
        .collect();
    assert_eq!(
        types,
        [
            "ID NUMBER(38,0) N",
            "V VARCHAR(5) Y",
            "METADATA$ACTION VARCHAR(16777216) N",
            "METADATA$ISUPDATE BOOLEAN N",
            "METADATA$ROW_ID VARCHAR(16777216) Y"
        ]
    );
}

#[test]
fn queries_of_a_stream() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b'), (3, 'c')");
    for (sql, rows) in [
        (
            "select * from w2 order by id",
            &["2|INSERT", "3|INSERT"][..],
        ),
        ("select $1, $3 from s order by 1", &["2|INSERT", "3|INSERT"]),
        ("select id from s where metadata$isupdate", &[]),
        (
            "select id from s where metadata$action = 'INSERT' and id > 2",
            &["3"],
        ),
        (
            "select id, v from s order by metadata$row_id is null, id desc limit 1",
            &["3|c"],
        ),
        (
            "select count(*), count(distinct metadata$row_id), max(length(metadata$row_id)) from s",
            &["2|2|40"],
        ),
        (
            "select a.id from s a join s b on a.metadata$row_id = b.metadata$row_id order by 1",
            &["2", "3"],
        ),
        (
            "select t.id, s.id from t left join s on t.id = s.id order by 1",
            &["1|null", "2|2", "3|3"],
        ),
        (
            "select * from (select id from s union all select id from t) order by 1",
            &["1", "2", "2", "3", "3"],
        ),
        (
            "with c as (select * from s) select id from c order by 1",
            &["2", "3"],
        ),
        ("select id from identifier('s') order by 1", &["2", "3"]),
        ("select id from table('s') order by 1", &["2", "3"]),
        (
            "select d.public.s.id from d.public.s order by 1",
            &["2", "3"],
        ),
        (
            "execute immediate 'select id from s order by 1'",
            &["2", "3"],
        ),
        (
            "execute immediate 'begin let n int := (select count(*) from s); return n; end'",
            &["2"],
        ),
        (
            "execute immediate 'declare c cursor for select id from s; x int default 0; \
             begin for r in c do x := x + r.id; end for; return x; end'",
            &["5"],
        ),
        ("select id from s order by 1", &["2", "3"]),
    ] {
        assert_eq!(f.run(sql), rows, "{sql}");
    }
    f.run("create function f() returns number as $$ select count(*) from s $$");
    assert_eq!(f.run("select f()"), ["2"]);
    f.run("set n = (select count(*) from s)");
    assert_eq!(f.run("select $n"), ["2"]);
    f.run("explain using text select id from s");
    // A table's own columns only.
    assert_eq!(f.fails("select metadata$action from t").0, "000904");
    assert_eq!(f.fails("select metadata$nope from s").0, "000904");
}

/// A row has its id from the file that it was added with, whatever is read.
#[test]
fn a_row_keeps_its_id() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b'), (3, 'c'), (4, 'd')");
    let all = "select id, metadata$row_id from s order by id";
    let before = f.run(all);
    f.run("insert into t values (5, 'e')");
    f.run("create stream s2 on table t append_only = true");
    f.run("update t set v = 'x'");
    f.run("alter table t add column z int");
    f.run("alter table t rename to t9");
    assert_eq!(f.run(all)[..3], before);
    let one = "select id, metadata$row_id from s where id = 4";
    assert_eq!(f.run(one), before[2..]);
    f.run("insert into t9 values (6, 'f', 0)");
    let six = "select metadata$row_id from s where id = 6";
    assert_eq!(f.run(six), f.run("select metadata$row_id from s2"));
}

#[test]
fn a_view_of_a_stream_whose_table_changes() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b')");
    f.run("alter table t rename to t9");
    assert_eq!(f.run("select id from w"), ["2"]);
    f.run("alter table t9 add column z int");
    assert_eq!(f.run("select id, z from s"), ["2|null"]);
    let (code, message) = f.fails("select id from w");
    assert_eq!(code, "002057");
    assert!(message.contains("declared 5 column(s), but view query produces 6 column(s)"));
    assert_eq!(f.run("select id from w2"), ["2"]);
}

#[test]
fn a_stream_whose_table_is_gone() {
    let f = Fixture::new();
    f.run("alter table t rename to t9");
    f.run("drop table t9");
    let gone = "Base table 'D.PUBLIC.T' dropped, cannot read from stream 'S'";
    for (sql, line, position) in [
        ("select * from s where false", 1, 14),
        ("select 1 a,\n  2 from\n  s x", 3, 2),
        ("select * from s join s b on true", 1, 14),
        ("select count(*) from (select * from d.public.s)", 1, 36),
    ] {
        let (code, message) = f.fails(sql);
        assert_eq!(code, "091901", "{sql}");
        let expected = format!("{gone} in line {line} position {position}.");
        assert_eq!(message, expected, "{sql}");
    }
    // Snowflake has the position in the statement here, and in the text of a
    // view that is read.
    let explained = f.fails("explain using text select id from s");
    assert_eq!(explained, ("091901".into(), format!("{gone}.")));
    f.run("create table k (id int)");
    assert_eq!(f.fails("insert into k select id from s").0, "091901");
    let (code, message) = f.fails("select id from w2");
    assert_eq!(code, "002037");
    assert_eq!(
        message,
        format!("SQL compilation error:\nFailure during expansion of view 'W2': {gone}.")
    );
    f.run("describe view w2");
    f.run("undrop table t9");
    assert_eq!(f.run("select id from w2"), Vec::<String>::new());
    f.run("drop stream s");
    let (code, message) = f.fails("select id from w2");
    assert_eq!(code, "002037");
    assert!(
        message.contains("Object 'D.PUBLIC.S' does not exist"),
        "{message}"
    );
}

/// A stream that is read in a transaction ends where the transaction began, also
/// for what other sessions add. (Snowflake's documentation; not recorded.)
#[test]
fn a_transaction_reads_what_was_there_when_it_began() {
    let f = Fixture::new();
    let other = login(&f.svc);
    let ids = "select id from w2 order by id";
    f.run("insert into t values (2, 'b')");
    f.run("begin");
    f.run("insert into t values (3, 'c')");
    f.run_as(&other, "insert into t values (4, 'd')");
    assert_eq!(f.run(ids), ["2"]);
    // The other session has its own, and not what isn't committed.
    assert_eq!(f.run_as(&other, ids), ["2", "4"]);
    f.run("rollback");
    assert_eq!(f.run(ids), ["2", "4"]);
    f.run("alter session set autocommit = false");
    f.run("insert into t values (5, 'e')");
    f.run_as(&other, "insert into t values (6, 'f')");
    assert_eq!(f.run(ids), ["2", "4"]);
    f.run("commit");
    assert_eq!(f.run_as(&other, ids), ["2", "4", "5", "6"]);
    assert_eq!(f.run(ids), ["2", "4", "5", "6"]);
}

/// A statement that writes would move the offset, which snowmock doesn't yet.
#[test]
fn a_statement_that_writes_does_not_read_a_stream() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b')");
    f.run("create table k (id int, v varchar)");
    f.run("create stage g");
    f.run("create function f() returns number as $$ select count(*) from s $$");
    let refused = "SNOWMOCK-0001";
    for from in ["s", "w"] {
        for sql in [
            "insert into k select id, v from ~",
            "insert into k select 1, 'q' where exists (select 1 from ~ where false)",
            "insert overwrite into k select id, v from ~",
            "insert all into k values (id, v) select id, v from ~",
            "insert all when (select count(*) from ~) > 0 then into k values (1, 'a') select 1 x",
            "update k set v = 'x' where id in (select id from ~)",
            "update k set v = x.v from ~ x where k.id = x.id",
            "delete from k where id in (select id from ~)",
            "delete from k using ~ x where k.id = x.id",
            "merge into k using ~ x on k.id = x.id when not matched then insert values (x.id, x.v)",
            "create table c as select id, v from ~",
            "create or replace table k as select id, v from ~",
            "copy into @g/out from (select id, v from ~)",
            "explain using text insert into k select id, v from ~",
            "execute immediate 'insert into k select id, v from ~'",
            "execute immediate 'begin insert into k select id, v from ~; end'",
        ] {
            let sql = sql.replace('~', from);
            assert_eq!(f.fails(&sql).0, refused, "{sql}");
        }
    }
    assert_eq!(f.fails("insert into k values (f(), 'x')").0, refused);
    assert_eq!(f.fails("insert into k select f(), 'x'").0, refused);
    assert_eq!(f.run("select count(*) from k"), ["0"]);
    assert_eq!(f.run("select id from s"), ["2"]);
    // The target isn't read.
    assert_eq!(f.fails("insert into s values (1, 'a')").0, "002003");
}

#[test]
fn streams_that_cannot_be_read() {
    let f = Fixture::new();
    for sql in [
        "create schema other clone public",
        "use schema public",
        "create stream std on table t",
        "create view tv as select * from t",
        "create stream sv on view tv append_only = true",
        "create stream si on table t append_only = true show_initial_rows = true",
        "create temporary table tt (id int)",
        "create stream st on table tt append_only = true",
    ] {
        f.run(sql);
    }
    for stream in ["std", "sv", "si", "st", "other.s"] {
        let failed = f.fails(&format!("select * from {stream}"));
        assert_eq!(failed.0, "SNOWMOCK-0001", "{stream}");
    }
    f.run("alter table t add column \"METADATA$ACTION\" int");
    for sql in ["select * from s", "select id from s"] {
        let expected = "SQL compilation error:\nduplicate column name 'METADATA$ACTION'";
        assert_eq!(f.fails(sql), ("002025".into(), expected.into()));
    }
}

/// A `SAMPLE` of a stream never takes rows. Behind a subquery Snowflake fails
/// with an internal error (`000603`).
#[test]
fn a_sample_of_a_stream() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b'), (3, 'c')");
    // A view that was made when its stream couldn't be read, as v0.24.0 made it.
    f.run("create stream later on table t");
    f.run("create view sampled as select * from later sample (0)");
    f.run("create or replace stream later on table t append_only = true");
    for sql in [
        "select id from s where id = (select max(id) from s sample (0))",
        "select id from s a where id in (select id from s tablesample bernoulli (0))",
        "select count(*) from sampled",
        "set n = (select count(*) from s sample (0))",
        "explain using text select * from s sample (0)",
    ] {
        assert_eq!(f.fails(sql).0, "095212", "{sql}");
    }
    for sql in [
        "select count(*) from (select * from s) sample (0)",
        "select count(*) from w sample (0)",
        "with c as (select * from s) select count(*) from c sample (0)",
    ] {
        assert_eq!(f.fails(sql).0, "SNOWMOCK-0001", "{sql}");
    }
    f.run("create view vc as with c as (select * from t) select * from c sample (0)");
    for sql in [
        "select count(*) from t sample (0) join s on t.id = s.id",
        "select count(*) from s, (select * from t) sample (0)",
        "with c as (select * from t) select count(*) from c sample (0), s",
        "with c as (select * from t) select count(*) from (select * from c) sample (0), s",
        "select count(*) from s, vc",
    ] {
        assert_eq!(f.run(sql), ["0"], "{sql}");
    }
}

/// A view that was made when its stream couldn't be read, as v0.24.0 made them.
#[test]
fn describing_a_view_whose_columns_are_not_known() {
    let f = Fixture::new();
    f.run("create stream x on table t");
    f.run("create view vx as select id from x");
    assert_eq!(f.fails("describe view vx").0, "SNOWMOCK-0001");
    f.run("create or replace stream x on table t append_only = true");
    assert_eq!(f.run("describe view vx").len(), 1);
    assert_eq!(f.run("describe table vx").len(), 1);
    f.run("select get_ddl('view', 'vx')");
    f.run("create table like_vx like vx");
    assert_eq!(f.run("describe table like_vx").len(), 1);
}

/// snowmock's own: Snowflake fails with `000707` while a temporary table hides
/// the stream's table.
#[test]
fn a_temporary_table_over_the_streams_table() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b')");
    f.run("create temporary table t (x int)");
    f.run("insert into t values (9)");
    assert_eq!(f.run("select id, v from s"), ["2|b"]);
}

/// A row from before a `NOT NULL` column: the table was empty when it got it.
/// (snowmock's own: Snowflake failed with an internal error when it sorted them.)
#[test]
fn a_not_null_column_that_the_rows_do_not_have() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b')");
    f.run("truncate table t");
    f.run("alter table t add column z int not null");
    assert_eq!(f.run("select id from s where z is null"), ["2"]);
    assert_eq!(f.run("select z from s"), ["null"]);
}

/// `SYSTEM$STREAM_HAS_DATA` is a constant: it is answered when the statement is
/// compiled, and consumes nothing.
#[test]
fn whether_a_stream_has_data() {
    let f = Fixture::new();
    assert_eq!(f.run("select system$stream_has_data('s')"), ["false"]);
    f.run("insert into t values (2, 'b')");
    f.run("create stream \"Lower\" on table t append_only = true");
    f.run("create table k (id int, b boolean)");
    f.run("set n = 's'");
    for (sql, rows) in [
        ("select system$stream_has_data('S')", &["true"][..]),
        ("select system$stream_has_data('\"S\"')", &["true"]),
        ("select system$stream_has_data('public.s')", &["true"]),
        ("select system$stream_has_data('d.public.s')", &["true"]),
        ("select system$stream_has_data('\"Lower\"')", &["false"]),
        ("select system$stream_has_data('s' || '')", &["true"]),
        ("select system$stream_has_data(lower('S'))", &["true"]),
        ("select system$stream_has_data($n)", &["true"]),
        ("select \"SYSTEM$STREAM_HAS_DATA\"('s')", &["true"]),
        ("select not system$stream_has_data('s')", &["false"]),
        ("select iff(system$stream_has_data('s'), 'y', 'n')", &["y"]),
        (
            "select system$stream_has_data('s') a, count(*) from t",
            &["true|2"],
        ),
        (
            "select id from t where system$stream_has_data('s') order by 1",
            &["1", "2"],
        ),
        (
            "select id from t where not system$stream_has_data('s')",
            &[],
        ),
        (
            "execute immediate 'begin if (system$stream_has_data(''s'')) then return 1; end if; \
             return 0; end'",
            &["1"],
        ),
        (
            "execute immediate 'begin let b boolean := system$stream_has_data(''s''); return b; \
             end'",
            &["true"],
        ),
        (
            "insert into k select 1, system$stream_has_data('s')",
            &["1"],
        ),
        (
            "insert into k select 2, true where system$stream_has_data('s')",
            &["1"],
        ),
        (
            "insert into k values (3, system$stream_has_data('s'))",
            &["1"],
        ),
        (
            "update k set b = system$stream_has_data('s') where id = 3",
            &["1|0"],
        ),
        (
            "select * from k order by id",
            &["1|true", "2|true", "3|true"],
        ),
        ("select count(*) from s", &["1"]),
    ] {
        assert_eq!(f.run(sql), rows, "{sql}");
    }
    f.run("create table c as select system$stream_has_data('s') x");
    assert_eq!(f.run("select x from c"), ["true"]);
    f.run("explain using text select system$stream_has_data('s')");
    let out = f
        .svc
        .execute(&f.token, "select system$stream_has_data('s'), 1 from t");
    let name = out.unwrap().columns[0].name.clone();
    assert_eq!(name, "SYSTEM$STREAM_HAS_DATA('S')");
    // The rows of an open transaction are in no stream.
    f.run("create or replace stream s on table t append_only = true");
    f.run("begin");
    f.run("insert into t values (3, 'c')");
    assert_eq!(f.run("select system$stream_has_data('s')"), ["false"]);
    f.run("commit");
    assert_eq!(f.run("select system$stream_has_data('s')"), ["true"]);
}

#[test]
fn what_is_no_streams_name() {
    let f = Fixture::new();
    let invalid = |value: &str| {
        format!(
            "SQL compilation error:\nInvalid value [{value}] for function \
             'SYSTEM$STREAM_HAS_DATA', parameter 1: must be a valid stream name"
        )
    };
    for name in [
        "nope", "t", "w", "\"s\"", " s ", "s x", "", "a.b.c.d", "nodb.x.s",
    ] {
        for sql in [
            "select system$stream_has_data('~')",
            "select case when 1 = 0 then system$stream_has_data('~') end",
            "select 1 from t where false and system$stream_has_data('~')",
        ] {
            let expected = ("001046".to_string(), invalid(&format!("'{name}'")));
            assert_eq!(f.fails(&sql.replace('~', name)), expected, "{sql} {name}");
        }
    }
    let number = f.fails("select system$stream_has_data(1)");
    assert_eq!(number, ("001046".into(), invalid("1")));
    for (argument, found) in [
        ("null", "null"),
        ("true", "CAST(TRUE AS VARCHAR(134217728))"),
        ("1 + 1", "1 + 1"),
    ] {
        let expected = format!(
            "SQL compilation error:\nargument 1 to function SYSTEM$STREAM_HAS_DATA needs to be \
             constant, found '{found}'"
        );
        let failed = f.fails(&format!("select system$stream_has_data({argument})"));
        assert_eq!(failed, ("001015".into(), expected));
    }
    assert_eq!(
        f.fails("select system$stream_has_data(v) from t").0,
        "001015"
    );
    let few = f.fails("select system$stream_has_data()");
    assert_eq!(few.0, "000938");
    assert_eq!(
        few.1,
        "SQL compilation error: error line 1 at position 7\nnot enough arguments for function \
         [SYSTEM$STREAM_HAS_DATA()], expected 1, got 0"
    );
    let many = f.fails("select system$stream_has_data('s', 1)");
    assert_eq!(many.0, "000939");
    assert_eq!(
        many.1,
        "SQL compilation error: error line 1 at position 7\ntoo many arguments for function \
         [SYSTEM$STREAM_HAS_DATA('s', 1)] expected 1, got 2"
    );
    let over = f.fails("select system$stream_has_data('s') over ()");
    assert_eq!(over.0, "002060");
    let distinct = f.fails("select system$stream_has_data(distinct 's')");
    assert_eq!(distinct.0, "001014");
    // snowmock's own: a stream that it can't read.
    f.run("create stream std on table t");
    assert_eq!(
        f.fails("select system$stream_has_data('std')").0,
        "SNOWMOCK-0001"
    );
}

/// The name is of the view's schema in a view, and of the session's in a SQL
/// function.
#[test]
fn where_the_name_in_a_view_or_function_is_looked_up() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b')");
    f.run("create view vh as select system$stream_has_data('s') h");
    f.run("create view vn as select system$stream_has_data('nope') h");
    f.run("create function fh() returns boolean as 'system$stream_has_data(''s'')'");
    assert_eq!(f.run("select h from vh"), ["true"]);
    assert_eq!(f.run("select fh()"), ["true"]);
    assert_eq!(f.fails("select h from vn").0, "001046");
    f.run("create schema other");
    assert_eq!(f.fails("select system$stream_has_data('s')").0, "001046");
    assert_eq!(f.run("select h from public.vh"), ["true"]);
    let failed = f.fails("select public.fh()");
    assert_eq!(failed.0, "001046");
    assert!(failed.1.contains("Invalid value ['s']"), "{}", failed.1);
    f.run("use schema public");
    f.run("drop table t");
    let gone = "Base table 'D.PUBLIC.T' dropped, cannot read from stream 'S' in line {3} \
                position {4}.";
    for sql in [
        "select system$stream_has_data('s')",
        "select h from vh",
        "create table c as select system$stream_has_data('s') x",
    ] {
        assert_eq!(f.fails(sql), ("091901".into(), gone.into()), "{sql}");
    }
}

/// A view looks a name up in its own schema, whatever form the argument has and
/// wherever the view is read.
#[test]
fn a_name_in_a_view_is_never_the_readers() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b')");
    f.run("create stream only_a on table t append_only = true");
    f.run("insert into t values (3, 'c')");
    for (view, argument) in [
        ("missing", "'only_b'"),
        ("lowered", "lower('S')"),
        ("in_brackets", "('s')"),
        ("joined", "'only_' || 'a'"),
        ("in_dollars", "$$only_a$$"),
    ] {
        f.run(&format!(
            "create view {view} as select system$stream_has_data({argument}) h"
        ));
    }
    // Streams of the same names, without rows.
    f.run("create schema other");
    f.run("create table o (id int)");
    f.run("create stream only_b on table o append_only = true");
    f.run("create stream s on table o append_only = true");
    f.run("create view over_missing as select * from public.missing");
    for view in ["lowered", "in_brackets", "joined", "in_dollars"] {
        let read = f.run(&format!("select h from public.{view}"));
        assert_eq!(read, ["true"], "{view}");
    }
    for view in ["public.missing", "other.over_missing"] {
        for schema in ["other", "public"] {
            f.run(&format!("use schema {schema}"));
            let (code, message) = f.fails(&format!("select h from {view}"));
            assert_eq!(code, "001046", "{view} {schema}");
            assert!(message.contains("Invalid value ['only_b']"), "{message}");
        }
    }
}

#[test]
fn a_check_behind_functions_binds_and_defaults() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b')");
    f.run("create function f2() returns boolean as 'system$stream_has_data(''s'')'");
    f.run("create function g(b boolean) returns varchar as $$ iff(b, 'T', 'F') $$");
    f.run("create function gf() returns varchar as $$ g(f2()) $$");
    f.run("create table k (id int, b boolean)");
    f.run("create view vg as select g(system$stream_has_data('s')) x");
    f.run("create view vh as select system$stream_has_data('s') h");
    f.run(
        "create procedure ps(p varchar) returns boolean language sql as \
         'begin return system$stream_has_data(:p); end'",
    );
    for (sql, rows) in [
        ("select g(f2())", &["T"][..]),
        ("select gf()", &["T"]),
        ("select g(h) from vh", &["T"]),
        ("select x from vg", &["T"]),
        ("select system$stream_has_data((select 's'))", &["true"]),
        ("insert into k values (1, f2())", &["1"]),
        ("select * from k", &["1|true"]),
        ("call ps('s')", &["true"]),
        (
            "execute immediate 'declare n varchar default ''s''; r boolean; begin \
             r := system$stream_has_data(:n); return r; end'",
            &["true"],
        ),
        (
            "execute immediate 'declare n varchar default ''s''; r boolean; begin \
             select system$stream_has_data(:n) into :r; return r; end'",
            &["true"],
        ),
        (
            "execute immediate 'declare n varchar default ''s''; begin \
             if (system$stream_has_data(n)) then return 1; end if; return 0; end'",
            &["1"],
        ),
    ] {
        assert_eq!(f.run(sql), rows, "{sql}");
    }
    let asked = "select system$stream_has_data(?)";
    let mut binds = std::collections::BTreeMap::new();
    // A driver describes a statement before it has the values.
    f.run("create function f3(n varchar) returns boolean as 'system$stream_has_data(n)'");
    for asked in [
        asked,
        "select system$stream_has_data(? || '')",
        "select system$stream_has_data('d.public.' || ?)",
        "select system$stream_has_data(upper(?))",
        "select system$stream_has_data((?))",
        "select f3(?)",
    ] {
        let described = f.svc.describe(&f.token, asked, &binds).unwrap();
        assert_eq!(described.columns[0].ty, SfType::Boolean, "{asked}");
    }
    let null = f
        .svc
        .describe(&f.token, "select system$stream_has_data(null)", &binds);
    assert_eq!(null.unwrap_err().error.code, "001015");
    binds.insert(1, snowmock_service::Bind::new("TEXT", Some("s")));
    let answer = f.svc.execute_with_binds(&f.token, asked, &binds).unwrap();
    assert_eq!(answer.rows, [[Value::Boolean(true)]]);

    // The default asks when it is used, in the schema of who writes.
    f.run("create table kd (id int, b boolean default system$stream_has_data('s'))");
    f.run("create table kn (id int, b boolean default system$stream_has_data('nope'))");
    f.run("insert into kd (id) values (1)");
    assert_eq!(f.fails("insert into kn (id) values (1)").0, "001046");
    f.run("insert into kn values (2, true)");
    f.run("create schema other");
    let short = "insert into public.kd (id) values (2)";
    assert_eq!(f.fails(short).0, "001046");
    f.run("create table o (id int)");
    f.run("create stream s on table o append_only = true");
    f.run(short);
    f.run("insert into public.kd values (3, default)");
    f.run("insert into public.kd (id) select 4");
    assert_eq!(
        f.run("select * from public.kd order by id"),
        ["1|true", "2|false", "3|false", "4|false"]
    );
}

/// A view that nobody could read isn't made. v0.24.0 made it.
#[test]
fn a_view_over_a_stream_is_checked() {
    let f = Fixture::new();
    f.run("create stream std on table t");
    f.run("create view old as select id from s");
    for (sql, code) in [
        ("create view x as select nope from s", "000904"),
        ("create view x as select nope from old", "000904"),
        ("create view x (a) as select * from s", "002026"),
        ("create view x as select id from s where nope = 1", "000904"),
        ("create temporary view x as select nope from s", "000904"),
        ("create view x as select id, id from s", "002025"),
        ("create view x as select max(id) from s", "002022"),
        ("create view x as select * from s sample (10)", "095212"),
        ("create or replace view old as select nope from s", "000904"),
    ] {
        assert_eq!(f.fails(sql).0, code, "{sql}");
    }
    f.run("create view if not exists old as select nope from s");
    // Snowflake makes this one, which it can't read either.
    f.run("create view sampled as select count(*) c from (select * from s) sample (10)");
    // What only snowmock can't read is made, as before.
    f.run("create view of_std as select nope from std");
    f.run("create view of_both as select s.id from s, std");
    f.run("create view asks as select system$stream_has_data('s') h");
    f.run("drop table t");
    for (sql, code) in [
        ("create view x as select * from s", "091901"),
        (
            "create view x as select 1 y where exists (select 1 from s)",
            "091901",
        ),
        ("create view x as select 1 y from old", "002037"),
        ("create or replace view old as select id from s", "091901"),
    ] {
        assert_eq!(f.fails(sql).0, code, "{sql}");
    }
    f.run("create view if not exists old as select id from s");
    // One that only asks about the stream is made (recorded).
    f.run("create table u (id int)");
    for sql in [
        "create view y1 as select 1 q where system$stream_has_data('s')",
        "create view y2 as select id from u where system$stream_has_data('s')",
        "create view y3 as select h from asks",
    ] {
        f.run(sql);
    }
    assert_eq!(f.fails("select * from y1").0, "091901");
    f.run("undrop table t");
    assert_eq!(f.run("select * from old"), Vec::<String>::new());
}

/// The rows from before a column follow its default, as it is now (recorded).
#[test]
fn a_default_that_changes_after_the_rows() {
    let f = Fixture::new();
    f.run("insert into t values (2, 'b')");
    f.run("truncate table t");
    f.run("alter table t add column z int default 5");
    assert_eq!(f.run("select id, z from s"), ["2|5"]);
    f.run("insert into t (id) values (3)");
    f.run("alter table t alter column z drop default");
    f.run("insert into t (id) values (4)");
    let read = f.run("select id, z from s order by id");
    assert_eq!(read, ["2|null", "3|5", "4|null"]);
}

/// Inserts, which change a table's identity column and its times, don't keep a
/// stream from being read.
#[test]
fn a_stream_is_read_while_others_write() {
    let f = Fixture::new();
    f.run("create table n (id int autoincrement, v int)");
    f.run("create stream sn on table n append_only = true");
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                let token = login(&f.svc);
                for _ in 0..30 {
                    f.run_as(&token, "insert into n (v) values (1)");
                }
            });
        }
        let mut last = 0;
        for _ in 0..30 {
            let now: u32 = f.run("select count(*) from sn")[0].parse().unwrap();
            assert!(now >= last, "{now} after {last}");
            last = now;
        }
    });
    assert_eq!(
        f.run("select count(*), count(distinct id) from sn"),
        ["90|90"]
    );
}

#[test]
fn a_stream_on_another_kind_of_table_says_so() {
    let f = Fixture::new();
    f.run("create event table ev");
    f.run("create stream se on table ev append_only = true");
    let (code, message) = f.fails("select * from se");
    assert_eq!(code, "SNOWMOCK-0001");
    assert!(
        message.contains("on anything but a permanent or transient table"),
        "{message}"
    );
}
