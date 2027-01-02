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
        // A write forgets what is outside the period, and it doesn't come back.
        s.run("alter table t set data_retention_time_in_days = 2");
        assert_eq!(s.at(&format!("at (statement => '{first}')")), "1");
        s.run("alter table t set data_retention_time_in_days = 1");
        // A tenth of the period later than that, for not each write does it.
        s.clock.advance_micros(3 * HOUR);
        let third = s.run("insert into t values (3)");
        s.run("alter table t set data_retention_time_in_days = 2");
        assert_eq!(s.at(&format!("at (statement => '{first}')")), "000707");
        assert_eq!(s.at(&format!("before (statement => '{third}')")), "1 2");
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

/// Not that of the last column, which is gone from every partition of today.
#[test]
fn a_new_column_does_not_read_a_dropped_one() {
    for s in Server::each() {
        for again in ["update t set id = id", "truncate table t"] {
            s.run("create or replace table t (id int, w int)");
            let empty = s.run("select 1");
            let first = s.run("insert into t values (1, 77)");
            s.run("alter table t drop column w");
            s.run(again);
            s.run("alter table t add column v int");
            let old = |id: &str| s.get(&format!("select * from t at (statement => '{id}')"));
            assert_eq!(old(&first), "1|-", "{again}");
            assert_eq!(old(&empty), "", "{again}");
            // A column that no row ever had.
            s.run("alter table t add column x int default 5");
            let second = s.run("select 1");
            s.run("alter table t drop column x");
            s.run("alter table t add column y int");
            let rows = if again.starts_with("update") {
                "1|-|-"
            } else {
                ""
            };
            assert_eq!(old(&second), rows, "{again}");
        }
    }
}

/// Each way in which a column can go and another one come.
#[test]
fn no_way_to_add_a_column_reads_a_dropped_one() {
    for s in Server::each() {
        for (steps, old) in [
            // Under the old name.
            (
                vec![
                    "alter table t drop column w",
                    "delete from t",
                    "alter table t add column w int",
                ],
                "1|-",
            ),
            (
                vec![
                    "alter table t rename column w to v",
                    "alter table t drop column v",
                    "delete from t",
                    "alter table t add column w int default 5",
                ],
                "1|5",
            ),
            (
                vec![
                    "alter table t drop column w",
                    "insert overwrite into t select 2",
                    "alter table t add column v int",
                    "alter table t rename column v to w",
                ],
                "1|-",
            ),
            (
                vec![
                    "alter table t drop column w",
                    "truncate table t",
                    "drop table t",
                    "undrop table t",
                    "alter table t add column w int",
                ],
                "1|-",
            ),
            (
                vec![
                    "alter table t drop column w",
                    "delete from t",
                    "alter table t rename to t2",
                    "alter table t2 add column a int, b int",
                    "alter table t2 rename to t",
                ],
                "1|-|-",
            ),
            // These have no older versions.
            (
                vec![
                    "create or replace table t (id int)",
                    "alter table t add column w int",
                ],
                "000707",
            ),
            (
                vec![
                    "alter table t drop column w",
                    "delete from t",
                    "create table c clone t",
                    "alter table c add column w int",
                    "drop table t",
                    "alter table c rename to t",
                ],
                "000707",
            ),
        ] {
            for kind in ["", "temporary"] {
                s.run(&format!("create or replace {kind} table t (id int, w int)"));
                s.run("drop table if exists c");
                let first = s.run("insert into t values (1, 77)");
                for step in &steps {
                    if kind.is_empty() {
                        s.run(step);
                    } else {
                        s.run(
                            &step
                                .replace(
                                    "create or replace table",
                                    "create or replace temporary table",
                                )
                                .replace("create table c", "create temporary table c"),
                        );
                    }
                }
                let got = s.get(&format!("select * from t at (statement => '{first}')"));
                assert_eq!(got, old, "{kind} {steps:?}");
                s.run("drop table t");
            }
        }
    }
}

