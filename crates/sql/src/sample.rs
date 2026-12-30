//! `SAMPLE` and `TABLESAMPLE` (#655): a subquery that keeps each row by chance,
//! or a number of rows in a random order.
//!
//! The rows aren't Snowflake's; the counts, the ranges and the errors are
//! (recorded 2026-12-26). It is written into the query before the engine's SQL
//! is made, with the binds and variables filled in.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use crate::walk::VisitMut;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, Ident, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement,
    TableFactor, TableSample, TableSampleKind, TableSampleMethod, Value, VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::using::new_alias;

/// The values that `UNIFORM` draws from for a percentage: one part in 10^9.
const PARTS: u64 = 1_000_000_000;

/// The largest number of rows that can be asked for.
const MOST_ROWS: u64 = 1_000_000;

/// How the rows are chosen.
enum Choice {
    /// Each row with this many chances in [`PARTS`].
    Part(u64),
    Rows(u64),
}

struct Sample {
    choice: Choice,
    seed: Option<u64>,
    /// `SYSTEM` or `BLOCK`.
    blocks: bool,
}

fn out_of_range(what: &str) -> SfError {
    SfError::new(
        "001817",
        "42601",
        format!("SQL compilation error: \nparameter value out of range: {what}."),
    )
}

fn syntax(found: &dyn std::fmt::Display) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error unexpected '{found}'."),
    )
}

fn fixed_size_without(what: &str) -> SfError {
    SfError::new(
        "002325",
        "42601",
        format!("SQL compilation error: Sampling with a fixed size does not support {what}."),
    )
}

/// The digits of a number literal before and after the point.
fn digits(text: &str) -> Option<(&str, &str)> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let all = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    (all(whole) && all(fraction) && !(whole.is_empty() && fraction.is_empty()))
        .then_some((whole.trim_start_matches('0'), fraction))
}

/// The text of a number literal, also of one under one, which is a `CAST` by
/// now (`query.rs`).
fn number_text(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::Number(text, _) => Some(text),
            _ => None,
        },
        Expr::Cast { expr, .. } => number_text(expr),
        _ => None,
    }
}

/// The error for a size that is no number.
fn no_number(expr: &Expr) -> SfError {
    match expr {
        Expr::Value(_) | Expr::UnaryOp { .. } | Expr::BinaryOp { .. } => syntax(expr),
        // A call, also one that snowmock wrote, such as for `GETVARIABLE`.
        _ => SfError::not_supported("a SAMPLE size that isn't a number"),
    }
}

fn percentage(expr: &Expr) -> SfResult<Choice> {
    let Some((whole, fraction)) = number_text(expr).and_then(digits) else {
        return Err(no_number(expr));
    };
    let range = || out_of_range("sample percentage. Must be between 0 and 100");
    let whole: u64 = match whole {
        "" => 0,
        whole => whole.parse().map_err(|_| range())?,
    };
    let beyond = fraction.bytes().any(|b| b != b'0');
    if whole > 100 || (whole == 100 && beyond) {
        return Err(range());
    }
    // Seven places of a percent are one part in 10^9.
    let places: String = fraction.chars().chain("0000000".chars()).take(7).collect();
    let places: u64 = places
        .parse()
        .map_err(|_| SfError::internal("digits that are no number"))?;
    Ok(Choice::Part(whole * (PARTS / 100) + places))
}

fn row_count(expr: &Expr) -> SfResult<Choice> {
    let Some((whole, _)) = number_text(expr).and_then(digits) else {
        return Err(no_number(expr));
    };
    let count = match whole {
        "" => Some(0),
        whole => whole.parse().ok(),
    };
    match count.filter(|count| *count <= MOST_ROWS) {
        Some(count) => Ok(Choice::Rows(count)),
        None => Err(out_of_range(
            "size of fixed sample. Must be between 0 and 1,000,000",
        )),
    }
}

