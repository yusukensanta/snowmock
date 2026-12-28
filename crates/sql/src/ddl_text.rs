//! Pieces of the text that `GET_DDL` writes, from what a statement stored.

use sqlparser::ast::{
    BinaryOperator, CastKind, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
    UnaryOperator, Value,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

/// What follows the `AS` of a `CREATE VIEW`, as written, with the `;` that
/// ends it. `None` when the text has no such word.
#[must_use]
pub fn view_tail(statement: &str) -> Option<String> {
    let dialect = SnowflakeDialect {};
    let tokens = Tokenizer::new(&dialect, statement)
        .tokenize_with_location()
        .ok()?;
    let mut depth = 0_usize;
    let at = tokens.iter().find(|t| match &t.token {
        Token::LParen => {
            depth += 1;
            false
        }
        Token::RParen => {
            depth = depth.saturating_sub(1);
            false
        }
        Token::Word(w) => {
            depth == 0 && w.quote_style.is_none() && w.value.eq_ignore_ascii_case("AS")
        }
        _ => false,
    })?;
    let from = offset(statement, at.span.end.line, at.span.end.column)?;
    let mut tail = statement.get(from..)?.trim_end().to_string();
    let last = Tokenizer::new(&dialect, &tail).tokenize().ok();
    match last.as_ref().and_then(|tokens| tokens.last()) {
        Some(Token::SemiColon) => {}
        Some(Token::Whitespace(Whitespace::SingleLineComment { .. })) => tail.push_str("\n;"),
        _ => tail.push(';'),
    }
    Some(tail)
}

/// The `COMMENT = '…'` before the `AS` of a view's definition, which the
/// catalog keeps with the query when it follows the column list.
#[must_use]
pub fn view_head_comment(definition: &str) -> Option<String> {
    let tokens = Tokenizer::new(&SnowflakeDialect {}, definition)
        .tokenize()
        .ok()?;
    let mut tokens = tokens.iter().filter(|t| !matches!(t, Token::Whitespace(_)));
    let mut depth = 0_usize;
    while let Some(token) = tokens.next() {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(w) if depth == 0 && w.value.eq_ignore_ascii_case("AS") => break,
            Token::Word(w) if depth == 0 && w.value.eq_ignore_ascii_case("COMMENT") => {
                if tokens.next() == Some(&Token::Eq)
                    && let Some(Token::SingleQuotedString(text)) = tokens.next()
                {
                    return Some(text.clone());
                }
            }
            _ => {}
        }
    }
    None
}

/// The byte where the character at `line` and `column` (from 1) is.
fn offset(text: &str, line: u64, column: u64) -> Option<usize> {
    let mut start = 0;
    for _ in 1..line {
        start += text.get(start..)?.find('\n')? + 1;
    }
    let rest = text.get(start..)?;
    let column = usize::try_from(column.checked_sub(1)?).ok()?;
    let within = rest.char_indices().nth(column).map_or(rest.len(), |c| c.0);
    Some(start + within)
}

/// A column's `DEFAULT` as Snowflake writes it, for the forms that are
/// recorded; any other expression stays as it was stored.
#[must_use]
pub fn ddl_default(stored: &str) -> String {
    let dialect = SnowflakeDialect {};
    let parsed = Parser::new(&dialect)
        .try_with_sql(stored)
        .and_then(|mut p| p.parse_expr());
    parsed
        .ok()
        .and_then(|e| written(&e))
        // A form that nests too deep to be read again isn't used.
        .filter(|text| crate::limits::parse_expr(text).is_ok())
        .unwrap_or_else(|| stored.to_string())
}

/// A string literal with the escapes that Snowflake writes: in a comment a
/// line break and a tab too.
#[must_use]
pub fn quoted_comment(text: &str) -> String {
    let text = text
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\t', "\\t");
    format!("'{}'", text.replace('\'', "''"))
}

fn written(expr: &Expr) -> Option<String> {
    Some(match expr {
        Expr::Value(v) => match &v.value {
            Value::Number(n, _) => number(n)?,
            Value::SingleQuotedString(s) => {
                format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
            }
            Value::Boolean(b) => b.to_string().to_uppercase(),
            _ => return None,
        },
        // Brackets around the whole expression go.
        Expr::Nested(inner) => written(inner)?,
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Value(_) => format!("-{}", written(expr)?),
            _ => return None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => format!("NOT({})", written(expr)?),
        Expr::BinaryOp { left, op, right } => {
            format!("{} {op} {}", operand(left, op)?, operand(right, op)?)
        }
        Expr::Function(f) => call(f)?,
        Expr::Identifier(id) if id.quote_style.is_none() => {
            let word = id.value.to_ascii_uppercase();
            matches!(
                word.as_str(),
                "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_USER"
            )
            .then(|| format!("{word}()"))?
        }
        Expr::CompoundIdentifier(parts) => {
            let last = parts.last()?;
            if !last.value.eq_ignore_ascii_case("nextval")
                || parts.iter().any(|p| p.quote_style.is_some())
            {
                return None;
            }
            let parts: Vec<String> = parts.iter().map(|p| p.value.to_uppercase()).collect();
            parts.join(".")
        }
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr,
            data_type,
            ..
        } => {
            let mut ty = data_type.to_string().to_uppercase();
            // Recorded with its precision, and under its first name.
            if ty == "TIMESTAMP_NTZ" {
                ty.push_str("(9)");
            } else if ty == "STRING" || ty == "TEXT" {
                ty = "VARCHAR".into();
            }
            let inner = written(expr)?;
            if ty == "VARCHAR" && is_string(expr) {
                inner
            } else {
                format!("CAST({inner} AS {ty})")
            }
        }
        _ => return None,
    })
}

