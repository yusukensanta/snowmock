//! The text of a `FLOAT`, a `TIMESTAMP_NTZ` and a `TIME`.
//!
//! Snowflake writes them the same way wherever a value becomes text: in a cast,
//! in `||`, and as the argument of a function that takes a string. Recorded on
//! Snowflake 10.44 on 2026-12-25 (#394), with the default output formats:
//!
//! - A `TIMESTAMP_NTZ` is `2026-01-01 10:00:00.123`: always three fraction
//!   digits, the others cut off and not rounded.
//! - A `TIME` is `10:11:12`, without its fraction.
//! - A `FLOAT` is written as C's `%.15g` writes it: 15 significant digits
//!   without the zeros at the end, and an exponent of at least two digits below
//!   `1e-04` and from `1e+15`.
//!
//! These are the texts that a driver's session and a task get. A session of
//! Snowflake's SQL API writes a `FLOAT` with 17 digits.
//!
//! The engine's own casts write other text. Some casts are written and the
//! engine implies the others, so [`Rule`] replaces them after the engine has
//! added its own and before it computes constants. A function also keeps the
//! engine from reading `ts::VARCHAR = '...'` as a comparison of timestamps,
//! which is a different condition: two timestamps can have the same text.
//!
//! An `INSERT ... VALUES` passes each cell to its column as text. There
//! [`exact_cells`] keeps the digits that this text leaves out, and writes bytes
//! as hexadecimal.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray};
use arrow::compute::cast;
use arrow::datatypes::{
    DataType, Field, FieldRef, Float64Type, Time64NanosecondType, TimeUnit,
    TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
    TimestampSecondType,
};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::{Cast, ScalarFunction};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility, lit,
};
use datafusion::optimizer::AnalyzerRule;
use snowmock_core::{SfError, SfType};

use crate::date_trunc::civil_from_days;
use crate::ltz::{input_schema, map_named};

const DAY: i128 = 86_400_000_000_000;

/// How many significant digits a `FLOAT` has as text.
const FLOAT_DIGITS: usize = 15;

/// Whether the engine writes a value of this type as other text than Snowflake.
fn differs(ty: &DataType) -> bool {
    ty.is_floating() || matches!(ty, DataType::Timestamp(_, None) | DataType::Time64(_))
}

/// `array` as text. The types that this module doesn't write are cast by the
/// engine.
pub(crate) fn to_text(array: &ArrayRef) -> Result<ArrayRef> {
    macro_rules! timestamps {
        ($unit:ty, $nanos:expr) => {
            array
                .as_primitive::<$unit>()
                .iter()
                .map(|v| v.map(|v| timestamp(i128::from(v) * $nanos)))
                .collect::<StringArray>()
        };
    }
    let text = match array.data_type() {
        ty if ty.is_floating() => cast(array, &DataType::Float64)?
            .as_primitive::<Float64Type>()
            .iter()
            .map(|v| v.map(float))
            .collect(),
        DataType::Time64(_) => cast(array, &DataType::Time64(TimeUnit::Nanosecond))?
            .as_primitive::<Time64NanosecondType>()
            .iter()
            .map(|v| v.map(|v| time(i128::from(v))))
            .collect(),
        DataType::Timestamp(unit, None) => match unit {
            TimeUnit::Second => timestamps!(TimestampSecondType, 1_000_000_000),
            TimeUnit::Millisecond => timestamps!(TimestampMillisecondType, 1_000_000),
            TimeUnit::Microsecond => timestamps!(TimestampMicrosecondType, 1_000),
            TimeUnit::Nanosecond => timestamps!(TimestampNanosecondType, 1),
        },
        _ => return Ok(cast(array, &DataType::Utf8)?),
    };
    Ok(Arc::new(text))
}

