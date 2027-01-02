//! `AT` and `BEFORE` behind a table: the Time Travel clauses, and two words that
//! can be an alias there (recorded 2027-01-01, `docs/internals/time-travel.md`).

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    DataType, Expr, FunctionArg, FunctionArgExpr, FunctionArgOperator, FunctionArguments, Ident,
    ObjectName, ObjectNamePart, Query, SelectItem, SetExpr, Statement, TableFactor, TableVersion,
    Value, VisitorMut,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::names::ObjName;
use crate::query::SqlQuery;
use crate::stage::source::is_staged;
use crate::walk::{Visit, VisitMut};

/// What a version can be chosen by. `VERSION` is read and then refused.
const KEYS: [&str; 5] = ["OFFSET", "STATEMENT", "STREAM", "TIMESTAMP", "VERSION"];

/// Makes plain names of the words `AT` and `BEFORE` that no bracket follows: the
/// parser takes each behind a table for the start of a clause. Only what the
/// parser knows of the word changes, not its text, which can be in a header.
pub(crate) fn names(tokens: &mut [TokenWithSpan]) {
    for at in 0..tokens.len() {
        let Token::Word(word) = &tokens[at].token else {
            continue;
        };
        if !matches!(word.keyword, Keyword::AT | Keyword::BEFORE) {
            continue;
        }
        let next = tokens[at + 1..]
            .iter()
            .map(|t| &t.token)
            .find(|t| !matches!(t, Token::Whitespace(_)));
        // `AT TIME ZONE` is an operator of the parser.
        let other = matches!(next, Some(Token::LParen))
            || matches!(next, Some(Token::Word(w)) if w.keyword == Keyword::TIME);
        if !other && let Token::Word(word) = &mut tokens[at].token {
            word.keyword = Keyword::NoKeyword;
        }
    }
}

/// The statements of a text that this crate wrote from a parsed one, in which
/// an alias `at` stands as it was written.
pub(crate) fn read_again(sql: &str) -> Option<Vec<Statement>> {
    let dialect = SnowflakeDialect {};
    let mut tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .ok()?;
    names(&mut tokens);
    Parser::new(&dialect)
        .with_recursion_limit(2500)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .ok()
}

/// The word of a clause, which the parser reads as a call, unless it is
/// `(<key> => <value>)`.
pub(crate) fn malformed(clause: &Expr) -> Option<String> {
    let Expr::Function(call) = clause else {
        return Some(clause.to_string());
    };
    let word = || Some(call.name.to_string().to_lowercase());
    let FunctionArguments::List(list) = &call.args else {
        return word();
    };
    let key = |name: &Ident| {
        name.quote_style.is_none() && KEYS.iter().any(|k| name.value.eq_ignore_ascii_case(k))
    };
    match list.args.as_slice() {
        [
            FunctionArg::Named {
                name,
                operator: FunctionArgOperator::RightArrow,
                ..
            },
        ] if key(name) => None,
        _ => word(),
    }
}

/// What the version of a table is chosen by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionKey {
    /// A distance from now in seconds.
    Offset,
    /// The id of a statement.
    Statement,
    /// The offset of a stream.
    Stream,
    /// A time.
    Timestamp,
    /// Read and then refused, whatever its value is (recorded 2027-01-01).
    Version,
}

impl VersionKey {
    fn of(word: &str) -> Option<Self> {
        Some(match word.to_ascii_uppercase().as_str() {
            "OFFSET" => Self::Offset,
            "STATEMENT" => Self::Statement,
            "STREAM" => Self::Stream,
            "TIMESTAMP" => Self::Timestamp,
            "VERSION" => Self::Version,
            _ => return None,
        })
    }

    /// The word in a statement.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Offset => "OFFSET",
            Self::Statement => "STATEMENT",
            Self::Stream => "STREAM",
            Self::Timestamp => "TIMESTAMP",
            Self::Version => "VERSION",
        }
    }
}

/// An `AT` or `BEFORE` behind a table of a query.
#[derive(Debug, Clone)]
pub struct VersionClause {
    /// The table as the query names it; `None` for a name of a `WITH`, where
    /// the clause does nothing.
    pub table: Option<ObjName>,
    /// Whether it is a `BEFORE`.
    pub before: bool,
    /// What the version is chosen by.
    pub key: VersionKey,
    /// The value as an error writes it.
    pub written: String,
    /// A query of one row and one column, the value.
    pub value: SqlQuery,
    /// The same with the value cast to `TIMESTAMP_NTZ(9)`.
    pub time: SqlQuery,
    /// Whether the value calls an aggregate, which has no rows there.
    pub aggregate: bool,
    /// Whether the value can be another one each time.
    pub volatile: bool,
}

