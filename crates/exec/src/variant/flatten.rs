//! `FLATTEN`: the rows inside a semi-structured value.
//!
//! The engine has no table function that reads the row beside it, so
//! `FLATTEN` is made of two parts it does have. The query rewrite
//! (`snowmock_sql`) turns `FLATTEN(INPUT => v, …)` in a `FROM` clause into a
//! lateral subquery that unnests six lists side by side, one for each output
//! column:
//!
//! ```sql
//! LATERAL (SELECT unnest(snowmock_flatten(v, path, outer, recursive, mode, 'SEQ')) AS "SEQ",
//!                 unnest(snowmock_flatten(v, path, outer, recursive, mode, 'KEY')) AS "KEY",
//!                 … "PATH", "INDEX", "VALUE", "THIS")
//! ```
//!
//! `snowmock_flatten` here gives, for each input value, the list of that
//! column's cells, and [`super::lateral`] lets the subquery read the row
//! beside it.
//!
//! What the rows are was recorded 2026-12-25. An array gives a row for each
//! element (`INDEX`, and `[i]` in `PATH`) but the places that hold a SQL NULL,
//! an object one for each attribute (`KEY`, and the key in `PATH`), anything
//! else none, except that a `RECURSIVE` one gives a row for a scalar where it
//! starts (recorded 2026-12-30). `OUTER` gives one row where there would be
//! none: with `PATH` and `THIS` for an empty array or object, all NULL but for
//! `SEQ` otherwise. `RECURSIVE` follows each element that is an array or
//! object, depth first.
//! `MODE` limits the rows to those of objects or of arrays.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use arrow::array::{Array, ArrayRef, AsArray, Int64Builder, ListArray, StringArray, StringBuilder};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::{SfError, SfResult};

use super::json::{self, Json};
use super::path::{Key, parse_path, walk};
use super::{Kind, text_at};

pub(super) const FLATTEN: &str = "snowmock_flatten";

/// One output column of `FLATTEN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Seq,
    Key,
    Path,
    Index,
    Value,
    This,
}

impl Column {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "SEQ" => Self::Seq,
            "KEY" => Self::Key,
            "PATH" => Self::Path,
            "INDEX" => Self::Index,
            "VALUE" => Self::Value,
            "THIS" => Self::This,
            _ => return None,
        })
    }

    fn data_type(self) -> DataType {
        match self {
            Self::Seq | Self::Index => DataType::Int64,
            Self::Key | Self::Path => DataType::Utf8,
            Self::Value | Self::This => Kind::Variant.data_type(),
        }
    }
}

/// Which values `FLATTEN` takes apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Object,
    Array,
    Both,
}

/// Where in its input a `FLATTEN` starts.
#[derive(Debug, Clone, Default)]
struct Start {
    path: Vec<Key>,
    /// The path as `PATH` writes it, which starts each row's.
    prefix: String,
}

impl Start {
    /// The place that the argument `PATH` names; `None` is the input itself.
    fn at(path: Option<&str>) -> SfResult<Self> {
        let Some(path) = path.filter(|p| !p.is_empty()) else {
            return Ok(Self::default());
        };
        let keys = parse_path(path).map_err(|_| {
            SfError::new(
                "100073",
                "22000",
                format!("Bad compound object's field path name '{path}' in FLATTEN"),
            )
        })?;
        let prefix = keys.iter().fold(String::new(), |prefix, key| match key {
            Key::Name(name) => key_step(&prefix, name),
            Key::Index(i) => format!("{prefix}[{i}]"),
        });
        Ok(Self { path: keys, prefix })
    }
}

/// The constant arguments of one `FLATTEN`.
#[derive(Debug, Clone, Copy)]
struct Options {
    outer: bool,
    recursive: bool,
    mode: Mode,
}

/// One output row; `None` in a field is NULL. `value` and `this` are stored
/// text. A text is only kept for the call that returns its column: a row of
/// each element of a large array, each with a copy of the array, is large.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Row {
    key: Option<String>,
    path: Option<String>,
    index: Option<i64>,
    value: Option<String>,
    this: Option<Arc<str>>,
}

