//! Regular expressions: `REGEXP_LIKE` (also `RLIKE` and the operators `RLIKE`
//! and `REGEXP`, which `snowmock-sql` turns into calls), `REGEXP_REPLACE`,
//! `REGEXP_COUNT`, `REGEXP_INSTR`, `REGEXP_SUBSTR` and `REGEXP_SUBSTR_ALL`
//! (also `REGEXP_EXTRACT_ALL`).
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
//! - `REGEXP_SUBSTR(text, pattern[, position[, occurrence[, parameters[, group]]]])`
//!   gives a match, or NULL; `REGEXP_SUBSTR_ALL` gives an array of all from the
//!   occurrence on. The empty pattern gives NULL.
//! - A group counts also without the parameter `e`, which makes the first group the
//!   default one. A group that the pattern lacks gives 0 or NULL. One that isn't
//!   part of the match is an empty string, and at the position given.
//! - Of the parameters `c` and `i` the later one counts; `m`, `s` and `e` are the
//!   others. Another letter fails with `100050` and a pattern that isn't valid with
//!   `100048`. A replacement that isn't valid, such as one with a group that the
//!   pattern lacks, fails with `100077` once there is a match to replace.
//!
//! The engine has functions of these names with other rules: they take any
//! parameters that the `regex` crate knows and read its replacement syntax.
//!
//! A row with a NULL argument is NULL, whatever the pattern. A position below 1,
//! or an occurrence below 1 (below 0 for `REGEXP_REPLACE`), fails with `100050`,
//! unless the text, the pattern, the position, the replacement, the parameters or
//! the group is NULL; a NULL occurrence or return option does not prevent it
//! (recorded, #631). The patterns can come
//! from a column, so a call can fail on some rows only; [`tried`] is for
//! [`crate::guard`], as in [`crate::domains`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use arrow::array::{ArrayRef, BooleanArray, Int64Array, StringBuilder};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{exec_err, plan_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use regex::{Captures, Match, Regex, RegexBuilder};
use snowmock_core::SfError;

use crate::args::{self, Integers, Texts, text_type};
use crate::int_args::{MAX_STRING, sf};
use crate::regexp_syntax;
use crate::variant::{Kind as Semi, json::Json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Like,
    Replace,
    Count,
    Instr,
    Substr,
    SubstrAll,
}

/// Each function, its name and that of its [`tried`] form.
const NAMES: [(Kind, &str, &str); 6] = [
    (Kind::Like, "regexp_like", "snowmock_try_regexp_like"),
    (
        Kind::Replace,
        "regexp_replace",
        "snowmock_try_regexp_replace",
    ),
    (Kind::Count, "regexp_count", "snowmock_try_regexp_count"),
    (Kind::Instr, "regexp_instr", "snowmock_try_regexp_instr"),
    (Kind::Substr, "regexp_substr", "snowmock_try_regexp_substr"),
    (
        Kind::SubstrAll,
        "regexp_substr_all",
        "snowmock_try_regexp_substr_all",
    ),
];

/// The functions, to register in place of the engine's.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    NAMES
        .into_iter()
        .map(|(kind, ..)| ScalarUDF::from(Matcher::new(kind, false)))
}

/// Whether a call of `name` can fail although its argument `at` is NULL: an
/// occurrence or `REGEXP_INSTR`'s return option, beside a bad position.
pub(crate) fn null_still_fails(name: &str, at: usize) -> bool {
    matches!(
        (name, at),
        ("regexp_instr", 3 | 4)
            | ("regexp_substr" | "regexp_substr_all", 3)
            | ("regexp_replace", 4)
    )
}

/// Whether `name` is one of these functions.
pub(crate) fn is_one(name: &str) -> bool {
    NAMES.iter().any(|(_, n, _)| *n == name)
}

/// Whether `name` is the [`tried`] form of one.
pub(crate) fn is_tried(name: &str) -> bool {
    NAMES.iter().any(|(_, _, n)| *n == name)
}

/// Whether `name` is `REGEXP_SUBSTR_ALL`, which makes an `ARRAY` of texts.
pub(crate) fn gives_array(name: &str) -> bool {
    let kind = NAMES.iter().find(|(_, n, t)| *n == name || *t == name);
    kind.is_some_and(|(kind, ..)| *kind == Kind::SubstrAll)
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
    /// The crate leaves out one that can't match, as in `(a){0}`.
    groups: usize,
    pattern: String,
    parameters: Parameters,
    /// About the most memory that it takes, in bytes.
    size: usize,
}