/// The time of day `nanos` after midnight.
fn time(nanos: i128) -> String {
    let seconds = nanos / 1_000_000_000;
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// The wall clock `nanos` after 1970.
pub(crate) fn timestamp(nanos: i128) -> String {
    let days = i64::try_from(nanos.div_euclid(DAY)).unwrap_or(0);
    let (year, month, day) = civil_from_days(days);
    let in_day = nanos.rem_euclid(DAY);
    let millis = in_day / 1_000_000 % 1_000;
    format!("{year:04}-{month:02}-{day:02} {}.{millis:03}", time(in_day))
}

/// `value` as C's `%g` writes it with [`FLOAT_DIGITS`].
pub(crate) fn float(value: f64) -> String {
    if !value.is_finite() {
        // `NaN`, `inf` and `-inf`.
        return value.to_string();
    }
    let digits = FLOAT_DIGITS - 1;
    let scientific = format!("{value:.digits$e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trim = |text: &str| {
        let text = if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.')
        } else {
            text
        };
        text.to_string()
    };
    match usize::try_from(i64::try_from(digits).unwrap_or(0) - i64::from(exponent)) {
        Ok(decimals) if exponent >= -4 => trim(&format!("{value:.decimals$}")),
        _ => {
            let sign = if exponent < 0 { '-' } else { '+' };
            format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Text {
    /// Every digit of the value, for a cell that a column reads again.
    exact: bool,
    signature: Signature,
}

fn call(exact: bool, value: Expr) -> Expr {
    let udf = ScalarUDF::from(Text {
        exact,
        signature: Signature::any(1, Volatility::Immutable),
    });
    Expr::ScalarFunction(ScalarFunction::new_udf(Arc::new(udf), vec![value]))
}

impl ScalarUDFImpl for Text {
    fn name(&self) -> &str {
        if self.exact {
            "snowmock_exact_text"
        } else {
            "snowmock_text"
        }
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{} takes one argument", self.name());
        };
        // As through the engine's cast, the field's metadata stays.
        let field = Field::new(self.name(), DataType::Utf8, input.is_nullable());
        Ok(Arc::new(field.with_metadata(input.metadata().clone())))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name());
        };
        let array = value.to_array(args.number_rows)?;
        let text = if self.exact {
            cast(&array, &DataType::Utf8)?
        } else {
            to_text(&array)?
        };
        Ok(match value {
            ColumnarValue::Scalar(_) => {
                ColumnarValue::Scalar(ScalarValue::try_from_array(&text, 0)?)
            }
            ColumnarValue::Array(_) => ColumnarValue::Array(text),
        })
    }
}

/// Replaces the engine's casts to text of the types that this module writes.
#[derive(Debug)]
pub(crate) struct Rule;

impl AnalyzerRule for Rule {
    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.transform_up_with_subqueries(|node| {
            let schema = input_schema(&node)?;
            map_named(node, |e| rewrite(e, &schema))
        })
        .map(|t| t.data)
    }

    fn name(&self) -> &'static str {
        "snowmock_as_text"
    }
}

/// `expr` with its casts to text replaced.
fn rewrite(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_up(|e| {
        let (value, to) = match e {
            Expr::Cast(c) if is_ours(&c.expr, c.field.data_type(), schema)? => (c.expr, c.field),
            Expr::TryCast(c) if is_ours(&c.expr, c.field.data_type(), schema)? => (c.expr, c.field),
            e => return Ok(Transformed::no(e)),
        };
        let text = call(false, *value);
        Ok(Transformed::yes(if *to.data_type() == DataType::Utf8 {
            text
        } else {
            Expr::Cast(Cast::new(Box::new(text), to.data_type().clone()))
        }))
    })
}

fn is_ours(value: &Expr, to: &DataType, schema: &DFSchema) -> Result<bool> {
    Ok(to.is_string() && differs(&value.get_type(schema)?))
}

