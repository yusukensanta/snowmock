//! The actions of an `ALTER TABLE`. A statement has one (recorded 2026-12-26,
//! #562): `ADD` and `DROP` take a list of columns, and everything else behind a
//! comma is a syntax error.
//!
//! sqlparser reads it the other way round: any actions behind commas, each with
//! its own words. So the list is written out here, before the statement is
//! parsed: `ADD a INT, b INT` as `ADD COLUMN a INT, ADD COLUMN b INT`, which
//! also gives each column its own `IF [NOT] EXISTS`.

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::{Location, Token, TokenWithSpan};

use crate::dml_errors::Tokens;

/// The words that begin a key of a table.
const KEYS: &[&[&str]] = &[
    &["CONSTRAINT"],
    &["UNIQUE"],
    &["PRIMARY", "KEY"],
    &["FOREIGN", "KEY"],
];

/// What `ADD` and `DROP` do with something else than columns and keys. These are
/// left for the parser.
const OTHERS: &[&[&str]] = &[
    &["ROW", "ACCESS"],
    &["ALL", "ROW"],
    &["AGGREGATION", "POLICY"],
    &["JOIN", "POLICY"],
    &["STORAGE", "LIFECYCLE"],
    &["SEARCH", "OPTIMIZATION"],
    &["CLUSTERING", "KEY"],
    &["DATA", "METRIC"],
];

/// The words that can't name a column in a list. `PRIMARY` and `FOREIGN` can,
/// so that the error is at the `KEY` behind them.
const RESERVED: &[&str] = &["ALTER", "COLUMN", "CONSTRAINT", "DROP", "SET", "UNIQUE"];

/// The tokens of an `ALTER TABLE` without white space, by their places in it.
struct Actions<'t> {
    tokens: &'t mut Vec<TokenWithSpan>,
    places: Vec<usize>,
    /// Words to put before the token at a place, and places to leave out.
    before: Vec<(usize, &'static str)>,
    gone: Vec<usize>,
    /// Where the names of a `DROP` are that have an `IF EXISTS` of their own.
    optional: Vec<Location>,
}

