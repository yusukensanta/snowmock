//! `FROM … RESAMPLE` (#1463). The answers are those of Snowflake (2026-12-30
//! and 2026-12-31).

use crate::pivot_tests::{check, errors, message, session, table, types};

#[test]
fn each_missing_step_of_a_number_is_a_row() {
    let s = session(&[
        "create table t (a int, s varchar(3))",
        "insert into t values (1,'x'), (4,'y'), (5,'z'), (null,'n')",
    ]);
    check(
        &s,
        "select * from t resample (using a increment by 1) order by a",
        "A|S",
        &["1 x", "2 -", "3 -", "4 y", "5 z", "- n"],
    );
    // A step that only a row beside it is in still gets one.
    check(
        &s,
        "select * from t as x RESAMPLE(USING a INCREMENT BY 3) as y order by y.a",
        "A|S",
        &["0 -", "1 x", "3 -", "4 y", "5 z", "- n"],
    );
    // Numbers are cut toward zero.
    for (values, by, rows) in [
        ("(-5)", "3", &["-5", "-3"][..]),
        ("(-5), (-4)", "3", &["-5", "-4", "-3"]),
        ("(-0.5)", "1", &["-0.5", "0.0"]),
        ("(1), (1), (3)", "1", &["1", "1", "2", "3"]),
    ] {
        check(
            &s,
            &format!(
                "select a::varchar from (select * from (select column1 a from (values {values})) \
                 resample (using a increment by {by})) as r order by r.a"
            ),
            "A::VARCHAR",
            rows,
        );
    }
    // The increment is of the column's type.
    check(
        &s,
        "select a from t resample (using a increment by 1.5) order by a",
        "A",
        &["0", "1", "2", "4", "5", "-"],
    );
}

#[test]
fn dates_and_timestamps_step_from_1970() {
    let s = session(&[]);
    for (values, by, rows) in [
        (
            "('2024-01-01'::date), ('2024-01-03'::date)",
            "'1 day'",
            &["2024-01-01", "2024-01-02", "2024-01-03"][..],
        ),
        (
            // Weeks start on a Monday.
            "('2024-01-03'::date), ('2024-01-16'::date)",
            "'1 week'",
            &[
                "2024-01-01",
                "2024-01-03",
                "2024-01-08",
                "2024-01-15",
                "2024-01-16",
            ],
        ),
        (
            "('2025-11-15'::date), ('2026-05-02'::date)",
            "'5 month'",
            &["2025-11-01", "2025-11-15", "2026-04-01", "2026-05-02"],
        ),
        (
            "('1969-12-31 23:50'::timestamp_ntz), ('1969-12-31 23:52'::timestamp_ntz)",
            "'7 minute'",
            &[
                "1969-12-31 23:46:00.000",
                "1969-12-31 23:50:00.000",
                "1969-12-31 23:52:00.000",
            ],
        ),
        (
            // A fraction of a part is cut off.
            "('2024-01-01 00:00:01'::timestamp_ntz), ('2024-01-01 00:00:03'::timestamp_ntz)",
            "'2.7 second'",
            &[
                "2024-01-01 00:00:00.000",
                "2024-01-01 00:00:01.000",
                "2024-01-01 00:00:02.000",
                "2024-01-01 00:00:03.000",
            ],
        ),
    ] {
        check(
            &s,
            &format!(
                "select d::varchar d from (select column1 d from (values {values})) \
                 resample (using d increment by interval {by}) order by d"
            ),
            "D",
            rows,
        );
    }
}

#[test]
fn an_interval_longer_than_the_calendar() {
    let s = session(&[]);
    check(
        &s,
        "select year(d) y from (select '1969-01-01'::date d) \
         resample (using d increment by interval '1000000 year') order by d",
        "Y",
        &["-998030", "1969"],
    );
    errors(
        &s,
        &[(
            "select * from (select '2024-01-01'::date d) \
             resample (using d increment by interval '1000000000 day')",
            "SNOWMOCK-0001",
            "0A000",
            "an INTERVAL part of a billion or more in RESAMPLE is not supported by snowmock yet",
        )],
    );
}

#[test]
fn a_column_is_named_after_the_text_as_written() {
    let s = session(&["create table t (a int)", "insert into t values (1)"]);
    let (names, _) = table(
        &s,
        "select exists(select * from t resample (using a increment by 1))",
    );
    assert_eq!(
        names,
        "EXISTS(SELECT * FROM T RESAMPLE (USING A INCREMENT BY 1))"
    );
}

