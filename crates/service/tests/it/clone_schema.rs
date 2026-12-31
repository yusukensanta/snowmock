//! `CREATE SCHEMA … CLONE` and `CREATE DATABASE … CLONE` (issue #566). The
//! schema form is as recorded on Snowflake, 2026-12-26.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

struct Session {
    svc: Service,
    token: String,
}

impl Session {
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

/// `D.A` with one object of each sort, and `D.PUBLIC.O` outside of it.
fn source() -> Session {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(1_798_200_000_000_000));
    source_of(Session::of(Service::new(Arc::new(clock))))
}

fn source_of(s: Session) -> Session {
    for sql in [
        "create database d",
        "use schema d.public",
        "create table d.public.o (id int primary key)",
        "create schema d.a",
        "create sequence sq start = 100",
        "create table p (id int primary key)",
        "create table t (id int default sq.nextval, pid int references p (id), \
         n int autoincrement order, out int references d.public.o (id))",
        "insert into t (pid) values (1)",
        "create transient table tr (a int)",
        "create view vq comment = 'vc' as select id from d.a.p",
        "create view vu as select id from p",
        "create stage inner_stage",
        "create stage ext url = 's3://nowhere/x/'",
        "create file format ff type = csv",
        "create role r",
        "grant select on table p to role r",
        "grant select on view vu to role r",
        "grant usage on schema d.a to role r",
    ] {
        s.run(sql);
    }
    s
}

#[test]
fn a_schema_clone_has_its_own_objects() {
    let s = source();
    assert_eq!(
        s.status("create schema d.b clone d.a"),
        "Schema B successfully created."
    );
    assert_eq!(s.rows("select current_schema()"), ["B"]);
    assert_eq!(
        s.cells("show tables in schema d.b", &["name", "kind", "rows"]),
        ["P|TABLE|0", "T|TABLE|1", "TR|TRANSIENT|0"]
    );
    assert_eq!(
        s.cells("show views in schema d.b", &["name", "comment"]),
        ["VQ|vc", "VU|"]
    );
    // An internal stage is left out.
    assert_eq!(s.cells("show stages in schema d.b", &["name"]), ["EXT"]);
    assert_eq!(
        s.cells("show file formats in schema d.b", &["name"]),
        ["FF"]
    );
    // The default reads the cloned sequence, which goes on from the source's.
    s.run("insert into d.b.t (pid) values (2)");
    s.run("insert into d.a.t (pid) values (3)");
    assert_eq!(
        s.rows("select id, pid, n from d.b.t order by pid"),
        ["100|1|1", "101|2|2"]
    );
    assert_eq!(
        s.rows("select id, pid, n from d.a.t order by pid"),
        ["100|1|1", "101|3|2"]
    );
    // A key inside the schema points into the clone, one outside stays.
    let mut keys = s.cells(
        "show imported keys in table d.b.t",
        &["pk_schema_name", "pk_table_name"],
    );
    keys.sort();
    assert_eq!(keys, ["B|P", "PUBLIC|O"]);
    // A view keeps its text: a full name still reads the source.
    s.run("insert into d.a.p values (7)");
    s.run("insert into d.b.p values (8)");
    assert_eq!(s.rows("select id from d.b.vq"), ["7"]);
    assert_eq!(s.rows("select id from d.b.vu"), ["8"]);
    // The objects keep their grants, the schema has none of the source's.
    let held = |on: &str| {
        let mut rows = s.cells(
            &format!("show grants on {on}"),
            &["privilege", "grantee_name"],
        );
        rows.retain(|row| !row.starts_with("OWNERSHIP"));
        rows
    };
    assert_eq!(held("table d.b.p"), ["SELECT|R"]);
    assert_eq!(held("view d.b.vu"), ["SELECT|R"]);
    assert_eq!(held("schema d.b"), Vec::<String>::new());
    s.run("drop schema d.a");
    assert_eq!(s.rows("select pid from d.b.t order by pid"), ["1", "2"]);
    assert_eq!(
        s.cells("show imported keys in table d.b.t", &["pk_schema_name"])
            .len(),
        2
    );
}

#[test]
fn names_and_kinds_of_schemas() {
    let s = source();
    s.run("create schema d.b");
    s.run("create table d.b.keep (a int)");
    let (code, _, message) = s.error("create schema d.b clone d.a");
    assert_eq!(code, "002002");
    assert!(
        message.ends_with("Object 'D.B' already exists."),
        "{message}"
    );
    assert_eq!(
        s.code("create schema if not exists d.b clone d.nope"),
        "002003"
    );
    assert_eq!(
        s.code("create or replace schema d.b clone d.nope"),
        "002003"
    );
    assert_eq!(s.code("create schema d.c clone nodb.a"), "002003");
    assert_eq!(
        s.code("create or replace schema d.b clone d.information_schema"),
        "003001"
    );
    assert_eq!(
        s.status("create schema if not exists d.b clone d.a"),
        "B already exists, statement succeeded."
    );
    assert_eq!(s.cells("show tables in schema d.b", &["name"]), ["KEEP"]);
    s.run("create or replace schema d.a clone d.a");
    assert_eq!(s.rows("select pid from d.a.t"), ["1"]);
    s.run("create or replace transient schema d.b clone d.a comment = 'other'");
    assert_eq!(
        s.cells("show tables in schema d.b", &["kind"]),
        ["TRANSIENT"; 3]
    );
    assert_eq!(
        s.cells(
            "show schemas like 'b' in database d",
            &["comment", "options"]
        ),
        ["other|TRANSIENT"]
    );
    assert_eq!(
        s.error("create schema d.c clone d.b"),
        (
            "002120".into(),
            "0A000".into(),
            "SQL compilation error: Transient object cannot be cloned to a permanent object."
                .into()
        )
    );
    s.run("create transient schema d.c clone d.b");
}