impl Actions<'_> {
    fn token(&self, at: usize) -> Option<&Token> {
        let place = self.places.get(at)?;
        Some(&self.tokens[*place].token)
    }

    fn is(&self, at: usize, word: &str) -> bool {
        matches!(self.token(at), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    }

    fn are(&self, at: usize, words: &[&str]) -> bool {
        words.iter().enumerate().all(|(n, w)| self.is(at + n, w))
    }

    fn any(&self, at: usize, phrases: &[&[&str]]) -> bool {
        phrases.iter().any(|words| self.are(at, words))
    }

    fn is_end(&self, at: usize) -> bool {
        matches!(self.token(at), None | Some(Token::SemiColon | Token::EOF))
    }

    /// The comma or bracket that ends what is at `at`, or the end.
    fn element_end(&self, mut at: usize) -> usize {
        let mut depth = 0_usize;
        while !self.is_end(at) {
            match self.token(at) {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen | Token::Comma) if depth == 0 => break,
                Some(Token::RParen) => depth -= 1,
                _ => {}
            }
            at += 1;
        }
        at
    }

    /// `001003` at the token at `at`, or at the end.
    fn unexpected(&self, sql: &str, at: usize) -> SfError {
        let tokens = Tokens::of(sql);
        match self.places.get(at) {
            Some(&place) if !self.is_end(at) => {
                tokens.unexpected_from(self.tokens[place].span.start)
            }
            _ => tokens.unexpected(&[tokens.end()]),
        }
    }

    /// No comma may follow what begins at `at`.
    fn alone(&self, sql: &str, at: usize) -> SfResult<()> {
        let end = self.element_end(at);
        match self.token(end) {
            Some(Token::Comma) => Err(self.unexpected(sql, end)),
            _ => Ok(()),
        }
    }

    /// The columns of an `ADD`, from `at`, which is behind that word.
    fn added(&mut self, sql: &str, mut at: usize) -> SfResult<()> {
        // `ADD (a INT, b INT)`.
        let bracket = matches!(self.token(at), Some(Token::LParen));
        if bracket {
            self.gone.push(at);
            at += 1;
        }
        let mut first = true;
        loop {
            let column = self.is(at, "COLUMN");
            if !column {
                self.before.push((at, "COLUMN"));
            }
            at += usize::from(column);
            if self.are(at, &["IF", "NOT", "EXISTS"]) {
                at += 3;
            }
            if !first {
                if RESERVED.iter().any(|w| self.is(at, w)) {
                    return Err(self.unexpected(sql, at));
                }
                // Then the word before it names a column, and this is no type.
                let key = self.are(at, &["PRIMARY", "KEY"]) || self.are(at, &["FOREIGN", "KEY"]);
                let text = self.are(at, &["UNSET", "COMMENT"]);
                // `ADD` names a column here.
                let again =
                    self.is(at, "ADD") && (self.is(at + 1, "COLUMN") || self.any(at + 1, KEYS));
                let rename = self.are(at, &["RENAME", "TO"]) || self.are(at, &["RENAME", "COLUMN"]);
                if key || text || again || rename {
                    return Err(self.unexpected(sql, at + 1));
                }
                if self.is_end(at) {
                    return Err(self.unexpected(sql, at));
                }
            }
            let end = self.element_end(at);
            match self.token(end) {
                Some(Token::Comma) => {
                    at = end + 1;
                    // `ADD` goes before the `COLUMN` that is there or comes.
                    self.before.push((at, "ADD"));
                    first = false;
                }
                Some(Token::RParen) if bracket => {
                    self.gone.push(end);
                    if self.is_end(end + 1) {
                        return Ok(());
                    }
                    return Err(self.unexpected(sql, end + 1));
                }
                // The bracket is never closed.
                _ if bracket => return Err(self.unexpected(sql, end)),
                _ => return Ok(()),
            }
        }
    }

    /// The columns of a `DROP`, from `at`, which is behind that word. The
    /// parser reads them as names behind commas, so the other words go.
    fn dropped(&mut self, sql: &str, mut at: usize) -> SfResult<()> {
        if matches!(self.token(at), Some(Token::LParen)) {
            return Ok(());
        }
        if self.is(at, "COLUMN") {
            at += 1;
        } else {
            self.before.push((at, "COLUMN"));
        }
        if self.are(at, &["IF", "EXISTS"]) {
            at += 2;
        }
        loop {
            let end = self.element_end(at);
            if !matches!(self.token(end), Some(Token::Comma)) {
                return Ok(());
            }
            at = end + 1;
            if self.is(at, "COLUMN") {
                self.gone.push(at);
                at += 1;
            }
            let optional = self.are(at, &["IF", "EXISTS"]);
            if optional {
                self.gone.extend([at, at + 1]);
                at += 2;
            }
            if RESERVED.iter().any(|w| self.is(at, w)) || self.is_end(at) {
                return Err(self.unexpected(sql, at));
            }
            if self.are(at, &["RENAME", "TO"]) {
                return Err(self.unexpected(sql, at + 1));
            }
            if let Some(&place) = self.places.get(at).filter(|_| optional) {
                self.optional.push(self.tokens[place].span.start);
            }
        }
    }

    fn read(&mut self, sql: &str) -> SfResult<()> {
        if !self.are(0, &["ALTER", "TABLE"]) {
            return Ok(());
        }
        let mut at = 2;
        if self.are(at, &["IF", "EXISTS"]) {
            at += 2;
        }
        // The table's name.
        at += 1;
        while matches!(self.token(at), Some(Token::Period)) {
            // `db..t` leaves the schema out.
            while matches!(self.token(at), Some(Token::Period)) {
                at += 1;
            }
            at += 1;
        }
        // Snowflake has `RENAME TO` alone, the parser `RENAME AS` too.
        if self.are(at, &["RENAME", "AS"]) {
            return Err(self.unexpected(sql, at));
        }
        if self.are(at, &["RENAME", "TO"]) {
            let end = self.element_end(at);
            return match self.token(end) {
                Some(Token::Comma) => Err(self.unexpected(sql, at)),
                _ => Ok(()),
            };
        }
        let add = self.is(at, "ADD");
        if !add && !self.is(at, "DROP") {
            return Ok(());
        }
        at += 1;
        if self.any(at, KEYS) {
            self.alone(sql, at)
        } else if self.any(at, OTHERS) {
            Ok(())
        } else if add {
            self.added(sql, at)
        } else {
            self.dropped(sql, at)
        }
    }
}