impl Compiled {
    /// `pattern` for a `whole` text or any part of it.
    fn new(pattern: &str, parameters: Parameters, whole: bool) -> Result<Self> {
        let (mut text, groups) =
            regexp_syntax::translate(pattern).map_err(|e| sf(invalid(pattern, &e)))?;
        if whole {
            text = format!(r"\A(?:{text})\z");
        }
        let build = |size: usize| {
            RegexBuilder::new(&text)
                .case_insensitive(parameters.ignore_case)
                .multi_line(parameters.lines)
                .dot_matches_new_line(parameters.any)
                .size_limit(size)
                .build()
        };
        // The crate doesn't tell the size, only whether it is above a limit.
        let mut size = SMALL;
        let mut regex = build(size);
        while matches!(regex, Err(regex::Error::CompiledTooBig(_))) && size < LARGEST {
            size = (size * 2).min(LARGEST);
            regex = build(size);
        }
        let regex = regex.map_err(|e| {
            let text = e.to_string();
            let reason = text.lines().last().unwrap_or_default();
            let reason = reason.strip_prefix("error: ").unwrap_or(reason);
            sf(invalid(pattern, reason))
        })?;
        Ok(Self {
            regex,
            pattern: pattern.to_string(),
            groups,
            parameters,
            size,
        })
    }
}

impl Compiled {
    /// The matches in `text`.
    fn finds<'t>(&self, text: &'t str) -> impl Iterator<Item = Match<'t>> {
        matches(text, |at| self.regex.find_at(text, at), |found| *found)
    }

    /// The matches in `text` with their groups.
    fn captures<'t>(&self, text: &'t str) -> impl Iterator<Item = Captures<'t>> {
        let find = |at| self.regex.captures_at(text, at);
        matches(text, find, Captures::get_match)
    }
}

/// What `find` finds in `text` from one place after another. An empty match counts also where
/// the match before it ends, as on Snowflake: `a*` matches twice in `aaa` (recorded
/// 2026-12-26). The iterators of the crate leave it out.
fn matches<'t, M>(
    text: &'t str,
    find: impl Fn(usize) -> Option<M>,
    whole: impl Fn(&M) -> Match<'t>,
) -> impl Iterator<Item = M> {
    let mut at = Some(0);
    std::iter::from_fn(move || {
        let found = find(at?);
        at = found.as_ref().and_then(|found| {
            let found = whole(found);
            if found.is_empty() {
                let next = text[found.end()..].chars().next()?;
                Some(found.end() + next.len_utf8())
            } else {
                Some(found.end())
            }
        });
        found
    })
}

/// `100048` for a pattern that isn't valid.
fn invalid(pattern: &str, reason: &str) -> SfError {
    let message = format!("Invalid regular expression: '{pattern}', {reason}");
    SfError::new("100048", "2201B", message)
}

/// The size of a compiled pattern, in bytes, up to which it counts as a small one: most
/// are far below. Then the largest that there can be, which is the crate's own limit.
const SMALL: usize = 64 << 10;
const LARGEST: usize = 10 << 20;

/// The size of the compiled patterns that a thread keeps for the next batches: 256 small
/// ones, or fewer large ones.
const KEPT: usize = 256 * SMALL;

/// The most that they take during a batch. One with more has to compile some of its
/// patterns again.
const IN_USE: usize = 4 * KEPT;

/// By pattern, each with the time of its last use.
type Known = HashMap<String, (u64, Rc<Compiled>)>;

/// The compiled patterns of a thread.
#[derive(Default)]
struct Cache {
    /// By how they are read.
    patterns: HashMap<(Parameters, bool), Known>,
    size: usize,
    /// Counts the uses.
    now: u64,
}

impl Cache {
    /// The compiled `pattern`, which is kept.
    fn get(&mut self, pattern: &str, parameters: Parameters, whole: bool) -> Result<Rc<Compiled>> {
        self.now += 1;
        let read = (parameters, whole);
        let known = self.patterns.get_mut(&read);
        if let Some((used, compiled)) = known.and_then(|known| known.get_mut(pattern)) {
            *used = self.now;
            return Ok(Rc::clone(compiled));
        }
        let compiled = Rc::new(Compiled::new(pattern, parameters, whole)?);
        if self.size + compiled.size > IN_USE {
            self.keep(IN_USE / 2);
        }
        self.size += compiled.size;
        let known = self.patterns.entry(read).or_default();
        known.insert(pattern.to_string(), (self.now, Rc::clone(&compiled)));
        Ok(compiled)
    }

