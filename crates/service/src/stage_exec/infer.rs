//! `INFER_SCHEMA` of CSV and JSON files. The types are
//! [`snowmock_exec::load::infer`]'s.

use std::collections::HashMap;

use snowmock_core::{SfError, SfResult};
use snowmock_exec::load::infer::{self, FileColumn, Kind};
use snowmock_exec::load::{self, CsvFormat};

use super::{FileFormat, Inferred, Selected, Stage, inferred};
use crate::catalog_exec::Output;

/// A column of the files so far.
struct Found<'a> {
    column: FileColumn,
    files: Vec<&'a str>,
}

pub(super) fn text_columns(
    format: &FileFormat,
    stage: &Stage,
    mut files: Vec<(Selected, Vec<u8>)>,
) -> SfResult<Output> {
    let count = files.len();
    let mut found: Vec<Found<'_>> = Vec::new();
    // Where each name is in `found`.
    let mut places: HashMap<String, usize> = HashMap::new();
    let mut first_names: Option<Vec<String>> = None;
    for (file, bytes) in &mut files {
        let path = stage.path(&file.file);
        let bytes = std::mem::take(bytes);
        let columns = match format {
            FileFormat::Csv(csv) => {
                let text = load::text(path, bytes, csv.compression)?;
                let columns = infer::csv(&text, csv)?;
                let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
                // What files with different columns give isn't recorded.
                if *first_names.get_or_insert_with(|| names.clone()) != names {
                    return Err(SfError::not_supported(format!(
                        "INFER_SCHEMA over CSV files with different columns ('{path}')"
                    )));
                }
                columns
            }
            FileFormat::Json(json) => {
                infer::json(&load::text(path, bytes, json.compression)?, *json)?
            }
            FileFormat::Parquet(_) => return Err(SfError::internal("Parquet as text")),
        };
        for column in columns {
            match places.get(&column.name).and_then(|at| found.get_mut(*at)) {
                Some(known) => {
                    known.column.kind = match (known.column.kind, column.kind) {
                        (Some(a), Some(b)) => Some(a.of_two_files(b)?),
                        (a, b) => a.or(b),
                    };
                    known.files.push(path);
                }
                None => {
                    places.insert(column.name.clone(), found.len());
                    found.push(Found {
                        column,
                        files: vec![path],
                    });
                }
            }
        }
    }
    found.sort_by(|a, b| (a.column.order, &a.column.name).cmp(&(b.column.order, &b.column.name)));
    let csv = matches!(format, FileFormat::Csv(CsvFormat { .. }));
    let found = found
        .into_iter()
        .map(|f| Inferred {
            name: f.column.name,
            ty: f.column.kind.unwrap_or(Kind::Text).to_string(),
            // Always, as recorded: also when no value is missing.
            nullable: true,
            files: f.files,
            order: f.column.order,
        })
        .collect();
    Ok(inferred(found, count, |c| {
        if csv {
            format!("${}::{}", c.order + 1, c.ty)
        } else {
            format!("$1:{}::{}", c.name, c.ty)
        }
    }))
}