impl Row {
    /// The length of its text.
    fn text(&self) -> usize {
        let of = |text: &Option<String>| text.as_ref().map_or(0, String::len);
        of(&self.key)
            .saturating_add(of(&self.path))
            .saturating_add(of(&self.value))
            .saturating_add(self.this.as_ref().map_or(0, |t| t.len()))
    }
}

/// The rows made so far.
struct Rows<'a> {
    made: Vec<Row>,
    /// The columns whose text to keep.
    want: &'a [Column],
    /// How much more text the call may keep. `None`: it had too much, and the
    /// rows are not complete.
    left: Option<usize>,
}

impl Rows<'_> {
    fn wants(&self, column: Column) -> bool {
        self.want.contains(&column)
    }

    fn push(&mut self, row: Row) {
        self.left = self.left.and_then(|left| left.checked_sub(row.text()));
        if self.left.is_some() {
            self.made.push(row);
        }
    }

    /// The row of a scalar where a recursive `FLATTEN` starts. Its `KEY` or
    /// `INDEX` is the last step of the `PATH`.
    fn push_scalar(&mut self, scalar: &Json, start: &Start) {
        let (key, index) = match start.path.last() {
            Some(Key::Name(name)) => (Some(name), None),
            Some(Key::Index(i)) => (None, i64::try_from(*i).ok()),
            None => (None, None),
        };
        self.push(Row {
            key: key.filter(|_| self.wants(Column::Key)).cloned(),
            path: self.wants(Column::Path).then(|| start.prefix.clone()),
            index,
            value: self.wants(Column::Value).then(|| scalar.stored()),
            this: self.wants(Column::This).then(|| Arc::from(scalar.stored())),
        });
    }
}

/// A key as a step of a path: a name after a dot, or in brackets when it is
/// not a plain name.
fn key_step(prefix: &str, key: &str) -> String {
    let plain = key
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_alphanumeric() || c == '_');
    if !plain {
        format!("{prefix}['{}']", key.replace('\'', "\\'"))
    } else if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

/// The rows of `value`, whose path so far is `prefix`.
fn expand(value: &Json, prefix: &str, options: Options, rows: &mut Rows<'_>) {
    let this: Option<Arc<str>> = rows.wants(Column::This).then(|| Arc::from(value.stored()));
    let mut child = |key: Option<&str>, index: Option<usize>, path: String, item: &Json| {
        if rows.left.is_none() {
            return;
        }
        rows.push(Row {
            key: key.filter(|_| rows.wants(Column::Key)).map(str::to_string),
            path: rows.wants(Column::Path).then(|| path.clone()),
            index: index.and_then(|i| i64::try_from(i).ok()),
            value: rows.wants(Column::Value).then(|| item.stored()),
            this: this.clone(),
        });
        if options.recursive {
            expand(item, &path, options, rows);
        }
    };
    match value {
        Json::Array(items) if options.mode != Mode::Object => {
            let held = |(_, item): &(usize, &Json)| **item != Json::Undefined;
            for (i, item) in items.iter().enumerate().filter(held) {
                child(None, Some(i), format!("{prefix}[{i}]"), item);
            }
        }
        Json::Object(pairs) if options.mode != Mode::Array => {
            for (key, item) in pairs {
                child(Some(key), None, key_step(prefix, key), item);
            }
        }
        _ => {}
    }
}

/// The rows `FLATTEN` gives for one input value (`None`: NULL), with the text
/// of the columns in `want`. It takes that text from `left`; `None` when there
/// is more.
fn rows(
    input: Option<Json>,
    start: &Start,
    options: Options,
    want: &[Column],
    left: &mut usize,
) -> Option<Vec<Row>> {
    let mut out = Rows {
        made: Vec::new(),
        want,
        left: Some(*left),
    };
    let at_path = match input {
        Some(value) => walk(value, &start.path),
        None => None,
    };
    match &at_path {
        Some(value @ (Json::Array(_) | Json::Object(_))) => {
            expand(value, &start.prefix, options, &mut out);
        }
        Some(scalar) if options.recursive => out.push_scalar(scalar, start),
        _ => {}
    }
    if out.made.is_empty() && options.outer {
        let empty = at_path.filter(|v| match v {
            Json::Array(items) => items.is_empty(),
            Json::Object(pairs) => pairs.is_empty(),
            _ => false,
        });
        out.push(Row {
            path: (empty.is_some() && want.contains(&Column::Path)).then(|| start.prefix.clone()),
            this: empty
                .filter(|_| want.contains(&Column::This))
                .map(|v| Arc::from(v.stored())),
            ..Row::default()
        });
    }
    *left = out.left?;
    Some(out.made)
}