/// As a directory has it that a main of 2027-01-02 wrote.
#[test]
fn an_id_that_was_given_again_ends_what_can_be_read() {
    for s in Server::each() {
        s.run("create table t (id int, w int)");
        let empty = s.run("select 1");
        let first = s.run("insert into t values (1, 77)");
        s.run("alter table t drop column w");
        let dropped = s.run("select 1");
        s.run("update t set id = id");
        let without = s.run("select 1");
        s.run("alter table t add column v int");
        let name = ("D", "PUBLIC", "T");
        let writing = snowmock_catalog::Author {
            statement: None,
            nameable: false,
            transaction: None,
            clock: Arc::new(s.clock.clone()),
        };
        {
            let _writing = writing.enter();
            let mut table = s.svc.catalog.table("D", "PUBLIC", "T").unwrap().unwrap();
            let last = table.columns.pop().unwrap();
            s.svc.catalog.update_table(name, table.clone()).unwrap();
            table
                .columns
                .push(snowmock_catalog::ColumnDef { id: 2, ..last });
            s.svc.catalog.update_table(name, table).unwrap();
        }
        let old = |id: &str| s.get(&format!("select * from t at (statement => '{id}')"));
        assert_eq!(old(&first), "000707");
        assert_eq!(old(&dropped), "000707");
        // No row has another column's value.
        assert_eq!(old(&empty), "");
        assert_eq!(old(&without), "1|-");
        s.run("insert into t values (2, 3)");
        assert_eq!(s.at("at (offset => 0)"), "1 2");
    }
}

#[test]
fn a_clone_is_the_table_of_then() {
    for s in Server::each() {
        for kind in ["", "temporary"] {
            s.run(&format!(
                "create or replace {kind} table t (id int, w int default 7, gone int)"
            ));
            let first = s.run("insert into t values (1, 2, 3)");
            s.run("insert into t values (2, 3, 4)");
            s.run("alter table t rename column w to x");
            s.run("alter table t drop column gone");
            s.run("delete from t where id = 1");
            s.run("alter table t add column late int default 9");
            let clone = |clause: &str| {
                s.get(&format!(
                    "create or replace {kind} table c clone t {clause}"
                ))
            };
            clone(&format!("at (statement => '{first}')"));
            assert_eq!(s.get("select id, w, gone from c"), "1|2|3", "{kind}");
            // It is a table of its own, which takes new rows and columns.
            s.run("insert into c (id) values (5)");
            s.run("alter table c add column late int");
            assert_eq!(s.get("select * from c order by id"), "1|2|3|- 5|7|-|-");
            assert_eq!(s.get("select * from t order by id"), "2|3|9");
            clone("at (offset => 0)");
            assert_eq!(s.get("select * from c"), "2|3|9");
            // A wrong value leaves what is there.
            assert_eq!(clone("at (offset => 1)"), "002038");
            assert_eq!(clone("before (statement => 'x')"), "000709");
            assert_eq!(clone("at (offset => -86400)"), "000707");
            assert_eq!(clone("at (stream => 'none')"), "091111");
            assert_eq!(s.get("select * from c"), "2|3|9");
            // A value is computed, and has variables.
            s.run(&format!("set first = '{first}'"));
            clone("at (statement => $first)");
            clone("before (timestamp => dateadd(hour, 0, current_timestamp()))");
            s.run("drop table t");
            s.run("drop table c");
        }
        s.run("create table t (id int)");
        s.run("insert into t values (1), (null)");
        let first = s.run("select 1");
        s.run("delete from t where id is null");
        s.run("alter table t alter column id set not null");
        let sql = format!("create table c clone t at (statement => '{first}')");
        assert_eq!(s.get(&sql), "SNOWMOCK-0001");
        assert_eq!(
            s.get("explain create table c clone t at (offset => 1)"),
            "002038"
        );
        s.run("explain create table c clone t at (offset => 0)");
        assert_eq!(s.get("select * from c"), "002003");
        s.run("create view v as select * from t");
        assert_eq!(s.get("create table c clone v at (offset => 1)"), "002118");
        assert_eq!(
            s.get("create table c clone t at (offset => 0) at (offset => 0)"),
            "001003"
        );
        assert_eq!(
            s.get("create table c clone t changes (information => default) at (offset => 0)"),
            "001003"
        );
        // `at` and `before` are names elsewhere.
        s.run("create table at clone t");
        s.run("create table c clone at comment = 'at (x)'");
    }
}

