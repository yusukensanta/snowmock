//! Writing values into a table's columns, for `INSERT`, `UPDATE` and `MERGE`.
//!
//! Snowflake converts a new value to its column's type, but not from every
//! type ([`check_types`]), and names the table and the column when a value
//! doesn't fit ([`Target::stored`]). Both are recorded
//! (`crates/service/tests/recorded/`, 2026-12-25).

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, StringArray, new_null_array};
use arrow::datatypes::{
    DataType, Decimal128Type, Field, Float64Type, Time64NanosecondType, TimeUnit,
};
use arrow::util::display::{ArrayFormatter, FormatOptions};
use snowmock_core::{SfError, SfResult, SfType};

use crate::instants::{self, Stamp};
use crate::session_formats::{OWN_TEXT, Storing};
use crate::{
    ColumnSpec, StatementTime, cast, detect, engine_error, now, sf_type_of, sized, uuid_type,
    variant,
};

/// The table that a statement writes to.
#[derive(Debug, Clone, Default)]
pub struct Target {
    /// Its name as Snowflake's errors give it.
    pub table: String,
    /// Its columns, in order.
    pub columns: Vec<ColumnSpec>,
    /// Whether the statement is a `CREATE TABLE` that defines these columns.
    /// It has another error for a type that a column doesn't take, and takes
    /// any expression that is NULL in every row (recorded 2026-12-26).
    pub defines: bool,
    /// The columns of the query that are string constants in such a
    /// statement, which a semi-structured column reads as JSON (recorded
    /// 2026-12-27).
    pub constants: Vec<usize>,
    /// Whether the lengths of its text columns are those of the query, as in a
    /// `CREATE TABLE ... AS SELECT` without types.
    pub lengths_of_query: bool,
    /// Whether nothing is computed or written: the statement is only checked, as
    /// far as that goes without a row, for `EXPLAIN`.
    pub plan_only: bool,
}

impl From<Vec<ColumnSpec>> for Target {
    fn from(columns: Vec<ColumnSpec>) -> Self {
        Self {
            table: String::new(),
            columns,
            defines: false,
            constants: Vec::new(),
            lengths_of_query: false,
            plan_only: false,
        }
    }
}

/// Whether a column of type `to` takes values of type `from`.
pub(crate) fn takes(to: SfType, from: SfType) -> bool {
    let is_timestamp = matches!(
        from,
        SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } | SfType::TimestampTz { .. }
    );
    let is_number = matches!(from, SfType::Number { .. } | SfType::Float);
    let is_text = matches!(from, SfType::Varchar { .. });
    // It depends on the value inside ([`variant::read_as`]).
    if from == SfType::Variant && !matches!(to, SfType::Binary { .. }) {
        return true;
    }
    match to {
        SfType::Number { .. } | SfType::Float => is_number || is_text,
        SfType::Varchar { .. } => {
            !matches!(from, SfType::Binary { .. } | SfType::Array | SfType::Object)
        }
        SfType::Boolean => is_number || is_text || from == SfType::Boolean,
        SfType::Date | SfType::TimestampTz { .. } => {
            is_timestamp || is_text || from == SfType::Date
        }
        SfType::Time { .. } => is_timestamp || is_text || matches!(from, SfType::Time { .. }),
        SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } => {
            is_text
                || from == SfType::Date
                || (is_timestamp && !matches!(from, SfType::TimestampTz { .. }))
        }
        SfType::Binary { .. } => is_text || matches!(from, SfType::Binary { .. }),
        SfType::Variant => matches!(
            from,
            SfType::Variant
                | SfType::Object
                | SfType::Array
                | SfType::Number { .. }
                | SfType::Float
                | SfType::Boolean
                | SfType::Uuid
        ),
        SfType::Object | SfType::Array => from == to || from == SfType::Variant,
        SfType::Uuid => is_text || from == SfType::Uuid,
        SfType::Unknown(_) => false,
    }
}

/// `001010`: a `CREATE TABLE … AS SELECT` has it for every column that doesn't
/// take the query's type, the other statements for a time in a timestamp.
fn incompatible(to: SfType, from: SfType) -> SfError {
    SfError::new(
        "001010",
        "42846",
        format!("SQL compilation error:\nincompatible types: [{from}] and [{to}]"),
    )
}

