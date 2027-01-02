//! Which rows `AT` and `BEFORE` read where a recording of one session can't tell:
//! beside other sessions, after a restart, at the end of the retention period, and
//! where the log can't give a version (ADR 0022).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_catalog::SqliteStore;
use snowmock_core::{Clock, Timestamp, Value, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

const HOUR: i64 = 3_600_000_000;

struct Server {
    svc: Service,
    clock: VirtualClock,
    token: String,
}

fn login(svc: &Service) -> String {
    let credentials = Credentials {
        account: None,
        user: Some("traveller".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    login.unwrap().session_token
}

impl Server {
    fn of(svc: Service, clock: VirtualClock) -> Self {
        let token = login(&svc);
        Self { svc, clock, token }
    }

    /// One with each kind of store.
    fn each() -> [Self; 2] {
        let clock = || VirtualClock::starting_at(Timestamp::from_micros(1_798_761_600_000_000));
        let (a, b) = (clock(), clock());
        let sqlite = Arc::new(SqliteStore::in_memory().unwrap());
        let servers = [
            Self::of(Service::new(Arc::new(a.clone())), a),
            Self::of(Service::with_catalog(Arc::new(b.clone()), sqlite), b),
        ];
        for server in &servers {
            server.run("create database d");
        }
        servers
    }

    /// A second session, in the same schema.
    fn other(&self) -> String {
        let token = login(&self.svc);
        self.as_(&token, "use schema d.public").unwrap();
        token
    }

    /// The answer a second after the statement before, with its id.
    fn as_(&self, token: &str, sql: &str) -> Result<(String, String), String> {
        self.clock.advance_micros(1_000_000);
        match self.svc.execute(token, sql) {
            Ok(out) => {
                let row = |row: &Vec<_>| {
                    let values = row.iter().map(|value| match value {
                        Value::Null => "-".to_string(),
                        Value::Number { unscaled, .. } => unscaled.to_string(),
                        Value::Text(text) => text.clone(),
                        value => format!("{value:?}"),
                    });
                    values.collect::<Vec<_>>().join("|")
                };
                let rows: Vec<String> = out.rows.iter().map(row).collect();
                Ok((rows.join(" "), out.query_id))
            }
            Err(e) => Err(e.error.code),
        }
    }

    /// Runs a statement and gives its id.
    fn run(&self, sql: &str) -> String {
        let ran = self.as_(&self.token, sql);
        ran.unwrap_or_else(|code| panic!("{sql}: {code}")).1
    }

    /// The rows of a query, or the code of its error.
    fn get(&self, sql: &str) -> String {
        self.get_as(&self.token, sql)
    }

    fn get_as(&self, token: &str, sql: &str) -> String {
        self.as_(token, sql)
            .map_or_else(|code| code, |(rows, _)| rows)
    }

    /// The ids of `T` in an old version.
    fn at(&self, clause: &str) -> String {
        self.get(&format!("select id from t {clause} order by id"))
    }

    fn now(&self) -> String {
        let now = self.clock.now().as_micros();
        format!("dateadd(microsecond, {now}, '1970-01-01'::timestamp_ntz)")
    }
}

#[test]
fn changes_of_an_open_transaction_are_its_own() {
    for s in Server::each() {
        s.run("create table t (id int)");
        s.run("insert into t values (1)");
        let other = s.other();
        s.run("begin");
        let second = s.run("insert into t values (2)");
        let between = s.now();
        s.run("insert into t values (3)");
        // A plain query sees them (ADR 0013).
        let of = |clause: &str| format!("select id from t {clause} order by id");
        let theirs = |clause: &str| s.get_as(&other, &of(clause));
        assert_eq!(theirs(""), "1 2 3");
        assert_eq!(theirs("at (offset => 0)"), "1");
        assert_eq!(theirs(&format!("at (timestamp => {between})")), "1");
        assert_eq!(theirs(&format!("at (statement => '{second}')")), "1");
        assert_eq!(s.at("at (offset => 0)"), "1 2 3");
        assert_eq!(s.at(&format!("at (timestamp => {between})")), "1 2");
        // One that began later commits first.
        s.as_(&other, "insert into t values (4)").unwrap();
        let (_, fourth) = s.as_(&other, "insert into t values (5)").unwrap();
        s.run("commit");
        assert_eq!(s.at(&format!("before (statement => '{fourth}')")), "1 4");
        assert_eq!(s.at(&format!("at (statement => '{fourth}')")), "1 4 5");
        assert_eq!(s.at(&format!("before (statement => '{second}')")), "1 4 5");
        assert_eq!(s.at(&format!("at (statement => '{second}')")), "1 2 3 4 5");
        // By time it is there from the `COMMIT` on.
        assert_eq!(s.at(&format!("at (timestamp => {between})")), "1");
    }
}

#[test]
fn a_change_on_top_of_an_open_one_has_no_version_without_it() {
    for s in Server::each() {
        s.run("create table t (id int)");
        s.run("insert into t values (1)");
        let other = s.other();
        s.run("begin");
        s.run("insert into t values (2)");
        s.as_(&other, "update t set id = id + 10").unwrap();
        let sql = "select id from t at (offset => 0) order by id";
        assert_eq!(s.get_as(&other, sql), "SNOWMOCK-0001");
        assert_eq!(s.get(sql), "11 12");
        s.run("commit");
        assert_eq!(s.get_as(&other, sql), "11 12");
    }
}

/// The ids of statements that changed a table are in the log, the others in memory.
#[test]
fn after_a_restart_only_statements_that_changed_a_table_are_known() {
    let dir = std::env::temp_dir().join(format!("snowmock-old-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let open = |clock: &VirtualClock| {
        let store = SqliteStore::open(&dir.join("metadata.sqlite3")).unwrap();
        let files = snowmock_storage::PartitionStore::local(&dir).unwrap();
        Service::with_storage(Arc::new(clock.clone()), Arc::new(store), files)
    };
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_761_600_000_000));
    let s = Server::of(open(&clock), clock.clone());
    s.run("create database d");
    s.run("create table t (id int)");
    let first = s.run("insert into t values (1)");
    let read = s.run("select 1");
    let second = s.run("update t set id = 2");
    s.run("begin");
    let begun = s.run("insert into t values (3)");
    s.run("insert into t values (4)");
    drop(s);
    clock.advance_micros(HOUR);
    let s = Server::of(open(&clock), clock);
    s.run("use schema d.public");
    assert_eq!(s.at(&format!("at (statement => '{first}')")), "1");
    assert_eq!(s.at(&format!("before (statement => '{second}')")), "1");
    assert_eq!(s.at(&format!("at (statement => '{read}')")), "000709");
    // Committed at the start, as the rows are there.
    assert_eq!(s.at(""), "2 3 4");
    assert_eq!(s.at("at (offset => -1800)"), "2");
    assert_eq!(s.at(&format!("before (statement => '{begun}')")), "2");
    assert_eq!(s.at(&format!("at (statement => '{begun}')")), "2 3 4");
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_period_ends_with_the_days_that_apply_now() {
    for s in Server::each() {
        s.run("create table t (id int)");
        let first = s.run("insert into t values (1)");
        let second = s.run("insert into t values (2)");
        s.clock.advance_micros(23 * HOUR);
        assert_eq!(s.at(&format!("at (statement => '{first}')")), "1");
        assert_eq!(s.at(&format!("before (statement => '{second}')")), "1");
        assert_eq!(s.at("at (offset => -3600)"), "1 2");
        s.clock.advance_micros(HOUR);
        assert_eq!(s.at(&format!("at (statement => '{first}')")), "000707");
        assert_eq!(s.at(&format!("before (statement => '{second}')")), "000707");
        assert_eq!(s.at("at (offset => -86401)"), "000707");
        assert_eq!(s.at("at (offset => -86400)"), "1 2");
        s.run("alter table t set data_retention_time_in_days = 2");
        assert_eq!(s.at(&format!("at (statement => '{first}')")), "1");
        s.run("alter table t set data_retention_time_in_days = 0");
        assert_eq!(s.at("at (offset => -1)"), "000707");
        assert_eq!(s.at("at (offset => 0)"), "1 2");
    }
}

/// What ran before the table was made doesn't give an empty one.
#[test]
fn nothing_is_there_before_the_table() {
    for s in Server::each() {
        s.run("create table other (id int)");
        let before = s.run("insert into other values (1)");
        let read = s.run("select * from other");
        s.run("create table t (id int)");
        let made = s.run("select 1");
        s.run("insert into t values (1)");
        for id in [&before, &read] {
            assert_eq!(s.at(&format!("at (statement => '{id}')")), "000707");
            assert_eq!(s.at(&format!("before (statement => '{id}')")), "000707");
        }
        assert_eq!(s.at(&format!("at (statement => '{made}')")), "");
        s.run("drop table t");
        s.run("undrop table t");
        assert_eq!(s.at(&format!("at (statement => '{made}')")), "");
        s.run("create or replace table t (id int)");
        assert_eq!(s.at(&format!("at (statement => '{made}')")), "000707");
    }
}

#[test]
fn temporary_tables_have_versions_of_their_own() {
    for s in Server::each() {
        s.run("create table p (id int)");
        s.run("insert into p values (7)");
        s.run("create temporary table t (id int)");
        let first = s.run("insert into t values (1)");
        let read = s.run("select 1");
        s.run("insert into p values (8)");
        let second = s.run("insert into t values (2)");
        assert_eq!(s.at(&format!("at (statement => '{first}')")), "1");
        assert_eq!(s.at(&format!("at (statement => '{read}')")), "1");
        assert_eq!(s.at(&format!("before (statement => '{second}')")), "1");
        s.run("begin");
        let both = s.run("insert into t select id from p");
        s.run("insert into p values (9)");
        assert_eq!(s.at("at (offset => 0)"), "1 2 7 8");
        assert_eq!(s.at(&format!("at (statement => '{both}')")), "1 2");
        s.run("commit");
        assert_eq!(s.at(&format!("at (statement => '{both}')")), "1 2 7 8");
        assert_eq!(s.at(&format!("before (statement => '{both}')")), "1 2");
        let p = format!("select id from p before (statement => '{second}') order by id");
        assert_eq!(s.get(&p), "7 8");
    }
}

/// Columns are those of today, and where the rows have nothing to give them there is
/// no answer.
#[test]
fn old_rows_have_the_columns_of_today() {
    for s in Server::each() {
        s.run("create table t (id int, w int, n number(5), text varchar not null default 'x')");
        s.run("insert into t (id, w, n) values (1, 2, 30000)");
        let first = s.run("insert into t (id, w, n) values (2, 3, 4)");
        let old = |columns: &str| {
            s.get(&format!(
                "select {columns} from t at (statement => '{first}') order by 1"
            ))
        };
        s.run("delete from t where id = 1");
        s.run("alter table t drop column w");
        s.run("alter table t add column w varchar default 'new'");
        assert_eq!(old("id, w"), "1|new 2|new");
        assert_eq!(old("t.w, count(*) over ()"), "new|2 new|2");
        s.run("alter table t rename column id to w2");
        assert_eq!(old("w2, n"), "1|30000 2|4");
        assert_eq!(old("id"), "000904");
        // A shorter number, which the old rows don't fit.
        s.run("alter table t alter column n set data type number(3)");
        assert_eq!(old("w2"), "SNOWMOCK-0001");
        // And one that is needed now.
        s.run("create or replace table t (id int)");
        s.run("insert into t values (1), (null)");
        let first = s.run("select 1");
        s.run("delete from t where id is null");
        s.run("alter table t alter column id set not null");
        assert_eq!(
            s.at(&format!("at (statement => '{first}')")),
            "SNOWMOCK-0001"
        );
        assert_eq!(s.at("at (offset => 0)"), "1");
    }
}

#[test]
fn a_statement_can_be_named_whatever_it_did() {
    for s in Server::each() {
        s.run("create table t (id int)");
        s.run("insert into t values (1)");
        let failed = s.svc.execute(&s.token, "select none from t").unwrap_err();
        let block = s.run("begin insert into t values (2); return 1; end");
        let multi = s.run("execute immediate 'insert into t values (3)'");
        for (id, at, before) in [
            (failed.query_id.unwrap(), "1", "1"),
            (block, "1", "1"),
            (multi, "1 2 3", "1 2"),
        ] {
            assert_eq!(s.at(&format!("at (statement => '{id}')")), at, "{id}");
            assert_eq!(s.at(&format!("before (statement => '{id}')")), before);
        }
        let upper = s.run("select 1").to_uppercase();
        assert_eq!(s.at(&format!("at (statement => '{upper}')")), "000709");
    }
}

/// A name in front of a column is of the table that it was of without the clause.
#[test]
fn a_qualified_column_is_of_the_same_table() {
    for s in Server::each() {
        for sql in [
            "create schema s1",
            "create schema s2",
            "create table s1.t (id int)",
            "create table s1.was (id int)",
            "insert into s1.t values (1), (5)",
            "insert into s1.was values (1), (5)",
            "create table s2.t (id int)",
            "insert into s2.t values (3)",
            "create table s1.u (id int)",
            "insert into s1.u values (3)",
        ] {
            s.run(sql);
        }
        let old = s.run("select 1");
        s.run("insert into s1.t values (7)");
        let at = format!("at (statement => '{old}')");
        for (sql, rows) in [
            (
                "select s1.t.id from s1.t @ where exists (select 1 from s2.t where s2.t.id > s1.t.id)",
                "1",
            ),
            (
                "select d.s1.t.id from s1.t @ where exists (select 1 from s2.t where s2.t.id > d.s1.t.id)",
                "1",
            ),
            (
                "select s1.t.id from s1.t @ where exists (select 1 from s1.u t where t.id > s1.t.id)",
                "1",
            ),
            (
                "select s1.t.id, (select count(*) from s2.t where s2.t.id = s1.t.id) from s1.t @ order by d.s1.t.id",
                "1|0 5|0",
            ),
            (
                "select s1.t.id from s1.t where s1.t.id in (select id from s1.t @) and exists (select 1 from s2.t where s2.t.id = s1.t.id)",
                "",
            ),
            (
                "select d.s1.t.id from s1.t where d.s1.t.id not in (select d.s1.t.id from s1.t @)",
                "7",
            ),
            (
                "select d.s1.t.* from s1.t @ union all select d.s1.t.id from s1.t order by 1",
                "1 1 5 5 7",
            ),
            ("select * from s1.t join s1.t @ on true", "002027"),
        ] {
            assert_eq!(s.get(&sql.replace('@', &at)), rows, "{sql}");
        }
        s.run("use schema d.s2");
        for (sql, rows) in [
            (
                "select d.s1.t.id from s1.t @ where exists (select 1 from t where t.id > d.s1.t.id)",
                "1",
            ),
            (
                "select d.s1.t.id, (select count(*) from t where d.s2.t.id - 2 = d.s1.t.id) from s1.t @ order by 1",
                "1|1 5|0",
            ),
            (
                "with t as (select 3 id) select d.s1.t.id from d.s1.t @ where exists (select 1 from t where t.id > d.s1.t.id)",
                "1",
            ),
        ] {
            assert_eq!(s.get(&sql.replace('@', &at)), rows, "{sql}");
        }
        s.run("create view s1.w as select s1.t.id from s1.t where exists (select 1 from s2.t where s2.t.id < s1.t.id)");
        assert_eq!(s.get(&format!("select * from s1.w {at}")), "5");
        // Nor do the made-up names show.
        let e = s
            .svc
            .execute(&s.token, &format!("select s1.t.none from s1.t {at}"));
        let message = e.unwrap_err().error.message;
        assert!(!message.contains("SNOWMOCK"), "{message}");
    }
}

#[test]
fn a_statement_that_writes_two_tables_is_before_neither() {
    for s in Server::each() {
        s.run("create table t (id int)");
        s.run("create table t2 (id int)");
        s.run("insert into t values (1)");
        let both = s.run("insert overwrite all into t into t2 select 2 id");
        assert_eq!(s.at(&format!("before (statement => '{both}')")), "1");
        assert_eq!(s.at(&format!("at (statement => '{both}')")), "2");
        let t2 = |word: &str| s.get(&format!("select * from t2 {word} (statement => '{both}')"));
        assert_eq!((t2("before"), t2("at")), (String::new(), "2".to_string()));
    }
}

/// The versions of temporary tables count for each session.
#[test]
fn a_statement_of_another_session_names_a_version_of_a_temporary_table() {
    for s in Server::each() {
        let other = s.other();
        s.as_(&other, "create temporary table o (id int)").unwrap();
        for _ in 0..5 {
            s.as_(&other, "insert into o values (1)").unwrap();
        }
        let (_, before) = s.as_(&other, "select 0").unwrap();
        s.run("create temporary table t (id int)");
        s.run("insert into t values (1)");
        let (_, between) = s.as_(&other, "select 1").unwrap();
        let (_, begun) = s.as_(&other, "begin").unwrap();
        s.as_(&other, "insert into o values (2)").unwrap();
        s.run("insert into t values (2)");
        s.as_(&other, "commit").unwrap();
        for id in [between, begun] {
            assert_eq!(s.at(&format!("at (statement => '{id}')")), "1");
        }
        assert_eq!(s.at(&format!("at (statement => '{before}')")), "000707");
    }
}

#[test]
fn a_plan_has_the_tables_own_name() {
    for s in Server::each() {
        s.run("create table t (id int)");
        s.run("insert into t values (1)");
        let plan = s.get("explain select * from t at (offset => -1)");
        assert!(plan.contains("D.PUBLIC.T"), "{plan}");
        assert!(!plan.contains("SNOWMOCK"), "{plan}");
    }
}
