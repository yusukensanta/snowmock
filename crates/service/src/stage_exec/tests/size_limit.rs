//! A compressed staged file has a limit on what it gives (#1165).

use std::io::Write;

use super::Fixture;

fn gzip(text: &str) -> Vec<u8> {
    let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    w.write_all(text.as_bytes()).unwrap();
    w.finish().unwrap()
}

#[test]
fn a_file_over_the_limit_fails_the_statement_that_reads_it() {
    let f = Fixture::limited(1000);
    let rows = "1,a\n".repeat(1000);
    f.put_bytes("put file:///tmp/big.csv.gz @s", "big.csv.gz", gzip(&rows));
    f.put_bytes(
        "put file:///tmp/small.csv.gz @s",
        "small.csv.gz",
        gzip("2,b\n"),
    );
    f.run("create file format f type = csv parse_header = false");
    for sql in [
        "copy into t from @s",
        "copy into t from @s on_error = continue",
        "copy into t from @s on_error = skip_file",
        "copy into t from @s validation_mode = return_errors",
        "select $1 from @s",
        "select * from table(infer_schema(location => '@s', file_format => 'f'))",
    ] {
        let error = f.error(sql);
        assert_eq!(error.code, "SNOWMOCK-0002", "{sql}: {error:?}");
        assert!(error.message.contains("big.csv.gz"), "{}", error.message);
    }
    assert_eq!(f.texts("select count(*) from t"), [["0"]]);
    // One under the limit loads.
    f.run("copy into t from @s files = ('small.csv.gz')");
    assert_eq!(f.texts("select count(*) from t"), [["1"]]);
}

#[test]
fn a_json_file_has_the_same_limit() {
    let f = Fixture::limited(1000);
    let rows = "{\"a\":1}\n".repeat(1000);
    f.put_bytes("put file:///tmp/big.json.gz @s", "big.json.gz", gzip(&rows));
    f.run("create table v (x variant)");
    f.run("create file format j type = json");
    for sql in [
        "copy into v from @s file_format = (type = json)",
        "copy into v from @s file_format = (type = json) on_error = continue",
        "select $1 from @s (file_format => 'j')",
        "select * from table(infer_schema(location => '@s', file_format => 'j'))",
    ] {
        let error = f.error(sql);
        assert_eq!(error.code, "SNOWMOCK-0002", "{sql}: {error:?}");
    }
}
