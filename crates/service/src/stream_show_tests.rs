//! `SHOW STREAMS` and `DESCRIBE STREAM` (recorded on Snowflake 2027-01-01, #1562).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_catalog::{CreateMode, MemoryStore, MetadataStore, SqliteStore, typed};
use snowmock_core::{Timestamp, Value, VirtualClock};

use crate::get_ddl_tests::run;
use crate::{Credentials, RequestedContext, Service};

const DAY: i64 = 86_400_000_000;

const COLUMNS: [&str; 15] = [
    "created_on",
    "name",
    "database_name",
    "schema_name",
    "owner",
    "comment",
    "table_name",
    "source_type",
    "base_tables",
    "type",
    "stale",
    "mode",
    "stale_after",
    "invalid_reason",
    "owner_role_type",
];

const GONE: &str = "No privilege or table dropped";

struct Session {
    service: Service,
    token: String,
    clock: VirtualClock,
}

impl Session {
    fn run(&self, sql: &str) {
        self.clock.advance_micros(1_000_000);
        self.service.execute(&self.token, sql).unwrap();
    }

    fn rows(&self, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
        let result = self.service.execute(&self.token, sql).unwrap();
        let names = result.columns.iter().map(|c| c.name.clone()).collect();
        (names, result.rows.clone())
    }

    /// The row of one stream in `SHOW STREAMS`.
    fn row(&self, name: &str) -> Vec<Value> {
        let (names, mut rows) = self.rows(&format!("show streams like '{name}'"));
        assert_eq!(names, COLUMNS);
        assert_eq!(rows.len(), 1, "{name}");
        let row = rows.remove(0);
        // `DESCRIBE` answers the same.
        let (names, described) = self.rows(&format!("describe stream {name}"));
        assert_eq!(names, COLUMNS);
        assert_eq!(described, std::slice::from_ref(&row), "{name}");
        row
    }

    fn cell(&self, name: &str, column: &str) -> Value {
        let at = COLUMNS.iter().position(|c| *c == column).unwrap();
        self.row(name)[at].clone()
    }

    fn text(&self, name: &str, column: &str) -> String {
        match self.cell(name, column) {
            Value::Text(text) => text,
            other => panic!("{column} of {name}: {other:?}"),
        }
    }

    /// `table_name`, `source_type`, `base_tables`, `stale` and `mode`.
    fn source(&self, name: &str) -> [String; 5] {
        ["table_name", "source_type", "base_tables", "stale", "mode"]
            .map(|column| self.text(name, column))
    }

    fn micros(&self, name: &str, column: &str) -> i64 {
        match self.cell(name, column) {
            Value::TimestampLtz(nanos) => i64::try_from(nanos / 1000).unwrap(),
            other => panic!("{column} of {name}: {other:?}"),
        }
    }

    /// Microseconds from `created_on` to `stale_after`.
    fn lasts(&self, name: &str) -> i64 {
        self.micros(name, "stale_after") - self.micros(name, "created_on")
    }
}

fn on(store: Arc<dyn MetadataStore>) -> Session {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_700_000_000_000_000));
    let service = Service::with_catalog(Arc::new(clock.clone()), store);
    let user = Credentials {
        account: None,
        user: Some("alice".into()),
    };
    let login = service.login(&user, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let session = (service, token);
    for sql in ["create database d", "create schema d.s", "use schema d.s"] {
        run(&session, sql);
    }
    let (service, token) = session;
    Session {
        service,
        token,
        clock,
    }
}

/// Runs `test` on both stores.
fn on_both(test: impl Fn(&Session)) {
    test(&on(Arc::new(MemoryStore::new())));
    test(&on(Arc::new(SqliteStore::in_memory().unwrap())));
}

fn five(values: [&str; 5]) -> [String; 5] {
    values.map(String::from)
}

#[test]
fn a_stream_on_a_table() {
    on_both(|s| {
        s.run("create table t (id int)");
        s.run("create stream a on table t append_only = true comment = 'it''s'");
        s.run("create stream b on table t");
        assert_eq!(
            s.source("a"),
            five(["D.S.T", "Table", "D.S.T", "false", "APPEND_ONLY"])
        );
        assert_eq!(s.text("b", "mode"), "DEFAULT");
        let row = s.row("a");
        assert_eq!(
            [&row[1..6], &row[9..10], &row[13..]].concat(),
            ["A", "D", "S", "PUBLIC", "it's", "DELTA", "N/A", "ROLE"].map(Value::text)
        );
        assert_eq!(s.lasts("a"), 14 * DAY);
        assert_eq!(s.lasts("b"), 14 * DAY);
    });
}