    /// Keeps those used last, at most `limit` bytes.
    fn keep(&mut self, limit: usize) {
        if self.size <= limit {
            return;
        }
        let all = self.patterns.values().flat_map(HashMap::values);
        let mut all: Vec<_> = all.map(|(used, c)| (*used, c.size)).collect();
        all.sort_unstable_by(|a, b| b.cmp(a));
        let (mut size, mut oldest) = (0, u64::MAX);
        for (used, more) in all {
            if size + more > limit {
                break;
            }
            (size, oldest) = (size + more, used);
        }
        for known in self.patterns.values_mut() {
            known.retain(|_, (used, _)| *used >= oldest);
        }
        self.size = size;
    }
}

thread_local! {
    static COMPILED: RefCell<Cache> = RefCell::default();
}

fn compiled(pattern: &str, parameters: Parameters, whole: bool) -> Result<Rc<Compiled>> {
    COMPILED.with_borrow_mut(|cache| cache.get(pattern, parameters, whole))
}

/// The patterns of a call.
struct Patterns {
    pattern: Texts,
    parameters: Option<Texts>,
    whole: bool,
    /// The one that all rows have.
    constant: Option<Rc<Compiled>>,
}

impl Drop for Patterns {
    fn drop(&mut self) {
        COMPILED.with_borrow_mut(|cache| cache.keep(KEPT));
    }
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

impl Patterns {
    /// Whether the row has a pattern and parameters, neither of them NULL.
    fn given(&self, row: usize) -> bool {
        self.pattern.get(row).is_some()
            && self
                .parameters
                .as_ref()
                .is_none_or(|p| p.get(row).is_some())
    }
}

/// `100050` for a position or an occurrence below 1.
fn positive(n: i64, what: &str) -> Result<()> {
    if n < 1 {
        return Err(bad_count(n, &format!("{what} must be positive")));
    }
    Ok(())
}

/// `Some` if the position and the occurrence, unless it is NULL, count from 1.
fn from_one(position: i64, occurrence: Option<i64>) -> Result<Option<()>> {
    positive(position, "Position")?;
    occurrence.map_or(Ok(()), |n| positive(n, "Occurrence"))?;
    Ok(Some(()))
}

fn bad_count(n: i64, reason: &str) -> DataFusionError {
    let message = format!("Invalid parameter value: {n}. Reason: {reason}");
    sf(SfError::new("100050", "22023", message))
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
            (_, Some(group)) if group <= compiled.groups => {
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

/// A result of `REGEXP_REPLACE` while it is built. It fails with `100078` before it takes
/// more memory than the longest string and a part of the replacement.
#[derive(Default)]
struct Replaced {
    text: String,
    /// The characters of `text`, counted once it has more bytes than a string can have
    /// characters.
    chars: Option<usize>,
}

impl Replaced {
    fn push(&mut self, part: &str) -> Result<()> {
        self.text.push_str(part);
        if self.text.len() <= MAX_STRING as usize {
            return Ok(());
        }
        let chars = match self.chars {
            Some(before) => before + part.chars().count(),
            None => self.text.chars().count(),
        };
        self.chars = Some(chars);
        if chars <= MAX_STRING as usize {
            return Ok(());
        }
        Err(too_long())
    }
}

/// `REGEXP_REPLACE` of constants that is known to be too long. The engine evaluates constants
/// again in each of its passes, and once more when the statement runs.
#[derive(Debug, PartialEq, Eq, Hash)]
struct TooLong {
    signature: Signature,
}

impl TooLong {
    /// A call in place of one with the constants `args`, if that is too long.
    fn call(replace: &Matcher, args: &[Expr]) -> Option<Expr> {
        let values: Vec<_> = args.iter().map(Expr::as_literal).collect::<Option<_>>()?;
        let field = |ty| Arc::new(Field::new("", ty, true));
        let result = replace.invoke_with_args(ScalarFunctionArgs {
            arg_fields: values.iter().map(|v| field(v.data_type())).collect(),
            args: values
                .into_iter()
                .map(|v| ColumnarValue::Scalar(v.clone()))
                .collect(),
            number_rows: 1,
            return_field: field(DataType::Utf8),
            config_options: Arc::default(),
        });
        let too_long = |e: &DataFusionError| {
            matches!(e.find_root(), DataFusionError::External(e)
                if e.downcast_ref::<SfError>().is_some_and(|e| e.code == "100078"))
        };
        result.is_err_and(|e| too_long(&e)).then(|| {
            let signature = Signature::nullary(Volatility::Immutable);
            ScalarUDF::from(Self { signature }).call(vec![])
        })
    }
}

impl ScalarUDFImpl for TooLong {
    fn name(&self) -> &'static str {
        "snowmock_too_long"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        Err(too_long())
    }
}

fn too_long() -> DataFusionError {
    let message = "String '(regexp_replace result)' is too long and would be truncated";
    sf(SfError::new("100078", "22000", message))
}

/// `text` with the matches in it from `position` replaced by `parts`: all of them,
/// or only the one that `occurrence` names. `None` if that changes nothing.
fn replace<'t>(
    compiled: &Compiled,
    text: &'t str,
    parts: &[Part],
    position: i64,
    occurrence: i64,
) -> Result<Option<String>> {
    if compiled.pattern.is_empty() {
        return Ok(None);
    }
    let Some(from) = offset(text, position) else {
        return Ok(None);
    };
    let searched = &text[from..];
    let (skip, take) = match usize::try_from(occurrence) {
        Ok(n) if n > 0 => (n - 1, 1),
        _ => (0, usize::MAX),
    };
    let mut result = Replaced::default();
    let mut end = 0;
    let mut changed = false;
    let mut add = |start: usize, stop: usize, group: &dyn Fn(usize) -> &'t str| {
        if !changed {
            result.text.reserve(text.len());
            result.push(&text[..from])?;
            changed = true;
        }
        result.push(&searched[end..start])?;
        for part in parts {
            result.push(match part {
                Part::Text(text) => text,
                Part::Group(n) => group(*n),
            })?;
        }
        end = stop;
        Ok::<_, DataFusionError>(())
    };
    // Finding the groups takes longer than finding the match.
    if parts.iter().any(|p| matches!(p, Part::Group(1..))) {
        for found in compiled.captures(searched).skip(skip).take(take) {
            let whole = found.get_match();
            // A group that is not part of the match is empty.
            let group = |n: usize| found.get(n).map_or("", |group| group.as_str());
            add(whole.start(), whole.end(), &group)?;
        }
    } else {
        for found in compiled.finds(searched).skip(skip).take(take) {
            add(found.start(), found.end(), &|_| found.as_str())?;
        }
    }
    if !changed {
        return Ok(None);
    }
    result.push(&searched[end..])?;
    Ok(Some(result.text))
}

