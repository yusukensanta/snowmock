//! Which server left an entry of an open transaction in the log (ADR 0020).
//!
//! Two servers can have one data directory, and one that starts settles what a
//! stopped one left open. It has to leave alone what a running one has open. So
//! each entry has the number of its server, and a server with such entries
//! holds a lock on a file with that number beside the database. The operating
//! system lets go of it when the process ends, however it ends.
//!
//! The files are made, and those of others taken away, only by who has
//! `SQLite`'s write lock, so no two servers do that at once. The file of a server
//! that has ended can stay, without a lock, until the next start: a process ends
//! without waiting for its threads to let go of the store.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::Connection;
use snowmock_core::SfResult;

use super::{poisoned, sql_err};

#[derive(Debug)]
pub(super) struct Server {
    /// The database, unless it is in memory.
    database: Option<PathBuf>,
    /// The number of this server and its locked file, from the first entry on.
    /// Without a file where none could be made or locked.
    shown: Mutex<Option<(u32, Option<File>)>>,
}

/// A random number of 31 bits, so that a mark with it is positive. It comes
/// from the keys that the standard library draws for its hash maps.
fn draw() -> u32 {
    let random = RandomState::new().build_hasher().finish().to_ne_bytes();
    u32::from_ne_bytes([random[0], random[1], random[2], random[3]]) >> 1
}

/// The file of the server with this number.
fn file_of(database: &Path, number: u32) -> PathBuf {
    let mut name = database.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".open-{number}"));
    database.with_file_name(name)
}

/// What the entries of a server mean when its file can't tell.
fn warn(path: &Path, what: &str, error: &std::io::Error) {
    tracing::warn!("{}: {error}: {what}", path.display());
}

impl Server {
    pub(super) const fn new(database: Option<PathBuf>) -> Self {
        Self {
            database,
            shown: Mutex::new(None),
        }
    }

    /// The mark of a transaction of this server as the log has it. `None` when
    /// this server has written no entry.
    pub(super) fn mark(&self, transaction: u32) -> SfResult<Option<i64>> {
        let shown = self.shown.lock().map_err(|_| poisoned())?;
        Ok(shown.as_ref().map(|(number, _)| with(*number, transaction)))
    }

    /// The transaction of this server that has the mark `mark` in the log.
    pub(super) fn transaction_of(&self, mark: i64) -> SfResult<Option<u32>> {
        let shown = self.shown.lock().map_err(|_| poisoned())?;
        let own = shown.as_ref().is_some_and(|(n, _)| *n == number_of(mark));
        Ok(u32::try_from(mark & i64::from(u32::MAX))
            .ok()
            .filter(|_| own))
    }

    /// [`Self::mark`] for an entry that is about to be written: shows the other
    /// servers that this one runs.
    pub(super) fn mark_to_write(&self, conn: &Connection, transaction: u32) -> SfResult<i64> {
        let mut shown = self.shown.lock().map_err(|_| poisoned())?;
        if let Some((number, _)) = shown.as_ref() {
            return Ok(with(*number, transaction));
        }
        take_write_lock(conn)?;
        let (number, file) = match &self.database {
            Some(database) => show(database, File::try_lock),
            None => (draw(), None),
        };
        *shown = Some((number, file));
        Ok(with(number, transaction))
    }

    /// Whether a server has left a file here, which can be a stopped one's.
    pub(super) fn any_file(&self) -> bool {
        self.database
            .as_deref()
            .is_some_and(|d| !files(d).is_empty())
    }

    /// Those of `numbers` that belong to a running server. Takes away the files
    /// of the stopped ones. Call it with the write lock.
    pub(super) fn running(&self, numbers: &BTreeSet<u32>) -> BTreeSet<u32> {
        let Some(database) = self.database.as_deref() else {
            return BTreeSet::new();
        };
        let mut all = files(database);
        all.extend(numbers);
        all.retain(|number| runs(&file_of(database, *number)));
        all.intersection(numbers).copied().collect()
    }
}

/// Has this transaction hold `SQLite`'s write lock, for which it waits. One that
/// reads first and then writes fails at once while another server writes.
pub(super) fn take_write_lock(conn: &Connection) -> SfResult<()> {
    conn.execute("DELETE FROM stream_rows WHERE 0", [])
        .map(drop)
        .map_err(|e| sql_err(&e))
}

fn with(number: u32, transaction: u32) -> i64 {
    i64::from(number) << 32 | i64::from(transaction)
}

/// The number of the server that a mark names.
pub(super) fn number_of(mark: i64) -> u32 {
    u32::try_from(mark >> 32).unwrap_or_default()
}

