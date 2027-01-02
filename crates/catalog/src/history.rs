//! The log of a table's changes, from which an older version of it is read
//! (ADR 0022).
//!
//! A table has one list of partitions, the current one. Beside it, every change
//! notes what it took out of the list and what it added. An older version is the
//! current list with the changes of later versions undone.
//!
//! A change outside a transaction gets its *version*, a number that only grows
//! over all tables of a store, when it is made. The changes of a transaction get
//! theirs together when that commits
//! ([`MetadataStore::settle_changes`](crate::MetadataStore::settle_changes)).

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::Arc;

use snowmock_core::{Clock, Timestamp};

use crate::constraint::Constraint;
use crate::{ColumnDef, PartitionMeta, Table};

/// Who changes the tables: what the store writes to the log about the statement.
/// It is a matter of the thread and no argument, because a statement changes
/// tables through a dozen methods. A change without an author isn't logged, and
/// ends the history of its table: what is known begins anew with the next one that
/// has an author.
#[derive(Debug, Clone)]
pub struct Author {
    /// The id of the statement, when it has one that `AT` can know.
    pub statement: Option<String>,
    /// Whether `AT (STATEMENT => …)` can name it: most DDL can't be.
    pub nameable: bool,
    /// The mark of the open transaction. Only changes of the rows belong to it:
    /// DDL has a version of its own at once.
    pub transaction: Option<u32>,
    /// The time of a change is read from it when the store has its lock. An earlier
    /// one would put the change into versions that others have read without it while
    /// this waited.
    pub clock: Arc<dyn Clock>,
}

thread_local! {
    static AUTHOR: RefCell<Option<Author>> = const { RefCell::new(None) };
}

/// An [`Author`] on this thread, until it is dropped. Then the one before is back.
#[derive(Debug)]
pub struct Writing(Option<Author>);

impl Author {
    /// What this thread changes from now on is this one's.
    #[must_use]
    pub fn enter(self) -> Writing {
        Writing(AUTHOR.replace(Some(self)))
    }

    /// The author on this thread.
    pub(crate) fn current() -> Option<Self> {
        AUTHOR.with_borrow(Clone::clone)
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        AUTHOR.set(self.0.take());
    }
}

/// What a change of the table itself is undone to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// The full name: database, schema, table.
    pub name: [String; 3],
    /// The columns.
    pub columns: Vec<ColumnDef>,
    /// The keys.
    pub constraints: Vec<Constraint>,
}

impl Definition {
    pub(crate) fn of(table: &Table) -> Self {
        Self {
            name: [&table.database, &table.schema, &table.name].map(Clone::clone),
            columns: table.columns.clone(),
            constraints: table.constraints.clone(),
        }
    }

    /// Whether `table` is another version than this. The next value of an identity
    /// column isn't one: it moves with each `INSERT`.
    pub(crate) fn differs(&self, table: &Table) -> bool {
        let still = |columns: &[ColumnDef]| -> Vec<ColumnDef> {
            let mut columns = columns.to_vec();
            for identity in columns.iter_mut().filter_map(|c| c.identity.as_mut()) {
                identity.next = 0;
            }
            columns
        };
        [&table.database, &table.schema, &table.name] != self.name.each_ref()
            || table.constraints != self.constraints
            || still(&table.columns) != still(&self.columns)
    }
}

/// What happened to a table as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableEvent {
    /// `DROP TABLE`, or another table took its place.
    Dropped,
    /// `UNDROP TABLE`.
    Restored,
}

impl TableEvent {
    pub(crate) fn stored(self) -> &'static str {
        match self {
            Self::Dropped => "DROPPED",
            Self::Restored => "RESTORED",
        }
    }

    pub(crate) fn read(text: &str) -> Option<Self> {
        [Self::Dropped, Self::Restored]
            .into_iter()
            .find(|event| event.stored() == text)
    }
}

/// When a change became a version, for everybody.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Moment {
    /// The version: a number that only grows.
    pub version: u64,
    /// The time. It never goes back, also when the clock does.
    pub time: Timestamp,
}

