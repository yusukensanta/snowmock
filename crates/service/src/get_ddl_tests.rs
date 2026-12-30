//! `GET_DDL`, compared with what a real Snowflake account answered to the
//! same statements on 2026-12-26 (the names of database and schema changed).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_catalog::MemoryStore;
use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

use crate::{Credentials, RequestedContext, Service};

pub(crate) fn session() -> (Service, String) {
    session_on(Arc::new(MemoryStore::default()))
}

/// [`session`] with a catalog that the test reads or changes itself.
pub(crate) fn session_on(catalog: Arc<MemoryStore>) -> (Service, String) {
    let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
    let service = Service::with_catalog(Arc::new(clock), catalog);
    let user = Credentials {
        account: None,
        user: Some("alice".into()),
    };
    let login = service.login(&user, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let s = (service, token);
    for sql in ["create database d", "create schema d.s", "use schema d.s"] {
        run(&s, sql);
    }
    s
}

pub(crate) fn run((service, token): &(Service, String), sql: &str) {
    service
        .execute(token, sql)
        .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
}

pub(crate) fn ddl((service, token): &(Service, String), args: &str) -> Result<String, SfError> {
    let sql = format!("select get_ddl({args})");
    let result = service.execute(token, &sql).map_err(|e| e.error)?;
    match &result.rows[0][0] {
        Value::Text(text) => Ok(text.clone()),
        Value::Null => Ok("NULL".into()),
        other => panic!("{other:?}"),
    }
}

#[track_caller]
pub(crate) fn check(s: &(Service, String), args: &str, want: &str) {
    match ddl(s, args) {
        Ok(got) => assert_eq!(got, want, "{args}:\n{got}"),
        Err(e) => panic!("{args}: {e}"),
    }
}

/// Running the text where `setup` ran makes an object with the same text.
#[track_caller]
fn round_trip(s: &(Service, String), args: &str, setup: &[&str]) {
    let text = ddl(s, args).unwrap();
    let again = session();
    for sql in setup {
        run(&again, sql);
    }
    // One statement at a time: each ends with a `;` at the end of a line.
    let mut statement = String::new();
    for line in text.split_inclusive('\n') {
        statement.push_str(line);
        if statement.trim_end().ends_with(';') {
            run(&again, &statement);
            statement.clear();
        }
    }
    assert_eq!(ddl(&again, args).unwrap(), text, "{args}");
}

const G1: &str = "create table g1 (id int primary key)";
const G_TWO: &str = "create table \"g two\" (a int, b varchar, primary key (a, b))";

#[test]
fn a_table_with_columns_of_every_kind() {
    let s = session();
    run(
        &s,
        "CREATE TABLE G1 (ID INT NOT NULL AUTOINCREMENT, \"lower Col\" VARCHAR(10) DEFAULT 'a''b' COMMENT 'col ''c''\\nline', \
         N NUMBER(12,3) NOT NULL, T TIMESTAMP_NTZ DEFAULT CURRENT_TIMESTAMP(), I INT IDENTITY(5,2) ORDER, V VARIANT, \
         B BOOLEAN DEFAULT TRUE, F FLOAT DEFAULT 1.5, D DATE, X BINARY(20), O OBJECT, A ARRAY, C CHAR, \
         TZ TIMESTAMP_TZ(3), L TIMESTAMP_LTZ, TM TIME(0), CONSTRAINT PK_G1 PRIMARY KEY (ID), UNIQUE (N, D)) \
         CLUSTER BY (N, TO_DATE(T)) DATA_RETENTION_TIME_IN_DAYS = 0 COMMENT = 'table ''comment'''",
    );
    check(
        &s,
        "'TABLE', 'G1'",
        "create or replace TABLE G1 cluster by (N, TO_DATE(T))(\n\tID NUMBER(38,0) NOT NULL autoincrement start 1 increment 1 noorder,\n\t\"lower Col\" VARCHAR(10) DEFAULT 'a''b' COMMENT 'col ''c''\\nline',\n\tN NUMBER(12,3) NOT NULL,\n\tT TIMESTAMP_NTZ(9) DEFAULT CURRENT_TIMESTAMP(),\n\tI NUMBER(38,0) autoincrement start 5 increment 2 order,\n\tV VARIANT,\n\tB BOOLEAN DEFAULT TRUE,\n\tF FLOAT DEFAULT 1.5,\n\tD DATE,\n\tX BINARY(20),\n\tO OBJECT,\n\tA ARRAY,\n\tC VARCHAR(1),\n\tTZ TIMESTAMP_TZ(3),\n\tL TIMESTAMP_LTZ(9),\n\tTM TIME(0),\n\tunique (N, D),\n\tconstraint PK_G1 primary key (ID)\n)COMMENT='table ''comment'''\n;",
    );
    round_trip(&s, "'TABLE', 'G1'", &[]);
}

#[test]
fn names_that_need_quotes() {
    let s = session();
    run(
        &s,
        "create table \"DATE\" (\"DATE\" date, \"TABLE\" int, \"1A\" int, \"SELECT\" binary, \"USER\" time, \
         \"ROW\" timestamp_ltz(3), \"START\" number(10), \"LEVEL\" double precision, \"A B\" real, \"a\" int, \"Ä\" int, \
         \"ROWS\" int, \"LEFT\" int, \"A\"\"Q\" int)",
    );
    check(
        &s,
        "'table', 'd.s.\"DATE\"'",
        "create or replace TABLE DATE (\n\tDATE DATE,\n\t\"TABLE\" NUMBER(38,0),\n\t\"1A\" NUMBER(38,0),\n\t\"SELECT\" BINARY(8388608),\n\tUSER TIME(9),\n\t\"ROW\" TIMESTAMP_LTZ(3),\n\t\"START\" NUMBER(10,0),\n\tLEVEL FLOAT,\n\t\"A B\" FLOAT,\n\t\"a\" NUMBER(38,0),\n\t\"Ä\" NUMBER(38,0),\n\t\"ROWS\" NUMBER(38,0),\n\tLEFT NUMBER(38,0),\n\t\"A\"\"Q\" NUMBER(38,0)\n);",
    );
    round_trip(&s, "'table', '\"DATE\"'", &[]);
}

#[test]
fn defaults_as_snowflake_writes_them() {
    let s = session();
    run(&s, "create sequence sq1 start = 5 increment = 2 order");
    run(
        &s,
        "CREATE TABLE D1 (A TIMESTAMP DEFAULT CURRENT_TIMESTAMP, B VARCHAR DEFAULT 'abc'::VARCHAR, \
         C INT DEFAULT d.s.sq1.nextval, D VARCHAR DEFAULT CURRENT_USER(), E DATE DEFAULT current_date, \
         F NUMBER(10,2) DEFAULT (1.5), G VARCHAR DEFAULT concat('a','b'), H BOOLEAN DEFAULT not true, \
         I INT DEFAULT 2*(3+4), M INT DEFAULT ABS(-1)+1, N VARCHAR DEFAULT 'a\\\\b\\nc', \
         O INT AUTOINCREMENT (10, -1) NOORDER, P NUMBER DEFAULT 007, R VARIANT DEFAULT NULL, \
         S INT DEFAULT 1+2, U INT DEFAULT -5, W DATE DEFAULT '2020-01-01'::DATE, \
         Y VARCHAR DEFAULT UPPER('a') || 'b')",
    );
    check(
        &s,
        "'table', 'd1'",
        "create or replace TABLE D1 (\n\tA TIMESTAMP_NTZ(9) DEFAULT CURRENT_TIMESTAMP(),\n\tB VARCHAR(16777216) DEFAULT 'abc',\n\tC NUMBER(38,0) DEFAULT D.S.SQ1.NEXTVAL,\n\tD VARCHAR(16777216) DEFAULT CURRENT_USER(),\n\tE DATE DEFAULT CURRENT_DATE(),\n\tF NUMBER(10,2) DEFAULT 1.5,\n\tG VARCHAR(16777216) DEFAULT CONCAT('a', 'b'),\n\tH BOOLEAN DEFAULT NOT(TRUE),\n\tI NUMBER(38,0) DEFAULT 2 * (3 + 4),\n\tM NUMBER(38,0) DEFAULT (ABS(-1)) + 1,\n\tN VARCHAR(16777216) DEFAULT 'a\\\\b\nc',\n\tO NUMBER(38,0) autoincrement start 10 increment -1 noorder,\n\tP NUMBER(38,0) DEFAULT 7,\n\tR VARIANT,\n\tS NUMBER(38,0) DEFAULT 1 + 2,\n\tU NUMBER(38,0) DEFAULT -5,\n\tW DATE DEFAULT CAST('2020-01-01' AS DATE),\n\tY VARCHAR(16777216) DEFAULT (UPPER('a')) || 'b'\n);",
    );
    round_trip(&s, "'table', 'd1'", &["create sequence sq1"]);
}

#[test]
fn keys() {
    let s = session();
    run(&s, "create table g1 (id int primary key)");
    run(
        &s,
        "create table \"g two\" (a int, b varchar, primary key (a, b))",
    );
    run(
        &s,
        "CREATE TRANSIENT TABLE G5 (A INT, B VARCHAR, C INT, D INT, \
         FOREIGN KEY (A, B) REFERENCES \"g two\"(A, B), \
         FOREIGN KEY (C) REFERENCES G1(ID) ON DELETE CASCADE, \
         CONSTRAINT \"fk d\" FOREIGN KEY (D) REFERENCES G1 RELY, \
         UNIQUE (A) RELY COMMENT 'u', CONSTRAINT P PRIMARY KEY (C) NOT ENFORCED RELY, \
         CONSTRAINT FB FOREIGN KEY (D) REFERENCES G1(ID) DEFERRABLE)",
    );
    check(
        &s,
        "'table', 'g5'",
        "create or replace TRANSIENT TABLE G5 (\n\tA NUMBER(38,0),\n\tB VARCHAR(16777216),\n\tC NUMBER(38,0) NOT NULL,\n\tD NUMBER(38,0),\n\tunique (A) rely ,\n\tconstraint P primary key (C) rely ,\n\tforeign key (A, B) references D.S.\"g two\"(A,B),\n\tconstraint \"fk d\" foreign key (D) references D.S.G1(ID) rely \n);",
    );
    round_trip(&s, "'table', 'g5'", &[G1, G_TWO]);
}

#[test]
fn clustering_as_written_and_full_names() {
    let s = session();
    run(
        &s,
        "create table g4 (a int, b int, c varchar(5) comment 'back\\\\slash\\ttab') cluster by (a, b + 1) comment = 'x\\ny'",
    );
    check(
        &s,
        "'table', 'g4', true",
        "create or replace TABLE D.S.G4 cluster by (a, b + 1)(\n\tA NUMBER(38,0),\n\tB NUMBER(38,0),\n\tC VARCHAR(5) COMMENT 'back\\\\slash\\ttab'\n)COMMENT='x\\ny'\n;",
    );
}

#[test]
fn views() {
    let s = session();
    run(&s, "create table g1 (id int, n int)");
    run(
        &s,
        "CREATE OR REPLACE SECURE VIEW V1 (x COMMENT 'cx', \"y z\") COMMENT = 'view ''c''' AS\n  SELECT ID, N -- c\n  FROM D.S.G1 ;",
    );
    let v1 = "create or replace secure view V1(\n\tX COMMENT 'cx',\n\t\"y z\"\n) COMMENT='view ''c'''\n as\n  SELECT ID, N -- c\n  FROM D.S.G1 ;";
    check(&s, "'VIEW', 'V1'", v1);
    check(&s, "'TABLE', 'V1'", v1);
    run(
        &s,
        "create view v2 as select 1 as a\nunion all\n\tselect 2;\n",
    );
    check(
        &s,
        "'view', 'v2'",
        "create or replace view V2(\n\tA\n) as select 1 as a\nunion all\n\tselect 2;",
    );
    run(
        &s,
        "/* a */ create view if not exists d.s.v3 as -- b\nwith x as (select 1 a) select * from x -- tail",
    );
    check(
        &s,
        "'view', 'v3'",
        "create or replace view V3(\n\tA\n) as -- b\nwith x as (select 1 a) select * from x -- tail\n;",
    );
    run(
        &s,
        "create view \"v four\" (a comment 'back\\\\s\\nl') as select 1",
    );
    check(
        &s,
        "'VIEW', '\"v four\"', TRUE",
        "create or replace view D.S.\"v four\"(\n\tA COMMENT 'back\\\\s\\nl'\n) as select 1;",
    );
    check(
        &s,
        "'view', 'g1'",
        "create or replace TABLE G1 (\n\tID NUMBER(38,0),\n\tN NUMBER(38,0)\n);",
    );
}

#[test]
fn sequences_and_file_formats() {
    let s = session();
    run(
        &s,
        "create sequence sq1 start = 5 increment = 2 order comment = 's''c'",
    );
    run(&s, "create sequence sq2");
    check(
        &s,
        "'SEQUENCE', 'SQ1'",
        "create or replace sequence SQ1 start with 5 increment by 2 order;",
    );
    check(
        &s,
        "'sequence', 'sq2'",
        "create or replace sequence SQ2 start with 1 increment by 1 noorder;",
    );
    run(
        &s,
        "create file format ff1 type = csv skip_header = 1 field_delimiter = '|' comment = 'ff'",
    );
    check(
        &s,
        "'FILE_FORMAT', 'd.s.ff1', true",
        "CREATE OR REPLACE FILE FORMAT D.S.FF1\n\tFIELD_DELIMITER = '|'\n\tSKIP_HEADER = 1\nCOMMENT='ff'\n;",
    );
    run(
        &s,
        "create file format ff2 type = json strip_outer_array = true compression = gzip",
    );
    check(
        &s,
        "'file_format', 'ff2'",
        "CREATE OR REPLACE FILE FORMAT FF2\n\tTYPE = JSON\n\tNULL_IF = ()\n\tCOMPRESSION = GZIP\n\tSTRIP_OUTER_ARRAY = TRUE\n;",
    );
    run(
        &s,
        "CREATE FILE FORMAT FF3 COMPRESSION = GZIP RECORD_DELIMITER = '\\n' FIELD_DELIMITER = '\\t' FILE_EXTENSION = 'x' \
         PARSE_HEADER = TRUE DATE_FORMAT = 'YYYY' BINARY_FORMAT = BASE64 ESCAPE = '\\\\' ESCAPE_UNENCLOSED_FIELD = NONE \
         TRIM_SPACE = TRUE FIELD_OPTIONALLY_ENCLOSED_BY = '\"' NULL_IF = ('a', 'b') \
         ERROR_ON_COLUMN_COUNT_MISMATCH = FALSE ENCODING = 'UTF16' SKIP_BLANK_LINES = TRUE",
    );
    check(
        &s,
        "'file_format', 'ff3'",
        "CREATE OR REPLACE FILE FORMAT FF3\n\tFIELD_DELIMITER = '\\t'\n\tFILE_EXTENSION = 'x'\n\tPARSE_HEADER = TRUE\n\tDATE_FORMAT = 'YYYY'\n\tBINARY_FORMAT = 'BASE64'\n\tESCAPE = '\\\\'\n\tESCAPE_UNENCLOSED_FIELD = 'NONE'\n\tTRIM_SPACE = TRUE\n\tFIELD_OPTIONALLY_ENCLOSED_BY = '\\\"'\n\tNULL_IF = ('a', 'b')\n\tCOMPRESSION = GZIP\n\tERROR_ON_COLUMN_COUNT_MISMATCH = FALSE\n\tSKIP_BLANK_LINES = TRUE\n\tENCODING = 'UTF16'\n;",
    );
    run(&s, "create file format ff4 null_if = ('b''c')");
    let err = ddl(&s, "'file_format', 'ff4'").unwrap_err();
    assert!(err.message.contains("NULL_IF"), "{}", err.message);
    for args in [
        "'file_format', 'ff1'",
        "'file_format', 'ff2'",
        "'file_format', 'ff3'",
        "'sequence', 'sq1'",
    ] {
        round_trip(&s, args, &[]);
    }
}

#[test]
fn schemas_and_databases() {
    let s = session();
    run(&s, "create schema d.e comment = 'sch ''c'''");
    check(
        &s,
        "'schema', 'd.e'",
        "create or replace schema E COMMENT='sch ''c''';\n",
    );
    check(
        &s,
        "'SCHEMA', 'D.E', true",
        "create or replace schema D.E COMMENT='sch ''c''';\n",
    );
    run(&s, "create transient schema d.t");
    run(&s, "create table d.t.zz (a int primary key)");
    run(&s, "create table d.t.aa (a int references d.t.zz(a))");
    run(&s, "create view d.t.v1 as select * from d.t.zz");
    run(&s, "create stage d.t.st");
    run(&s, "create temporary table d.t.tmp (a int)");
    run(&s, "create sequence d.t.sq");
    let t = "create or replace transient schema T;\n\n\
             create or replace sequence SQ start with 1 increment by 1 noorder;\n\
             create or replace TEMPORARY TABLE TMP (\n\tA NUMBER(38,0)\n);\n\
             create or replace TRANSIENT TABLE AA (\n\tA NUMBER(38,0),\n\tforeign key (A) references D.T.ZZ(A)\n);\n\
             create or replace TRANSIENT TABLE ZZ (\n\tA NUMBER(38,0) NOT NULL,\n\tprimary key (A)\n);\n\
             create or replace view V1(\n\tA\n) as select * from d.t.zz;";
    check(&s, "'schema', 't'", t);
    run(&s, "drop schema d.public");
    run(&s, "drop schema d.s");
    let database = format!(
        "create or replace database D;\n\ncreate or replace schema E COMMENT='sch ''c''';\n\n{t}"
    );
    check(&s, "'database', 'd'", &database);
    // Running it makes the same schema.
    round_trip(&s, "'schema', 'd.e'", &[]);
    // The tables are in name order, so a key can't point to a later one.
    for sql in [
        "create schema d.r comment = 'r'",
        "create table d.r.aa (a int primary key)",
        "create table d.r.zz (a int references d.r.aa(a))",
        "create view d.r.v as select a from d.r.zz",
        "create sequence d.r.sq",
        "create file format d.r.ff type = csv",
    ] {
        run(&s, sql);
    }
    round_trip(&s, "'schema', 'd.r'", &[]);
}

#[test]
fn comments_that_alter_view_wrote() {
    let s = session();
    run(&s, "create view v (a comment 'old') as select 1 a");
    run(&s, "alter view v alter column a comment 'new'");
    check(
        &s,
        "'view', 'v'",
        "create or replace view V(\n\tA COMMENT 'new'\n) as select 1 a;",
    );
}

#[test]
fn words_that_a_column_can_be_named() {
    let s = session();
    let words = [
        "ACCOUNT",
        "CASE",
        "CAST",
        "CONNECTION",
        "CROSS",
        "DATABASE",
        "FALSE",
        "FULL",
        "GSCLUSTER",
        "INNER",
        "ISSUE",
        "JOIN",
        "LATERAL",
        "NATURAL",
        "ORGANIZATION",
        "RIGHT",
        "TRUE",
        "TRY_CAST",
        "USING",
        "VIEW",
        "WHEN",
        "WINDOW",
        "PIVOT",
        "LIMIT",
        "ASOF",
        "PRIMARY",
        "FOREIGN",
        "CONSTRAINT",
        "UNIQUE",
    ];
    let columns: Vec<String> = words.iter().map(|w| format!("\"{w}\" int")).collect();
    run(&s, &format!("create table w ({})", columns.join(", ")));
    round_trip(&s, "'table', 'w'", &[]);
}

/// Recorded: a clone has the source's comment unless it gets one, and can be
/// transient.
#[test]
fn a_cloned_schema() {
    let s = session();
    run(&s, "create schema d.src comment = 'source'");
    run(&s, "create table d.src.t (a int)");
    let table = "create or replace TABLE T (\n\tA NUMBER(38,0)\n);";
    run(&s, "create schema d.one clone d.src");
    check(
        &s,
        "'schema', 'd.one'",
        &format!("create or replace schema ONE COMMENT='source';\n\n{table}"),
    );
    run(&s, "create schema d.two clone d.src comment = 'new'");
    check(
        &s,
        "'schema', 'd.two'",
        &format!("create or replace schema TWO COMMENT='new';\n\n{table}"),
    );
    run(&s, "create transient schema d.three clone d.src");
    let transient = table.replace("TABLE", "TRANSIENT TABLE");
    check(
        &s,
        "'schema', 'd.three'",
        &format!("create or replace transient schema THREE COMMENT='source';\n\n{transient}"),
    );
}

/// Recorded on 2026-12-30 (#730).
#[test]
fn a_temporary_file_format() {
    let s = session();
    run(
        &s,
        "create temporary file format tff type = csv skip_header = 1 comment = 'c'",
    );
    run(&s, "create temp file format tff2 type = json");
    check(
        &s,
        "'file_format', 'tff'",
        "CREATE OR REPLACE TEMPORARY FILE FORMAT TFF\n\tSKIP_HEADER = 1\nCOMMENT='c'\n;",
    );
    check(
        &s,
        "'file_format', 'tff2'",
        "CREATE OR REPLACE TEMPORARY FILE FORMAT TFF2\n\tTYPE = JSON\n\tNULL_IF = ()\n;",
    );
    round_trip(&s, "'file_format', 'tff'", &[]);
    // Where it goes in the text of its schema isn't recorded.
    let err = ddl(&s, "'schema', 's'").unwrap_err();
    assert!(err.message.contains("TEMPORARY"), "{}", err.message);
}

#[test]
fn what_is_refused() {
    let s = session();
    for (args, message) in [
        ("'table', 'nope'", "Table 'D.S.NOPE' does not exist"),
        ("'view', 'nope'", "View 'D.S.NOPE' does not exist"),
        ("'sequence', 'nope'", "Sequence 'D.S.NOPE' does not exist"),
        ("'schema', 'd.nope'", "Schema 'D.NOPE' does not exist"),
        ("'database', 'nope'", "Database 'NOPE' does not exist"),
        ("'stage', 'x'", "Stage 'D.S.X' does not exist"),
        ("'tables', 'x'", "Invalid object type: 'TABLES'"),
        ("'table', 'a.b.c.d'", "does not exist"),
    ] {
        let err = ddl(&s, args).unwrap_err();
        assert!(err.message.contains(message), "{args}: {}", err.message);
    }
    check(&s, "'table', null", "NULL");
    // What a schema holds and can't be written makes the whole of it refused.
    run(&s, "create tag k propagate = on_dependency");
    let err = ddl(&s, "'schema', 's'").unwrap_err();
    assert!(err.message.contains("PROPAGATE"), "{}", err.message);
    run(&s, "drop tag k");
    run(
        &s,
        "create alert k schedule = '1 minute' if (exists (select 1)) then select 1",
    );
    let err = ddl(&s, "'schema', 's'").unwrap_err();
    assert!(err.message.contains("ALERT"), "{}", err.message);
}

/// Recorded on 2026-12-27 (#730): `LINEAR` stays where the statement wrote it.
#[test]
fn a_clustering_key_keeps_a_written_linear() {
    let s = session();
    for sql in [
        "create table t1 (a int, b int) cluster by linear (a, b)",
        "create table t2 (a int, b int)",
        "alter table t2 cluster by LINEAR(b)",
        "create table t3 like t1",
        "create table t4 clone t1",
        "create table t5 (a int, b int) cluster by (a, b)",
    ] {
        run(&s, sql);
    }
    let text = |name: &str, cluster: &str| {
        format!(
            "create or replace TABLE {name} cluster by {cluster}(\n\tA NUMBER(38,0),\n\tB NUMBER(38,0)\n);"
        )
    };
    for (name, cluster) in [
        ("T1", "linear (a, b)"),
        ("T2", "LINEAR(b)"),
        ("T3", "linear (a, b)"),
        ("T4", "linear (a, b)"),
        ("T5", "(a, b)"),
    ] {
        check(&s, &format!("'table', '{name}'"), &text(name, cluster));
    }
    // The key is replaced by one without the word.
    run(&s, "alter table t2 cluster by (a)");
    check(&s, "'table', 't2'", &text("T2", "(a)"));
    round_trip(&s, "'table', 't1'", &[]);
}

/// Recorded on 2026-12-27 (#730): there is no text of a stage. One that isn't
/// there is missing, and one that is there is no type that `GET_DDL` has.
#[test]
fn a_stage_has_no_text() {
    let s = session();
    run(&s, "create stage sg");
    for (args, code, state, message) in [
        (
            "'stage', 'sg'",
            "002030",
            "42601",
            "Invalid object type: 'STAGE'",
        ),
        (
            "'STAGE', 'd.s.nope'",
            "002003",
            "02000",
            "Stage 'D.S.NOPE' does not exist or not authorized.",
        ),
        (
            "'external table', 'x'",
            "002030",
            "42601",
            "Invalid object type: 'EXTERNAL TABLE'",
        ),
    ] {
        let err = ddl(&s, args).unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            (code, state),
            "{args}"
        );
        assert!(err.message.ends_with(message), "{args}: {}", err.message);
    }
    // A name that is none is missing, not an internal error.
    for name in ["", "a.b.c.d", "\"x", "d..sg"] {
        let err = ddl(&s, &format!("'stage', '{name}'")).unwrap_err();
        assert_eq!(err.code, "002003", "{name}: {err}");
    }
}