/// What others have in open transactions isn't cloned, and DDL ends the session's own.
#[test]
fn a_clone_of_then_has_what_was_committed() {
    for s in Server::each() {
        s.run("create table t (id int)");
        s.run("insert into t values (1)");
        let other = s.other();
        s.as_(&other, "begin").unwrap();
        s.as_(&other, "insert into t values (2)").unwrap();
        s.run("create table c clone t at (offset => 0)");
        assert_eq!(s.get("select * from c"), "1");
        s.as_(&other, "create table c2 clone t at (offset => 0)")
            .unwrap();
        assert_eq!(s.get("select * from c2 order by 1"), "1 2");
    }
}

/// A `CREATE` commits the open transaction before it reads the version.
#[test]
fn a_create_names_statements_of_the_transaction_that_it_commits() {
    for s in Server::each() {
        for create in [
            "create or replace table c clone t",
            "create or replace table c as select * from t",
        ] {
            s.run("create or replace table t (id int)");
            s.run("insert into t values (1)");
            for (named, rows) in [(0, "1"), (1, "1 2"), (2, "1 2")] {
                s.run("delete from t where id = 2");
                let begin = s.run("begin");
                let insert = s.run("insert into t values (2)");
                let nothing = s.run("update t set id = 0 where id = 99");
                let id = [&begin, &insert, &nothing][named];
                s.run(&format!("{create} at (statement => '{id}')"));
                assert_eq!(
                    s.get("select * from c order by id"),
                    rows,
                    "{create} {named}"
                );
                // Another statement afterwards: the transaction is over.
                s.run(&format!("{create} at (statement => '{begin}')"));
                assert_eq!(s.get("select * from c order by id"), "1 2", "{create}");
            }
        }
    }
}

#[test]
fn a_clone_has_a_column_that_was_wider_when_it_went() {
    for s in Server::each() {
        s.run("create table t (id int, v varchar(5), n number(3))");
        let first = s.run("insert into t values (1, 'a', 2)");
        s.run("alter table t alter column v set data type varchar(50)");
        s.run("alter table t alter column n set data type number(9)");
        s.run("alter table t drop column v");
        s.run("alter table t drop column n");
        s.run(&format!(
            "create table c clone t at (statement => '{first}')"
        ));
        assert_eq!(s.get("select * from c"), "1|a|2");
        s.run("insert into c values (2, 'longer than five', 123456)");
    }
}

/// A clone of a schema has the tables that it had, and the other objects of today.
#[test]
fn a_schema_is_cloned_as_it_was() {
    for s in Server::each() {
        for sql in [
            "create schema s",
            "create schema other",
            "create table s.stays (id int)",
            "insert into s.stays values (1)",
            "create table s.renamed (id int, w int)",
            "insert into s.renamed values (1, 2)",
            "create table s.replaced (id int)",
            "insert into s.replaced values (1)",
            "create table s.moved as select 1 id",
            "create table s.gone as select 1 id",
            "create table s.twice as select 1 id",
            "create table other.comes as select 1 id",
            "create table s.away as select 1 id",
            "drop table s.away",
            "create view s.v as select count(*) n from s.stays",
        ] {
            s.run(sql);
        }
        let then = s.run("select 1");
        for sql in [
            "insert into s.stays values (2)",
            "alter table s.renamed rename to s.called",
            "alter table s.called rename column w to x",
            "create or replace table s.replaced (id int, new int)",
            "alter table s.moved rename to other.moved",
            "drop table s.gone",
            "drop table s.twice",
            "undrop table s.twice",
            "drop table s.twice",
            "create table s.twice as select 2 id",
            "alter table other.comes rename to s.comes",
            "undrop table s.away",
            "create table s.late as select 1 id",
            "create temporary table s.stays (temp int)",
        ] {
            s.run(sql);
        }
        s.run(&format!(
            "create schema c clone s at (statement => '{then}')"
        ));
        let tables = "select listagg(table_name, ' ') within group (order by table_name) \
                      from information_schema.tables where table_schema = 'C' and table_type = 'BASE TABLE'";
        assert_eq!(s.get(tables), "GONE MOVED RENAMED REPLACED STAYS TWICE");
        for (table, rows) in [
            ("stays", "1"),
            ("renamed", "1|2"),
            ("replaced", "1"),
            ("moved", "1"),
            ("gone", "1"),
            ("twice", "1"),
        ] {
            assert_eq!(s.get(&format!("select * from c.{table}")), rows, "{table}");
        }
        assert_eq!(s.get("select w from c.renamed"), "2");
        // A clone of now is the one without the clause.
        s.run("create or replace schema c clone s at (offset => 0)");
        let now = s.get(tables);
        s.run("create or replace schema c clone s");
        assert_eq!(s.get(tables), now);
        assert_eq!(now, "AWAY CALLED COMES LATE REPLACED STAYS TWICE");
        assert_eq!(s.get("select * from c.stays order by id"), "1 2");
    }
}

