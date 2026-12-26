//! `MATCH_BY_COLUMN_NAME` for CSV files: their first record names the fields
//! (`PARSE_HEADER = TRUE`). All of it is recorded on Snowflake (2026-12-25,
//! `docs/internals/stages.md`).

use std::cmp::Ordering;

use snowmock_core::{SfError, SfResult};
use snowmock_exec::load::{self, CsvFormat};

use super::on_error::Failure;
use super::{FileFormat, Loading, after, after_line, column_text};

/// The code of everything that is wrong with a header.
pub(super) const HEADER_CODE: &str = "100332";

/// Fails for a `PARSE_HEADER` that doesn't go with the other options.
/// `by_name`: whether the statement matches columns by their names.
pub(super) fn check(format: &FileFormat, by_name: bool) -> SfResult<()> {
    let FileFormat::Csv(csv) = format else {
        return Ok(());
    };
    if !csv.parse_header {
        return Ok(());
    }
    if csv.skip_header > 0 {
        return Err(SfError::new(
            "002350",
            "42601",
            "SQL compilation error: file format options SKIP_HEADER and PARSE_HEADER are not \
             compatible to be used together.",
        ));
    }
    if !by_name {
        return Err(SfError::new(
            "002005",
            "42601",
            "SQL compilation error:\nInvalid file format \"PARSE_HEADER\" is only allowed for CSV \
             INFER_SCHEMA and MATCH_BY_COLUMN_NAME",
        ));
    }
    Ok(())
}

/// The header of a file.
pub(super) struct Header {
    /// How many fields it has.
    fields: usize,
    /// The field of each target column, if there is one.
    sources: Vec<Option<usize>>,
}

impl Header {
    /// Finds the target `columns` in the names of a header.
    ///
    /// # Errors
    /// `100332` for an empty name and for one that is there twice.
    pub(super) fn new(names: &[String], columns: &[&str], case_sensitive: bool) -> SfResult<Self> {
        let wrong = |what: &str| {
            let message = format!("Error with CSV header: {what}");
            Err(SfError::new(HEADER_CODE, "22000", message))
        };
        if names.iter().any(String::is_empty) {
            return wrong("empty string in the header is not allowed");
        }
        let mut seen = std::collections::BTreeSet::new();
        if let Some(twice) = names.iter().find(|name| !seen.insert(*name)) {
            return wrong(&format!(
                "duplicated column names \"{twice}\" is not allowed in the header"
            ));
        }
        let find = |column: &&str| {
            let same = names.iter().position(|name| name == column);
            same.or_else(|| {
                let mut names = names.iter();
                names.position(|name| !case_sensitive && name.eq_ignore_ascii_case(column))
            })
        };
        Ok(Self {
            fields: names.len(),
            sources: columns.iter().map(find).collect(),
        })
    }

    /// What is wrong with the number of fields of `record`. With
    /// `ERROR_ON_COLUMN_COUNT_MISMATCH` the header must also have a name for
    /// each column of the table.
    pub(super) fn wrong_count(
        &self,
        into: &Loading<'_>,
        file: &str,
        record: &load::Record,
        format: &CsvFormat,
    ) -> Option<Failure> {
        let (fields, columns) = (record.fields.len(), into.columns.len());
        if format.error_on_column_count_mismatch {
            if fields != self.fields {
                return Some(into.column_count(file, record, (self.fields, true), format));
            }
            return (fields != columns)
                .then(|| into.column_count(file, record, (columns, false), format));
        }
        let (message, (line, character), column) = match fields.cmp(&self.fields) {
            Ordering::Equal => return None,
            Ordering::Greater => (
                format!(
                    "header defined ({}) columns while data contains more columns",
                    self.fields
                ),
                record.starts[self.fields],
                self.fields,
            ),
            // The line feed belongs to the text.
            Ordering::Less => (
                format!(
                    "header defined {} columns while data contains {fields} columns. \n",
                    self.fields
                ),
                after_line(record),
                fields,
            ),
        };
        Some(Failure {
            error: SfError::new(
                HEADER_CODE,
                "22000",
                format!("Error with CSV header: {message}"),
            ),
            file: file.to_string(),
            line,
            character,
            row: record.row,
            row_line: record.line,
            next: after(record),
            column: column_text(into.column(column.saturating_sub(1))),
            order: 0,
            end: None,
        })
    }