/// Whether `column` takes values of type `from`: `Err` with Snowflake's error
/// if not.
pub(crate) fn check_type(column: &ColumnSpec, from: SfType) -> SfResult<()> {
    if takes(column.ty, from) {
        return Ok(());
    }
    if matches!(
        column.ty,
        SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } | SfType::TimestampTz { .. }
    ) && matches!(from, SfType::Time { .. })
    {
        return Err(incompatible(column.ty, from));
    }
    Err(variant::mismatch(
        &column.name,
        column.ty,
        &from.to_string(),
    ))
}

/// `002023` for the type of `field`.
fn mismatch(column: &ColumnSpec, field: &Field) -> SfError {
    let got = sf_type_of(field.data_type())
        .map(|t| sized::with_length(now::with_scale(t, field), field))
        .map_or_else(|_| field.data_type().to_string(), |t| t.to_string());
    variant::mismatch(&column.name, column.ty, &got)
}

/// Fails where a column doesn't take values of the type of its source field.
/// This is known before any row is read.
pub(crate) fn check_types<'a>(
    pairs: impl IntoIterator<Item = (&'a ColumnSpec, &'a Field)>,
) -> SfResult<()> {
    for (column, field) in pairs {
        if field.data_type().is_null() {
            continue;
        }
        // A column can't hold the difference of two timestamps, which the engine
        // would write as its own text or number (#1281).
        if crate::stamp_guard::is_difference(field.data_type()) {
            return Err(SfError::not_supported(format!(
                "result type {}",
                field.data_type()
            )));
        }
        // A type that snowmock has no name for is left to the conversion.
        let Ok(ty) = sf_type_of(field.data_type()) else {
            continue;
        };
        check_type(
            column,
            sized::with_length(now::with_scale(ty, field), field),
        )?;
    }
    Ok(())
}

/// [`check_types`] for a [`Target`] that a `CREATE TABLE` defines.
pub(crate) fn check_defined<'a>(
    pairs: impl IntoIterator<Item = (&'a ColumnSpec, &'a Field)>,
    constants: &[usize],
) -> SfResult<()> {
    for (at, (column, field)) in pairs.into_iter().enumerate() {
        if constants.contains(&at) && variant::Kind::of_sf(column.ty).is_some() {
            continue;
        }
        let Ok(ty) = sf_type_of(field.data_type()) else {
            continue;
        };
        let ty = sized::with_length(now::with_scale(ty, field), field);
        // Only NULLs have the length 0.
        let only_null = field.data_type().is_null() || ty == SfType::Varchar { length: 0 };
        if !only_null && !takes(column.ty, ty) {
            return Err(incompatible(column.ty, ty));
        }
    }
    Ok(())
}

/// `values` of a column of type `ty` without the digits after its scale. They
/// are cut toward the past, also before 1970 (recorded on Snowflake 10.44 on
/// 2026-12-25 for every statement that writes).
fn cut(ty: SfType, values: &ArrayRef) -> SfResult<ArrayRef> {
    let scale = match ty {
        SfType::Time { scale }
        | SfType::TimestampNtz { scale }
        | SfType::TimestampLtz { scale }
        | SfType::TimestampTz { scale }
            if scale < 9 =>
        {
            scale
        }
        _ => return Ok(Arc::clone(values)),
    };
    let step = 10_i64.pow(9 - u32::from(scale));
    Ok(match values.data_type() {
        DataType::Time64(TimeUnit::Nanosecond) => Arc::new(
            values
                .as_primitive::<Time64NanosecondType>()
                .unary::<_, Time64NanosecondType>(|v| v.div_euclid(step) * step),
        ),
        stored if Stamp::of(stored).is_some() => {
            instants::cut_column(values, scale.into()).map_err(|e| engine_error(&e))?
        }
        other => return Err(SfError::internal(format!("a {ty} column of {other}"))),
    })
}

