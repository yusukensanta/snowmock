//! `FROM <table> RESAMPLE (USING …)` (#1463): the rows of the source and one for
//! each step between them that no row has.
//!
//! The parser doesn't know the clause, so [`take`] writes it as an `UNPIVOT`
//! of a name of its own, which the parser does know, and [`rewrite`] replaces
//! that with a subquery over the columns of the source, as `unpivot.rs` does.
//! The rows are made by `snowmock_resample` (`snowmock_exec`).

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    Expr, ExprWithAlias, Query, Select, SelectItem, SetExpr, TableFactor, Value, WindowType,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::generic::RESERVED_WORDS;
use crate::pivot::{call_of, empty_table, item, number_outputs, rename, set_arguments, template};
use crate::query::{canon_ident, column_name};
use crate::using::quoted;

/// The value of the `UNPIVOT` that stands for the clause.
const MARK: &str = "__SNOWMOCK_RESAMPLE";

/// What stands for the metadata functions in the `IN` of the `UNPIVOT`.
const BUCKET_START: &str = "__SNOWMOCK_BUCKET_START";
const IS_GENERATED: &str = "__SNOWMOCK_IS_GENERATED";

/// The name of the added value in the subquery, NULL in a row of the source.
const GAP: &str = "__SNOWMOCK_GAP";

/// The value of the row before in the partition, and of the row behind.
const PREVIOUS: &str = "__SNOWMOCK_PREVIOUS";
const NEXT: &str = "__SNOWMOCK_NEXT";

/// The smallest and the largest value of the partition.
const LOWEST: &str = "__SNOWMOCK_LOWEST";
const HIGHEST: &str = "__SNOWMOCK_HIGHEST";
/// The smallest value of all partitions.
const ANCHOR: &str = "__SNOWMOCK_ANCHOR";

fn syntax(found: &dyn std::fmt::Display) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error unexpected '{found}'."),
    )
}

fn invalid_identifier(name: &str) -> SfError {
    SfError::new(
        "000904",
        "42000",
        format!("SQL compilation error:\ninvalid identifier '{name}'"),
    )
}

/// The tokens of a clause, without spaces and comments.
struct Reader<'a> {
    tokens: &'a [TokenWithSpan],
    /// Where the next one is looked for.
    at: usize,
}

impl<'a> Reader<'a> {
    fn peek(&self) -> (usize, &'a Token) {
        let mut at = self.at;
        while let Some(token) = self.tokens.get(at) {
            if !matches!(token.token, Token::Whitespace(_)) {
                return (at, &token.token);
            }
            at += 1;
        }
        (at, &Token::EOF)
    }

    fn next(&mut self) -> &'a Token {
        let (at, token) = self.peek();
        self.at = at + 1;
        token
    }

    fn eat(&mut self, word: &str) -> bool {
        let found = is_word(self.peek().1, word);
        if found {
            self.next();
        }
        found
    }

    fn expect(&mut self, word: &str) -> SfResult<()> {
        if self.eat(word) {
            Ok(())
        } else {
            Err(syntax(self.peek().1))
        }
    }

    /// The tokens up to a `,` or `)` of this level, or `METADATA_COLUMNS`.
    fn expression(&mut self) -> SfResult<&'a [TokenWithSpan]> {
        let start = self.peek().0;
        let mut depth = 0_usize;
        loop {
            let (at, token) = self.peek();
            match token {
                Token::LParen => depth += 1,
                Token::RParen if depth > 0 => depth -= 1,
                Token::RParen | Token::Comma if depth == 0 => break,
                Token::EOF | Token::SemiColon => return Err(syntax(token)),
                token if depth == 0 && is_word(token, "metadata_columns") => break,
                // The list it is written into would take an alias.
                token if depth == 0 && is_word(token, "as") => return Err(syntax(token)),
                _ => {}
            }
            self.at = at + 1;
        }
        if self.at <= start {
            return Err(syntax(self.peek().1));
        }
        Ok(&self.tokens[start..self.at])
    }
}