    /// Adds the values of `record` to `into`, and returns where they start.
    pub(super) fn push(&self, into: &mut Loading<'_>, record: &load::Record) -> Vec<(u64, usize)> {
        let pairs = into.cells.iter_mut().zip(&self.sources);
        pairs
            .map(|(column, source)| {
                let value = source.and_then(|at| record.fields.get(at));
                column.push(value.cloned().flatten());
                let start = source.and_then(|at| record.starts.get(at));
                start.copied().unwrap_or((record.line, 1))
            })
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::Fixture;

    const BY_NAME: &str = "MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE";
    const LOOSE: &str = "ERROR_ON_COLUMN_COUNT_MISMATCH = FALSE";

    fn copy(options: &str, format: &str) -> String {
        format!(
            "COPY INTO m FROM @s FILE_FORMAT = (TYPE = CSV FIELD_OPTIONALLY_ENCLOSED_BY = '\"' \
             PARSE_HEADER = TRUE {format}) {options}"
        )
    }

    fn fixture(content: &str) -> Fixture {
        let f = Fixture::new();
        f.run("create table m (a int, b varchar, c int default 77)");
        f.put("PUT file:///m.csv @s", "m.csv", content);
        f
    }

    #[test]
    fn columns_get_the_fields_of_their_names() {
        let sensitive = "MATCH_BY_COLUMN_NAME = CASE_SENSITIVE";
        for (content, options, format, rows) in [
            // A column without a field is NULL, whatever its default.
            (
                "b,A,extra\nx,1,e1\ny,2,e2\n",
                BY_NAME,
                "",
                vec!["1|x|NULL", "2|y|NULL"],
            ),
            ("b,A,extra\nx,1,e1\n", sensitive, "", vec!["1|NULL|NULL"]),
            (
                "\"A\",\"b\"\n\"3\",\"z\"\n",
                BY_NAME,
                LOOSE,
                vec!["3|z|NULL"],
            ),
            ("nope,nada\n9,u\n", BY_NAME, LOOSE, vec!["NULL|NULL|NULL"]),
            (" a , b \n 6 , w \n", BY_NAME, LOOSE, vec!["NULL|NULL|NULL"]),
            (
                " a , b \n 6 , w \n",
                BY_NAME,
                "ERROR_ON_COLUMN_COUNT_MISMATCH = FALSE TRIM_SPACE = TRUE",
                vec!["6|w|NULL"],
            ),
            // The exact name wins; `\\N` is a name.
            ("a,A\n4,5\n", BY_NAME, LOOSE, vec!["5|NULL|NULL"]),
            ("\\N,b\n4,x\n", BY_NAME, LOOSE, vec!["NULL|x|NULL"]),
            ("a,b\n", BY_NAME, LOOSE, vec![]),
        ] {
            let f = fixture(content);
            let out = f.texts(&copy(options, format));
            assert_eq!(
                out[0][1..4],
                [
                    "LOADED".to_string(),
                    rows.len().to_string(),
                    rows.len().to_string()
                ]
            );
            let found = f.texts("select a, b, c from m order by a");
            let found: Vec<String> = found.iter().map(|row| row.join("|")).collect();
            assert_eq!(found, rows, "{content:?} {options} {format}");
        }
    }

    #[test]
    fn headers_that_snowflake_refuses_fail() {
        for (content, options, format, code, message) in [
            (
                "a\n1\n",
                "",
                "",
                "002005",
                "only allowed for CSV INFER_SCHEMA",
            ),
            (
                "a\n1\n",
                BY_NAME,
                "SKIP_HEADER = 1",
                "002350",
                "SKIP_HEADER and PARSE_HEADER",
            ),
            (
                "a,a\n4,5\n",
                BY_NAME,
                LOOSE,
                "100332",
                "Error with CSV header: duplicated column names \"a\" is not allowed in the header",
            ),
            (
                "a,\n4,5\n",
                BY_NAME,
                LOOSE,
                "100332",
                "Error with CSV header: empty string in the header is not allowed",
            ),
            (
                "a,b\n7,v,more\n8\n",
                BY_NAME,
                LOOSE,
                "100332",
                "Error with CSV header: header defined (2) columns while data contains more \
                 columns\n  File 'm.csv', line 2, character 5\n  Row 1, column \"M\"[\"B\":2]",
            ),
            (
                "\"A\",\"b\"\n\"3\",\"z\"",
                BY_NAME,
                "",
                "100080",
                "Number of columns in file (2) does not match that of the corresponding table \
                 (3), use file format option error_on_column_count_mismatch=false to ignore this \
                 error\n  File 'm.csv', line 2, character 8\n  Row 1, column \"M\"[\"B\":2]\n  If",
            ),
        ] {
            let e = fixture(content).error(&copy(options, format));
            assert_eq!(e.code, code, "{content:?}");
            assert!(e.message.contains(message), "{}", e.message);
            let hint = e.message.contains("If you would like");
            assert_eq!(hint, code == "100080", "{}", e.message);
        }
    }

    #[test]
    fn a_wrong_number_of_fields_is_compared_with_the_header() {
        let strict = "ERROR_ON_COLUMN_COUNT_MISMATCH = TRUE";
        let delimiter = "Field delimiter ',' found while expecting record delimiter '\\n'";
        // Rows parsed, rows loaded, errors, line, character, column, text.
        for (content, format, result) in [
            (
                "a,b\n7,v,more\n8",
                strict,
                format!("2|0|2|2|4|M[B:2]|{delimiter}"),
            ),
            (
                "a,b,c\n1,x,3\n5,w\n6,v,7\n",
                strict,
                "3|2|1|3|4|M[C:3]|End of record reached while expected to parse column 'M[C:3]'"
                    .into(),
            ),
            (
                "a,b,c\n1,x,3\n5,w\n6,v,7\n",
                LOOSE,
                "3|2|1|4|1|M[B:2]|Error with CSV header: header defined 3 columns while data \
                 contains 2 columns. \n"
                    .into(),
            ),
            (
                "a,b\n5\n6,x\n",
                strict,
                "2|0|2|2|2|M[B:2]|End of record reached while expected to parse column 'M[B:2]'"
                    .into(),
            ),
            (
                "a,b\n1,x\n\n7,y\n",
                LOOSE,
                "3|2|1|4|1|M[A:1]|Error with CSV header: header defined 2 columns while data \
                 contains 1 columns. \n"
                    .into(),
            ),
            (
                "a,a\n1,x\n",
                LOOSE,
                "0|0|1|NULL|NULL|NULL|Error with CSV header: duplicated column names a is not \
                 allowed in the header"
                    .into(),
            ),
        ] {
            let f = fixture(content);
            let out = f.texts(&copy(&format!("{BY_NAME} ON_ERROR = CONTINUE"), format));
            let shown = [2, 3, 5, 7, 8, 9, 6].map(|i: usize| out[0][i].replace('"', ""));
            assert_eq!(shown.join("|"), result, "{content:?} {format}");
        }
        let f = fixture("a,b\n1,x\n");
        let validate = copy(&format!("{BY_NAME} VALIDATION_MODE = RETURN_ERRORS"), LOOSE);
        assert_eq!(f.error(&validate).code, "002353");
        // The header itself can't be read.
        let f = fixture("\"a,b\n1,x\n");
        assert_eq!(f.error(&copy(BY_NAME, LOOSE)).code, "100014");
        let out = f.texts(&copy(&format!("{BY_NAME} ON_ERROR = SKIP_FILE"), LOOSE));
        assert_eq!(
            out[0][1..8],
            ["LOAD_FAILED", "0", "0", "1", "1", "", "NULL"]
        );
        // A wrong header comes before a record that can't be read.
        let f = fixture("a,a,c\n1,\"y\"z,3\n");
        assert_eq!(f.error(&copy(BY_NAME, "")).code, "100332");
        // So does an empty line, which is a header with an empty name.
        let f = fixture("\na,b,c\n1,x,3\n");
        assert_eq!(
            f.error(&copy(BY_NAME, "SKIP_BLANK_LINES = TRUE")).code,
            "100332"
        );
    }

    #[test]
    fn a_semi_structured_column_reads_json() {
        let f = fixture("V,K\n\"{\"\"x\"\":1}\",5\n");
        f.run("create or replace table m (k int, v variant)");
        f.run(&copy(BY_NAME, ""));
        assert_eq!(f.texts("select k, v:x::int from m"), [["5", "1"]]);
        // The other columns are converted as they are without it.
        for v in ["int", "variant"] {
            let f = fixture("V,B\n1,4142\n2,zz\n");
            f.run(&format!("create or replace table m (v {v}, b binary)"));
            f.run(&copy(&format!("{BY_NAME} ON_ERROR = CONTINUE"), ""));
            let stored = f.texts("select b from m");
            assert_eq!(stored.len(), 1, "{v}");
            assert!(stored[0][0].contains("[65, 66]"), "{v}: {stored:?}");
        }
    }

    #[test]
    fn places_and_blank_lines_with_trim_space() {
        for (content, options, result) in [
            ("1,a,3\n2,b,4,   extra\n", "", "2|1|1|2|6|M[C:3]"),
            ("1,  zz , 3 \n  x ,b,4\n", "", "2|1|1|2|3|M[A:1]"),
            ("1,'q'  z,3\n", "", "1|0|1|1|8|M[B:2]"),
            (
                "1,a,3\n   \n4,b,5\n  ",
                "SKIP_BLANK_LINES = TRUE",
                "4|2|0|NULL|NULL|NULL",
            ),
        ] {
            let f = fixture(&content.replace('\'', "\""));
            let out = f.texts(&format!(
                "COPY INTO m FROM @s FILE_FORMAT = (TYPE = CSV FIELD_OPTIONALLY_ENCLOSED_BY = \
                 '\"' TRIM_SPACE = TRUE {options}) ON_ERROR = CONTINUE"
            ));
            let shown = [2, 3, 5, 7, 8, 9].map(|i: usize| out[0][i].replace('"', ""));
            assert_eq!(shown.join("|"), result, "{content:?}");
        }
    }

    #[test]
    fn spaces_around_fields_go_with_trim_space() {
        let content = " 1 , abc , \" q \" \n2,\t x y,\"z\" \n3,  ,\"\"\n 4,\\N , \\N ";
        let f = Fixture::new();
        f.put("PUT file:///t.csv @s", "t.csv", content);
        let quoted = "FIELD_OPTIONALLY_ENCLOSED_BY = '\"'";
        for (format, rows) in [
            (
                format!("TRIM_SPACE = TRUE {quoted}"),
                ["1|abc| q ", "2|x y|z", "3|NULL|", "4|NULL|NULL"],
            ),
            (
                "TRIM_SPACE = TRUE".to_string(),
                ["1|abc|\" q \"", "2|x y|\"z\"", "3|NULL|\"\"", "4|NULL|NULL"],
            ),
            (
                format!("TRIM_SPACE = TRUE EMPTY_FIELD_AS_NULL = FALSE {quoted}"),
                ["1|abc| q ", "2|x y|z", "3||", "4|NULL|NULL"],
            ),
            (
                "TRIM_SPACE = FALSE".to_string(),
                [
                    " 1 | abc | \" q \" ",
                    "2|\t x y|\"z\" ",
                    "3|  |\"\"",
                    " 4|\\N | \\N ",
                ],
            ),
        ] {
            f.run("create or replace table t (a varchar, b varchar, c varchar)");
            f.run(&format!(
                "COPY INTO t FROM @s FILE_FORMAT = (TYPE = CSV {format})"
            ));
            let found = f.texts("select a, b, c from t order by trim(a)");
            let found: Vec<String> = found.iter().map(|row| row.join("|")).collect();
            assert_eq!(found, rows, "{format}");
        }
    }
}
