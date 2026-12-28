//! A compressed staged file has a limit on what it gives (#1165), and so has
//! a Parquet file (#1171).

use std::io::Write;
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};

use super::Fixture;

/// A Parquet file of `rows` rows in the columns of `t`.
fn parquet(rows: usize, name: impl Fn(usize) -> String) -> Vec<u8> {
    let ids: ArrayRef = Arc::new((0..rows).map(|i| i as i64).collect::<Int64Array>());
    let names: ArrayRef = Arc::new(StringArray::from_iter_values((0..rows).map(name)));
    let batch = RecordBatch::try_from_iter([("ID", ids), ("NAME", names)]).unwrap();
    snowmock_storage::stage::write_parquet(&batch).unwrap()
}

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

#[test]
fn a_parquet_file_over_the_limit_fails_the_statement_that_reads_it() {
    const LIMIT: u64 = 20_000;
    // One value, written once, gives far more than the file says it holds;
    // different values are over the limit by the file's own sizes.
    let repeated = parquet(1000, |_| "a".repeat(100));
    let distinct = parquet(1000, |i| format!("{i:0100}"));
    assert!((repeated.len() as u64) < LIMIT);
    for big in [repeated, distinct] {
        let f = Fixture::limited(LIMIT);
        f.put_bytes("put file:///tmp/big.parquet @s", "big.parquet", big);
        f.run("create file format p type = parquet");
        f.run("create table v (v variant)");
        for sql in [
            "copy into t from @s file_format = (type = parquet) \
             match_by_column_name = case_insensitive",
            "copy into t from @s file_format = (type = parquet) \
             match_by_column_name = case_insensitive on_error = continue",
            "copy into t from @s file_format = (type = parquet) \
             match_by_column_name = case_insensitive on_error = skip_file",
            "copy into t from (select $1:ID, $1:NAME from @s) file_format = (type = parquet)",
            "copy into v from @s file_format = (type = parquet) validation_mode = return_errors",
            "select $1 from @s (file_format => 'p')",
        ] {
            let error = f.error(sql);
            assert_eq!(error.code, "SNOWMOCK-0002", "{sql}: {error:?}");
            assert!(error.message.contains("big.parquet"), "{}", error.message);
        }
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
        // Only the schema is read for this.
        f.run("select * from table(infer_schema(location => '@s', file_format => 'p'))");
        // One under the limit loads.
        let small = parquet(2, |i| i.to_string());
        f.put_bytes("put file:///tmp/small.parquet @s", "small.parquet", small);
        f.run(
            "copy into t from @s files = ('small.parquet') file_format = (type = parquet) \
             match_by_column_name = case_insensitive",
        );
        assert_eq!(f.texts("select count(*) from t"), [["2"]]);
    }
}