fn is_word(token: &Token, word: &str) -> bool {
    matches!(token, Token::Word(w)
        if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
}

/// The increment as the engine's function reads it: `N` and a number, or `I`
/// and the text of an `INTERVAL`.
fn increment(reader: &mut Reader<'_>) -> SfResult<String> {
    if reader.eat("interval") {
        return match reader.next() {
            Token::SingleQuotedString(text) => Ok(format!("I{text}")),
            other => Err(syntax(other)),
        };
    }
    let negative = reader.peek().1 == &Token::Minus;
    if negative {
        reader.next();
    }
    match reader.next() {
        Token::Number(number, false) => Ok(format!("N{}{number}", if negative { "-" } else { "" })),
        other => Err(syntax(other)),
    }
}

/// The column of `USING`, which has no qualifier.
fn using_column(reader: &mut Reader<'_>) -> SfResult<TokenWithSpan> {
    let at = reader.peek().0;
    let Token::Word(word) = reader.next() else {
        return Err(syntax(
            &reader
                .tokens
                .get(at)
                .map_or(Token::EOF, |t| t.token.clone()),
        ));
    };
    if reader.peek().1 == &Token::Period {
        let mut written = word.value.to_ascii_uppercase();
        while reader.peek().1 == &Token::Period {
            reader.next();
            if let Token::Word(part) = reader.next() {
                written = format!("{written}.{}", part.value.to_ascii_uppercase());
            }
        }
        return Err(invalid_identifier(&written));
    }
    Ok(reader.tokens[at].clone())
}

/// `value` as a name in double quotes.
fn quoted_word(value: &str) -> Token {
    Token::Word(sqlparser::tokenizer::Word {
        value: value.to_string(),
        quote_style: Some('"'),
        keyword: sqlparser::keywords::Keyword::NoKeyword,
    })
}

/// The list behind `METADATA_COLUMNS`: what each function is written as, and
/// the name of its column.
fn metadata_columns(reader: &mut Reader<'_>) -> SfResult<Vec<(&'static str, TokenWithSpan)>> {
    let mut found = Vec::new();
    loop {
        let at = reader.peek().0;
        let written = reader.next();
        let Token::Word(name) = written else {
            return Err(syntax(written));
        };
        if reader.peek().1 != &Token::LParen {
            return Err(syntax(&name.value));
        }
        reader.next();
        let upper = name.value.to_ascii_uppercase();
        let (mark, default) = match upper.as_str() {
            "BUCKET_START" => (BUCKET_START, "BUCKET_START"),
            "IS_GENERATED" => (IS_GENERATED, "IS_GENERATED"),
            _ => {
                return Err(SfError::new(
                    "001002",
                    "42000",
                    format!("SQL compilation error:\nsyntax error unexpected '{upper}'."),
                ));
            }
        };
        // Snowflake takes some, and what they do there isn't known.
        if reader.peek().1 != &Token::RParen {
            return Err(SfError::not_supported(format!(
                "an argument of {upper} in METADATA_COLUMNS of RESAMPLE"
            )));
        }
        reader.next();
        let named = reader.eat("as");
        let alias = match reader.peek() {
            (place, Token::Word(word))
                if word.quote_style.is_some()
                    || !RESERVED_WORDS.contains(&word.value.to_ascii_uppercase().as_str()) =>
            {
                reader.next();
                reader.tokens[place].clone()
            }
            (_, other @ Token::Word(_)) => return Err(syntax(other)),
            (_, other) if named => return Err(syntax(other)),
            _ => TokenWithSpan {
                token: quoted_word(default),
                span: reader.tokens[at].span,
            },
        };
        found.push((mark, alias));
        if reader.peek().1 != &Token::Comma {
            return Ok(found);
        }
        reader.next();
    }
}

/// The clause that starts with the word at `at`, as the tokens that stand for
/// it, and where it ends.
fn clause(tokens: &[TokenWithSpan], at: usize) -> SfResult<(Vec<TokenWithSpan>, usize)> {
    let span = tokens[at].span;
    let mut reader = Reader { tokens, at: at + 1 };
    reader.next();
    reader.expect("using")?;
    let column = using_column(&mut reader)?;
    reader.expect("increment")?;
    reader.expect("by")?;
    let increment = increment(&mut reader)?;
    let mut partitions = Vec::new();
    if reader.eat("partition") {
        reader.expect("by")?;
        loop {
            let partition = reader.expression()?;
            // It would be read as a column of a staged file.
            if partition.iter().any(|t| {
                matches!(&t.token, Token::Placeholder(name)
                    if name.strip_prefix('$').is_some_and(|n| n.parse::<u32>().is_ok()))
            }) {
                return Err(SfError::not_supported("$n in PARTITION BY of RESAMPLE"));
            }
            partitions.push(partition);
            if reader.peek().1 != &Token::Comma {
                break;
            }
            reader.next();
        }
    }
    let metadata = if reader.eat("metadata_columns") {
        metadata_columns(&mut reader)?
    } else {
        Vec::new()
    };
    match reader.next() {
        Token::RParen => {}
        other => return Err(syntax(other)),
    }

    let words = |text: &str| {
        Tokenizer::new(&SnowflakeDialect {}, text)
            .tokenize()
            .map_err(|_| SfError::internal("a RESAMPLE template that has no tokens"))
    };
    let placed = |found: Vec<Token>| {
        found
            .into_iter()
            .map(move |token| TokenWithSpan { token, span })
    };
    let spec = quoted_word(&increment);
    let mut out: Vec<TokenWithSpan> =
        placed(words(&format!("UNPIVOT (\"{MARK}\" FOR "))?).collect();
    out.push(TokenWithSpan { token: spec, span });
    out.extend(placed(words(" IN (")?));
    out.push(column);
    for partition in partitions {
        out.extend(placed(vec![Token::Comma]));
        out.extend_from_slice(partition);
    }
    for (mark, alias) in metadata {
        out.extend(placed(vec![Token::Comma, quoted_word(mark)]));
        out.extend(placed(words(" AS ")?));
        out.push(alias);
    }
    out.extend(placed(words("))")?));
    Ok((out, reader.at))
}

/// Where the clauses of a statement are, for [`refused`].
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Taken {
    /// One stands behind a table in brackets.
    behind_bracket: bool,
}

/// The error for a clause that the parser doesn't take where it stands, or
/// `None` if `error` is about something else.
pub(crate) fn refused(error: &str, taken: Option<Taken>) -> Option<SfError> {
    let taken = taken.filter(|_| error.contains("found: UNPIVOT"))?;
    // The parser takes none behind a table function or a name in brackets.
    Some(if taken.behind_bracket {
        SfError::not_supported("RESAMPLE behind these brackets")
    } else {
        syntax(&"RESAMPLE")
    })
}

/// Whether `before` ends with a table in brackets, as `FROM (t)` and `TABLE(…)`
/// do, and `a IN (1)` doesn't.
fn behind_table(before: &[TokenWithSpan]) -> bool {
    let mut tokens = before
        .iter()
        .rev()
        .map(|t| &t.token)
        .filter(|t| !matches!(t, Token::Whitespace(_)));
    if tokens.next() != Some(&Token::RParen) {
        return false;
    }
    let mut depth = 1_usize;
    for token in tokens.by_ref() {
        match token {
            Token::RParen => depth += 1,
            Token::LParen => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            break;
        }
    }
    tokens.next().is_some_and(|token| {
        *token == Token::Comma
            || ["from", "join", "table", "identifier"]
                .iter()
                .any(|word| is_word(token, word))
    })
}

/// Writes each `RESAMPLE` clause of `tokens` as the `UNPIVOT` that stands for it.
///
/// # Errors
/// `001003` for a clause that isn't written as Snowflake takes it, `000904` for
/// a `USING` column with a qualifier.
pub(crate) fn take(tokens: &mut Vec<TokenWithSpan>) -> SfResult<Option<Taken>> {
    let mut taken = None::<Taken>;
    let mut at = 0;
    while at < tokens.len() {
        if is_word(&tokens[at].token, "resample") {
            let mut reader = Reader { tokens, at: at + 1 };
            if reader.next() == &Token::LParen && is_word(reader.next(), "using") {
                let (out, end) = clause(tokens, at)?;
                taken.get_or_insert_default().behind_bracket |= behind_table(&tokens[..at]);
                let length = out.len();
                tokens.splice(at..end, out);
                at += length;
                continue;
            }
        }
        at += 1;
    }
    Ok(taken)
}

/// Whether `factor` is what [`take`] wrote.
pub(crate) fn is_resample(factor: &TableFactor) -> bool {
    matches!(factor, TableFactor::Unpivot { value: Expr::Identifier(value), .. }
        if value.value == MARK)
}

/// One column of the source, and what it is to the clause.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Using,
    Partition,
    Other,
}

