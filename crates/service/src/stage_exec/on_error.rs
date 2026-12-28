//! A `COPY INTO <table>` that goes on after an error (`ON_ERROR`), or that
//! only looks for errors (`VALIDATION_MODE`).
//!
//! Without them the first error ends the statement, so `stage_exec.rs` can
//! leave the conversion of values to one `INSERT`. Here each file is checked
//! before anything is written: the reader goes on after a record that it
//! can't read, and the engine says which texts their columns don't take, or
//! for which records the expressions of a transformation fail. What
//! is left goes the same way as without errors. What counts as an error, the
//! limits and the results are recorded (2026-12-25, `docs/internals/stages.md`).

use std::collections::{BTreeMap, BTreeSet};

use snowmock_catalog::LoadedFile;
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_exec::{
    ColumnSpec, HeldColumn, OWN_TEXT, Refused, SessionFormats, Texts, load, refused,
};
use snowmock_sql::Compiled;
use snowmock_sql::stage::{CopyInto, OptionValue};
use snowmock_storage::stage::StageStore;

use super::{
    CopyOptions, FileFormat, FileLoad, Loading, Origin, Picked, Plan, RECORDS, ROW, Selected,
    Source, Stage, column, column_text, copy_output, csv_rows, inserted_items, invalid, misfits,
    number, push_objects, quoted, records_from, remote_file_not_found, semi_structured, text,
};
use crate::catalog_exec::{CatalogExec, Output};

/// What a `COPY` does with a file that has errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OnError {
    /// `ABORT_STATEMENT`: nothing is loaded.
    Abort,
    /// `CONTINUE`: its good rows are loaded.
    Continue,
    /// `SKIP_FILE`, `SKIP_FILE_<n>`: it is left out when it has as many errors.
    SkipFile(u64),
    /// `'SKIP_FILE_<n>%'`: the same with a part of its rows.
    SkipPercent(u64),
}

/// The words of an option, and as an error shows them.
fn words(key: &str, value: &OptionValue) -> SfResult<(String, String)> {
    match value {
        OptionValue::Word(w) => Ok((w.to_ascii_uppercase(), w.clone())),
        OptionValue::Text(w) => Ok((w.to_ascii_uppercase(), format!("'{w}'"))),
        _ => Err(invalid(key, "a list")),
    }
}

impl OnError {
    pub(super) fn read(key: &str, value: &OptionValue) -> SfResult<Self> {
        let (word, shown) = words(key, value)?;
        let limit = |n: &str| n.parse::<u64>().map_err(|_| invalid(key, &shown));
        match word.as_str() {
            "ABORT_STATEMENT" => Ok(Self::Abort),
            "CONTINUE" => Ok(Self::Continue),
            "SKIP_FILE" => Ok(Self::SkipFile(1)),
            _ => match word.strip_prefix("SKIP_FILE_") {
                Some(rest) => match rest.strip_suffix('%') {
                    Some(n) => match limit(n)? {
                        n @ 0..=100 => Ok(Self::SkipPercent(n)),
                        _ => Err(invalid(key, &shown)),
                    },
                    None => limit(rest).map(Self::SkipFile),
                },
                None => Err(invalid(key, &shown)),
            },
        }
    }

    /// The `error_limit` of a file with `rows` records.
    fn limit(self, rows: u64) -> u64 {
        match self {
            Self::Abort => 1,
            Self::Continue => rows,
            Self::SkipFile(n) => n,
            Self::SkipPercent(n) => {
                let part = u128::from(rows) * u128::from(n) / 100;
                u64::try_from(part).unwrap_or(u64::MAX).max(1)
            }
        }
    }
}

/// `VALIDATION_MODE`: nothing is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Validation {
    /// `RETURN_<n>_ROWS`; all of them for `RETURN_ROWS`.
    Rows(usize),
    /// `RETURN_ERRORS`; `RETURN_ALL_ERRORS` (`all`) looks at files that were
    /// loaded before too.
    Errors { all: bool },
}

impl Validation {
    pub(super) fn read(key: &str, value: &OptionValue) -> SfResult<Self> {
        let (word, shown) = words(key, value)?;
        match word.as_str() {
            "RETURN_ERRORS" => Ok(Self::Errors { all: false }),
            "RETURN_ALL_ERRORS" => Ok(Self::Errors { all: true }),
            "RETURN_ROWS" => Ok(Self::Rows(usize::MAX)),
            _ => word
                .strip_prefix("RETURN_")
                .and_then(|rest| rest.strip_suffix("_ROWS"))
                .and_then(|n| n.parse().ok())
                .map(Self::Rows)
                .ok_or_else(|| invalid(key, &shown)),
        }
    }
}

/// Something wrong at a place in a file.
#[derive(Debug, Clone)]
pub(super) struct Failure {
    /// Snowflake's error.
    pub(super) error: SfError,
    /// The file's path in its stage.
    pub(super) file: String,
    /// The line.
    pub(super) line: u64,
    /// The position in the line; 0 for a record that is an object, whose
    /// number `line` is then, and for a string that a line break ends.
    pub(super) character: usize,
    /// The record's number in the file.
    pub(super) row: u64,
    /// The line the record starts on.
    pub(super) row_line: u64,
    /// Where the next record starts, or a place after the file's end.
    pub(super) next: (u64, usize),
    /// The column, as [`column_text`] names it; empty for the value of an
    /// object, for which Snowflake gives no place.
    pub(super) column: String,
    /// 0 for a record that can't be read, and the number of the target column
    /// for a value: the order of `RETURN_ERRORS`.
    pub(super) order: usize,
    /// For a JSON value that can't be read: the bytes of the file up to
    /// where reading goes on.
    pub(super) end: Option<usize>,
}

/// The place after the end of any file.
pub(super) const FILE_END: (u64, usize) = (u64::MAX, 1);

impl Failure {
    /// The error of a statement that ends with this. `hint`: with the advice
    /// about `ON_ERROR`, which a `VALIDATION_MODE` doesn't give.
    pub(super) fn into_error(self, hint: bool) -> SfError {
        // What is wrong with a header comes without it (recorded).
        // Nor does what snowmock can't do, which no `ON_ERROR` goes past.
        let hint = hint
            && self.error.code != super::header::HEADER_CODE
            && !self.error.code.starts_with("SNOWMOCK");
        let (row, line) = (self.row, self.line);
        let starts = if self.row_line == line {
            String::new()
        } else {
            format!(" starts at line {}", self.row_line)
        };
        let hint = if hint {
            "\n  If you would like to continue loading when an error is encountered, use other \
             values such as 'SKIP_FILE' or 'CONTINUE' for the ON_ERROR option. For more \
             information on loading options, please run 'info loading_data' in a SQL client."
        } else {
            ""
        };
        SfError::new(
            &self.error.code,
            &self.error.sqlstate,
            format!(
                "{}\n  File '{}', line {line}, character {}\n  Row {row}{starts}, column {}{hint}",
                self.error.message, self.file, self.character, self.column
            ),
        )
    }

    /// The kind of error, as a `VALIDATION_MODE` names it.
    fn category(&self) -> &'static str {
        match self.error.code.as_str() {
            "100014" | "100016" | "100065" | "100066" | "100068" | "100080" => "parsing",
            "100072" => "check_constraint",
            _ if self.end.is_some() => "parsing",
            _ => "conversion",
        }
    }
}

/// What a `COPY` that goes on after errors did with a file.
pub(super) struct Summary {
    status: &'static str,
    parsed: u64,
    loaded: u64,
    limit: u64,
    seen: u64,
    /// The first error, and its place unless it is about the whole file.
    first: Option<(String, Option<Place>)>,
}

/// A line, the position in it, and the column.
type Place = (u64, Option<(usize, String)>);

impl Summary {
    /// A file that isn't there.
    fn missing(shown: &str) -> Self {
        Self::unreadable(remote_file_not_found(shown).message)
    }

    /// A file of which nothing was read.
    fn unreadable(error: String) -> Self {
        Self {
            status: "LOAD_FAILED",
            parsed: 0,
            loaded: 0,
            limit: 1,
            seen: 1,
            first: Some((error, None)),
        }
    }

    /// The columns of the result after the file's name.
    pub(super) fn row(self) -> Vec<Value> {
        let (error, place) = match self.first {
            Some((error, place)) => (text(error), place),
            None => (Value::Null, None),
        };
        let mut row = vec![
            text(self.status),
            number(self.parsed),
            number(self.loaded),
            number(self.limit),
            number(self.seen),
            error,
        ];
        row.extend(match place {
            Some((line, Some((character, column)))) => {
                [number(line), number(count(character)), text(column)]
            }
            Some((line, None)) => [number(line), Value::Null, Value::Null],
            None => [Value::Null, Value::Null, Value::Null],
        });
        row
    }
}

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// The content of a file with the places of its lines.
struct Content {
    text: String,
    lines: Vec<usize>,
}

impl Content {
    fn new(text: String) -> Self {
        let ends = text.match_indices('\n').map(|(at, _)| at + 1);
        let lines = std::iter::once(0).chain(ends).collect();
        Self { text, lines }
    }

    /// The byte at a line and a position in it, counted from 1.
    fn offset(&self, (line, character): (u64, usize)) -> usize {
        let line = usize::try_from(line).unwrap_or(usize::MAX);
        let Some(&start) = line.checked_sub(1).and_then(|at| self.lines.get(at)) else {
            return self.text.len();
        };
        let mut chars = self.text[start..].char_indices();
        chars
            .nth(character.saturating_sub(1))
            .map_or(self.text.len(), |(at, _)| start + at)
    }
}

/// A file that was read and checked.
struct Checked {
    content: Content,
    /// Its good and its bad rows, but for those that couldn't be read.
    rows: usize,
    /// The bad ones among them, by their place.
    bad: BTreeSet<usize>,
    /// How many records it has.
    parsed: u64,
    /// How many of them are bad.
    seen: u64,
    /// What is wrong, in the file's order; of the values of a JSON file that
    /// can't be read only the first.
    failures: Vec<Failure>,
}

/// What a `COPY` loads: how, and into what.
pub(super) struct Job<'a> {
    pub(super) copy: &'a CopyInto,
    pub(super) format: &'a FileFormat,
    pub(super) plan: &'a Plan,
    pub(super) stage: &'a Stage,
    pub(super) typed: &'a [(&'a str, SfType)],
    /// The session's formats.
    pub(super) formats: SessionFormats,
    pub(super) purge: bool,
}

/// Adds rows of `from` to `to`, those for which `keep` holds.
fn append(to: &mut Loading<'_>, from: Loading<'_>, keep: impl Fn(usize) -> bool) {
    let pairs = to.cells.iter_mut().zip(from.cells);
    for (to, from) in pairs {
        let kept = from.into_iter().enumerate().filter(|(at, _)| keep(*at));
        to.extend(kept.map(|(_, value)| value));
    }
    for ((_, to), (_, from)) in to.fields.iter_mut().zip(from.fields) {
        let kept = from.into_iter().enumerate().filter(|(at, _)| keep(*at));
        to.extend(kept.map(|(_, value)| value));
    }
    let kept = from.origins.into_iter().enumerate();
    let kept = kept.filter(|(at, _)| keep(*at));
    to.origins.extend(kept.map(|(_, origin)| origin));
}

