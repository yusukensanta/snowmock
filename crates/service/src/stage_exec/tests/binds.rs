//! Array binds in a stage, with what the Python connector sends (#91).

use super::*;

/// What 5.x creates, and what 4.x creates before each insert.
const V5: &str = "create temporary stage if not exists system$bind file_format=(type=csv \
     field_optionally_enclosed_by='\"' encoding='UTF8' escape_unenclosed_field=NONE)";
const V4: &str = "create or replace temporary stage systembind file_format=(type=csv \
     field_optionally_enclosed_by='\"')";

fn insert(f: &Fixture, sql: &str, location: &str) -> Result<QueryOutcome, SfError> {
    f.svc
        .execute_with_staged_binds(&f.token, sql, location)
        .map_err(|e| e.error)
}

#[test]
fn an_insert_reads_its_binds_from_a_stage() {
    let f = Fixture::new();
    f.run(V5);
    f.put(
        "put file:///tmp/b @system$bind/a1",
        "1",
        "\"1\",\"a \"\"b\"\", \\\nc\"\n\"2\",\n\"3\",\"\"\n",
    );
    // Another request, whose id starts with this one's.
    f.put("put file:///tmp/b @system$bind/a12", "1", "\"9\",\"no\"\n");
    insert(&f, "insert into t values (?, ?)", "@SYSTEM$BIND/a1").unwrap();
    assert_eq!(
        f.texts("select id, name from t order by id"),
        [["1", "a \"b\", \\\nc"], ["2", "NULL"], ["3", ""]]
    );
}

#[test]
fn several_files_keep_the_order_of_the_rows() {
    let f = Fixture::new();
    f.run("create table n (at number autoincrement, id number)");
    f.run(V4);
    for (name, content) in [
        ("10.csv", "10\n"),
        ("9.csv", "8\n9\n"),
        ("100.csv", "100\n"),
    ] {
        f.put("put file:///tmp/b @systembind/a", name, content);
    }
    insert(&f, "insert into n (id) values (:1)", "@SYSTEMBIND/a").unwrap();
    let ids = f.texts("select id from n order by at");
    assert_eq!(ids, [["8"], ["9"], ["10"], ["100"]]);
}

#[test]
fn a_file_of_one_null_is_a_row() {
    let f = Fixture::new();
    f.run(V4);
    for (name, content) in [("1.csv", "1\n"), ("2.csv", "\n")] {
        f.put("put file:///tmp/b @systembind/a", name, content);
    }
    insert(&f, "insert into t (id) values (?)", "@SYSTEMBIND/a").unwrap();
    f.put("put file:///tmp/b @systembind/b", "1.csv", "\n");
    insert(&f, "insert into t (id) values (?)", "@SYSTEMBIND/b").unwrap();
    let counts = f.texts("select count(*), count(id) from t");
    assert_eq!(counts, [["3", "1"]]);
}

#[test]
fn staged_binds_that_do_not_fit() {
    let f = Fixture::new();
    let insert_two = "insert into t values (?, ?)";
    let error = |sql: &str, at: &str| insert(&f, sql, at).unwrap_err();
    assert_eq!(error(insert_two, "@SYSTEM$BIND/a").code, "002003");
    f.run(V5);
    assert_eq!(error(insert_two, "@SYSTEM$BIND/a").code, "091016");
    f.put("put file:///tmp/b @system$bind/a", "1", "\"1\"\n\"2\"\n");
    // Recorded (#1363).
    let few = error(insert_two, "@SYSTEM$BIND/a");
    assert_eq!(
        (few.code.as_str(), few.sqlstate.as_str()),
        ("100080", "22000")
    );
    assert!(few.message.starts_with(
        "Number of columns in file (1) does not match that of the corresponding table (2)"
    ));
    let query = "insert into t select ?, ?";
    assert_eq!(error(query, "@SYSTEM$BIND/a").code, "002049");
    assert_eq!(error("select ?", "@SYSTEM$BIND/a").code, "SNOWMOCK-0001");
    f.put("put file:///tmp/b @system$bind/b", "1", "1,2\n3\n");
    assert_eq!(error(insert_two, "@SYSTEM$BIND/b").code, "SNOWMOCK-0001");
    assert_eq!(f.texts("select count(*) from t"), [["0"]]);
}

#[test]
fn creating_a_stage_does_not_end_a_transaction() {
    let f = Fixture::new();
    for sql in [
        V5,
        V5,
        V4,
        "create stage other",
        "create file format csvs type = csv",
    ] {
        f.run("begin");
        f.run("insert into t values (1, 'x')");
        f.run(sql);
        f.run("rollback");
        assert_eq!(f.texts("select count(*) from t"), [["0"]], "{sql}");
    }
}