/// Writes out the list of columns in the tokens of an `ALTER TABLE … ADD` or
/// `… DROP`; other statements stay as they are. Returns where the names of
/// dropped columns are that have an `IF EXISTS` of their own.
///
/// # Errors
/// `001003` for a second action.
pub(crate) fn take(sql: &str, tokens: &mut Vec<TokenWithSpan>) -> SfResult<Vec<Location>> {
    let places = tokens.iter().enumerate();
    let places = places.filter(|(_, t)| !matches!(t.token, Token::Whitespace(_)));
    let places = places.map(|(at, _)| at).collect();
    let mut actions = Actions {
        tokens,
        places,
        before: Vec::new(),
        gone: Vec::new(),
        optional: Vec::new(),
    };
    actions.read(sql)?;
    let Actions {
        places,
        mut before,
        mut gone,
        optional,
        ..
    } = actions;
    for at in &mut gone {
        *at = places[*at];
    }
    let mut edits: Vec<(usize, Option<&str>)> = gone.iter().map(|&at| (at, None)).collect();
    edits.extend(before.drain(..).map(|(at, word)| {
        let place = places.get(at).copied().unwrap_or(tokens.len());
        (place, Some(word))
    }));
    // From the back, so that the places before stay. Of two words at one place,
    // `COLUMN` is put in first and `ADD` or `DROP` in front of it.
    edits.sort_by_key(|(at, word)| (*at, word.map(|w| w == "COLUMN")));
    for (at, word) in edits.into_iter().rev() {
        match word {
            None => {
                tokens.remove(at);
            }
            Some(word) => {
                // Where the token behind it is, for the parser's errors.
                if let Some(span) = tokens.get(at).or_else(|| tokens.last()).map(|t| t.span) {
                    let token = Token::make_keyword(word);
                    tokens.insert(at, TokenWithSpan { token, span });
                }
            }
        }
    }
    Ok(optional)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use crate::{Compiled, TableChange, compile};

    /// What `ALTER TABLE t <action>` changes: the columns added, with `?` for
    /// `IF NOT EXISTS`, or those dropped, with `?` for `IF EXISTS`.
    fn columns(action: &str) -> String {
        let sql = format!("alter table db.s.t {action}");
        let Compiled::AlterTable { changes, .. } =
            compile(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        else {
            panic!("{sql}");
        };
        let mark = |skip: bool| if skip { "?" } else { "" };
        let each = |change: TableChange| match change {
            TableChange::AddColumn {
                column,
                if_not_exists,
                ..
            } => vec![format!("+{}{}", column.name, mark(if_not_exists))],
            TableChange::DropColumns { names, if_exists } => {
                let names = names.into_iter();
                names.map(|n| format!("-{n}{}", mark(if_exists))).collect()
            }
            other => panic!("{sql}: {other:?}"),
        };
        changes
            .into_iter()
            .flat_map(each)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The place and the token of the error of `ALTER TABLE t <action>`.
    fn unexpected(action: &str) -> (usize, String) {
        let sql = format!("alter table t {action}");
        let error = compile(&sql).unwrap_err();
        assert_eq!(error.code, "001003", "{sql}: {error:?}");
        let line = error.message.lines().nth(1).unwrap().to_string();
        let (place, found) = line.split_once(" unexpected '").unwrap();
        let position: usize = place.rsplit(' ').next().unwrap().parse().unwrap();
        // From the start of the action.
        (
            position - "alter table t ".len(),
            found.trim_end_matches("'.").to_string(),
        )
    }

    /// Recorded 2026-12-26.
    #[test]
    fn add_and_drop_take_a_list_of_columns() {
        for (action, expected) in [
            ("add b int, c int", "+B +C"),
            ("add column b int, c int", "+B +C"),
            ("add column b int, column c int", "+B +C"),
            ("add column if not exists b int, c int", "+B? +C"),
            ("add b int, if not exists c int", "+B +C?"),
            ("add b int, column if not exists c number(10, 2)", "+B +C?"),
            ("add (b int, c int)", "+B +C"),
            ("add (if not exists a int, c int);", "+A? +C"),
            ("add b int, rename int", "+B +RENAME"),
            ("add b int, primary int", "+B +PRIMARY"),
            ("add primary int", "+PRIMARY"),
            ("drop column a, d", "-A -D"),
            ("drop a, d", "-A -D"),
            ("drop column a, column d", "-A -D"),
            ("drop column a, if exists d", "-A -D?"),
            ("drop column if exists a, d", "-A? -D"),
            ("drop column a, a", "-A"),
        ] {
            assert_eq!(columns(action), expected, "{action}");
        }
    }

    /// Recorded 2026-12-26: a second action is a syntax error.
    #[test]
    fn a_statement_has_one_action() {
        for (action, place, found) in [
            ("add b int, drop column a", 11, "drop"),
            ("add b int, unique (b)", 11, "unique"),
            ("add b int, constraint k9 unique (b)", 11, "constraint"),
            ("add b int, primary key (b)", 19, "key"),
            ("add b int, foreign key (b) references p (a)", 19, "key"),
            ("add b int, alter column a comment 'x'", 11, "alter"),
            ("add b int, set comment = 'x'", 11, "set"),
            ("add b int, unset comment", 17, "comment"),
            ("add b int, rename to t9", 18, "to"),
            ("add b int,", 10, "<EOF>"),
            ("add (b int), (c int)", 11, ","),
            ("add (b int), c int", 11, ","),
            ("drop column a, drop column d", 15, "drop"),
            ("drop constraint k, drop constraint k", 17, ","),
            ("drop constraint k, add b int unique", 17, ","),
            ("drop constraint k, a", 17, ","),
            ("drop primary key, add b int", 16, ","),
            ("add primary key (a), drop constraint k", 19, ","),
            ("add unique (d), b int", 14, ","),
            ("add constraint k2 unique (d), b int", 28, ","),
            ("rename to t9, add b int", 0, "rename"),
            ("rename as t9", 0, "rename"),
            ("add (b int, c int", 17, "<EOF>"),
            ("add (b int;", 10, "<EOF>"),
        ] {
            assert_eq!(unexpected(action), (place, found.to_string()), "{action}");
        }
        // Also with the schema left out.
        for sql in [
            "alter table db..t rename to u, add c int",
            "alter table db..t add b int, drop c",
        ] {
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
        let both = compile("alter table db..t add b int, c int");
        assert!(matches!(both, Ok(Compiled::AlterTable { changes, .. }) if changes.len() == 2));
        // These the parser refuses, which has no places like Snowflake's.
        for action in [
            "add b int, add c int",
            "add b int, c int, add e int",
            "add b int, add unique (b)",
            "add column (b int, c int)",
            "drop column (a, d)",
            "drop column a, add e int",
        ] {
            let error = compile(&format!("alter table t {action}")).unwrap_err();
            assert_eq!(error.code, "001003", "{action}");
        }
    }
}
