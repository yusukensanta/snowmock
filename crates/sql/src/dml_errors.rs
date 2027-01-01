//! The errors Snowflake has for `INSERT`, `UPDATE`, `DELETE` and `MERGE`
//! statements that this crate's parser reads or refuses in another way.
//!
//! The parsed statement tells that something is wrong, and the statement's
//! tokens tell where. They are read again only then. All of it is recorded
//! from Snowflake (`crates/service/tests/recorded/`).

use crate::literals::Tokenizer;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{Expr, Function, Ident, OrderBySort, WindowType};
use sqlparser::tokenizer::{Location, Token, TokenWithSpan};

use crate::lexical;
use crate::names::canon;

/// A statement's tokens, without spaces and comments.
pub(crate) struct Tokens(Vec<TokenWithSpan>);

/// `line {} at position {}` of a place in the statement.
fn place(at: Location) -> String {
    format!(
        "line {} at position {}",
        at.line,
        at.column.saturating_sub(1)
    )
}

impl Tokens {
    pub(crate) fn of(sql: &str) -> Self {
        let sql = lexical::blank_paths(sql);
        Self(
            Tokenizer::new(&sql)
                .tokenize_with_location()
                .unwrap_or_default()
                .into_iter()
                .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
                .collect(),
        )
    }

