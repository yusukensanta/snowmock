//! Parsed SQL as text that reads back as the same names and constants.
//!
//! sqlparser's own printing can't tell a quote that is part of a value from one that is
//! escaped already, as it keeps values either way: it leaves a quote after a backslash, or
//! next to another quote, as it is. The parser gives snowmock values without their escapes,
//! so such a name or constant would lose a character or end early, and the rest of it would
//! be read as SQL. The same rule makes a value with all its escapes print unchanged, and
//! that is what [`sql_text`] puts in the tree first. All text that is parsed again, by the
//! engine or by snowmock, has to come from here and not from `to_string`.

use std::convert::Infallible;
use std::fmt::Display;
use std::ops::ControlFlow;

use sqlparser::ast::{
    DataType, Expr, Ident, JsonPathElem, Select, SelectItem, TypeModifier, Value, ValueWithSpan,
    VisitMut, VisitorMut,
};

/// `node` as SQL text.
pub(crate) fn sql_text<T: VisitMut + Display>(mut node: T) -> String {
    let _ = VisitMut::visit(&mut node, &mut Escape);
    node.to_string()
}

/// A name in double quotes, as SQL text.
pub(crate) fn quoted_name(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Puts the escapes back into every quoted name and constant. Nothing may read the values
/// after it.
struct Escape;

/// Doubles each quote and backslash of a string constant.
fn escape_constant(text: &mut String) {
    if text.contains(['\\', '\'']) {
        *text = text.replace('\\', r"\\").replace('\'', "''");
    }
}

impl VisitorMut for Escape {
    type Break = Infallible;

    fn pre_visit_ident(&mut self, ident: &mut Ident) -> ControlFlow<Infallible> {
        if let Some(quote) = ident.quote_style
            && ident.value.contains(quote)
        {
            ident.value = ident.value.replace(quote, &format!("{quote}{quote}"));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_value(&mut self, value: &mut ValueWithSpan) -> ControlFlow<Infallible> {
        match &mut value.value {
            Value::SingleQuotedString(text)
            | Value::NationalStringLiteral(text)
            | Value::HexStringLiteral(text) => escape_constant(text),
            // Dollar quotes have no escapes, and a dollar sign inside can end them.
            Value::DollarQuotedString(dollar) if dollar.value.contains('$') => {
                let mut text = std::mem::take(&mut dollar.value);
                escape_constant(&mut text);
                value.value = Value::SingleQuotedString(text);
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    // The names and constants that the tree keeps as plain text.

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Infallible> {
        match expr {
            Expr::JsonAccess { path, .. } => {
                for element in &mut path.path {
                    if let JsonPathElem::Dot { key, quoted: true } = element {
                        *key = key.replace('"', "\"\"");
                    }
                }
            }
            Expr::Cast {
                data_type: DataType::Custom(_, modifiers),
                ..
            } => {
                for modifier in modifiers {
                    if let TypeModifier::String(text) = modifier {
                        escape_constant(text);
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<Infallible> {
        for item in &mut select.projection {
            if let SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) = item
                && let Some(ilike) = &mut options.opt_ilike
            {
                escape_constant(&mut ilike.pattern);
            }
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::parser::Parser;

    use super::*;

    /// Every text of 1 to `longest` characters that matter to a quoted name or constant.
    fn nasty(longest: usize) -> Vec<String> {
        let mut all = Vec::new();
        let mut last = vec![String::new()];
        for _ in 0..longest {
            last = last
                .iter()
                .flat_map(|text| ['"', '\\', '\'', '$', 'a', '\n'].map(|c| format!("{text}{c}")))
                .collect();
            all.extend(last.iter().cloned());
        }
        all
    }

    fn parse(sql: &str) -> Statement {
        Parser::parse_sql(&SnowflakeDialect {}, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .remove(0)
    }

    /// `template` with `text` as each name (`@`) and each constant (`#`).
    fn filled(template: &str, text: &str) -> String {
        let name = format!("\"{}\"", text.replace('"', "\"\""));
        let constant = format!("'{}'", text.replace('\\', r"\\").replace('\'', "''"));
        template
            .split('@')
            .map(|part| part.replace('#', &constant))
            .collect::<Vec<_>>()
            .join(&name)
    }

    #[track_caller]
    fn reads_back(template: &str, text: &str) {
        let sql = filled(template, text);
        let parsed = parse(&sql);
        let printed = sql_text(parsed.clone());
        let again = Parser::parse_sql(&SnowflakeDialect {}, &printed);
        assert_eq!(again, Ok(vec![parsed]), "{sql}\nprinted as\n{printed}");
    }

    #[test]
    fn a_name_or_constant_reads_back_the_same_in_every_position() {
        let texts = nasty(3);
        for template in [
            "select @, @.@, @.@.@.@, (@) from @.@.@",
            "select a as @, b @ from t as @",
            "select @.* from t @ (@, @)",
            "select * exclude @, @.* exclude (@, @) from t",
            "select * rename @ as @, * rename (@ as @, a as @) from t",
            "select * replace (@ + 1 as @) from t",
            "select * ilike # from t",
            "select @(@, #), @.@(1), f(@ => 1), count(distinct @) from t",
            "select sum(@) over (partition by @ order by @), sum(1) over @ from t where a window @ as (order by @)",
            "select listagg(@, #) within group (order by @) from t",
            "select a:@, a:b.@, a[#], a:b[#].@ from t",
            "with @ as (select 1 as @), @ (@, @) as (select 1, 2) select * from @",
            "with recursive @ (@) as (select 1 union all select @ + 1 from @) select @ from @",
            "select 1 from (select @ from t) @, (select 1) as @ (@), lateral (select @) @",
            "select 1 from a join b using (@, @) left join c on a.@ = c.@",
            "select 1 from (a join b using (@)) @",
            "select 1 from (values (#, 1), (#, 2)) @ (@, @)",
            "select 1 from values (#) as @",
            "select 1 from table(f(@, #)) @",
            "select 1 from t pivot (sum(@) for @ in (#, #)) as @",
            "select 1 from t unpivot (@ for @ in (@, @)) as @",
            "select @ from t where @ = # group by @, all_of(@) having max(@) > # qualify @ = 1 order by @ desc",
            "select @ from t union all select @ from @ except (select @ from t) order by @",
            "select exists (select @ from @), @ in (select @ from t), (select # from t)",
            "select #, upper(#) || #, cast(# as date), #::varchar(3), date #, interval # from t",
            "select a like #, a ilike # escape '\\\\', a rlike #, a between # and #, a in (#, #) from t",
            "select case @ when # then @ else # end, trim(#), position(# in #), extract(year from @) from t",
            "select a at time zone #, a collate \"x\", a::foo(#) from t",
            "insert into @.@ (@, @) values (#, #)",
            "insert into @ select @, # from @",
            "create table @ (@ int default #, b int)",
        ] {
            for text in &texts {
                reads_back(template, text);
            }
        }
    }

    #[test]
    fn longer_names_and_constants_read_back_the_same() {
        for text in nasty(5) {
            reads_back("select #, @ as @ from @", &text);
        }
        for text in [
            "\0",
            "\u{1}\t\r\n\u{1f}2\u{7f}",
            "é\"\\\"日本",
            "$$",
            "$t$ \\' $$",
        ] {
            reads_back("select #, @ as @ from @", text);
        }
    }

    #[test]
    fn a_constant_in_dollar_quotes_reads_back_the_same() {
        for text in nasty(5) {
            let value = Value::DollarQuotedString(sqlparser::ast::DollarQuotedString {
                value: text.clone(),
                tag: text.contains("$$").then(|| "t".to_string()),
            });
            let printed = sql_text(Expr::value(value));
            let again = Parser::new(&SnowflakeDialect {})
                .try_with_sql(&format!("{printed}, 1"))
                .and_then(|mut parser| parser.parse_comma_separated(Parser::parse_expr));
            let read = match again.as_deref() {
                Ok([Expr::Value(value), _]) => value.value.clone().into_string(),
                other => panic!("{text:?} printed as {printed}: {other:?}"),
            };
            assert_eq!(read, Some(text), "{printed}");
        }
    }

    #[test]
    fn ordinary_text_prints_as_before() {
        for sql in [
            r#"SELECT "A" AS "UPPER('a""B')", 'it''s', $$a\b$$ FROM "D"."S"."T""#,
            r#"SELECT a:"b c".d, '' FROM t"#,
        ] {
            assert_eq!(sql_text(parse(sql)), sql);
        }
    }
}