fn read(sample: &TableSample) -> SfResult<Sample> {
    let unsupported = || SfError::not_supported("this form of SAMPLE");
    if sample.bucket.is_some() || sample.offset.is_some() {
        return Err(unsupported());
    }
    let Some(quantity) = &sample.quantity else {
        return Err(unsupported());
    };
    if !quantity.parenthesized {
        return Err(syntax(&quantity.value));
    }
    let blocks = matches!(
        sample.name,
        Some(TableSampleMethod::System | TableSampleMethod::Block)
    );
    let choice = match &quantity.unit {
        None => percentage(&quantity.value)?,
        Some(sqlparser::ast::TableSampleUnit::Rows) => row_count(&quantity.value)?,
        Some(unit) => return Err(syntax(unit)),
    };
    let seed = match &sample.seed {
        None => None,
        Some(seed) => {
            let Value::Number(text, _) = &seed.value.value else {
                return Err(syntax(&seed.value));
            };
            if text.contains(['.', 'e', 'E']) {
                return Err(SfError::new(
                    "001007",
                    "22023",
                    "SQL compilation error:\ninvalid type [non-integer] for parameter 'seed'",
                ));
            }
            let seed = text.parse().ok().filter(|seed| *seed <= 0x7FFF_FFFF);
            let range = "seed. Must be between 0 and 2,147,483,647";
            Some(seed.ok_or_else(|| out_of_range(range))?)
        }
    };
    if matches!(choice, Choice::Rows(_)) {
        if blocks {
            return Err(fixed_size_without("using block sampling method"));
        }
        if seed.is_some() {
            return Err(fixed_size_without("setting a seed"));
        }
    }
    Ok(Sample {
        choice,
        seed,
        blocks,
    })
}

/// `SELECT * FROM <factor>` with the rows that `sample` chooses.
fn sampled(factor: TableFactor, sample: &Sample) -> SfResult<Query> {
    let random = match sample.seed {
        Some(seed) => format!("RANDOM({seed})"),
        None => "RANDOM()".to_string(),
    };
    let rest = match sample.choice {
        Choice::Part(parts) => {
            format!("WHERE uniform(0, {}, {random}) < {parts}", PARTS - 1)
        }
        Choice::Rows(rows) => format!("ORDER BY random() LIMIT {rows}"),
    };
    // The functions in lower case, as the names of a statement are by now.
    let sql = format!("SELECT * FROM t {}", rest.replace("RANDOM(", "random("));
    let parsed = Parser::parse_sql(&SnowflakeDialect {}, &sql).ok();
    let Some(Statement::Query(mut query)) = parsed.and_then(|mut all| all.pop()) else {
        return Err(SfError::internal("a SAMPLE template that is no query"));
    };
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(SfError::internal("a SAMPLE template that is no SELECT"));
    };
    let [from] = select.from.as_mut_slice() else {
        return Err(SfError::internal("a SAMPLE template without a FROM"));
    };
    from.relation = factor;
    Ok(*query)
}

/// The name of two or more parts that the only table of `query` is written
/// with, if it is sampled and has no alias.
///
/// The subquery in its place is known by the last part only, so longer names of
/// its columns are shortened. With any other table in the query, the short name
/// could mean that one instead.
fn only_table(query: &Query) -> Option<Vec<String>> {
    #[derive(Default)]
    struct Tables {
        count: usize,
        sampled: Option<Vec<String>>,
    }
    impl sqlparser::ast::Visitor for Tables {
        type Break = ();

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            self.count += 1;
            if let TableFactor::Table {
                name,
                alias: None,
                sample: Some(_),
                ..
            } = factor
            {
                let parts = name.0.iter();
                self.sampled = parts
                    .map(|part| part.as_ident().map(|id| id.value.clone()))
                    .collect();
            }
            ControlFlow::Continue(())
        }
    }
    let mut tables = Tables::default();
    let _ = crate::walk::Visit::visit(query, &mut tables);
    let alone = tables.count == 1;
    tables.sampled.filter(|parts| alone && parts.len() > 1)
}

/// Whether `qualifier` is two or more of the last parts of `table`.
fn names(table: &[String], qualifier: &[Ident]) -> bool {
    qualifier.len() > 1
        && qualifier.len() <= table.len()
        && table[table.len() - qualifier.len()..]
            .iter()
            .eq(qualifier.iter().map(|id| &id.value))
}

