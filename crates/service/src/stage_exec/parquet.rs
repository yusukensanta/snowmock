//! Parquet records as values for `COPY` and for queries over staged files
//! (`snowmock-exec`, `load/records.rs`, has the rules).

use snowmock_core::{SfError, SfResult, SfType, Timestamp};
use snowmock_exec::SessionFormats;
use snowmock_exec::load::{ParquetFormat, ParquetRows};
use snowmock_sql::{Keys, keys_read};
use snowmock_storage::stage::{Unread, read_parquet_values};

use super::{Loading, Origin, Plan, Source, parquet_rows, semi_structured};

/// The error for the Parquet file `file` that is not read.
pub(super) fn unread(file: &str, limit: u64, why: Unread) -> SfError {
    match why {
        Unread::NotParquet => not_parquet(),
        Unread::TooLarge => snowmock_exec::load::too_large(file, limit),
    }
}

/// The error for a file that isn't Parquet (recorded 2026-12-25).
fn not_parquet() -> SfError {
    SfError::new(
        "100152",
        "22000",
        "Error parsing the parquet file: Invalid: Parquet magic bytes not found in footer. \
         Either the file is corrupted or this is not a parquet file.\n  \
         Row 0 starts at line 0, column \n  \
         If you would like to continue loading when an error is encountered, use other values \
         such as 'SKIP_FILE' or 'CONTINUE' for the ON_ERROR option. For more information on \
         loading options, please run 'info loading_data' in a SQL client.",
    )
}

/// The options of a Parquet file format.
#[derive(Debug, Clone, Copy)]
pub(super) struct ParquetOptions {
    pub binary_as_text: bool,
    /// `USE_LOGICAL_TYPE`, if it was given.
    pub logical_types: Option<bool>,
    pub vectorized: bool,
}

impl ParquetOptions {
    /// How whole records are read as values.
    fn of_values(self) -> SfResult<ParquetFormat> {
        if self.vectorized {
            // It gives other values, for example keys for NULL (recorded).
            return Err(SfError::not_supported(
                "USE_VECTORIZED_SCANNER = TRUE for Parquet records as VARIANT values",
            ));
        }
        Ok(ParquetFormat {
            binary_as_text: self.binary_as_text,
            logical_types: self.logical_types.unwrap_or(false),
            nested: true,
        })
    }

    /// How columns are read that go to their targets as text:
    /// `BINARY_AS_TEXT` and `USE_LOGICAL_TYPE`.
    fn of_texts(self) -> (bool, bool, ParquetFormat) {
        let columns = self.of_columns();
        (columns.binary_as_text, self.logical(), columns)
    }

    /// Whether the newer logical types count: the vectorized scanner knows
    /// them unless `USE_LOGICAL_TYPE` says otherwise.
    pub(super) fn logical(self) -> bool {
        self.logical_types.unwrap_or(self.vectorized)
    }

    /// How single columns are read as values. The vectorized scanner has
    /// other defaults (recorded 2026-12-25).
    fn of_columns(self) -> ParquetFormat {
        ParquetFormat {
            binary_as_text: self.binary_as_text && !self.vectorized,
            logical_types: self.logical_types.unwrap_or(self.vectorized),
            nested: !self.vectorized,
        }
    }
}

