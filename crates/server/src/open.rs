//! The statements that are being run, so that a shutdown can wait for them.
//!
//! A statement runs on a blocking thread, also after its client has gone, and
//! nothing can stop it there. So the server counts them itself: the HTTP
//! server only knows the requests whose clients still wait.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How often [`Open::none_left`] looks.
const LOOK: Duration = Duration::from_millis(20);

/// The open statements, by number, with the word that each starts with. The rest of
/// the text can hold credentials, so it isn't kept.
#[derive(Debug, Clone, Default)]
pub(crate) struct Open(Arc<Mutex<Statements>>);

#[derive(Debug, Default)]
struct Statements {
    last: u64,
    open: BTreeMap<u64, String>,
}

/// An open statement, until it is dropped.
#[derive(Debug)]
pub(crate) struct Statement {
    of: Open,
    number: u64,
}

impl Drop for Statement {
    fn drop(&mut self) {
        self.of.lock().open.remove(&self.number);
    }
}

impl Open {
    fn lock(&self) -> MutexGuard<'_, Statements> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts the statement `sql` as open for as long as the result is kept. Move it to
    /// the thread that runs the statement.
    pub(crate) fn statement(&self, sql: &str) -> Statement {
        let word = first_word(sql).to_ascii_uppercase();
        let mut statements = self.lock();
        statements.last += 1;
        let number = statements.last;
        statements.open.insert(number, word);
        drop(statements);
        Statement {
            of: self.clone(),
            number,
        }
    }

    /// The words that the open statements start with, the oldest first.
    pub(crate) fn words(&self) -> Vec<String> {
        self.lock().open.values().cloned().collect()
    }

    /// Returns when no statement is open.
    pub(crate) async fn none_left(&self) {
        while !self.lock().open.is_empty() {
            tokio::time::sleep(LOOK).await;
        }
    }
}

/// The first word of `sql` after comments and brackets, `?` if there is none.
pub(crate) fn first_word(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        let after = if sql.starts_with("--") || sql.starts_with("//") {
            sql.split_once('\n')
        } else if sql.starts_with("/*") {
            sql.split_once("*/")
        } else {
            let end = sql.find(|c: char| !c.is_ascii_alphabetic());
            let word = &sql[..end.unwrap_or(sql.len())];
            return if word.is_empty() { "?" } else { word };
        };
        let Some((_, after)) = after else {
            return "?";
        };
        sql = after;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_is_open_until_it_is_dropped() {
        let open = Open::default();
        let insert = open.statement("  insert into t values ('secret')");
        let select = open.statement("SELECT 1");
        assert_eq!(open.words(), ["INSERT", "SELECT"]);
        drop(insert);
        assert_eq!(open.words(), ["SELECT"]);
        drop(select);
        assert_eq!(open.words(), [""; 0]);
    }

    #[test]
    fn a_word_comes_after_comments_and_brackets() {
        for (sql, word) in [
            ("/* {\"app\": \"dbt\"} */ select 1", "select"),
            ("-- insert\n// update\n merge into t", "merge"),
            ("((select 1) union all select 2)", "select"),
            ("/* never closed", "?"),
            ("-- only a comment", "?"),
            ("$1", "?"),
            ("", "?"),
        ] {
            assert_eq!(first_word(sql), word, "{sql}");
        }
    }
}