/// Makes a file with a number that no other server has, and locks it with
/// `lock`.
fn show(database: &Path, lock: impl Fn(&File) -> Result<(), TryLockError>) -> (u32, Option<File>) {
    let without = "a second server on this data directory takes the open transactions of \
                   this one for those of a stopped one, so streams can have wrong rows";
    loop {
        let number = draw();
        let path = file_of(database, number);
        let mut options = OpenOptions::new();
        // Also to read: on some network file systems only that can be locked.
        match options.read(true).write(true).create_new(true).open(&path) {
            Ok(file) => match lock(&file) {
                Ok(()) => return (number, Some(file)),
                // Nobody else can have it, so this is no lock to rely on either.
                Err(e) => {
                    warn(&path, without, &e.into());
                    // Without its file, this server counts as stopped.
                    let _ = std::fs::remove_file(&path);
                    return (number, None);
                }
            },
            // The number of another one.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => {
                warn(&path, without, &e);
                return (number, None);
            }
        }
    }
}

/// Whether the server with this file runs. Takes the file of a stopped one
/// away. What can't be told counts as running: its entries wait then, and
/// none is lost.
fn runs(path: &Path) -> bool {
    let waits = "can't tell whether its server runs; what that one left open stays out of \
                 the streams until a start can";
    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => match file.try_lock() {
            Ok(()) => {
                let _ = std::fs::remove_file(path);
                false
            }
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(e)) => {
                warn(path, waits, &e);
                true
            }
        },
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => {
            warn(path, waits, &e);
            true
        }
    }
}

/// The numbers of the servers that have a file beside the database.
fn files(database: &Path) -> BTreeSet<u32> {
    let name = database.file_name().unwrap_or_default().to_str();
    let (Some(name), Some(directory)) = (name, database.parent()) else {
        return BTreeSet::new();
    };
    let of = |entry: std::fs::DirEntry| {
        let file = entry.file_name();
        let number = file.to_str()?.strip_prefix(name)?.strip_prefix(".open-")?;
        // As it is written: no sign, and no zero in front.
        let read: u32 = number.parse().ok()?;
        (read.to_string() == number).then_some(read)
    };
    let found = std::fs::read_dir(directory).into_iter().flatten().flatten();
    found.filter_map(of).collect()
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Ok(shown) = self.shown.get_mut()
            && let Some((number, Some(_))) = shown
            && let Some(database) = &self.database
        {
            let _ = std::fs::remove_file(file_of(database, *number));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Without a place for the file, the statement works, and it is tried once.
    #[test]
    fn a_file_that_cant_be_made_is_no_error() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE stream_rows (a)").unwrap();
        let nowhere = std::env::temp_dir().join("snowmock-no-such-directory/db");
        let server = Server::new(Some(nowhere));
        assert_eq!(server.mark(1).unwrap(), None);
        let mark = server.mark_to_write(&conn, 1).unwrap();
        assert!(mark > 0);
        assert_eq!(server.mark(1).unwrap(), Some(mark));
        assert_eq!(server.mark_to_write(&conn, 2).unwrap(), mark + 1);
        assert_eq!(server.running(&[number_of(mark)].into()), BTreeSet::new());
    }

    /// A file that can't be locked is taken away, and no other is tried.
    #[test]
    fn a_file_system_without_locks_leaves_no_file() {
        let directory = format!("snowmock-server-unlocked-{}", std::process::id());
        let directory = std::env::temp_dir().join(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let tried = std::cell::Cell::new(0);
        let refuse = |error: fn() -> TryLockError| {
            show(&directory.join("db"), |_| {
                tried.set(tried.get() + 1);
                Err(error())
            })
        };
        assert!(refuse(|| TryLockError::WouldBlock).1.is_none());
        let unsupported = || TryLockError::Error(ErrorKind::Unsupported.into());
        assert!(refuse(unsupported).1.is_none());
        assert_eq!(tried.get(), 2);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// Only names that a server writes are its files.
    #[test]
    fn other_files_are_left_alone() {
        let directory = format!("snowmock-server-files-{}", std::process::id());
        let directory = std::env::temp_dir().join(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let database = directory.join("db");
        for name in [
            "db.open-7",
            "db.open--7",
            "db.open-+7",
            "db.open-07",
            "db.open-x",
            "d.open-8",
        ] {
            std::fs::write(directory.join(name), "").unwrap();
        }
        assert_eq!(files(&database), [7].into());
        let server = Server::new(Some(database));
        assert_eq!(server.running(&BTreeSet::new()), BTreeSet::new());
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 5);
        assert!(!server.any_file());
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