/// The character at which the match that `occurrence` names starts, or that its
/// `group` does (0 is the whole match), or 0. With `after` it is the character after
/// it. A group that isn't part of the match is at `position`.
fn instr(
    compiled: &Compiled,
    text: &str,
    (position, occurrence): (i64, i64),
    group: usize,
    after: bool,
) -> i64 {
    let place = || {
        if compiled.pattern.is_empty() || group > compiled.groups {
            return None;
        }
        let from = offset(text, position)?;
        let searched = &text[from..];
        let nth = usize::try_from(occurrence - 1).ok()?;
        let found = if group > 0 {
            let found = compiled.captures(searched).nth(nth)?;
            match found.get(group) {
                Some(found) => found,
                None => return Some(position),
            }
        } else {
            compiled.finds(searched).nth(nth)?
        };
        let at = if after { found.end() } else { found.start() };
        Some(count(text[..from + at].chars().count() + 1))
    };
    place().unwrap_or(0)
}

/// The group that a result is about: the one that is `given`, or else the first with the
/// parameter `e`, if the pattern has one, and the whole match without. A negative one
/// fails with `reason`.
fn chosen(compiled: &Compiled, given: Option<i64>, reason: &str) -> Result<usize> {
    match given {
        None => Ok(usize::from(
            compiled.parameters.extract && compiled.groups > 0,
        )),
        Some(group) => usize::try_from(group).map_err(|_| {
            let message = format!("Invalid parameter value: {group}. Reason: {reason}");
            sf(SfError::new("100050", "22023", message))
        }),
    }
}