impl Default for Moment {
    /// The one before every other.
    fn default() -> Self {
        Self {
            version: 0,
            time: Timestamp::from_micros(i64::MIN),
        }
    }
}

impl Moment {
    /// The next one after this, which is the last, at the time `at`.
    #[must_use]
    pub(crate) fn next(self, at: Timestamp) -> Self {
        Self {
            version: self.version + 1,
            time: self.time.max(at),
        }
    }
}

/// One change of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableChange {
    /// When it was made.
    pub made_on: Timestamp,
    /// When it became a version; `None` while its transaction is open.
    pub committed: Option<Moment>,
    /// The mark of its transaction, while that is open and of this server.
    pub transaction: Option<u32>,
    /// The statement that made it.
    pub statement: Option<String>,
    /// Whether `AT (STATEMENT => …)` can name that.
    pub nameable: bool,
    /// The paths of the partitions that it added.
    pub added: Vec<String>,
    /// Those that it took out, each with its place in the list before.
    pub removed: Vec<(usize, PartitionMeta)>,
    /// What the table was before, when its columns, its keys or its name changed.
    pub before: Option<Definition>,
    /// What happened to the table as a whole.
    pub event: Option<TableEvent>,
}

/// What the log has of a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamedChange {
    /// Whether `AT (STATEMENT => …)` can name it.
    pub nameable: bool,
    /// The first version that it made and the last one: each table that it changed can
    /// have one of its own. `None` while its transaction is open.
    pub committed: Option<(u64, Moment)>,
}

impl NamedChange {
    /// What the log has of a statement that made this change, and all that `known` is of.
    pub(crate) fn with(change: &TableChange, known: Option<Self>) -> Self {
        let of = change.committed.map(|moment| (moment.version, moment));
        let committed = match (of, known) {
            (Some((first, last)), Some(known)) => known
                .committed
                .map(|(other, moment)| (first.min(other), last.max(moment))),
            (of, None) => of,
            (None, _) => None,
        };
        Self {
            nameable: change.nameable,
            committed,
        }
    }
}

/// What is known of a table's past.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableHistory {
    /// The first version that is known.
    pub since: Moment,
    /// The changes after it, in the order in which they were made.
    pub changes: Vec<TableChange>,
}

/// When the log of a table is cleaned, whose own retention period, or that of what it is
/// in, is some days.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cleaning {
    /// What became a version before this goes. Nobody can ask for it any more.
    pub until: Timestamp,
    /// But only when the first change is older than this, a tenth of the period more.
    /// Else each write would go through the whole log for the one change that got too
    /// old meanwhile.
    pub due: Timestamp,
}

impl Cleaning {
    /// One day stays at the least, so that going to 0 days and back brings the versions
    /// back, as recorded.
    pub(crate) fn at(now: Timestamp, days: Option<u64>) -> Self {
        const DAY: i64 = 86_400_000_000;
        let days = days.unwrap_or(crate::retention::DEFAULT_DAYS).max(1);
        let period = i64::try_from(days).unwrap_or(i64::MAX).saturating_mul(DAY);
        let before = |long: i64| Timestamp::from_micros(now.as_micros().saturating_sub(long));
        Self {
            until: before(period),
            due: before(period.saturating_add(period / 10)),
        }
    }
}

impl TableHistory {
    /// What the table was in the version without the changes that `stays` is false for;
    /// `None` when it was as it is now.
    #[must_use]
    pub fn definition(&self, stays: &dyn Fn(&TableChange) -> bool) -> Option<&Definition> {
        let mut undone = self.changes.iter().filter(|change| !stays(change));
        undone.find_map(|change| change.before.as_ref())
    }

    /// The last column id in an older version, of a definition or a partition.
    #[must_use]
    pub fn last_column_id(&self) -> u32 {
        let of = |change: &TableChange| {
            let defined = change.before.iter().flat_map(|before| &before.columns);
            let written = change.removed.iter().flat_map(|(_, part)| &part.columns);
            let last = defined.map(|column| column.id).max();
            last.max(written.map(|stats| stats.id).max())
        };
        self.changes.iter().filter_map(of).max().unwrap_or(0)
    }