/// The most text one call may put into its column. An array of 50,000
/// elements has 50,000 copies of itself in `THIS`, `PATH` repeats the keys
/// around each element, and a list holds 2 GiB.
const MOST_TEXT: usize = 1 << 30;

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

fn refused(what: &str) -> DataFusionError {
    sf(SfError::not_supported(what))
}

/// `001007`: an argument of a type that the parameter `name` doesn't take.
pub(super) fn wrong_type(
    ty: &DataType,
    constant: Option<&ScalarValue>,
    name: &str,
) -> DataFusionError {
    let shown = match constant {
        Some(ScalarValue::Int64(Some(n))) => {
            format!("NUMBER({},0)", n.unsigned_abs().to_string().len())
        }
        Some(value) if matches!(value.try_as_str(), Some(Some(_))) => format!(
            "VARCHAR({})",
            crate::literal::length(value).unwrap_or_default()
        ),
        _ if ty.is_null() => "NULL".into(),
        _ => crate::sf_type_of(ty).map_or_else(|_| ty.to_string(), |t| t.to_string()),
    };
    sf(SfError::new(
        "001007",
        "22023",
        format!("SQL compilation error:\ninvalid type [{shown}] for parameter '{name}'"),
    ))
}

/// The options from the function's constant arguments 2 to 4. A NULL is the
/// default.
fn options(args: &[Option<&ScalarValue>]) -> Result<Options> {
    let [outer, recursive, mode] = args else {
        return Err(refused("FLATTEN with these arguments"));
    };
    let flag = |value: Option<&ScalarValue>, name: &str| match value {
        Some(ScalarValue::Boolean(Some(b))) => Ok(*b),
        Some(value) if value.is_null() => Ok(false),
        Some(value) => Err(wrong_type(&value.data_type(), Some(value), name)),
        None => Err(refused(&format!(
            "FLATTEN with an {} that is not a constant",
            name.to_ascii_uppercase()
        ))),
    };
    let mode = match mode {
        Some(value) if value.is_null() => Mode::Both,
        Some(value) => match value.try_as_str().flatten() {
            Some(text) => match text.to_ascii_uppercase().as_str() {
                "OBJECT" => Mode::Object,
                "ARRAY" => Mode::Array,
                "BOTH" => Mode::Both,
                _ => {
                    return Err(sf(SfError::new(
                        "001043",
                        "22023",
                        format!(
                            "SQL compilation error:\nBad flattening mode '{text}' (not 'BOTH', 'ARRAY', or 'OBJECT')"
                        ),
                    )));
                }
            },
            None => return Err(wrong_type(&value.data_type(), Some(value), "mode")),
        },
        None => return Err(refused("FLATTEN with a MODE that is not a constant")),
    };
    Ok(Options {
        outer: flag(*outer, "outer")?,
        recursive: flag(*recursive, "recursive")?,
        mode,
    })
}

#[derive(Debug)]
struct Flatten {
    signature: Signature,
    /// The number of the next input value, which `SEQ` gives to its rows.
    next: Arc<AtomicI64>,
}

impl PartialEq for Flatten {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.next, &other.next)
    }
}

impl Eq for Flatten {}

impl std::hash::Hash for Flatten {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        FLATTEN.hash(state);
    }
}

/// The function to register in every engine session.
pub(super) fn function() -> ScalarUDF {
    ScalarUDF::from(Flatten {
        // Not folded for a constant input: what nothing reads is left out first, by
        // [`super::unread::LeaveOutUnread`].
        signature: Signature::any(6, Volatility::Volatile),
        next: Arc::new(AtomicI64::new(1)),
    })
}

