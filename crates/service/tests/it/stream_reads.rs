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
    f.run("create view sampled as select * from s sample (0)");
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
