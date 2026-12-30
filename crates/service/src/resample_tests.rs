//! `RESAMPLE` is refused by name (#1463): Snowflake runs it, so it is no syntax
//! error.

use crate::pivot_tests::{check, errors, message, session, table};

#[test]
fn resample_is_refused_by_name() {
    let s = session(&["create table t (a int)", "insert into t values (1), (3)"]);
    for sql in [
        "select * from t resample (using a increment by 1)",
        "select * from t as x RESAMPLE(USING a INCREMENT BY 1) as y order by a",
    ] {
        errors(
            &s,
            &[(
                sql,
                "SNOWMOCK-0001",
                "0A000",
                "RESAMPLE is not supported by snowmock yet",
            )],
        );
    }
    // A view is made, as of any query that can't run here, and says why when read.
    table(
        &s,
        "create view v as select * from t resample (using a increment by 1)",
    );
    let why = message(&s, "select * from v");
    assert!(why.contains("RESAMPLE is not supported"), "{why}");
    // The word alone is a name.
    for sql in [
        "select a from t resample order by a",
        "select a from (select a from t) as resample order by a",
    ] {
        check(&s, sql, "A", &["1", "3"]);
    }
}
