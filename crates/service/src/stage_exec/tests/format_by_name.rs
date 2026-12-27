//! `FILE_FORMAT = my_format` in a `COPY`, without parentheses, as recorded on
//! Snowflake on 2026-12-27.

use super::Fixture;

#[test]
fn a_copy_takes_a_format_by_its_name_alone() {
    let f = Fixture::new();
    f.run("CREATE FILE FORMAT ff TYPE = CSV FIELD_DELIMITER = '|'");
    f.run("CREATE FILE FORMAT \"My Fmt\" TYPE = CSV FIELD_DELIMITER = '|'");
    f.put("PUT file:///a.csv @s", "a.csv", "1|a\n");
    for name in [
        "ff",
        "db.public.ff",
        "'db.public.ff'",
        "db.public.\"My Fmt\"",
    ] {
        let rows = f.texts(&format!(
            "COPY INTO t FROM @s FILE_FORMAT = {name} FORCE = TRUE"
        ));
        assert_eq!(rows[0][1..4], ["LOADED", "1", "1"], "{name}");
    }
    let rows = f.texts("COPY INTO t FROM (SELECT $1, $2 FROM @s) FILE_FORMAT = ff FORCE = TRUE");
    assert_eq!(rows[0][1], "LOADED");
    // And when unloading.
    let rows = f.texts("COPY INTO @s/out/ FROM (SELECT '2', 'b') FILE_FORMAT = ff");
    assert_eq!(rows[0][0], "1");
    let rows = f.texts("SELECT $2 FROM @s/out/ (FILE_FORMAT => ff)");
    assert_eq!(rows, [["b"]]);
}

#[test]
fn a_name_alone_that_is_no_format_is_not_found() {
    let f = Fixture::new();
    f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
    for (sql, name) in [
        ("COPY INTO t FROM @s FILE_FORMAT = nope", "NOPE"),
        // Not the file type of that name.
        ("COPY INTO t FROM @s FILE_FORMAT = csv", "CSV"),
        ("COPY INTO @s/x/ FROM t FILE_FORMAT = nope", "NOPE"),
    ] {
        let e = f.error(sql);
        assert_eq!(e.code, "002003", "{sql}: {}", e.message);
        assert!(e.message.contains(name), "{}", e.message);
    }
    // The stage is looked for first.
    let e = f.error("COPY INTO t FROM @nostage FILE_FORMAT = nope");
    assert!(e.message.contains("Stage '"), "{}", e.message);
}

#[test]
fn a_question_mark_for_the_whole_format_is_not_bound() {
    let f = Fixture::new();
    f.run("CREATE FILE FORMAT ff TYPE = CSV");
    f.put("PUT file:///a.csv @s", "a.csv", "1,a\n");
    for sql in [
        "COPY INTO t FROM @s FILE_FORMAT = ?",
        "COPY INTO @s/x/ FROM t file_format = ?",
    ] {
        for binds in [&["ff"][..], &[]] {
            let e = f.run_bound(sql, binds).unwrap_err();
            assert_eq!(e.code, "002003", "{sql}: {}", e.message);
            assert!(e.message.contains("'\"?\"'"), "{}", e.message);
        }
    }
}
