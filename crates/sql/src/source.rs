//! The statement text behind each projected item (issue #149).
//!
//! Snowflake names an unaliased computed column after the item as the client
//! wrote it, upper-cased: spaces, line breaks and comments inside the item are
//! kept, the whitespace and comments around it are not, and the name stops at
//! 255 characters. Reprinting the parsed expression loses that (`a+1` would
//! print as `A + 1`), and the parser's spans don't cover whole expressions
//! (they leave out a unary operator, the parentheses of a nested expression and
//! a cast's type), so the item's extent is found by parsing it again from the
//! statement's tokens.

use std::cell::OnceCell;

use crate::literals::Tokenizer;
use sqlparser::ast::Select;
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan};

/// The longest column name Snowflake derives from an item's text, in
/// characters (recorded on Snowflake in #149).
const MAX_NAME_CHARS: usize = 255;

/// Snowflake's name for an unaliased computed item written as `text`.
pub(crate) fn computed_name(text: &str) -> String {
    let text = crate::stage::source::unmarked(text);
    text.to_uppercase().chars().take(MAX_NAME_CHARS).collect()
}

/// A statement's text and tokens, to find the text of its projected items.
pub(crate) struct Source<'a> {
    sql: &'a str,
    tokens: Vec<TokenWithSpan>,
    /// Byte offset where each line of `sql` starts.
    line_starts: Vec<usize>,
}

/// The [`Source`] of a statement, made when something first asks for it: it
/// reads the whole text once more, which nothing needs for, say, an `INSERT`
/// of a long list of rows (#1227).
pub(crate) struct OnDemand<'a> {
    sql: Option<&'a str>,
    made: OnceCell<Option<Source<'a>>>,
}

impl<'a> OnDemand<'a> {
    pub(crate) fn of(sql: &'a str) -> Self {
        Self {
            sql: Some(sql),
            made: OnceCell::new(),
        }
    }

    /// For a statement whose text isn't there.
    pub(crate) fn none() -> Self {
        Self {
            sql: None,
            made: OnceCell::new(),
        }
    }

    pub(crate) fn get(&self) -> Option<&Source<'a>> {
        self.made
            .get_or_init(|| self.sql.and_then(Source::new))
            .as_ref()
    }
}

impl<'a> Source<'a> {
    /// `None` when `sql` does not tokenize (it then did not parse either).
    pub(crate) fn new(sql: &'a str) -> Option<Self> {
        let mut tokens = Tokenizer::new(sql).tokenize_with_location().ok()?;
        // As the statement was parsed, or an item with one of these is not
        // found again, and no item of its list is named as written.
        crate::directed_join::take(&mut tokens);
        crate::sample::wrap_table_functions(&mut tokens);
        crate::from_values::wrap(&mut tokens);
        crate::table_query::rewrite(&mut tokens);
        crate::nth_from::rewrite(&mut tokens);
        crate::star::braced(&mut tokens);
        crate::prior_brackets::take(&mut tokens);
        let line_starts = std::iter::once(0)
            .chain(sql.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Some(Self {
            sql,
            tokens,
            line_starts,
        })
    }

    /// The text of each item of `select`'s projection as written, without the
    /// whitespace and comments around it. `None` when `select` did not come
    /// from this text or its items can't be found again.
    pub(crate) fn items(&self, select: &Select) -> Option<Vec<&'a str>> {
        let at = select.select_token.0.span.start;
        // Tokens come in text order, so the keyword is found by bisection.
        let keyword = self.tokens.partition_point(|t| t.span.start < at);
        let found = self.tokens.get(keyword)?;
        if found.span.start != at
            || !matches!(&found.token, Token::Word(w) if w.keyword == Keyword::SELECT)
        {
            return None;
        }
        let mut rest = select_tokens(&self.tokens[keyword + 1..]).to_vec();
        // As the statement was parsed, with the places of the text as written.
        crate::time_travel::names(&mut rest);
        crate::resample::take(&mut rest).ok()?;
        let dialect = SnowflakeDialect {};
        let mut parser = Parser::new(&dialect).with_tokens_with_locations(rest.clone());
        // What may stand between SELECT and the first item in Snowflake.
        if parser.parse_keyword(Keyword::TOP) {
            parser.parse_top().ok()?;
        }
        parser.parse_all_or_distinct().ok()?;
        if parser.parse_keyword(Keyword::TOP) {
            parser.parse_top().ok()?;
        }
        let mut out = Vec::with_capacity(select.projection.len());
        for (i, expected) in select.projection.iter().enumerate() {
            if i > 0 && !parser.consume_token(&Token::Comma) {
                return None;
            }
            let start = parser.peek_token().span.start;
            // The same item as in the statement's own parse, or none at all.
            if crate::limits::parse_item(&mut parser)? != *expected {
                return None;
            }
            let end = rest[..parser.index().min(rest.len())]
                .iter()
                .rev()
                .find(|t| !matches!(t.token, Token::Whitespace(_)))?
                .span
                .end;
            out.push(self.slice(start, end)?);
        }
        Some(out)
    }

