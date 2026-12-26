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

use crate::walk::VisitMut;
use sqlparser::ast::{
    ArrayElemTypeDef, ColumnDef, ColumnOption, DataType, EnumMember, Expr, ForClause, ForXml,
    FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments, Ident, JsonPath,
    JsonPathElem, JsonTableColumn, OneOrManyWithParens, Query, Select, SelectItem, TableAlias,
    TableFactor, TypeModifier, Value, ValueWithSpan, VisitorMut, WildcardAdditionalOptions,
    XmlTableColumnOption,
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

/// The types that an alias gives its columns.
fn escape_alias(alias: &mut TableAlias) {
    for column in &mut alias.columns {
        column.data_type.iter_mut().for_each(escape_type);
    }
}

/// The pattern of `* ILIKE`.
fn escape_wildcard(options: &mut WildcardAdditionalOptions) {
    if let Some(ilike) = &mut options.opt_ilike {
        escape_constant(&mut ilike.pattern);
    }
}

fn escape_args(args: &mut [FunctionArg]) {
    for arg in args {
        let (FunctionArg::Named { arg, .. }
        | FunctionArg::ExprNamed { arg, .. }
        | FunctionArg::Unnamed(arg)) = arg;
        if let FunctionArgExpr::WildcardWithOptions(options) = arg {
            escape_wildcard(options);
        }
    }
}

/// The quoted keys of a path into a value.
fn escape_path(path: &mut JsonPath) {
    for element in &mut path.path {
        if let JsonPathElem::Dot { key, quoted: true } = element {
            *key = key.replace('"', "\"\"");
        }
    }
}

fn escape_json_columns(columns: &mut [JsonTableColumn]) {
    for column in columns {
        match column {
            JsonTableColumn::Named(column) => escape_type(&mut column.r#type),
            JsonTableColumn::Nested(nested) => escape_json_columns(&mut nested.columns),
            JsonTableColumn::ForOrdinality(_) => {}
        }
    }
}

/// The constants in the arguments of a type, which the visitor has no hook for.
fn escape_type(data_type: &mut DataType) {
    let columns = |columns: &mut [ColumnDef]| {
        for column in columns {
            escape_type(&mut column.data_type);
            // NOT NULL is part of an OBJECT's type. The other options, such as a comment or
            // a tag, mean nothing in a type, and some hold text.
            column
                .options
                .retain(|option| matches!(option.option, ColumnOption::NotNull));
        }
    };
    match data_type {
        DataType::Custom(_, modifiers) => {
            for modifier in modifiers {
                if let TypeModifier::String(text) = modifier {
                    escape_constant(text);
                }
            }
        }
        DataType::Enum(members, _) => {
            for member in members {
                let (EnumMember::Name(name) | EnumMember::NamedValue(name, _)) = member;
                escape_constant(name);
            }
        }
        DataType::Set(names) => names.iter_mut().for_each(escape_constant),
        DataType::Datetime64(_, zone) => zone.iter_mut().for_each(escape_constant),
        DataType::Zerofill(inner)
        | DataType::Collate(inner, _)
        | DataType::Nullable(inner)
        | DataType::LowCardinality(inner)
        | DataType::Array(
            ArrayElemTypeDef::AngleBracket(inner)
            | ArrayElemTypeDef::SquareBracket(inner, _)
            | ArrayElemTypeDef::Parenthesis(inner)
            | ArrayElemTypeDef::ParenthesisNotNull(inner)
            | ArrayElemTypeDef::Qualified(inner, _),
        ) => escape_type(inner),
        DataType::Map(key, value, _) => {
            escape_type(key);
            escape_type(value);
        }
        DataType::Tuple(fields) | DataType::Struct(fields, _) => {
            for field in fields {
                escape_type(&mut field.field_type);
            }
        }
        DataType::Union(fields) => {
            for field in fields {
                escape_type(&mut field.field_type);
            }
        }
        DataType::Nested(defs)
        | DataType::Object(defs)
        | DataType::Table(Some(defs))
        | DataType::NamedTable { columns: defs, .. } => columns(defs),
        _ => {}
    }
}

impl VisitorMut for Escape {
    type Break = Infallible;

    fn pre_visit_ident(&mut self, ident: &mut Ident) -> ControlFlow<Infallible> {
        match ident.quote_style {
            // An alias or a dictionary key in single quotes is read like a constant.
            Some('\'') => escape_constant(&mut ident.value),
            // Double quotes and backticks, where a backslash is an ordinary character.
            Some(quote) if ident.value.contains(quote) => {
                ident.value = ident.value.replace(quote, &format!("{quote}{quote}"));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_value(&mut self, value: &mut ValueWithSpan) -> ControlFlow<Infallible> {
        match &mut value.value {
            Value::SingleQuotedString(text)
            | Value::NationalStringLiteral(text)
            | Value::HexStringLiteral(text) => escape_constant(text),
            // Dollar quotes have no escapes, and a dollar sign inside can end them.
            Value::DollarQuotedString(dollar) => {
                if dollar.value.contains('$') {
                    let mut text = std::mem::take(&mut dollar.value);
                    escape_constant(&mut text);
                    value.value = Value::SingleQuotedString(text);
                }
            }
            // A quoted name where the parser expects a constant, as in `DATE "x"`.
            Value::DoubleQuotedString(text) => *text = text.replace('"', "\"\""),
            // No text in quotes, or not read by Snowflake's dialect. They are listed so that
            // a new kind of constant in sqlparser has to be looked at here.
            Value::Number(..)
            | Value::Boolean(_)
            | Value::Null
            | Value::Placeholder(_)
            | Value::TripleSingleQuotedString(_)
            | Value::TripleDoubleQuotedString(_)
            | Value::EscapedStringLiteral(_)
            | Value::UnicodeStringLiteral(_)
            | Value::SingleQuotedByteStringLiteral(_)
            | Value::DoubleQuotedByteStringLiteral(_)
            | Value::TripleSingleQuotedByteStringLiteral(_)
            | Value::TripleDoubleQuotedByteStringLiteral(_)
            | Value::SingleQuotedRawStringLiteral(_)
            | Value::DoubleQuotedRawStringLiteral(_)
            | Value::TripleSingleQuotedRawStringLiteral(_)
            | Value::TripleDoubleQuotedRawStringLiteral(_)
            | Value::QuoteDelimitedStringLiteral(_)
            | Value::NationalQuoteDelimitedStringLiteral(_) => {}
        }
        ControlFlow::Continue(())
    }

    // The names and constants that the tree keeps as plain text.

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Infallible> {
        match expr {
            Expr::JsonAccess { path, .. } => escape_path(path),
            Expr::TypedString(typed) => escape_type(&mut typed.data_type),
            Expr::Cast { data_type, .. }
            | Expr::Convert {
                data_type: Some(data_type),
                ..
            } => escape_type(data_type),
            Expr::Lambda(lambda) => {
                let params = match &mut lambda.params {
                    OneOrManyWithParens::One(param) => std::slice::from_mut(param),
                    OneOrManyWithParens::Many(params) => params.as_mut_slice(),
                };
                for param in params {
                    param.data_type.iter_mut().for_each(escape_type);
                }
            }
            Expr::Function(function) => {
                if let FunctionArguments::List(list) = &mut function.args {
                    escape_args(&mut list.args);
                    for clause in &mut list.clauses {
                        if let FunctionArgumentClause::JsonReturningClause(returning) = clause {
                            escape_type(&mut returning.data_type);
                        }
                    }
                }
            }
            Expr::Struct { fields, .. } => {
                for field in fields {
                    escape_type(&mut field.field_type);
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<Infallible> {
        for cte in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
            escape_alias(&mut cte.alias);
        }
        match &mut query.for_clause {
            Some(ForClause::Json { root, .. }) => root.iter_mut().for_each(escape_constant),
            Some(ForClause::Xml { for_xml, root, .. }) => {
                root.iter_mut().for_each(escape_constant);
                if let ForXml::Raw(Some(name)) | ForXml::Path(Some(name)) = for_xml {
                    escape_constant(name);
                }
            }
            Some(ForClause::Browse) | None => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<Infallible> {
        match factor {
            TableFactor::Table {
                args, json_path, ..
            } => {
                if let Some(args) = args {
                    escape_args(&mut args.args);
                }
                json_path.iter_mut().for_each(escape_path);
            }
            TableFactor::Function { args, .. } => escape_args(args),
            TableFactor::JsonTable { columns, .. } => escape_json_columns(columns),
            TableFactor::OpenJsonTable { columns, .. } => {
                for column in columns {
                    escape_type(&mut column.r#type);
                    column.path.iter_mut().for_each(escape_constant);
                }
            }
            TableFactor::XmlTable { columns, .. } => {
                for column in columns {
                    if let XmlTableColumnOption::NamedInfo { r#type, .. } = &mut column.option {
                        escape_type(r#type);
                    }
                }
            }
            _ => {}
        }
        match factor {
            TableFactor::Table { alias, .. }
            | TableFactor::Derived { alias, .. }
            | TableFactor::TableFunction { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::UNNEST { alias, .. }
            | TableFactor::JsonTable { alias, .. }
            | TableFactor::OpenJsonTable { alias, .. }
            | TableFactor::NestedJoin { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. }
            | TableFactor::XmlTable { alias, .. }
            | TableFactor::SemanticView { alias, .. } => {
                alias.iter_mut().for_each(escape_alias);
            }
            TableFactor::UnpivotExpr { .. } => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<Infallible> {
        for item in &mut select.projection {
            if let SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) = item
            {
                escape_wildcard(options);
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
            // The path after a table, and double quotes where a constant is expected.
            "select @ from t[0].@, @[0].a.@[#] as @ where @ = 1",
            "select date @, time @, timestamp @, cast(a as varchar format @) from t fetch first @ rows only",
            "select 1 from json_table(a, @ columns (b int path @)), openjson(a, @) as @",
            // Names in single quotes, which are read like constants.
            "select {#: 1, 'k': #, @: {#: @}} from t",
            "select a as #, b # from t as #",
            "select 1 from (select 1) #, #.#, u as # (#)",
            "select t.#, #.@, #.* from t",
            "with # as (select 1), @ (#) as (select 1) select * from #",
            "select * exclude #, * rename # as #, * replace (1 as #) from t",
            "select 1 from t join u using (#) where a window # as (order by a)",
            "select a collate #, extract(# from a), sum(1) over # from t",
            // Text that the tree keeps without its quotes.
            "select 1 from t for xml raw(#), root(#)",
            "select 1 from t for xml path(#)",
            "select 1 from t for json path, root(#)",
            "select cast(a as foo(#)), a::foo(@), a::enum(#, # = 1), a::set(#, #) from t",
            "select a::object(@ foo(#)), a::map(foo(#), foo(#)), a::array(foo(#)) from t",
            "select filter(a, (x foo(#)) -> #), count(* ilike #) from t",
            "select json_array(# returning foo(#)), json_array(returning foo(#)) from t",
            "select 1 from f(* ilike #), lateral g(* ilike #) as @",
            "select 1 from table(f(1)) as @ (@ foo(#))",
            "select 1 from openjson(a, #) with (@ foo(#) #) as @",
            "select 1 from json_table(a, # columns (@ foo(#) path #)) as @",
            "select 1 from xmltable(# passing a columns @ foo(#) path # default #) as @",
        ] {
            for text in &texts {
                reads_back(template, text);
            }
        }
    }

    #[test]
    fn a_name_in_backticks_reads_back_the_same() {
        for text in nasty(3) {
            for text in [text.clone(), format!("{text}`"), format!("``{text}")] {
                let name = format!("`{}`", text.replace('`', "``"));
                let parsed = parse(&format!(
                    "select {name}, a.{name}, a:{name} as {name} from {name}"
                ));
                assert_eq!(parse(&sql_text(parsed.clone())), parsed, "{name}");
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
    fn a_type_of_columns_keeps_only_their_not_null() {
        for options in [
            "comment #",
            "tag (g = #)",
            "with tag (g = #, @ = #) comment # unique default #",
        ] {
            for text in nasty(3) {
                let template = format!(
                    "with w (a table(@ foo(#) {options})) as (select #) select a as @ from w"
                );
                let plain = "with w (a table(@ foo(#))) as (select #) select a as @ from w";
                let printed = sql_text(parse(&filled(&template, &text)));
                assert_eq!(parse(&printed), parse(&filled(plain, &text)), "{printed}");
            }
        }
    }

    #[test]
    fn ordinary_text_prints_as_before() {
        for sql in [
            r#"SELECT "A" AS "UPPER('a""B')", 'it''s', $$a\b$$ FROM "D"."S"."T""#,
            r#"SELECT a:"b c".d, '' FROM t"#,
            "SELECT NULL::OBJECT(a INT NOT NULL, b VARCHAR(3))",
        ] {
            assert_eq!(sql_text(parse(sql)), sql);
        }
    }
}