#[test]
fn a_database_clone_has_every_schema() {
    let s = source();
    s.run("create table d.public.far (id int default d.a.sq.nextval, p int references d.a.p (id))");
    assert_eq!(
        s.status("create database e clone d"),
        "Database E successfully created."
    );
    assert_eq!(
        s.rows("select current_database(), current_schema()"),
        ["E|PUBLIC"]
    );
    assert_eq!(s.rows("select pid from e.a.t"), ["1"]);
    s.run("insert into e.public.far (p) values (1)");
    assert_eq!(s.rows("select id from e.public.far"), ["101"]);
    s.run("insert into d.a.t (pid) values (2)");
    assert_eq!(s.rows("select id from d.a.t where pid = 2"), ["101"]);
    assert_eq!(
        s.cells(
            "show imported keys in table e.public.far",
            &["pk_database_name", "pk_schema_name"]
        ),
        ["E|A"]
    );
    let grants = s.cells("show grants on schema e.a", &["privilege", "grantee_name"]);
    assert!(grants.contains(&"USAGE|R".to_string()), "{grants:?}");
    assert_eq!(s.code("create database e clone d"), "002002");
    assert_eq!(
        s.code("create database if not exists e clone nope"),
        "002003"
    );
    assert_eq!(
        s.status("create database if not exists e clone d"),
        "E already exists, statement succeeded."
    );
    s.run("create or replace database e clone e");
    assert_eq!(s.rows("select pid from e.a.t"), ["1"]);
}

#[test]
fn what_snowmock_cannot_clone_in_a_schema_is_refused() {
    let s = source();
    for sql in [
        "create schema d.b clone d.a at (offset => -60)",
        "create schema d.b clone d.a comment = 'x' before (offset => -60)",
        "create database e clone d include internal stages",
        "create schema d.b with managed access clone d.a",
    ] {
        assert_eq!(s.code(sql), "SNOWMOCK-0001", "{sql}");
    }
    assert_eq!(s.code("create schema d.b clone"), "001003");
    s.run("create pipe d.a.feed as copy into d.a.p from @d.a.internal");
    assert_eq!(s.code("create schema d.b clone d.a"), "SNOWMOCK-0001");
    assert_eq!(s.code("create database e clone d"), "SNOWMOCK-0001");
    assert_eq!(s.cells("show schemas in database d", &["name"]).len(), 3);
    s.run("create schema clone");
    assert_eq!(s.rows("select current_schema()"), ["CLONE"]);
}

/// Recorded: temporary tables, stages and file formats stay behind, and what a
/// temporary one hides is cloned.
#[test]
fn temporary_objects_stay_behind() {
    let s = source();
    s.run("grant select on table d.a.p to role r");
    s.run("create temporary table d.a.tmp (a int)");
    s.run("create temporary table d.a.p (own int)");
    s.run("create temporary stage d.a.tmp_stage");
    s.run("create temporary file format d.a.tmp_format type = csv");
    s.run("create file format d.a.kept_format type = csv");
    s.run("create temporary file format d.a.kept_format type = json");
    s.run("create schema d.b clone d.a");
    assert_eq!(s.code("select * from d.b.tmp"), "002003");
    assert_eq!(s.code("select own from d.b.p"), "000904");
    let grants = s.cells("show grants on table d.b.p", &["privilege", "grantee_name"]);
    assert!(grants.contains(&"SELECT|R".to_string()), "{grants:?}");
    assert_eq!(
        s.cells("show file formats in schema d.b", &["name"]),
        ["FF", "KEPT_FORMAT"]
    );
    let options = s.cells("desc file format d.b.kept_format", &["property", "value"]);
    assert!(options.contains(&"type|CSV".to_string()), "{options:?}");
    let stages = s.cells("show stages in schema d.b", &["name"]);
    assert!(!stages.contains(&"TMP_STAGE".to_string()), "{stages:?}");
    // The source keeps its own.
    assert_eq!(s.rows("select count(*) from d.a.p"), ["0"]);
}