#[test]
fn partitions_are_filled_apart() {
    let s = session(&[
        "create table t (a int, k varchar(2), b int)",
        "insert into t values (1,'p',1), (3,'p',1), (7,null,1), (9,null,1), (20,'q',1)",
    ]);
    check(
        &s,
        "select * from t resample (using a increment by 1 partition by k) order by a",
        "A|K|B",
        &[
            "1 p 1", "2 p -", "3 p 1", "7 - 1", "8 - -", "9 - 1", "20 q 1",
        ],
    );
    // An expression divides the rows, and an added row has no value for it.
    check(
        &s,
        "select a, b from (select a, 1 b from t where a < 5) \
         resample (using a increment by 1 partition by b + 1) order by a",
        "A|B",
        &["1 1", "2 -", "3 1"],
    );
    check(
        &s,
        "select a, b from (select a, 1 b from t where a < 5) \
         resample (using a increment by 1 partition by (b)) order by a",
        "A|B",
        &["1 1", "2 1", "3 1"],
    );
    check(
        &s,
        "with w as (select a from t where a < 5), e as (select a from t where a < 0) \
         select * from w resample (using a increment by 1) as r(n) \
         union all select * from e resample (using a increment by 1) order by 1",
        "N",
        &["1", "2", "3"],
    );
}

#[test]
fn errors_are_snowflakes() {
    let s = session(&[
        "create table t (a int, d date, ts timestamp_ntz, v varchar(3), n number(10,2))",
    ]);
    let numeric = "RESAMPLE USING parameter only supports numeric, date, timestamp type.";
    let interval = "RESAMPLE INCREMENT BY has to be interval type when USING parameter is date or \
                    timestamp.";
    let not_numeric =
        "RESAMPLE INCREMENT BY has to be numeric type when USING parameter is numeric.";
    let positive = "RESAMPLE INCREMENT BY has to be positive.";
    let range = "RESAMPLE INCREMENT BY input out of representable range.";
    // On no rows: they are errors of the statement.
    let cases = [
        ("v increment by 1", "009952", numeric),
        ("ts increment by 1", "009953", interval),
        ("a increment by interval '1 day'", "009954", not_numeric),
        (
            "ts increment by interval '1 day, 1 week'",
            "009955",
            "value cannot have WEEK mixed with Year to Month or Day to Second.",
        ),
        (
            "ts increment by interval '1 week, 1 month'",
            "009955",
            "value cannot have MONTH mixed with Week or Day to Second.",
        ),
        (
            "ts increment by interval '1 year, 1 day'",
            "009955",
            "value cannot have DAY mixed with Week or Year to Month.",
        ),
        (
            "ts increment by interval '1 microsecond'",
            "009956",
            "value cannot support MICROSECOND.",
        ),
        (
            "d increment by interval '1 week, 1 hour'",
            "009957",
            "interval cannot contain HOUR when USING parameter is date.",
        ),
        (
            "d increment by interval '1'",
            "009957",
            "interval cannot contain SECOND when USING parameter is date.",
        ),
        (
            "ts increment by interval '1 second, -1 second'",
            "009958",
            range,
        ),
        ("ts increment by interval '0.5 second'", "009958", range),
        ("a increment by 0", "009959", positive),
        ("a increment by -1", "009959", positive),
        ("a increment by 0.4", "009959", positive),
        ("n increment by 0.001", "009959", positive),
    ];
    for (clause, code, message) in cases {
        let sql = format!("select * from t resample (using {clause})");
        errors(&s, &[(&sql, code, "42601", message)]);
    }
}

#[test]
fn columns_and_text_are_checked() {
    let s = session(&["create table t (a int, v varchar(3))"]);
    for (sql, code, state, message) in [
        (
            "x.a increment by 1",
            "000904",
            "42000",
            "invalid identifier 'X.A'",
        ),
        (
            "nope increment by 1",
            "000904",
            "42000",
            "invalid identifier 'NOPE'",
        ),
        (
            "a increment by 1 partition by nope",
            "000904",
            "42000",
            "invalid identifier 'NOPE'",
        ),
        (
            "a increment by 1 partition by t.v",
            "000904",
            "42000",
            "invalid identifier 'T.V'",
        ),
        ("a increment by +1", "001003", "42000", "unexpected '+'."),
        (
            "a increment by 1 partition by v as z",
            "001003",
            "42000",
            "unexpected 'as'.",
        ),
        (
            "a increment by 1 partition by $1",
            "SNOWMOCK-0001",
            "0A000",
            "$n in PARTITION BY of RESAMPLE is not supported by snowmock yet",
        ),
        ("a increment by '3'", "001003", "42000", "unexpected ''3''."),
        ("a increment by 1 + 2", "001003", "42000", "unexpected '+'."),
    ] {
        let sql = format!("select * from t resample (using {sql})");
        errors(&s, &[(&sql, code, state, message)]);
    }
    errors(
        &s,
        &[
            (
                "select * from t where a > 0 resample (using a increment by 1)",
                "001003",
                "42000",
                "unexpected 'RESAMPLE'.",
            ),
            (
                "select * from t where a in (1) resample (using a increment by 1)",
                "001003",
                "42000",
                "unexpected 'RESAMPLE'.",
            ),
            (
                "select * from (t) resample (using a increment by 1)",
                "SNOWMOCK-0001",
                "0A000",
                "RESAMPLE behind these brackets is not supported by snowmock yet",
            ),
        ],
    );
    errors(
        &s,
        &[
            (
                "select * from (select 1 a, 2 b, 3 b) resample (using a increment by 1)",
                "002028",
                "42601",
                "ambiguous column name 'B'",
            ),
            (
                "select * from (select 1 a union all select 100000000) \
                 resample (using a increment by 1)",
                "SNOWMOCK-0002",
                "54000",
                "a RESAMPLE that adds more than 1000000 rows at once",
            ),
        ],
    );
}