/// The match that `occurrence` names, or every one from it on if `all`, as the text of
/// `group`. `None` if the pattern is empty or lacks the group, or there is none and not
/// `all`.
fn extracts<'t>(
    compiled: &Compiled,
    text: &'t str,
    (position, occurrence): (i64, i64),
    group: usize,
    all: bool,
) -> Option<Vec<&'t str>> {
    if compiled.pattern.is_empty() || group > compiled.groups {
        return None;
    }
    let skip = usize::try_from(occurrence - 1).unwrap_or(usize::MAX);
    let take = if all { usize::MAX } else { 1 };
    let found: Vec<&str> = match offset(text, position) {
        None => Vec::new(),
        Some(from) if group == 0 => {
            let found = compiled.finds(&text[from..]).skip(skip).take(take);
            found.map(|found| found.as_str()).collect()
        }
        Some(from) => {
            let found = compiled.captures(&text[from..]).skip(skip).take(take);
            found
                .map(|found| found.get(group).map_or("", |group| group.as_str()))
                .collect()
        }
    };
    (all || !found.is_empty()).then_some(found)
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// The integer argument at `at`, or `default` if the call has none.
fn integers(call: &ScalarFunctionArgs, at: usize, default: i64) -> Result<Integers> {
    match call.args.get(at) {
        Some(arg) => Integers::new(arg),
        None => Ok(Integers::One(Some(default))),
    }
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
        let aliases = match kind {
            Kind::Like if !tries => vec!["rlike".into()],
            Kind::SubstrAll if !tries => vec!["regexp_extract_all".into()],
            _ => Vec::new(),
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
            Kind::Substr | Kind::SubstrAll => &[TEXT, TEXT, INTEGER, INTEGER, TEXT, INTEGER],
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
    /// The result of `REGEXP_INSTR`.
    fn places(
        &self,
        rows: usize,
        call: &ScalarFunctionArgs,
        text: &Texts,
        patterns: &mut Patterns,
    ) -> Result<ArrayRef> {
        let position = integers(call, 2, 1)?;
        let occurrence = integers(call, 3, 1)?;
        let option = integers(call, 4, 0)?;
        let group = call.args.get(6).map(Integers::new).transpose()?;
        let places = (0..rows).map(|row| {
            let group = match &group {
                None => None,
                Some(group) => match group.get(row) {
                    Some(group) => Some(group),
                    None => return Ok(None),
                },
            };
            let (Some(text), Some(position), true) =
                (text.get(row), position.get(row), patterns.given(row))
            else {
                return Ok(None);
            };
            let occurrence = occurrence.get(row);
            if self.or_null(from_one(position, occurrence))?.is_none() {
                return Ok(None);
            }
            let (Some(occurrence), Some(option)) = (occurrence, option.get(row)) else {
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
                // Snowflake's own words here.
                let reason = "Capture group mustbe non-negative";
                let group = chosen(&compiled, group, reason)?;
                let at = (position, occurrence);
                Ok(Some(instr(&compiled, text, at, group, option == 1)))
            });
            self.or_null(place)
        });
        Ok(Arc::new(places.collect::<Result<Int64Array>>()?))
    }

    /// The result of `REGEXP_SUBSTR` or `REGEXP_SUBSTR_ALL`.
    fn substrings(
        &self,
        rows: usize,
        call: &ScalarFunctionArgs,
        text: &Texts,
        patterns: &mut Patterns,
    ) -> Result<ArrayRef> {
        let position = integers(call, 2, 1)?;
        let occurrence = integers(call, 3, 1)?;
        let group = call.args.get(5).map(Integers::new).transpose()?;
        let all = self.kind == Kind::SubstrAll;
        let found = (0..rows).map(|row| {
            let group = match &group {
                None => None,
                Some(group) => match group.get(row) {
                    Some(group) => Some(group),
                    None => return Ok(None),
                },
            };
            let (Some(text), Some(position), true) =
                (text.get(row), position.get(row), patterns.given(row))
            else {
                return Ok(None);
            };
            let occurrence = occurrence.get(row);
            if self.or_null(from_one(position, occurrence))?.is_none() {
                return Ok(None);
            }
            let Some(occurrence) = occurrence else {
                return Ok(None);
            };
            let found = patterns.get(row).and_then(|compiled| {
                let Some(compiled) = compiled else {
                    return Ok(None);
                };
                let reason = "Capture group must be non-negative";
                let group = chosen(&compiled, group, reason)?;
                let at = (position, occurrence);
                Ok(extracts(&compiled, text, at, group, all))
            });
            self.or_null(found)
        });
        Ok(if all {
            let mut arrays = StringBuilder::new();
            for found in found {
                arrays.append_option(found?.map(|found| {
                    let texts = found.into_iter().map(|t| Json::String(t.into()));
                    Json::Array(texts.collect()).stored()
                }));
            }
            Semi::Array.column(arrays.finish())
        } else {
            let mut texts = StringBuilder::new();
            for found in found {
                texts.append_option(found?.and_then(|found| found.first().copied()));
            }
            Arc::new(texts.finish())
        })
    }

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
            let (Some(text), Some(new), Some(position), true) = (
                text.get(row),
                new.get(row),
                position.get(row),
                patterns.given(row),
            ) else {
                results.append_null();
                continue;
            };
            let occurrence = occurrence.get(row);
            let valid = positive(position, "Position").and_then(|()| match occurrence {
                Some(n) if n < 0 => Err(bad_count(n, "Occurrence must not be negative")),
                _ => Ok(()),
            });
            let (Some(()), Some(occurrence)) = (self.or_null(valid.map(Some))?, occurrence) else {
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
                    Err(_) if replace(&compiled, text, &[], position, occurrence)?.is_none() => {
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
            let replaced = match replace(&compiled, text, parts, position, occurrence) {
                Err(_) if self.tries => {
                    results.append_null();
                    continue;
                }
                replaced => replaced?,
            };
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
        // Too few or too many are refused with the result's type.
        if !(2..=arguments.len()).contains(&types.len()) {
            return Ok(types.to_vec());
        }
        let coerced = types.iter().zip(arguments).map(|(ty, argument)| {
            if *argument == DataType::Utf8 {
                text_type(ty)
            } else {
                // What [`crate::int_args`] made of a number.
                matches!(ty, DataType::Int64 | DataType::Null).then_some(DataType::Int64)
            }
        });
        let Some(types) = coerced.collect() else {
            return plan_err!("the types of {}", self.name().to_uppercase());
        };
        Ok(types)
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(match self.kind {
            Kind::Like => DataType::Boolean,
            Kind::Replace | Kind::Substr => DataType::Utf8,
            Kind::Count => DataType::Int64,
            // A `NUMBER(18,0)`, recorded on Snowflake 2026-12-26.
            Kind::Instr => DataType::Decimal128(18, 0),
            Kind::SubstrAll => Semi::Array.data_type(),
        })
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let (got, most) = (args.arg_fields.len(), self.arguments().len());
        if !(2..=most).contains(&got) {
            let expected = if got < 2 { 2 } else { most };
            let name = self.name().to_uppercase();
            return Err(sf(args::arity(&name, expected, got)));
        }
        let types: Vec<_> = args
            .arg_fields
            .iter()
            .map(|f| f.data_type().clone())
            .collect();
        let nullable = matches!(self.kind, Kind::Substr | Kind::SubstrAll)
            || args.arg_fields.iter().any(|f| f.is_nullable());
        let ty = self.return_type(&types)?;
        Ok(Arc::new(Field::new(self.name(), ty, nullable)))
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn simplify(&self, args: Vec<Expr>, _: &SimplifyContext) -> Result<ExprSimplifyResult> {
        // The engine has replaced a call of constants with its result, unless that failed.
        if self.kind == Kind::Replace
            && !self.tries
            && let Some(call) = TooLong::call(self, &args)
        {
            return Ok(ExprSimplifyResult::Simplified(call));
        }
        Ok(ExprSimplifyResult::Original(args))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let texts = |at: usize| call.args.get(at).map(Texts::new).transpose();
        let text = Texts::new(&call.args[0])?;
        let parameters = match self.kind {
            Kind::Like => texts(2)?,
            Kind::Replace | Kind::Instr => texts(5)?,
            Kind::Count => texts(3)?,
            Kind::Substr | Kind::SubstrAll => texts(4)?,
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
                    let position = integers(&call, 2, 1)?;
                    let counts = (0..rows).map(|row| {
                        let (Some(text), Some(position), true) =
                            (text.get(row), position.get(row), patterns.given(row))
                        else {
                            return Ok(None);
                        };
                        if self.or_null(from_one(position, None))?.is_none() {
                            return Ok(None);
                        }
                        let compiled = self.or_null(patterns.get(row))?;
                        Ok(compiled.map(|compiled| {
                            let from = offset(text, position);
                            let from = from.filter(|_| !compiled.pattern.is_empty());
                            let searched = from.map(|from| &text[from..]);
                            let found = searched.map(|text| compiled.finds(text));
                            count(found.map_or(0, Iterator::count))
                        }))
                    });
                    Arc::new(counts.collect::<Result<Int64Array>>()?)
                }
                Kind::Instr => {
                    let places = self.places(rows, &call, &text, &mut patterns)?;
                    arrow::compute::cast(&places, &DataType::Decimal128(18, 0))?
                }
                Kind::Substr | Kind::SubstrAll => {
                    self.substrings(rows, &call, &text, &mut patterns)?
                }
                Kind::Replace => {
                    let new = texts(2)?.unwrap_or(Texts::One(Some(String::new())));
                    let position = integers(&call, 3, 1)?;
                    let occurrence = integers(&call, 4, 0)?;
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
        // A group that can't match is empty.
        let never = super::compiled("(a){0}b(c)", Parameters::default(), false).unwrap();
        for (new, result) in [(r"<\1>", "x<>"), (r"<\2>", "x<c>")] {
            let parts = replacement(new, &never).unwrap();
            let replaced = replace(&never, "xbc", &parts, 1, 0).unwrap();
            assert_eq!(replaced.as_deref(), Some(result), "{new}");
        }
        assert!(replacement(r"\3", &never).is_err());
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
        for n in 0..600 {
            let one = compiled(&n.to_string(), Parameters::default(), true).unwrap();
            assert!(one.regex.is_match(&n.to_string()));
        }
    }

    #[test]
    fn the_patterns_used_last_are_kept() {
        let mut cache = Cache::default();
        let get = |cache: &mut Cache, pattern: &str| {
            cache.get(pattern, Parameters::default(), true).unwrap()
        };
        let sizes = |cache: &Cache| -> Vec<usize> {
            let all = cache.patterns.values().flat_map(HashMap::values);
            let sizes: Vec<usize> = all.map(|(_, compiled)| compiled.size).collect();
            assert_eq!(sizes.iter().sum::<usize>(), cache.size);
            sizes
        };
        let first = get(&mut cache, "a0");
        for n in 0..300 {
            get(&mut cache, &format!("a{n}"));
            get(&mut cache, "a0");
        }
        assert_eq!(sizes(&cache).len(), 300);
        cache.keep(KEPT);
        assert_eq!(sizes(&cache), [SMALL; 256]);
        assert!(Rc::ptr_eq(&first, &get(&mut cache, "a0")));

        // Large ones take the place of the small ones that were used before.
        let large: Vec<_> = (0..12)
            .map(|n| get(&mut cache, &format!("k.{{0,200}}{n}")))
            .collect();
        cache.keep(KEPT);
        assert!(sizes(&cache).len() < 256);
        for (n, one) in large.iter().enumerate() {
            assert!(one.size > SMALL);
            let again = get(&mut cache, &format!("k.{{0,200}}{n}"));
            assert!(Rc::ptr_eq(one, &again));
        }
        for n in 0..200 {
            get(&mut cache, &format!("(a{{1000}}b{{1000}}){{4}}{n}"));
            assert!(cache.size <= IN_USE);
        }
        let huge = "(a{1000}){1000}";
        assert!(cache.get(huge, Parameters::default(), true).is_err());
        cache.keep(KEPT);
        assert!(!sizes(&cache).is_empty() && cache.size <= KEPT);
    }

    /// The limit is one of characters, which can have several bytes.
    #[test]
    fn a_replaced_text_has_a_longest_length() {
        let mut replaced = Replaced::default();
        let half = "é".repeat(MAX_STRING as usize / 2);
        replaced.push(&half).unwrap();
        replaced.push(&half).unwrap();
        let error = replaced.push("a").unwrap_err().to_string();
        assert!(error.contains("too long"), "{error}");
    }

    #[test]
    fn regexp_instr_is_a_number_of_18_digits() {
        let engine = crate::Engine::new(snowmock_storage::PartitionStore::in_memory());
        let columns = engine
            .describe(
                "select regexp_instr('abc', 'b'), regexp_instr(null, 'b')",
                vec![],
                snowmock_core::Timestamp::from_micros(0),
            )
            .unwrap();
        for column in columns {
            assert_eq!(column.ty.to_string(), "NUMBER(18,0)", "{}", column.name);
        }
    }
}
