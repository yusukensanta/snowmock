//! `CLUSTER BY` and the other settings of a table that snowmock keeps and
//! shows and does nothing with (issue #451).

use std::ops::ControlFlow;

use crate::walk::visit_expressions;
use sqlparser::ast::{Expr, FunctionArg, FunctionArgExpr, FunctionArguments};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer};

use crate::generic::{Cursor, name};
use crate::{Compiled, TableChange, names};

/// The settings that a `CREATE TABLE` gives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableOptions {
    /// `CLUSTER BY (...)`.
    pub cluster_by: Option<ClusterKey>,
    /// `DATA_RETENTION_TIME_IN_DAYS = <n>`.
    pub retention_days: Option<u64>,
    /// `CHANGE_TRACKING`, when written.
    pub change_tracking: Option<bool>,
    /// `ENABLE_SCHEMA_EVOLUTION = TRUE`.
    pub schema_evolution: bool,
}

/// A clustering key, with what has to be checked against the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterKey {
    /// As Snowflake shows it: `LINEAR` and the brackets as written.
    pub text: String,
    /// Whether the `LINEAR` of the text was written.
    pub linear_written: bool,
    /// The names it reads.
    pub columns: Vec<KeyColumn>,
    /// Those of its expressions that are a column and nothing else.
    pub plain: Vec<String>,
    /// The first expression that can't be a key, as Snowflake names it.
    pub invalid: Option<String>,
}

/// A name that a clustering key reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyColumn {
    /// Canonical.
    pub name: String,
    /// Its line, from 1.
    pub line: u64,
    /// Its position in the line, from 0.
    pub position: u64,
    /// It can be the word for a part of a date instead: then it need not be a
    /// column.
    pub part: bool,
}

/// The words that functions take for a part of a date.
const DATE_PARTS: &[&str] = &[
    "D",
    "DAY",
    "DAYOFWEEK",
    "DAYOFYEAR",
    "DD",
    "DY",
    "HH",
    "HOUR",
    "MI",
    "MICROSECOND",
    "MILLISECOND",
    "MINUTE",
    "MM",
    "MON",
    "MONTH",
    "MS",
    "NANOSECOND",
    "NS",
    "Q",
    "QTR",
    "QUARTER",
    "SECOND",
    "SS",
    "US",
    "WEEK",
    "WK",
    "YEAR",
    "YY",
    "YYYY",
];

/// Functions whose result differs from row to row or sums rows up.
const NO_KEY: &[&str] = &[
    "ANY_VALUE",
    "AVG",
    "COUNT",
    "LISTAGG",
    "MAX",
    "MEDIAN",
    "MIN",
    "RANDOM",
    "SUM",
    "UUID_STRING",
];

/// `ALTER TABLE … CLUSTER BY`, which sqlparser reads without the word
/// `LINEAR` only, and `SET` or `UNSET DATA_RETENTION_TIME_IN_DAYS`, after
/// `ALTER`; `None` for any other statement.
pub(crate) fn alter_table(c: &Cursor<'_>) -> Option<Compiled> {
    let mut c = c.clone();
    if !c.eat(&["TABLE"]) {
        return None;
    }
    let if_exists = c.eat(&["IF", "EXISTS"]);
    let table = name(&mut c, 3).ok()?;
    let change = if c.word_at(0).as_deref() == Some("CLUSTER") {
        // As written: rebuilt from its tokens, a string would lose its escapes.
        let (line, position) = c.location();
        let sql = c.written_text();
        let mut parser = Parser::new(&SnowflakeDialect {}).try_with_sql(&sql).ok()?;
        parser
            .expect_keywords(&[Keyword::CLUSTER, Keyword::BY])
            .ok()?;
        // `LINEAR (...)` parses as a call, a list in brackets doesn't.
        let exprs = if parser.consume_token(&Token::LParen) {
            let exprs = parser.parse_comma_separated(Parser::parse_expr).ok()?;
            parser.expect_token(&Token::RParen).ok()?;
            exprs
        } else {
            vec![parser.parse_expr().ok()?]
        };
        let _ = parser.consume_token(&Token::SemiColon);
        (parser.peek_token().token == Token::EOF).then_some(())?;
        let mut found = key(&sql, &exprs)?;
        // Where the names are in the statement.
        for column in &mut found.columns {
            if column.line == 1 {
                column.position += position;
            }
            column.line += line - 1;
        }
        TableChange::ClusterBy(found)
    } else {
        let change = if c.eat(&["UNSET", "DATA_RETENTION_TIME_IN_DAYS"]) {
            TableChange::SetRetention(None)
        } else if c.eat(&["SET", "DATA_RETENTION_TIME_IN_DAYS"]) {
            if c.next() != Some(&Token::Eq) {
                return None;
            }
            let Some(Token::Number(days, _)) = c.next() else {
                return None;
            };
            TableChange::SetRetention(Some(days.parse().ok()?))
        } else {
            return None;
        };
        c.done().then_some(change)?
    };
    Some(Compiled::AlterTable {
        name: table,
        if_exists,
        changes: vec![change],
    })
}