#[test]
fn no_name_of_the_source_is_left() {
    let s = session(&["create table t (a int)"]);
    // Neither the source's name nor the alias before the clause reads it.
    for (sql, name) in [
        (
            "select t.a from t resample (using a increment by 1)",
            "'T.A'",
        ),
        (
            "select x.a from t x resample (using a increment by 1)",
            "'X.A'",
        ),
    ] {
        let got = message(&s, sql);
        assert!(got.ends_with(name), "{sql}: {got}");
    }
}

#[test]
fn a_view_reads_it_and_the_word_alone_is_a_name() {
    let s = session(&[
        "create table t (a int)",
        "insert into t values (1), (3)",
        "create view v as select * from t resample (using a increment by 1)",
    ]);
    check(&s, "select * from v order by a", "A", &["1", "2", "3"]);
    for sql in [
        "select a from t resample order by a",
        "select a from (select a from t) as resample order by a",
    ] {
        check(&s, sql, "A", &["1", "3"]);
    }
}

#[test]
fn the_columns_keep_their_types() {
    let s = session(&[
        "create table t (a int, n number(10,2), d date, ts timestamp_ntz(3), \
         tz timestamp_tz, b boolean, c varchar(5), v variant, r array, \
         x binary, f float, tm time)",
        "insert into t select 1, 1.5, '2024-01-01', '2024-01-01', '2024-01-01 00:00:00 +0100'::timestamp_tz, true, \
         'X', 1::variant, [1], to_binary('AB'), 2, '10:00' \
         union all select 3, 3.5, '2024-01-03', '2024-01-03', null, null, null, null, null, \
         null, null, null",
    ]);
    for (using, by, rows) in [
        ("a", "1", 3),
        ("n", "1", 5),
        ("d", "interval '1 day'", 3),
        ("ts", "interval '1 day'", 3),
    ] {
        let sql = format!("select * from t resample (using {using} increment by {by})");
        let given: Vec<_> = types(&s, "select * from t")
            .into_iter()
            .map(|(ty, _)| (ty, true))
            .collect();
        assert_eq!(types(&s, &sql), given, "{sql}");
        assert_eq!(table(&s, &sql).1.len(), rows, "{sql}");
        // And through a table made of it, after a join, and filtered.
        table(&s, &format!("create or replace table u as {sql}"));
        table(
            &s,
            &format!("select * from ({sql}) x join u on x.a = u.a where x.c = 'X'"),
        );
    }
    check(
        &s,
        "select count(*) c, count(b) b from (select * from t where a > 9) \
         resample (using a increment by 1)",
        "C|B",
        &["0 0"],
    );
    check(
        &s,
        "select count(*) c from t, t resample (using a increment by 1) as y",
        "C",
        &["6"],
    );
    errors(
        &s,
        &[(
            "select * from (select 1::float f union all select 3) resample (using f increment by 1e-20)",
            "SNOWMOCK-0001",
            "0A000",
            "RESAMPLE over a FLOAT that is NaN, infinite or past 2^53 steps is not supported by \
             snowmock yet",
        )],
    );
}

#[test]
fn errors_show_none_of_the_rewrite() {
    let s = session(&["create table t (a int)", "create table u (a int)"]);
    errors(
        &s,
        &[(
            "merge into u using t resample (using a increment by 1) s on u.a = s.a \
             when matched then delete",
            "SNOWMOCK-0001",
            "0A000",
            "MERGE with RESAMPLE in its source outside a subquery is not supported by snowmock yet",
        )],
    );
    let got = message(&s, "select snowmock_resample(1, 2, 3, 4, 5, 6, 'é')");
    assert!(!got.contains("panicked"), "{got}");
}

#[test]
fn metadata_columns_follow_the_others() {
    let s = session(&[
        "create table t (a number(10,2), k varchar(1))",
        "insert into t values (1.5,'x'), (3.5,'x'), (null,'y')",
    ]);
    check(
        &s,
        "select * from t resample (using a increment by 1 partition by k \
         metadata_columns is_generated(), bucket_start() as b, Is_Generated() \"g\") \
         order by a, b",
        "A|K|IS_GENERATED|B|g",
        &[
            "1.00 x true 1.00 true",
            "1.50 x false 1.00 false",
            "2.00 x true 2.00 true",
            "3.00 x true 3.00 true",
            "3.50 x false 3.00 false",
            "- y false - false",
        ],
    );
    // A name that is taken is taken again, and reads neither.
    let taken = "from (select 1 a, 5 bucket_start) resample (using a increment by 1 \
                 metadata_columns bucket_start())";
    let (names, _) = table(&s, &format!("select * {taken}"));
    assert_eq!(names, "A|BUCKET_START|BUCKET_START");
    for (sql, code, state, message) in [
        (
            format!("select bucket_start {taken}"),
            "002028",
            "42601",
            "ambiguous column name 'BUCKET_START'",
        ),
        (
            format!("create table u as select * {taken}"),
            "002025",
            "42S21",
            "duplicate column name 'BUCKET_START'",
        ),
    ] {
        errors(&s, &[(&sql, code, state, message)]);
    }
    // The names of an alias reach them too.
    check(
        &s,
        "select * from (select column1 a from values (1), (3)) resample (using a increment by 1 \
         metadata_columns bucket_start() as x, is_generated() x) as y(c1, c2) order by 1",
        "C1|C2|X",
        &["1 1 false", "2 2 true", "3 3 false"],
    );
    check(
        &s,
        "select d::varchar d, b::varchar b from (select column1::date d from values \
         ('2024-01-03'), ('2024-01-16')) resample (using d increment by interval '1 week' \
         metadata_columns bucket_start() b) order by 1",
        "D|B",
        &[
            "2024-01-01 2024-01-01",
            "2024-01-03 2024-01-01",
            "2024-01-08 2024-01-08",
            "2024-01-15 2024-01-15",
            "2024-01-16 2024-01-15",
        ],
    );
}