#[test]
fn a_schema_clone_that_can_not_be_made_leaves_nothing() {
    for s in Server::each() {
        s.run("create schema s");
        s.run("create table s.p (id int primary key)");
        s.run("create table s.f (id int references s.p (id))");
        let keyed = s.run("select 1");
        s.run("alter table s.p rename to s.q");
        let clone = |clause: &str| s.get(&format!("create schema c clone s {clause}"));
        let at = format!("at (statement => '{keyed}')");
        // The key follows the parent back to its name of then.
        assert_eq!(clone(&at), "Schema C successfully created.");
        s.run("alter table s.q rename to s.p");
        assert_eq!(s.get("select count(*) from c.p"), "0");
        s.run("drop schema c");
        for (clause, code) in [
            ("at (offset => 1)", "002038"),
            ("at (offset => -86400)", "000707"),
            ("before (statement => 'x')", "000709"),
            ("at (stream => 'x')", "091111"),
            ("at (nothing => 1)", "001003"),
            ("at ()", "001003"),
            ("at (offset => 0) ignore hybrid tables", "SNOWMOCK-0001"),
            ("comment = 'x' at (offset => 0)", "SNOWMOCK-0001"),
        ] {
            assert_eq!(clone(clause), code, "{clause}");
            assert_eq!(s.get("use schema c"), "002003", "{clause}");
        }
        assert_eq!(
            s.get("create schema c clone none at (offset => 1)"),
            "002003"
        );
        assert_eq!(s.get("create schema s clone s at (offset => 1)"), "002002");
        s.run("create schema if not exists s clone s at (offset => 1)");
        assert_eq!(
            s.get("create database e clone d at (offset => 0)"),
            "SNOWMOCK-0001"
        );
        // A text with quotes, a variable, and the clause before a comment.
        s.run("set at = 0");
        s.run("create schema c clone s at (offset => $at) comment = 'it''s (at)'");
        let text = "create schema c2 clone s at (statement => 'it''s (\\\\ 1')";
        assert_eq!(s.get(text), "000709");
    }
}

/// What another session made while the statement ran that is named.
#[test]
fn a_schema_clone_has_what_was_made_during_a_statement() {
    for s in Server::each() {
        s.run("create schema s");
        s.run("create table s.a (id int)");
        s.run("create table s.t as select 1 id");
        let other = s.other();
        s.run("begin");
        let insert = s.run("insert into s.a values (1)");
        for sql in [
            "create or replace table s.t as select 2 id",
            "create table s.n (id int)",
        ] {
            s.as_(&other, sql).unwrap();
        }
        s.run("commit");
        s.run("insert into s.t values (3)");
        s.run(&format!(
            "create schema c clone s at (statement => '{insert}')"
        ));
        assert_eq!(s.get("select * from c.t"), "2");
        assert_eq!(s.get("select * from c.a"), "1");
        assert_eq!(s.get("select * from c.n"), "");
        // So has a query.
        let query = format!("select * from s.t at (statement => '{insert}')");
        assert_eq!(s.get(&query), "2");
    }
}

#[test]
fn a_schema_clone_keeps_keys_or_fails() {
    for s in Server::each() {
        for (change, answer) in [
            ("drop table s.p", "1"),
            ("create or replace table s.p (other int)", "1"),
            ("alter table s.p rename to other.p", "1"),
            ("alter table s.p rename column id to id2", "SNOWMOCK-0001"),
            ("drop table s.f", "1"),
        ] {
            s.run("create or replace schema other");
            s.run("create or replace schema s");
            s.run("create table s.p (id int primary key)");
            s.run("create table s.f (id int references s.p (id))");
            let then = s.run("select 1");
            s.run(change);
            let sql = format!("create or replace schema c clone s at (statement => '{then}')");
            let made = s.get(&sql);
            if answer == "1" {
                s.run("show imported keys in table c.f");
                let keys = "select count(*), max(\"pk_schema_name\") from table(result_scan(last_query_id()))";
                assert_eq!(s.get(keys), "1|C", "{change}: {made}");
            } else {
                assert_eq!(made, answer, "{change}");
            }
        }
    }
}

