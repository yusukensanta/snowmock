//! Regular expressions: `REGEXP_LIKE` (also `RLIKE` and the operators `RLIKE`
//! and `REGEXP`, which `snowmock-sql` turns into calls), `REGEXP_REPLACE`,
//! `REGEXP_COUNT` and `REGEXP_INSTR`.
//!
//! What Snowflake does (recorded, #384; [`crate::regexp_syntax`] has the rules
//! for patterns):
//!
//! - `REGEXP_LIKE` is true only if the pattern matches the whole text.
//! - `REGEXP_REPLACE(text, pattern[, replacement[, position[, occurrence[,
//!   parameters]]]])` replaces every match, or the one that `occurrence` names. In
//!   the replacement `\1` to `\9` are groups, `\0` is the match and `\\` a
//!   backslash; a dollar sign means nothing. An empty pattern matches nothing,
//!   also in `REGEXP_COUNT` and `REGEXP_INSTR`.
//! - `REGEXP_INSTR(text, pattern[, position[, occurrence[, option[, parameters[,
//!   group]]]]])` gives where the match starts, or with option 1 the place after it.
//! - Of the parameters `c` and `i` the later one counts; `m`, `s` and `e` are the
//!   others. Another letter fails with `100050` and a pattern that isn't valid with
//!   `100048`. A replacement that isn't valid, such as one with a group that the
//!   pattern lacks, fails with `100077` once there is a match to replace.
//!
//! The engine has functions of these names with other rules: they take any
//! parameters that the `regex` crate knows and read its replacement syntax.
//!
//! A row with a NULL argument is NULL, whatever the pattern. The patterns can come
//! from a column, so a call can fail on some rows only; [`tried`] is for
//! [`crate::guard`], as in [`crate::domains`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use arrow::array::{ArrayRef, BooleanArray, Int64Array, StringBuilder};
use arrow::datatypes::DataType;
use datafusion::common::{exec_err, plan_err};
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use regex::{Regex, RegexBuilder};
use snowmock_core::SfError;

use crate::args::{self, Integers, Texts, text_type};
use crate::int_args::sf;
use crate::regexp_syntax;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Like,
    Replace,
    Count,
    Instr,
}

/// Each function, its name and that of its [`tried`] form.
const NAMES: [(Kind, &str, &str); 4] = [
    (Kind::Like, "regexp_like", "snowmock_try_regexp_like"),
    (
        Kind::Replace,
        "regexp_replace",
        "snowmock_try_regexp_replace",
    ),
    (Kind::Count, "regexp_count", "snowmock_try_regexp_count"),
    (Kind::Instr, "regexp_instr", "snowmock_try_regexp_instr"),
];

/// The functions, to register in place of the engine's.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    NAMES
        .into_iter()
        .map(|(kind, ..)| ScalarUDF::from(Matcher::new(kind, false)))
}

/// Whether `name` is one of these functions.
pub(crate) fn is_one(name: &str) -> bool {
    NAMES.iter().any(|(_, n, _)| *n == name)
}

/// Whether `name` is the [`tried`] form of one.
pub(crate) fn is_tried(name: &str) -> bool {
    NAMES.iter().any(|(_, _, n)| *n == name)
}

/// The function `name` with NULL in place of an error.
pub(crate) fn tried(name: &str) -> Option<ScalarUDF> {
    let (kind, ..) = NAMES.into_iter().find(|(_, n, _)| *n == name)?;
    Some(ScalarUDF::from(Matcher::new(kind, true)))
}

/// A condition that is true wherever `condition` is, for the engine to skip
/// partitions with: a column whose text matches `abc.*` starts with `abc`.
pub(crate) fn prefix_of(condition: &Expr) -> Option<Expr> {
    let Expr::ScalarFunction(call) = condition else {
        return None;
    };
    let [column @ Expr::Column(_), pattern] = call.args.as_slice() else {
        return None;
    };
    if call.func.name() != "regexp_like" {
        return None;
    }
    let pattern = crate::arith::string_literal(pattern)?;
    let prefix = literal_prefix(pattern);
    // One that isn't valid has to fail, so nothing may be skipped.
    let is_valid = || compiled(pattern, Parameters::default(), true).is_ok();
    (!prefix.is_empty() && is_valid()).then(|| {
        let start = Expr::Literal(format!("{prefix}%").into(), None);
        column.clone().like(start)
    })
}