#[test]
fn metadata_columns_are_written_as_snowflake_takes_them() {
    let s = session(&["create table t (a int)"]);
    for (clause, code, state, message) in [
        ("metadata_columns", "001003", "42000", "unexpected ')'."),
        (
            "metadata_columns bucket_start",
            "001003",
            "42000",
            "unexpected 'bucket_start'.",
        ),
        (
            "metadata_columns is_generated() as from",
            "001003",
            "42000",
            "unexpected 'from'.",
        ),
        (
            "metadata_columns is_generated() order",
            "001003",
            "42000",
            "unexpected 'order'.",
        ),
        (
            "metadata_columns nope()",
            "001002",
            "42000",
            "unexpected 'NOPE'.",
        ),
        (
            "metadata_columns bucket_start() as 'x'",
            "001003",
            "42000",
            "unexpected ''x''.",
        ),
        (
            "metadata_columns bucket_start() partition by a",
            "001003",
            "42000",
            "unexpected 'by'.",
        ),
        (
            "metadata_columns bucket_start(a)",
            "SNOWMOCK-0001",
            "0A000",
            "an argument of BUCKET_START in METADATA_COLUMNS of RESAMPLE is not supported by \
             snowmock yet",
        ),
    ] {
        let sql = format!("select * from t resample (using a increment by 1 {clause})");
        errors(&s, &[(&sql, code, state, message)]);
    }
}

#[test]
fn a_float_steps_as_snowflakes_does() {
    let s = session(&[]);
    for (values, by, partition, rows) in [
        // Steps from the smallest value's, not multiples of the increment.
        (
            "(0.7, 1), (0.9, 1), (0.95, 1)",
            "0.1",
            "",
            &[
                "Float(0.6000000000000001) Float(0.6000000000000001) true",
                "Float(0.7) Float(0.6000000000000001) false",
                "Float(0.7000000000000001) Float(0.7000000000000001) true",
                "Float(0.8) Float(0.8) true",
                "Float(0.9) Float(0.9) false",
                "Float(0.9000000000000001) Float(0.9) true",
                "Float(0.95) Float(0.9) false",
            ][..],
        ),
        // Their number is rounded, so the last step can be left out.
        (
            "(0.05, 1), (0.35000000000000003, 1)",
            "0.1",
            "",
            &[
                "Float(0.0) Float(0.0) true",
                "Float(0.05) Float(0.0) false",
                "Float(0.1) Float(0.1) true",
                "Float(0.2) Float(0.2) true",
                "Float(0.30000000000000004) Float(0.30000000000000004) true",
                "Float(0.35000000000000003) Float(0.30000000000000004) false",
            ],
        ),
        (
            "(0.7, 1), (1.0, 1), (0.25, 2), (0.55, 2)",
            "0.3",
            "partition by k",
            &[
                "Float(0.0) Float(0.0) true",
                "Float(0.25) Float(0.0) false",
                "Float(0.3) Float(0.3) true",
                "Float(0.55) Float(0.3) false",
                "Float(0.6) Float(0.6) true",
                "Float(0.7) Float(0.6) false",
                "Float(0.8999999999999999) Float(0.8999999999999999) true",
                "Float(1.0) Float(0.8999999999999999) false",
            ],
        ),
        ("(-5, 1)", "2.5", "", &["Float(-5.0) Float(-5.0) false"]),
    ] {
        check(
            &s,
            &format!(
                "select f, b, g from (select column1::float f, column2 k \
                 from values {values}) resample (using f increment by {by} {partition} \
                 metadata_columns bucket_start() b, is_generated() g) as r order by r.f"
            ),
            "F|B|G",
            rows,
        );
    }
}

#[test]
fn a_long_run_of_floats_has_snowflakes_count() {
    let s = session(&[]);
    check(
        &s,
        "select count(*) c, count_if(f <> 0.7::float) d from (select column1::float f \
         from values (0.7), (1000.0)) resample (using f increment by 0.1)",
        "C|D",
        &["9997 9996"],
    );
}