impl VersionClause {
    /// The word of the clause.
    #[must_use]
    pub fn word(&self) -> &'static str {
        if self.before { "BEFORE" } else { "AT" }
    }
}

/// Takes the clauses behind the tables of `tree` out of the form in which the
/// parser has them. To it each is a call of a function `AT` or `BEFORE`, which
/// the checks and rewrites of calls would take for one. Here it becomes a list
/// of the word, the key, the value's text and the value, so that the value gets its variables and
/// binds like the rest of a query, until [`SqlQuery::without_versions`].
///
/// # Errors
/// `001003` for one that isn't `(<key> => <value>)`, and `SNOWMOCK-0001` for one
/// behind a staged location.
pub(crate) fn settle(tree: &mut impl VisitMut) -> SfResult<()> {
    struct Settle;
    impl VisitorMut for Settle {
        type Break = SfError;

        fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<SfError> {
            let TableFactor::Table {
                name,
                version: Some(TableVersion::Function(clause)),
                ..
            } = factor
            else {
                return ControlFlow::Continue(());
            };
            let parts = name.0.iter().filter_map(ObjectNamePart::as_ident);
            if is_staged(&ObjName(parts.map(|part| part.value.clone()).collect())) {
                return ControlFlow::Break(SfError::not_supported(
                    "AT or BEFORE behind a staged location",
                ));
            }
            if let Some(word) = malformed(clause) {
                return ControlFlow::Break(unexpected(&word));
            }
            if let Some(settled) = settled(clause) {
                *clause = settled;
            }
            ControlFlow::Continue(())
        }
    }
    match tree.visit(&mut Settle) {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(()),
    }
}

pub(crate) fn unexpected(word: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error: unexpected '{word}'"),
    )
}

fn settled(clause: &Expr) -> Option<Expr> {
    let Expr::Function(call) = clause else {
        return None;
    };
    let FunctionArguments::List(list) = &call.args else {
        return None;
    };
    let [
        FunctionArg::Named {
            name,
            arg: FunctionArgExpr::Expr(value),
            ..
        },
    ] = list.args.as_slice()
    else {
        return None;
    };
    let text = |text: String| Expr::Value(Value::SingleQuotedString(text).into());
    Some(Expr::Tuple(vec![
        text(call.name.to_string().to_uppercase()),
        text(name.value.to_uppercase()),
        text(written(if name.value.eq_ignore_ascii_case("TIMESTAMP") {
            uncast(value)
        } else {
            value
        })),
        value.clone(),
    ]))
}

/// A value as Snowflake's errors write it, as far as its text tells: the names of
/// functions, `TRUE`, `FALSE` and `NULL` are in capitals.
fn written(value: &Expr) -> String {
    struct Capitals;
    impl VisitorMut for Capitals {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if let Expr::Function(call) = expr
                && let [ObjectNamePart::Identifier(name)] = call.name.0.as_mut_slice()
                && name.quote_style.is_none()
            {
                name.value = name.value.to_uppercase();
            }
            ControlFlow::Continue(())
        }
    }
    if let Expr::Value(v) = value
        && matches!(v.value, Value::Boolean(_) | Value::Null)
    {
        return value.to_string().to_uppercase();
    }
    let mut value = value.clone();
    let _ = VisitMut::visit(&mut value, &mut Capitals);
    value.to_string()
}