/// `stale_after` moves when the stream is consumed, but not before the
/// transaction that does it commits, and not after a `ROLLBACK`.
#[test]
fn stale_after_moves_when_the_stream_is_consumed() {
    on_both(|s| {
        s.run("create table t (id int)");
        s.run("create table sink (id int)");
        s.run("create stream a on table t append_only = true");
        let made = s.micros("a", "stale_after");
        s.run("insert into t values (1)");
        s.run("select * from a");
        assert_eq!(s.micros("a", "stale_after"), made);
        s.run("begin");
        s.run("insert into sink select id from a");
        assert_eq!(s.micros("a", "stale_after"), made);
        s.run("rollback");
        assert_eq!(s.micros("a", "stale_after"), made);
        s.run("begin");
        s.run("insert into sink select id from a");
        s.run("commit");
        let consumed = s.micros("a", "stale_after");
        assert!(consumed > made);
        s.run("insert into sink select id from a");
        assert!(s.micros("a", "stale_after") > consumed);
        // A comment is not a new offset.
        let now = s.micros("a", "stale_after");
        s.run("alter stream a set comment = 'c'");
        assert_eq!(s.micros("a", "stale_after"), now);
    });
}

/// A table that keeps its data longer than the 14 days of
/// `MAX_DATA_EXTENSION_TIME_IN_DAYS` keeps its streams that long.
#[test]
fn a_long_retention() {
    on_both(|s| {
        s.run("create table t (id int) data_retention_time_in_days = 30");
        s.run("create stream a on table t append_only = true");
        assert_eq!(s.lasts("a"), 30 * DAY);
        s.run("alter table t set data_retention_time_in_days = 0");
        assert_eq!(s.lasts("a"), 14 * DAY);
        assert_eq!(s.text("a", "stale"), "false");
    });
}