/// The foreign keys that were dead then, and parents that another table has the name of.
#[test]
fn a_schema_clone_finds_the_parent_by_its_key() {
    for s in Server::each() {
        for (before, after, options, answer) in [
            ("drop table s.p", "", "", "0"),
            ("create or replace table s.p (other int)", "", "", "0"),
            (
                "create or replace table s.p (id int, constraint k primary key (id))",
                "",
                "",
                "0",
            ),
            (
                "create table s.q (id int)",
                "drop table s.p; alter table s.q rename to s.p",
                "",
                "1",
            ),
            (
                "select 1",
                "alter table s.p rename constraint k to k2",
                "",
                "SNOWMOCK-0001",
            ),
            (
                "alter table s.p set data_retention_time_in_days = 0",
                "",
                "ignore tables with insufficient data retention",
                "SNOWMOCK-0001",
            ),
        ] {
            s.run("create or replace schema s");
            s.run("create table s.p (id int, constraint k primary key (id))");
            s.run("create table s.f (id int references s.p (id))");
            s.run(before);
            let then = s.run("select 1");
            for sql in after.split("; ").filter(|sql| !sql.is_empty()) {
                s.run(sql);
            }
            let made = s.get(&format!(
                "create or replace schema c clone s at (statement => '{then}') {options}"
            ));
            if answer.len() == 1 {
                s.run("show imported keys in table c.f");
                let keys = "select count(*) from table(result_scan(last_query_id()))";
                assert_eq!(s.get(keys), answer, "{before}; {after}: {made}");
            } else {
                assert_eq!(made, answer, "{before}; {after}");
            }
        }
    }
}

/// A clone's keys have one time, and so have those of one `CREATE TABLE`.
#[test]
fn a_schema_clone_tells_keys_of_one_time_apart() {
    for s in Server::each() {
        s.run("create schema s");
        s.run("create schema other");
        s.run("create table s.p (id int primary key, u int unique)");
        s.run("create table other.p (id int primary key)");
        s.run("create table s.f (id int primary key references s.p (id))");
        s.run("create table s.g (id int primary key references other.p (id))");
        s.run("create database d2 clone d");
        let keys = |from: &str, table: &str| {
            s.run(&format!(
                "create or replace schema d.c clone {from} at (offset => 0)"
            ));
            s.run(&format!("show imported keys in table d.c.{table}"));
            s.get("select count(*) from table(result_scan(last_query_id()))")
        };
        assert_eq!(
            (keys("d2.s", "f"), keys("d2.s", "g")),
            ("1".into(), "1".into())
        );
        s.run("drop table d2.s.p");
        assert_eq!(
            (keys("d2.s", "f"), keys("d2.s", "g")),
            ("0".into(), "1".into())
        );
        s.run("alter table d.s.p drop primary key");
        assert_eq!(keys("d.s", "f"), "0");
    }
}

#[test]
fn a_schema_clone_of_two_times() {
    for s in Server::each() {
        s.run("create schema s");
        s.run("create table s.x as select 1 id");
        s.run("create table s.g as select 1 id");
        s.run("grant select on table s.g to role public");
        s.run("grant select on table s.x to role public");
        let then = s.run("select 1");
        s.run("drop table s.x");
        s.run("create view s.x as select 2 id");
        s.run("alter table s.g rename to s.h");
        s.run("create table s.g (other int)");
        s.run(&format!(
            "create schema c clone s at (statement => '{then}')"
        ));
        assert_eq!(s.get("select * from c.x"), "1");
        let grants = |table: &str| {
            s.run(&format!("show grants on table {table}"));
            s.get("select count_if(\"privilege\" = 'SELECT') from table(result_scan(last_query_id()))")
        };
        // The grants of the table, which has another name now. Of one that is gone, none.
        assert_eq!(grants("c.g"), "1");
        assert_eq!(grants("c.x"), "0");
    }
}