/// Whether `value` calls an aggregate outside of a subquery.
fn aggregates(value: &Expr) -> bool {
    struct Find(usize);
    impl sqlparser::ast::Visitor for Find {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.0 -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(call) if self.0 == 0 && crate::aliases::is_aggregate(call) => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    Visit::visit(value, &mut Find(0)).is_break()
}

/// The value of a cast to a timestamp, which Snowflake makes of each value of
/// `TIMESTAMP` and then writes once.
fn uncast(value: &Expr) -> &Expr {
    match value {
        Expr::Cast {
            expr,
            data_type: DataType::Timestamp(..) | DataType::TimestampNtz(..),
            ..
        } => expr,
        other => other,
    }
}

/// Whether [`settle`] has read the clause.
pub(crate) fn is_settled(version: &TableVersion) -> bool {
    matches!(version, TableVersion::Function(Expr::Tuple(_)))
}

/// Puts `version`, which stands behind a view, behind every table that the
/// query of the view reads (recorded 2027-01-01): also where one of its own is.
/// `ctes` are the query's names that are no tables. The tables that a function reads
/// in its body get none, as on Snowflake.
pub(crate) fn push(version: &TableVersion, query: &mut Query, ctes: &BTreeSet<String>) {
    struct Push<'a>(&'a TableVersion, &'a BTreeSet<String>);
    impl VisitorMut for Push<'_> {
        type Break = ();

        // After the factor's own parts, which a value with a subquery has.
        fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
            if let TableFactor::Table {
                name,
                args: None,
                version,
                ..
            } = factor
                && !is_cte(name, self.1)
            {
                *version = Some(self.0.clone());
            }
            ControlFlow::Continue(())
        }
    }
    let _ = query.visit(&mut Push(version, ctes));
}

fn is_cte(name: &ObjectName, ctes: &BTreeSet<String>) -> bool {
    matches!(name.0.as_slice(), [ObjectNamePart::Identifier(id)] if ctes.contains(&id.value))
}

fn string_literal_of(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Value(value) => value.value.clone().into_string(),
        _ => None,
    }
}

/// What stands for the value in a query for it.
const VALUE: &str = "SNOWMOCK_VERSION_VALUE";