/// Adds the rows of one Parquet file for a `COPY`, and returns how many there
/// were. Columns that go to their target as text are read as such, which is
/// all that `write_pandas` asks for; the rest are values.
pub(super) fn copy_rows(
    origin: (&str, Timestamp),
    bytes: Vec<u8>,
    options: ParquetOptions,
    (plan, columns): (&Plan, &[(&str, SfType)]),
    formats: &SessionFormats,
    into: &mut Loading<'_>,
) -> SfResult<u64> {
    let text = |i: usize| match plan {
        _ if columns.get(i).is_none_or(|(_, ty)| semi_structured(*ty)) => false,
        Plan::Items(sources) => matches!(sources.get(i), Some(Source::Element(_))),
        Plan::ByName { .. } => true,
        Plan::Positional => false,
    };
    let texts = (0..columns.len()).filter(|i| text(*i)).count();
    if texts == columns.len() {
        return parquet_rows(
            origin.0,
            bytes,
            options.of_texts(),
            (plan, columns, formats),
            into,
            &text,
        );
    }
    if texts > 0 {
        let bytes = bytes.clone();
        parquet_rows(
            origin.0,
            bytes,
            options.of_texts(),
            (plan, columns, formats),
            into,
            &text,
        )?;
    }
    let keys = match plan {
        Plan::Items(sources) => keys_read(sources.iter().filter_map(|source| match source {
            Source::Expr(expr, _) => Some(expr.as_str()),
            _ => None,
        }))?,
        _ => Keys::All,
    };
    value_rows(origin, bytes, options, (plan, columns, &keys), into)
}

/// Adds the rows of one Parquet file, whose path in the stage is `file`, as
/// far as they are values: the record, when `into` has a place for `$1`, its
/// columns that go to semi-structured target columns, and where the rows are
/// from. Of the record only what is read of it: `keys`. Returns how many rows
/// there are.
pub(super) fn value_rows(
    (file, modified): (&str, Timestamp),
    bytes: Vec<u8>,
    options: ParquetOptions,
    (plan, columns, keys): (&Plan, &[(&str, SfType)], &Keys),
    into: &mut Loading<'_>,
) -> SfResult<u64> {
    let (batches, numbers) =
        read_parquet_values(bytes, into.limit).map_err(|why| unread(file, into.limit, why))?;
    let rows = ParquetRows {
        file,
        batches: &batches,
        numbers: &numbers,
        zone: into.zone,
    };
    if let Some((_, records)) = into.fields.first_mut() {
        records.extend(rows.records(options.of_values()?, &|name| keys.has(name))?);
    }
    // Whether the target column at `index` takes the file's column `n` as a value.
    let takes = |index: usize, n: &str| match (plan, columns.get(index)) {
        (_, Some((_, ty))) if !semi_structured(*ty) => false,
        (Plan::Items(sources), _) => {
            matches!(sources.get(index), Some(Source::Element(e)) if e == n)
        }
        (Plan::ByName { case_sensitive }, Some((name, _))) => {
            n == *name || !case_sensitive && n.eq_ignore_ascii_case(name)
        }
        _ => false,
    };
    let wanted = |n: &str| (0..columns.len()).any(|index| takes(index, n));
    let found = rows.stored_columns(options.of_columns(), &wanted)?;
    // This scanner has JSON null for a NULL that it finds by name (recorded).
    let null = (options.vectorized && matches!(plan, Plan::ByName { .. })).then_some("null");
    for (index, cells) in into.cells.iter_mut().enumerate() {
        let is_value = match (plan, columns.get(index)) {
            (_, Some((_, ty))) if !semi_structured(*ty) => false,
            (Plan::Items(sources), _) => matches!(sources.get(index), Some(Source::Element(_))),
            (Plan::ByName { .. }, _) => true,
            (Plan::Positional, _) => false,
        };
        if !is_value {
            continue;
        }
        let mut same = found.iter().filter(|(column, _)| takes(index, column));
        match (same.next(), same.next()) {
            (Some((a, _)), Some((b, _))) => {
                return Err(SfError::not_supported(format!(
                    "COPY from a Parquet file with the columns '{a}' and '{b}', which name the \
                     same target ('{file}')"
                )));
            }
            (Some((_, values)), None) => cells.extend(
                values
                    .iter()
                    .map(|value| value.clone().or_else(|| null.map(str::to_string))),
            ),
            // A column the file doesn't have is NULL in every row.
            (None, _) => cells.extend(std::iter::repeat_n(None, rows.rows())),
        }
    }
    let name: std::rc::Rc<str> = file.into();
    into.origins.extend(
        (1..)
            .take(rows.rows())
            .map(|row| Origin::of_object(&name, modified, row)),
    );
    Ok(u64::try_from(rows.rows()).unwrap_or(u64::MAX))
}