/// The bytes a fixed-point column needs for the largest of `values`, which
/// have `from` digits after the point, once they have `to`.
fn width(values: &ArrayRef, from: i8, to: u8) -> u8 {
    let shift = i32::from(to) - i32::from(from);
    let power = 10_u128.checked_pow(shift.unsigned_abs());
    values
        .as_primitive::<Decimal128Type>()
        .iter()
        .flatten()
        .map(|v| {
            let scaled = match power {
                Some(power) if shift >= 0 => v.unsigned_abs().checked_mul(power),
                Some(power) => Some((v.unsigned_abs() + power / 2) / power),
                None => None,
            };
            match scaled {
                Some(v) if v <= 0x7f => 1,
                Some(v) if v <= 0x7fff => 2,
                Some(v) if v <= 0x7fff_ffff => 4,
                Some(v) if v <= 0x7fff_ffff_ffff_ffff => 8,
                _ => 16,
            }
        })
        .max()
        .unwrap_or(16)
}

/// `f` with six digits, as C's `%g` writes it.
fn general(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.into();
    }
    let text = format!("{f:.5e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let trim = |text: &str| {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            text.to_string()
        }
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if (-4..6).contains(&exponent) {
        let digits = usize::try_from(5 - exponent).unwrap_or(0);
        trim(&format!("{f:.digits$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
    }
}

/// One value as text.
fn shown(values: &ArrayRef, i: usize) -> String {
    if let Some(floats) = values.as_primitive_opt::<Float64Type>() {
        return general(floats.value(i));
    }
    ArrayFormatter::try_new(values.as_ref(), &FormatOptions::default())
        .map(|f| {
            f.value(i)
                .to_string()
                .trim_start_matches(OWN_TEXT)
                .to_string()
        })
        .unwrap_or_default()
}

/// Snowflake's error for the first of `values` that `convert` fails on, but
/// `SNOWMOCK-0001` for a timestamp that Snowflake has and the engine doesn't.
fn conversion_error(
    column: &ColumnSpec,
    values: &ArrayRef,
    convert: impl Fn(&ArrayRef) -> datafusion::error::Result<ArrayRef>,
) -> SfError {
    let (at, cause) = (0..values.len())
        .filter(|&i| values.is_valid(i))
        .find_map(|i| Some((i, convert(&values.slice(i, 1)).err()?)))
        .map_or((0, None), |(at, cause)| (at, Some(engine_error(&cause))));
    let sample = shown(values, at);
    let not_recognized = |code: &str, state: &str, what: &str| {
        SfError::new(code, state, format!("{what} '{sample}' is not recognized"))
    };
    let (precision, scale) = match column.ty {
        SfType::Boolean => return not_recognized("100037", "22018", "Boolean value"),
        SfType::Date => return not_recognized("100040", "22007", "Date"),
        SfType::Time { .. } => return not_recognized("100108", "22007", "Time"),
        SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } | SfType::TimestampTz { .. } => {
            // A date or a timestamp fails for nothing else.
            if instants::is_temporal(values.data_type()) {
                return detect::far_timestamp(Some(&sample));
            }
            return match cause {
                Some(cause) if detect::is_far_timestamp(&cause) => {
                    detect::far_timestamp(Some(&sample))
                }
                Some(cause) if cause.code.starts_with("SNOWMOCK") => cause,
                _ => not_recognized("100035", "22007", "Timestamp"),
            };
        }
        SfType::Number { precision, scale } => (precision, scale),
        _ => return cast::numeric_not_recognized(&sample),
    };
    let widest = DataType::Decimal128(38, 0);
    let bytes = match values.data_type() {
        DataType::Float32 | DataType::Float64 => cast::width_of_precision(precision.into()),
        DataType::Decimal128(_, from) => width(values, *from, scale),
        t if t.is_integer() => {
            arrow::compute::cast(values, &widest).map_or(16, |values| width(&values, 0, scale))
        }
        // Text: a number that doesn't fit, or no number.
        _ => {
            return if arrow::compute::kernels::cast::cast_with_options(
                &values.slice(at, 1),
                &widest,
                &arrow::compute::CastOptions {
                    safe: false,
                    ..Default::default()
                },
            )
            .is_ok()
            {
                SfError::new(
                    "100039",
                    "22003",
                    format!("Numeric value '{sample}' is out of range"),
                )
            } else {
                cast::numeric_not_recognized(&sample)
            };
        }
    };
    let null = if column.nullable {
        "nullable"
    } else {
        "not null"
    };
    SfError::new(
        "100046",
        "22003",
        format!(
            "Number out of representable range: type FIXED[SB{bytes}]({precision},{scale}){{{null}}}, value {sample}"
        ),
    )
}