/// Whether `error`, which reading a file gave, is about its header, or says
/// that it is no Parquet file.
fn unreadable(job: &Job<'_>, error: &SfError) -> bool {
    if error.code == "100152" {
        return true;
    }
    let codes = [super::header::HEADER_CODE, "100014", "100065", "100066"];
    matches!(job.plan, Plan::ByName { .. }) && codes.contains(&error.code.as_str())
}

fn null_error() -> SfError {
    SfError::new(
        "100072",
        "22000",
        "NULL result in a non-nullable column".to_string(),
    )
}

/// The failure of the value of a row for the target column at `index`.
fn failure(read: &Loading<'_>, (row, index): (usize, usize), mut error: SfError) -> Failure {
    error.message = error.message.replace(super::PADDED, "");
    let origin: &Origin = &read.origins[row];
    if origin.line == 0 {
        // Snowflake gives the record's number as the line, and nothing else.
        return Failure {
            error,
            file: origin.file.to_string(),
            line: origin.row,
            character: 0,
            row: origin.row,
            row_line: origin.row,
            next: origin.next,
            column: String::new(),
            order: index + 1,
            end: None,
        };
    }
    // A NULL is wrong for the record, not at its place.
    let start = (error.code != "100072").then(|| origin.starts.get(index));
    let (line, character) = start.flatten().copied().unwrap_or((origin.line, 1));
    Failure {
        error,
        file: origin.file.to_string(),
        line,
        character,
        row: origin.row,
        row_line: origin.line,
        next: origin.next,
        column: column_text(read.column(index)),
        order: index + 1,
        end: None,
    }
}

/// The error of a text from a Parquet file that doesn't convert to `ty`, as
/// Snowflake has it for a VARIANT.
fn as_variant(error: SfError, value: Option<&str>, ty: SfType) -> SfError {
    let Some(value) = value.filter(|_| !matches!(&*error.code, "100072" | "100074")) else {
        return error;
    };
    // A text that was made for the column to refuse says itself why.
    if load::is_refused(value) {
        return load::refused_cell(SfError::new("100071", "22000", value));
    }
    let value = value.trim_start_matches(OWN_TEXT);
    let to = match ty {
        SfType::Number { .. } => "FIXED".to_string(),
        SfType::Float => "REAL".to_string(),
        ty => {
            let name = ty.to_string();
            name.split('(').next().unwrap_or_default().to_string()
        }
    };
    let shown = if value.parse::<f64>().is_ok() {
        value.to_string()
    } else {
        format!("\"{value}\"")
    };
    let message = format!("Failed to cast variant value {shown} to {to}");
    SfError::new("100071", "22000", message)
}

/// The failure of a value of a JSON file that isn't JSON.
fn broken_object(job: &Job<'_>, path: &str, found: &load::BrokenFile) -> Failure {
    let broken = &found.broken;
    let message = format!("Error parsing JSON: {}", broken.reason);
    let columns: Vec<&str> = job.typed.iter().map(|(name, _)| *name).collect();
    Failure {
        error: SfError::new("100069", "22P02", message),
        file: job.stage.in_bucket(path),
        line: broken.line,
        character: broken.character,
        row: found.row + 1,
        row_line: found.start,
        next: FILE_END,
        column: super::broken_column(job.plan, &columns).to_string(),
        order: 0,
        end: Some(found.end),
    }
}

/// Adds a failure for every row when the table has a `NOT NULL` column that
/// the statement doesn't name and that has no DEFAULT. Snowflake's error
/// names the first column of the statement (recorded 2026-12-25).
fn check_unnamed(read: &Loading<'_>, by_row: &mut BTreeMap<usize, Vec<Failure>>) {
    let mut columns = read.table.columns.iter();
    let unnamed = columns.any(|c| {
        let filled = c.nullable || c.default.is_some() || c.identity.is_some();
        !filled && !read.columns.contains(&c.name.as_str())
    });
    if unnamed {
        for row in 0..read.origins.len() {
            let failure = failure(read, (row, 0), null_error());
            by_row.entry(row).or_default().push(failure);
        }
    }
}