/// The metadata function that an item of the list stands for.
fn metadata_of(item: &ExprWithAlias) -> Option<&'static str> {
    let Expr::Identifier(ident) = &item.expr else {
        return None;
    };
    [BUCKET_START, IS_GENERATED]
        .into_iter()
        .find(|mark| ident.value == *mark)
}

/// The column of `USING`, what the rows are partitioned by, and what each column
/// of the source is. `list` is what [`take`] wrote into the `IN` of the `UNPIVOT`.
fn roles(columns: &[String], list: &[ExprWithAlias]) -> SfResult<(usize, Vec<Expr>, Vec<Role>)> {
    let mut roles = vec![Role::Other; columns.len()];
    // The column of the source that `expr` is, `None` for another expression.
    let column_of = |expr: &Expr| -> SfResult<Option<usize>> {
        match expr {
            Expr::Identifier(ident) if ident.quote_style != Some('\'') => {
                let mut ident = ident.clone();
                canon_ident(&mut ident);
                let found = columns
                    .iter()
                    .position(|c| column_name(c) == column_name(&ident.value));
                found
                    .map(Some)
                    .ok_or_else(|| invalid_identifier(column_name(&ident.value)))
            }
            Expr::CompoundIdentifier(parts) => {
                let written: Vec<String> = parts
                    .iter()
                    .map(|part| part.value.to_ascii_uppercase())
                    .collect();
                Err(invalid_identifier(&written.join(".")))
            }
            _ => Ok(None),
        }
    };
    let mut partitions = Vec::new();
    let mut using = None;
    for (at, item) in list.iter().enumerate() {
        let mut expr = &item.expr;
        while let Expr::Nested(nested) = expr {
            expr = nested;
        }
        let found = column_of(expr)?;
        match (at, found) {
            (0, Some(column)) => {
                using = Some(column);
                roles[column] = Role::Using;
            }
            (0, None) => return Err(syntax(expr)),
            (_, Some(column)) => {
                if roles[column] == Role::Other {
                    roles[column] = Role::Partition;
                }
                partitions.push(Expr::Identifier(quoted(&columns[column])));
            }
            // It divides the rows; an added row has none of it.
            (_, None) => partitions.push(item.expr.clone()),
        }
    }
    let Some(using) = using else {
        return Err(SfError::internal("a RESAMPLE without a column"));
    };
    Ok((using, partitions, roles))
}