/// Recorded on 2026-12-28: a foreign key goes with the key or table that it
/// referred to, and doesn't come back.
#[test]
fn a_foreign_key_goes_with_what_it_referred_to() {
    let s = session();
    run(&s, "create table pa (id int primary key, u int unique)");
    run(
        &s,
        "create table ch (a int references pa(id), b int references pa(u))",
    );
    let without = "create or replace TABLE CH (\n\tA NUMBER(38,0),\n\tB NUMBER(38,0),\n\tforeign key (B) references D.S.PA(U)\n);";
    run(&s, "alter table pa drop primary key");
    check(&s, "'table', 'ch'", without);
    run(&s, "alter table pa add primary key (id)");
    check(&s, "'table', 'ch'", without);
    run(&s, "drop table pa");
    check(
        &s,
        "'table', 'ch'",
        "create or replace TABLE CH (\n\tA NUMBER(38,0),\n\tB NUMBER(38,0)\n);",
    );
}

/// Recorded on 2026-12-28: conversions and conditionals are written as
/// Snowflake's own forms of them.
#[test]
fn defaults_that_snowflake_rewrites() {
    for (ty, default, want) in [
        ("int", "iff(1 = 1, 2, 3)", "IFF(1 = 1, 2, 3)"),
        (
            "int",
            "iff(1>0 and 2>1, coalesce(1,2), 3)",
            "IFF((1 > 0) AND (2 > 1), IFNULL(1, 2), 3)",
        ),
        ("int", "decode(1,1,2,3)", "DECODE(1, 1, 2, 3)"),
        ("int", "coalesce(1,2,3)", "IFNULL(1, IFNULL(2, 3))"),
        ("int", "nvl2(1,2,3)", "IFF(1 IS NOT NULL, 2, 3)"),
        (
            "date",
            "to_date('2026-01-01')",
            "CAST('2026-01-01' AS DATE)",
        ),
        (
            "date",
            "to_date('01/02/2026','MM/DD/YYYY')",
            "TO_DATE('01/02/2026', 'MM/DD/YYYY')",
        ),
        ("time", "to_time('01:02:03')", "CAST('01:02:03' AS TIME(9))"),
        (
            "timestamp_ntz",
            "to_timestamp('2026-01-01')",
            "CAST('2026-01-01' AS TIMESTAMP_NTZ(9))",
        ),
        (
            "timestamp_ntz",
            "to_timestamp_ntz('2026-01-01')",
            "CAST('2026-01-01' AS TIMESTAMP_NTZ(9))",
        ),
        ("varchar", "to_char(5)", "CAST(5 AS VARCHAR)"),
        ("varchar", "to_char(5,'99')", "TO_CHAR(5, '99')"),
        ("varchar", "to_varchar('x')", "'x'"),
        (
            "varchar",
            "to_char(current_date())",
            "CAST(CURRENT_DATE() AS VARCHAR)",
        ),
        (
            "number(10,2)",
            "to_number('5',10,2)",
            "TO_NUMBER('5', 10, 2)",
        ),
        ("number(38,5)", "to_decimal('5')", "TO_NUMBER('5')"),
        ("float", "to_double('5')", "CAST('5' AS FLOAT)"),
        ("boolean", "to_boolean('true')", "CAST('true' AS BOOLEAN)"),
        ("variant", "to_variant(1)", "CAST(1 AS VARIANT)"),
    ] {
        let s = session();
        run(&s, &format!("create table d1 (a {ty} default {default})"));
        let text = ddl(&s, "'table', 'd1'").unwrap();
        assert!(
            text.contains(&format!(" DEFAULT {want}\n")),
            "{default}:\n{text}"
        );
        // The text runs, and a row gets the same value from both.
        let again = session();
        run(&again, &text);
        assert_eq!(ddl(&again, "'table', 'd1'").unwrap(), text, "{default}");
        // The same value, or the same error.
        let value = |(service, token): &(Service, String)| {
            let run = |sql| service.execute(token, sql).map_err(|e| e.error.code);
            run("insert into d1 values (default)")?;
            let rows = run("select a::varchar from d1")?;
            Ok::<_, String>(format!("{:?}", rows.rows))
        };
        assert_eq!(value(&again), value(&s), "{default}");
    }
}

/// Where the rewritten form would mean something else, or couldn't be read,
/// the default stays as written.
#[test]
fn defaults_that_a_rewrite_would_change_stay() {
    let many = vec!["1"; 60].join(",");
    for (ty, default) in [
        ("timestamp_ntz", "to_timestamp(to_double('5'))".to_string()),
        ("int", format!("coalesce({many})")),
    ] {
        let s = session();
        run(&s, &format!("create table d1 (a {ty} default {default})"));
        let text = ddl(&s, "'table', 'd1'").unwrap();
        assert!(
            !text.contains("CAST(CAST") || default.contains("cast"),
            "{text}"
        );
        assert!(!text.contains("IFNULL"), "{text}");
        run(&session(), &text);
    }
    // Still a number made into text.
    let s = session();
    run(&s, "create table d2 (a varchar default to_char('5' + 1))");
    let text = ddl(&s, "'table', 'd2'").unwrap();
    assert!(text.contains("DEFAULT CAST('5' + 1 AS VARCHAR)"), "{text}");
}