/// Recorded: tasks, streams and tags are cloned, and what they name inside the
/// schema is the clone's.
#[test]
fn tasks_streams_and_tags_are_cloned() {
    let s = source();
    for sql in [
        "create schema d.other",
        "create table d.other.far (a int)",
        "create task d.a.head schedule = '60 minute' as select 1",
        "create task d.a.tail after d.a.head as select 2",
        "create stream d.a.near on table d.a.p",
        "create stream d.a.away on table d.other.far append_only = true",
        "create tag d.a.label allowed_values 'it''s' comment = 'mine'",
        "create schema d.b clone d.a",
        "drop schema d.a",
    ] {
        s.run(sql);
    }
    assert_eq!(
        s.cells(
            "show tasks in schema d.b",
            &["name", "state", "predecessors"]
        ),
        ["HEAD|suspended|[]", "TAIL|suspended|[\n  \"D.B.HEAD\"\n]"]
    );
    let ddl = |name: &str| s.rows(&format!("select get_ddl('stream', 'd.b.{name}')"));
    assert_eq!(ddl("near"), ["create or replace stream NEAR on table P;"]);
    assert_eq!(
        ddl("away"),
        ["create or replace stream AWAY on table OTHER.FAR append_only = true;"]
    );
    assert_eq!(
        s.cells("show tags in schema d.b", &["name", "comment"]),
        ["LABEL|mine"]
    );
    assert_eq!(
        s.rows("select get_ddl('tag', 'd.b.label')"),
        ["create or replace tag LABEL  allowed_values  'it''s' COMMENT='mine'\n;"]
    );
}

/// What Snowflake does with a stream whose source stays behind isn't recorded.
#[test]
fn a_stream_on_what_stays_behind_is_refused() {
    let s = source();
    s.run("create temporary table d.a.tmp (a int)");
    s.run("create stream d.a.of_tmp on table d.a.tmp");
    assert_eq!(s.code("create schema d.b clone d.a"), "SNOWMOCK-0001");
    s.run("drop stream d.a.of_tmp");
    s.run("create stage d.a.files directory = (enable = true)");
    s.run("create stream d.a.of_files on stage d.a.files");
    assert_eq!(s.code("create schema d.b clone d.a"), "SNOWMOCK-0001");
    assert_eq!(s.cells("show schemas in database d", &["name"]).len(), 3);
}

/// A table is found again by the time it was made, so the tables of one clone
/// can't share it: rows would move to another of them.
#[test]
fn the_tables_of_a_clone_stay_apart() {
    let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    )));
    let s = source_of(Session::of(Service::new(clock.clone())));
    clock.advance_micros(1_000_000);
    s.run("create schema d.b clone d.a");
    s.run("begin");
    s.run("delete from d.b.t");
    let other = Session::login(&s.svc);
    s.svc.execute(&other, "drop table d.b.t").unwrap();
    s.run("rollback");
    assert_eq!(s.rows("select count(*) from d.b.p"), ["0"]);
    assert_eq!(s.rows("select count(*) from d.b.tr"), ["0"]);
}

#[test]
fn a_clone_into_a_transient_database_is_transient() {
    let s = source();
    s.run("create transient database tdb");
    s.run("create schema tdb.b clone d.a");
    assert_eq!(
        s.cells("show tables in schema tdb.b", &["kind"]),
        ["TRANSIENT"; 3]
    );
}

#[test]
fn a_property_written_twice_is_refused() {
    let s = source();
    // Recorded 2026-12-30, #1378.
    for (sql, name) in [
        (
            "create schema d.c clone d.a comment='a' comment='b'",
            "comment",
        ),
        (
            "create or replace transient schema d.c clone d.a COMMENT='a' COMMENT='a';",
            "COMMENT",
        ),
        // Before anything is looked up.
        (
            "create schema d.c clone d.none COMMENT='a' COMMENT='b'",
            "COMMENT",
        ),
        (
            "create schema if not exists d.a clone d.a Comment='a' comment='b' Comment='c'",
            "Comment",
        ),
        (
            "create schema d.c clone d.a data_retention_time_in_days=0 data_retention_time_in_days=0",
            "data_retention_time_in_days",
        ),
    ] {
        let (code, state, message) = s.error(sql);
        assert_eq!(
            (code.as_str(), state.as_str()),
            ("001424", "22023"),
            "{sql}"
        );
        assert_eq!(
            message,
            format!("SQL compilation error:\nduplicate property '{name}';")
        );
    }
    // Once, the retention time stays refused.
    assert_eq!(
        s.code("create schema d.c clone d.a data_retention_time_in_days=0"),
        "SNOWMOCK-0001"
    );
    // Two spellings are taken; here the last counts.
    s.run("create schema d.c clone d.a comment='a' Comment='b'");
    assert_eq!(
        s.cells("show schemas like 'c' in database d", &["comment"]),
        ["b"]
    );
    // A database clone, which was not recorded, keeps the last one too.
    s.run("create database e clone d comment='a' comment='b'");
    assert_eq!(s.cells("show databases like 'e'", &["comment"]), ["b"]);
}