/// The cells of `column` for all `rows_of` each input value, as a list for
/// each.
fn lists(column: Column, rows_of: &[Vec<Row>], first_seq: i64) -> SfResult<ArrayRef> {
    let lengths = rows_of.iter().map(Vec::len);
    let offsets = OffsetBuffer::<i32>::from_lengths(lengths);
    let all = || rows_of.iter().flatten();
    let texts = |f: &dyn Fn(&Row) -> Option<String>| -> StringArray {
        let mut out = StringBuilder::new();
        for row in all() {
            out.append_option(f(row));
        }
        out.finish()
    };
    let values: ArrayRef = match column {
        Column::Seq => {
            let mut out = Int64Builder::new();
            for (i, rows) in rows_of.iter().enumerate() {
                let seq = first_seq.saturating_add(i64::try_from(i).unwrap_or(i64::MAX));
                for _ in rows {
                    out.append_value(seq);
                }
            }
            Arc::new(out.finish())
        }
        Column::Index => {
            let mut out = Int64Builder::new();
            for row in all() {
                out.append_option(row.index);
            }
            Arc::new(out.finish())
        }
        Column::Key => Arc::new(texts(&|r| r.key.clone())),
        Column::Path => Arc::new(texts(&|r| r.path.clone())),
        Column::Value => Kind::Variant.column(texts(&|r| r.value.clone())),
        Column::This => Kind::Variant.column(texts(&|r| r.this.as_ref().map(ToString::to_string))),
    };
    let field = Arc::new(Field::new_list_field(column.data_type(), true));
    ListArray::try_new(field, offsets, values, None)
        .map(|list| Arc::new(list) as ArrayRef)
        .map_err(|e| SfError::internal(format!("FLATTEN list: {e}")))
}

