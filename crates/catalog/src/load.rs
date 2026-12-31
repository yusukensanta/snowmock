//! A table's load history as the catalog records it.
//!
//! Snowflake remembers which staged files a `COPY INTO <table>` has loaded, so
//! that running the same `COPY` again loads nothing twice. The history is
//! metadata of the table: it goes with a dropped or replaced table and follows
//! a renamed one, like the table's partitions.

use snowmock_core::Timestamp;

use crate::{Added, PartitionMeta};

/// What a change of a table's partitions does with them.
#[derive(Debug)]
pub enum Partitions<'a> {
    /// Appends these.
    Append {
        /// The partitions.
        parts: Vec<PartitionMeta>,
        /// Those of them with new rows only.
        added: Added,
    },
    /// Puts `parts` in the place of all of them. With `expected`, only when
    /// the table has exactly these paths in this order.
    Replace {
        /// The paths that the table must have, if it matters.
        expected: Option<&'a [String]>,
        /// The partitions that the table has then.
        parts: Vec<PartitionMeta>,
        /// Those of them with new rows only.
        added: Added,
    },
}

/// What the same change does with the table's load history.
#[derive(Debug)]
pub enum History {
    /// Adds these files.
    Add(Vec<LoadedFile>),
    /// Puts these in the place of all of them; none empties it.
    Replace(Vec<LoadedFile>),
}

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
