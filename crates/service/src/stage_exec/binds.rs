//! Array binds that a driver has staged: above a number of cells it writes the
//! binds of an `INSERT` to CSV files in a temporary stage, and its request
//! names their directory (`bindStage`) instead of holding them (see
//! `docs/internals/sessions.md`).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use snowmock_core::{SfError, SfResult};
use snowmock_exec::load;
use snowmock_sql::stage;

use super::{FileFormat, file_format, load_error, remote_file_not_found, select};
use crate::catalog_exec::CatalogExec;
use crate::{Bind, Mode, Service, Session, Staging, txn};

/// What tells a file's place among the files of one upload: 4.x of the Python
/// connector names each by the number of its last row (`9.csv`, `10.csv`).
fn order(path: &str) -> (usize, &str) {
    let name = path.rsplit('/').next().unwrap_or(path);
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    (digits, name)
}

impl Service {
    /// The binds in the files below `location` (`@SYSTEM$BIND/<request id>`),
    /// read by the stage's file format. Field `n` of a record is a value of
    /// the `n`-th bind. CSV has no types, so all are `TEXT`, and the cast to
    /// the column's type decides, as when a `COPY` loads them.
    ///
    /// # Errors
    /// When the stage or its files don't exist or aren't what a driver writes.
    pub(crate) fn staged_binds(
        &self,
        session: &mut Session,
        location: &str,
    ) -> SfResult<BTreeMap<usize, Bind>> {
        let location = stage::location(location)?;
        let by = txn::By::nobody(&self.clock);
        let store = txn::Recording::new(&self.catalog, &session.txn, &session.temporary, by);
        let exec = CatalogExec {
            store: &store,
            temporary: &session.temporary.tables,
            engine: &self.engine,
            numbers: None,
            binds: &BTreeMap::new(),
            context: &mut session.context,
            facts: crate::context::facts!(session),
            session_parameters: &session.parameters,
            variables: &session.variables,
            history: crate::history(&self.results, &session.queries, &session.user),
            now: self.clock.now(),
            large: &self.large,
            turn: Cell::new(None),
            held: RefCell::default(),
            versions: RefCell::default(),
            staging: Some(Staging::new(&session.user, &self.stages, Mode::Execute)),
            texts: snowmock_exec::Texts::Session,
            copy_grants: false,
            table_options: snowmock_sql::TableOptions::default(),
            streams: crate::streams::Reads::No.into(),
        };
        let stage = exec.stage(&location, &session.user, "INSERT")?;
        let FileFormat::Csv(format) = file_format(&exec.format_of(None, &stage)?)? else {
            return Err(SfError::not_supported("binds in files other than CSV"));
        };
        // The files of this request only, not of one whose id starts alike.
        let directory = format!("{}/", location.path.trim_matches('/'));
        let mut files = select(&self.stages, &stage, &directory, None)?;
        if files.is_empty() {
            return Err(remote_file_not_found(&format!(
                "{}{directory}",
                stage.shown
            )));
        }
        files.sort_by(|a, b| order(&a.file.key).cmp(&order(&b.file.key)));

        let mut columns: Vec<Vec<Option<String>>> = Vec::new();
        for file in files {
            let path = stage.path(&file.file);
            let bytes = self.stages.read(&file.file.key)?;
            let content = load::text(
                path,
                bytes,
                format.compression,
                self.stages.max_decompressed(),
            )?;
            // A `COPY` finds no record in a file that is one line feed. Here
            // it is the last row of an upload, whose one value is NULL.
            let records = if content == "\n" {
                vec![vec![None]]
            } else {
                let parsed = load::csv(&content, &format, columns.len()).map_err(|e| match e {
                    load::CsvError::Problem(p) => load_error(
                        (p.code, p.sqlstate, &p.message),
                        (path, p.line, p.character),
                        (p.row, p.record_line),
                        &format!("${}", p.field + 1),
                    ),
                    load::CsvError::Other(e) => e,
                })?;
                parsed.records.into_iter().map(|r| r.fields).collect()
            };
            for fields in records {
                if columns.is_empty() {
                    columns.resize_with(fields.len(), Vec::new);
                }
                if fields.len() != columns.len() {
                    return Err(SfError::not_supported(
                        "staged binds with another number of values in each row",
                    ));
                }
                for (column, field) in columns.iter_mut().zip(fields) {
                    column.push(field);
                }
            }
        }
        let binds = columns.into_iter().enumerate();
        Ok(binds
            .map(|(i, values)| {
                let mut bind = Bind::array("TEXT", values);
                bind.staged = true;
                (i + 1, bind)
            })
            .collect())
    }
}