    /// Forgets the changes that are too old, if it is time for that. The history is known
    /// from the last of them on, whatever the period is later. Those of an open
    /// transaction stay.
    pub(crate) fn clean(&mut self, cleaning: Cleaning) {
        let first = self.changes.iter().find_map(|change| change.committed);
        if first.is_none_or(|first| first.time >= cleaning.due) {
            return;
        }
        let since = &mut self.since;
        self.changes.retain(|change| {
            let old = change.committed.filter(|m| m.time < cleaning.until);
            *since = (*since).max(old.unwrap_or_default());
            old.is_none()
        });
    }

    /// `current`, the table's partitions now, as they were without the changes that
    /// `stays` is false for. They are undone in the reverse of the order in which
    /// they were made.
    ///
    /// `None` when one can't be undone: a later change that stays has rewritten
    /// what it added. Then no list of partitions has the one without the other.
    #[must_use]
    pub fn undone(
        &self,
        current: Vec<PartitionMeta>,
        stays: &dyn Fn(&TableChange) -> bool,
    ) -> Option<Vec<PartitionMeta>> {
        let mut list = current;
        for change in self.changes.iter().rev().filter(|change| !stays(change)) {
            // Nearly all are `INSERT`s that nothing came after: without a look at the rest
            // of the list, of which each of thousands would take one.
            if change.removed.is_empty() && ends_with(&list, &change.added) {
                list.truncate(list.len() - change.added.len());
                continue;
            }
            let added: BTreeSet<&str> = change.added.iter().map(String::as_str).collect();
            let before = list.len();
            list.retain(|p| !added.contains(p.path.as_str()));
            if before - list.len() != added.len() {
                return None;
            }
            let there: BTreeSet<&str> = list.iter().map(|p| p.path.as_str()).collect();
            if (change.removed.iter()).any(|(_, p)| there.contains(p.path.as_str())) {
                return None;
            }
            // Each place is the one in the list with those before it.
            for (place, part) in &change.removed {
                list.insert((*place).min(list.len()), part.clone());
            }
        }
        Some(list)
    }
}

fn ends_with(list: &[PartitionMeta], added: &[String]) -> bool {
    let end = list.iter().rev().map(|p| &p.path);
    list.len() >= added.len() && added.iter().rev().eq(end.take(added.len()))
}

/// How a transaction ended.
#[derive(Debug, Clone, Copy)]
pub enum TransactionEnd<'a> {
    /// Its changes become one version.
    Committed,
    /// Its changes were undone, by writes that have its mark too, and nothing is left
    /// of them in the log.
    RolledBack {
        /// When the tables were made whose changes couldn't be undone: these get a
        /// version, because the rows stay.
        kept: &'a [Timestamp],
    },
}

/// A table with its past, all from one read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TablePast {
    /// Its definition now.
    pub table: Table,
    /// Its partitions now.
    pub partitions: Vec<PartitionMeta>,
    /// `None` when nothing is known but that: nobody has begun it, or an older
    /// version has written to the table, which has no log.
    pub history: Option<TableHistory>,
}

/// A table that is in a schema, was there and is kept, or had a name there once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaPast {
    /// The table with its past.
    pub past: TablePast,
    /// When it was dropped, for a kept version.
    pub dropped_on: Option<Timestamp>,
}

impl SchemaPast {
    /// Whether the log has a name of it in this schema.
    pub(crate) fn was_in(history: &TableHistory, database: &str, schema: &str) -> bool {
        let names = history.changes.iter().filter_map(|c| c.before.as_ref());
        names
            .map(|was| &was.name)
            .any(|[d, s, _]| d == database && s == schema)
    }
}

