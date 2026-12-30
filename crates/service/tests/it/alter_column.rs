//! `ALTER TABLE … ALTER COLUMN`, as Alembic writes it (#871). Snowflake's
//! answers are recorded (2026-12-26).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, RequestedContext, Service};

struct Session(Service, String);

impl Session {
    fn new() -> Self {
        let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
            0,
        ))));
        let credentials = Credentials {
            account: Some("acme".into()),
            user: Some("tester".into()),
        };
        let token = svc
            .login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token;
        let session = Self(svc, token);
        for sql in [
            "create database d",
            "create table b (id int primary key, m number(10,2), s varchar(10), d date, \
             f float, i int identity, c char(3))",
            "insert into b (id, m, s, d, f) values (1, 12345.67, 'abc', '2024-01-01', 1.5)",
        ] {
            session.rows(sql);
        }
        session
    }

    /// The rows, each as its values between commas.
    fn rows(&self, sql: &str) -> Vec<String> {
        let out = match self.0.execute(&self.1, sql) {
            Ok(out) => out,
            Err(e) => panic!("{sql}: {}", e.error),
        };
        let text = |v: &Value| match v {
            Value::Null => "-".to_string(),
            Value::Text(t) => t.clone(),
            Value::Number { unscaled, scale } => format!("{unscaled}e-{scale}"),
            v => format!("{v:?}"),
        };
        out.rows
            .iter()
            .map(|r| r.iter().map(text).collect::<Vec<_>>().join(","))
            .collect()
    }

    fn status(&self, alter: &str) -> String {
        self.rows(&format!("alter table b {alter}")).remove(0)
    }

    fn error(&self, sql: &str) -> (String, String) {
        let error = self
            .0
            .execute(&self.1, sql)
            .err()
            .unwrap_or_else(|| panic!("{sql} ran"));
        (error.error.code.clone(), error.error.message)
    }

    /// The type and whether NULL is allowed, by column.
    fn columns(&self) -> Vec<String> {
        self.rows("desc table b")
            .iter()
            .map(|r| {
                // The comma of `NUMBER(10,2)` is not one between values.
                let r = r.replace("10,2)", "10;2)");
                let v: Vec<&str> = r.split(',').collect();
                format!("{} {} {}", v[0], v[1], v[3])
            })
            .collect()
    }
}

const DONE: &str = "Statement executed successfully.";

#[test]
fn not_null_is_set_and_dropped() {
    let s = Session::new();
    assert_eq!(s.status("alter column m set not null"), DONE);
    assert_eq!(
        s.status("alter column m set not null"),
        "Not null constraint already exists for column 'M'"
    );
    assert_eq!(
        s.status("alter column f drop not null"),
        "Not null constraint does not exist for column 'F'"
    );
    assert_eq!(s.status("modify column m drop not null"), DONE);
    assert_eq!(s.status("alter column id drop not null"), DONE);
    assert_eq!(
        s.error("alter table b alter column c set not null"),
        (
            "001471".into(),
            "SQL compilation error:\nColumn 'C' contains null values. Not null constraint cannot be added.\n".into()
        )
    );
    // Nothing of a statement that fails is kept.
    s.error("alter table b alter m set not null, c set not null");
    assert_eq!(s.columns()[1], "M NUMBER(10;2) Y");
    s.rows("insert into b (id) values (2)");
    assert_eq!(s.rows("select count(*) from b"), ["2e-0"]);
}

/// Recorded 2026-12-28 (#1195).
#[test]
fn changes_of_one_column_in_one_statement() {
    let s = Session::new();
    assert_eq!(
        s.status("alter column m set not null, column m comment 'a'"),
        DONE
    );
    assert_eq!(s.columns()[1], "M NUMBER(10;2) N");
    assert_eq!(
        s.status("alter s comment 'a', s comment 'b', s varchar(20), s not null"),
        DONE
    );
    assert_eq!(s.columns()[2], "S VARCHAR(20) N");
    let comment = "select comment from information_schema.columns \
                   where table_name = 'B' and column_name = 'S'";
    assert_eq!(s.rows(comment), ["b"]);
    s.status("alter s comment 'c', s unset comment");
    assert_eq!(s.rows(comment), ["-"]);
    // The status is that of the last change with nothing to do.
    assert_eq!(
        s.status("alter column f drop not null, column f comment 'a'"),
        "Not null constraint does not exist for column 'F'"
    );
    assert_eq!(
        s.status("alter column f drop not null, column d drop default"),
        "Default constraint does not exist for column 'D'"
    );
    // Also when a later change does something (`S` is NOT NULL).
    assert_eq!(
        s.status("alter column f drop not null, column s drop not null"),
        "Not null constraint does not exist for column 'F'"
    );
    // Nothing of a statement that fails is kept.
    s.rows("insert into b (id, m, c) values (9, 1, null)");
    let failed = "alter table b alter c comment 'x', c set not null";
    assert_eq!(s.error(failed).0, "001471");
    let of_c = comment.replace("'S'", "'C'");
    assert_eq!(s.rows(&of_c), ["-"]);
    for twice in [
        "alter column m set not null, column m drop not null",
        "alter column d drop default, column d drop default",
        "alter column s varchar(30), column s varchar(25)",
    ] {
        assert_eq!(
            s.error(&format!("alter table b {twice}")).0,
            "SNOWMOCK-0001",
            "{twice}"
        );
    }
}

