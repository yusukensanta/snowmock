//! Queries over staged files: `SELECT $1 FROM @s`.
//!
//! The compiler has put a table name in the place of each staged location
//! (`snowmock-sql`, `stage/source.rs`). Here the files are read as a `COPY`
//! reads them, and the fields and `METADATA$` columns that the query names
//! become a table in memory that lives as long as the statement
//! (`snowmock-exec`, `held.rs`), as an `INFORMATION_SCHEMA` view does.

use std::collections::BTreeMap;

use snowmock_core::stack::on_stack;
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use snowmock_exec::load;
use snowmock_exec::{ColumnSpec, HeldColumn, SessionFormats, TableInput, Texts};
use snowmock_sql::stage::{OptionValue, is_staged};
use snowmock_sql::{ObjName, STAGED_METADATA, SqlQuery, StagedRead};
use snowmock_storage::stage::StageStore;

use super::on_error::Failure;
use super::parquet::value_rows;
use super::{
    FileFormat, Loading, Origin, Plan, Source, csv_rows, file_format, json_rows, number,
    one_column, read_listed, select, text,
};
use crate::Mode;
use crate::catalog_exec::CatalogExec;
use crate::views::Expanded;

/// What a statement needs to read staged files.
#[derive(Clone, Copy)]
pub(crate) struct Staging<'a> {
    /// Whose stage `@~` is.
    user: &'a str,
    stages: &'a StageStore,
    /// Describing a query plans it over the columns, and reads no file.
    mode: Mode,
}

impl<'a> Staging<'a> {
    pub(crate) fn new(user: &'a str, stages: &'a StageStore, mode: Mode) -> Self {
        Self { user, stages, mode }
    }
}

/// The database and schema of the tables that hold staged records.
const HELD: [&str; 2] = ["SNOWMOCK", "STAGED"];

/// What the texts are that an `INSERT` stores which reads `tables`, if one of
/// them has the fields of a staged CSV file. The table of a `COPY` is none: the
/// `COPY` knows what its files are.
pub(crate) fn texts_of(tables: &[TableInput]) -> Option<Texts> {
    let (mut csv, mut other) = (false, false);
    for table in tables {
        if table.name[..2] != HELD || table.name == super::RECORDS {
            other = true;
            continue;
        }
        // Without a field that is read, a file gives no text.
        for field in table.columns.iter().filter(|c| c.name.starts_with('$')) {
            let text = matches!(field.ty, SfType::Varchar { .. });
            csv |= text;
            other |= !text;
        }
    }
    csv.then_some(if other { Texts::Mixed } else { Texts::Csv })
}

/// The name that Snowflake's errors have for the table of staged records
/// (recorded 2026-12-25).
const TABLE: &str = "TRANSIENT_STAGE_TABLE";

/// An error of a `COPY` in the words of a query (recorded 2026-12-25): it
/// has no hint about `ON_ERROR`, and names no field that isn't read.
fn of_query(mut e: SfError, fields: usize) -> SfError {
    if let Some(hint) = e.message.find("\n  If you would like to continue loading") {
        e.message.truncate(hint);
        if fields == 0 && e.message.ends_with("column $1") {
            e.message.truncate(e.message.len() - 2);
        }
    }
    e
}

/// The type of a `METADATA$` column (recorded 2026-12-25).
fn metadata_type(name: &str) -> SfType {
    match name {
        "METADATA$FILE_ROW_NUMBER" => SfType::Number {
            precision: 18,
            scale: 0,
        },
        "METADATA$FILE_LAST_MODIFIED" => SfType::TimestampNtz { scale: 3 },
        "METADATA$START_SCAN_TIME" => SfType::TimestampLtz { scale: 9 },
        _ => SfType::TEXT,
    }
}