    /// The text from `start` up to (not including) `end`.
    fn slice(&self, start: Location, end: Location) -> Option<&'a str> {
        let from = self.offset(start)?;
        let to = self.offset(end)?;
        self.sql.get(from..to)
    }

    /// The byte offset of a tokenizer location (1-based line and column, the
    /// column counted in characters).
    fn offset(&self, at: Location) -> Option<usize> {
        let line_start = *self
            .line_starts
            .get(usize::try_from(at.line).ok()?.checked_sub(1)?)?;
        let column = usize::try_from(at.column).ok()?.checked_sub(1)?;
        let line = self.sql.get(line_start..)?;
        if column == 0 {
            return Some(line_start);
        }
        line.char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(line.len()))
            .nth(column)
            .map(|i| line_start + i)
    }
}

/// The tokens after a SELECT keyword up to where that SELECT must end: a set
/// operator or `;` outside parentheses, or the parenthesis that closes the
/// enclosing subquery. Bounds the copy the parser works on, so a long
/// `UNION ALL` chain is not copied once per SELECT.
fn select_tokens(tokens: &[TokenWithSpan]) -> &[TokenWithSpan] {
    let mut depth = 0usize;
    let end = tokens.iter().position(|t| match &t.token {
        Token::LParen | Token::LBracket | Token::LBrace => {
            depth += 1;
            false
        }
        Token::RParen | Token::RBracket | Token::RBrace => match depth.checked_sub(1) {
            Some(d) => {
                depth = d;
                false
            }
            None => true,
        },
        Token::SemiColon => depth == 0,
        Token::Word(w) => {
            depth == 0
                && matches!(
                    w.keyword,
                    Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT | Keyword::MINUS
                )
        }
        _ => false,
    });
    &tokens[..end.unwrap_or(tokens.len())]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlparser::ast::{SetExpr, Statement};

    use super::*;

    /// The item texts of every SELECT in `sql`, outermost first.
    fn texts(sql: &str) -> Vec<Vec<String>> {
        let Statement::Query(q) = Parser::parse_sql(&SnowflakeDialect {}, sql)
            .unwrap()
            .remove(0)
        else {
            panic!("not a query")
        };
        let source = Source::new(sql).unwrap();
        let mut out = Vec::new();
        let mut bodies = vec![q.body.as_ref()];
        while let Some(body) = bodies.pop() {
            match body {
                SetExpr::Select(s) => out.push(
                    source
                        .items(s)
                        .unwrap()
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                ),
                SetExpr::SetOperation { left, right, .. } => {
                    bodies.push(right);
                    bodies.push(left);
                }
                _ => {}
            }
        }
        out
    }

    #[test]
    fn items_are_the_text_as_written() {
        assert_eq!(
            texts("select a+1, b  +  2,-a, ( a ), a::number(10,2), cast(a as int) from t"),
            [[
                "a+1",
                "b  +  2",
                "-a",
                "( a )",
                "a::number(10,2)",
                "cast(a as int)"
            ]]
        );
    }

    #[test]
    fn comments_and_whitespace_around_an_item_are_dropped() {
        assert_eq!(
            texts("select /* lead */ a /* in */ + 1 /* trail */ , b\n+\n1 -- c\nfrom t;"),
            [["a /* in */ + 1", "b\n+\n1"]]
        );
    }

    #[test]
    fn heads_aliases_and_set_operations() {
        assert_eq!(
            texts(
                "select distinct top 3 a+1 x, t.*, 'é' || s as y from t union all select all ?+1, :1,2 from t"
            ),
            [
                vec!["a+1 x", "t.*", "'é' || s as y"],
                vec!["?+1", ":1", "2"]
            ]
        );
    }

    #[test]
    fn columns_count_characters_not_bytes() {
        assert_eq!(
            texts("select 'ß'||'é', 'x'\n  ,  'ü'  +  1"),
            [["'ß'||'é'", "'x'", "'ü'  +  1"]]
        );
    }

    #[test]
    fn names_are_upper_cased_and_capped() {
        assert_eq!(computed_name("'straße'||s"), "'STRASSE'||S");
        assert_eq!(computed_name(r#""a"+1"#), r#""A"+1"#);
        let long = format!("a{}", "+1".repeat(200));
        assert_eq!(computed_name(&long).chars().count(), 255);
        assert_eq!(computed_name(&"é".repeat(300)), "É".repeat(255));
    }
}