#[test]
fn types_grow() {
    let s = Session::new();
    assert_eq!(
        s.status("modify column s varchar(40), m not null, d set data type date"),
        DONE
    );
    assert_eq!(s.status("alter column m set data type decimal(12,2)"), DONE);
    assert_eq!(s.status("alter (s type string, i type number(20,0))"), DONE);
    s.rows("insert into b (id, m, s) values (2, 1234567890.12, 'a long text of more than ten')");
    assert_eq!(
        s.rows("select m, s from b order by id"),
        [
            "1234567e-2,abc",
            "123456789012e-2,a long text of more than ten"
        ]
    );
    assert_eq!(s.rows("select count(*) from b where m > 20000"), ["1e-0"]);
}

#[test]
fn other_changes_of_a_type_are_refused() {
    let s = Session::new();
    s.rows("alter table b alter column m set data type number(12,2)");
    let cannot = "SQL compilation error: cannot change column";
    for (alter, code, message) in [
        (
            "s type varchar(5)",
            "040050",
            "S from type VARCHAR(10) to VARCHAR(5) because reducing the byte-length of a varchar is not supported.",
        ),
        (
            "m type number(6,2)",
            "040051",
            "M from type NUMBER(12,2) to NUMBER(6,2) because some existing values cannot be represented using precision 6 instead of precision 12.",
        ),
        (
            "m type number(12,3)",
            "040052",
            "M from type NUMBER(12,2) to NUMBER(12,3) because changing the scale of a number is not supported.",
        ),
        (
            "d type varchar(20)",
            "002108",
            "D from type DATE to VARCHAR(20)",
        ),
        (
            "d type timestamp",
            "002108",
            "D from type DATE to TIMESTAMP_NTZ(9)",
        ),
        (
            "f type number(10,2)",
            "002108",
            "F from type FLOAT to NUMBER(10,2)",
        ),
        (
            "id type varchar(5)",
            "002108",
            "ID from type NUMBER(38,0) to VARCHAR(5)",
        ),
    ] {
        assert_eq!(
            s.error(&format!("alter table b alter column {alter}")),
            (code.to_string(), format!("{cannot} {message}\n")),
            "{alter}"
        );
    }
    // Lowered to what all values fit.
    assert_eq!(s.status("alter column m type number(7,2)"), DONE);
    assert_eq!(s.rows("select m from b"), ["1234567e-2"]);
    assert_eq!(
        s.error("alter table b alter column nope drop not null").0,
        "000904"
    );
    for wrong in [
        "alter table b alter (s data type string)",
        "alter table b alter column s set data type varchar(40) not null",
        "alter table b alter column s type varchar(40",
        "alter table b alter column s type varchar(40)))",
    ] {
        assert_eq!(s.error(wrong).0, "001003", "{wrong}");
    }
}

#[test]
fn defaults_are_dropped_and_not_set() {
    let s = Session::new();
    s.rows("create table e (a int)");
    s.rows("alter table e add column n int default 7");
    s.rows("insert into e (a) values (1)");
    assert_eq!(s.rows("alter table e alter column n drop default"), [DONE]);
    assert_eq!(
        s.rows("alter table e alter column n drop default"),
        ["Default constraint does not exist for column 'N'"]
    );
    s.rows("insert into e (a) values (2)");
    assert_eq!(s.rows("select n from e order by a"), ["7e-0", "-"]);
    // Added to a table that had rows, with a default or without one.
    s.rows("alter table b add column n int default 7");
    s.rows("alter table b add column g int");
    s.rows("delete from b");
    for column in ["N", "G"] {
        assert_eq!(
            s.error(&format!("alter table b alter column {column} drop default")),
            (
                "001484".into(),
                format!(
                    "Dropping default value is not allowed for column '{column}' because the column was added after table was created."
                )
            )
        );
    }
    assert_eq!(
        s.error("alter table b alter column f set default 1"),
        (
            "000002".into(),
            "Unsupported feature 'Alter Column Set Default'.".into()
        )
    );
}

