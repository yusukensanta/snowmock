//! `CREATE TABLE … CLONE` (issue #566), as recorded on Snowflake, 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_catalog::SqliteStore;
use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};
use snowmock_storage::PartitionStore;

struct Session {
    svc: Service,
    token: String,
}

impl Session {
    fn new() -> Self {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
        let this = Self::of(Service::new(Arc::new(clock)));
        for sql in ["create database d", "use schema d.public"] {
            this.run(sql);
        }
        this
    }

    fn of(svc: Service) -> Self {
        let token = Self::login(&svc);
        Self { svc, token }
    }

    fn login(svc: &Service) -> String {
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        svc.login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token
    }

    fn run(&self, sql: &str) -> QueryOutcome {
        self.svc
            .execute(&self.token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn error(&self, sql: &str) -> (String, String, String) {
        let error = match self.svc.execute(&self.token, sql) {
            Ok(_) => panic!("{sql} succeeded"),
            Err(e) => e.error,
        };
        (error.code, error.sqlstate, error.message)
    }

    fn code(&self, sql: &str) -> String {
        self.error(sql).0
    }

    /// The rows, each with its cells joined by `|`.
    fn rows(&self, sql: &str) -> Vec<String> {
        let shown = |v: &Value| match v {
            Value::Null => "NULL".into(),
            Value::Text(t) => t.clone(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let out = self.run(sql);
        out.rows
            .iter()
            .map(|row| row.iter().map(shown).collect::<Vec<_>>().join("|"))
            .collect()
    }

    /// The named columns of every row of a `SHOW`, joined by `|`.
    fn cells(&self, sql: &str, names: &[&str]) -> Vec<String> {
        let out = self.run(sql);
        let at: Vec<usize> = names
            .iter()
            .map(|n| out.columns.iter().position(|c| c.name == *n).unwrap())
            .collect();
        out.rows
            .iter()
            .map(|row| {
                at.iter()
                    .map(|i| match &row[*i] {
                        Value::Null => "NULL".into(),
                        Value::Text(t) => t.clone(),
                        Value::Number { unscaled, .. } => unscaled.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    }

    fn status(&self, sql: &str) -> String {
        self.rows(sql).remove(0)
    }
}

#[test]
fn a_clone_has_the_rows_and_changes_alone() {
    let s = Session::new();
    s.run("create table s (a int, b string default 'x')");
    s.run("insert into s (a) values (1), (2)");
    assert_eq!(
        s.status("create table c clone s"),
        "Table C successfully created."
    );
    let both = "select a, b from c order by a";
    assert_eq!(s.rows(both), ["1|x", "2|x"]);
    s.run("update s set b = 'source' where a = 1");
    s.run("delete from s where a = 2");
    s.run("insert into c (a) values (3)");
    assert_eq!(s.rows(both), ["1|x", "2|x", "3|x"]);
    assert_eq!(s.rows("select a, b from s order by a"), ["1|source"]);
    s.run("drop table s");
    assert_eq!(s.rows(both), ["1|x", "2|x", "3|x"]);
    s.run("create table c2 clone c");
    s.run("truncate table c");
    assert_eq!(s.rows("select count(*) from c2"), ["3"]);
}

#[test]
fn columns_dropped_and_added_stay_apart() {
    let s = Session::new();
    s.run("create table s (a int, b int)");
    s.run("insert into s values (1, 10)");
    s.run("alter table s drop column b");
    s.run("create table c clone s");
    s.run("alter table c add column b int");
    s.run("alter table s add column b int default 7");
    assert_eq!(s.rows("select a, b from c"), ["1|NULL"]);
    assert_eq!(s.rows("select a, b from s"), ["1|7"]);
}

#[test]
fn identity_goes_on_and_a_sequence_is_shared() {
    let s = Session::new();
    s.run("create sequence q");
    s.run(
        "create table s (n int autoincrement start 10 increment 5 order, \
         m int default q.nextval, k int)",
    );
    s.run("insert into s (k) values (1), (2)");
    s.run("create table c clone s");
    s.run("insert into s (k) values (3)");
    s.run("insert into c (k) values (4)");
    assert_eq!(
        s.rows("select n, k from s order by n"),
        ["10|1", "15|2", "20|3"]
    );
    assert_eq!(
        s.rows("select n, k from c order by n"),
        ["10|1", "15|2", "20|4"]
    );
    assert_eq!(
        s.rows(
            "select count(distinct m) from (select m from s union all select m from c where k = 4)"
        ),
        ["4"]
    );
}

#[test]
fn keys_keep_their_names_and_targets_but_not_their_comments() {
    let s = Session::new();
    s.run("create table p (id int primary key)");
    s.run(
        "create table s (n int not null, pid int, k int, \
         constraint pk_s primary key (n) comment 'why', \
         foreign key (pid) references p (id), \
         constraint fk_self foreign key (pid) references s (n) rely, \
         constraint uq_s unique (k))",
    );
    let primary = s.cells("show primary keys in table s", &["constraint_name"]);
    s.run("create table c clone s");
    assert_eq!(
        s.cells(
            "show primary keys in table c",
            &["constraint_name", "comment"]
        ),
        ["PK_S|NULL"]
    );
    assert_eq!(primary, ["PK_S"]);
    assert_eq!(
        s.cells("show unique keys in table c", &["constraint_name"]),
        ["UQ_S"]
    );
    // Both refer to what the source's keys refer to, the source itself too.
    let imported = |t: &str| {
        let mut rows = s.cells(
            &format!("show imported keys in table {t}"),
            &["pk_table_name", "fk_name", "pk_name", "rely"],
        );
        rows.sort();
        rows
    };
    assert_eq!(imported("c"), imported("s"));
    assert!(imported("c").contains(&"S|FK_SELF|PK_S|true".to_string()));
}

#[test]
fn comment_clustering_and_retention() {
    let s = Session::new();
    s.run(
        "create table s (a int comment 'col') cluster by (a) \
         data_retention_time_in_days = 0 comment = 'src'",
    );
    let shown = |t: &str| {
        s.cells(
            &format!("show tables like '{t}'"),
            &[
                "kind",
                "comment",
                "cluster_by",
                "automatic_clustering",
                "retention_time",
            ],
        )
    };
    s.run("create table c clone s");
    assert_eq!(shown("c"), ["TABLE|src|LINEAR(a)|OFF|0"]);
    assert_eq!(shown("s"), ["TABLE|src|LINEAR(a)|ON|0"]);
    assert_eq!(s.cells("describe table c", &["name", "comment"]), ["A|col"]);
    s.run("create or replace table c clone s comment = 'other' data_retention_time_in_days = 1");
    assert_eq!(shown("c"), ["TABLE|other|LINEAR(a)|OFF|1"]);
    // A transient clone keeps a day at most.
    s.run("create table long (a int) data_retention_time_in_days = 5");
    s.run("create transient table t clone long");
    assert_eq!(shown("t"), ["TRANSIENT|||OFF|1"]);
}

#[test]
fn a_clone_has_no_load_history() {
    let s = Session::new();
    s.run("create table l (a int)");
    s.run("create stage g file_format = (type = csv compression = none)");
    s.run("copy into @g/f from (select 7)");
    s.run("copy into l from @g");
    s.run("create table c clone l");
    s.run("copy into c from @g");
    assert_eq!(s.rows("select count(*) from c"), ["2"]);
    s.run("copy into l from @g");
    assert_eq!(s.rows("select count(*) from l"), ["1"]);
}

#[test]
fn names_that_are_taken_or_missing() {
    let s = Session::new();
    s.run("create table s (a int)");
    s.run("create table c (b int)");
    s.run("create view v as select 1 a");
    assert_eq!(s.code("create table c clone s"), "002002");
    // The name is looked at before the source.
    assert_eq!(s.code("create table c clone nope"), "002002");
    assert_eq!(s.code("create table if not exists c clone nope"), "002003");
    assert_eq!(s.code("create or replace table c clone nope"), "002003");
    assert_eq!(s.code("create table x clone nope"), "002003");
    assert_eq!(
        s.status("create table if not exists c clone s"),
        "C already exists, statement succeeded."
    );
    assert_eq!(s.rows("select count(b) from c"), ["0"]);
    assert_eq!(
        s.error("create table if not exists c clone v"),
        (
            "002118".into(),
            "0A000".into(),
            "SQL compilation error: Cannot clone from a view object.".into()
        )
    );
    assert_eq!(
        s.code("create table x clone information_schema.tables"),
        "003001"
    );
    let (code, _, message) = s.error("create or replace table s clone s");
    assert_eq!(
        (
            code.as_str(),
            message.ends_with("Object 'S' already exists.")
        ),
        ("002002", true)
    );
    assert_eq!(
        s.status("create table if not exists s clone s"),
        "S already exists, statement succeeded."
    );
    s.run("create or replace table c clone s");
    assert_eq!(s.cells("describe table c", &["name"]), ["A"]);
}

#[test]
fn kinds_of_tables() {
    let s = Session::new();
    s.run("create table p (a int)");
    s.run("create transient table t (a int)");
    s.run("create temporary table m (a int)");
    s.run("insert into m values (5)");
    assert_eq!(
        s.error("create table x clone t"),
        (
            "002120".into(),
            "0A000".into(),
            "SQL compilation error: Transient object cannot be cloned to a permanent object."
                .into()
        )
    );
    assert_eq!(
        s.error("create table x clone m"),
        (
            "002119".into(),
            "0A000".into(),
            "SQL compilation error: Temp table cannot be cloned to a permanent table; \
             clone to a transient table instead."
                .into()
        )
    );
    s.run("create table if not exists p clone t");
    for sql in [
        "create transient table a clone p",
        "create temporary table b clone p",
        "create transient table c clone t",
        "create temporary table e clone t",
        "create transient table f clone m",
        "create temporary table g clone m",
    ] {
        s.run(sql);
    }
    assert_eq!(s.rows("select a from g"), ["5"]);
    assert_eq!(s.rows("select a from f"), ["5"]);
    // Another session sees the permanent ones only.
    let other = Session::login(&s.svc);
    let count = |table: &str| {
        s.svc
            .execute(&other, &format!("select count(*) from d.public.{table}"))
            .map(|_| ())
            .map_err(|e| e.error.code)
    };
    assert_eq!(count("f"), Ok(()));
    assert_eq!(count("g"), Err("002003".into()));
}

#[test]
fn a_rollback_of_the_source_leaves_a_clone_alone() {
    let s = Session::new();
    s.run("create table s (a int)");
    s.run("begin");
    s.run("insert into s values (1)");
    // DDL commits the transaction.
    s.run("create table c clone s");
    s.run("rollback");
    assert_eq!(s.rows("select a from s"), ["1"]);
    assert_eq!(s.rows("select a from c"), ["1"]);
}

#[test]
fn copy_grants_takes_those_of_the_replaced_table_else_the_sources() {
    let s = Session::new();
    s.run("create role r");
    s.run("create role w");
    s.run("create table s (a int)");
    s.run("grant select on table s to role r");
    let held = |t: &str| {
        let mut rows = s.cells(
            &format!("show grants on table {t}"),
            &["privilege", "grantee_name"],
        );
        rows.retain(|row| !row.starts_with("OWNERSHIP"));
        rows
    };
    s.run("create table c clone s");
    assert_eq!(held("c"), Vec::<String>::new());
    s.run("create table g clone s copy grants");
    assert_eq!(held("g"), ["SELECT|R"]);
    s.run("grant insert on table c to role w");
    s.run("create or replace table c clone s copy grants");
    assert_eq!(held("c"), ["INSERT|W"]);
    s.run("create or replace table c copy grants clone s");
    assert_eq!(held("c"), ["INSERT|W"]);
    s.run("create or replace table c clone s");
    s.run("create or replace table c clone s copy grants");
    assert_eq!(held("c"), Vec::<String>::new());
}

#[test]
fn what_snowmock_cannot_clone_is_refused() {
    let s = Session::new();
    s.run("create table s (a int)");
    for sql in [
        "create table x clone s at (offset => -60)",
        "create table x clone s before (statement => '01a')",
        "create or replace transient table x clone s AT(timestamp => '2026-01-01'::timestamp)",
        "create table x clone s cluster by (a)",
        "create table x cluster by (a) clone s",
        "create table x clone s change_tracking = true",
        "create table x (a int) clone s",
        "create table x like s clone s",
        "create table x clone s as select 1",
        "create table x clone s comment = 'c' at(offset => -60)",
        "create table x clone s copy grants before(offset => -60)",
    ] {
        assert_eq!(s.code(sql), "SNOWMOCK-0001", "{sql}");
    }
    for sql in [
        "create table x clone",
        "create table x clone 'a'",
        "create table x clone (a int)",
    ] {
        assert_eq!(s.code(sql), "001003", "{sql}");
    }
    assert_eq!(s.cells("show tables", &["name"]), ["S"]);
}

/// The word is no clause where it is a name.
#[test]
fn clone_as_a_name() {
    let s = Session::new();
    s.run("create table clone (clone int)");
    s.run("insert into clone values (1)");
    s.run("create table t clone clone");
    s.run("create table l like clone");
    s.run("create or replace table l like clone");
    s.run("create table u (a int, clone int) comment = 'clone'");
    s.run("create table v as select clone from t");
    s.run("create table w as select 1 clone");
    s.run("create or replace table clone clone t");
    assert_eq!(s.rows("select clone from clone"), ["1"]);
    s.run("create table x clone identifier('d.public.t')");
    s.run("create table y /* c */ clone \"D\".public.T");
    assert_eq!(s.rows("select clone from y"), ["1"]);
}

#[test]
fn a_stored_clone_outlives_its_source_and_a_restart() {
    let dir = std::env::temp_dir().join(format!("snowmock-clone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
        let catalog = SqliteStore::open(&dir.join("metadata.sqlite3")).unwrap();
        let files = PartitionStore::local(&dir).unwrap();
        Session::of(Service::with_storage(
            Arc::new(clock),
            Arc::new(catalog),
            files,
        ))
    };
    let first = open();
    for sql in [
        "create database d",
        "create table d.public.s (a int)",
        "insert into d.public.s values (1), (2)",
        "create table d.public.c clone d.public.s",
        "drop table d.public.s",
    ] {
        first.run(sql);
    }
    drop(first);
    assert_eq!(
        open().rows("select a from d.public.c order by a"),
        ["1", "2"]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