/// The other objects are those of then too, and only the present ones have grants. A
/// rename of one isn't in a log.
#[test]
fn a_schema_clone_has_the_objects_of_then() {
    for s in Server::each() {
        s.run("create schema s");
        s.run("create view s.v as select 1 a");
        s.run("create view s.gone as select 1 a");
        s.run("create view s.stays as select 1 a");
        s.run("create temporary view s.own as select 1 a");
        for view in ["v", "gone", "stays"] {
            s.run(&format!("grant select on view s.{view} to role public"));
        }
        let then = s.run("select 1");
        s.run("create or replace view s.v as select 2 a");
        s.run("grant select on view s.v to role public");
        s.run("drop view s.gone");
        s.run("create pipe s.later as copy into s.t from @s.g");
        let clone = format!("create or replace schema c clone s at (statement => '{then}')");
        s.run(&clone);
        assert_eq!(
            s.get("select (select a from c.v), (select a from c.gone)"),
            "1|1"
        );
        assert_eq!(s.get("select * from c.own"), "002003");
        let grants = |view: &str| {
            s.run(&format!("show grants on view c.{view}"));
            s.get("select count_if(\"privilege\" = 'SELECT') from table(result_scan(last_query_id()))")
        };
        assert_eq!(
            [grants("v"), grants("gone"), grants("stays")],
            ["0", "0", "1"]
        );
        s.run("drop pipe s.later");
        // The DDL that ends a transaction comes after its statements.
        s.run("create table s.t (id int)");
        s.run("begin");
        let insert = s.run("insert into s.t values (1)");
        s.run("create or replace view s.v as select 3 a");
        for (word, rows) in [("at", "1|2"), ("before", "0|2")] {
            s.run(&format!(
                "create or replace schema c clone s {word} (statement => '{insert}')"
            ));
            let both = "select (select count(*) from c.t), (select a from c.v)";
            assert_eq!(s.get(both), rows, "{word}");
        }
        // A default of now, whose sequence was made later. One that is gone is no matter.
        s.run("create sequence s.lost");
        s.run("create table s.l (id int default s.lost.nextval)");
        s.run("drop sequence s.lost");
        s.run("create sequence s.late");
        s.run("create or replace table s.t (id int default s.late.nextval)");
        let early = s.run("select 1");
        s.run("create or replace sequence s.later");
        s.run("alter table s.t alter column id set default s.later.nextval");
        let sql = format!("create or replace schema c clone s at (statement => '{early}')");
        assert_eq!(s.get(&sql), "SNOWMOCK-0001");
        s.run("create or replace schema c clone s at (offset => 0)");
        // Nor the one that took the name of a lost one.
        s.run("create or replace table s.t (id int)");
        let early = s.run("select 1");
        let sql = format!("create or replace schema c clone s at (statement => '{early}')");
        s.run(&sql);
        s.run("create sequence s.lost");
        assert_eq!(s.get(&sql), "SNOWMOCK-0001");
        s.run("drop table s.l");
        s.run("create or replace schema c clone s at (offset => 0)");
        // Two of one name: it can't be told which one was `GONE`.
        s.run("alter view s.stays rename to s.gone");
        assert_eq!(s.get(&clone), "SNOWMOCK-0001");
    }
}

/// What the log doesn't reach back to is not a table that wasn't there.
#[test]
fn a_schema_clone_fails_for_a_table_whose_log_is_cleaned() {
    for s in Server::each() {
        s.run("create schema s data_retention_time_in_days = 3");
        s.run("create table s.t (id int) data_retention_time_in_days = 1");
        s.run("insert into s.t values (1)");
        s.clock.advance_micros(HOUR);
        s.run("drop table s.t");
        s.clock.advance_micros(20 * HOUR);
        s.run("undrop table s.t");
        s.clock.advance_micros(10 * HOUR);
        s.run("insert into s.t values (2)");
        let clone = "create schema c clone s at (offset => -110000)";
        assert_eq!(s.get(clone), "000707");
        s.run(&format!(
            "{clone} ignore tables with insufficient data retention"
        ));
        assert_eq!(s.get("select * from c.t"), "002003");
    }
}