/// The text that every match of `pattern` starts with, as far as it is plain to
/// see, without the characters that `LIKE` gives a meaning.
fn literal_prefix(pattern: &str) -> &str {
    if pattern.contains('|') {
        return "";
    }
    let pattern = pattern.strip_prefix('^').unwrap_or(pattern);
    let end = pattern.find(|c: char| r".^$*+?()[]{}\%_".contains(c));
    let Some(end) = end else {
        return pattern;
    };
    let prefix = &pattern[..end];
    // These three are about the character before them, which may be missing.
    if pattern[end..].starts_with(['*', '?', '{']) {
        let last = prefix.char_indices().next_back();
        return &prefix[..last.map_or(0, |(at, _)| at)];
    }
    prefix
}

/// What the parameters of a call ask for.
#[allow(clippy::struct_excessive_bools)] // one for each letter
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
struct Parameters {
    ignore_case: bool,
    /// `^` and `$` match at each line.
    lines: bool,
    /// `.` matches the end of a line.
    any: bool,
    /// The result is about the first group.
    extract: bool,
}

impl Parameters {
    fn parse(text: &str) -> Result<Self> {
        let mut parameters = Self::default();
        for letter in text.chars() {
            match letter {
                'c' => parameters.ignore_case = false,
                'i' => parameters.ignore_case = true,
                'm' => parameters.lines = true,
                's' => parameters.any = true,
                'e' => parameters.extract = true,
                _ => {
                    let message = format!(
                        "Invalid parameter value: {text}. Reason: Unknown parameter: '{letter}'"
                    );
                    return Err(sf(SfError::new("100050", "22023", message)));
                }
            }
        }
        Ok(parameters)
    }
}

/// A pattern, ready to match.
#[derive(Debug)]
struct Compiled {
    regex: Regex,
    pattern: String,
    parameters: Parameters,
}

impl Compiled {
    /// `pattern` for a `whole` text or any part of it.
    fn new(pattern: &str, parameters: Parameters, whole: bool) -> Result<Self> {
        let mut text = regexp_syntax::translate(pattern).map_err(|e| sf(invalid(pattern, &e)))?;
        if whole {
            text = format!(r"\A(?:{text})\z");
        }
        let regex = RegexBuilder::new(&text)
            .case_insensitive(parameters.ignore_case)
            .multi_line(parameters.lines)
            .dot_matches_new_line(parameters.any)
            .build()
            .map_err(|e| {
                let text = e.to_string();
                let reason = text.lines().last().unwrap_or_default();
                let reason = reason.strip_prefix("error: ").unwrap_or(reason);
                sf(invalid(pattern, reason))
            })?;
        Ok(Self {
            regex,
            pattern: pattern.to_string(),
            parameters,
        })
    }
}

/// `100048` for a pattern that isn't valid.
fn invalid(pattern: &str, reason: &str) -> SfError {
    let message = format!("Invalid regular expression: '{pattern}', {reason}");
    SfError::new("100048", "2201B", message)
}

/// The most patterns that a thread keeps for the next batches.
const KEPT: usize = 256;

/// Compiled patterns, by how they are read and by pattern.
type Kept = HashMap<(Parameters, bool), HashMap<String, Rc<Compiled>>>;

thread_local! {
    static COMPILED: RefCell<Kept> = RefCell::default();
}

/// The compiled `pattern`, which is kept.
fn compiled(pattern: &str, parameters: Parameters, whole: bool) -> Result<Rc<Compiled>> {
    COMPILED.with_borrow_mut(|kept| {
        let known = kept.get(&(parameters, whole));
        if let Some(compiled) = known.and_then(|known| known.get(pattern)) {
            return Ok(Rc::clone(compiled));
        }
        let compiled = Rc::new(Compiled::new(pattern, parameters, whole)?);
        if kept.values().map(HashMap::len).sum::<usize>() >= KEPT {
            kept.clear();
        }
        let known = kept.entry((parameters, whole)).or_default();
        known.insert(pattern.to_string(), Rc::clone(&compiled));
        Ok(compiled)
    })
}