/// The type of a cell, as Snowflake's errors name it: a constant has the
/// length of what it holds.
fn cell_type(cell: &Expr, from: &DataType) -> SfType {
    let length = |n: usize| u32::try_from(n.max(1)).unwrap_or(u32::MAX);
    match cell {
        Expr::Literal(ScalarValue::Binary(Some(b)), _) => SfType::Binary {
            length: length(b.len()),
        },
        Expr::Literal(ScalarValue::Utf8(Some(t)), _) => SfType::Varchar {
            length: length(t.chars().count()),
        },
        _ if from.is_binary() => SfType::Binary {
            length: snowmock_sql::CAST_BINARY_LENGTH,
        },
        _ if from.is_string() => SfType::Varchar {
            length: snowmock_sql::CAST_VARCHAR_LENGTH,
        },
        _ => crate::sf_type_of(from).unwrap_or(SfType::Variant),
    }
}

/// Checks the cells that a `VALUES` list has for a column `to` of bytes or of
/// text, and writes bytes as hexadecimal, which is how a `BINARY` column reads
/// text. Whether there were any bytes.
fn hex_cells(
    rows: &mut [Vec<Expr>],
    index: usize,
    to: &DataType,
    schema: &DFSchema,
) -> Result<bool> {
    let failed = |code: &str, what: String| {
        let message = format!("SQL compilation error:\n{what}");
        DataFusionError::External(Box::new(SfError::new(code, "22000", message)))
    };
    // Whether the cells so far are bytes; `None` while all are NULL.
    let mut bytes = None;
    for row in rows {
        let Some(mut cell) = row.get_mut(index) else {
            continue;
        };
        // A cell that a rewrite before this one changed keeps its name.
        while let Expr::Alias(alias) = cell {
            cell = alias.expr.as_mut();
        }
        // The value itself, before the list has it as text.
        let (value, as_text) = match cell {
            Expr::Cast(c) if c.field.data_type().is_string() => (c.expr.as_mut(), true),
            cell => (cell, false),
        };
        let from = value.get_type(schema)?;
        if from.is_null() {
            continue;
        }
        if !as_text && !from.is_string() {
            // A list with its own types, whose columns are checked by name.
            return Ok(false);
        }
        let ty = cell_type(value, &from);
        // Bytes don't go together with anything else in one column.
        if *bytes.get_or_insert(from.is_binary()) != from.is_binary() {
            return Err(failed(
                "002013",
                format!("Invalid data type [{ty}] in VALUES clause"),
            ));
        }
        let takes = if to.is_binary() {
            from.is_binary() || from.is_string()
        } else {
            !from.is_binary()
        };
        if !takes {
            let column = if to.is_binary() { "BINARY" } else { "VARCHAR" };
            return Err(failed(
                "002023",
                format!(
                    "Expression type does not match column data type, expecting {column} but got \
                     {ty}"
                ),
            ));
        }
        if from.is_binary() {
            let hex = vec![std::mem::take(value), lit(i64::from(i32::MAX)), lit(false)];
            let udf = Arc::new(crate::sized::varchar_cast());
            *value = Expr::ScalarFunction(ScalarFunction::new_udf(udf, hex));
        }
    }
    Ok(bytes == Some(true))
}