/// snowmock has no isolation between transactions, so a `ROLLBACK` can bring a
/// NULL back into a column that another session has made `NOT NULL` since.
/// Queries find it all the same.
#[test]
fn a_null_that_comes_back_is_still_found() {
    let s = Session::new();
    let other = {
        let credentials = Credentials {
            account: Some("acme".into()),
            user: Some("tester".into()),
        };
        let login = s.0.login(&credentials, &RequestedContext::default());
        login.unwrap().session_token
    };
    s.rows("create table t (a int)");
    s.rows("insert into t values (null), (1)");
    for sql in [
        "use schema d.public",
        "begin",
        "delete from t where a is null",
    ] {
        s.0.execute(&other, sql).ok().unwrap();
    }
    s.rows("alter table t alter a set not null");
    s.0.execute(&other, "rollback").ok().unwrap();
    assert_eq!(s.rows("select count(*) from t where a is null"), ["1e-0"]);
    assert_eq!(s.rows("select a from t order by a"), ["1e-0", "-"]);
}

#[test]
fn a_default_that_may_be_null_counts_as_null() {
    let s = Session::new();
    s.rows("alter table b add column n int default (null)");
    assert_eq!(
        s.error("alter table b alter column n set not null").0,
        "001471"
    );
    s.rows("alter table b add column k int default 3");
    assert_eq!(s.status("alter column k set not null"), DONE);
}

/// Recorded 2026-12-30: no part of a time or a binary type changes.
#[test]
fn the_scale_of_a_time_and_the_length_of_a_binary_stay() {
    let s = Session::new();
    s.rows("create table p (t time(3), b binary(10), ts timestamp_ntz(3))");
    for (alter, change) in [
        ("t type time(9)", "T from type TIME(3) to TIME(9)"),
        ("t type time(0)", "T from type TIME(3) to TIME(0)"),
        ("b type binary(20)", "B from type BINARY(10) to BINARY(20)"),
        ("b type binary(5)", "B from type BINARY(10) to BINARY(5)"),
        (
            "ts type timestamp_ntz(9)",
            "TS from type TIMESTAMP_NTZ(3) to TIMESTAMP_NTZ(9)",
        ),
    ] {
        assert_eq!(
            s.error(&format!("alter table p alter column {alter}")),
            (
                "002108".into(),
                format!("SQL compilation error: cannot change column {change}\n")
            ),
            "{alter}"
        );
    }
}

/// Recorded 2026-12-30: a column that reads a sequence can get another one;
/// every other `SET DEFAULT` is refused, also with a sequence that isn't there.
#[test]
fn a_sequence_default_can_get_another_sequence() {
    let s = Session::new();
    for sql in [
        "create sequence one",
        "create sequence hundred start = 100",
        "create table q (a int, n int default one.nextval, k int default 1)",
        "insert into q (a) values (1)",
    ] {
        s.rows(sql);
    }
    assert_eq!(
        s.rows("alter table q alter column n set default (hundred.nextval)"),
        [DONE]
    );
    s.rows("insert into q (a) values (2)");
    assert_eq!(s.rows("select n from q order by a"), ["1e-0", "100e-0"]);
    let default = "select column_default from information_schema.columns \
                   where table_name = 'Q' and column_name = 'N'";
    assert_eq!(s.rows(default), ["D.PUBLIC.HUNDRED.NEXTVAL"]);
    for alter in [
        "n set default 5",
        "n set default one.nextval + 1",
        "n set default nothing.nextval",
        "k set default one.nextval",
        "a set default one.nextval",
    ] {
        assert_eq!(
            s.error(&format!("alter table q alter column {alter}")).0,
            "000002",
            "{alter}"
        );
    }
    assert_eq!(s.rows(default), ["D.PUBLIC.HUNDRED.NEXTVAL"]);
    for more in ["not null", "comment 'c'", "drop not null"] {
        let alter = format!("alter table q alter column n set default one.nextval {more}");
        assert_eq!(s.error(&alter).0, "000002", "{alter}");
    }
    // A quote in a quoted name is not read as another name.
    s.rows(r#"create sequence "a""b" start = 7"#);
    s.rows(r#"create sequence "a""""b" start = 9"#);
    s.rows(r#"alter table q alter column n set default "a""""b".nextval"#);
    s.rows("insert into q (a) values (3)");
    assert_eq!(s.rows("select n from q where a = 3"), ["9e-0"]);
}

/// Recorded 2026-12-30: the rows from before an added column count with its
/// default.
#[test]
fn the_precision_of_an_added_column_is_lowered_by_its_default() {
    let s = Session::new();
    s.rows("alter table b add column n number(10,0) default 500, g number(10,2) default -5.5");
    let (code, message) = s.error("alter table b alter column n type number(2,0)");
    assert_eq!(code, "040051", "{message}");
    assert_eq!(s.status("alter column n type number(3,0)"), DONE);
    assert_eq!(s.status("alter column g type number(3,2)"), DONE);
    assert_eq!(s.rows("select n, g from b"), ["500e-0,-550e-2"]);
}