#[test]
fn floats_past_counting_are_refused() {
    let s = session(&["create table t (f float)", "insert into t values (1), (3)"]);
    for (sql, message) in [
        (
            "select count(*) from (select 1 x) where snowmock_resample(9e15::float, 0::float, \
             null::float, -9e15::float, 9e15::float, null, 'N1') is not null",
            "past 2^53 steps is not supported by snowmock yet",
        ),
        (
            "select * from t resample (using f increment by 1e400)",
            "past the range of a FLOAT is not supported by snowmock yet",
        ),
    ] {
        errors(&s, &[(sql, "SNOWMOCK-0001", "0A000", message)]);
    }
}

/// With `PARTITION BY`, the steps start at the smallest value of all, and a
/// partition has those between its own.
#[test]
fn partitions_of_a_float_share_their_steps() {
    let s = session(&[]);
    for (values, rows) in [
        (
            "(0.7, 1), (0.9, 1), (0.05, 2)",
            &[
                "1 0.6000000000000001 true",
                "1 0.7 false",
                "1 0.7000000000000001 true",
                "1 0.8 true",
                "1 0.9 false",
                "2 0.0 true",
                "2 0.05 false",
            ][..],
        ),
        (
            "(0.7, 1), (0.9, 1), (-0.45, 2), (-0.35, 2)",
            &[
                "1 0.7 false",
                "1 0.7000000000000001 true",
                "1 0.8000000000000002 true",
                "1 0.9 false",
                "2 -0.45 false",
                "2 -0.4 true",
                "2 -0.35 false",
                "2 -0.30000000000000004 true",
            ],
        ),
        // One partition of one: nothing past the step of its largest value.
        (
            "(0.7, 1), (0.9, 1)",
            &[
                "1 0.6000000000000001 true",
                "1 0.7 false",
                "1 0.7000000000000001 true",
                "1 0.8 true",
                "1 0.9 false",
            ],
        ),
    ] {
        let (_, got) = table(
            &s,
            &format!(
                "select k, f, g from (select column1::float f, column2 k from values {values}) \
                 resample (using f increment by 0.1 partition by k \
                 metadata_columns is_generated() g) as x order by x.k, x.f"
            ),
        );
        let got: Vec<String> = got
            .iter()
            .map(|row| row.replace("Float(", "").replace(')', ""))
            .collect();
        assert_eq!(got, rows, "{values}");
    }
}

/// Steps of whole numbers and of the calendar are the same from any anchor, as
/// Snowflake's answers for these are.
#[test]
fn partitions_of_whole_steps_need_no_anchor() {
    let s = session(&[]);
    check(
        &s,
        "select k || ' ' || a::varchar || iff(g, '+', '') r from (select column1::number(10,2) a, \
         column2 k from values (-5.00, 1), (-4.00, 1), (0.10, 2), (7.00, 3), (11.00, 3)) \
         resample (using a increment by 3 partition by k metadata_columns is_generated() g) as x \
         order by x.k, x.a",
        "R",
        &[
            "1 -5.00", "1 -4.00", "1 -3.00+", "2 0.00+", "2 0.10", "3 6.00+", "3 7.00", "3 9.00+",
            "3 11.00",
        ],
    );
    check(
        &s,
        "select k || ' ' || d::varchar || iff(g, '+', '') r from (select column1::date d, \
         column2 k from values ('2024-01-04', 1), ('2024-01-08', 1), ('2024-03-01', 2), \
         ('2024-03-12', 2)) resample (using d increment by interval '5 day' partition by k \
         metadata_columns is_generated() g) as x order by x.k, x.d",
        "R",
        &[
            "1 2024-01-03+",
            "1 2024-01-04",
            "1 2024-01-08",
            "2 2024-02-27+",
            "2 2024-03-01",
            "2 2024-03-03+",
            "2 2024-03-08+",
            "2 2024-03-12",
        ],
    );
}

#[test]
fn a_direct_call_with_any_value_ends() {
    let s = session(&[]);
    // Far below its partition: it starts where that does, and is stopped there.
    errors(
        &s,
        &[(
            "select count(*) from (select 1 x) where snowmock_resample((-8e15)::float, \
             0::float, null::float, 8.9e15::float, 9e15::float, 0::float, 'N1') is not null",
            "SNOWMOCK-0002",
            "54000",
            "a RESAMPLE that adds more than 1000000 rows at once",
        )],
    );
    errors(
        &s,
        &[(
            "select snowmock_resample('nan'::float, 0::float, null::float, 0::float, 1::float, \
             null, 'N1')",
            "SNOWMOCK-0001",
            "0A000",
            "past 2^53 steps is not supported by snowmock yet",
        )],
    );
}

/// The type, the values, the increment and the rows of
/// [`timestamps_with_a_zone_step_as_snowflakes_do`].
type Zoned = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);

