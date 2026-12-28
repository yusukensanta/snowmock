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
fn interval(offset: &Expr) -> Option<(&str, String)> {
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
/// `None` for what isn't read here.
fn length(written: &str, unit: &str) -> Option<f64> {
    written.split(',').try_fold(0.0, |sum, part| {
        let part = part.trim();
        let at = part
            .find(|c: char| c.is_ascii_alphabetic())
            .unwrap_or(part.len());
        let number: f64 = part[..at].trim().parse().ok()?;
        let name = match part[at..].trim() {
            "" => unit,
            name => name,
        };
        let name = name.to_ascii_lowercase();
        let seconds = match name.as_str() {
            "ms" => 1e-3,
            "us" => 1e-6,
            "ns" => 1e-9,
            n if n.starts_with('y') => 31_536_000.0,
            n if n.starts_with("mon") || n == "mm" => 2_592_000.0,
            n if n.starts_with('q') => 7_776_000.0,
            n if n.starts_with('w') => 604_800.0,
            n if n.starts_with('d') => 86_400.0,
            n if n.starts_with('h') => 3_600.0,
            n if n.starts_with("mil") => 1e-3,
            n if n.starts_with("mic") => 1e-6,
            n if n.starts_with('m') => 60.0,
            n if n.starts_with('n') => 1e-9,
            "" => 1.0,
            n if n.starts_with('s') => 1.0,
            _ => return None,
        };
        Some(sum + number * seconds)
    })
}