/// The patterns of a call.
struct Patterns {
    pattern: Texts,
    parameters: Option<Texts>,
    whole: bool,
    /// The one that all rows have.
    constant: Option<Rc<Compiled>>,
}

impl Patterns {
    /// The pattern of a `row`, or `None` if it or its parameters are NULL.
    fn get(&mut self, row: usize) -> Result<Option<Rc<Compiled>>> {
        if let Some(compiled) = &self.constant {
            return Ok(Some(Rc::clone(compiled)));
        }
        let Some(pattern) = self.pattern.get(row) else {
            return Ok(None);
        };
        let parameters = match &self.parameters {
            None => "",
            Some(texts) => match texts.get(row) {
                Some(text) => text,
                None => return Ok(None),
            },
        };
        let compiled = compiled(pattern, Parameters::parse(parameters)?, self.whole)?;
        if matches!(self.pattern, Texts::One(_))
            && matches!(self.parameters, None | Some(Texts::One(_)))
        {
            self.constant = Some(Rc::clone(&compiled));
        }
        Ok(Some(compiled))
    }
}

/// A part of a replacement.
#[derive(Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    Group(usize),
}

/// The parts of the replacement `text` for matches of `compiled`.
fn replacement(text: &str, compiled: &Compiled) -> Result<Vec<Part>> {
    let mut parts = Vec::new();
    let mut plain = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            plain.push(c);
            continue;
        }
        let next = chars.next();
        let group = next.and_then(|c| c.to_digit(10)).map(|n| n as usize);
        match (next, group) {
            (Some('\\'), _) => plain.push('\\'),
            (_, Some(group)) if group < compiled.regex.captures_len() => {
                if !plain.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut plain)));
                }
                parts.push(Part::Group(group));
            }
            _ => {
                let reason = match (next, group) {
                    (None, _) => "trailing backslash",
                    (_, None) => "invalid escape sequence",
                    _ => "invalid replace group reference in replace string",
                };
                let message = format!(
                    "Replace string could not be rewritten, pattern: '{}', replace string: \
                     '{text}', reason: {reason}",
                    compiled.pattern
                );
                return Err(sf(SfError::new("100077", "2201B", message)));
            }
        }
    }
    if !plain.is_empty() {
        parts.push(Part::Text(plain));
    }
    Ok(parts)
}

/// Where the 1-based character `position` of `text` starts, if `text` is as long.
/// The end counts too.
fn offset(text: &str, position: i64) -> Option<usize> {
    let skipped = usize::try_from(position - 1).ok()?;
    if skipped == 0 {
        return Some(0);
    }
    let mut starts = text.char_indices().map(|(at, _)| at).chain([text.len()]);
    starts.nth(skipped)
}

/// `text` with the matches in it from `position` replaced by `parts`: all of them,
/// or only the one that `occurrence` names. `None` if that changes nothing.
fn replace(
    compiled: &Compiled,
    text: &str,
    parts: &[Part],
    position: i64,
    occurrence: i64,
) -> Option<String> {
    if compiled.pattern.is_empty() {
        return None;
    }
    let from = offset(text, position)?;
    let searched = &text[from..];
    let (skip, take) = match usize::try_from(occurrence) {
        Ok(n) if n > 0 => (n - 1, 1),
        _ => (0, usize::MAX),
    };
    let mut result = String::new();
    let mut end = 0;
    let mut changed = false;
    let mut add = |start: usize, stop: usize, push_group: &dyn Fn(usize, &mut String)| {
        if !changed {
            result.reserve(text.len());
            result.push_str(&text[..from]);
            changed = true;
        }
        result.push_str(&searched[end..start]);
        for part in parts {
            match part {
                Part::Text(text) => result.push_str(text),
                Part::Group(n) => push_group(*n, &mut result),
            }
        }
        end = stop;
    };
    // Finding the groups takes longer than finding the match.
    if parts.iter().any(|p| matches!(p, Part::Group(1..))) {
        for found in compiled.regex.captures_iter(searched).skip(skip).take(take) {
            let whole = found.get_match();
            // A group that is not part of the match is empty.
            let push = |n: usize, result: &mut String| {
                result.push_str(found.get(n).map_or("", |group| group.as_str()));
            };
            add(whole.start(), whole.end(), &push);
        }
    } else {
        for found in compiled.regex.find_iter(searched).skip(skip).take(take) {
            let push = |_: usize, result: &mut String| result.push_str(found.as_str());
            add(found.start(), found.end(), &push);
        }
    }
    changed.then(|| {
        result.push_str(&searched[end..]);
        result
    })
}