#[test]
fn the_table_of_a_stream_is_renamed_dropped_or_replaced() {
    on_both(|s| {
        s.run(r#"create table "low t" (id int)"#);
        s.run(r#"create stream a on table "low t" append_only = true"#);
        assert_eq!(s.text("a", "table_name"), r#"D.S."low t""#);
        s.run(r#"alter table "low t" rename to u"#);
        assert_eq!(
            s.source("a"),
            five(["D.S.U", "Table", "D.S.U", "false", "APPEND_ONLY"])
        );
        let gone = five([GONE, "Table", GONE, "true", "APPEND_ONLY"]);
        s.run("drop table u");
        assert_eq!(s.source("a"), gone);
        assert_eq!(s.cell("a", "stale_after"), Value::Null);
        s.run("undrop table u");
        assert_eq!(s.text("a", "table_name"), "D.S.U");
        s.run("create or replace table u (id int)");
        assert_eq!(s.source("a"), gone);
    });
}

/// A stream that can't be read is shown by the name of its source.
#[test]
fn a_standard_stream_of_a_table_that_goes() {
    on_both(|s| {
        s.run("create table t (id int)");
        s.run("create stream a on table t");
        s.run("drop table t");
        let gone = five([GONE, "Table", GONE, "true", "DEFAULT"]);
        assert_eq!(s.source("a"), gone);
        assert_eq!(s.cell("a", "stale_after"), Value::Null);
        s.run("create table t (id int)");
        assert_eq!(s.source("a"), gone);
    });
}

/// `base_tables` are the tables under a view, by their names.
#[test]
fn a_stream_on_a_view() {
    on_both(|s| {
        s.run("create table z (id int)");
        s.run("create table m (id int)");
        s.run("create view v as select z.id from z join m on z.id = m.id");
        s.run("create view w as with c as (select id from v) select a.id from c a join c b on a.id = b.id");
        s.run("create stream a on view w append_only = true");
        let found = five(["D.S.W", "View", "D.S.M, D.S.Z", "false", "APPEND_ONLY"]);
        assert_eq!(s.source("a"), found);
        s.run("drop table z");
        assert_eq!(
            s.text("a", "base_tables"),
            "D.S.M, and 1 inaccessible table(s)"
        );
        assert_eq!(s.text("a", "stale"), "true");
        assert_eq!(s.cell("a", "stale_after"), Value::Null);
        s.run("drop table m");
        assert_eq!(s.text("a", "base_tables"), "2 inaccessible table(s)");
    });
}

/// What the view read isn't kept, so nothing is said of it once it is gone.
#[test]
fn the_view_of_a_stream_is_dropped_or_replaced() {
    on_both(|s| {
        s.run("create table t (id int)");
        s.run("create view v as select id from t");
        s.run("create stream a on view v");
        let gone = five([GONE, "View", GONE, "false", "DEFAULT"]);
        s.run("create or replace view v as select id from t");
        assert_eq!(s.source("a"), gone);
        s.run("drop view v");
        assert_eq!(s.source("a"), gone);
        assert_eq!(s.lasts("a"), 14 * DAY);
    });
}

#[test]
fn a_stream_on_a_stage() {
    on_both(|s| {
        s.run("create stage st directory = (enable = true)");
        s.run("create stream a on stage st");
        assert_eq!(
            s.source("a"),
            five(["D.S.ST", "Stage", "D.S.ST", "false", "DEFAULT"])
        );
        s.run("drop stage st");
        assert_eq!(
            s.source("a"),
            five([GONE, "Stage", GONE, "true", "DEFAULT"])
        );
        assert_eq!(s.cell("a", "stale_after"), Value::Null);
    });
}

/// `SHOW TERSE STREAMS` has a column of its own, the source without its schema.
#[test]
fn terse() {
    on_both(|s| {
        s.run(r#"create table "low t" (id int)"#);
        s.run("create table t (id int)");
        s.run(r#"create stream a on table "low t" append_only = true"#);
        s.run("create stream b on table t");
        s.run("drop table t");
        let (names, rows) = s.rows("show terse streams");
        assert_eq!(
            names,
            [
                "created_on",
                "name",
                "kind",
                "database_name",
                "schema_name",
                "tableOn"
            ]
        );
        let cells: Vec<Vec<Value>> = rows.into_iter().map(|r| r[1..].to_vec()).collect();
        let row = |name, table| [name, "DELTA", "D", "S", table].map(Value::text).to_vec();
        assert_eq!(cells, [row("A", "low t"), row("B", GONE)]);
    });
}

#[test]
fn a_result_scan_of_the_show() {
    on_both(|s| {
        s.run("create table t (id int)");
        s.run("create stream a on table t append_only = true");
        s.run("show streams");
        let (_, rows) =
            s.rows(r#"select "name", "mode", "stale" from table(result_scan(last_query_id()))"#);
        assert_eq!(rows, [["A", "APPEND_ONLY", "false"].map(Value::text)]);
    });
}

#[test]
fn retention_of_the_schema() {
    on_both(|s| {
        s.run("create schema x data_retention_time_in_days = 30");
        s.run("use schema d.s");
        s.run("create table d.x.t (id int)");
        s.run("create stream d.s.a on table d.x.t append_only = true");
        s.run("create stream d.s.b on table d.x.t");
        assert_eq!(s.lasts("a"), 30 * DAY);
        assert_eq!(s.lasts("b"), 30 * DAY);
    });
}

/// A view under the stream's view that is replaced is still there.
#[test]
fn a_view_under_the_view_is_replaced() {
    on_both(|s| {
        s.run("create table t (id int)");
        s.run("create view v1 as select id from t");
        s.run("create view v2 as select id from v1");
        s.run("create stream a on view v2");
        s.run("create or replace view v1 as select id from t");
        assert_eq!(
            s.source("a"),
            five(["D.S.V2", "View", "D.S.T", "false", "DEFAULT"])
        );
    });
}

/// The streams of a cloned schema are on the clone's tables.
#[test]
fn a_cloned_schema() {
    on_both(|s| {
        // Several tables, which a clone makes one after another.
        s.run("create table a1 (id int)");
        s.run("create table a2 (id int)");
        s.run("create table t (id int)");
        s.run("create stream a on table t append_only = true");
        s.run("create stream c on table t");
        s.run("create view v as select id from t");
        s.run("create stream b on view v");
        s.run("create schema d.cl clone d.s");
        s.run("use schema d.cl");
        s.run("drop schema d.s");
        assert_eq!(
            s.source("a"),
            five(["D.CL.T", "Table", "D.CL.T", "false", "APPEND_ONLY"])
        );
        assert_eq!(
            s.source("b"),
            five(["D.CL.V", "View", "D.CL.T", "false", "DEFAULT"])
        );
        assert_eq!(
            s.source("c"),
            five(["D.CL.T", "Table", "D.CL.T", "false", "DEFAULT"])
        );
    });
}

/// The name that `SHOW STREAMS` keeps of a source turns nothing on, and lets
/// no schema be cloned that couldn't be before.
#[test]
fn the_kept_name_of_a_source_does_nothing_else() {
    on_both(|s| {
        s.run("create table x (id int)");
        s.run("create stage x directory = (enable = true)");
        s.run("create stream a on stage x");
        let (names, rows) = s.rows("show tables like 'X'");
        let at = names.iter().position(|n| n == "change_tracking").unwrap();
        assert_eq!(rows[0][at], Value::text("OFF"));
        let cloned = s.service.execute(&s.token, "create schema d.cl clone d.s");
        assert_eq!(cloned.unwrap_err().error.code, "SNOWMOCK-0001");
    });
}

/// The session's schema completes a name, also where the stream is in another.
#[test]
fn a_source_named_from_another_schema() {
    on_both(|s| {
        s.run("create schema other");
        s.run("create table tb (id int)");
        s.run("create stream d.s.a on table tb at (offset => 0) append_only = true");
        s.run("use schema d.s");
        assert_eq!(s.text("a", "table_name"), "D.OTHER.TB");
    });
}

/// v0.25.0 kept no full name of such a source. Where the statement doesn't have
/// it all, nothing is said of it.
#[test]
fn a_source_whose_schema_an_older_version_did_not_keep() {
    let store = Arc::new(MemoryStore::new());
    let s = on(store.clone());
    s.run("create table t (id int)");
    s.run("create stream a on table t at (offset => 0) append_only = true");
    s.run("create stream b on table d.s.t at (offset => 0)");
    for mut old in store.objects("STREAM", None, None).unwrap() {
        old.properties.retain(|key, _| key != typed::SOURCE);
        store.create_object(old, CreateMode::Replace).unwrap();
    }
    let cells = ["table_name", "base_tables"].map(|column| s.cell("a", column));
    assert_eq!(cells, [Value::Null, Value::Null]);
    assert_eq!(s.text("a", "source_type"), "Table");
    assert_eq!(s.text("a", "stale"), "false");
    assert_eq!(s.lasts("a"), 14 * DAY);
    let (_, rows) = s.rows("show terse streams like 'a'");
    assert_eq!(rows[0][5], Value::Null);
    assert_eq!(s.text("b", "table_name"), "D.S.T");
}

#[test]
fn a_view_that_reads_a_staged_file() {
    on_both(|s| {
        s.run("create table t (id int)");
        s.run("create stage st");
        s.run("create view v as select $1 c from @st union all select id::string from t");
        s.run("create stream a on view v");
        assert_eq!(s.cell("a", "base_tables"), Value::Null);
        assert_eq!(s.text("a", "table_name"), "D.S.V");
        assert_eq!(s.text("a", "stale"), "false");
    });
}

/// `FROM` starts at the name it gives, and doesn't leave it out as for a
/// table or a view.
#[test]
fn limit_from_includes_the_name() {
    on_both(|s| {
        s.run("create table t (id int)");
        for name in ["a", "b", "b2", r#""c c""#] {
            s.run(&format!("create stream {name} on table t"));
        }
        let names = |sql: &str| {
            let (_, rows) = s.rows(sql);
            rows.into_iter().map(|r| r[1].clone()).collect::<Vec<_>>()
        };
        let are = |names: &[&str]| names.iter().copied().map(Value::text).collect::<Vec<_>>();
        assert_eq!(names("show streams limit 1 from 'A'"), are(&["A"]));
        assert_eq!(names("show streams limit 2 from 'B'"), are(&["B", "B2"]));
        assert_eq!(
            names("show terse streams limit 2 from 'B1'"),
            are(&["B2", "c c"])
        );
        assert_eq!(names("show streams limit 5 from 'b'"), are(&["c c"]));
        assert_eq!(
            names("show streams starts with 'B' limit 5 from 'A'"),
            are(&["B", "B2"])
        );
        // Tables leave the name out.
        s.run("create table u (id int)");
        assert_eq!(names("show tables limit 5 from 'T'"), are(&["U"]));
    });
}