/// `plan` with every digit in the cells of a `VALUES` list that `columns`, the
/// types an `INSERT` writes them to, read again. A query has no such columns.
/// It comes after [`crate::ltz::rewrite`], which writes the cells that are a
/// `TIMESTAMP_LTZ` and can change which ones are.
pub(crate) fn exact_cells(plan: LogicalPlan, columns: &[DataType]) -> Result<LogicalPlan> {
    if columns.is_empty() {
        return Ok(plan);
    }
    plan.transform_up(|node| {
        let LogicalPlan::Values(mut values) = node else {
            return Ok(Transformed::no(node));
        };
        let schema = DFSchema::empty();
        let mut changed = false;
        for (index, to) in columns.iter().enumerate() {
            if to.is_binary() || to.is_string() {
                changed |= hex_cells(&mut values.values, index, to, &schema)?;
            }
        }
        for row in &mut values.values {
            for (cell, to) in row.iter_mut().zip(columns) {
                // A cell that the rewrite before this one changed keeps its name.
                let mut cell = cell;
                while let Expr::Alias(alias) = cell {
                    cell = alias.expr.as_mut();
                }
                if let Expr::Cast(c) = cell
                    && !to.is_string()
                    && is_ours(&c.expr, c.field.data_type(), &schema)?
                {
                    *c.expr = call(true, std::mem::take(c.expr.as_mut()));
                    changed = true;
                }
            }
        }
        Ok(Transformed::new_transformed(
            LogicalPlan::Values(values),
            changed,
        ))
    })
    .map(|t| t.data)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use super::*;
    use crate::Engine;

    #[test]
    fn floats_are_written_with_15_digits() {
        // Recorded on Snowflake 10.44 on 2026-12-25 in a task (#394).
        for (value, text) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (100.0, "100"),
            (1.5, "1.5"),
            (0.1, "0.1"),
            (2.675, "2.675"),
            (0.1 + 0.2, "0.3"),
            (123_456.789, "123456.789"),
            (1_234_567.891_234_567, "1234567.89123457"),
            (1e14, "100000000000000"),
            (999_999_999_999_999.0, "999999999999999"),
            (999_999_999_999_999.5, "1e+15"),
            (1e15, "1e+15"),
            (-1e15, "-1e+15"),
            (2.5e15, "2.5e+15"),
            (9_999_999_999_999_995.0, "1e+16"),
            (123_456_789_012_345_678.0, "1.23456789012346e+17"),
            (1e20, "1e+20"),
            (1e100, "1e+100"),
            (f64::MAX, "1.79769313486232e+308"),
            (0.0001, "0.0001"),
            (0.000_099_999_999_999_999_99, "0.0001"),
            (0.00001, "1e-05"),
            (0.000_012_34, "1.234e-05"),
            (1.5e-7, "1.5e-07"),
            (1e-300, "1e-300"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
        ] {
            assert_eq!(float(value), text);
        }
    }

    fn query(expr: &str) -> Value {
        let engine = Engine::new(PartitionStore::in_memory());
        let sql = format!(
            "select {expr} as r from (select arrow_cast('2026-01-01 10:00:00.12', \
             'Timestamp(Nanosecond, None)') t, date '2026-01-01' d, time '10:00:00.5' tm, \
             cast(1e20 as double) f, cast(1 as double) one)"
        );
        let result = engine.query(&sql, vec![], Timestamp::from_micros(0));
        result.unwrap_or_else(|e| panic!("{expr}: {e:?}")).rows[0][0].clone()
    }

    #[test]
    fn every_conversion_gives_the_same_text() {
        // Recorded on Snowflake 10.44 on 2026-12-25 (#394).
        for (expr, text) in [
            ("t::varchar", "2026-01-01 10:00:00.120"),
            ("try_cast(t as varchar)", "2026-01-01 10:00:00.120"),
            ("t || ''", "2026-01-01 10:00:00.120"),
            ("'x' || tm", "x10:00:00"),
            ("'x' || one", "x1"),
            (
                "concat(t, '|', d, '|', tm)",
                "2026-01-01 10:00:00.120|2026-01-01|10:00:00",
            ),
            ("concat_ws('/', t, d)", "2026-01-01 10:00:00.120/2026-01-01"),
            ("replace(t::varchar, ' ', '_')", "2026-01-01_10:00:00.120"),
            ("upper(f::varchar)", "1E+20"),
        ] {
            assert_eq!(query(expr), Value::Text(text.into()), "{expr}");
        }
        assert_eq!(
            query("t::varchar = '2026-01-01 10:00:00.12'"),
            Value::Boolean(false)
        );
        assert_eq!(
            query("t::varchar = '2026-01-01 10:00:00.120'"),
            Value::Boolean(true)
        );
    }

    #[test]
    fn timestamps_are_cut_to_milliseconds() {
        // Recorded on Snowflake 10.44 on 2026-12-25 (#394).
        assert_eq!(timestamp(-1), "1969-12-31 23:59:59.999");
        assert_eq!(timestamp(-719_162 * DAY), "0001-01-01 00:00:00.000");
        assert_eq!(timestamp(2_932_897 * DAY - 1), "9999-12-31 23:59:59.999");
        assert_eq!(time(DAY - 1), "23:59:59");
    }
}