/// Replaces `factor`, a `RESAMPLE` over a source of `columns`, with the
/// subquery that computes it.
///
/// # Errors
/// `000904` for a column that the source lacks, `002028` for a source with two
/// columns of one name.
pub(crate) fn rewrite(factor: &mut TableFactor, columns: &[String]) -> SfResult<Vec<String>> {
    let TableFactor::Unpivot {
        table,
        name,
        columns: list,
        alias,
        ..
    } = factor
    else {
        return Err(SfError::internal("no RESAMPLE"));
    };
    let increment = name.value.clone();
    let mut output: Vec<String> = columns.iter().map(|c| column_name(c).to_string()).collect();
    for (at, column) in output.iter().enumerate() {
        if output[..at].contains(column) {
            return Err(SfError::new(
                "002028",
                "42601",
                format!("SQL compilation error:\nambiguous column name '{column}'"),
            ));
        }
    }
    let first_of_them = list
        .iter()
        .position(|item| metadata_of(item).is_some())
        .unwrap_or(list.len());
    let (list, metadata) = list.split_at(first_of_them);
    let (using, partitions, roles) = roles(columns, list)?;
    for item in metadata {
        let mut alias = item
            .alias
            .clone()
            .ok_or_else(|| SfError::internal("a metadata column without a name"))?;
        canon_ident(&mut alias);
        output.push(alias.value);
    }
    // Snowflake gives the result no name of the source.
    let mut alias = alias.clone();
    if let Some(alias) = &mut alias {
        rename(alias, &mut output);
    }
    number_outputs(&mut output);

    let mut query = stepped(
        std::mem::replace(table.as_mut(), empty_table()),
        columns,
        using,
        &partitions,
        increment.clone(),
    )?;
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(SfError::internal("a RESAMPLE template that is no SELECT"));
    };
    select.projection = columns
        .iter()
        .zip(&roles)
        .zip(&output)
        .map(|((column, role), name)| {
            let value = Expr::Identifier(quoted(column));
            let function = match role {
                Role::Partition => return Ok(item(value, name)),
                Role::Using => "snowmock_resample_value",
                Role::Other => "snowmock_resample_keep",
            };
            let mut call = call_of(&format!("SELECT {function}(1)"))?;
            set_arguments(&mut call, vec![value, Expr::Identifier(quoted(GAP))]);
            Ok(item(Expr::Function(call), name))
        })
        .collect::<SfResult<_>>()?;
    for (at, asked) in metadata.iter().enumerate() {
        let name = &output[columns.len() + at];
        let gap = Expr::Identifier(quoted(GAP));
        let value = if metadata_of(asked) == Some(IS_GENERATED) {
            Expr::IsNotNull(Box::new(gap))
        } else {
            let mut call = call_of("SELECT snowmock_resample_bucket(1)")?;
            let column = Expr::Identifier(quoted(&columns[using]));
            let increment = Expr::value(Value::SingleQuotedString(increment.clone()));
            set_arguments(&mut call, vec![column, gap, increment]);
            Expr::Function(call)
        };
        select.projection.push(item(value, name));
    }
    *factor = TableFactor::Derived {
        lateral: false,
        subquery: Box::new(query),
        alias,
        sample: None,
    };
    Ok(output)
}