/// `error` as Snowflake reports it for a value of `column` of `table`.
pub(crate) fn failed(table: &str, column: &str, mut error: SfError) -> SfError {
    if !error.code.starts_with("SNOWMOCK") {
        error.message = format!(
            "DML operation to table {table} failed on column {column} with error: {}",
            error.message
        );
    }
    error
}

impl Target {
    /// Whether `value`, longer than the `length` of its column, goes there all
    /// the same: `LOWER` makes `'İ'` two characters and keeps the length of its
    /// argument, and Snowflake doesn't check a value whose type fits (recorded
    /// 2026-12-30, #291). `field` is that of the query's column.
    fn lowered(&self, field: &Field, value: &str, length: usize) -> bool {
        let of_query = field.metadata().get(sized::LENGTH);
        let fits = of_query.and_then(|n| n.parse::<usize>().ok());
        (self.lengths_of_query || fits.is_some_and(|n| n <= length))
            && sized::longer_only_by_lower(value, length)
    }

    /// `error` as Snowflake reports it for a value of `column`.
    fn failed(&self, column: &ColumnSpec, error: SfError) -> SfError {
        failed(&self.table, &column.name, error)
    }

    /// `from`, whose type is that of `field`, as the stored type `to` of the
    /// column at `at`. A semi-structured column reads a `constant` string as
    /// JSON.
    pub(crate) fn stored(
        &self,
        at: usize,
        to: &DataType,
        source: (&Field, &ArrayRef),
        constant: bool,
        storing: &Storing,
    ) -> SfResult<ArrayRef> {
        self.convert(at, to, source, constant, storing, true)
    }

    /// [`Self::stored`]. Without `explain` the error for a value that doesn't
    /// convert has no text: to find that value takes a conversion of each.
    fn convert(
        &self,
        at: usize,
        to: &DataType,
        (field, from): (&Field, &ArrayRef),
        constant: bool,
        storing: &Storing,
        explain: bool,
    ) -> SfResult<ArrayRef> {
        let column = self
            .columns
            .get(at)
            .ok_or_else(|| SfError::internal("no such column"))?;
        if let Some(kind) = variant::Kind::of_sf(column.ty) {
            if self.defines && from.null_count() == from.len() {
                return Ok(new_null_array(to, from.len()));
            }
            let stored =
                variant::store(kind, from, constant).map_err(|e| self.failed(column, e))?;
            return stored.ok_or_else(|| mismatch(column, field));
        }
        if column.ty == SfType::Uuid {
            let read;
            let from = if variant::Kind::of(from.data_type()) == Some(variant::Kind::Variant) {
                read = variant::read_as(from, to, column.ty, storing)
                    .map_err(|e| self.failed(column, e))?;
                &read
            } else {
                from
            };
            let stored = uuid_type::stored(from).map_err(|e| self.failed(column, e))?;
            return stored.ok_or_else(|| mismatch(column, field));
        }
        // As the cast to VARCHAR has it, then with the check of its length.
        if matches!(column.ty, SfType::Varchar { .. }) && uuid_type::is_uuid(from.data_type()) {
            let field = Field::new(field.name(), DataType::Utf8, true);
            let texts = uuid_type::texts(from);
            return self.convert(at, to, (&field, &texts), constant, storing, explain);
        }
        let read;
        let from = match variant::Kind::of(from.data_type()) {
            Some(variant::Kind::Variant) => {
                read = variant::read_as(from, to, column.ty, storing)
                    .map_err(|e| self.failed(column, e))?;
                &read
            }
            Some(_) => return Err(mismatch(column, field)),
            None => from,
        };
        if let SfType::Binary { length } = column.ty {
            let length = usize::try_from(length).unwrap_or(usize::MAX);
            // What a VARIANT gave is hexadecimal already.
            let text = field.data_type().is_string();
            let encoding = if text { storing.binary_input()? } else { None };
            let hex = match encoding {
                Some(encoding) => encoding
                    .stored(from)
                    .map_err(|e| self.failed(column, engine_error(&e)))?,
                _ => Arc::clone(from),
            };
            return sized::column_bytes(&hex, length)
                .map_err(|e| self.failed(column, engine_error(&e)));
        }
        let cast = storing.convert(from, field, to).map_err(|e| {
            if !explain {
                return SfError::internal("a value that doesn't convert");
            }
            if to.is_string() {
                // An output format that isn't supported.
                return self.failed(column, engine_error(&e));
            }
            let error = conversion_error(column, from, |one| storing.convert(one, field, to));
            self.failed(column, error)
        })?;
        if let SfType::Varchar { length } = column.ty
            && !field.metadata().contains_key(sized::STORED_PATH)
        {
            let length = usize::try_from(length).unwrap_or(usize::MAX);
            if let Some(long) = cast
                .as_string::<i32>()
                .iter()
                .flatten()
                .find(|s| s.chars().count() > length && !self.lowered(field, s, length))
            {
                let error = SfError::new(
                    "100078",
                    "22000",
                    format!("String '{long}' is too long and would be truncated"),
                );
                return Err(self.failed(column, error));
            }
        }
        cut(column.ty, &cast)
    }