/// The character at which the match that `occurrence` names starts, or that its
/// `group` does, or 0. With `after` it is the character after the match or group.
fn instr(
    compiled: &Compiled,
    text: &str,
    (position, occurrence): (i64, i64),
    group: i64,
    after: bool,
) -> i64 {
    let place = || {
        if compiled.pattern.is_empty() {
            return None;
        }
        let from = offset(text, position)?;
        let searched = &text[from..];
        let nth = usize::try_from(occurrence - 1).ok()?;
        let found = match usize::try_from(group) {
            Ok(group) if group > 0 => {
                let found = compiled.regex.captures_iter(searched).nth(nth)?;
                found.get(group)?
            }
            _ => compiled.regex.find_iter(searched).nth(nth)?,
        };
        let at = if after { found.end() } else { found.start() };
        Some(text[..from + at].chars().count() + 1)
    };
    place().map_or(0, count)
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Matcher {
    kind: Kind,
    /// Whether it gives NULL in place of an error.
    tries: bool,
    aliases: Vec<String>,
    signature: Signature,
}

impl Matcher {
    fn new(kind: Kind, tries: bool) -> Self {
        let aliases = if kind == Kind::Like && !tries {
            vec!["rlike".into()]
        } else {
            Vec::new()
        };
        Self {
            kind,
            tries,
            aliases,
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }

    /// The types of the arguments, of which the first two are needed.
    fn arguments(&self) -> &'static [DataType] {
        const TEXT: DataType = DataType::Utf8;
        const INTEGER: DataType = DataType::Int64;
        match self.kind {
            Kind::Like => &[TEXT, TEXT, TEXT],
            Kind::Replace => &[TEXT, TEXT, TEXT, INTEGER, INTEGER, TEXT],
            Kind::Count => &[TEXT, TEXT, INTEGER, TEXT],
            Kind::Instr => &[TEXT, TEXT, INTEGER, INTEGER, INTEGER, TEXT, INTEGER],
        }
    }

    /// `result`, or NULL for an error if this only tries.
    fn or_null<T>(&self, result: Result<Option<T>>) -> Result<Option<T>> {
        if self.tries && result.is_err() {
            return Ok(None);
        }
        result
    }
}

impl Matcher {
    /// The result of `REGEXP_REPLACE` with the replacements `new`, `at` positions
    /// and occurrences.
    fn replacements(
        &self,
        rows: usize,
        text: &Texts,
        patterns: &mut Patterns,
        new: &Texts,
        (position, occurrence): (&Integers, &Integers),
    ) -> Result<ArrayRef> {
        let mut parsed: Option<(Rc<Compiled>, String, Vec<Part>)> = None;
        let mut results = StringBuilder::with_capacity(rows, 0);
        for row in 0..rows {
            let (Some(text), Some(new), Some(position), Some(occurrence)) = (
                text.get(row),
                new.get(row),
                position.get(row),
                occurrence.get(row),
            ) else {
                results.append_null();
                continue;
            };
            let Some(compiled) = self.or_null(patterns.get(row))? else {
                results.append_null();
                continue;
            };
            let known = parsed.as_ref().is_some_and(|(pattern, replacement, _)| {
                Rc::ptr_eq(pattern, &compiled) && replacement == new
            });
            if !known {
                parsed = match replacement(new, &compiled) {
                    Ok(parts) => Some((Rc::clone(&compiled), new.to_string(), parts)),
                    // Without a match nobody reads it.
                    Err(_) if replace(&compiled, text, &[], position, occurrence).is_none() => {
                        results.append_value(text);
                        continue;
                    }
                    Err(error) => self.or_null(Err(error))?,
                };
            }
            let Some((_, _, parts)) = &parsed else {
                results.append_null();
                continue;
            };
            let replaced = replace(&compiled, text, parts, position, occurrence);
            let replaced = replaced.as_deref().unwrap_or(text);
            // The builder panics past 2 GB.
            let length = results.values_slice().len() + replaced.len();
            if i32::try_from(length).is_err() {
                return exec_err!("REGEXP_REPLACE gives over 2 GB of text");
            }
            results.append_value(replaced);
        }
        Ok(Arc::new(results.finish()))
    }
}

impl ScalarUDFImpl for Matcher {
    fn name(&self) -> &str {
        let found = NAMES.iter().find(|(kind, ..)| *kind == self.kind);
        found.map_or("", |(_, name, tried)| if self.tries { tried } else { name })
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        let arguments = self.arguments();
        let types = if (2..=arguments.len()).contains(&types.len()) {
            types.iter().zip(arguments).map(|(ty, argument)| {
                if *argument == DataType::Utf8 {
                    // These read a float as text before snowmock had its own, so they
                    // still do, though the text of some differs from Snowflake's.
                    let float = self.kind != Kind::Like && ty.is_floating();
                    if float {
                        Some(DataType::Utf8)
                    } else {
                        text_type(ty)
                    }
                } else {
                    // What [`crate::int_args`] made of a number.
                    matches!(ty, DataType::Int64 | DataType::Null).then_some(DataType::Int64)
                }
            })
        } else {
            return plan_err!(
                "{} with {} arguments",
                self.name().to_uppercase(),
                types.len()
            );
        };
        let Some(types) = types.collect() else {
            return plan_err!("the types of {}", self.name().to_uppercase());
        };
        Ok(types)
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(match self.kind {
            Kind::Like => DataType::Boolean,
            Kind::Replace => DataType::Utf8,
            Kind::Count | Kind::Instr => DataType::Int64,
        })
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let texts = |at: usize| call.args.get(at).map(Texts::new).transpose();
        let integers = |at: usize, default: i64| match call.args.get(at) {
            Some(arg) => Integers::new(arg),
            None => Ok(Integers::One(Some(default))),
        };
        let text = Texts::new(&call.args[0])?;
        let parameters = match self.kind {
            Kind::Like => texts(2)?,
            Kind::Replace | Kind::Instr => texts(5)?,
            Kind::Count => texts(3)?,
        };
        let mut patterns = Patterns {
            pattern: Texts::new(&call.args[1])?,
            parameters,
            whole: self.kind == Kind::Like,
            constant: None,
        };
        args::result(&call.args, call.number_rows, |rows| {
            Ok(match self.kind {
                Kind::Like => {
                    let matches = (0..rows).map(|row| {
                        let Some(text) = text.get(row) else {
                            return Ok(None);
                        };
                        let compiled = self.or_null(patterns.get(row))?;
                        Ok(compiled.map(|compiled| compiled.regex.is_match(text)))
                    });
                    Arc::new(matches.collect::<Result<BooleanArray>>()?)
                }
                Kind::Count => {
                    let position = integers(2, 1)?;
                    let counts = (0..rows).map(|row| {
                        let (Some(text), Some(position)) = (text.get(row), position.get(row))
                        else {
                            return Ok(None);
                        };
                        let compiled = self.or_null(patterns.get(row))?;
                        Ok(compiled.map(|compiled| {
                            let from = offset(text, position);
                            let from = from.filter(|_| !compiled.pattern.is_empty());
                            let searched = from.map(|from| &text[from..]);
                            let found = searched.map(|text| compiled.regex.find_iter(text));
                            count(found.map_or(0, Iterator::count))
                        }))
                    });
                    Arc::new(counts.collect::<Result<Int64Array>>()?)
                }
                Kind::Instr => {
                    let position = integers(2, 1)?;
                    let occurrence = integers(3, 1)?;
                    let option = integers(4, 0)?;
                    let group = integers(6, 0)?;
                    let places = (0..rows).map(|row| {
                        let (Some(text), Some(position), Some(occurrence)) =
                            (text.get(row), position.get(row), occurrence.get(row))
                        else {
                            return Ok(None);
                        };
                        let (Some(option), Some(group)) = (option.get(row), group.get(row)) else {
                            return Ok(None);
                        };
                        let place = patterns.get(row).and_then(|compiled| {
                            let Some(compiled) = compiled else {
                                return Ok(None);
                            };
                            if !(0..=1).contains(&option) {
                                let message = format!(
                                    "Invalid parameter value: {option}. Reason: Return option \
                                     must be 0, 1, or NULL"
                                );
                                return Err(sf(SfError::new("100050", "22023", message)));
                            }
                            // Recorded for a group with 'e' only.
                            let extract = compiled.parameters.extract;
                            if extract && group < 1 {
                                let call = "the parameter 'e' of REGEXP_INSTR without a group";
                                return Err(sf(SfError::not_supported(call)));
                            }
                            if !extract && group > 0 && option == 1 {
                                let call = "the option 1 of REGEXP_INSTR with a group but no 'e'";
                                return Err(sf(SfError::not_supported(call)));
                            }
                            let at = (position, occurrence);
                            Ok(Some(instr(&compiled, text, at, group, option == 1)))
                        });
                        self.or_null(place)
                    });
                    Arc::new(places.collect::<Result<Int64Array>>()?)
                }
                Kind::Replace => {
                    let new = texts(2)?.unwrap_or(Texts::One(Some(String::new())));
                    let position = integers(3, 1)?;
                    let occurrence = integers(4, 0)?;
                    let at = (&position, &occurrence);
                    self.replacements(rows, &text, &mut patterns, &new, at)?
                }
            })
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_prefix_is_in_every_match() {
        for (pattern, prefix) in [
            ("abc.*", "abc"),
            ("^abc", "abc"),
            ("abc", "abc"),
            ("abc*", "ab"),
            ("abc?", "ab"),
            ("abé{0,2}", "ab"),
            ("abc+", "abc"),
            ("*", ""),
            ("abc|x", ""),
            ("a(b|c)", ""),
            ("(?i)abc", ""),
            ("a_b", "a"),
            ("a%b", "a"),
            (r"a\.b", "a"),
            ("", ""),
        ] {
            assert_eq!(literal_prefix(pattern), prefix, "{pattern}");
        }
    }

    #[test]
    fn a_replacement_is_text_and_groups() {
        let compiled = compiled("(a)(b)", Parameters::default(), false).unwrap();
        let text = |text: &str| Part::Text(text.into());
        for (new, parts) in [
            ("", vec![]),
            ("$1", vec![text("$1")]),
            (r"\\1", vec![text(r"\1")]),
            (
                r"x\2\0y",
                vec![text("x"), Part::Group(2), Part::Group(0), text("y")],
            ),
            (r"\12", vec![Part::Group(1), text("2")]),
        ] {
            assert_eq!(replacement(new, &compiled).unwrap(), parts, "{new}");
        }
        for new in [r"\3", r"\", r"\x"] {
            let error = replacement(new, &compiled).unwrap_err().to_string();
            assert!(error.contains("Replace string"), "{error}");
        }
    }

    #[test]
    fn a_pattern_is_kept_apart_for_each_way_to_read_it() {
        let matches = |parameters: &str, whole| {
            let parameters = Parameters::parse(parameters).unwrap();
            let compiled = compiled("b", parameters, whole).unwrap();
            ["b", "B", "abc"].map(|text| compiled.regex.is_match(text))
        };
        for _ in 0..2 {
            assert_eq!(matches("", false), [true, false, true]);
            assert_eq!(matches("", true), [true, false, false]);
            assert_eq!(matches("i", true), [true, true, false]);
        }
        // Valid between brackets only.
        assert!(compiled("a)(b", Parameters::default(), true).is_err());
        // More patterns than are kept.
        for n in 0..2 * KEPT {
            let one = compiled(&n.to_string(), Parameters::default(), true).unwrap();
            assert!(one.regex.is_match(&n.to_string()));
        }
    }
}