impl SqlQuery {
    /// Whether a table in the query has an `AT` or a `BEFORE`.
    #[must_use]
    pub fn has_versions(&self) -> bool {
        struct Has;
        impl sqlparser::ast::Visitor for Has {
            type Break = ();

            fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
                match factor {
                    TableFactor::Table {
                        version: Some(_), ..
                    } => ControlFlow::Break(()),
                    _ => ControlFlow::Continue(()),
                }
            }
        }
        self.query().visit(&mut Has).is_break()
    }

    /// The query without its `AT` and `BEFORE` clauses, which reads the tables
    /// as they are now, and those clauses in their order; `None` when it has none.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for a value that reads a query of a `WITH`, and
    /// `SNOWMOCK-0500` for a clause that wasn't read, which is a fault.
    pub fn without_versions(&self) -> SfResult<Option<(Self, Vec<VersionClause>)>> {
        struct Take(Vec<(ObjectName, TableVersion)>);
        impl VisitorMut for Take {
            type Break = ();

            fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
                if let TableFactor::Table { name, version, .. } = factor
                    && let Some(version) = version.take()
                {
                    self.0.push((name.clone(), version));
                }
                ControlFlow::Continue(())
            }
        }
        if !self.has_versions() {
            return Ok(None);
        }
        let mut out = self.clone();
        let mut found = Take(Vec::new());
        let _ = out.query_mut().visit(&mut found);
        let clauses = found
            .0
            .into_iter()
            .map(|(name, version)| self.clause(&name, &version))
            .collect::<SfResult<_>>()?;
        Ok(Some((out, clauses)))
    }

    fn clause(&self, name: &ObjectName, version: &TableVersion) -> SfResult<VersionClause> {
        let fault = || SfError::internal("an AT or BEFORE clause that wasn't read");
        let TableVersion::Function(Expr::Tuple(parts)) = version else {
            return Err(fault());
        };
        let [word, key, written, value] = parts.as_slice() else {
            return Err(fault());
        };
        let key = string_literal_of(key).and_then(|key| VersionKey::of(&key));
        let (Some(word), Some(key), Some(written)) =
            (string_literal_of(word), key, string_literal_of(written))
        else {
            return Err(fault());
        };
        // The query for the value has no `WITH`, and would read a table of that name.
        let named = crate::walk::visit_relations(value, |relation| {
            if self.is_cte(relation) {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        if named.is_break() {
            return Err(SfError::not_supported(format!(
                "a value of {word} that reads a query of WITH"
            )));
        }
        let parts = name.0.iter().filter_map(ObjectNamePart::as_ident);
        Ok(VersionClause {
            table: (!self.is_cte(name))
                .then(|| ObjName(parts.map(|part| part.value.clone()).collect())),
            before: word == "BEFORE",
            key,
            written,
            value: self.asking(&format!("SELECT '{VALUE}'"), value)?,
            time: self.asking(
                &format!("SELECT CAST('{VALUE}' AS TIMESTAMP_NTZ(9))"),
                value,
            )?,
            aggregate: aggregates(value),
            volatile: crate::merge::is_volatile(value),
        })
    }

    /// The query `sql` with `value`, a part of this query, for its [`VALUE`].
    fn asking(&self, sql: &str, value: &Expr) -> SfResult<Self> {
        struct Fill<'a>(Option<&'a Expr>);
        impl VisitorMut for Fill<'_> {
            type Break = ();

            fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
                if string_literal_of(expr).as_deref() == Some(VALUE)
                    && let Some(value) = self.0.take()
                {
                    *expr = value.clone();
                }
                ControlFlow::Continue(())
            }
        }
        let mut asking = Self::new(crate::pivot::template(sql)?, sql);
        // Before the name of the column, which would be a copy of the value.
        if let SetExpr::Select(select) = asking.query_mut().body.as_mut() {
            for item in &mut select.projection {
                if let SelectItem::ExprWithAlias { alias, .. } = item {
                    *alias = Ident::with_quote('"', "VALUE");
                }
            }
        }
        let _ = asking.query_mut().visit(&mut Fill(Some(value)));
        asking.places = self.places;
        asking.note_ctes();
        Ok(asking)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::{Compiled, ObjName, VersionKey, compile};

    fn code(sql: &str) -> String {
        compile(sql).map_or_else(|e| e.code, |_| "ok".to_string())
    }

    #[test]
    fn at_and_before_are_aliases_where_no_bracket_follows() {
        for sql in [
            "select at.id from t at",
            "select before.id from t before",
            "select at.id from t At where at.id = 1",
            "select at.id, b.id from t at join t before on at.id = before.id join t b",
            "select at.id from (select 1 id) at",
            "select id from t as at",
            "select at, before from t",
            "select 1 at",
        ] {
            assert_eq!(code(sql), "ok", "{sql}");
        }
        // The name is the one that a bare word has.
        let Ok(Compiled::Query(query)) = compile("select at.id from t at") else {
            panic!("no query");
        };
        assert!(format!("{query:?}").contains("AT"));
    }

    #[test]
    fn a_clause_that_is_not_one_key_and_a_value_is_a_syntax_error() {
        for clause in [
            "()",
            "(offset => 0, offset => 0)",
            "(offset -1)",
            "(offset = 0)",
            "(foo => 1)",
            "(\"OFFSET\" => 0)",
            "(0)",
            "(select 1)",
        ] {
            for word in ["at", "before"] {
                let sql = format!("select * from t {word} {clause}");
                assert_eq!(code(&sql), "001003", "{sql}");
            }
        }
    }

    #[test]
    fn a_clause_is_kept_until_it_is_taken_out_and_never_dropped() {
        for (clause, key, written) in [
            ("at (offset => -1)", VersionKey::Offset, "-1"),
            (
                "before(TIMESTAMP=>current_timestamp())",
                VersionKey::Timestamp,
                "CURRENT_TIMESTAMP()",
            ),
            (
                "at (timestamp => 'x'::timestamp_ntz)",
                VersionKey::Timestamp,
                "'x'",
            ),
            ("before (statement => 'x')", VersionKey::Statement, "'x'"),
            ("at (stream => null)", VersionKey::Stream, "NULL"),
            ("At (version => true)", VersionKey::Version, "TRUE"),
        ] {
            let Ok(Compiled::Query(query)) = compile(&format!("select * from t {clause} b")) else {
                panic!("{clause}: no query");
            };
            // The engine would read the table as it is now.
            let same = |name: &ObjName| name.clone();
            let refused = query.render_checked(&same, &|_| None).unwrap_err();
            assert_eq!(refused.code, "SNOWMOCK-0001", "{clause}");
            let (now, clauses) = query.without_versions().unwrap().unwrap();
            assert!(!now.has_versions());
            now.render_checked(&same, &|_| None).unwrap();
            let [found] = clauses.as_slice() else {
                panic!("{clause}: {clauses:?}");
            };
            assert_eq!(found.table, Some(ObjName(vec!["T".to_string()])));
            assert_eq!((found.key, found.written.as_str()), (key, written));
            assert_eq!(found.before, clause.starts_with('b'));
        }
    }

    #[test]
    fn the_target_of_a_change_has_no_clause() {
        for sql in [
            "delete from t at (offset => 0)",
            "update t before (offset => 0) set a = 1",
            "merge into t at (offset => 0) using u on true when matched then delete",
        ] {
            assert_eq!(code(sql), "001003", "{sql}");
        }
    }
}