/// Makes `item`, a window function of a template, one of `value` over the
/// partitions, in the order of `value`.
fn over(item: &mut SelectItem, value: &Expr, partitions: &[Expr]) {
    let SelectItem::ExprWithAlias {
        expr: Expr::Function(function),
        ..
    } = item
    else {
        return;
    };
    set_arguments(function, vec![value.clone()]);
    if let Some(WindowType::WindowSpec(spec)) = &mut function.over {
        spec.partition_by = partitions.to_vec();
        for order in &mut spec.order_by {
            order.expr = value.clone();
        }
    }
}

/// The `SELECT` in the `FROM` of `query`, which a template has.
fn inner(query: &mut Query) -> SfResult<&mut Select> {
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(SfError::internal("a RESAMPLE template that is no SELECT"));
    };
    match select.from.first_mut().map(|from| &mut from.relation) {
        Some(TableFactor::Derived { subquery, .. }) => match subquery.body.as_mut() {
            SetExpr::Select(select) => Ok(select),
            _ => Err(SfError::internal("a RESAMPLE template that is no SELECT")),
        },
        _ => Err(SfError::internal("a RESAMPLE template without a subquery")),
    }
}

/// Each row of `source` once for itself, and once more for each value that is to
/// be added behind it, which [`GAP`] holds.
fn stepped(
    source: TableFactor,
    columns: &[String],
    using: usize,
    partitions: &[Expr],
    increment: String,
) -> SfResult<Query> {
    let mut query = template(&format!(
        "SELECT 1 FROM (SELECT *, unnest(snowmock_resample(1)) AS \"{GAP}\" FROM \
         (SELECT 1, lag(k) OVER (ORDER BY k ASC NULLS LAST) AS \"{PREVIOUS}\", \
         lead(k) OVER (ORDER BY k ASC NULLS LAST) AS \"{NEXT}\", \
         first_value(k) OVER (ORDER BY k ASC NULLS LAST) AS \"{LOWEST}\", \
         last_value(k) IGNORE NULLS OVER (ORDER BY k ASC NULLS LAST ROWS BETWEEN \
         UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS \"{HIGHEST}\" FROM t) AS a) AS b"
    ))?;
    let value = Expr::Identifier(quoted(&columns[using]));
    let mut call = call_of("SELECT snowmock_resample(1)")?;
    set_arguments(
        &mut call,
        vec![
            value.clone(),
            Expr::Identifier(quoted(PREVIOUS)),
            Expr::Identifier(quoted(NEXT)),
            Expr::Identifier(quoted(LOWEST)),
            Expr::Identifier(quoted(HIGHEST)),
            // The smallest value of all, which the partitions of a `FLOAT` step from.
            if partitions.is_empty() {
                Expr::value(Value::Null)
            } else {
                Expr::Identifier(quoted(ANCHOR))
            },
            Expr::value(Value::SingleQuotedString(increment)),
        ],
    );
    let unnesting = || SfError::internal("a RESAMPLE template without unnest");
    let stepping = inner(&mut query)?;
    let Some(SelectItem::ExprWithAlias {
        expr: Expr::Function(unnest),
        ..
    }) = stepping.projection.last_mut()
    else {
        return Err(unnesting());
    };
    set_arguments(unnest, vec![Expr::Function(call)]);
    let Some(TableFactor::Derived { subquery, .. }) =
        stepping.from.first_mut().map(|from| &mut from.relation)
    else {
        return Err(unnesting());
    };
    let SetExpr::Select(neighbours) = subquery.body.as_mut() else {
        return Err(unnesting());
    };
    let Some(from) = neighbours.from.first_mut() else {
        return Err(unnesting());
    };
    from.relation = source;
    let mut items: Vec<SelectItem> = columns
        .iter()
        .map(|column| SelectItem::UnnamedExpr(Expr::Identifier(quoted(column))))
        .collect();
    for mut window in neighbours.projection.drain(..).skip(1) {
        over(&mut window, &value, partitions);
        items.push(window);
    }
    if !partitions.is_empty() {
        let mut anchor = template(&format!(
            "SELECT first_value(k) OVER (ORDER BY k ASC NULLS LAST) AS \"{ANCHOR}\""
        ))?;
        let SetExpr::Select(select) = anchor.body.as_mut() else {
            return Err(unnesting());
        };
        for mut item in select.projection.drain(..) {
            over(&mut item, &value, &[]);
            items.push(item);
        }
    }
    neighbours.projection = items;
    Ok(query)
}
