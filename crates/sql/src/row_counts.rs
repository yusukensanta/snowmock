//! The bound of a row count of `LIMIT`, `OFFSET`, `FETCH` and `TOP`: Snowflake
//! refuses one above 2^62 - 1 (recorded 2026-12-30), with `002010` for a
//! number of rows and `002011` for an offset.
//!
//! A count written in the statement is refused when the statement is compiled
//! ([`check`]), a bound one when it takes the place of its placeholder
//! ([`Placed`]), where the error names the placeholder.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{Expr, LimitClause, Query, SetExpr, TopQuantity, Value, Visitor};
use sqlparser::tokenizer::Location;

use crate::walk::Visit;

/// The largest row count that Snowflake takes.
const MOST: u128 = (1 << 62) - 1;

/// The clause that a count stands in.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Clause {
    /// `LIMIT`, `FETCH` or `TOP`.
    Limit,
    Offset,
}

impl Clause {
    fn refusal(self, shown: &str) -> SfError {
        let (code, state, name) = match self {
            Self::Limit => ("002010", "2201W", "limit"),
            Self::Offset => ("002011", "2201X", "result offset"),
        };
        SfError::new(
            code,
            state,
            format!("SQL compilation error:\nInvalid row count '{shown}' in {name} clause"),
        )
    }
}

/// Refuses the variable `written` of a block for a row count, the rows of an
/// offset if `offset`, when the number it holds is too large. Snowflake names
/// it `:n` in the error.
///
/// # Errors
/// `002010` or `002011`.
pub fn check_row_count_variable(offset: bool, written: &str, value: i128) -> SfResult<()> {
    if u128::try_from(value).is_ok_and(|value| value > MOST) {
        let clause = if offset {
            Clause::Offset
        } else {
            Clause::Limit
        };
        return Err(clause.refusal(&format!(":{}", written.to_lowercase())));
    }
    Ok(())
}