/// The key of `exprs`, the expressions of the `CLUSTER BY` in `sql`. `None`
/// when its text isn't found.
pub(crate) fn key(sql: &str, exprs: &[Expr]) -> Option<ClusterKey> {
    // `LINEAR(a, b)` parses as a call.
    let listed: Vec<&Expr> = match exprs {
        [Expr::Function(f)] if f.name.to_string().eq_ignore_ascii_case("linear") => {
            arguments(&f.args)
        }
        _ => exprs.iter().collect(),
    };
    let mut out = ClusterKey {
        text: written(sql)?,
        linear_written: find(sql)?.linear.is_some(),
        columns: Vec::new(),
        plain: Vec::new(),
        invalid: None,
    };
    for expr in listed {
        if let Expr::Identifier(ident) = expr {
            out.plain.push(names::canon(ident));
        }
        // The arguments of functions that can name a part of a date.
        let mut parts: Vec<Location> = Vec::new();
        let _: ControlFlow<()> = visit_expressions(expr, |e| {
            match e {
                Expr::Function(f) => {
                    let name = f.name.to_string().to_ascii_uppercase();
                    if NO_KEY.contains(&name.as_str()) && out.invalid.is_none() {
                        out.invalid = Some(match expr {
                            Expr::Function(_) => expr.to_string().to_uppercase(),
                            _ => format!("({expr})"),
                        });
                    }
                    parts.extend(arguments(&f.args).into_iter().filter_map(|a| {
                        match a {
                            Expr::Identifier(part) if part.quote_style.is_none() => DATE_PARTS
                                .contains(&part.value.to_ascii_uppercase().as_str())
                                .then_some(part.span.start),
                            _ => None,
                        }
                    }));
                }
                Expr::Identifier(ident) => {
                    let at = ident.span.start;
                    out.columns.push(KeyColumn {
                        name: names::canon(ident),
                        line: at.line,
                        position: at.column.saturating_sub(1),
                        part: parts.contains(&at),
                    });
                }
                _ => {}
            }
            ControlFlow::Continue(())
        });
    }
    Some(out)
}

fn arguments(args: &FunctionArguments) -> Vec<&Expr> {
    let FunctionArguments::List(list) = args else {
        return Vec::new();
    };
    list.args
        .iter()
        .filter_map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
            _ => None,
        })
        .collect()
}

/// `LINEAR(...)` with the text between the brackets of `CLUSTER BY` as it was
/// written, or from the word `LINEAR` on when that was written (recorded
/// 2026-12-26).
pub(crate) fn written(sql: &str) -> Option<String> {
    let found = find(sql)?;
    Some(match found.linear {
        Some((at, _)) => sql[at..found.end].to_string(),
        None => format!("LINEAR{}", &sql[found.open..found.end]),
    })
}

/// `sql` with blanks in the place of the `LINEAR` of its `CLUSTER BY`, which
/// sqlparser doesn't read there. `None` when it has none.
pub(crate) fn without_linear(sql: &str) -> Option<String> {
    let (start, end) = find(sql)?.linear?;
    let blanks = " ".repeat(end - start);
    Some(format!("{}{blanks}{}", &sql[..start], &sql[end..]))
}

/// Where the parts of the first `CLUSTER BY` outside brackets are, as byte
/// offsets.
struct Found {
    linear: Option<(usize, usize)>,
    open: usize,
    end: usize,
}

fn find(sql: &str) -> Option<Found> {
    let tokens = Tokenizer::new(&SnowflakeDialect {}, sql)
        .tokenize_with_location()
        .ok()?;
    let lines: Vec<usize> = std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let offset = |at: Location| {
        let line = *lines.get(usize::try_from(at.line).ok()?.checked_sub(1)?)?;
        let column = usize::try_from(at.column).ok()?.checked_sub(1)?;
        let rest = &sql[line..];
        Some(
            line + rest
                .char_indices()
                .nth(column)
                .map_or(rest.len(), |(i, _)| i),
        )
    };
    let mut tokens = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)));
    let is = |t: &TokenWithSpan, word: &str| matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word));
    let mut depth = 0_usize;
    loop {
        let token = tokens.next()?;
        match token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && is(token, "CLUSTER") && tokens.next().is_some_and(|t| is(t, "BY")) {
            break;
        }
    }
    let mut first = tokens.next()?;
    let mut linear = None;
    if is(first, "LINEAR") {
        linear = Some((offset(first.span.start)?, offset(first.span.end)?));
        first = tokens.next()?;
    }
    let open = first.span.start;
    let mut depth = 0_usize;
    let mut token = first;
    loop {
        match token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.checked_sub(1)?,
            _ => {}
        }
        if depth == 0 {
            break;
        }
        token = tokens.next()?;
    }
    Some(Found {
        linear,
        open: offset(open)?,
        end: offset(token.span.end)?,
    })
}