/// Writes `schema.table.column` and `schema.table.*` of the table as
/// `table.column` and `table.*`.
struct Shorten(Vec<String>);

impl VisitorMut for Shorten {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::CompoundIdentifier(ids) = expr
            && let Some((_, qualifier)) = ids.split_last()
            && names(&self.0, qualifier)
        {
            ids.drain(..ids.len() - 2);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        for item in &mut select.projection {
            if let SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) = item
                && let Some(ids) = name
                    .0
                    .iter()
                    .map(|part| part.as_ident().cloned())
                    .collect::<Option<Vec<_>>>()
                && names(&self.0, &ids)
            {
                name.0.drain(..name.0.len() - 1);
            }
        }
        ControlFlow::Continue(())
    }
}

struct Rewrite<'a> {
    /// The names of the statement's `WITH` queries.
    ctes: &'a BTreeSet<String>,
    failed: Option<SfError>,
}

impl Rewrite<'_> {
    fn factor(&self, factor: &mut TableFactor) -> SfResult<()> {
        let (TableFactor::Table { sample, .. } | TableFactor::Derived { sample, .. }) = factor
        else {
            return Ok(());
        };
        let Some(
            TableSampleKind::BeforeTableAlias(written) | TableSampleKind::AfterTableAlias(written),
        ) = sample.take()
        else {
            return Ok(());
        };
        let sample = read(&written)?;
        // A table can be sampled in every way; a view, a subquery and a
        // `WITH` query only row by row and without a seed.
        let stored = match factor {
            TableFactor::Table { name, .. } => !matches!(
                name.0.as_slice(),
                [one] if one.as_ident().is_some_and(|id| self.ctes.contains(&id.value))
            ),
            _ => false,
        };
        if !stored && (sample.blocks || sample.seed.is_some()) {
            return Err(SfError::new(
                "002089",
                "42601",
                "SQL compilation error:\nSAMPLE clause on views only supports row wise sampling \
                 without seed.",
            ));
        }
        let alias = match factor {
            TableFactor::Table { alias, name, .. } => alias.take().or_else(|| {
                let last = name.0.last().and_then(|part| part.as_ident());
                last.map(|id| new_alias(&id.value))
            }),
            TableFactor::Derived { alias, .. } => alias.take(),
            _ => None,
        };
        let source = std::mem::replace(factor, crate::pivot::empty_table());
        *factor = TableFactor::Derived {
            lateral: false,
            subquery: Box::new(sampled(source, &sample)?),
            alias,
            sample: None,
        };
        Ok(())
    }
}

impl VisitorMut for Rewrite<'_> {
    type Break = ();

    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        match self.factor(factor) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => {
                self.failed = Some(error);
                ControlFlow::Break(())
            }
        }
    }
}

/// Writes the samples of `query` as subqueries.
///
/// # Errors
/// `001003`, `001007`, `001817`, `002089` and `002325`, as Snowflake has them.
pub(crate) fn rewrite(query: &mut Query, ctes: &BTreeSet<String>) -> SfResult<()> {
    let only = only_table(query);
    let mut rewrite = Rewrite { ctes, failed: None };
    let _ = VisitMut::visit(query, &mut rewrite);
    if let Some(table) = only {
        let _ = VisitMut::visit(query, &mut Shorten(table));
    }
    rewrite.failed.map_or(Ok(()), Err)
}