impl CatalogExec<'_> {
    /// Fails for what this module doesn't do.
    pub(super) fn check_tolerant(job: &Job<'_>, validation: Option<Validation>) -> SfResult<()> {
        if validation.is_some() && matches!(job.plan, Plan::ByName { .. }) {
            return Err(SfError::new(
                "002353",
                "0A000",
                "SQL compilation error:\nMATCH_BY_COLUMN_NAME cannot be used with the \
                 VALIDATION_MODE because VALIDATION_MODE does not support COPY with transform.",
            ));
        }
        if validation.is_some() && job.copy.select.is_some() {
            return Err(SfError::new(
                "002352",
                "0A000",
                "SQL compilation error:\nVALIDATION_MODE does not support COPY with transform.",
            ));
        }
        if validation.is_some()
            && let Some(first) = job.copy.columns.first()
        {
            return Err(SfError::new(
                "002302",
                "0A000",
                format!(
                    "SQL Compilation error: Expression '{first}' not supported within a VALIDATE \
                     expression."
                ),
            ));
        }
        let mut names = BTreeSet::new();
        if let Some(twice) = job.copy.columns.iter().find(|c| !names.insert(*c)) {
            return Err(SfError::new(
                "002025",
                "42S21",
                format!("SQL compilation error:\nduplicate column name '{twice}'"),
            ));
        }

        Ok(())
    }

    /// Reads `file` into `into`, which is empty, and looks for its errors.
    #[allow(clippy::too_many_lines)] // One arm for each file type, and then what is common.
    fn check_file(
        &mut self,
        job: &Job<'_>,
        file: &Selected,
        stages: &StageStore,
        into: &mut Loading<'_>,
        // All the broken values of a JSON file, not only the first.
        every: bool,
    ) -> SfResult<Checked> {
        let path = job.stage.path(&file.file);
        let origin = (path, file.file.last_modified);
        let bytes = stages.read(&file.file.key)?;
        // Of a JSON file, the values that the column refuses as they are.
        let mut refused_whole = Vec::new();
        let mut failures = Vec::new();
        // The broken values of a JSON file, of which `failures` gets one.
        let mut unread = 0;
        let mut content = String::new();
        let mut by_row: BTreeMap<usize, Vec<Failure>> = BTreeMap::new();
        let parsed = match job.format {
            FileFormat::Csv(csv) => {
                content = load::text(path, bytes, csv.compression, stages.max_decompressed())?;
                csv_rows(
                    origin,
                    &content,
                    csv,
                    (job.plan, &job.formats),
                    into,
                    &mut |failure| {
                        failures.push(failure);
                        Ok(())
                    },
                )?
            }
            FileFormat::Json(json) => {
                let text = load::text(path, bytes, json.compression, stages.max_decompressed())?;
                let read = load::json_all(&text, *json);
                let records = read.values.iter().map(|(row, record)| (*row, record));
                push_objects(origin, records, job.plan, into);
                refused_whole = misfits(&text, *json, job.plan, (into.table, into.columns));
                let broken = |b| broken_object(job, path, &b);
                if every && read.broken > 0 {
                    failures.extend(load::json_errors(&text, *json).into_iter().map(broken));
                } else {
                    failures.extend(read.first.into_iter().map(broken));
                }
                unread = read.broken;
                count(read.values.len()) + unread
            }
            FileFormat::Parquet(options) => {
                let rows = super::parquet::copy_rows(
                    origin,
                    bytes,
                    *options,
                    (job.plan, job.typed),
                    &job.formats,
                    into,
                )?;
                // Columns that are only text come without them.
                if into.origins.is_empty() {
                    let name: std::rc::Rc<str> = path.into();
                    let origins = (1..=rows).map(|row| Origin::of_object(&name, origin.1, row));
                    into.origins.extend(origins);
                }
                rows
            }
        };
        let texts = match job.format {
            FileFormat::Csv(_) => {
                let computed = |s: &Source| matches!(s, Source::Expr(..));
                !matches!(job.plan, Plan::Items(sources) if sources.iter().any(computed))
            }
            FileFormat::Json(_) => false,
            FileFormat::Parquet(_) => super::as_text(job.plan, job.format, job.typed),
        };
        if texts {
            for index in 0..into.columns.len() {
                self.check_column(into, index, &mut by_row)?;
            }
        } else if !into.origins.is_empty() {
            for (index, mut refused) in self.refused_records(job, into)? {
                // A field that is no JSON is told as without a transformation.
                if refused.error.code == "100069"
                    && let Plan::Items(sources) = job.plan
                    && let Source::Field(..) = sources[index]
                    && let Some(value) = &into.cells[index][refused.row]
                {
                    refused.error.message = format!("Error parsing JSON: {value}");
                }
                // Text of a Parquet file beside values.
                let ty = job.typed[index].1;
                if into.parquet
                    && !semi_structured(ty)
                    && let Some(value) = into.cells[index].get(refused.row)
                {
                    refused.error = as_variant(refused.error, value.as_deref(), ty);
                }
                let failure = failure(into, (refused.row, index), refused.error);
                by_row.entry(refused.row).or_default().push(failure);
            }
        }
        check_unnamed(into, &mut by_row);
        for misfit in refused_whole {
            // The records of one file are in the order of their numbers.
            let Ok(row) = into.origins.binary_search_by_key(&misfit.row, |o| o.row) else {
                continue;
            };
            // In place of what the column's conversion says.
            let failure = Failure {
                error: SfError::new("100069", "22P02", misfit.message),
                file: job.stage.in_bucket(path),
                line: 0,
                character: 0,
                row: misfit.row,
                row_line: misfit.row_line,
                next: FILE_END,
                column: super::broken_column(job.plan, into.columns).to_string(),
                order: 1,
                end: Some(misfit.end),
            };
            by_row.insert(row, vec![failure]);
        }
        let bad: BTreeSet<usize> = by_row.keys().copied().collect();
        let seen = unread.max(count(failures.len())) + count(bad.len());
        for mut found in by_row.into_values() {
            // The length of a string counts only in a record that is right
            // otherwise.
            let only_length = |f: &Failure| f.error.code == "100074";
            if !found.iter().all(only_length) {
                found.retain(|f| !only_length(f));
            }
            failures.append(&mut found);
        }
        // Stable: those of one record stay in the order of the columns.
        failures.sort_by_key(|f| f.row);
        Ok(Checked {
            content: Content::new(content),
            rows: into.origins.len(),
            bad,
            parsed,
            seen,
            failures,
        })
    }

    /// The values that the INSERT of these records would fail on.
    fn refused_records(
        &mut self,
        job: &Job<'_>,
        read: &Loading<'_>,
    ) -> SfResult<Vec<(usize, Refused)>> {
        let held = self.held_records((job.plan, job.typed), &read.cells, read, true)?;
        let from = records_from(job.copy.alias.as_deref());
        let binds = self.binds;
        let exec = self.with_held(binds, vec![held], read.texts());
        let texts = exec.text_items(job.plan, job.typed, &from)?;
        let mut items = inserted_items(job.plan, job.typed, (read.objects(), read.parquet), &texts);
        items.push(quoted(ROW));
        let sql = format!("SELECT {} FROM {from}", items.join(", "));
        let Compiled::Query(query) = snowmock_sql::compile(&sql)? else {
            return Err(SfError::internal("the items of a COPY are no query"));
        };
        let columns: Vec<String> = read.columns.iter().map(|c| (*c).to_string()).collect();
        exec.refused_by(read.table, &columns, &query).map_err(|e| {
            // The numbers of the rows beside an aggregate.
            if e.code == "000979" {
                return SfError::not_supported("ON_ERROR with an aggregate in the transformation");
            }
            e
        })
    }

    /// Adds the failures of the values for the target column at `index`.
    fn check_column(
        &self,
        read: &Loading<'_>,
        index: usize,
        by_row: &mut BTreeMap<usize, Vec<Failure>>,
    ) -> SfResult<()> {
        let name = read.columns[index];
        let Some(target) = read.table.columns.iter().find(|c| c.name == name) else {
            return Err(SfError::internal("no such column"));
        };
        let spec = ColumnSpec {
            id: target.id,
            name: target.name.clone(),
            ty: target.ty,
            nullable: target.nullable,
            fill: None,
        };
        let values = &read.cells[index];
        let mut time = self.statement_time();
        time.formats = time.formats.for_texts(read.texts());
        let mut found: Vec<(usize, SfError)> = refused(&spec, values, &time)
            .map_err(|e| {
                let cells: Vec<_> = read.cells.iter().map(Vec::as_slice).collect();
                read.located(&cells, e)
            })?
            .into_iter()
            .map(|r| (r.row, r.error))
            .collect();
        if semi_structured(target.ty) {
            let texts = values.iter().enumerate();
            found.extend(texts.filter_map(|(row, value)| {
                let value = value.as_ref().filter(|v| !load::is_json(v))?;
                let message = format!("Error parsing JSON: {value}");
                Some((row, SfError::new("100069", "22P02", message)))
            }));
            if !target.nullable {
                // Blank text, for one, is no value.
                let nested = target.ty != SfType::Variant;
                let texts = values.iter().enumerate();
                let nulls = texts.filter(|(_, text)| {
                    let text = text.as_deref();
                    text.is_some_and(|text| load::is_json_null(text, nested))
                });
                found.extend(nulls.map(|(row, _)| (row, null_error())));
            }
        }
        for (row, error) in found {
            // The values of a Parquet file are VARIANT on Snowflake.
            let error = if read.objects() {
                as_variant(error, values[row].as_deref(), target.ty)
            } else {
                error
            };
            let failure = failure(read, (row, index), error);
            by_row.entry(row).or_default().push(failure);
        }
        Ok(())
    }

    /// `COPY` with an `ON_ERROR` other than `ABORT_STATEMENT`.
    pub(super) fn copy_tolerant(
        &mut self,
        job: &Job<'_>,
        options: &CopyOptions<'_>,
        picked: Picked,
        stages: &StageStore,
        mut into: Loading<'_>,
    ) -> SfResult<Option<(Output, Vec<String>)>> {
        let (on_error, failed_only) = (options.on_error, options.failed_only);
        let mut done: Vec<(String, FileLoad)> = Vec::new();
        let mut loads: Vec<LoadedFile> = Vec::new();
        let mut keys: Vec<String> = Vec::new();
        let mut purged: Vec<String> = Vec::new();
        for file in picked.files {
            if keys.contains(&file.file.key) {
                done.push((file.shown, FileLoad::Repeated));
                continue;
            }
            let mut read = into.empty();
            let checked = match self.check_file(job, &file, stages, &mut read, false) {
                // Then the file can't be read at all.
                Err(e) if unreadable(job, &e) => {
                    keys.push(file.file.key);
                    // One that ends in an enclosure has no text (recorded).
                    let told = [super::header::HEADER_CODE, "100152"].contains(&&*e.code);
                    let error = if told { e.message } else { String::new() };
                    // Nor the advice of a statement that ends (recorded).
                    let error = match error.split_once("\n  Row 0 ") {
                        Some((error, _)) => error.to_string(),
                        None => error,
                    };
                    let summary = Summary::unreadable(error);
                    done.push((file.shown, FileLoad::Checked(summary)));
                    continue;
                }
                checked => checked?,
            };
            let limit = on_error.limit(checked.parsed);
            let good = count(checked.rows - checked.bad.len());
            let failed = (checked.seen > 0 && good == 0)
                || (on_error != OnError::Continue && checked.seen >= limit);
            let first = checked.failures.into_iter().next().map(|f| {
                let place = (!f.column.is_empty()).then_some((f.character, f.column));
                let place = (f.line, place);
                (f.error.message, Some(place))
            });
            let summary = Summary {
                status: match (failed, checked.seen) {
                    (true, _) => "LOAD_FAILED",
                    (false, 0) => "LOADED",
                    (false, _) => "PARTIALLY_LOADED",
                },
                parsed: checked.parsed,
                loaded: if failed { 0 } else { good },
                limit,
                seen: checked.seen,
                first,
            };
            // A file that failed is tried again by the next COPY.
            if !failed {
                append(&mut into, read, |at| !checked.bad.contains(&at));
                let (name, version) = job.stage.loaded_as(&file.file);
                loads.push(LoadedFile {
                    file: name,
                    md5: version,
                    rows: good,
                    loaded_on: self.now,
                });
                if job.purge {
                    purged.push(file.file.key.clone());
                }
            }
            keys.push(file.file.key);
            done.push((file.shown, FileLoad::Checked(summary)));
        }
        let missing = picked.missing.into_iter().map(|shown| {
            let summary = Summary::missing(&shown);
            (shown, FileLoad::Checked(summary))
        });
        done.extend(missing);
        let loaded = picked.loaded.into_iter();
        done.extend(loaded.map(|file| (file.shown, FileLoad::Repeated)));

        into.loads = loads;
        let rows = !into.origins.is_empty();
        let written =
            self.insert_loaded(rows, job.copy, (job.plan, job.format, job.typed), into)?;
        Ok(written.then(|| (copy_output(done, failed_only), purged)))
    }

    /// `COPY` with a `VALIDATION_MODE`.
    pub(super) fn validate(
        &mut self,
        job: &Job<'_>,
        validation: Validation,
        picked: &Picked,
        stages: &StageStore,
        mut into: Loading<'_>,
    ) -> SfResult<Output> {
        let mut rows = Vec::new();
        let mut left = match validation {
            Validation::Rows(n) => n,
            Validation::Errors { .. } => usize::MAX,
        };
        if let (Validation::Rows(_), Some(shown)) = (validation, picked.missing.first()) {
            return Err(SfError::new("100112", "22000", not_found(shown)));
        }
        let mut keys = BTreeSet::new();
        for file in &picked.files {
            // Rows of CSV files are all that is looked at; of JSON and
            // Parquet files every one has to be good (recorded).
            let csv = matches!(job.format, FileFormat::Csv(_));
            if left == 0 && csv {
                break;
            }
            // Once, however often FILES names it.
            if !keys.insert(&file.file.key) {
                continue;
            }
            let mut read = into.empty();
            let every = matches!(validation, Validation::Errors { .. });
            let checked = match self.check_file(job, file, stages, &mut read, every) {
                Ok(checked) => checked,
                // A damaged Parquet file is a row of the errors; with rows
                // asked for, the error comes without advice (recorded).
                Err(mut e) if e.code == "100152" => {
                    if every {
                        rows.push(damaged_row(job.stage.path(&file.file), &e));
                        continue;
                    }
                    if let Some(at) = e.message.find("\n  If you would like") {
                        e.message.truncate(at);
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            // Where Snowflake says that a value is, which its column
            // refuses, needs more than is kept of it.
            if !csv && checked.failures.iter().any(|f| f.end.is_none()) {
                return Err(SfError::not_supported(
                    "VALIDATION_MODE for a value of a JSON or Parquet file that its column refuses",
                ));
            }
            // A broken record counts the ones before it (recorded).
            let failures = checked.failures.into_iter().map(|mut f| {
                f.row -= u64::from(f.end.is_some());
                f
            });
            if every {
                // A file's records that can't be read come first, then its
                // bad values column by column (recorded 2026-12-26).
                let mut failures: Vec<Failure> = failures.collect();
                failures.sort_by_key(|f| f.order);
                rows.extend(failures.into_iter().map(|f| error_row(&checked.content, f)));
                continue;
            }
            // The rows that are asked for must be good, whatever comes after.
            // Of JSON and Parquet files all records must be (recorded).
            if let Some(first) = { failures }.next() {
                let before = read.origins.iter().filter(|o| o.row < first.row);
                if !csv || before.count() < left {
                    return Err(first.into_error(false));
                }
            }
            append(&mut into, read, |at| at < left);
            left -= checked.rows.min(left);
        }
        if matches!(validation, Validation::Rows(_)) {
            return match job.format {
                FileFormat::Csv(_) => self.rows_of(job, &into),
                _ => self.values_of(job, &into),
            };
        }
        for shown in &picked.missing {
            let path = shown.strip_prefix(&job.stage.shown).unwrap_or(shown);
            rows.push(missing_row(shown, path));
        }
        let numbers = SfType::Number {
            precision: 18,
            scale: 0,
        };
        let columns = [
            ("ERROR", SfType::TEXT),
            ("FILE", SfType::TEXT),
            ("LINE", numbers),
            ("CHARACTER", numbers),
            ("BYTE_OFFSET", numbers),
            ("CATEGORY", SfType::TEXT),
            ("CODE", numbers),
            ("SQL_STATE", SfType::TEXT),
            ("COLUMN_NAME", SfType::TEXT),
            ("ROW_NUMBER", numbers),
            ("ROW_START_LINE", numbers),
            ("REJECTED_RECORD", SfType::TEXT),
        ];
        Ok(Output {
            columns: columns.map(|(name, ty)| column(name, ty)).into(),
            rows,
            scan: None,
        })
    }

    /// The rows of records that are values, as the `INSERT` would make them.
    fn values_of(&mut self, job: &Job<'_>, read: &Loading<'_>) -> SfResult<Output> {
        // Without a record there is nothing to say what the values are.
        if read.origins.is_empty() {
            let items: Vec<String> = job
                .typed
                .iter()
                .map(|(name, ty)| format!("NULL::{ty} AS {}", quoted(name)))
                .collect();
            let sql = format!("SELECT {} LIMIT 0", items.join(", "));
            let Compiled::Query(query) = snowmock_sql::compile(&sql)? else {
                return Err(SfError::internal("the rows of a COPY are no query"));
            };
            return self.run_query(query);
        }
        let held = self.held_records((job.plan, job.typed), &read.cells, read, false)?;
        let from = records_from(job.copy.alias.as_deref());
        let binds = self.binds;
        let exec = self.with_held(binds, vec![held], read.texts());
        let texts = exec.text_items(job.plan, job.typed, &from)?;
        let items = inserted_items(job.plan, job.typed, (read.objects(), read.parquet), &texts);
        let items: Vec<String> = items
            .iter()
            .zip(job.typed)
            .map(|(item, (name, ty))| format!("({item})::{ty} AS {}", quoted(name)))
            .collect();
        let sql = format!("SELECT {} FROM {from}", items.join(", "));
        let Compiled::Query(query) = snowmock_sql::compile(&sql)? else {
            return Err(SfError::internal("the rows of a COPY are no query"));
        };
        let mut out = exec.run_query(query)?;
        out.scan = None;
        Ok(out)
    }

    /// The rows that were read, as values of the target columns.
    fn rows_of(&mut self, job: &Job<'_>, read: &Loading<'_>) -> SfResult<Output> {
        let spec = |i: usize| ColumnSpec {
            id: 0,
            name: format!("$c{i}"),
            ty: SfType::TEXT,
            nullable: true,
            fill: None,
        };
        let cells = read.cells.iter().enumerate();
        let held = cells
            .map(|(i, values)| (spec(i), HeldColumn::Texts(values)))
            .collect();
        let held = self.engine.hold_columns(
            RECORDS.map(str::to_string),
            held,
            read.origins.len(),
            self.now,
        )?;
        let items: Vec<String> = job
            .typed
            .iter()
            .enumerate()
            .map(|(i, (name, ty))| {
                let value = if semi_structured(*ty) {
                    format!("PARSE_JSON(\"$c{i}\")")
                } else {
                    format!("\"$c{i}\"")
                };
                format!("{value}::{ty} AS {}", quoted(name))
            })
            .collect();
        let sql = format!(
            "SELECT {} FROM {}",
            items.join(", "),
            RECORDS.map(quoted).join(".")
        );
        let Compiled::Query(query) = snowmock_sql::compile(&sql)? else {
            return Err(SfError::internal("the rows of a COPY are no query"));
        };
        let binds = self.binds;
        let mut out = self
            .with_held(binds, vec![held], Texts::Session)
            .run_query(query)?;
        out.scan = None;
        Ok(out)
    }
}

/// A row of `VALIDATION_MODE = RETURN_ERRORS`.
fn error_row(content: &Content, failure: Failure) -> Vec<Value> {
    let category = failure.category();
    // A record that is a value has no text of its own (recorded).
    let (offset, rejected) = if let Some(end) = failure.end {
        (number(count(end)), Value::Null)
    } else {
        let start = content.offset((failure.row_line, 1));
        let end = content.offset(failure.next).max(start);
        let offset = match failure.character {
            0 => 0,
            character => content.offset((failure.line, character)),
        };
        let mut record = &content.text[start..end];
        // The file's last line is shown without its end.
        if end == content.text.len() {
            let line = record.strip_suffix('\n');
            record = line.map_or(record, |line| line.strip_suffix('\r').unwrap_or(line));
        }
        (number(count(offset)), text(record))
    };
    vec![
        text(failure.error.message),
        text(failure.file),
        number(failure.line),
        number(count(failure.character)),
        offset,
        text(category),
        number(failure.error.code.parse().unwrap_or(0)),
        text(failure.error.sqlstate),
        text(failure.column),
        number(failure.row),
        number(failure.row_line),
        rejected,
    ]
}

/// The row of `RETURN_ERRORS` for a Parquet file that can't be read.
fn damaged_row(path: &str, error: &SfError) -> Vec<Value> {
    let (message, _) = error
        .message
        .split_once('\n')
        .unwrap_or((&error.message, ""));
    vec![
        text(message),
        text(path),
        Value::Null,
        Value::Null,
        Value::Null,
        text("other"),
        number(100_152),
        text("22000"),
        Value::Null,
        number(0),
        number(0),
        Value::Null,
    ]
}

/// The row for a file that isn't there. Snowflake shows its address in the
/// bucket; here it is the one that `COPY` shows.
fn missing_row(shown: &str, path: &str) -> Vec<Value> {
    vec![
        text(not_found(shown)),
        text(path),
        Value::Null,
        Value::Null,
        Value::Null,
        text("other"),
        number(100_112),
        text("22000"),
        Value::Null,
        number(0),
        number(0),
        Value::Null,
    ]
}

/// What a `VALIDATION_MODE` says about a file that isn't there.
fn not_found(shown: &str) -> String {
    format!(
        "Remote file '@{shown}' was not found. There are several potential causes. The file might \
         not exist. The required credentials may be missing or invalid. If you are running a copy \
         command, please make sure files are not deleted when they are being loaded or files are \
         not being loaded into two different tables concurrently with auto purge option."
    )
}

/// Everything expected here is recorded on Snowflake (2026-12-25).
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::Fixture;

    const CSV: &str = "FILE_FORMAT = (TYPE = CSV FIELD_OPTIONALLY_ENCLOSED_BY = '\"')";
    const COUNTS: &str = "use file format option error_on_column_count_mismatch=false to ignore \
                          this error";

    /// The table `LT` and four files, three of them with errors.
    fn fixture() -> Fixture {
        let f = Fixture::new();
        f.run("create table lt (a int, b varchar(5), c date)");
        for (name, content) in [
            (
                "good.csv",
                "1,one,2026-01-01\n2,two,2026-01-02\n3,three,2026-01-03\n",
            ),
            (
                "bad.csv",
                "11,one,2026-01-01\nx,two,2026-01-02\n13,toolongvalue,2026-01-03\n\
                 14,four,notadate\n15,five,2026-01-05\n",
            ),
            ("cols.csv", "21,a\n22,b,2026-01-01,extra\n23,c,2026-01-01\n"),
            (
                "quote.csv",
                "31,\"a\",2026-01-01\n32,\"b\"x,2026-01-01\n33,\"c\",2026-01-01\n",
            ),
        ] {
            f.put("PUT file:///x @s/f", name, content);
        }
        f
    }

    /// Each file's result, by name: `name status parsed loaded limit seen`.
    fn copied(f: &Fixture, options: &str) -> Vec<String> {
        let mut rows: Vec<_> = f
            .texts(&format!("COPY INTO lt FROM @s/f/ {CSV} {options}"))
            .iter()
            .map(|row| row[..6.min(row.len())].join(" "))
            .collect();
        rows.sort();
        rows
    }

    fn ids(f: &Fixture) -> String {
        f.texts("select a from lt order by a").concat().join(",")
    }

    /// The one `OBJECT` or `ARRAY` column takes only objects or arrays
    /// (recorded on Snowflake 2026-12-26, #637).
    #[test]
    fn a_json_value_that_its_column_refuses() {
        let f = Fixture::new();
        f.run("create table ar (a array not null)");
        let data = "{\"a\":1}\n[1]\n{\"b\":2}\n\"x\"\nnull\n{\"c\":\"é\"}\n5\n";
        f.put("PUT file:///x @s/j", "v.json", data);
        let copy = "COPY INTO ar FROM @s/j/ FILE_FORMAT = (TYPE = JSON)";
        let shown = |row: &Vec<String>| {
            let [error, _, line, character, offset, .., number, start, _] = row.as_slice() else {
                panic!("{row:?}");
            };
            format!("{error}|{line} {character} {offset} {number} {start}")
        };
        let errors = f.texts(&format!("{copy} VALIDATION_MODE = RETURN_ERRORS"));
        let errors: Vec<String> = errors.iter().map(shown).collect();
        let not = "Error parsing JSON: not an array";
        assert_eq!(
            errors,
            [
                format!("{not}|0 0 7 0 1"),
                format!("{not}|0 0 19 2 2"),
                format!("{not}|0 0 23 3 3"),
                "Error parsing JSON: ''|0 0 29 4 4".to_string(),
                format!("{not}|0 0 39 5 6"),
                format!("{not}|0 0 42 6 6"),
            ]
        );
        let loaded = f.texts(&format!("{copy} ON_ERROR = CONTINUE"));
        assert_eq!(loaded[0][2..6].join(" "), "7 1 7 6");
        assert_eq!(f.texts("select count(*) from ar")[0][0], "1");
        // Before a broken value, a plain load and a few rows name the same.
        f.put("PUT file:///x @s/k", "w.json", "5\n{bad\n");
        for options in ["", "VALIDATION_MODE = RETURN_1_ROWS"] {
            let copy = format!("COPY INTO ar FROM @s/k/ FILE_FORMAT = (TYPE = JSON) {options}");
            let error = f.error(&copy);
            assert!(error.message.contains("not an array"), "{error}");
        }
    }

    #[test]
    fn each_on_error_has_its_limit() {
        let f = fixture();
        for (on_error, files, loaded) in [
            (
                "CONTINUE",
                [
                    "bad.csv PARTIALLY_LOADED 5 2 5 3",
                    "cols.csv PARTIALLY_LOADED 3 1 3 2",
                    "good.csv LOADED 3 3 3 0",
                    "quote.csv PARTIALLY_LOADED 3 2 3 1",
                ],
                "1,2,3,11,15,23,31,33",
            ),
            (
                "SKIP_FILE",
                [
                    "bad.csv LOAD_FAILED 5 0 1 3",
                    "cols.csv LOAD_FAILED 3 0 1 2",
                    "good.csv LOADED 3 3 1 0",
                    "quote.csv LOAD_FAILED 3 0 1 1",
                ],
                "1,2,3",
            ),
            (
                "SKIP_FILE_3",
                [
                    "bad.csv LOAD_FAILED 5 0 3 3",
                    "cols.csv PARTIALLY_LOADED 3 1 3 2",
                    "good.csv LOADED 3 3 3 0",
                    "quote.csv PARTIALLY_LOADED 3 2 3 1",
                ],
                "1,2,3,23,31,33",
            ),
            (
                "'skip_file_50%'",
                [
                    "bad.csv LOAD_FAILED 5 0 2 3",
                    "cols.csv LOAD_FAILED 3 0 1 2",
                    "good.csv LOADED 3 3 1 0",
                    "quote.csv LOAD_FAILED 3 0 1 1",
                ],
                "1,2,3",
            ),
            (
                "'SKIP_FILE_70%'",
                [
                    "bad.csv LOAD_FAILED 5 0 3 3",
                    "cols.csv LOAD_FAILED 3 0 2 2",
                    "good.csv LOADED 3 3 2 0",
                    "quote.csv PARTIALLY_LOADED 3 2 2 1",
                ],
                "1,2,3,31,33",
            ),
            (
                "SKIP_FILE_0",
                [
                    "bad.csv LOAD_FAILED 5 0 0 3",
                    "cols.csv LOAD_FAILED 3 0 0 2",
                    "good.csv LOAD_FAILED 3 0 0 0",
                    "quote.csv LOAD_FAILED 3 0 0 1",
                ],
                "",
            ),
        ] {
            f.run("truncate table lt");
            let files = files.map(|file| format!("s/f/{file}"));
            assert_eq!(
                copied(&f, &format!("ON_ERROR = {on_error}")),
                files,
                "{on_error}"
            );
            assert_eq!(ids(&f), loaded, "{on_error}");
        }
        for (on_error, code) in [
            ("'SKIP_FILE_101%'", "001008"),
            ("NONSENSE", "001008"),
            ("SKIP_FILE_10%", "001003"),
        ] {
            let sql = format!("COPY INTO lt FROM @s/f/ {CSV} ON_ERROR = {on_error}");
            assert_eq!(f.error(&sql).code, code, "{on_error}");
        }
    }

    #[test]
    fn the_first_error_of_a_file_is_shown() {
        let f = fixture();
        let counts = |n: u8| {
            format!(
                "Number of columns in file ({n}) does not match that of the corresponding table \
                 (3), {COUNTS}"
            )
        };
        // Rows parsed, rows loaded, errors, line, character, column, text.
        for (content, result) in [
            (
                "21,a\n22,b,2026-01-01,extra\n",
                format!("2|0|2|2|1|B:2|{}", counts(2)),
            ),
            (
                "1,a,2026-01-01,extra\n2,b\n3,c,2026-01-01\n",
                format!("3|1|2|2|1|4|{}", counts(4)),
            ),
            (
                "61,a,2026-01-01\n62,b\n63,c,2026-01-01\n",
                "3|2|1|2|5|C:3|End of record reached while expected to parse column 'LT[C:3]'"
                    .into(),
            ),
            (
                "71,a,2026-01-01\n72,b,2026-01-01,extra\n",
                "2|1|1|2|16|C:3|Field delimiter ',' found while expecting record delimiter '\\n'"
                    .into(),
            ),
            (
                "1,'a',2026-01-01\n32,'b'x,2026-01-01\n",
                "2|1|1|2|7|B:2|Found character 'x' instead of field delimiter ','".into(),
            ),
            (
                "1,'a,2026-01-01\n2,b,2026-01-01\n",
                "1|0|1|1|3|B:2|matching enclosing character '' not found before end of file".into(),
            ),
            (
                "x,toolongvalue,notadate\n41,ok,2026-01-01\n",
                "2|1|1|1|1|A:1|Numeric value 'x' is not recognized".into(),
            ),
            (
                "51,a,2026-01-01\n52,b,2026-13-01\n",
                "2|1|1|2|6|C:3|Date '2026-13-01' is not recognized".into(),
            ),
            (
                "81,toolongvalue,2026-01-01\n",
                "1|0|1|1|4|B:2|User character length limit (5) exceeded by string 'toolongvalue'"
                    .into(),
            ),
        ] {
            let content = content.replace('\'', "\"");
            f.put("PUT file:///x @s/one OVERWRITE = TRUE", "x.csv", &content);
            let rows = f.texts(&format!(
                "COPY INTO lt FROM @s/one {CSV} ON_ERROR = CONTINUE"
            ));
            let row = &rows[0];
            // Without the double quotes of names.
            let column = row[9].replace('"', "");
            let column = column
                .strip_prefix("LT[")
                .and_then(|c| c.strip_suffix(']'))
                .unwrap();
            let shown = [
                &row[2],
                &row[3],
                &row[5],
                &row[7],
                &row[8],
                column,
                &row[6].replace('"', ""),
            ];
            assert_eq!(shown.join("|"), result, "{content:?}");
        }
    }

    #[test]
    fn lines_and_nulls_count_as_recorded() {
        let f = fixture();
        // A header counts for the lines and not for the records, and so do the
        // lines in an enclosure.
        let headed = "h\nh\n1,\"a\nb\",2026-01-01\nx,c,2026-01-01\n";
        f.put("PUT file:///x @s/one OVERWRITE = TRUE", "x.csv", headed);
        let skip = CSV.replace("CSV", "CSV SKIP_HEADER = 2");
        let rows = f.texts(&format!(
            "COPY INTO lt FROM @s/one {skip} ON_ERROR = CONTINUE"
        ));
        assert_eq!([&rows[0][2], &rows[0][3], &rows[0][7]], ["2", "1", "5"]);
        // NOT NULL.
        f.run("create table strict (a int not null, b varchar(5), c date)");
        f.put(
            "PUT file:///x @s/one OVERWRITE = TRUE",
            "x.csv",
            ",a,2026-01-01\n2,,\n3,b,\n",
        );
        let rows = f.texts(&format!(
            "COPY INTO strict FROM @s/one {CSV} ON_ERROR = CONTINUE"
        ));
        assert_eq!(
            rows[0][1..],
            [
                "PARTIALLY_LOADED",
                "3",
                "2",
                "3",
                "1",
                "NULL result in a non-nullable column",
                "1",
                "1",
                "\"STRICT\"[\"A\":1]"
            ]
        );
    }

    #[test]
    fn files_with_good_rows_count_as_loaded() {
        let f = fixture();
        let two = "PATTERN = '.*(good|bad).csv'";
        assert_eq!(
            copied(&f, &format!("{two} ON_ERROR = SKIP_FILE")),
            [
                "s/f/bad.csv LOAD_FAILED 5 0 1 3",
                "s/f/good.csv LOADED 3 3 1 0"
            ]
        );
        // What failed is tried again, what was loaded is not.
        assert_eq!(
            copied(&f, &format!("{two} ON_ERROR = CONTINUE")),
            ["s/f/bad.csv PARTIALLY_LOADED 5 2 5 3"]
        );
        assert_eq!(
            copied(&f, &format!("{two} ON_ERROR = CONTINUE")),
            ["Copy executed with 0 files processed."]
        );
        assert_eq!(ids(&f), "1,2,3,11,15");
        // FILES says what happened to each, whatever ON_ERROR is.
        let skipped = "s/f/bad.csv LOAD_SKIPPED 0 0 NULL 1";
        for on_error in ["CONTINUE", "ABORT_STATEMENT"] {
            let options = format!("FILES = ('bad.csv') ON_ERROR = {on_error}");
            assert_eq!(copied(&f, &options), [skipped], "{on_error}");
        }
        assert_eq!(
            copied(
                &f,
                "FILES = ('bad.csv', 'no.csv') ON_ERROR = CONTINUE FORCE = TRUE"
            ),
            [
                "s/f/bad.csv PARTIALLY_LOADED 5 2 5 3",
                "s/f/no.csv LOAD_FAILED 0 0 1 1"
            ]
        );
        assert_eq!(ids(&f), "1,2,3,11,11,15,15");
        let sql = format!("COPY INTO lt FROM @s/f/ {CSV} FILES = ('no.csv')");
        assert_eq!(f.error(&sql).code, "091016");
        // PURGE leaves a file that failed.
        for (on_error, left) in [("SKIP_FILE", 3), ("CONTINUE", 2)] {
            copied(
                &f,
                &format!("{two} ON_ERROR = {on_error} FORCE = TRUE PURGE = TRUE"),
            );
            assert_eq!(f.texts("list @s").len(), left, "{on_error}");
        }
    }

    #[test]
    fn a_purge_deletes_only_what_was_loaded() {
        let f = fixture();
        f.put("PUT file:///x @s/f", "good2.csv", "4,a,2026-01-01\n");
        let files = "FILES = ('good.csv', 'good.csv', 'good2.csv', 'bad.csv')";
        copied(&f, &format!("{files} ON_ERROR = SKIP_FILE PURGE = TRUE"));
        let left: Vec<String> = f
            .texts("list @s")
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        assert_eq!(left, ["s/f/bad.csv", "s/f/cols.csv", "s/f/quote.csv"]);
        // Without a good row a file has failed, whatever its limit is.
        f.put(
            "PUT file:///x @s/f",
            "none.csv",
            "x,a,2026-01-01\ny,b,2026-01-01\n",
        );
        for _ in 0..2 {
            let options = "FILES = ('none.csv') ON_ERROR = SKIP_FILE_3 PURGE = TRUE";
            assert_eq!(copied(&f, options), ["s/f/none.csv LOAD_FAILED 2 0 3 2"]);
        }
    }

    #[test]
    fn a_column_list_changes_what_is_checked() {
        let f = Fixture::new();
        f.run("create table r (a int, b varchar, c int)");
        f.put("PUT file:///x @s", "x.csv", "1,a\n2\n3,b,4\n");
        for on_error in ["CONTINUE", "ABORT_STATEMENT"] {
            let sql = format!("COPY INTO r (c, b) FROM @s ON_ERROR = {on_error} FORCE = TRUE");
            assert_eq!(f.texts(&sql)[0][1..4], ["LOADED", "3", "3"]);
        }
        assert_eq!(
            f.texts("select distinct c, b from r order by c"),
            [["1", "a"], ["2", "NULL"], ["3", "b"]]
        );
        for (options, code) in [
            ("(a, a) FROM @s ON_ERROR = CONTINUE", "002025"),
            ("(a) FROM @s VALIDATION_MODE = RETURN_ERRORS", "002302"),
        ] {
            assert_eq!(f.error(&format!("COPY INTO r {options}")).code, code);
        }
        // A NOT NULL column that isn't named has no value in any row.
        f.run("create or replace table r (a int, b int not null)");
        let rows = f.texts("COPY INTO r (a) FROM @s ON_ERROR = CONTINUE");
        assert_eq!(rows[0][1..6], ["LOAD_FAILED", "3", "0", "3", "3"]);
        assert_eq!(rows[0][9], "\"R\"[\"A\":1]");
        f.run("create or replace table r (a int, b int not null default 5)");
        let rows = f.texts("COPY INTO r (a) FROM @s ON_ERROR = CONTINUE");
        assert_eq!(rows[0][1..4], ["LOADED", "3", "3"]);
        // Blank text is no JSON value.
        f.run("create or replace table j (a int, v variant not null)");
        f.put("PUT file:///x @s/j", "x.csv", "1,{\"k\":1}\n2, \n3,\n");
        let rows = f.texts("COPY INTO j FROM @s/j ON_ERROR = CONTINUE");
        assert_eq!(rows[0][1..6], ["PARTIALLY_LOADED", "3", "1", "3", "2"]);
        f.run("create or replace table j (a int, v array not null)");
        f.put(
            "PUT file:///x @s/a",
            "x.csv",
            "1,null\n2,undefined\n3,[1]\n",
        );
        let rows = f.texts("COPY INTO j FROM @s/a ON_ERROR = CONTINUE");
        assert_eq!(rows[0][1..6], ["PARTIALLY_LOADED", "3", "1", "3", "2"]);
        // The delimiter of the file format.
        f.run("create or replace table r (a int, b varchar)");
        f.put("PUT file:///x @s/p", "x.csv", "1|a\n2|b|extra\n");
        let format = "FILE_FORMAT = (TYPE = CSV FIELD_DELIMITER = '|')";
        let rows = f.texts(&format!(
            "COPY INTO r FROM @s/p {format} ON_ERROR = CONTINUE"
        ));
        assert_eq!(
            rows[0][6..],
            [
                "Field delimiter '|' found while expecting record delimiter '\\n'",
                "2",
                "4",
                "\"R\"[\"B\":2]"
            ]
        );
    }

    #[test]
    fn a_transformation_goes_on_too() {
        let f = fixture();
        let sql = |files: &str, items: &str| {
            format!("COPY INTO lt {items} FILES = ({files}) {CSV} ON_ERROR = CONTINUE FORCE = TRUE")
        };
        let rows = f.texts(&sql("'bad.csv'", "(b, a) FROM (SELECT $2, $1 FROM @s/f/)"));
        assert_eq!(rows[0][1..6], ["PARTIALLY_LOADED", "5", "3", "5", "2"]);
        assert_eq!(rows[0][9], "\"LT\"[\"A\":1]");
        let all = "FROM (SELECT $1, $2, $3 FROM @s/f/)";
        let rows = f.texts(&sql("'cols.csv'", all));
        assert_eq!(rows[0][1..6], ["LOADED", "3", "3", "3", "0"]);
        let rows = f.texts(&sql("'quote.csv'", all));
        assert_eq!(rows[0][9], "\"LT\"[\"$2\":2]");
    }

    #[test]
    fn computed_values_are_checked_row_by_row() {
        let f = fixture();
        f.run("create table n (a int, b varchar(5), c int)");
        let bad = |table: &str, items: &str, on_error: &str| {
            let sql = format!(
                "COPY INTO {table} FROM (SELECT {items} FROM @s/f/) FILES = ('bad.csv') {CSV} \
                 ON_ERROR = {on_error} FORCE = TRUE"
            );
            f.texts(&sql)[0][1..].join("|")
        };
        let first = "Numeric value 'x' is not recognized|2|1|\"N\"[\"A\":1]";
        assert_eq!(
            bad("n", "$1::INT, $2, LENGTH($2)", "CONTINUE"),
            format!("PARTIALLY_LOADED|5|3|5|2|{first}")
        );
        assert_eq!(
            f.texts("select a, c from n order by a"),
            [["11", "3"], ["14", "4"], ["15", "4"]]
        );
        let first = "Numeric value 'x' is not recognized|2|1|\"LT\"[\"A\":1]";
        let dates = "$1::INT, $2, TO_DATE($3)";
        assert_eq!(
            bad("lt", dates, "CONTINUE"),
            format!("PARTIALLY_LOADED|5|2|5|3|{first}")
        );
        assert_eq!(
            bad("lt", dates, "SKIP_FILE"),
            format!("LOAD_FAILED|5|0|1|3|{first}")
        );
        // What is used twice is computed once, below the rest.
        f.run("truncate table n");
        let twice = "$1::INT + 1, $2, ($1::INT + 1) * 2 + LENGTH($2)";
        let first = "Numeric value 'x' is not recognized|2|1|\"N\"[\"A\":1]";
        assert_eq!(
            bad("n", twice, "CONTINUE"),
            format!("PARTIALLY_LOADED|5|3|5|2|{first}")
        );
        assert_eq!(
            f.texts("select a, c from n order by a"),
            [["12", "27"], ["15", "34"], ["16", "36"]]
        );
        // A cast that finds a string too long isn't the column.
        f.run("truncate table n");
        let row = bad("n", "1, $2::VARCHAR(4), 1", "CONTINUE");
        assert!(row.contains("|String 'toolongvalue' is"), "{row}");
        // An aggregate has no rows to leave out.
        let sql =
            format!("COPY INTO lt (a) FROM (SELECT MAX($1) FROM @s/f/) {CSV} ON_ERROR = CONTINUE");
        assert_eq!(f.error(&sql).code, "SNOWMOCK-0001");
    }

    /// A Parquet file can have what no text has: a year after 9999.
    #[test]
    fn a_year_after_9999_is_loaded_from_parquet() {
        let f = Fixture::new();
        f.run("create table a (n timestamp_ntz)");
        f.run(
            "insert into a select dateadd(year, 1, '9999-12-31'::timestamp_ntz) \
             union all select '2024-01-01' union all select dateadd(day, -1, '0000-01-01'::timestamp_ntz)",
        );
        f.run("COPY INTO @s/a FROM a FILE_FORMAT = (TYPE = PARQUET) HEADER = TRUE");
        for format in [
            "",
            "alter session set timestamp_input_format = 'DD.MM.YYYY'",
        ] {
            if !format.is_empty() {
                f.run(format);
            }
            f.run("create or replace table b (n timestamp_ntz)");
            f.run(
                "COPY INTO b FROM @s/a FILE_FORMAT = (TYPE = PARQUET) \
                 MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE ON_ERROR = CONTINUE",
            );
            let texts = f.texts("select n::varchar from b order by n");
            let want = [
                ["-1-12-31 00:00:00.000"],
                ["2024-01-01 00:00:00.000"],
                ["10000-12-31 00:00:00.000"],
            ];
            assert_eq!(texts, want, "{format}");
        }
    }

    /// Of a year that 64 bits have no nanoseconds for (#973).
    #[test]
    fn a_far_timestamp_is_loaded() {
        let f = Fixture::new();
        let content = "2024-01-01\n9999-12-31\nnope\n";
        f.put("PUT file:///x @s/far", "far.csv", content);
        f.put(
            "PUT file:///x @s/farj",
            "far.json",
            "{\"a\":\"2024-01-01\"}\n{\"a\":\"9999-12-31\"}\n",
        );
        for ty in ["timestamp_ntz", "timestamp_ltz", "timestamp_tz"] {
            for sql in [
                format!("COPY INTO far FROM @s/far/ {CSV} ON_ERROR = CONTINUE"),
                format!(
                    "COPY INTO far FROM (SELECT $1::{ty} FROM @s/far/) {CSV} ON_ERROR = CONTINUE"
                ),
                "COPY INTO far FROM @s/farj/ FILE_FORMAT = (TYPE = JSON) \
                 MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
                    .into(),
            ] {
                f.run(&format!("create or replace table far (a {ty})"));
                f.run(&sql);
                let days = f.texts("select to_char(a, 'YYYY-MM-DD') from far order by a");
                assert_eq!(days, [["2024-01-01"], ["9999-12-31"]], "{sql}");
            }
            // Out again, and in.
            f.run(&format!(
                "COPY INTO @s/out/{ty} FROM far FILE_FORMAT = (TYPE = CSV)"
            ));
            f.run(&format!("create or replace table again (a {ty})"));
            f.run(&format!(
                "COPY INTO again FROM @s/out/{ty} FILE_FORMAT = (TYPE = CSV)"
            ));
            let same = "select count(*) from far join again using (a)";
            assert_eq!(f.texts(same), [["2"]], "{ty}");
            let format = "FILE_FORMAT = (TYPE = CSV TIMESTAMP_FORMAT = 'YYYY')";
            f.run(&format!("COPY INTO @s/years/{ty} FROM far {format}"));
            let years = format!("select $1 from @s/years/{ty} order by 1");
            assert_eq!(f.texts(&years), [["2024"], ["9999"]], "{ty}");
        }
    }

    #[test]
    fn json_files_go_on_after_errors() {
        let f = Fixture::new();
        let by_name = "MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE";
        let cast = |value: &str, ty: &str| {
            format!("Failed to cast variant value {value} to {ty}|1|NULL|NULL")
        };
        let nodate = "{\"a\":\"nodate\"}\n{\"a\":\"2026-01-01\"}";
        for (content, columns, options, result) in [
            (
                "{\"a\":1}\n{bad}\n{\"a\":3}\n{\"a\":4}",
                "v variant",
                "",
                "PARTIALLY_LOADED|4|3|4|1|Error parsing JSON: misplaced }|2|5|V".to_string(),
            ),
            (
                "{\"a\":1} {\"a\":} {\"a\":3}\n{\"a\":4}",
                "v variant",
                "",
                "PARTIALLY_LOADED|4|3|4|1|Error parsing JSON: misplaced }|1|14|V".into(),
            ),
            (
                "{\"a\":7}\n{\"a\":8\n",
                "v variant",
                "",
                "PARTIALLY_LOADED|2|1|2|1|Error parsing JSON: incomplete object value|3|1|V".into(),
            ),
            (
                "[{\"a\":1},{\"a\":\"x\"},{\"a\":3}]",
                "a int",
                "STRIP",
                "PARTIALLY_LOADED|3|2|3|1|Failed to cast variant value \"x\" to FIXED|2|NULL|NULL"
                    .into(),
            ),
            (
                "{\"a\":\"toolong\"}\n{\"a\":\"ok\"}",
                "a varchar(3)",
                by_name,
                "PARTIALLY_LOADED|2|1|2|1|User character length limit (3) exceeded by string \
                 'toolong'|1|NULL|NULL"
                    .into(),
            ),
            (
                nodate,
                "a date",
                by_name,
                format!("PARTIALLY_LOADED|2|1|2|1|{}", cast("\"nodate\"", "DATE")),
            ),
            (
                nodate,
                "a boolean",
                by_name,
                format!("LOAD_FAILED|2|0|2|2|{}", cast("\"nodate\"", "BOOLEAN")),
            ),
            (
                nodate,
                "a float",
                by_name,
                format!("LOAD_FAILED|2|0|2|2|{}", cast("\"nodate\"", "REAL")),
            ),
            (
                "{\"b\":1}\n{\"a\":null}\n{\"a\":2}",
                "a int not null",
                by_name,
                "PARTIALLY_LOADED|3|1|3|2|NULL result in a non-nullable column|1|NULL|NULL".into(),
            ),
            (
                "{\"a\":{\"k\":1}}\n{\"a\":12345}\n{\"a\":2}",
                "a number(3,0)",
                by_name,
                format!("PARTIALLY_LOADED|3|1|3|2|{}", cast("{\"k\":1}", "FIXED")),
            ),
        ] {
            f.run(&format!("create or replace table j ({columns})"));
            f.put("PUT file:///x @s OVERWRITE = TRUE", "x.json", content);
            let (options, strip) = match options {
                "STRIP" => (by_name, "STRIP_OUTER_ARRAY = TRUE"),
                options => (options, ""),
            };
            let rows = f.texts(&format!(
                "COPY INTO j FROM @s FILE_FORMAT = (TYPE = JSON {strip}) {options} ON_ERROR = CONTINUE"
            ));
            assert_eq!(rows[0][1..].join("|"), result, "{content} {columns}");
        }
    }

    #[test]
    fn broken_json_is_left_out() {
        let f = Fixture::new();
        // A string that a line break ends has its place at position 0, and
        // what `null` is for a comma is a row.
        f.run("create or replace table j (v variant)");
        let copy =
            "COPY INTO j FROM @s FORCE = TRUE FILE_FORMAT = (TYPE = JSON) ON_ERROR = CONTINUE";
        f.put(
            "PUT file:///x @s OVERWRITE = TRUE",
            "x.json",
            "\"x\n1,,{\"a\":4}",
        );
        assert_eq!(
            f.texts(copy)[0][1..].join("|"),
            "PARTIALLY_LOADED|4|3|4|1|Error parsing JSON: unterminated string|2|0|V"
        );
        assert_eq!(
            f.texts("select to_json(v) from j"),
            [["1"], ["null"], ["{\"a\":4}"]]
        );
        // What snowmock can't read is no error of the file, alone or not.
        f.run("create or replace table j (t timestamp_ntz)");
        for content in [
            "{\"t\":99999999999999999}",
            "{\"t\":1}\n{\"t\":99999999999999999}\n{\"t\":\"x\"}",
        ] {
            f.put("PUT file:///x @s OVERWRITE = TRUE", "x.json", content);
            let e = f.error(&format!("{copy} MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"));
            assert_eq!(e.code, "SNOWMOCK-0001", "{content}");
        }
        // With a transformation a broken value is in `$1`.
        f.run("create or replace table j (a int, b int)");
        f.put(
            "PUT file:///x @s/t",
            "x.json",
            "{\"a\":\"x\",\"b\":1}\n{\"a\":9,\"b\":2}\n{\"a\":8",
        );
        let sql = "COPY INTO j FROM (SELECT $1:a::INT, $1:b::INT FROM @s/t) \
                   FILE_FORMAT = (TYPE = JSON) FORCE = TRUE ON_ERROR = ";
        let rows = f.texts(&format!("{sql}CONTINUE"));
        assert_eq!(rows[0][1..6], ["PARTIALLY_LOADED", "3", "1", "3", "2"]);
        assert_eq!(f.texts("select a, b from j"), [["9", "2"]]);
        assert_eq!(
            f.texts(&format!("{sql}SKIP_FILE"))[0][1..6],
            ["LOAD_FAILED", "3", "0", "1", "2"]
        );
    }

    #[test]
    fn parquet_files_go_on_after_errors() {
        let f = Fixture::new();
        f.run("create table p (a varchar, b varchar, c varchar)");
        f.run(
            "insert into p values ('1', 'ab', '2026-01-01'), ('x', 'cd', '2026-01-01'), \
             ('3', 'toolong', '2026-01-01'), ('4', 'ef', 'nodate'), ('5', 'gh', '2026-01-05')",
        );
        f.run("COPY INTO @s/x.parquet FROM p FILE_FORMAT = (TYPE = PARQUET) HEADER = TRUE SINGLE = TRUE");
        f.run("create table q (a int, b varchar(3), c date)");
        let first = "Failed to cast variant value \"x\" to FIXED|2|NULL|NULL";
        let by_name = "@s FILE_FORMAT = (TYPE = PARQUET) MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE";
        let items = "(SELECT $1:A, $1:B, $1:C FROM @s) FILE_FORMAT = (TYPE = PARQUET)";
        for (from, on_error, result) in [
            (by_name, "CONTINUE", "PARTIALLY_LOADED|5|2|5|3"),
            (by_name, "SKIP_FILE", "LOAD_FAILED|5|0|1|3"),
            (items, "CONTINUE", "PARTIALLY_LOADED|5|2|5|3"),
        ] {
            f.run("truncate table q");
            let rows = f.texts(&format!("COPY INTO q FROM {from} ON_ERROR = {on_error}"));
            assert_eq!(
                rows[0][1..].join("|"),
                format!("{result}|{first}"),
                "{from} {on_error}"
            );
        }
        assert_eq!(f.texts("select a from q order by a"), [["1"], ["5"]]);
        // Values of its records, alone and beside columns that are read as text.
        f.run("create or replace table qv (a int, b variant)");
        let items =
            |items: &str| format!("(SELECT {items} FROM @s) FILE_FORMAT = (TYPE = PARQUET)");
        for (from, result) in [
            (by_name.to_string(), "PARTIALLY_LOADED|5|4|5|1"),
            (items("$1:A, $1:B"), "PARTIALLY_LOADED|5|4|5|1"),
            (items("$1:A::INT + 1, $1"), "PARTIALLY_LOADED|5|4|5|1"),
        ] {
            f.run("truncate table qv");
            let rows = f.texts(&format!("COPY INTO qv FROM {from} ON_ERROR = CONTINUE"));
            assert_eq!(
                rows[0][1..].join("|"),
                format!("{result}|{first}"),
                "{from}"
            );
            assert_eq!(f.texts("select count(b) from qv"), [["4"]], "{from}");
        }
        f.run("create or replace table whole (v variant)");
        let whole = "COPY INTO whole FROM @s FILE_FORMAT = (TYPE = PARQUET) ON_ERROR = SKIP_FILE";
        assert_eq!(f.texts(whole)[0][1..6], ["LOADED", "5", "5", "1", "0"]);
        assert_eq!(
            f.texts("select v:A::varchar from whole where v:B = 'cd'"),
            [["x"]]
        );
        f.put("PUT file:///x @s/no", "x.csv", "1,a\n");
        let from = by_name.replace("@s", "@s/no");
        let rows = f.texts(&format!("COPY INTO q FROM {from} ON_ERROR = CONTINUE"));
        assert_eq!(rows[0][1..6], ["LOAD_FAILED", "0", "0", "1", "1"]);
        assert!(rows[0][6].starts_with("Error parsing the parquet file: Invalid:"));
        assert!(rows[0][6].ends_with("this is not a parquet file."));
        let e = f.error(&format!(
            "COPY INTO q FROM {by_name} VALIDATION_MODE = RETURN_ERRORS"
        ));
        assert_eq!(e.code, "002353");
    }

    #[test]
    fn a_validation_loads_nothing_and_lists_the_errors() {
        let f = fixture();
        let validate = |files: &str, mode: &str| {
            format!("COPY INTO lt FROM @s/f/ {CSV} FILES = ({files}) VALIDATION_MODE = {mode}")
        };
        let sql = validate("'good.csv', 'bad.csv'", "RETURN_ERRORS");
        let names: Vec<String> = f.run(&sql).columns.into_iter().map(|c| c.name).collect();
        assert_eq!(
            names.join(" "),
            "ERROR FILE LINE CHARACTER BYTE_OFFSET CATEGORY CODE SQL_STATE COLUMN_NAME ROW_NUMBER \
             ROW_START_LINE REJECTED_RECORD"
        );
        let shown = |sql: &str| -> Vec<String> {
            f.texts(sql).iter().map(|row| row[1..].join("|")).collect()
        };
        let bad = [
            "f/bad.csv|2|1|18|conversion|100038|22018|\"LT\"[\"A\":1]|2|2|x,two,2026-01-02\n",
            "f/bad.csv|3|4|38|conversion|100074|54000|\"LT\"[\"B\":2]|3|3|13,toolongvalue,2026-01-03\n",
            "f/bad.csv|4|9|70|conversion|100040|22007|\"LT\"[\"C\":3]|4|4|14,four,notadate\n",
        ];
        assert_eq!(shown(&sql), bad);
        assert_eq!(
            shown(&validate("'cols.csv', 'quote.csv'", "'return_all_errors'")),
            [
                "f/cols.csv|2|1|5|parsing|100080|22000|\"LT\"[\"B\":2]|1|1|21,a\n",
                "f/cols.csv|3|1|27|parsing|100080|22000|\"LT\"[4]|2|2|22,b,2026-01-01,extra\n",
                "f/quote.csv|2|7|24|parsing|100065|22000|\"LT\"[\"B\":2]|2|2|32,\"b\"x,2026-01-01\n",
            ]
        );
        // Several errors of one record, but not the length beside another one.
        f.put("PUT file:///x @s/f", "two.csv", "x,toolongvalue,notadate\n");
        assert_eq!(
            shown(&validate("'two.csv'", "RETURN_ERRORS")),
            [
                "f/two.csv|1|1|0|conversion|100038|22018|\"LT\"[\"A\":1]|1|1|x,toolongvalue,notadate",
                "f/two.csv|1|16|15|conversion|100040|22007|\"LT\"[\"C\":3]|1|1|x,toolongvalue,notadate",
            ]
        );
        assert_eq!(
            f.texts(&validate("'no.csv'", "RETURN_ERRORS"))[0][5..8],
            ["other", "100112", "22000"]
        );

        // Rows, as long as they are good.
        let out = f.run(&validate("'good.csv', 'bad.csv'", "RETURN_2_ROWS"));
        let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!((names, out.rows.len()), (vec!["A", "B", "C"], 2));
        assert_eq!(f.texts(&validate("'good.csv'", "RETURN_ROWS")).len(), 3);
        assert_eq!(f.texts(&validate("'good.csv'", "RETURN_0_ROWS")).len(), 0);
        let e = f.error(&validate("'bad.csv'", "RETURN_2_ROWS"));
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            (
                "100038",
                "Numeric value 'x' is not recognized\n  File 'f/bad.csv', line 2, character 1\n  \
                 Row 2, column \"LT\"[\"A\":1]"
            )
        );
        assert_eq!(f.error(&validate("'bad.csv'", "NONSENSE")).code, "001008");
        assert_eq!(
            f.error(&validate("'no.csv'", "RETURN_1_ROWS")).code,
            "100112"
        );
        let twice = validate("'bad.csv', 'bad.csv'", "RETURN_ERRORS");
        assert_eq!(shown(&twice), bad);
        // Skipped blank lines are no rows.
        f.put("PUT file:///x @s/f", "blank.csv", "\n\nx,a,2026-01-01\n");
        let blank = validate("'blank.csv'", "RETURN_1_ROWS");
        let blank = blank.replace("TYPE = CSV", "TYPE = CSV SKIP_BLANK_LINES = TRUE");
        assert!(f.error(&blank).message.contains("line 3, character 1"));
        let e = f.error(&format!(
            "COPY INTO lt FROM (SELECT $1, $2, $3 FROM @s/f/) {CSV} VALIDATION_MODE = RETURN_ERRORS"
        ));
        assert_eq!(e.code, "002352");
        assert_eq!(ids(&f), "");

        // A file that was loaded in part: only with ALL.
        copied(&f, "FILES = ('bad.csv') ON_ERROR = CONTINUE");
        assert_eq!(shown(&validate("'bad.csv'", "RETURN_ERRORS")).len(), 0);
        assert_eq!(shown(&validate("'bad.csv'", "RETURN_ALL_ERRORS")), bad);
    }

    #[test]
    fn padded_dates_and_error_rows_are_as_recorded() {
        let f = Fixture::new();
        f.run("create table w (d date, l timestamp_ltz, z timestamp_ntz, t time)");
        // Recorded on Snowflake 2026-12-26.
        let content = "100 , 2026-01-02 03:04:05, 2026-01-02 03:04:05, \n\
             \x20100,100 ,2026-01-02 03:04:05 , 100\n\
             \r2026-01-02,\n2026-01-02,\n2026-01-02\n,03:04:05 ,1 \t,x\n";
        f.put("PUT file:///x @s/w", "w.csv", content);
        let copy = "COPY INTO w FROM @s/w/ \
                    FILE_FORMAT = (TYPE = CSV ERROR_ON_COLUMN_COUNT_MISMATCH = FALSE)";
        let shown: Vec<String> = f
            .texts(&format!("{copy} VALIDATION_MODE = RETURN_ERRORS"))
            .iter()
            .map(|r| {
                [&r[0], &r[2], &r[3], &r[4], &r[8]]
                    .map(String::as_str)
                    .join("|")
            })
            .collect();
        assert_eq!(
            shown,
            [
                "Date '100 ' is not recognized|1|1|0|\"W\"[\"D\":1]",
                "Date ' 100' is not recognized|2|1|49|\"W\"[\"D\":1]",
                "Date '\r2026-01-02' is not recognized|3|1|85|\"W\"[\"D\":1]",
                "Timestamp ' 2026-01-02 03:04:05' is not recognized|1|6|5|\"W\"[\"L\":2]",
                "Timestamp '100 ' is not recognized|2|6|54|\"W\"[\"L\":2]",
                "Timestamp '03:04:05 ' is not recognized|6|2|122|\"W\"[\"L\":2]",
                "Timestamp ' 2026-01-02 03:04:05' is not recognized|1|27|26|\"W\"[\"Z\":3]",
                "Timestamp '1 \t' is not recognized|6|12|132|\"W\"[\"Z\":3]",
                "Time ' ' is not recognized|1|48|47|\"W\"[\"T\":4]",
                "Time ' 100' is not recognized|2|32|80|\"W\"[\"T\":4]",
                "Time 'x' is not recognized|6|16|136|\"W\"[\"T\":4]",
            ]
        );
        // Without a mode, and with a transformation that only picks fields.
        let e = f.error(copy);
        assert_eq!(e.code, "100040");
        assert!(
            e.message.starts_with("Date '100 ' is not recognized\n"),
            "{}",
            e.message
        );
        f.put("PUT file:///x @s/p", "p.csv", " 2026-01-02\n");
        let e = f.error("COPY INTO w (d) FROM (SELECT $1 FROM @s/p/)");
        assert!(
            e.message
                .starts_with("Date ' 2026-01-02' is not recognized\n"),
            "{}",
            e.message
        );
        // A cast that is written takes the spaces away.
        f.run("COPY INTO w (d) FROM (SELECT $1::DATE FROM @s/p/)");
        // So does a format of the session's, as before.
        f.run("alter session set date_input_format = 'DD.MM.YYYY'");
        f.put("PUT file:///x @s/q", "q.csv", " 02.01.2026\n");
        f.run("COPY INTO w (d) FROM @s/q/");
    }

    #[test]
    fn enclosed_values_and_later_records_are_placed_as_recorded() {
        let f = Fixture::new();
        f.run("create table nn (a number, b number)");
        f.put(
            "PUT file:///x @s/n",
            "p.csv",
            "\"a\",x\n1,\"abc\"\n2,\"\"\n\"\",\"\"\n3,\"a\"\"b\"\n",
        );
        let shown = |sql: &str, columns: &[usize]| -> Vec<String> {
            f.texts(sql)
                .iter()
                .map(|r| {
                    let picked: Vec<&str> = columns.iter().map(|i| r[*i].as_str()).collect();
                    picked.join("|")
                })
                .collect()
        };
        let csv = "FILE_FORMAT = (TYPE = CSV FIELD_OPTIONALLY_ENCLOSED_BY = '\"') \
                   VALIDATION_MODE = RETURN_ERRORS";
        assert_eq!(
            shown(&format!("COPY INTO nn FROM @s/n/ {csv}"), &[2, 3, 4, 11]),
            [
                "1|2|1|\"a\",x\n",
                "4|1|19|\"\",\"\"\n",
                "1|5|4|\"a\",x\n",
                "2|4|9|1,\"abc\"\n",
                "3|3|16|2,\"\"\n",
                "4|4|22|\"\",\"\"\n",
                // A doubled quote has no place, a last line no line end.
                "5|0|0|3,\"a\"\"b\"",
            ]
        );
        // Recorded: 100080 only until a record has the right number.
        f.put(
            "PUT file:///x @s/m",
            "r.csv",
            "a,a,a\nb\nc,c,c,c\n1,1\ne,e,e\nf\n",
        );
        assert_eq!(
            shown(&format!("COPY INTO nn FROM @s/m/ {csv}"), &[6, 8, 9]),
            [
                "100080|\"NN\"[3]|1",
                "100080|\"NN\"[\"A\":1]|2",
                "100080|\"NN\"[4]|3",
                "100016|\"NN\"[\"B\":2]|5",
                "100068|\"NN\"[\"B\":2]|6",
            ]
        );
    }

    #[test]
    fn values_of_every_type_are_checked() {
        let f = Fixture::new();
        for (ty, value, error) in [
            (
                "boolean",
                "zz",
                "100037 22018 Boolean value 'zz' is not recognized",
            ),
            (
                "float",
                "zz",
                "100038 22018 Numeric value 'zz' is not recognized",
            ),
            (
                "number(4,2)",
                "123.4",
                "100039 22003 Numeric value '123.4' is out of range",
            ),
            (
                "timestamp_ntz",
                "zz",
                "100035 22007 Timestamp 'zz' is not recognized",
            ),
            (
                "timestamp_ltz",
                "zz",
                "100035 22007 Timestamp 'zz' is not recognized",
            ),
            ("time", "zz", "100108 22007 Time 'zz' is not recognized"),
            ("variant", "{bad", "100069 22P02 Error parsing JSON: {bad"),
            ("array", "zz", "100069 22P02 Error parsing JSON: zz"),
            (
                "binary",
                "zz",
                "100115 22000 The following string is not a legal hex-encoded value: 'zz'",
            ),
            (
                "binary(2)",
                "abcdef",
                "100145 22000 Binary value 'ABCDEF' is too long and would be truncated",
            ),
        ] {
            f.run(&format!("create or replace table y (k int, v {ty})"));
            f.put(
                "PUT file:///x @s/t OVERWRITE = TRUE",
                "x.csv",
                &format!("1,{value}\n2,\n"),
            );
            let sql = "COPY INTO y FROM @s/t";
            let rows = f.texts(&format!("{sql} VALIDATION_MODE = RETURN_ERRORS"));
            let shown = format!("{} {} {}", rows[0][6], rows[0][7], rows[0][0]);
            assert_eq!(shown, error, "{ty}");
            let rows = f.texts(&format!("{sql} ON_ERROR = CONTINUE"));
            assert_eq!(
                rows[0][1..6],
                ["PARTIALLY_LOADED", "2", "1", "2", "1"],
                "{ty}"
            );
            assert_eq!(f.texts("select k from y"), [["2"]], "{ty}");
        }
    }

    /// Bad rows among many: they are found by halves.
    #[test]
    fn a_large_file_with_errors_loads() {
        use std::fmt::Write as _;
        let f = fixture();
        let mut content = String::new();
        for n in 0..50_000 {
            let bad = if n % 7 == 0 { "x" } else { "" };
            let _ = writeln!(content, "{bad}{n},b,2026-01-01");
        }
        f.put("PUT file:///x @s/big", "x.csv", &content);
        let rows = f.texts(&format!(
            "COPY INTO lt FROM @s/big {CSV} ON_ERROR = CONTINUE"
        ));
        assert_eq!(
            rows[0][1..6],
            ["PARTIALLY_LOADED", "50000", "42857", "50000", "7143"]
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod object_tests {
    use snowmock_core::Value;

    use crate::stage_exec::tests::Fixture;

    const COLUMNS: [usize; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

    /// The rows of errors as text, with `X` for the stage's id and `-` for
    /// NULL.
    fn errors(f: &Fixture, sql: &str) -> Vec<String> {
        let shown = |v: &Value| match v {
            Value::Null => "-".to_string(),
            Value::Text(t) => match t.strip_prefix("stages/") {
                Some(rest) => format!("stages/X{}", &rest[rest.find('/').unwrap()..]),
                None => t.clone(),
            },
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        };
        let rows = f.run(sql).rows;
        rows.iter()
            .map(|row| COLUMNS.map(|at| shown(&row[at])).join("|"))
            .collect()
    }

    fn files() -> Fixture {
        let f = Fixture::new();
        f.run("create table v (v variant)");
        let many = "{\"a\":1}\n{\"a\":}\n{\"a\":3}\n{\"b\":tru}\n{\"a\":5}\n";
        f.put("put file:///tmp/many.json @s/j", "many.json", many);
        let array = "[\n{\"a\":1},\n{\"a\":},\n{\"a\":3}\n]\n";
        f.put("put file:///tmp/arr.json @s/a", "arr.json", array);
        let good = "{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n";
        f.put("put file:///tmp/good.json @s/g", "good.json", good);
        f.put(
            "put file:///tmp/bad.parquet @s/p",
            "bad.parquet",
            "no parquet\n",
        );
        f
    }

    /// Recorded 2026-12-26.
    #[test]
    fn return_errors_has_a_row_for_each_broken_value() {
        let f = files();
        let sql = |from: &str, options: &str, mode: &str| {
            format!(
                "copy into v from @s/{from}/ file_format = (type = json {options}) \
                 validation_mode = {mode}"
            )
        };
        let many = [
            "Error parsing JSON: misplaced }|stages/X/j/many.json|2|6|14|parsing|100069|22P02|V|1|1|-",
            "Error parsing JSON: unknown keyword \"tru\"|stages/X/j/many.json|4|9|32|parsing|100069|22P02|V|3|3|-",
        ];
        assert_eq!(errors(&f, &sql("j", "", "return_errors")), many);
        assert_eq!(errors(&f, &sql("j", "", "return_all_errors")), many);
        let stripped = sql("a", "strip_outer_array = true", "return_errors");
        assert_eq!(
            errors(&f, &stripped),
            [
                "Error parsing JSON: misplaced }|stages/X/a/arr.json|3|6|17|parsing|100069|22P02|V|1|2|-"
            ]
        );
        assert_eq!(
            errors(&f, &sql("a", "", "return_errors")),
            [
                "Error parsing JSON: misplaced }|stages/X/a/arr.json|3|6|28|parsing|100069|22P02|V|0|1|-"
            ]
        );
        assert_eq!(f.run(&sql("g", "", "return_errors")).rows.len(), 0);
        assert_eq!(f.texts("select count(*)::varchar from v"), [["0"]]);
    }

    /// Recorded 2026-12-26: every record has to be good, also those behind
    /// the rows that are asked for.
    #[test]
    fn return_rows_of_json_needs_every_record_to_be_good() {
        let f = files();
        let copy = |from: &str, options: &str, rows: usize| {
            format!(
                "copy into v from @s/{from}/ file_format = (type = json {options}) \
                 validation_mode = return_{rows}_rows"
            )
        };
        let error = f.error(&copy("a", "strip_outer_array = true", 1));
        assert_eq!(error.code, "100069");
        let end = "', line 3, character 6\n  Row 1 starts at line 2, column V";
        assert!(error.message.ends_with(end), "{}", error.message);
        let start = "Error parsing JSON: misplaced }\n  File 'stages/";
        assert!(error.message.starts_with(start), "{}", error.message);
        let two = f.texts(&copy("g", "", 2));
        assert_eq!(two, [["{\n  \"a\": 1\n}"], ["{\n  \"a\": 2\n}"]]);
        assert_eq!(f.run(&copy("g", "", 9)).rows.len(), 3);
    }

    /// Recorded 2026-12-26: all files are looked at, and no records are no
    /// rows.
    #[test]
    fn return_rows_of_json_looks_at_every_file() {
        let f = files();
        f.put(
            "put file:///tmp/1.json @s/two",
            "1.json",
            "{\"a\":1}\n{\"a\":2}\n",
        );
        f.put("put file:///tmp/2.json @s/two", "2.json", "{\"a\":}\n");
        f.put("put file:///tmp/e.json @s/empty", "e.json", "[]\n");
        let copy = |from: &str| {
            format!(
                "copy into v from @s/{from}/ file_format = (type = json \
                 strip_outer_array = true) validation_mode = return_1_rows"
            )
        };
        let error = f.error(&copy("two"));
        assert_eq!(error.code, "100069");
        let end = "/two/2.json', line 1, character 6\n  Row 0, column V";
        assert!(error.message.ends_with(end), "{}", error.message);
        for from in ["nothing", "empty"] {
            let out = f.run(&copy(from));
            assert_eq!(
                (out.rows.len(), out.columns[0].name.as_str()),
                (0, "V"),
                "{from}"
            );
        }
    }

    /// Recorded 2026-12-26 (#637).
    #[test]
    fn a_value_that_the_column_refuses_has_a_row() {
        let f = files();
        f.run("create table o (o object)");
        f.put(
            "put file:///tmp/o.json @s/o",
            "o.json",
            "{\"a\":1}\n[1,2]\n",
        );
        let copy = |mode: &str| {
            format!("copy into o from @s/o/ file_format = (type = json) validation_mode = {mode}")
        };
        assert_eq!(
            errors(&f, &copy("return_errors")),
            [
                "Error parsing JSON: not an object|stages/X/o/o.json|0|0|13|parsing|100069|22P02|O|1|1|-"
            ]
        );
        assert_eq!(f.error(&copy("return_1_rows")).code, "100069");
    }

    /// Recorded 2026-12-26.
    #[test]
    fn a_damaged_parquet_file_is_one_error() {
        let f = files();
        let copy = |mode: &str| {
            format!(
                "copy into v from @s/p/ file_format = (type = parquet) validation_mode = {mode}"
            )
        };
        let text = "Error parsing the parquet file: Invalid: Parquet magic bytes not found in \
                    footer. Either the file is corrupted or this is not a parquet file.";
        assert_eq!(
            errors(&f, &copy("return_errors")),
            [format!(
                "{text}|p/bad.parquet|-|-|-|other|100152|22000|-|0|0|-"
            )]
        );
        let error = f.error(&copy("return_2_rows"));
        assert_eq!(error.code, "100152");
        assert_eq!(
            error.message,
            format!("{text}\n  Row 0 starts at line 0, column ")
        );
    }
}