/// What was dropped longer ago than its days can't be restored.
#[test]
fn undrop_has_a_period() {
    for s in Server::each() {
        for sql in [
            "create table one as select 1 id",
            "create table five (id int) data_retention_time_in_days = 5",
            "create transient table short as select 1 id",
            "create schema s1",
            "create schema s5 data_retention_time_in_days = 5",
            "create table s5.five as select 5 id",
            "create table s5.one (id int) data_retention_time_in_days = 1",
            "create database d1",
            "create database d5 data_retention_time_in_days = 5",
            "use schema d.public",
        ] {
            s.run(sql);
        }
        s.run("drop table s5.five");
        s.run("drop table s5.one");
        for sql in [
            "drop table one",
            "drop table five",
            "drop table short",
            "drop schema s1",
            "drop schema s5",
            "drop database d1",
            "drop database d5",
        ] {
            s.run(sql);
        }
        s.clock.advance_micros(25 * HOUR);
        for (sql, answer) in [
            ("undrop table one", "090025"),
            ("undrop table five", ""),
            ("undrop table short", "090025"),
            ("undrop schema s1", "090025"),
            ("undrop schema s5", ""),
            ("undrop table s5.five", ""),
            ("undrop table s5.one", "090025"),
            ("undrop database d1", "090025"),
            ("undrop database d5", ""),
        ] {
            let got = s.as_(&s.token, sql).err().unwrap_or_default();
            assert_eq!(got, answer, "{sql}");
        }
    }
}

/// Of several, the last one dropped whose days aren't over comes back. The days are those
/// that apply now, and one at least.
#[test]
fn undrop_restores_the_last_one_in_its_period() {
    for s in Server::each() {
        s.run("create table t data_retention_time_in_days = 5 as select 5 id");
        s.run("create or replace table t data_retention_time_in_days = 1 as select 1 id");
        s.run("drop table t");
        s.clock.advance_micros(25 * HOUR);
        s.run("undrop table t");
        assert_eq!(s.get("select * from t"), "5");

        for (kind, table) in [("schema", "k.t"), ("database", "k.public.t")] {
            for days in [5, 1] {
                s.run(&format!(
                    "create or replace {kind} k data_retention_time_in_days = {days}"
                ));
                s.run(&format!("create table {table} as select {days} id"));
            }
            s.run(&format!("drop {kind} k"));
            s.clock.advance_micros(25 * HOUR);
            s.run(&format!("undrop {kind} k"));
            assert_eq!(s.get(&format!("select * from {table}")), "5", "{kind}");
            s.run("use schema d.public");
        }

        s.run("create schema s");
        s.run("create table s.t as select 1 id");
        s.run("drop table s.t");
        s.run("alter schema s set data_retention_time_in_days = 0");
        s.clock.advance_micros(23 * HOUR);
        s.run("undrop table s.t");
        s.run("alter schema s set data_retention_time_in_days = 1");
        s.run("drop table s.t");
        s.clock.advance_micros(25 * HOUR);
        assert_eq!(s.get("undrop table s.t"), "090025");
        s.run("alter schema s set data_retention_time_in_days = 2");
        s.run("undrop table s.t");
    }
}

/// A temporary table whose day is over leaves the name to the permanent one.
#[test]
fn undrop_of_a_temporary_table_has_a_period() {
    for s in Server::each() {
        s.run("create table t data_retention_time_in_days = 5 as select 5 id");
        s.run("drop table t");
        s.run("create temporary table t as select 0 id");
        s.run("drop table t");
        s.clock.advance_micros(25 * HOUR);
        s.run("undrop table t");
        assert_eq!(s.get("select * from t"), "5");
    }
}

/// The periods of the tables count, and their own before the schema's.
#[test]
fn a_schema_clone_looks_at_each_period() {
    for s in Server::each() {
        s.run("create schema s data_retention_time_in_days = 3");
        s.run("create table s.long as select 1 id");
        s.run("create table s.short (id int) data_retention_time_in_days = 1");
        s.run("insert into s.short values (1)");
        s.clock.advance_micros(30 * HOUR);
        s.run("insert into s.long values (2)");
        let clone = |rest: &str| {
            s.get(&format!(
                "create or replace schema c clone s at (offset => -100000) {rest}"
            ))
        };
        assert_eq!(clone(""), "000707");
        clone("ignore tables with insufficient data retention");
        assert_eq!(s.get("select * from c.long"), "1");
        assert_eq!(s.get("select * from c.short"), "002003");
        // Nothing of the table that is younger than the schema's own days helps.
        s.clock.advance_micros(50 * HOUR);
        let sql = "create schema c2 clone s at (offset => -270000) \
                   ignore tables with insufficient data retention";
        assert_eq!(s.get(sql), "000707");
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