impl ScalarUDFImpl for Flatten {
    fn name(&self) -> &'static str {
        FLATTEN
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let constant = |i: usize| args.scalar_arguments.get(i).copied().flatten();
        for (i, name) in [(0, "input"), (1, "path")] {
            let Some(ty) = args.arg_fields.get(i).map(|f| f.data_type()) else {
                return Err(refused("FLATTEN without an INPUT"));
            };
            let fits = match i {
                0 => Kind::of(ty).is_some(),
                _ => matches!(
                    ty,
                    DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                ),
            };
            if !fits && *ty != DataType::Null {
                return Err(wrong_type(ty, constant(i), name));
            }
        }
        if constant(1).is_none() {
            return Err(sf(SfError::new(
                "001015",
                "22023",
                format!(
                    "SQL compilation error:\nargument 2 to function FLATTEN_STRUCT needs to be constant, found '{}'",
                    args.arg_fields[1].name()
                ),
            )));
        }
        options(args.scalar_arguments.get(2..5).unwrap_or_default())?;
        let column = args
            .scalar_arguments
            .get(5)
            .copied()
            .flatten()
            .and_then(|c| c.try_as_str().flatten())
            .and_then(Column::named)
            .ok_or_else(|| refused("FLATTEN without its column"))?;
        Ok(Arc::new(Field::new(
            FLATTEN,
            DataType::List(Arc::new(Field::new_list_field(column.data_type(), true))),
            false,
        )))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let constants: Vec<Option<&ScalarValue>> = args
            .args
            .iter()
            .map(|a| match a {
                ColumnarValue::Scalar(s) => Some(s),
                ColumnarValue::Array(_) => None,
            })
            .collect();
        let options = options(constants.get(2..5).unwrap_or_default())?;
        let column = constants
            .get(5)
            .copied()
            .flatten()
            .and_then(|c| c.try_as_str().flatten())
            .and_then(Column::named)
            .ok_or_else(|| refused("FLATTEN without its column"))?;
        let [input, ColumnarValue::Scalar(path), ..] = args.args.as_slice() else {
            return Err(refused(
                "FLATTEN without an INPUT or with a PATH that changes",
            ));
        };
        let input = input.to_array(args.number_rows)?;
        let start = Start::at(path.try_as_str().flatten()).map_err(sf)?;
        let column_of = Kind::of(input.data_type()).map(|_| input.as_struct());
        let mut left = MOST_TEXT;
        let mut rows_of = Vec::with_capacity(input.len());
        for i in 0..input.len() {
            let value = column_of
                .and_then(|c| text_at(c, i))
                .map(json::read)
                .transpose()
                .map_err(sf)?;
            let Some(rows) = rows(value, &start, options, &[column], &mut left) else {
                return Err(refused(
                    "a FLATTEN with a column of more than 1 GiB for one batch of rows",
                ));
            };
            rows_of.push(rows);
        }
        let first_seq = if column == Column::Seq {
            let count = i64::try_from(rows_of.len()).unwrap_or(i64::MAX);
            self.next.fetch_add(count, Ordering::Relaxed)
        } else {
            0
        };
        Ok(ColumnarValue::Array(
            lists(column, &rows_of, first_seq).map_err(sf)?,
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::variant::json::Duplicates;

    const ALL: [Column; 4] = [Column::Key, Column::Path, Column::Value, Column::This];

    #[test]
    fn the_text_of_every_column_counts() {
        let options = Options {
            outer: false,
            recursive: true,
            mode: Mode::Both,
        };
        // PATH: `long`, `long[0]`, `long[1]`. KEY: `long`. VALUE: `[1,2]`, `1`, `2`.
        // THIS: the object once, the array twice.
        let doc = json::parse(r#"{"long": [1, 2]}"#, Duplicates::Reject)
            .unwrap()
            .unwrap();
        for (column, length) in [
            (Column::Path, 18),
            (Column::Key, 4),
            (Column::Value, 7),
            (Column::This, 24),
            (Column::Index, 0),
        ] {
            let made = |mut left: usize| {
                let start = Start::default();
                let made = rows(Some(doc.clone()), &start, options, &[column], &mut left);
                made.map(|rows| (rows.len(), left))
            };
            assert_eq!(made(length + 1), Some((3, 1)), "{column:?}");
            if length > 0 {
                assert_eq!(made(length - 1), None, "{column:?}");
            }
        }
    }

    fn flat(text: &str, path: &str, outer: bool, recursive: bool, mode: Mode) -> Vec<String> {
        let options = Options {
            outer,
            recursive,
            mode,
        };
        rows(
            json::parse(text, Duplicates::Reject).unwrap(),
            &Start::at(Some(path)).unwrap(),
            options,
            &ALL,
            &mut MOST_TEXT.clone(),
        )
        .unwrap()
        .into_iter()
        .map(|r| {
            format!(
                "{}|{}|{}|{}",
                r.key.unwrap_or_else(|| "-".into()),
                r.path.unwrap_or_else(|| "-".into()),
                r.index.map_or_else(|| "-".into(), |i| i.to_string()),
                r.value.unwrap_or_else(|| "-".into()),
            )
        })
        .collect()
    }

    /// Recorded 2026-12-30: a scalar where `FLATTEN` starts is a row of its own
    /// when `RECURSIVE`, whatever the mode.
    #[test]
    fn a_scalar_at_the_start_is_a_row_when_recursive() {
        for mode in [Mode::Both, Mode::Object, Mode::Array] {
            for outer in [false, true] {
                assert_eq!(flat("5", "", outer, true, mode), ["-||-|5"]);
            }
        }
        for (text, shown) in [("null", "null"), (r#""abc""#, r#""abc""#), ("true", "true")] {
            assert_eq!(
                flat(text, "", false, true, Mode::Both),
                [format!("-||-|{shown}")]
            );
        }
        // KEY and INDEX are those of the last step of PATH.
        for (text, path, row) in [
            (r#"{"a": {"b": 5}}"#, "a.b", "b|a.b|-|5"),
            (r#"{"a": [7, 8]}"#, "a[1]", "-|a[1]|1|8"),
            (r#"{"x y": 3}"#, "['x y']", "x y|['x y']|-|3"),
            (r#"{"a": null}"#, "a", "a|a|-|null"),
        ] {
            assert_eq!(flat(text, path, false, true, Mode::Both), [row], "{path}");
            assert!(
                flat(text, path, false, false, Mode::Both).is_empty(),
                "{path}"
            );
        }
        // Nothing is there: no row. (`undefined` is a SQL NULL in an array.)
        for (text, path) in [("5", "a"), (r#"{"a": 1}"#, "z"), ("[undefined]", "[0]")] {
            assert!(
                flat(text, path, false, true, Mode::Both).is_empty(),
                "{path}"
            );
        }
        // THIS is the scalar itself.
        let options = Options {
            outer: false,
            recursive: true,
            mode: Mode::Both,
        };
        let made = rows(
            json::parse("5", Duplicates::Reject).unwrap(),
            &Start::default(),
            options,
            &[Column::This],
            &mut MOST_TEXT.clone(),
        )
        .unwrap();
        assert_eq!(made[0].this.as_deref(), Some("5"));
    }

    #[test]
    fn arrays_and_objects_give_a_row_for_each_part() {
        assert_eq!(
            flat(r#"[10, "a", null]"#, "", false, false, Mode::Both),
            ["-|[0]|0|10", "-|[1]|1|\"a\"", "-|[2]|2|null"]
        );
        assert_eq!(
            flat(
                r#"{"b": 1, "a": [1, 2], "x y": 0}"#,
                "",
                false,
                false,
                Mode::Both
            ),
            ["a|a|-|[1,2]", "b|b|-|1", "x y|['x y']|-|0"]
        );
        for (empty, outer) in [("[]", "-||-|-"), ("{}", "-||-|-")] {
            assert_eq!(flat(empty, "", false, false, Mode::Both), [""; 0]);
            assert_eq!(flat(empty, "", true, false, Mode::Both), [outer]);
        }
        // A SQL NULL in an array has no row; the names of keys as recorded.
        assert_eq!(
            flat("[1,,2]", "", false, false, Mode::Both),
            ["-|[0]|0|1", "-|[2]|2|2"]
        );
        let names = r#"{"1x":1,"A$":1,"a.b":1,"it's":1,"select":1,"é":1,"":1}"#;
        let paths: Vec<String> = flat(names, "", false, false, Mode::Both)
            .iter()
            .map(|row| row.split('|').nth(1).unwrap().to_string())
            .collect();
        assert_eq!(
            paths,
            [
                "['']",
                "['1x']",
                "['A$']",
                "['a.b']",
                "['it\\'s']",
                "select",
                "é"
            ]
        );
        for scalar in ["1", "\"s\"", "null"] {
            assert!(
                flat(scalar, "", false, false, Mode::Both).is_empty(),
                "{scalar}"
            );
            assert_eq!(flat(scalar, "", true, false, Mode::Both), ["-|-|-|-"]);
        }
    }

    #[test]
    fn a_path_a_mode_and_recursion() {
        let doc = r#"{"a": [1, {"b": 2}], "c": {"d": 3}}"#;
        assert_eq!(
            flat(doc, "a", false, false, Mode::Both),
            ["-|a[0]|0|1", "-|a[1]|1|{\"b\":2}"]
        );
        assert_eq!(flat(doc, "c.d", false, false, Mode::Both), [""; 0]);
        assert_eq!(flat(doc, "missing", false, false, Mode::Both), [""; 0]);
        assert_eq!(
            flat(doc, "", false, true, Mode::Both),
            [
                "a|a|-|[1,{\"b\":2}]",
                "-|a[0]|0|1",
                "-|a[1]|1|{\"b\":2}",
                "b|a[1].b|-|2",
                "c|c|-|{\"d\":3}",
                "d|c.d|-|3"
            ]
        );
        assert_eq!(
            flat(r#"{"a": [1, 2]}"#, "", false, false, Mode::Array),
            [""; 0]
        );
        assert_eq!(flat("[1, 2]", "", false, false, Mode::Object), [""; 0]);
        assert_eq!(
            flat(r#"{"a": [1, {"b": 2}]}"#, "", false, true, Mode::Object),
            ["a|a|-|[1,{\"b\":2}]"]
        );
    }
}
