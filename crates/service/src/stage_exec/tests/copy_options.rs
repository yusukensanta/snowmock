//! `RETURN_FAILED_ONLY`, `SIZE_LIMIT` and `LOAD_UNCERTAIN_FILES`, as recorded
//! on Snowflake on 2026-12-27.

use super::Fixture;

/// Three files of two records each; the second record of `c.csv` is bad.
fn staged() -> Fixture {
    let f = Fixture::new();
    for (name, content) in [
        ("a", "1,a\n2,b\n"),
        ("b", "3,c\n4,d\n"),
        ("c", "5,e\nx,f\n"),
    ] {
        let file = format!("{name}.csv");
        f.put(
            &format!("PUT file:///{file} @s AUTO_COMPRESS = FALSE"),
            &file,
            content,
        );
    }
    f
}

const OK: [&str; 11] = [
    "-", "2", "LOADED", "4", "4", "NULL", "0", "NULL", "NULL", "NULL", "NULL",
];

#[test]
fn return_failed_only_sums_the_files_that_loaded() {
    let f = staged();
    let rows = f.texts("COPY INTO t FROM @s ON_ERROR = CONTINUE RETURN_FAILED_ONLY = TRUE");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], OK);
    assert_eq!(
        rows[1][..7],
        ["s/c.csv", "1", "PARTIALLY_LOADED", "2", "1", "2", "1"]
    );

    // A file that failed is listed and tried again; nothing loaded, no `-`.
    let rows = f.texts(
        "COPY INTO t FROM @s FILES = ('c.csv') ON_ERROR = SKIP_FILE \
         RETURN_FAILED_ONLY = TRUE FORCE = TRUE",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][..3], ["s/c.csv", "1", "LOAD_FAILED"]);

    // Without a failure only the sum is left, also with the default ON_ERROR.
    let rows = f.texts(
        "COPY INTO t FROM @s FILES = ('a.csv', 'b.csv') RETURN_FAILED_ONLY = TRUE FORCE = TRUE",
    );
    assert_eq!(rows, [OK]);

    // A file that was loaded before is not a loaded one.
    let rows = f.texts("COPY INTO t FROM @s FILES = ('a.csv') RETURN_FAILED_ONLY = TRUE");
    assert_eq!(
        rows[0][..7],
        ["s/a.csv", "1", "LOAD_SKIPPED", "0", "0", "NULL", "1"]
    );

    assert_eq!(
        f.texts("COPY INTO t FROM @s PATTERN = '.*none.*' RETURN_FAILED_ONLY = TRUE"),
        [["Copy executed with 0 files processed."]]
    );
}

#[test]
fn size_limit_stops_once_the_files_exceed_it() {
    let f = staged();
    // Each file has 8 bytes. A file is loaded while those before it don't
    // exceed the limit.
    for (limit, files) in [(0, 1), (1, 1), (8, 2), (9, 2), (16, 3), (1000, 3)] {
        let rows = f.texts(&format!(
            "COPY INTO t FROM @s ON_ERROR = CONTINUE FORCE = TRUE SIZE_LIMIT = {limit}"
        ));
        assert_eq!(rows.len(), files, "SIZE_LIMIT = {limit}");
    }
    let all = f.texts("COPY INTO t FROM @s ON_ERROR = CONTINUE FORCE = TRUE SIZE_LIMIT = NULL");
    assert_eq!(all.len(), 3);
}

#[test]
fn size_limit_does_not_count_files_loaded_before() {
    let f = staged();
    f.run("COPY INTO t FROM @s FILES = ('a.csv')");
    let rows = f.texts("COPY INTO t FROM @s FILES = ('a.csv', 'b.csv') SIZE_LIMIT = 0");
    assert_eq!(rows[0][..2], ["s/b.csv", "LOADED"]);
    assert_eq!(rows[1][..2], ["s/a.csv", "LOAD_SKIPPED"]);
}

#[test]
fn a_file_named_twice_counts_once_toward_the_size_limit() {
    let f = staged();
    let rows = f.texts("COPY INTO t FROM @s FILES = ('a.csv', 'a.csv', 'b.csv') SIZE_LIMIT = 8");
    let got: Vec<_> = rows.iter().map(|r| (&*r[0], &*r[1])).collect();
    assert_eq!(
        got,
        [
            ("s/a.csv", "LOADED"),
            ("s/a.csv", "LOAD_SKIPPED"),
            ("s/b.csv", "LOADED")
        ]
    );
}

#[test]
fn the_values_of_the_new_copy_options_are_checked() {
    let f = staged();
    for option in [
        "SIZE_LIMIT = 1.5",
        "SIZE_LIMIT = '0'",
        "RETURN_FAILED_ONLY = maybe",
        "LOAD_UNCERTAIN_FILES = 5",
    ] {
        let e = f.error(&format!("COPY INTO t FROM @s {option}"));
        assert_eq!(e.code, "001008", "{option}: {}", e.message);
    }
    // snowmock's load history never expires, so no file is uncertain.
    let rows = f.texts("COPY INTO t FROM @s FILES = ('a.csv') LOAD_UNCERTAIN_FILES = TRUE");
    assert_eq!(rows[0][1], "LOADED");
    for option in ["RETURN_FAILED_ONLY = TRUE", "SIZE_LIMIT = 1"] {
        let e = f.error(&format!(
            "COPY INTO t FROM @s {option} VALIDATION_MODE = RETURN_ERRORS"
        ));
        assert_eq!(e.code, "SNOWMOCK-0001", "{option}: {}", e.message);
    }
}