    /// `100072` when a NOT NULL column holds a NULL in `columns`.
    pub(crate) fn check_not_null(&self, columns: &[ArrayRef]) -> SfResult<()> {
        for (spec, values) in self.columns.iter().zip(columns) {
            if !spec.nullable && values.null_count() > 0 {
                return Err(self.failed(spec, null_error()));
            }
        }
        Ok(())
    }

    /// Row `row` of the table as `100090` shows it: every value as Snowflake
    /// stores it. A number is without its point, a date the days since 1970,
    /// a time or a timestamp counts units of the column's scale.
    pub(crate) fn row_values(&self, columns: &[ArrayRef], row: usize) -> String {
        let values: Vec<String> = self
            .columns
            .iter()
            .zip(columns)
            .map(|(spec, values)| raw(spec.ty, values, row))
            .collect();
        format!("[{}]", values.join(", "))
    }
}

/// A value that a column doesn't take.
#[derive(Debug, Clone)]
pub struct Refused {
    /// The value's row.
    pub row: usize,
    /// Why, as Snowflake's `COPY` says it.
    pub error: SfError,
}

/// The texts among `values` that the column `column` can't store, with the
/// error that writing each of them gives: what a `COPY` that goes on after an
/// error leaves out. A semi-structured column isn't checked but for NULL.
///
/// # Errors
/// An unknown time zone in `time`, whose formats the texts are read in, and
/// `SNOWMOCK-0001` for a text that Snowflake stores and snowmock can't.
pub fn refused(
    column: &ColumnSpec,
    values: &[Option<String>],
    time: &StatementTime,
) -> SfResult<Vec<Refused>> {
    let storing = Storing::new(time).map_err(|e| engine_error(&e))?;
    let schema = crate::file_schema(std::slice::from_ref(column))?;
    let to = schema.field(0).data_type();
    let target = Target::from(vec![column.clone()]);
    let mut found: Vec<Refused> = Vec::new();
    if variant::Kind::of_sf(column.ty).is_none() {
        let texts: ArrayRef = Arc::new(StringArray::from_iter(values));
        let text = Field::new("text", DataType::Utf8, true);
        // Halves of what fails, down to single values: most rows are good.
        let mut parts = vec![(0, values.len())];
        while let Some((start, len)) = parts.pop() {
            if len == 0 {
                continue;
            }
            let part = texts.slice(start, len);
            if len > 1 {
                let whole = target.convert(0, to, (&text, &part), false, &storing, false);
                if whole.is_err() {
                    let half = len / 2;
                    parts.push((start + half, len - half));
                    parts.push((start, half));
                }
            } else if let Err(error) = target.stored(0, to, (&text, &part), false, &storing) {
                // What snowmock can't do is no error of the file.
                if error.code.starts_with("SNOWMOCK") {
                    return Err(error);
                }
                found.push(Refused {
                    row: start,
                    error: in_copy(column, error),
                });
            }
        }
    }
    if !column.nullable {
        found.extend(
            (0..values.len())
                .filter(|&row| values[row].is_none())
                .map(|row| Refused {
                    row,
                    error: null_error(),
                }),
        );
    }
    Ok(found)
}