    /// Whether the token at `at` is the unquoted word `word`.
    pub(crate) fn is(&self, at: usize, word: &str) -> bool {
        matches!(self.0.get(at).map(|t| &t.token),
            Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    }

    /// Whether the tokens from `at` on are these words.
    fn are(&self, at: usize, words: &[&str]) -> bool {
        words.iter().enumerate().all(|(n, w)| self.is(at + n, w))
    }

    fn is_token(&self, at: usize, token: &Token) -> bool {
        self.0.get(at).is_some_and(|t| t.token == *token)
    }

    /// Where the first `word` is.
    pub(crate) fn find(&self, word: &str) -> Option<usize> {
        (0..self.0.len()).find(|&n| self.is(n, word))
    }

    /// The `IGNORE NULLS` or `RESPECT NULLS` inside the parentheses of a `LAG`,
    /// `LEAD` or `NTH_VALUE`, and the parenthesis that closes them: a syntax
    /// error on Snowflake, which takes the clause inside them in `FIRST_VALUE`
    /// and `LAST_VALUE` only (recorded 2026-12-26).
    fn inner_null_treatment(&self) -> Option<[usize; 2]> {
        (0..self.0.len()).find_map(|call| {
            let named = ["LAG", "LEAD", "NTH_VALUE"]
                .iter()
                .any(|name| self.is(call, name));
            if !named || !self.is_token(call + 1, &Token::LParen) {
                return None;
            }
            let (mut depth, mut clause) = (0_usize, None);
            for at in call + 1..self.0.len() {
                match self.0[at].token {
                    Token::LParen => depth += 1,
                    Token::RParen => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return clause.map(|clause| [clause, at]);
                        }
                    }
                    _ if depth == 1
                        && (self.is(at, "IGNORE") || self.is(at, "RESPECT"))
                        && self.is(at + 1, "NULLS") =>
                    {
                        clause = Some(at);
                    }
                    _ => {}
                }
            }
            None
        })
    }

    /// `syntax error …` at the token `at`, or at the end.
    fn unexpected_at(&self, at: usize) -> String {
        let (start, found) = match self.0.get(at) {
            Some(t) if t.token != Token::SemiColon => (t.span.start, t.token.to_string()),
            _ => (
                self.0
                    .iter()
                    .rfind(|t| t.token != Token::SemiColon)
                    .map_or(Location::new(1, 1), |t| t.span.end),
                "<EOF>".to_string(),
            ),
        };
        format!("syntax error {} unexpected '{found}'.", place(start))
    }

    /// `001003` for the tokens at `places`.
    pub(crate) fn unexpected(&self, places: &[usize]) -> SfError {
        let lines: Vec<String> = places.iter().map(|&at| self.unexpected_at(at)).collect();
        SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\n{}", lines.join("\n")),
        )
    }

    /// Fails a statement that has [`Tokens::inner_null_treatment`].
    pub(crate) fn check_null_treatment(sql: &str) -> SfResult<()> {
        if !crate::lexical::mentions(sql, "nulls") {
            return Ok(());
        }
        let tokens = Self::of(sql);
        match tokens.inner_null_treatment() {
            Some(places) => Err(tokens.unexpected(&places)),
            None => Ok(()),
        }
    }

    /// Where the `back`th token from the end is, past any `;` there.
    pub(crate) fn back_from_end(&self, back: usize) -> usize {
        let last = self.0.iter().rposition(|t| t.token != Token::SemiColon);
        last.map_or(0, |at| (at + 1).saturating_sub(back))
    }

    /// `001003` for a clause that Snowflake doesn't have, at the first of the
    /// `words` it can begin with. `OR` and `REPLACE` come right after `INSERT`,
    /// `ON` before what it is about, and the others are looked for from the end,
    /// past a column of their name.
    pub(crate) fn clause(&self, words: &[&str]) -> SfError {
        let at = words.iter().find_map(|word| match *word {
            "OR" | "REPLACE" => self.find(word),
            "ON" => (0..self.end()).find(|&n| {
                self.is(n, "ON") && (self.is(n + 1, "CONFLICT") || self.is(n + 1, "DUPLICATE"))
            }),
            _ => self.rfind_outside(word),
        });
        self.unexpected(&[at.unwrap_or(self.end())])
    }

    /// `001003` for an `INSERT` without `INTO`, or with `TABLE` after it.
    pub(crate) fn insert_target(&self) -> SfError {
        let at = 1 + usize::from(self.is(1, "OVERWRITE"));
        if !self.is(at, "INTO") {
            return self.unexpected(&[at]);
        }
        let mut places = vec![at + 1];
        places.extend(self.find("VALUES"));
        self.unexpected(&places)
    }

    /// `001003` for an `INSERT … BY NAME`.
    pub(crate) fn insert_by_name(&self) -> SfError {
        let at = (0..self.end()).find(|&n| self.are(n, &["BY", "NAME"]));
        self.unexpected(&[at.unwrap_or(self.end())])
    }

    /// Snowflake's error for an `INSERT ALL` or `INSERT FIRST` whose first
    /// clause is none that it can begin with (all recorded 2026-12-26).
    pub(crate) fn multi_table_insert(&self) -> Option<SfError> {
        let kind = 1 + usize::from(self.is(1, "OVERWRITE"));
        if !self.is(0, "INSERT") || !(self.is(kind, "ALL") || self.is(kind, "FIRST")) {
            return None;
        }
        let at = kind + 1;
        let (code, place_of, text) = if self.is(at, "ELSE") {
            (
                "001036",
                at,
                "Invalid multi-table insert: must provide insert case prior to ELSE.",
            )
        } else if self.is(at, "INTO") && self.condition_after(at) {
            (
                "001033",
                at,
                "Conditional multi-table insert must begin with a condition.",
            )
        } else {
            return None;
        };
        let start = self.0.get(place_of)?.span.start;
        Some(SfError::new(
            code,
            "42601",
            format!("SQL compilation error: error {}\n{text}", place(start)),
        ))
    }

    /// Whether a `WHEN` of a multi-table `INSERT` comes after the clauses
    /// that begin at `from`: one outside brackets and `CASE`, before the query.
    fn condition_after(&self, from: usize) -> bool {
        let mut depth = 0usize;
        for n in from..self.0.len() {
            if self.is_token(n, &Token::LParen) {
                depth += 1;
            } else if self.is_token(n, &Token::RParen) {
                depth = depth.saturating_sub(1);
            } else if depth == 0 {
                if self.is(n, "SELECT") || self.is(n, "WITH") || self.is(n, "CASE") {
                    return false;
                }
                if self.is(n, "WHEN") {
                    return true;
                }
            }
        }
        false
    }

    /// The last `word` outside brackets.
    fn rfind_outside(&self, word: &str) -> Option<usize> {
        let mut depth = 0usize;
        (0..self.0.len()).rev().find(|&n| {
            if self.is_token(n, &Token::RParen) {
                depth += 1;
            } else if self.is_token(n, &Token::LParen) {
                depth = depth.saturating_sub(1);
            }
            depth == 0 && self.is(n, word)
        })
    }

    /// `001003` for `ORDER BY` or `LIMIT` in an `UPDATE` or a `DELETE`.
    pub(crate) fn order_or_limit(&self) -> SfError {
        let at = self.rfind_outside("ORDER").or_else(|| {
            // Right after a DELETE's table, the word is read as its alias.
            let alias = self.is(0, "DELETE") && self.rfind_outside("WHERE").is_none();
            self.rfind_outside("LIMIT").map(|n| n + usize::from(alias))
        });
        self.unexpected(&[at.unwrap_or(self.end())])
    }

    /// `001003` for a clause after the rows of an `INSERT … VALUES`.
    pub(crate) fn after_values(&self) -> SfError {
        let words = ["ORDER", "LIMIT", "OFFSET", "FETCH"];
        let at = words
            .iter()
            .filter_map(|word| self.rfind_outside(word))
            .min();
        self.unexpected(&[at.unwrap_or(self.end())])
    }

    /// `001003` at the first comma.
    pub(crate) fn comma(&self) -> SfError {
        let at = (0..self.end()).find(|&n| self.is_comma(n));
        self.unexpected(&[at.unwrap_or(self.end())])
    }

    /// `001003` at the token that starts at `at`.
    pub(crate) fn unexpected_from(&self, at: Location) -> SfError {
        let at = self.0.iter().position(|t| t.span.start == at);
        self.unexpected(&[at.unwrap_or(self.end())])
    }

    /// `001003` at the token at `at` and at the one behind it.
    pub(crate) fn unexpected_pair_from(&self, at: Location) -> SfError {
        let at = self.0.iter().position(|t| t.span.start == at);
        let at = at.unwrap_or(self.end());
        self.unexpected(&[at, at + 1])
    }

    /// Whether the source of a `MERGE` is a join.
    pub(crate) fn merges_a_join(&self) -> bool {
        let end = self.find("WHEN").unwrap_or(self.end());
        self.is(0, "MERGE")
            && self
                .find("USING")
                .is_some_and(|using| (using..end).any(|n| self.is(n, "JOIN")))
    }

    /// The end of the statement as a place for [`unexpected`](Self::unexpected).
    pub(crate) fn end(&self) -> usize {
        self.0.len()
    }

    /// The bracket that closes the one at `open`.
    fn closing(&self, open: usize) -> usize {
        let mut depth = 0usize;
        for n in open..self.0.len() {
            if self.is_token(n, &Token::LParen) {
                depth += 1;
            } else if self.is_token(n, &Token::RParen) {
                depth -= 1;
                if depth == 0 {
                    return n;
                }
            }
        }
        self.end()
    }

    /// `001003` for `SET (a, b) = …`: Snowflake has no such assignment.
    pub(crate) fn assigned_tuple(&self) -> SfError {
        let mut n = self.find("SET").unwrap_or(self.end());
        while n < self.end() {
            if self.is_token(n + 1, &Token::LParen) && (self.is(n, "SET") || self.is_comma(n)) {
                let close = self.closing(n + 1);
                if self.is_token(close + 1, &Token::Eq) {
                    return self.unexpected(&[n + 1, close]);
                }
            }
            n = if self.is_token(n, &Token::LParen) {
                self.closing(n) + 1
            } else {
                n + 1
            };
        }
        self.unexpected(&[self.end()])
    }

    fn is_comma(&self, at: usize) -> bool {
        self.is_token(at, &Token::Comma)
    }

    /// `002045` for the `WHEN` clause whose `WHEN` starts at `when`.
    pub(crate) fn unreachable(&self, when: Location) -> SfError {
        let at = self
            .0
            .iter()
            .position(|t| t.span.start == when)
            .and_then(|n| self.0.get(n + 1))
            .map_or(when, |t| t.span.start);
        compilation("002045", at, "Unreachable merge case.")
    }

    /// The error for a `WHEN` clause of a `MERGE` with an action that doesn't
    /// fit it, if there is one.
    pub(crate) fn wrong_action(&self) -> Option<SfError> {
        for when in 0..self.0.len() {
            let not = self.are(when, &["WHEN", "NOT", "MATCHED"]);
            if !not && !self.are(when, &["WHEN", "MATCHED"]) {
                continue;
            }
            // The clause's THEN, not that of a CASE in its condition.
            let mut n = when + 2;
            let mut cases = 0usize;
            while n < self.end() && !(cases == 0 && self.is(n, "THEN")) {
                if self.is(n, "CASE") {
                    cases += 1;
                } else if self.is(n, "END") {
                    cases = cases.saturating_sub(1);
                }
                n += 1;
            }
            let Some(action) = self.0.get(n + 1) else {
                continue;
            };
            let at = action.span.start;
            if not && (self.is(n + 1, "UPDATE") || self.is(n + 1, "DELETE")) {
                return Some(compilation(
                    "002048",
                    at,
                    "NOT MATCHED clause in MERGE statement must be followed by INSERT clause.",
                ));
            }
            if !not && self.is(n + 1, "INSERT") {
                return Some(compilation(
                    "002047",
                    at,
                    "MATCHED clause in MERGE statement must be followed by UPDATE or DELETE clause.",
                ));
            }
        }
        None
    }

    /// `sql`, which these are the tokens of, with other text for each
    /// `UPDATE ALL BY NAME` and `INSERT ALL BY NAME`. `None` without one.
    pub(crate) fn without_by_name(&self, sql: &str, update: &str, insert: &str) -> Option<String> {
        let mut out = String::new();
        let mut copied = 0;
        for n in 0..self.0.len() {
            let with = if self.are(n, &["UPDATE", "ALL", "BY", "NAME"]) {
                update
            } else if self.are(n, &["INSERT", "ALL", "BY", "NAME"]) {
                insert
            } else {
                continue;
            };
            let start = offset(sql, self.0[n].span.start)?;
            out.push_str(sql.get(copied..start)?);
            out.push_str(with);
            copied = offset(sql, self.0[n + 3].span.end)?;
        }
        if copied == 0 {
            return None;
        }
        out.push_str(sql.get(copied..)?);
        Some(out)
    }
}