/// Recorded with the session in `America/Los_Angeles`.
const ZONED: &[Zoned] = &[
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-11-03 00:00:00 -0700'), ('2024-11-03 03:00:00 -0800')",
        "1 hour",
        &[
            "11-03 00:00 -0700",
            "11-03 01:00 -0700+",
            "11-03 01:00 -0800+",
            "11-03 02:00 -0800+",
            "11-03 03:00 -0800",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-03-10 00:00:00 -0800'), ('2024-03-10 04:00:00 -0700')",
        "1 hour",
        &[
            "03-10 00:00 -0800",
            "03-10 01:00 -0800+",
            "03-10 03:00 -0700+",
            "03-10 04:00 -0700",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-11-03 01:00:00 -0800'), ('2024-11-03 04:00:00 -0800')",
        "1 hour",
        &[
            "11-03 01:00 -0700+",
            "11-03 01:00 -0800",
            "11-03 02:00 -0800+",
            "11-03 03:00 -0800+",
            "11-03 04:00 -0800",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-03-09 00:00:00 -0800'), ('2024-03-11 00:00:00 -0700')",
        "12 hour",
        &[
            "03-09 00:00 -0800",
            "03-09 12:00 -0800+",
            "03-10 00:00 -0800+",
            "03-10 13:00 -0700+",
            "03-11 00:00 -0700",
            "03-11 01:00 -0700+",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-11-03 00:00:00 -0700'), ('2024-11-03 04:00:00 -0800')",
        "2 hour",
        &[
            "11-03 00:00 -0700",
            "11-03 01:00 -0800+",
            "11-03 03:00 -0800+",
            "11-03 04:00 -0800",
            "11-03 05:00 -0800+",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-03-10 03:30:00 -0700'), ('2024-03-10 07:00:00 -0700')",
        "2 hour",
        &[
            "03-10 03:00 -0700+",
            "03-10 03:30 -0700",
            "03-10 05:00 -0700+",
            "03-10 07:00 -0700",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-03-10 00:00:00 -0800'), ('2024-03-10 06:00:00 -0700')",
        "2 hour",
        &[
            "03-10 00:00 -0800",
            "03-10 03:00 -0700+",
            "03-10 05:00 -0700+",
            "03-10 06:00 -0700",
            "03-10 07:00 -0700+",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-03-09 00:00:00 -0800'), ('2024-03-12 00:00:00 -0700')",
        "1 day, 1 hour",
        &[
            "03-08 15:00 -0800+",
            "03-09 00:00 -0800",
            "03-09 16:00 -0800+",
            "03-10 18:00 -0700+",
            "03-11 19:00 -0700+",
            "03-12 00:00 -0700",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-03-09 00:00:00 -0800'), ('2024-03-12 00:00:00 -0700')",
        "1 day",
        &[
            "03-09 00:00 -0800",
            "03-10 00:00 -0800+",
            "03-11 00:00 -0700+",
            "03-12 00:00 -0700",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-03-09 00:00:00 -0800'), ('2024-03-12 00:00:00 -0700')",
        "1 week",
        &[
            "03-04 00:00 -0800+",
            "03-09 00:00 -0800",
            "03-11 00:00 -0700+",
            "03-12 00:00 -0700",
        ],
    ),
    (
        "::timestamp_tz::timestamp_ltz",
        "('2024-02-15 00:00:00 -0800'), ('2024-05-20 00:00:00 -0700')",
        "1 month",
        &[
            "02-01 00:00 -0800+",
            "02-15 00:00 -0800",
            "03-01 00:00 -0800+",
            "04-01 00:00 -0700+",
            "05-01 00:00 -0700+",
            "05-20 00:00 -0700",
        ],
    ),
    (
        "::timestamp_tz",
        "('2024-07-01 00:30:00 +0900'), ('2024-07-01 02:15:00 +0530')",
        "1 hour",
        &[
            "06-30 08:00 -0700+",
            "07-01 00:30 +0900",
            "06-30 09:00 -0700+",
            "06-30 10:00 -0700+",
            "06-30 11:00 -0700+",
            "06-30 12:00 -0700+",
            "06-30 13:00 -0700+",
            "07-01 02:15 +0530",
        ],
    ),
    (
        "::timestamp_tz",
        "('2024-07-01 00:00:00 +0900'), ('2024-07-01 00:00:00 -0700')",
        "1 day",
        &[
            "06-30 00:00 -0700+",
            "07-01 00:00 +0900",
            "07-01 00:00 -0700",
        ],
    ),
];

#[test]
fn timestamps_with_a_zone_step_as_snowflakes_do() {
    let s = session(&["alter session set timezone = 'America/Los_Angeles'"]);
    for &(ty, values, by, rows) in ZONED {
        check(
            &s,
            &format!(
                "select to_varchar(t, 'MM-DD HH24:MI TZHTZM') || iff(g, '+', '') r \
                 from (select column1{ty} t from values {values}) \
                 resample (using t increment by interval '{by}' \
                 metadata_columns is_generated() g) as x order by x.t"
            ),
            "R",
            rows,
        );
    }
    // Each row's own step on the wall clock, in the session's zone.
    check(
        &s,
        "select to_varchar(b, 'MM-DD HH24:MI TZHTZM') s from (select \
         column1::timestamp_tz::timestamp_ltz t from values ('2024-03-09 01:00:00 -0800'), \
         ('2024-03-11 00:00:00 -0700')) resample (using t increment by interval '12 hour' \
         metadata_columns bucket_start() b) as x order by x.t",
        "S",
        &[
            "03-09 00:00 -0800",
            "03-09 00:00 -0800",
            "03-09 12:00 -0800",
            "03-10 00:00 -0800",
            "03-10 12:00 -0700",
            "03-11 00:00 -0700",
            "03-11 00:00 -0700",
        ],
    );
}

/// Compared with Snowflake after the rules were written down.
#[test]
fn timestamps_with_a_zone_that_no_rule_was_made_from() {
    let s = session(&["alter session set timezone = 'America/Los_Angeles'"]);
    check(
        &s,
        "select to_varchar(t, 'MM-DD HH24:MI TZHTZM') || iff(g, '+', '') r from (select column1::timestamp_tz::timestamp_ltz t, column2 k from values \
         ('2024-11-02 22:40:00 -0700', 1), ('2024-11-03 01:20:00 -0700', 1), ('2024-11-03 05:10:00 -0800', 1)) resample (using t increment by interval '90 minute' \
         metadata_columns is_generated() g) as x order by x.t",
        "R",
        &[
            "11-02 22:30 -0700+",
            "11-02 22:40 -0700",
            "11-03 00:00 -0700+",
            "11-03 01:20 -0700",
            "11-03 01:30 -0700+",
            "11-03 02:00 -0800+",
            "11-03 03:30 -0800+",
            "11-03 05:00 -0800+",
            "11-03 05:10 -0800",
        ],
    );
    check(
        &s,
        "select to_varchar(t, 'MM-DD HH24:MI TZHTZM') || iff(g, '+', '') r from (select column1::timestamp_tz t, column2 k from values \
         ('2024-03-09 20:00:00 +0000', 1), ('2024-03-10 20:00:00 +0200', 1)) resample (using t increment by interval '5 hour' \
         metadata_columns is_generated() g) as x order by x.t",
        "R",
        &[
            "03-09 11:00 -0800+",
            "03-09 20:00 Z",
            "03-09 16:00 -0800+",
            "03-09 21:00 -0800+",
            "03-10 03:00 -0700+",
            "03-10 08:00 -0700+",
            "03-10 20:00 +0200",
        ],
    );
    check(
        &s,
        "select to_varchar(t, 'MM-DD HH24:MI TZHTZM') || iff(g, '+', '') r from (select column1::timestamp_tz::timestamp_ltz t, column2 k from values \
         ('2024-03-05 13:00:00 -0800', 1), ('2024-03-20 09:00:00 -0700', 1)) resample (using t increment by interval '3 day' \
         metadata_columns is_generated() g) as x order by x.t",
        "R",
        &[
            "03-03 00:00 -0800+",
            "03-05 13:00 -0800",
            "03-06 00:00 -0800+",
            "03-09 00:00 -0800+",
            "03-12 00:00 -0700+",
            "03-15 00:00 -0700+",
            "03-18 00:00 -0700+",
            "03-20 09:00 -0700",
        ],
    );
    check(
        &s,
        "select k || ' ' || nvl(to_varchar(t, 'MM-DD HH24:MI TZHTZM') || iff(g, '+', ''), '') r from (select column1::timestamp_tz::timestamp_ltz t, column2 k from values \
         ('2024-11-03 00:15:00 -0700', 1), ('2024-11-03 02:45:00 -0800', 1), \
         ('2024-03-10 01:15:00 -0800', 2), ('2024-03-10 04:45:00 -0700', 2), (null, 1)) resample (using t increment by interval '45 minute' partition by k \
         metadata_columns is_generated() g) as x order by x.k, x.t nulls last",
        "R",
        &[
            "1 11-03 00:15 -0700",
            "1 11-03 01:00 -0700+",
            "1 11-03 01:45 -0700+",
            "1 11-03 01:30 -0800+",
            "1 11-03 02:15 -0800+",
            "1 11-03 02:45 -0800",
            "1 ",
            "2 03-10 00:45 -0800+",
            "2 03-10 01:15 -0800",
            "2 03-10 01:30 -0800+",
            "2 03-10 03:15 -0700+",
            "2 03-10 04:00 -0700+",
            "2 03-10 04:45 -0700",
        ],
    );
}

/// A second zone, and sub-day steps of partitions across a change of the clock.
#[test]
fn timestamps_in_another_zone_and_partitions() {
    let london = session(&["alter session set timezone = 'Europe/London'"]);
    check(
        &london,
        "select to_varchar(t, 'MM-DD HH24:MI TZHTZM') || iff(g, '+', '') r from (select \
         column1::timestamp_tz t from values ('2024-03-30 14:00:00 +0900'), \
         ('2024-03-31 16:00:00 +0100')) resample (using t increment by interval '5 hour' \
         metadata_columns is_generated() g) as x order by x.t",
        "R",
        &[
            "03-30 02:00 Z+",
            "03-30 14:00 +0900",
            "03-30 07:00 Z+",
            "03-30 12:00 Z+",
            "03-30 17:00 Z+",
            "03-30 22:00 Z+",
            "03-31 04:00 +0100+",
            "03-31 09:00 +0100+",
            "03-31 14:00 +0100+",
            "03-31 16:00 +0100",
        ],
    );
    let s = session(&["alter session set timezone = 'America/Los_Angeles'"]);
    for (values, by, rows) in [
        (
            "('2024-03-09 00:00:00 -0800', 2), ('2024-03-11 01:00:00 -0700', 1), \
             ('2024-03-11 23:00:00 -0700', 1)",
            "5 hour",
            &[
                "1 03-10 23:00 -0700+",
                "1 03-11 01:00 -0700",
                "1 03-11 04:00 -0700+",
                "1 03-11 09:00 -0700+",
                "1 03-11 14:00 -0700+",
                "1 03-11 19:00 -0700+",
                "1 03-11 23:00 -0700",
                "2 03-08 20:00 -0800+",
                "2 03-09 00:00 -0800",
            ][..],
        ),
        (
            "('2024-03-09 00:00:00 -0800', 2), ('2024-03-11 01:00:00 -0700', 1), \
             ('2024-03-11 23:00:00 -0700', 1)",
            "1 day",
            &[
                "1 03-11 00:00 -0700+",
                "1 03-11 01:00 -0700",
                "1 03-11 23:00 -0700",
                "2 03-09 00:00 -0800",
            ],
        ),
        (
            "('2024-03-09 02:00:00 -0800', 2), ('2024-03-12 03:30:00 -0700', 1), \
             ('2024-03-12 08:00:00 -0700', 1)",
            "3 hour",
            &[
                "1 03-12 03:30 -0700",
                "1 03-12 04:00 -0700+",
                "1 03-12 08:00 -0700",
                "2 03-09 00:00 -0800+",
                "2 03-09 02:00 -0800",
            ],
        ),
    ] {
        check(
            &s,
            &format!(
                "select k || ' ' || to_varchar(t, 'MM-DD HH24:MI TZHTZM') || iff(g, '+', '') r \
                 from (select column1::timestamp_tz::timestamp_ltz t, column2 k from values \
                 {values}) resample (using t increment by interval '{by}' partition by k \
                 metadata_columns is_generated() g) as x order by x.k, x.t"
            ),
            "R",
            rows,
        );
    }
}

/// A midnight that the zone skips, and a single partition, which has no point
/// past the step of its largest value.
#[test]
fn timestamps_at_a_skipped_midnight_and_in_one_partition() {
    let santiago = session(&["alter session set timezone = 'America/Santiago'"]);
    check(
        &santiago,
        "select to_varchar(t, 'MM-DD HH24:MI TZHTZM') || ' ' || to_varchar(b, 'DD HH24:MI') || \
         iff(g, '+', '') r from (select column1::timestamp_tz::timestamp_ltz t from values \
         ('2024-09-07 12:00:00 -0400'), ('2024-09-10 12:00:00 -0300')) resample (using t \
         increment by interval '1 day' metadata_columns bucket_start() b, is_generated() g) \
         as x order by x.t",
        "R",
        &[
            "09-07 00:00 -0400 07 00:00+",
            "09-07 12:00 -0400 07 00:00",
            "09-08 01:00 -0300 08 01:00+",
            "09-09 00:00 -0300 09 00:00+",
            "09-10 00:00 -0300 10 00:00+",
            "09-10 12:00 -0300 10 00:00",
        ],
    );
    let s = session(&["alter session set timezone = 'America/Los_Angeles'"]);
    check(
        &s,
        "select to_varchar(t, 'MM-DD HH24:MI TZHTZM') || iff(g, '+', '') r from (select \
         column1::timestamp_tz::timestamp_ltz t, 1 k from values ('2024-11-02 22:40:00 -0700'), \
         ('2024-11-03 01:20:00 -0700'), ('2024-11-03 05:10:00 -0800')) resample (using t \
         increment by interval '90 minute' partition by k metadata_columns is_generated() g) \
         as x order by x.t",
        "R",
        &[
            "11-02 22:30 -0700+",
            "11-02 22:40 -0700",
            "11-03 00:00 -0700+",
            "11-03 01:20 -0700",
            "11-03 01:30 -0700+",
            "11-03 02:00 -0800+",
            "11-03 03:30 -0800+",
            "11-03 05:10 -0800",
        ],
    );
}

/// The hour that the clock repeats can put the step of the largest value before
/// that of the smallest, and nothing is added then.
#[test]
fn timestamps_whose_last_step_is_before_the_first() {
    let s = session(&["alter session set timezone = 'America/Los_Angeles'"]);
    for (first, last, by) in [
        ("01:58", "01:10", "90 minute"),
        ("01:58", "01:10", "45 minute"),
        ("01:45", "01:05", "30 minute"),
    ] {
        check(
            &s,
            &format!(
                "select count(*) c from (select column1::timestamp_tz::timestamp_ltz t from \
                 values ('2024-11-03 {first}:00 -0700'), ('2024-11-03 {last}:00 -0800')) \
                 resample (using t increment by interval '{by}')"
            ),
            "C",
            &["2"],
        );
    }
}
