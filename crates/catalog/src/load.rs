//! A table's load history as the catalog records it.
//!
//! Snowflake remembers which staged files a `COPY INTO <table>` has loaded, so
//! that running the same `COPY` again loads nothing twice. The history is
//! metadata of the table: it goes with a dropped or replaced table and follows
//! a renamed one, like the table's partitions.

use snowmock_core::Timestamp;

/// One staged file that was loaded into a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFile {
    /// Where the file was, as the stage store names it: unique over all stages.
    pub file: String,
    /// MD5 of the file's bytes, in hex. A file with the same name and other
    /// content counts as a new file.
    pub md5: String,
    /// Rows loaded from it.
    pub rows: u64,
    /// When it was loaded.
    pub loaded_on: Timestamp,
}