/// The number that `text` writes, as an error shows it, if it is above [`MOST`].
/// `None` also for text that is no number without a sign.
fn over(text: &str) -> Option<String> {
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent.parse::<i32>().ok()?)),
        None => (text, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digit = |c: char| c.is_ascii_digit();
    if !whole.chars().all(digit) || !fraction.chars().all(digit) {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    // Where the point is among the significant digits.
    let zeros = digits.len() - significant.len();
    let length = |n: usize| i64::try_from(n).unwrap_or(i64::MAX / 2);
    let point = length(whole.len()) - length(zeros) + i64::from(exponent.unwrap_or(0));
    // `MOST` has 19 digits before the point.
    if significant.is_empty() || point < 19 {
        return None;
    }
    // A number that would take long to write out is shown as written.
    let Ok(point @ ..=1000) = usize::try_from(point) else {
        return Some(text.to_string());
    };
    let (mut before, after) = if point < significant.len() {
        let (before, after) = significant.split_at(point);
        (before.to_string(), after)
    } else {
        (format!("{significant:0<point$}"), "")
    };
    let above = before.parse::<u128>().map_or(true, |number| {
        number > MOST || (number == MOST && after.bytes().any(|digit| digit != b'0'))
    });
    if !after.is_empty() {
        before = format!("{before}.{after}");
    }
    above.then_some(before)
}

/// The text of the number or string that `count` is, also below a cast.
fn text(count: &Expr) -> Option<&str> {
    match count {
        Expr::Cast { expr, .. } => text(expr),
        Expr::Value(v) => match &v.value {
            Value::Number(digits, _) => Some(digits),
            Value::SingleQuotedString(text) => Some(text),
            Value::DollarQuotedString(text) => Some(&text.value),
            _ => None,
        },
        _ => None,
    }
}

/// The counts of `query` itself, the numbers of rows before the offset. Those of
/// its subqueries and of the queries of its set operations are not among them.
fn counts(query: &Query) -> Vec<(Clause, &Expr)> {
    let mut found = Vec::new();
    let mut offset = None;
    match &query.limit_clause {
        Some(LimitClause::LimitOffset {
            limit,
            offset: after,
            ..
        }) => {
            found.extend(limit.iter().map(|count| (Clause::Limit, count)));
            offset = after.as_ref().map(|after| &after.value);
        }
        Some(LimitClause::OffsetCommaLimit { offset: at, limit }) => {
            found.push((Clause::Limit, limit));
            offset = Some(at);
        }
        None => {}
    }
    let fetched = query.fetch.as_ref().and_then(|f| f.quantity.as_ref());
    found.extend(fetched.map(|count| (Clause::Limit, count)));
    found.extend(offset.map(|count| (Clause::Offset, count)));
    found
}

/// Refuses a count of `query`, or a `TOP` of its `SELECT`s, that is too large.
pub(crate) fn check(query: &Query) -> SfResult<()> {
    fn tops(body: &SetExpr) -> SfResult<()> {
        match body {
            SetExpr::SetOperation { left, right, .. } => {
                tops(left)?;
                tops(right)
            }
            SetExpr::Select(select) => {
                let quantity = select.top.as_ref().and_then(|top| top.quantity.as_ref());
                match quantity {
                    Some(TopQuantity::Constant(n)) if u128::from(*n) > MOST => {
                        Err(Clause::Limit.refusal(&n.to_string()))
                    }
                    _ => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }
    tops(&query.body)?;
    for (clause, count) in counts(query) {
        if let Some(shown) = text(count).and_then(over) {
            return Err(clause.refusal(&shown));
        }
    }
    Ok(())
}

/// The placeholders of a statement that stand for a row count, by their place.
#[derive(Debug, Default)]
pub(crate) struct Placed(BTreeMap<(u64, u64), Clause>);

impl Placed {
    /// Adds those of the queries in `tree`.
    pub(crate) fn find(&mut self, tree: &impl Visit) {
        let _ = tree.visit(self);
    }

    fn add(&mut self, query: &Query) {
        for (clause, count) in counts(query) {
            if let Expr::Value(v) = count
                && matches!(v.value, Value::Placeholder(_))
            {
                self.0.insert(key(v.span.start), clause);
            }
        }
    }

    /// Refuses `value` for the placeholder `written` at `at`, if it is a row
    /// count there and too large.
    pub(crate) fn check(&self, at: Location, written: &str, value: &Expr) -> SfResult<()> {
        let Some(clause) = self.0.get(&key(at)) else {
            return Ok(());
        };
        if text(value).and_then(over).is_none() {
            return Ok(());
        }
        // A session variable is named in upper case.
        Err(clause.refusal(&written.to_uppercase()))
    }
}

impl Visitor for Placed {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.add(query);
        ControlFlow::Continue(())
    }
}

fn key(at: Location) -> (u64, u64) {
    (at.line, at.column)
}

#[cfg(test)]
mod tests {
    use super::over;

    #[test]
    fn a_count_above_the_bound_is_shown_as_snowflake_shows_it() {
        for taken in [
            "0",
            "4611686018427387903",
            "4611686018427387903.0",
            "4611686018427387902.5",
            "004611686018427387903",
            "0.5e1",
            "1e-30",
            "abc",
            "-9223372036854775807",
            "",
        ] {
            assert_eq!(over(taken), None, "{taken}");
        }
        for (written, shown) in [
            ("4611686018427387904", "4611686018427387904"),
            ("004611686018427387904", "4611686018427387904"),
            ("4611686018427387903.9", "4611686018427387903.9"),
            ("5e18", "5000000000000000000"),
            ("0.5e19", "5000000000000000000"),
            (
                "99999999999999999999999999999999999999999",
                "99999999999999999999999999999999999999999",
            ),
            ("1e2000000000", "1e2000000000"),
        ] {
            assert_eq!(over(written).as_deref(), Some(shown), "{written}");
        }
    }
}