impl CatalogExec<'_> {
    /// If `query` reads staged files: the query over the tables that hold
    /// them, which are added to `inputs`, the tables that it reads, and to
    /// `names`, what the query calls them. `depth` is the stack that the
    /// query's trees need.
    pub(crate) fn with_staged(
        &self,
        query: &SqlQuery,
        depth: usize,
        names: &mut Vec<(ObjName, [String; 3])>,
        inputs: &mut Vec<TableInput>,
    ) -> SfResult<Option<Expanded>> {
        if !query.reads_staged() {
            return Ok(None);
        }
        let resolve = |name: &ObjName| {
            let mut known = names.iter();
            let full = known.find(|(n, _)| n == name);
            full.map_or_else(|| name.clone(), |(_, full)| ObjName(full.to_vec()))
        };
        let columns = |full: &[String]| {
            let table = inputs.iter().find(|t| t.name.as_slice() == full)?;
            // Not the number of the row, which a changed table has beside its own.
            let columns = table.columns.iter().map(|c| &c.name);
            let own = columns.filter(|name| *name != snowmock_sql::ROW_NUMBER);
            Some(own.cloned().collect())
        };
        let (query, reads) = on_stack(depth, || {
            let (query, reads) = query.with_staged(&resolve, &columns)?;
            Ok::<_, SfError>((Expanded::new(query, depth), reads))
        })??;
        for read in reads {
            let held = self.staged_records(&read)?;
            names.push((read.name, held.name.clone()));
            inputs.push(held);
        }
        Ok(Some(query))
    }

    /// The names in `query` that are tables of the catalog.
    pub(crate) fn catalog_tables(query: &SqlQuery) -> impl Iterator<Item = ObjName> {
        query.tables().into_iter().filter(|name| !is_staged(name))
    }

    /// The file format of a staged location: the one it names, or else its
    /// stage's, or else CSV.
    fn staged_format(&self, read: &StagedRead, stage: &super::Stage) -> SfResult<FileFormat> {
        let named = read.source.format.as_ref().map(|name| {
            let name = OptionValue::Text(name.clone());
            OptionValue::Options(vec![("FORMAT_NAME".to_string(), name)])
        });
        let options = self.format_of(named.as_ref(), stage).map_err(|e| {
            match &read.source.format {
                // The name is shown as it is written (recorded 2026-12-25).
                Some(name) if e.code == "002003" => super::not_found("File format", name),
                // Text that is no name is taken for a quoted one (recorded 2026-12-26).
                Some(name) if e.code == "001003" => {
                    super::not_found("File format", &format!("\"{}\"", name.to_uppercase()))
                }
                _ => e,
            }
        })?;
        file_format(&options)
    }

    /// The records of staged files as a table with the columns that a query
    /// reads. There is one row for each record, also when it reads none.
    fn staged_records(&self, read: &StagedRead) -> SfResult<TableInput> {
        let staging = self
            .staging
            .ok_or_else(|| SfError::internal("staged files outside a statement"))?;
        let stage = self.stage(&read.source.location, staging.user, "SELECT")?;
        let format = self.staged_format(read, &stage)?;
        super::header::check(&format, false)?;
        let last = read.fields.last().copied().unwrap_or(0);
        let field_type = match &format {
            FileFormat::Csv(_) => SfType::TEXT,
            FileFormat::Json(_) if last > 1 => return Err(one_column("JSON")),
            FileFormat::Parquet(_) if last > 1 => return Err(one_column("PARQUET")),
            FileFormat::Json(_) | FileFormat::Parquet(_) => SfType::Variant,
        };

        // The files are read as by a COPY whose items name the last field.
        let plan = Plan::Items(match last {
            0 => Vec::new(),
            n => vec![Source::Expr(format!("\"${n}\""), read.fields.clone())],
        });
        let table = snowmock_catalog::Table {
            database: HELD[0].to_string(),
            schema: HELD[1].to_string(),
            name: TABLE.to_string(),
            kind: snowmock_catalog::TableKind::Temporary,
            created_on: self.now,
            owner: String::new(),
            comment: None,
            columns: Vec::new(),
            changed: None,
            settings: snowmock_catalog::TableSettings::default(),
            constraints: Vec::new(),
        };
        // No target columns, so no format counts here.
        let formats = SessionFormats::default();
        let zone = crate::time_zone(self.session_parameters);
        let mut into = Loading {
            table: &table,
            columns: &[],
            listed: false,
            cells: Vec::new(),
            fields: read.fields.iter().map(|n| (*n, Vec::new())).collect(),
            origins: Vec::new(),
            parquet: matches!(format, FileFormat::Parquet(_)),
            loads: Vec::new(),
            unseen: None,
            zone: &zone,
            truncate: false,
            limit: staging.stages.max_decompressed(),
        };
        let mut digests: BTreeMap<std::rc::Rc<str>, String> = BTreeMap::new();
        let listed = Self::staged_files(read, &stage, &staging)?;
        let files = read_listed(staging.stages, listed)?;
        for (file, bytes) in files {
            let path = stage.path(&file.file);
            let origin = (path, file.file.last_modified);
            match &format {
                FileFormat::Csv(csv) => {
                    let failed = &mut |f: Failure| Err(f.into_error(true));
                    load::text(
                        path,
                        bytes,
                        csv.compression,
                        staging.stages.max_decompressed(),
                    )
                    .and_then(|text| {
                        csv_rows(origin, &text, csv, (&plan, &formats), &mut into, failed)
                    })
                    .map(drop)
                }
                FileFormat::Json(json) => {
                    let limit = staging.stages.max_decompressed();
                    json_rows(origin, origin.0, bytes, *json, &plan, &mut into, limit).map(drop)
                }
                FileFormat::Parquet(options) => {
                    value_rows(origin, bytes, *options, (&plan, &[], &read.keys), &mut into)
                        .map(drop)
                }
            }
            .map_err(|e| of_query(e, last))?;
            digests.insert(path.into(), file.file.md5.clone());
        }

        self.hold_records(read, field_type, &into, &digests)
    }

    /// The files that a staged location selects; none for a description.
    fn staged_files(
        read: &StagedRead,
        stage: &super::Stage,
        staging: &Staging<'_>,
    ) -> SfResult<Vec<super::Selected>> {
        let path = &read.source.location.path;
        if staging.mode == Mode::Describe {
            return Ok(Vec::new());
        }
        let pattern = read.source.pattern.as_deref();
        select(staging.stages, stage, path, pattern).map_err(|e| match (e.code.as_str(), pattern) {
            ("002042", Some(p)) => SfError::new(
                "091003",
                "22000",
                format!(
                    "Failure using stage area. Cause: [Invalid regular expression pattern '{p}'.]"
                ),
            ),
            _ => e,
        })
    }

    /// The table of the records in `from` that a query reads as `read`.
    /// `digests` has the MD5 of each file.
    fn hold_records(
        &self,
        read: &StagedRead,
        field_type: SfType,
        from: &Loading<'_>,
        digests: &BTreeMap<std::rc::Rc<str>, String>,
    ) -> SfResult<TableInput> {
        let spec = |name: String, ty: SfType| ColumnSpec {
            id: 0,
            name,
            ty,
            nullable: true,
            fill: None,
        };
        let mut held: Vec<(ColumnSpec, HeldColumn<'_>)> = Vec::new();
        for (n, values) in &from.fields {
            held.push((spec(format!("${n}"), field_type), HeldColumn::Texts(values)));
        }
        let nanos = |at: Timestamp| i128::from(at.as_micros()) * 1000;
        let scanned = Value::TimestampLtz(nanos(self.now));
        let metadata = |name: &str, o: &Origin| match name {
            "METADATA$FILENAME" => text(&*o.file),
            "METADATA$FILE_ROW_NUMBER" => number(o.row),
            // The MD5 that LIST shows (recorded).
            "METADATA$FILE_CONTENT_KEY" => digests.get(&o.file).map_or(Value::Null, text),
            "METADATA$FILE_LAST_MODIFIED" => Value::TimestampNtz(nanos(o.modified)),
            _ => scanned.clone(),
        };
        // The engine needs one column to count the rows of a table by.
        let any = held.is_empty() && read.metadata.is_empty();
        for name in STAGED_METADATA {
            if read.metadata.contains(name) || any && name == "METADATA$FILE_ROW_NUMBER" {
                let values = from.origins.iter().map(|o| metadata(name, o)).collect();
                let column = spec(name.to_string(), metadata_type(name));
                held.push((column, HeldColumn::Values(values)));
            }
        }
        let name = [HELD[0].into(), HELD[1].into(), read.name.last().to_string()];
        let held = self
            .engine
            .hold_columns(name, held, from.origins.len(), self.now)?;
        let input = held.input.clone();
        self.held.borrow_mut().push(held);
        Ok(input)
    }
}