/// The byte of `sql` at `at`.
fn offset(sql: &str, at: Location) -> Option<usize> {
    let line = usize::try_from(at.line).ok()?.checked_sub(1)?;
    let column = usize::try_from(at.column).ok()?.checked_sub(1)?;
    let start: usize = sql.split_inclusive('\n').take(line).map(str::len).sum();
    let rest = sql.get(start..)?;
    Some(
        start
            + rest
                .char_indices()
                .nth(column)
                .map_or(rest.len(), |(n, _)| n),
    )
}

fn compilation(code: &str, at: Location, message: &str) -> SfError {
    SfError::new(
        code,
        "42601",
        format!("SQL compilation error: error {}\n{message}", place(at)),
    )
}

/// `000989`: a join as the source of a `MERGE`, with or without brackets.
pub(crate) fn merged_join() -> SfError {
    SfError::new(
        "000989",
        "42601",
        "SQL compilation error:\n[TOK_JOIN] is not a valid FROM item",
    )
}

/// `090026`: a window function anywhere in an `UPDATE`.
pub(crate) fn window_in_update() -> SfError {
    SfError::new(
        "090026",
        "0A000",
        "Analytic function not allowed as target of UPDATE.",
    )
}

/// `002063`: a window function in a condition. Snowflake shows it with its
/// columns qualified, which is known here only for the columns of `table`,
/// if the statement reads no other.
pub(crate) fn window_in_condition(function: &Function, table: Option<&Ident>) -> SfError {
    let mut shown = function.clone();
    if let Some(WindowType::WindowSpec(spec)) = &mut shown.over {
        for by in &mut spec.order_by {
            let sort = by.options.sort.get_or_insert(OrderBySort::Asc);
            let first = *sort == OrderBySort::Desc;
            by.options.nulls_first.get_or_insert(first);
        }
    }
    let _ = crate::walk::visit_expressions_mut(&mut shown, |e| {
        let upper = |i: &Ident| Ident::new(canon(i));
        match e {
            Expr::Identifier(column) => {
                *e = match table {
                    Some(table) => Expr::CompoundIdentifier(vec![upper(table), upper(column)]),
                    None => Expr::Identifier(upper(column)),
                };
            }
            Expr::CompoundIdentifier(parts) => *parts = parts.iter().map(upper).collect(),
            _ => {}
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
    for part in &mut shown.name.0 {
        if let sqlparser::ast::ObjectNamePart::Identifier(name) = part {
            name.value = name.value.to_ascii_uppercase();
        }
    }
    let shown = crate::nth_from::unmarked(&shown.to_string());
    SfError::new(
        "002063",
        "42601",
        format!(
            "SQL compilation error:\nWindow function [{shown}] appears outside of SELECT, QUALIFY, and ORDER BY clauses."
        ),
    )
}

/// `002027` for two tables or subqueries with one name.
pub(crate) fn distinct_aliases(names: &[Ident]) -> SfResult<()> {
    let names: Vec<String> = names.iter().map(canon).collect();
    match (1..names.len()).find(|&n| names[..n].contains(&names[n])) {
        None => Ok(()),
        Some(n) => Err(SfError::new(
            "002027",
            "42601",
            format!("SQL compilation error:\nduplicate alias '{}'", names[n]),
        )),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::compile;

    /// Recorded on Snowflake 2026-12-26.
    #[test]
    fn a_null_treatment_inside_lag_lead_or_nth_value_is_a_syntax_error() {
        for (sql, word, at, end) in [
            (
                "SELECT LAG(x IGNORE NULLS) OVER (ORDER BY x) FROM t",
                "IGNORE",
                "line 1 at position 13",
                "line 1 at position 25",
            ),
            (
                "SELECT LEAD(x, 1, 0 RESPECT NULLS) OVER (ORDER BY x) FROM t",
                "RESPECT",
                "line 1 at position 20",
                "line 1 at position 33",
            ),
            (
                "SELECT NTH_VALUE(x IGNORE NULLS, 1) OVER (ORDER BY x) FROM t",
                "IGNORE",
                "line 1 at position 19",
                "line 1 at position 34",
            ),
            (
                "SELECT LEAD(x, 1 IGNORE NULLS) OVER (ORDER BY x) FROM t",
                "IGNORE",
                "line 1 at position 17",
                "line 1 at position 29",
            ),
            // The query of an unload, whose places count from the `COPY`
            // (recorded, #790).
            (
                "COPY INTO @s/a FROM (SELECT LAG(x IGNORE NULLS) OVER (ORDER BY x) FROM t)",
                "IGNORE",
                "line 1 at position 34",
                "line 1 at position 46",
            ),
            // What would start a comment or a string elsewhere is part of a
            // stage's path (recorded, #952).
            (
                "COPY INTO @s//a FROM (SELECT LAG(x IGNORE NULLS) OVER (ORDER BY x) FROM t)",
                "IGNORE",
                "line 1 at position 35",
                "line 1 at position 47",
            ),
            (
                "COPY INTO @s/é/*'-- FROM (SELECT LAG(x IGNORE NULLS) OVER (ORDER BY x) FROM t)",
                "IGNORE",
                "line 1 at position 39",
                "line 1 at position 51",
            ),
            // A slash in a quoted name doesn't start the path.
            (
                "COPY INTO @\"a/b\" FROM (SELECT LAG(x IGNORE NULLS) OVER (ORDER BY x) FROM t)",
                "IGNORE",
                "line 1 at position 36",
                "line 1 at position 48",
            ),
            (
                "SELECT LAG($1 IGNORE NULLS) OVER (ORDER BY $1) FROM @s/a//b",
                "IGNORE",
                "line 1 at position 14",
                "line 1 at position 26",
            ),
            (
                "SELECT\n  lag(x   ignore nulls) OVER (ORDER BY x)\nFROM t",
                "ignore",
                "line 2 at position 10",
                "line 2 at position 22",
            ),
        ] {
            let error = compile(sql).unwrap_err();
            assert_eq!(error.code, "001003", "{sql}");
            let message = format!(
                "SQL compilation error:\nsyntax error {at} unexpected '{word}'.\nsyntax error {end} unexpected ')'."
            );
            assert_eq!(error.message, message, "{sql}");
        }
        for sql in [
            "select first_value(x ignore nulls) over (order by x) from t",
            "select lag(last_value(x ignore nulls) over (order by x)) over (order by x) from t",
            "select lag(x) ignore nulls over (order by x), nth_value(x, 1) respect nulls over (order by x) from t",
            "select 'lag(x ignore nulls)' from t",
        ] {
            assert!(compile(sql).is_ok(), "{sql}");
        }
    }
}