/// The rows among `rows` for which `column` can't store what `value` gives for
/// a part of them: the part's first row and its length. `value` fails where
/// the value itself can't be computed.
pub(crate) fn refused_parts(
    column: &ColumnSpec,
    field: &Field,
    rows: usize,
    storing: &Storing<'_>,
    value: &dyn Fn(usize, usize) -> SfResult<ArrayRef>,
) -> SfResult<Vec<Refused>> {
    let schema = crate::file_schema(std::slice::from_ref(column))?;
    let to = schema.field(0).data_type();
    let target = Target::from(vec![column.clone()]);
    let mut found = Vec::new();
    let mut parts = vec![(0, rows)];
    while let Some((start, len)) = parts.pop() {
        if len == 0 {
            continue;
        }
        let stored = value(start, len)
            .and_then(|from| target.convert(0, to, (field, &from), false, storing, len == 1));
        match stored {
            Ok(stored) if !column.nullable && stored.null_count() > 0 => {
                let nulls = (0..len).filter(|&at| stored.is_null(at));
                found.extend(nulls.map(|at| Refused {
                    row: start + at,
                    error: null_error(),
                }));
            }
            Ok(_) => {}
            // What snowmock can't do is no error of the file, wherever it is.
            Err(error) if len == 1 && error.code.starts_with("SNOWMOCK") => return Err(error),
            Err(error) if len == 1 => found.push(Refused {
                row: start,
                error: in_copy(column, error),
            }),
            Err(_) => {
                let half = len / 2;
                parts.push((start + half, len - half));
                parts.push((start, half));
            }
        }
    }
    Ok(found)
}

/// The error of writing a value in the words of a `COPY`, which names the
/// place itself.
fn in_copy(column: &ColumnSpec, mut error: SfError) -> SfError {
    let place = error.message.split_once(" with error: ");
    let Some((_, reason)) = place.filter(|(place, _)| place.starts_with("DML operation")) else {
        // It is the value that can't be computed, not the column that refuses it.
        return error;
    };
    error.message = reason.to_string();
    let long = error.message.strip_prefix("String '");
    let long = long.and_then(|m| m.strip_suffix("' is too long and would be truncated"));
    if let (SfType::Varchar { length }, Some(value)) = (column.ty, long) {
        return SfError::new(
            "100074",
            "54000",
            format!("User character length limit ({length}) exceeded by string '{value}'"),
        );
    }
    error
}

fn null_error() -> SfError {
    SfError::new(
        "100072",
        "22000",
        "NULL result in a non-nullable column".to_string(),
    )
}