/// Writes every sampled `TABLE(...)` of a `FROM` as `(SELECT * FROM TABLE(...))`,
/// which the parser can read a `SAMPLE` after. The text stays as typed, so a view
/// keeps it: the added tokens stand where `TABLE` and its `)` do.
pub(crate) fn wrap_table_functions(tokens: &mut Vec<TokenWithSpan>) {
    let word = |token: &Token, text: &str| {
        matches!(token, Token::Word(w)
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(text))
    };
    let sampled = |token: &Token| word(token, "sample") || word(token, "tablesample");
    // Most statements have none.
    if !tokens.iter().any(|t| sampled(&t.token)) {
        return;
    }
    // The tokens that are no space or comment.
    let shown: Vec<usize> = (0..tokens.len())
        .filter(|at| !matches!(tokens[*at].token, Token::Whitespace(_)))
        .collect();
    let token = |at: usize| shown.get(at).map(|at| &tokens[*at].token);
    let is_word = |at: usize, text: &str| token(at).is_some_and(|t| word(t, text));
    // Whether a sample clause starts at `at`: `SAMPLE [method] (size`. Without
    // the size, `sample` is a name, such as an alias or a column.
    let clause = |at: usize| {
        if !token(at).is_some_and(sampled) {
            return false;
        }
        let methods = ["bernoulli", "row", "system", "block"];
        let open = at + 1 + usize::from(methods.iter().any(|m| is_word(at + 1, m)));
        token(open) == Some(&Token::LParen)
            && matches!(
                token(open + 1),
                Some(Token::Number(..) | Token::Placeholder(_) | Token::Colon)
            )
    };
    // The `)` that closes the `(` at `open`.
    let closing = |open: usize| {
        let mut depth = 0_usize;
        (open..shown.len()).find(|at| {
            match token(*at) {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen) => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0
        })
    };
    let mut places = Vec::new();
    for at in 1..shown.len() {
        let listed = ["from", "join", "using"].iter().any(|w| is_word(at - 1, w))
            || token(at - 1) == Some(&Token::Comma);
        if !(listed && is_word(at, "table") && token(at + 1) == Some(&Token::LParen)) {
            continue;
        }
        let Some(end) = closing(at + 1) else {
            continue;
        };
        // An alias, with or without `AS` and the names of its columns.
        let mut next = end + 1;
        if is_word(next, "as") {
            next += 1;
        }
        if !clause(next) && matches!(token(next), Some(Token::Word(_))) {
            next += 1;
            if token(next) == Some(&Token::LParen) {
                next = closing(next).map_or(next, |end| end + 1);
            }
        }
        if clause(next) {
            places.push((shown[at], true));
            places.push((shown[end] + 1, false));
        }
    }
    // From the back, so that the places before stay.
    places.sort_unstable();
    for (place, opens) in places.into_iter().rev() {
        // Every added token stands where `TABLE` does, which [`is_wrapper`] reads.
        let (text, span) = if opens {
            ("(SELECT * FROM ", tokens[place].span)
        } else {
            (")", tokens[place - 1].span)
        };
        let Ok(added) = Tokenizer::new(&SnowflakeDialect {}, text).tokenize() else {
            continue;
        };
        let added = added.into_iter().map(|token| TokenWithSpan { token, span });
        tokens.splice(place..place, added);
    }
}

/// The `SELECT` in `factor`, if it is a sampled `TABLE(GENERATOR(…))` as
/// [`wrap_table_functions`] writes it. A user's subquery of one is `001080`.
pub(crate) fn is_wrapper(factor: &TableFactor) -> Option<&Select> {
    let TableFactor::Derived {
        subquery,
        sample: Some(_),
        ..
    } = factor
    else {
        return None;
    };
    let SetExpr::Select(select) = subquery.body.as_ref() else {
        return None;
    };
    let [from] = select.from.as_slice() else {
        return None;
    };
    // In a statement as typed, `*` can't stand where its `SELECT` does.
    let marked = matches!(select.projection.as_slice(), [SelectItem::Wildcard(options)]
        if options.wildcard_token.0.span.start == select.select_token.0.span.start
            && select.select_token.0.span.start.line > 0);
    (marked && crate::aggregates::is_generator(&from.relation)).then_some(select)
}

/// Whether `tree` samples rows, which gives others each time.
pub(crate) fn is_in(tree: &impl crate::walk::Visit) -> bool {
    struct Has;
    impl sqlparser::ast::Visitor for Has {
        type Break = ();

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            match factor {
                TableFactor::Table {
                    sample: Some(_), ..
                }
                | TableFactor::Derived {
                    sample: Some(_), ..
                } => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }
    }
    tree.visit(&mut Has).is_break()
}