/// Whether an expression is a string by its form.
fn is_string(expr: &Expr) -> bool {
    match expr {
        Expr::Value(v) => matches!(v.value, Value::SingleQuotedString(_)),
        Expr::Nested(inner) => is_string(inner),
        Expr::BinaryOp { op, .. } => *op == BinaryOperator::StringConcat,
        _ => false,
    }
}

/// An operand of `parent`: a call gets brackets, so does another operation but
/// for a chain of `||`, and brackets that were written stay.
fn operand(expr: &Expr, parent: &BinaryOperator) -> Option<String> {
    Some(match expr {
        Expr::Nested(inner) => format!("({})", written(inner)?),
        Expr::BinaryOp { op, .. }
            if *op != BinaryOperator::StringConcat || *parent != BinaryOperator::StringConcat =>
        {
            format!("({})", written(expr)?)
        }
        Expr::Function(_) => format!("({})", written(expr)?),
        _ => written(expr)?,
    })
}

/// A call of a function, under the name and in the form that Snowflake writes
/// it in (recorded).
fn call(f: &Function) -> Option<String> {
    let name = f.name.to_string().to_ascii_uppercase();
    if f.over.is_some() || f.filter.is_some() || name.contains('"') {
        return None;
    }
    let exprs = match &f.args {
        FunctionArguments::None => Vec::new(),
        FunctionArguments::List(list) if list.clauses.is_empty() => list
            .args
            .iter()
            .map(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    let args = exprs
        .iter()
        .map(|e| written(e))
        .collect::<Option<Vec<_>>>()?;
    let plain = |name: &str| Some(format!("{name}({})", args.join(", ")));
    let of_string = exprs.first().is_some_and(|e| is_string(e));
    // A conversion with only a value is a cast.
    let cast = |ty: &str| match args.as_slice() {
        // Of a string to a string there is nothing left.
        [value] if ty == "VARCHAR" && of_string => Some(value.clone()),
        [value] => Some(format!("CAST({value} AS {ty})")),
        _ => None,
    };
    // A number is read by these functions as a cast doesn't read it.
    let cast_string = |ty: &str| if of_string { cast(ty) } else { None };
    match (name.as_str(), args.as_slice()) {
        ("COALESCE", [first @ .., last]) if (1..32).contains(&first.len()) => Some(
            first
                .iter()
                .rev()
                .fold(last.clone(), |rest, arg| format!("IFNULL({arg}, {rest})")),
        ),
        // Only a literal is recorded as what is tested.
        ("NVL2", [test, then, otherwise]) if test.parse::<f64>().is_ok() => {
            Some(format!("IFF({test} IS NOT NULL, {then}, {otherwise})"))
        }
        ("TO_NUMBER" | "TO_DECIMAL", _) => plain("TO_NUMBER"),
        ("TO_DATE" | "TO_CHAR", [_, _]) => plain(&name),
        ("TO_DATE", _) => cast_string("DATE"),
        ("TO_CHAR" | "TO_VARCHAR", _) => cast("VARCHAR"),
        ("TO_TIME", _) => cast_string("TIME(9)"),
        ("TO_TIMESTAMP" | "TO_TIMESTAMP_NTZ", _) => cast_string("TIMESTAMP_NTZ(9)"),
        ("TO_DOUBLE", _) => cast("FLOAT"),
        ("TO_BOOLEAN", _) => cast("BOOLEAN"),
        ("TO_VARIANT", _) => cast("VARIANT"),
        // The other conversions and `NVL2` of more than a literal aren't
        // recorded.
        ("NVL2", _) => None,
        (other, _) if other.starts_with("TO_") => None,
        _ => plain(&name),
    }
}

/// A number without leading zeros; one with an exponent when it is whole.
fn number(n: &str) -> Option<String> {
    if n.contains(['e', 'E']) {
        let value: f64 = n.parse().ok()?;
        return (value.fract() == 0.0 && value.abs() < 1e15).then(|| format!("{value:.0}"));
    }
    let trimmed = n.trim_start_matches('0');
    Some(if trimmed.is_empty() || trimmed.starts_with('.') {
        format!("0{trimmed}")
    } else {
        trimmed.to_string()
    })
}