/// What makes `after` out of `before`: the paths that were added, and the partitions
/// that were taken out with their places. No partition is twice in a list.
pub(crate) fn difference(
    before: &[PartitionMeta],
    after: &[PartitionMeta],
) -> (Vec<String>, Vec<(usize, PartitionMeta)>) {
    let paths = |list: &[PartitionMeta]| -> BTreeSet<String> {
        list.iter().map(|p| p.path.clone()).collect()
    };
    let (was, is) = (paths(before), paths(after));
    let added = after.iter().map(|p| &p.path);
    let added = added.filter(|path| !was.contains(*path)).cloned().collect();
    let removed = before.iter().enumerate();
    let removed = removed.filter(|(_, p)| !is.contains(&p.path));
    (added, removed.map(|(at, p)| (at, p.clone())).collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn part(path: &str) -> PartitionMeta {
        PartitionMeta {
            path: path.into(),
            row_count: 1,
            bytes: 1,
            created_on: Timestamp::from_micros(0),
            columns: Vec::new(),
        }
    }

    fn list(paths: &str) -> Vec<PartitionMeta> {
        paths.chars().map(|c| part(&c.to_string())).collect()
    }

    fn paths(list: &[PartitionMeta]) -> String {
        list.iter().map(|p| p.path.as_str()).collect()
    }

    /// A history whose lists are these, each change with the version of its place.
    fn history(lists: &[&str]) -> TableHistory {
        let changes = lists.windows(2).zip(1..).map(|(pair, version)| {
            let (added, removed) = difference(&list(pair[0]), &list(pair[1]));
            TableChange {
                made_on: Timestamp::from_micros(0),
                committed: Some(Moment {
                    version,
                    time: Timestamp::from_micros(0),
                }),
                transaction: None,
                statement: None,
                nameable: true,
                added,
                removed,
                before: None,
                event: None,
            }
        });
        TableHistory {
            since: Moment::default(),
            changes: changes.collect(),
        }
    }

    #[test]
    fn every_version_comes_back_in_its_order() {
        let lists = [
            "", "a", "ab", "abcde", "axcde", "ce", "", "ce", "cef", "fce",
        ];
        let history = history(&lists);
        let current = list(lists[lists.len() - 1]);
        for (version, expected) in lists.iter().enumerate().take(lists.len() - 1) {
            let stays = |change: &TableChange| {
                change.committed.unwrap().version <= u64::try_from(version).unwrap()
            };
            let was = history.undone(current.clone(), &stays).unwrap();
            // The last change moves one only, which the log doesn't know.
            let order = |text: &str| {
                let mut all: Vec<char> = text.chars().collect();
                all.sort_unstable();
                all
            };
            assert_eq!(order(&paths(&was)), order(expected), "{version}");
            if version < 6 {
                assert_eq!(paths(&was), *expected, "{version}");
            }
        }
    }

    #[test]
    fn a_change_that_a_later_one_builds_on_is_not_undone_alone() {
        let history = history(&["a", "ab", "ac"]);
        // `c` has the rows of `b`.
        let first = |change: &TableChange| change.committed.unwrap().version != 1;
        assert_eq!(history.undone(list("ac"), &first), None);
        // The other way round it is fine.
        let second = |change: &TableChange| change.committed.unwrap().version != 2;
        assert_eq!(paths(&history.undone(list("ac"), &second).unwrap()), "ab");
        // What was taken out and is there again was put there by another change.
        let taken = self::history(&["ab", "b", "ab"]);
        assert_eq!(taken.undone(list("ab"), &first), None);
    }

    #[test]
    fn an_author_is_the_threads_until_it_is_dropped() {
        let author = |statement: &str| Author {
            statement: Some(statement.into()),
            nameable: true,
            transaction: None,
            clock: Arc::new(snowmock_core::SystemClock),
        };
        let current = || Author::current().and_then(|author| author.statement);
        assert_eq!(current(), None);
        let outer = author("a").enter();
        {
            let _inner = author("b").enter();
            assert_eq!(current().as_deref(), Some("b"));
        }
        assert_eq!(current().as_deref(), Some("a"));
        let other = std::thread::spawn(|| Author::current().is_none());
        assert!(other.join().unwrap());
        drop(outer);
        assert_eq!(current(), None);
    }
}