/// One stored value, for [`Target::row_values`].
fn raw(ty: SfType, values: &ArrayRef, row: usize) -> String {
    if values.is_null(row) {
        return "NULL".into();
    }
    let units = |nanos: i128, scale: u8| nanos / 10_i128.pow(9 - u32::from(scale.min(9)));
    match (ty, values.data_type()) {
        (SfType::Varchar { .. }, _) => format!("\"{}\"", shown(values, row)),
        (SfType::Boolean, DataType::Boolean) => {
            u8::from(values.as_boolean().value(row)).to_string()
        }
        (SfType::Number { .. }, DataType::Decimal128(..)) => values
            .as_primitive::<Decimal128Type>()
            .value(row)
            .to_string(),
        (SfType::Date, DataType::Date32) => values
            .as_primitive::<arrow::datatypes::Date32Type>()
            .value(row)
            .to_string(),
        (SfType::Time { scale }, DataType::Time64(TimeUnit::Nanosecond)) => units(
            values
                .as_primitive::<Time64NanosecondType>()
                .value(row)
                .into(),
            scale,
        )
        .to_string(),
        (SfType::TimestampNtz { scale } | SfType::TimestampLtz { scale }, stored)
            if matches!(Stamp::of(stored), Some(Stamp::Ntz | Stamp::Ltz)) =>
        {
            match instants::value(values, row) {
                Ok(Some(at)) => units(at, scale).to_string(),
                _ => shown(values, row),
            }
        }
        // One number: the instant, and in its last 14 bits the minutes east of
        // UTC and 1440 (recorded 2026-12-26).
        (SfType::TimestampTz { scale }, stored) if Stamp::of(stored) == Some(Stamp::Tz) => {
            match instants::zoned_value(values, row) {
                Ok(Some((at, offset))) => {
                    ((units(at, scale) << 14) + i128::from(offset) + 1440).to_string()
                }
                _ => shown(values, row),
            }
        }
        (SfType::Binary { .. }, DataType::Binary) => {
            let bytes = values.as_binary::<i32>().value(row);
            bytes.iter().fold("0x".to_string(), |mut text, b| {
                let _ = std::fmt::Write::write_fmt(&mut text, format_args!("{b:02x}"));
                text
            })
        }
        (_, stored) if variant::Kind::of(stored).is_some() => {
            let text = variant::display_at(values, row, None).ok().flatten();
            text.unwrap_or_else(|| "NULL".into())
        }
        _ => shown(values, row),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use arrow::array::{
        BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float64Array, StringArray,
        Time64NanosecondArray,
    };

    #[test]
    fn floats_have_six_digits() {
        // Recorded in the `Row Values` of `100090`.
        for (value, text) in [
            (0.1, "0.1"),
            (2.5, "2.5"),
            (3.0, "3"),
            (-1_234_567.891, "-1.23457e+06"),
            (1e20, "1e+20"),
            (123_456_789.0, "1.23457e+08"),
            (0.000_012_345_67, "1.23457e-05"),
            (12_345.5, "12345.5"),
            (0.0, "0"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(general(value), text);
        }
    }

    #[test]
    fn row_values_are_the_stored_ones() {
        // Recorded: a row of the tables RV and RP.
        let column = |ty| ColumnSpec {
            id: 1,
            name: "C".into(),
            ty,
            nullable: true,
            fill: None,
        };
        let instant = 1_709_212_455_123_000_000;
        let cells: Vec<(SfType, ArrayRef, &str)> = vec![
            (
                SfType::Number {
                    precision: 10,
                    scale: 2,
                },
                Arc::new(
                    Decimal128Array::from(vec![150])
                        .with_precision_and_scale(10, 2)
                        .unwrap(),
                ),
                "150",
            ),
            (
                SfType::Float,
                Arc::new(Float64Array::from(vec![2.5])),
                "2.5",
            ),
            (
                SfType::TEXT,
                Arc::new(StringArray::from(vec!["a\"b\\c"])),
                "\"a\"b\\c\"",
            ),
            (
                SfType::Boolean,
                Arc::new(BooleanArray::from(vec![true])),
                "1",
            ),
            (
                SfType::Date,
                Arc::new(Date32Array::from(vec![19782])),
                "19782",
            ),
            (
                SfType::Time { scale: 9 },
                Arc::new(Time64NanosecondArray::from(vec![47_655_123_000_000])),
                "47655123000000",
            ),
            (
                SfType::Time { scale: 0 },
                Arc::new(Time64NanosecondArray::from(vec![47_655_000_000_000])),
                "47655",
            ),
            (
                SfType::TimestampNtz { scale: 9 },
                instants::column(
                    false,
                    std::iter::once(Ok(Some(instant))),
                    crate::ltz::overflow,
                )
                .unwrap(),
                "1709212455123000000",
            ),
            (
                SfType::TimestampNtz { scale: 3 },
                instants::column(
                    false,
                    std::iter::once(Ok(Some(instant))),
                    crate::ltz::overflow,
                )
                .unwrap(),
                "1709212455123",
            ),
            (
                SfType::Binary { length: 10 },
                Arc::new(BinaryArray::from(vec![&[0xab_u8][..]])),
                "0xab",
            ),
            (
                SfType::TEXT,
                Arc::new(StringArray::from(vec![None::<&str>])),
                "NULL",
            ),
        ];
        let target = Target {
            plan_only: false,
            table: "T".into(),
            columns: cells.iter().map(|(ty, _, _)| column(*ty)).collect(),
            defines: false,
            constants: Vec::new(),
            lengths_of_query: false,
        };
        let values: Vec<ArrayRef> = cells.iter().map(|(_, v, _)| Arc::clone(v)).collect();
        let texts: Vec<&str> = cells.iter().map(|(_, _, text)| *text).collect();
        assert_eq!(
            target.row_values(&values, 0),
            format!("[{}]", texts.join(", "))
        );
    }
}
