//! A `RANGE` window's offset can't be below zero. Snowflake says so when it
//! compiles the statement (`010055`, recorded 2026-12-28); the engine would
//! subtract past the start of its rows and panic (#1283).

use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Spanned, Value, Visitor, WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

use crate::walk::Visit;

/// Fails for an interval offset below zero in a `RANGE` frame of `statement`,
/// whose text is `sql`.
///
/// # Errors
/// `010055`.
pub(crate) fn check(statement: &impl Visit, sql: &str) -> SfResult<()> {
    match statement.visit(&mut Check { sql }) {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(()),
    }
}

struct Check<'a> {
    sql: &'a str,
}

impl Visitor for Check<'_> {
    type Break = SfError;

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        match expr {
            Expr::Function(function) => match &function.over {
                Some(WindowType::WindowSpec(spec)) => self.frame(spec),
                _ => ControlFlow::Continue(()),
            },
            _ => ControlFlow::Continue(()),
        }
    }
}

impl Check<'_> {
    fn frame(&self, spec: &WindowSpec) -> ControlFlow<SfError> {
        let Some(frame) = &spec.window_frame else {
            return ControlFlow::Continue(());
        };
        if frame.units != WindowFrameUnits::Range {
            return ControlFlow::Continue(());
        }
        for bound in std::iter::once(&frame.start_bound).chain(&frame.end_bound) {
            let (offset, side) = match bound {
                WindowFrameBound::Preceding(Some(offset)) => (offset, "PRECEDING"),
                WindowFrameBound::Following(Some(offset)) => (offset, "FOLLOWING"),
                _ => continue,
            };
            let Some((written, unit)) = interval(offset) else {
                continue;
            };
            if length(written, &unit).is_none_or(|length| length >= 0.0) {
                continue;
            }
            let (line, position) = self
                .first_bound(offset.span().start)
                .map_or((1, 0), |at| (at.line, at.column.saturating_sub(1)));
            return ControlFlow::Break(SfError::new(
                "010055",
                "42601",
                format!(
                    "SQL compilation error: error line {line} at position {position}\n\
                     Invalid interval frame: 'INTERVAL '{written}' {side}' has an invalid \
                     interval frame range."
                ),
            ));
        }
        ControlFlow::Continue(())
    }

    /// Where the first bound of the frame begins that has the offset at `offset`.
    fn first_bound(&self, offset: Location) -> Option<Location> {
        let tokens = Tokenizer::new(&SnowflakeDialect {}, self.sql)
            .tokenize_with_location()
            .ok()?;
        let mut first = None;
        let mut opens = false;
        for token in &tokens {
            if matches!(token.token, Token::Whitespace(_)) {
                continue;
            }
            let start = token.span.start;
            if (start.line, start.column) >= (offset.line, offset.column) {
                break;
            }
            let word = match &token.token {
                Token::Word(word) => word.value.to_ascii_uppercase(),
                _ => String::new(),
            };
            if opens && word != "BETWEEN" {
                first = Some(start);
            }
            opens = word == "RANGE" || word == "BETWEEN";
        }
        first
    }
}

/// The text of an `INTERVAL` as written and the unit behind it, if there is one.
fn interval(mut offset: &Expr) -> Option<(&str, String)> {
    while let Expr::Nested(inside) = offset {
        offset = inside;
    }
    let Expr::Interval(interval) = offset else {
        return None;
    };
    let Expr::Value(value) = interval.value.as_ref() else {
        return None;
    };
    let Value::SingleQuotedString(written) = &value.value else {
        return None;
    };
    let unit = interval
        .leading_field
        .as_ref()
        .map_or_else(String::new, ToString::to_string);
    Some((written, unit))
}

/// How long an interval is in seconds, a month as 30 days: enough for its sign.
/// `None` for what isn't read here, which the engine's plan is checked for: only
/// a number and a unit to each comma, in the units of this list.
fn length(written: &str, unit: &str) -> Option<f64> {
    written.split(',').try_fold(0.0, |sum, part| {
        let mut words = part.split_whitespace();
        let number: f64 = words.next()?.parse().ok()?;
        let name = words.next().unwrap_or(unit).to_ascii_lowercase();
        if words.next().is_some() {
            return None;
        }
        let seconds = match name.trim_end_matches('s') {
            "year" => 31_536_000.0,
            "quarter" => 7_776_000.0,
            "month" => 2_592_000.0,
            "week" => 604_800.0,
            "day" => 86_400.0,
            "hour" => 3_600.0,
            "minute" => 60.0,
            "second" | "" => 1.0,
            "millisecond" => 1e-3,
            "microsecond" => 1e-6,
            "nanosecond" => 1e-9,
            _ => return None,
        };
        Some(sum + number * seconds)
    })
}

/// `written`, the text of a frame's `INTERVAL`, as the engine reads it: it
/// takes no commas and no quarters. `None` to leave the text as it is.
///
/// Snowflake applies the parts in the order in which they are written (recorded
/// 2026-12-30), the engine months, then days, then the time. So a text with
/// commas is rewritten only if at most its first part is years, quarters or
/// months, where both give one answer, and has no part below a day: the engine
/// drops those for a `DATE`.
pub(crate) fn engine_text(written: &str) -> Option<String> {
    let mut changed = written.contains(',');
    let mut parts = Vec::new();
    for (i, part) in written.split(',').enumerate() {
        let mut words = part.split_whitespace();
        let (number, unit) = (words.next()?, words.next()?);
        if words.next().is_some() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut number: u32 = number.parse().ok()?;
        let lower = unit.to_ascii_lowercase();
        let unit = match lower.strip_suffix('s').unwrap_or(&lower) {
            "year" if i == 0 => "year",
            "month" if i == 0 => "month",
            "quarter" if i == 0 => {
                number = number.checked_mul(3)?;
                changed = true;
                "month"
            }
            word @ ("week" | "day") => word,
            _ => return None,
        };
        parts.push(format!("{number} {unit}"));
    }
    changed.then(|| parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::engine_text;

    #[test]
    fn commas_and_quarters_are_written_for_the_engine() {
        for (written, engine) in [
            ("1 month, 1 day", Some("1 month 1 day")),
            ("2 Quarters", Some("6 month")),
            ("1 quarter, 1 week, 2 days", Some("3 month 1 week 2 day")),
            // As they are.
            ("1 day", None),
            ("1 month 1 day", None),
            // The order would be lost.
            ("1 day, 1 month", None),
            ("1 year, 1 month", None),
            // Not read.
            ("1 day, 12 hours", None),
            ("1, 2", None),
            ("-1 quarter", None),
            ("1.5 quarter", None),
            ("2000000000 quarter", None),
        ] {
            assert_eq!(engine_text(written).as_deref(), engine, "{written}");
        }
    }
}
