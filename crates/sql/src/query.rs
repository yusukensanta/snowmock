//! Queries over tables (issue #61): `SELECT ... FROM` and the source of
//! `INSERT`, handed to the execution engine (DataFusion) as SQL text.
//!
//! Snowflake and DataFusion disagree on identifiers: Snowflake upper-cases
//! unquoted identifiers, DataFusion (by default) lower-cases them. Instead of
//! translating rules at run time, the query is normalised once here so that
//! every identifier is canonical *and quoted*: `select a from t` becomes
//! `SELECT "A" AS "A" FROM "DB"."S"."T"`. The engine runs with identifier
//! normalisation off, so quoted names match exactly. Function names are the
//! exception: they are lower-cased, which is how DataFusion registers them.
//!
//! Every projected expression also gets an explicit alias carrying the name
//! Snowflake would give the column. A name repeated within one projection gets
//! a suffix the engine needs and [`column_name`] removes.

use crate::placeholder::{Placeholder, Positions};
use crate::source::{Source, computed_name};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use snowmock_core::Ident as SfIdent;
use snowmock_core::SfType;
use snowmock_core::types::MAX_NUMBER_PRECISION;
use sqlparser::ast::{
    CaseWhen, CastKind, DataType, ExactNumberInfo, ExcludeSelectItem, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArgumentList, FunctionArguments, GroupByExpr, Ident, JoinConstraint,
    JoinOperator, ObjectName, ObjectNamePart, Query, RenameSelectItem, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableAliasColumnDef, TableFactor,
    TableWithJoins, TimezoneInfo, Visit, VisitMut, Visitor, VisitorMut, WildcardAdditionalOptions,
    visit_relations,
};
use sqlparser::tokenizer::Span;

use crate::names::ObjName;

/// `MAX_NUMBER_PRECISION` as a digit count.
const MAX_PRECISION: usize = MAX_NUMBER_PRECISION as usize;

/// Canonical and quoted: unquoted identifiers are upper-cased, then every
/// identifier is double-quoted so the engine matches it exactly.
pub(crate) fn canon_ident(id: &mut Ident) {
    if id.quote_style.is_none() {
        id.value = SfIdent::normalize(&id.value).as_str().to_string();
    }
    id.quote_style = Some('"');
}

fn canon_name(name: &mut ObjectName) {
    for part in &mut name.0 {
        if let ObjectNamePart::Identifier(id) = part {
            canon_ident(id);
        }
    }
}

/// Normalises the column names in the `USING` of each join in `tables`, which a
/// visitor doesn't get to see.
fn canon_using(tables: &mut TableWithJoins) {
    for join in &mut tables.joins {
        let (JoinOperator::Join(constraint)
        | JoinOperator::Inner(constraint)
        | JoinOperator::Left(constraint)
        | JoinOperator::LeftOuter(constraint)
        | JoinOperator::Right(constraint)
        | JoinOperator::RightOuter(constraint)
        | JoinOperator::FullOuter(constraint)
        | JoinOperator::LeftSemi(constraint)
        | JoinOperator::LeftAnti(constraint)
        | JoinOperator::RightSemi(constraint)
        | JoinOperator::RightAnti(constraint)
        | JoinOperator::AsOf { constraint, .. }) = &mut join.join_operator
        else {
            continue;
        };
        if let JoinConstraint::Using(columns) = constraint {
            columns.iter_mut().for_each(canon_name);
        }
    }
}

/// The column an item names when it is a column reference, also in
/// parentheses: Snowflake names `(a)` and `((t.a))` `A` (recorded in #149).
pub(crate) fn column_ref(expr: &Expr) -> Option<&Ident> {
    match expr {
        Expr::Identifier(id) => Some(id),
        Expr::CompoundIdentifier(ids) => ids.last(),
        Expr::Nested(inner) => column_ref(inner),
        _ => None,
    }
}

/// Whether Snowflake names `item` after its text: an unaliased expression
/// that is not a column reference.
fn named_by_text(item: &SelectItem) -> bool {
    matches!(item, SelectItem::UnnamedExpr(expr) if column_ref(expr).is_none())
}

/// Names a projected column the way Snowflake does: the alias, the column
/// name, or the item's `text` as written, upper-cased (see
/// [`computed_name`]). Without the text, the expression is reprinted.
fn output_name(item: &SelectItem, text: Option<&str>) -> Option<String> {
    let canon = |id: &Ident| {
        let mut id = id.clone();
        canon_ident(&mut id);
        id.value
    };
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(canon(alias)),
        SelectItem::UnnamedExpr(expr) => Some(match column_ref(expr) {
            Some(id) => canon(id),
            None => computed_name(&text.map_or_else(|| expr.to_string(), str::to_string)),
        }),
        _ => None,
    }
}

/// Normalises identifiers in place and aliases every projected expression,
/// naming computed items from `source`, the statement text, when there is one.
struct Normalize<'a> {
    source: Option<Source<'a>>,
    /// `VALUES` lists given a made-up alias so far; keeps the aliases apart.
    values_seen: usize,
}

impl VisitorMut for Normalize<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if let Some(with) = &mut query.with {
            for cte in &mut with.cte_tables {
                canon_ident(&mut cte.alias.name);
                for col in &mut cte.alias.columns {
                    canon_ident(&mut col.name);
                }
                if with.recursive && refers_to(&cte.query, &cte.alias.name) {
                    widen_anchor(&mut cte.query.body, self.source.as_ref());
                }
            }
        }
        drop_plus_in_limits(query);
        alias_projection(&mut query.body, self.source.as_ref());
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        for from in &mut select.from {
            canon_using(from);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &mut ObjectName) -> ControlFlow<()> {
        canon_name(relation);
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if let TableFactor::NestedJoin {
            table_with_joins, ..
        } = factor
        {
            canon_using(table_with_joins);
        }
        name_values_columns(factor, &mut self.values_seen);
        let (TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. }) = factor else {
            return ControlFlow::Continue(());
        };
        if let Some(alias) = alias {
            canon_ident(&mut alias.name);
            for col in &mut alias.columns {
                canon_ident(&mut col.name);
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        sized_cast(expr);
        match expr {
            Expr::Identifier(id) => canon_ident(id),
            Expr::CompoundIdentifier(ids) => ids.iter_mut().for_each(canon_ident),
            Expr::Function(f) => {
                for part in &mut f.name.0 {
                    if let ObjectNamePart::Identifier(id) = part
                        && id.quote_style.is_none()
                    {
                        id.value = id.value.to_ascii_lowercase();
                    }
                }
            }
            Expr::Cast {
                kind,
                expr: inner,
                data_type,
                ..
            } => engine_cast(kind, inner, data_type),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        number_literal(expr);
        unary_plus(expr);
        unary_minus(expr);
        ceil_floor(expr);
        time_cast(expr);
        timestamp_cast(expr);
        timestamp_tz_cast(expr);
        decode_case(expr);
        case_marker(expr);
        ControlFlow::Continue(())
    }
}

/// A `VALUES` list used as a table names its columns `COLUMN1`, `COLUMN2`, …
/// in Snowflake; the engine uses the lower-case `column1`, which no quoted,
/// upper-cased reference would match. Give the list a column list of the
/// Snowflake names unless the query wrote one. An alias the query didn't
/// write is made up (`$VALUES1`, `$VALUES2`, …), as the engine needs one to rename columns.
fn name_values_columns(factor: &mut TableFactor, seen: &mut usize) {
    let TableFactor::Derived {
        subquery, alias, ..
    } = factor
    else {
        return;
    };
    let SetExpr::Values(values) = subquery.body.as_ref() else {
        return;
    };
    if alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
        return;
    }
    let width = values.rows.first().map_or(0, |row| row.content.len());
    let columns = (1..=width)
        .map(|n| TableAliasColumnDef::from_name(format!("COLUMN{n}")))
        .collect();
    if let Some(alias) = alias {
        alias.columns = columns;
        return;
    }
    *seen += 1;
    *alias = Some(TableAlias {
        explicit: true,
        name: Ident::new(format!("$VALUES{seen}")),
        columns,
        at: None,
    });
}

/// A number literal as Snowflake types it: the smallest `NUMBER(p,s)` that
/// holds its value, so `1.50` is `NUMBER(2,1)`, `1e2` is `NUMBER(3,0)` and
/// `0.5` is `NUMBER(2,1)`. The engine reads a number with a point as a
/// `DECIMAL` of the digits written, so the literal is rewritten in its
/// shortest form (`1.5`, `100`); a fraction under one also gets a cast, as
/// the engine doesn't count the zero before the point. A number with more
/// than 38 digits is a `DOUBLE`.
///
/// It runs after the expression's children are visited: the cast it adds
/// holds a literal that would otherwise be visited again.
fn number_literal(expr: &mut Expr) {
    let Expr::Value(value) = expr else {
        return;
    };
    let sqlparser::ast::Value::Number(text, long) = &mut value.value else {
        return;
    };
    let Some((digits, scale)) = canonical_number(text) else {
        if is_number(text) {
            let source = sqlparser::ast::Value::SingleQuotedString(text.clone());
            *expr = Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(Expr::value(source)),
                data_type: DataType::Double(ExactNumberInfo::None),
                format: None,
            };
        }
        return;
    };
    let whole = digits.len().saturating_sub(scale);
    *text = if scale == 0 {
        digits
    } else if whole == 0 {
        format!("0.{digits:0>scale$}")
    } else {
        format!("{}.{}", &digits[..whole], &digits[whole..])
    };
    if whole == 0
        && let (Ok(s), Ok(p)) = (i64::try_from(scale), u64::try_from(scale + 1))
        && (1..i64::from(MAX_NUMBER_PRECISION)).contains(&s)
    {
        let literal = Expr::value(sqlparser::ast::Value::Number(text.clone(), *long));
        *expr = Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(literal),
            data_type: DataType::Decimal(ExactNumberInfo::PrecisionAndScale(p, s)),
            format: None,
        };
    }
}

/// Whether `text` is a number: digits with an optional point and exponent.
fn is_number(text: &str) -> bool {
    let mantissa = text.split(['e', 'E']).next().unwrap_or_default();
    let exponent = text.split_once(['e', 'E']).map(|(_, e)| e);
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    !(whole.is_empty() && fraction.is_empty())
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
        && exponent.is_none_or(|e| e.parse::<i32>().is_ok())
}

/// `text` (`007.10`, `1.5e3`) as the digits of its value, without leading
/// zeros or trailing zeros after the point, and the number of those digits
/// after the point: `("71", 1)`, `("1500", 0)`. `None` unless `text` is a
/// number of at most 38 digits.
fn canonical_number(text: &str) -> Option<(String, usize)> {
    if !is_number(text) {
        return None;
    }
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i64>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = format!("{whole}{fraction}");
    let mut scale = i64::try_from(fraction.len()).ok()? - exponent;
    while scale > 0 && digits.ends_with('0') {
        digits.pop();
        scale -= 1;
    }
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(("0".into(), 0));
    }
    let mut digits = digits.to_string();
    if scale < 0 {
        digits.push_str(
            &"0".repeat(
                usize::try_from(-scale)
                    .ok()
                    .filter(|n| *n <= MAX_PRECISION)?,
            ),
        );
        scale = 0;
    }
    let scale = usize::try_from(scale).ok()?;
    (digits.len().max(scale) <= MAX_PRECISION).then_some((digits, scale))
}

/// A cast as the engine runs it. Snowflake's fixed-point types (`NUMBER`,
/// `DECIMAL` without arguments, `INT` and the other integer names) all mean
/// `NUMBER(p,s)`, `(38,0)` by default: a cast to one rounds half away from
/// zero and fails on a value with too many digits. The engine knows no
/// `NUMBER`, reads `DECIMAL` as `(38,10)` and truncates when it casts to an
/// integer, so each becomes the engine's `DECIMAL(p,s)`, the type tables store
/// numbers as. An integer name then casts on to the engine's 64-bit integer,
/// which its string functions take where they don't take a `DECIMAL`.
///
/// `FLOAT` and its synonyms are 64-bit in Snowflake, where the engine reads
/// `FLOAT` and `REAL` as 32-bit; each becomes `DOUBLE`.
fn engine_cast(kind: &CastKind, inner: &mut Box<Expr>, data_type: &mut DataType) {
    let text = data_type.to_string();
    let name = text.split('(').next().unwrap_or_default().trim();
    let integer = matches!(
        name.to_ascii_uppercase().as_str(),
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT"
    );
    match crate::types::sf_type(&text) {
        Ok(SfType::Number { precision, scale }) => {
            let decimal = DataType::Decimal(ExactNumberInfo::PrecisionAndScale(
                u64::from(precision),
                i64::from(scale),
            ));
            if integer {
                let kind = match kind {
                    CastKind::TryCast | CastKind::SafeCast => kind.clone(),
                    CastKind::Cast | CastKind::DoubleColon => CastKind::Cast,
                };
                let source =
                    std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
                **inner = Expr::Cast {
                    kind,
                    expr: Box::new(source),
                    data_type: decimal,
                    format: None,
                };
                *data_type = DataType::BigInt(None);
            } else {
                *data_type = decimal;
            }
        }
        Ok(SfType::Float) => *data_type = DataType::Double(ExactNumberInfo::None),
        _ => {}
    }
}

/// The length of a cast to `VARCHAR` (or `STRING`, `TEXT`) written without
/// one. A table column declared that way is `VARCHAR(16777216)`.
pub const CAST_VARCHAR_LENGTH: u32 = 134_217_728;

/// The length of a cast to `BINARY` written without one. A table column
/// declared that way is `BINARY(8388608)`.
pub const CAST_BINARY_LENGTH: u32 = 67_108_864;

/// A cast to a string or binary type, as the engine function that keeps its
/// length (`snowmock_cast_varchar(x, n, try)`, `snowmock_cast_binary(…)`): the
/// engine's own casts to text and bytes have none. `CHAR` without a length is
/// `CHAR(1)`.
fn sized_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        ..
    } = expr
    else {
        return;
    };
    let text = data_type.to_string();
    let (function, length) = match crate::types::sf_type(&text) {
        Ok(SfType::Varchar { length }) if text.contains('(') => ("snowmock_cast_varchar", length),
        Ok(SfType::Varchar { length: 1 }) => ("snowmock_cast_varchar", 1),
        Ok(SfType::Varchar { .. }) => ("snowmock_cast_varchar", CAST_VARCHAR_LENGTH),
        Ok(SfType::Binary { length }) if text.contains('(') => ("snowmock_cast_binary", length),
        Ok(SfType::Binary { .. }) => ("snowmock_cast_binary", CAST_BINARY_LENGTH),
        _ => return,
    };
    let try_ = matches!(kind, CastKind::TryCast | CastKind::SafeCast);
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    *expr = call(
        function,
        vec![
            source,
            Expr::value(sqlparser::ast::Value::Number(length.to_string(), false)),
            Expr::value(sqlparser::ast::Value::Boolean(try_)),
        ],
    );
}

/// A cast to `TIME(n)` (`TIME` is `TIME(9)`), as the engine's cast to `TIME`
/// inside `snowmock_time_scale(…, n)`, which cuts the value to `n` digits and
/// gives the result that scale: the engine's `TIME` has none.
///
/// It runs after the expression's children are visited, so the cast it adds
/// is not rewritten again.
fn time_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        format,
    } = expr
    else {
        return;
    };
    let Ok(SfType::Time { scale }) = crate::types::sf_type(&data_type.to_string()) else {
        return;
    };
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    let cast = Expr::Cast {
        kind: kind.clone(),
        expr: Box::new(source),
        data_type: DataType::Time(None, TimezoneInfo::None),
        format: format.take(),
    };
    *expr = call(
        "snowmock_time_scale",
        vec![
            cast,
            Expr::value(sqlparser::ast::Value::Number(scale.to_string(), false)),
        ],
    );
}

/// A cast to `TIMESTAMP_NTZ(n)` or `TIMESTAMP_LTZ(n)` (`TIMESTAMP` is
/// `TIMESTAMP_NTZ(9)`, a type without a scale is `(9)`), as the engine's cast
/// to `TIMESTAMP` inside `snowmock_timestamp_scale(…, n, ltz)`, which cuts the
/// value to `n` digits and gives the result its scale and zone: the engine
/// does not read Snowflake's spellings and has no scale. A cast to
/// `TIMESTAMP_LTZ` has `snowmock_to_ltz` (or `snowmock_try_to_ltz`) inside
/// instead, which reads the value in the session zone. `TIMESTAMP_TZ` is
/// rewritten by [`timestamp_tz_cast`].
///
/// It runs after the expression's children are visited, so the cast it adds
/// is not rewritten again.
fn timestamp_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        format,
    } = expr
    else {
        return;
    };
    let (scale, ltz) = match crate::types::sf_type(&data_type.to_string()) {
        Ok(SfType::TimestampNtz { scale }) => (scale, false),
        Ok(SfType::TimestampLtz { scale }) => (scale, true),
        _ => return,
    };
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    // A zoneless value is read as a wall clock in the session zone, which the
    // engine's cast doesn't know, and a string's offset is lost in it.
    let cast = if ltz && format.is_none() {
        let function = match kind {
            CastKind::TryCast | CastKind::SafeCast => "snowmock_try_to_ltz",
            CastKind::Cast | CastKind::DoubleColon => "snowmock_to_ltz",
        };
        call(function, vec![source])
    } else {
        Expr::Cast {
            kind: kind.clone(),
            expr: Box::new(source),
            data_type: DataType::Timestamp(None, TimezoneInfo::None),
            format: format.take(),
        }
    };
    *expr = call(
        "snowmock_timestamp_scale",
        vec![
            cast,
            Expr::value(sqlparser::ast::Value::Number(scale.to_string(), false)),
            Expr::value(sqlparser::ast::Value::Boolean(ltz)),
        ],
    );
}

/// A cast to `TIMESTAMP_TZ(n)` (`TIMESTAMP_TZ` is `(9)`), as the engine
/// function `snowmock_timestamp_tz(x, n, try)`: the engine's own cast to a
/// timestamp drops an offset, so the function reads the source itself, keeps
/// the offset and cuts the value to `n` digits.
///
/// It runs after the expression's children are visited, so a cast inside it
/// has already been rewritten.
fn timestamp_tz_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        ..
    } = expr
    else {
        return;
    };
    let Ok(SfType::TimestampTz { scale }) = crate::types::sf_type(&data_type.to_string()) else {
        return;
    };
    let try_ = matches!(kind, CastKind::TryCast | CastKind::SafeCast);
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    *expr = call(
        "snowmock_timestamp_tz",
        vec![
            source,
            Expr::value(sqlparser::ast::Value::Number(scale.to_string(), false)),
            Expr::value(sqlparser::ast::Value::Boolean(try_)),
        ],
    );
}

/// A `+` before a `LIMIT` or `OFFSET` count is dropped before [`unary_plus`]
/// sees it: the engine needs an integer there, and `snowmock_plus` gives a
/// `DECIMAL`. (Snowflake itself rejects such a sign with a syntax error.)
fn drop_plus_in_limits(query: &mut Query) {
    use sqlparser::ast::{LimitClause, UnaryOperator};
    fn strip(expr: &mut Expr) {
        while let Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr: inner,
        } = expr
        {
            let inner = std::mem::replace(
                inner.as_mut(),
                Expr::Value(sqlparser::ast::Value::Null.into()),
            );
            *expr = inner;
        }
    }
    match &mut query.limit_clause {
        Some(LimitClause::LimitOffset { limit, offset, .. }) => {
            if let Some(limit) = limit {
                strip(limit);
            }
            if let Some(offset) = offset {
                strip(&mut offset.value);
            }
        }
        Some(LimitClause::OffsetCommaLimit { offset, limit }) => {
            strip(offset);
            strip(limit);
        }
        None => {}
    }
}

/// `+x` as `snowmock_plus(x)`: the engine drops a unary plus, but Snowflake
/// types the result one digit wider, as `ABS` does (`+5` is `NUMBER(2,0)`).
fn unary_plus(expr: &mut Expr) {
    if let Expr::UnaryOp {
        op: sqlparser::ast::UnaryOperator::Plus,
        expr: inner,
    } = expr
    {
        let inner = std::mem::replace(
            inner.as_mut(),
            Expr::Value(sqlparser::ast::Value::Null.into()),
        );
        *expr = call("snowmock_plus", vec![inner]);
    }
}

/// `-x` as `snowmock_neg(x)` for anything but a literal: the engine refuses a
/// minus over a string, which Snowflake reads as a `FLOAT` (#268). A literal
/// (`-5`, `-(2.50)`, `-'1'`) and a stack of signs keep the engine's own
/// handling, and the number literal types and the `001005` check apply.
fn unary_minus(expr: &mut Expr) {
    fn literal_or_sign(e: &Expr) -> bool {
        match e {
            Expr::Value(_) | Expr::UnaryOp { .. } => true,
            Expr::Nested(inner) => literal_or_sign(inner),
            _ => false,
        }
    }
    if let Expr::UnaryOp {
        op: sqlparser::ast::UnaryOperator::Minus,
        expr: inner,
    } = expr
        && !literal_or_sign(inner)
    {
        let inner = std::mem::replace(
            inner.as_mut(),
            Expr::Value(sqlparser::ast::Value::Null.into()),
        );
        *expr = call("snowmock_neg", vec![inner]);
    }
}

/// `CEIL(x)` and `FLOOR(x)` as `snowmock_ceil(x)` and `snowmock_floor(x)`: the
/// engine plans them without asking the planners that type the result as
/// Snowflake does. A scale (`CEIL(x, 1)`) is passed on as a second argument.
/// The parser takes only a plain number there; any other scale (a negative
/// number, a cast, a column) makes it a call of an ordinary function, which
/// [`scaled_ceil_floor`] renames (#264).
fn ceil_floor(expr: &mut Expr) {
    if let Expr::Function(f) = expr {
        scaled_ceil_floor(f);
        return;
    }
    let (name, field) = match expr {
        Expr::Ceil { field, .. } => ("snowmock_ceil", field),
        Expr::Floor { field, .. } => ("snowmock_floor", field),
        _ => return,
    };
    let scale = match field {
        sqlparser::ast::CeilFloorKind::DateTimeField(sqlparser::ast::DateTimeField::NoDateTime) => {
            None
        }
        sqlparser::ast::CeilFloorKind::Scale(value) => Some(Expr::Value(value.clone())),
        sqlparser::ast::CeilFloorKind::DateTimeField(_) => return,
    };
    if let Expr::Ceil { expr: inner, .. } | Expr::Floor { expr: inner, .. } = expr {
        let inner = std::mem::replace(
            inner.as_mut(),
            Expr::Value(sqlparser::ast::Value::Null.into()),
        );
        let mut args = vec![inner];
        args.extend(scale);
        *expr = call(name, args);
    }
}

/// `CEIL(x, k)` and `FLOOR(x, k)` with a scale that is not a plain number
/// (`-1`, `y::int`, a column) are read as calls of a function named `ceil` or
/// `floor`: rename them like the form with a plain number.
fn scaled_ceil_floor(f: &mut Function) {
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
        return;
    };
    let engine = match name.value.to_ascii_lowercase().as_str() {
        "ceil" if name.quote_style.is_none() => "snowmock_ceil",
        "floor" if name.quote_style.is_none() => "snowmock_floor",
        _ => return,
    };
    let FunctionArguments::List(list) = &f.args else {
        return;
    };
    let plain = f.over.is_none()
        && f.filter.is_none()
        && f.within_group.is_empty()
        && list.clauses.is_empty()
        && list.duplicate_treatment.is_none()
        && list.args.len() == 2
        && list
            .args
            .iter()
            .all(|arg| matches!(arg, FunctionArg::Unnamed(FunctionArgExpr::Expr(_))));
    if plain {
        f.name = ObjectName::from(vec![Ident::new(engine)]);
    }
}

/// A call to the engine function `name` with `args`.
fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function(Function {
        name: ObjectName::from(vec![Ident::new(name)]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: args
                .into_iter()
                .map(|e| FunctionArg::Unnamed(FunctionArgExpr::Expr(e)))
                .collect(),
            clauses: Vec::new(),
        }),
        within_group: Vec::new(),
        filter: None,
        null_treatment: None,
        over: None,
    })
}

/// `DECODE(e, s1, r1, …[, default])` as `CASE WHEN e IS NOT DISTINCT FROM s1
/// THEN r1 … ELSE default END`: Snowflake's `DECODE` is that conditional (a
/// NULL matches a NULL), typed like a `CASE`; the name is otherwise the
/// engine's two-argument decoding function. It runs before [`case_marker`],
/// which then wraps the `CASE`. A call with fewer than three arguments is left
/// for the engine, which fails it as Snowflake does (`snowmock-exec`,
/// `decode.rs`).
fn decode_case(expr: &mut Expr) {
    let Expr::Function(f) = expr else {
        return;
    };
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
        return;
    };
    if name.quote_style.is_some()
        || !name.value.eq_ignore_ascii_case("decode")
        || f.over.is_some()
        || f.filter.is_some()
        || !f.within_group.is_empty()
    {
        return;
    }
    let FunctionArguments::List(list) = &mut f.args else {
        return;
    };
    if list.args.len() < 3 || !list.clauses.is_empty() || list.duplicate_treatment.is_some() {
        return;
    }
    let Some(args) = list
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e.clone()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let mut args = args.into_iter();
    let Some(subject) = args.next() else {
        return;
    };
    let mut rest: Vec<Expr> = args.collect();
    let else_result = if rest.len() % 2 == 1 {
        rest.pop().map(Box::new)
    } else {
        None
    };
    let mut conditions = Vec::with_capacity(rest.len() / 2);
    let mut pairs = rest.into_iter();
    while let (Some(search), Some(result)) = (pairs.next(), pairs.next()) {
        conditions.push(CaseWhen {
            condition: Expr::IsNotDistinctFrom(Box::new(subject.clone()), Box::new(search)),
            result,
        });
    }
    *expr = Expr::Case {
        case_token: sqlparser::tokenizer::TokenWithSpan::wrap(sqlparser::tokenizer::Token::EOF)
            .into(),
        end_token: sqlparser::tokenizer::TokenWithSpan::wrap(sqlparser::tokenizer::Token::EOF)
            .into(),
        operand: None,
        conditions,
        else_result,
    };
}

/// A `CASE`, inside `snowmock_case(…)`: the engine plans `CASE` without
/// asking a planner, and snowmock's (`snowmock-exec`, `branches.rs`) gives the
/// result the longest length or largest scale of its branches, as Snowflake
/// does.
///
/// It runs after the expression's children are visited, so the `CASE` it
/// wraps is not wrapped again.
fn case_marker(expr: &mut Expr) {
    if !matches!(expr, Expr::Case { .. }) {
        return;
    }
    let case = std::mem::replace(expr, Expr::value(sqlparser::ast::Value::Null));
    *expr = call("snowmock_case", vec![case]);
}

/// A wildcard's qualifier (`t.*`) and `EXCLUDE` names, which the visitor
/// doesn't reach, made canonical like every other identifier (#143).
fn canon_wildcard(item: &mut SelectItem) {
    let options = match item {
        SelectItem::QualifiedWildcard(kind, options) => {
            if let SelectItemQualifiedWildcardKind::ObjectName(name) = kind {
                canon_name(name);
            }
            options
        }
        SelectItem::Wildcard(options) => options,
        _ => return,
    };
    match &mut options.opt_exclude {
        Some(ExcludeSelectItem::Single(name)) => canon_name(name),
        Some(ExcludeSelectItem::Multiple(names)) => names.iter_mut().for_each(canon_name),
        None => {}
    }
    match &mut options.opt_rename {
        Some(RenameSelectItem::Single(r)) => {
            canon_ident(&mut r.ident);
            canon_ident(&mut r.alias);
        }
        Some(RenameSelectItem::Multiple(renames)) => {
            for r in renames {
                canon_ident(&mut r.ident);
                canon_ident(&mut r.alias);
            }
        }
        None => {}
    }
}

/// Separates a column name from the number that keeps a repeat of it
/// distinct in the engine (see [`column_name`]).
const REPEAT: char = '\u{1f}';

/// The Snowflake name of an engine result column. Snowflake lets a result
/// repeat a name (`select 7, 7`; recorded in #139) but the engine does not, so
/// within one projection the second `A` is aliased `A` + U+001F + `2`, the
/// third `A` + U+001F + `3`, and so on. The separator is a control character
/// so that it can't clash with a name someone wrote.
#[must_use]
pub fn column_name(engine: &str) -> &str {
    engine.split_once(REPEAT).map_or(engine, |(name, _)| name)
}

/// Gives every projected expression of every SELECT in `body` an alias with
/// its Snowflake column name, made distinct within the projection as
/// [`column_name`] describes. Wildcards keep the table's column names.
fn alias_projection(body: &mut SetExpr, source: Option<&Source>) {
    match body {
        SetExpr::Select(select) => {
            // Only parsed again when an item needs it: a SELECT already
            // aliased here (a recursive CTE's anchor) has no unaliased items.
            let texts = source
                .filter(|_| select.projection.iter().any(named_by_text))
                .and_then(|source| source.items(select));
            let mut seen: BTreeMap<String, usize> = BTreeMap::new();
            for (i, item) in select.projection.iter_mut().enumerate() {
                canon_wildcard(item);
                let text = texts.as_ref().and_then(|t| t.get(i)).copied();
                let Some(name) = output_name(item, text) else {
                    continue;
                };
                let count = seen.entry(name.clone()).or_insert(0);
                *count += 1;
                let alias = Ident::with_quote('"', repeat_name(name, *count));
                *item = match std::mem::replace(
                    item,
                    SelectItem::Wildcard(WildcardAdditionalOptions::default()),
                ) {
                    SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                        SelectItem::ExprWithAlias { expr, alias }
                    }
                    other => other,
                };
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            alias_projection(left, source);
            alias_projection(right, source);
        }
        SetExpr::Query(q) => alias_projection(&mut q.body, source),
        _ => {}
    }
}

/// The number in the name of a key that `using::Rewriter::hide_keys` renamed;
/// repeats count from 1.
pub(crate) const HIDDEN: usize = 0;

/// The engine name of the `count`th column called `name` in a projection.
pub(crate) fn repeat_name(name: String, count: usize) -> String {
    if count == 1 {
        name
    } else {
        format!("{name}{REPEAT}{count}")
    }
}

/// Aliases every named item, the repeats as [`column_name`] describes.
pub(crate) fn number_repeats(items: Vec<SelectItem>) -> Vec<SelectItem> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    items
        .into_iter()
        .map(|item| {
            let Some(name) = result_name(&item) else {
                return item;
            };
            let count = seen.entry(name.clone()).or_insert(0);
            *count += 1;
            let alias = Ident::with_quote('"', repeat_name(name, *count));
            match item {
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    SelectItem::ExprWithAlias { expr, alias }
                }
                other => other,
            }
        })
        .collect()
}

/// The Snowflake name of a projected item that is a column or has an alias:
/// what [`column_name`] gives for its engine name.
fn result_name(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(column_name(&alias.value).to_string()),
        SelectItem::UnnamedExpr(expr) => {
            column_ref(expr).map(|id| column_name(&id.value).to_string())
        }
        _ => None,
    }
}

/// The engine names of the columns a query gives, when its SELECT list
/// names them all (no wildcard); a set operation has those of its left side.
fn known_columns(body: &SetExpr) -> Option<Vec<String>> {
    match body {
        SetExpr::Select(select) => select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
                SelectItem::UnnamedExpr(expr) => column_ref(expr).map(|id| id.value.clone()),
                _ => None,
            })
            .collect(),
        SetExpr::SetOperation { left, .. } => known_columns(left),
        SetExpr::Query(q) => known_columns(&q.body),
        _ => None,
    }
}

/// The names of the repeats in one SELECT list, as [`repeated_outputs`].
fn repeated_in(select: &Select, ctes: &Repeated) -> BTreeSet<String> {
    let mut repeated = BTreeSet::new();
    for item in &select.projection {
        let qualifier = match item {
            SelectItem::ExprWithAlias { alias, .. } if is_repeat(&alias.value) => {
                repeated.insert(column_name(&alias.value).to_string());
                continue;
            }
            SelectItem::Wildcard(_) => None,
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), _) => {
                parts(name).pop()
            }
            _ => continue,
        };
        // A wildcard passes on what its sources repeat.
        for from in &select.from {
            let joined = from.joins.iter().map(|join| &join.relation);
            for factor in std::iter::once(&from.relation).chain(joined) {
                passed_on(factor, qualifier.as_deref(), ctes, &mut repeated);
            }
        }
    }
    repeated
}

/// Adds the names that `factor` repeats, as a wildcard with `qualifier` gives
/// them: unlike in a reference, the column list of an alias counts.
fn passed_on(
    factor: &TableFactor,
    qualifier: Option<&str>,
    ctes: &Repeated,
    out: &mut BTreeSet<String>,
) {
    let (name, alias, inner) = match factor {
        TableFactor::Derived {
            subquery, alias, ..
        } => (None, alias, repeated_outputs(&subquery.body, ctes)),
        TableFactor::Table { name, alias, .. } => {
            let [ObjectNamePart::Identifier(id)] = name.0.as_slice() else {
                return;
            };
            let Some(names) = ctes.get(&id.value) else {
                return;
            };
            (Some(&id.value), alias, names.clone())
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            passed_on(&table_with_joins.relation, qualifier, ctes, out);
            for join in &table_with_joins.joins {
                passed_on(&join.relation, qualifier, ctes, out);
            }
            return;
        }
        _ => return,
    };
    let called = alias.as_ref().map(|a| &a.name.value).or(name);
    if qualifier.is_none_or(|q| called.is_some_and(|c| c == q)) {
        out.extend(source_repeats(alias.as_ref(), inner));
    }
}

/// Whether an engine name has a repeat's number, which [`HIDDEN`] isn't.
fn is_repeat(engine: &str) -> bool {
    let name = column_name(engine);
    name != engine && engine != repeat_name(name.to_string(), HIDDEN)
}

/// The names of the columns of a subquery or CTE, when known. An alias with a
/// column list gives others, unless the list only writes out the same names
/// ([`crate::using`] adds such lists).
fn source_columns(alias: Option<&TableAlias>, body: &SetExpr) -> Option<BTreeSet<String>> {
    let shown = |name: &str| column_name(name).to_string();
    let known: BTreeSet<String> = known_columns(body)?.iter().map(|c| shown(c)).collect();
    let list = alias.map_or(&[][..], |a| &a.columns);
    let listed: BTreeSet<String> = list.iter().map(|c| shown(&c.name.value)).collect();
    (list.is_empty() || listed == known).then_some(known)
}

/// The names a query's result repeats: those of the aliases that carry a
/// repeat suffix, at whatever depth wildcards take them from. A set operation
/// has the names of its left side.
fn repeated_outputs(body: &SetExpr, ctes: &Repeated) -> BTreeSet<String> {
    match body {
        SetExpr::Select(select) => repeated_in(select, ctes),
        SetExpr::SetOperation { left, .. } => repeated_outputs(left, ctes),
        SetExpr::Query(q) => repeated_outputs(&q.body, ctes),
        _ => BTreeSet::new(),
    }
}

/// The names a CTE repeats: those of its column list when it has one
/// (`c(b, a) as (…)`; a list can repeat a name itself), otherwise those
/// `inner` repeats. A column list on a derived table or on a reference
/// (`d(b, a)`) doesn't count: Snowflake checks the inner names first (recorded
/// 2026-12-19, #142).
fn source_repeats(alias: Option<&TableAlias>, inner: BTreeSet<String>) -> BTreeSet<String> {
    let Some(alias) = alias.filter(|a| !a.columns.is_empty()) else {
        return inner;
    };
    let mut seen = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    for column in &alias.columns {
        let mut id = column.name.clone();
        canon_ident(&mut id);
        let name = column_name(&id.value).to_string();
        if !seen.insert(name.clone()) {
            repeated.insert(name);
        }
    }
    repeated
}

/// Whether the identifier comes from the statement text. The columns a
/// wildcard is expanded to don't: they name what the user didn't.
fn written(id: &Ident) -> bool {
    id.span != Span::empty()
}

/// The column references of an expression tree, not those of the subqueries
/// inside it: unqualified ones, and the qualifier of qualified ones.
#[derive(Default)]
struct References {
    depth: usize,
    found: Vec<(Option<String>, String)>,
}

impl Visitor for References {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.depth == 0 {
            match expr {
                Expr::Identifier(id) if written(id) => self.found.push((None, id.value.clone())),
                Expr::CompoundIdentifier(ids) if ids.len() >= 2 && written(&ids[ids.len() - 1]) => {
                    self.found.push((
                        Some(ids[ids.len() - 2].value.clone()),
                        ids[ids.len() - 1].value.clone(),
                    ));
                }
                _ => {}
            }
        }
        ControlFlow::Continue(())
    }
}

/// What a SELECT reads from its FROM: the columns its sources give, `None`
/// when some source's columns aren't known, and the names a column can be
/// qualified by.
struct Inputs {
    columns: Option<BTreeSet<String>>,
    qualifiers: BTreeSet<String>,
}

/// The names that a source of a FROM repeats, after the qualifiers that reach it.
type Repeats = (Vec<String>, BTreeSet<String>);

/// The repeated names of each CTE.
type Repeated = BTreeMap<String, BTreeSet<String>>;

/// Finds a reference from a subquery to a name that the outer query repeats
/// (`002028`, #236): one that no FROM between them gives.
struct Correlated<'a> {
    /// What the outer query's FROM gives with a repeated name.
    sources: &'a [Repeats],
    ambiguity: &'a Ambiguity<'a>,
    /// The subqueries around the reference, outermost first.
    scopes: Vec<Inputs>,
    /// How many subqueries in a FROM clause (they can't see the outer query).
    derived: usize,
    found: Option<String>,
}

impl Visitor for Correlated<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.scopes.push(match &*query.body {
            SetExpr::Select(select) => {
                let mut inputs = self.ambiguity.inputs(select);
                // The subquery's own aliases are names too (ORDER BY, WHERE,
                // GROUP BY and HAVING may use them), but not an unaliased
                // column, which only repeats the name of its input.
                if let Some(columns) = &mut inputs.columns {
                    columns.extend(select.projection.iter().filter_map(|item| match item {
                        SelectItem::ExprWithAlias { expr, alias }
                            if column_ref(expr).is_none_or(|c| c.value != alias.value) =>
                        {
                            Some(column_name(&alias.value).to_string())
                        }
                        _ => None,
                    }));
                }
                inputs
            }
            _ => Inputs {
                columns: None,
                qualifiers: BTreeSet::new(),
            },
        });
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.scopes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if matches!(factor, TableFactor::Derived { .. }) {
            self.derived += 1;
        }
        ControlFlow::Continue(())
    }

    fn post_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if matches!(factor, TableFactor::Derived { .. }) {
            self.derived -= 1;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.derived > 0 || self.scopes.is_empty() {
            return ControlFlow::Continue(());
        }
        let (qualifier, name) = match expr {
            Expr::Identifier(id) if written(id) => (None, &id.value),
            Expr::CompoundIdentifier(ids) if ids.len() >= 2 && written(&ids[ids.len() - 1]) => {
                (Some(&ids[ids.len() - 2].value), &ids[ids.len() - 1].value)
            }
            _ => return ControlFlow::Continue(()),
        };
        // The nearest FROM that gives the name decides; one whose columns
        // aren't known might.
        for scope in self.scopes.iter().rev() {
            let gives = match qualifier {
                Some(q) => scope.qualifiers.contains(q),
                None => scope
                    .columns
                    .as_ref()
                    .is_none_or(|columns| columns.contains(name)),
            };
            if gives {
                return ControlFlow::Continue(());
            }
        }
        let hit = self.sources.iter().any(|(quals, names)| {
            names.contains(name) && qualifier.is_none_or(|q| quals.contains(q))
        });
        if hit {
            self.found.get_or_insert_with(|| name.clone());
        }
        ControlFlow::Continue(())
    }
}

/// Whether `sources` repeat `name`, read with `qualifier`.
fn repeats(sources: &[Repeats], qualifier: Option<&String>, name: &str) -> bool {
    sources
        .iter()
        .any(|(quals, names)| names.contains(name) && qualifier.is_none_or(|q| quals.contains(q)))
}

/// Finds a reference to a name that some result repeats (`002028`, #142).
struct Ambiguity<'a> {
    ctes: Repeated,
    /// The column names of each CTE, when known.
    cte_columns: BTreeMap<String, BTreeSet<String>>,
    /// The columns of a table, by its full name, when known.
    columns: &'a ColumnsOf<'a>,
    error: Option<snowmock_core::SfError>,
}

impl Ambiguity<'_> {
    /// What `select`'s FROM gives.
    fn inputs(&self, select: &Select) -> Inputs {
        let mut inputs = Inputs {
            columns: Some(BTreeSet::new()),
            qualifiers: BTreeSet::new(),
        };
        for from in &select.from {
            self.add_inputs(&from.relation, &mut inputs);
            for join in &from.joins {
                self.add_inputs(&join.relation, &mut inputs);
            }
        }
        inputs
    }

    fn add_inputs(&self, factor: &TableFactor, inputs: &mut Inputs) {
        let alias = |alias: &Option<TableAlias>| alias.as_ref().map(|a| a.name.value.clone());
        let mut known: Option<BTreeSet<String>> = None;
        match factor {
            TableFactor::Derived {
                lateral: false,
                subquery,
                alias: a,
                ..
            } => {
                inputs.qualifiers.extend(alias(a));
                known = source_columns(a.as_ref(), &subquery.body);
            }
            TableFactor::Table {
                name,
                alias: a,
                args: None,
                ..
            } => {
                let names: Vec<String> = name
                    .0
                    .iter()
                    .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
                    .collect();
                inputs
                    .qualifiers
                    .extend(alias(a).or_else(|| names.last().cloned()));
                if a.as_ref().is_none_or(|a| a.columns.is_empty()) {
                    known = match names.as_slice() {
                        [one] if self.ctes.contains_key(one) => self.cte_columns.get(one).cloned(),
                        _ => (self.columns)(&names).map(|c| c.into_iter().collect()),
                    };
                }
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: a,
            } => {
                inputs.qualifiers.extend(alias(a));
                self.add_inputs(&table_with_joins.relation, inputs);
                for join in &table_with_joins.joins {
                    self.add_inputs(&join.relation, inputs);
                }
                return;
            }
            TableFactor::Derived { alias: a, .. } | TableFactor::Table { alias: a, .. } => {
                inputs.qualifiers.extend(alias(a));
            }
            _ => {}
        }
        inputs.columns = match (inputs.columns.take(), known) {
            (Some(mut all), Some(columns)) => {
                all.extend(columns);
                Some(all)
            }
            _ => None,
        };
    }

    fn fail(name: &str) -> snowmock_core::SfError {
        snowmock_core::SfError::new(
            "002028",
            "42601",
            format!("SQL compilation error:\nambiguous column name '{name}'"),
        )
    }

    /// What `factor` exposes with a repeated name: the qualifiers that reach
    /// it and the names.
    fn sources(&self, factor: &TableFactor, out: &mut Vec<Repeats>) {
        let mut add = |quals: Vec<String>, names: BTreeSet<String>| {
            if !names.is_empty() {
                out.push((quals, names));
            }
        };
        match factor {
            TableFactor::Derived {
                subquery, alias, ..
            } => add(
                alias.iter().map(|a| a.name.value.clone()).collect(),
                repeated_outputs(&subquery.body, &self.ctes),
            ),
            TableFactor::Table { name, alias, .. } => {
                if let [ObjectNamePart::Identifier(id)] = name.0.as_slice()
                    && let Some(names) = self.ctes.get(&id.value)
                {
                    let qual = alias.as_ref().map_or(&id.value, |a| &a.name.value);
                    add(vec![qual.clone()], names.clone());
                }
            }
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => {
                self.sources(&table_with_joins.relation, out);
                for join in &table_with_joins.joins {
                    self.sources(&join.relation, out);
                }
            }
            _ => {}
        }
    }

    /// Checks each `ON` condition in `tables` against the tables joined so far,
    /// the only ones it sees, and takes it out. Returns what those repeat.
    fn conditions(&mut self, tables: &mut TableWithJoins) -> Vec<Repeats> {
        use JoinOperator as J;
        let mut sources = self.nested_conditions(&mut tables.relation);
        for join in &mut tables.joins {
            sources.extend(self.nested_conditions(&mut join.relation));
            if let J::Join(on)
            | J::Inner(on)
            | J::Left(on)
            | J::LeftOuter(on)
            | J::Right(on)
            | J::RightOuter(on)
            | J::FullOuter(on)
            | J::CrossJoin(on) = &mut join.join_operator
            {
                self.references(&std::mem::replace(on, JoinConstraint::None), &sources);
            }
        }
        sources
    }

    fn nested_conditions(&mut self, factor: &mut TableFactor) -> Vec<Repeats> {
        if let TableFactor::NestedJoin {
            table_with_joins, ..
        } = factor
        {
            return self.conditions(table_with_joins);
        }
        let mut sources = Vec::new();
        self.sources(factor, &mut sources);
        sources
    }

    /// Fails when `node`, or a subquery in it, names what `sources` repeat.
    fn references(&mut self, node: &impl Visit, sources: &[Repeats]) {
        let mut refs = References::default();
        let _ = Visit::visit(node, &mut refs);
        for (qualifier, name) in refs.found {
            if repeats(sources, qualifier.as_ref(), &name) {
                self.error.get_or_insert_with(|| Self::fail(&name));
            }
        }
        let mut outer = Correlated {
            sources,
            ambiguity: self,
            scopes: Vec::new(),
            derived: 0,
            found: None,
        };
        let _ = Visit::visit(node, &mut outer);
        if let Some(name) = outer.found {
            self.error.get_or_insert_with(|| Self::fail(&name));
        }
    }

    /// A GROUP BY that names an alias this SELECT list repeats: an input
    /// column of that name would be the one meant, so it counts only when
    /// the FROM is known not to give one (recorded 2026-12-19, #236).
    fn group_by(&mut self, select: &Select) {
        let GroupByExpr::Expressions(exprs, _) = &select.group_by else {
            return;
        };
        let repeated = repeated_in(select, &self.ctes);
        if repeated.is_empty() {
            return;
        }
        let Some(inputs) = self.inputs(select).columns else {
            return;
        };
        let mut refs = References::default();
        let _ = Visit::visit(exprs, &mut refs);
        for (qualifier, name) in refs.found {
            if qualifier.is_none() && repeated.contains(&name) && !inputs.contains(&name) {
                self.error.get_or_insert_with(|| Self::fail(&name));
            }
        }
    }

    /// Fails when a wildcard's EXCLUDE, REPLACE or RENAME names what `sources`
    /// repeat.
    fn wildcard_options(&mut self, select: &Select, sources: &[Repeats]) {
        for item in &select.projection {
            let (qualifier, options) = match item {
                SelectItem::Wildcard(options) => (None, options),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    options,
                ) => (parts(name).pop(), options),
                _ => continue,
            };
            let excluded = match &options.opt_exclude {
                Some(ExcludeSelectItem::Single(name)) => std::slice::from_ref(name),
                Some(ExcludeSelectItem::Multiple(names)) => names,
                None => &[],
            };
            let mut names: Vec<String> = excluded.iter().filter_map(|n| parts(n).pop()).collect();
            if let Some(replace) = &options.opt_replace {
                names.extend(replace.items.iter().map(|item| {
                    // Still as written.
                    let mut name = item.column_name.clone();
                    canon_ident(&mut name);
                    name.value
                }));
            }
            match &options.opt_rename {
                Some(RenameSelectItem::Single(r)) => names.push(r.ident.value.clone()),
                Some(RenameSelectItem::Multiple(rs)) => {
                    names.extend(rs.iter().map(|r| r.ident.value.clone()));
                }
                None => {}
            }
            for name in names {
                if repeats(sources, qualifier.as_ref(), &name) {
                    self.error.get_or_insert_with(|| Self::fail(&name));
                }
            }
        }
    }

    /// An ORDER BY sees what the FROM gives, behind the aliases of the SELECT
    /// list.
    fn order_by(&mut self, query: &Query) {
        let (Some(order_by), SetExpr::Select(select)) = (&query.order_by, query.body.as_ref())
        else {
            return;
        };
        let mut sources = Vec::new();
        for from in &select.from {
            self.sources(&from.relation, &mut sources);
            for join in &from.joins {
                self.sources(&join.relation, &mut sources);
            }
        }
        for item in &select.projection {
            if let Some(name) = result_name(item) {
                for (_, names) in &mut sources {
                    names.remove(&name);
                }
            }
        }
        self.references(order_by, &sources);
    }

    fn select(&mut self, body: &SetExpr) {
        match body {
            SetExpr::Select(select) => {
                self.group_by(select);
                let mut sources = Vec::new();
                for from in &select.from {
                    self.sources(&from.relation, &mut sources);
                    for join in &from.joins {
                        self.sources(&join.relation, &mut sources);
                    }
                }
                if sources.is_empty() {
                    return;
                }
                self.wildcard_options(select, &sources);
                let mut select = select.clone();
                for from in &mut select.from {
                    self.conditions(from);
                }
                self.references(&*select, &sources);
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.select(left);
                self.select(right);
            }
            SetExpr::Query(q) => self.select(&q.body),
            _ => {}
        }
    }
}

impl Visitor for Ambiguity<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.select(&query.body);
        self.order_by(query);
        let outputs = repeated_outputs(&query.body, &self.ctes);
        if !outputs.is_empty() {
            let mut refs = References::default();
            let _ = Visit::visit(&query.order_by, &mut refs);
            for (qualifier, name) in refs.found {
                if qualifier.is_none() && outputs.contains(&name) {
                    self.error.get_or_insert_with(|| Self::fail(&name));
                }
            }
        }
        if self.error.is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

/// `002028` when `query` names a column that a subquery, a CTE or its own
/// SELECT list repeats. Runs on the query as the engine gets it, so that
/// repeats made by wildcards count.
fn check_ambiguous(query: &Query, columns: &ColumnsOf<'_>) -> snowmock_core::SfResult<()> {
    #[derive(Default)]
    struct Ctes {
        repeated: Repeated,
        columns: BTreeMap<String, BTreeSet<String>>,
    }
    impl Ctes {
        fn add(&mut self, query: &Query) {
            if let Some(with) = &query.with {
                for cte in &with.cte_tables {
                    let name = cte.alias.name.value.clone();
                    if let Some(known) = source_columns(Some(&cte.alias), &cte.query.body) {
                        self.columns.insert(name.clone(), known);
                    }
                    let inner = repeated_outputs(&cte.query.body, &self.repeated);
                    self.repeated
                        .insert(name, source_repeats(Some(&cte.alias), inner));
                }
            }
        }
    }
    impl Visitor for Ctes {
        type Break = ();
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            self.add(query);
            ControlFlow::Continue(())
        }
        // Again, as a CTE can read one inside it.
        fn post_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            self.add(query);
            ControlFlow::Continue(())
        }
    }
    let mut ctes = Ctes::default();
    let _ = Visit::visit(query, &mut ctes);
    let mut check = Ambiguity {
        ctes: ctes.repeated,
        cte_columns: ctes.columns,
        columns,
        error: None,
    };
    let _ = Visit::visit(query, &mut check);
    check.error.map_or(Ok(()), Err)
}

/// Whether `query` reads the table `name` (canonical) unqualified: a CTE
/// under `WITH RECURSIVE` is recursive only if it reads itself.
pub(crate) fn refers_to(query: &Query, name: &Ident) -> bool {
    visit_relations(query, |rel| {
        let mut rel = rel.clone();
        canon_name(&mut rel);
        match rel.0.as_slice() {
            [ObjectNamePart::Identifier(id)] if id.value == name.value => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        }
    })
    .is_break()
}

/// Wraps each column of a recursive CTE's anchor (the left side of its
/// `UNION`) in `snowmock_widen`, which types a number as `NUMBER(38,s)`, as
/// Snowflake types the CTE's column. The columns are aliased first, so their
/// names are those of the expressions as written.
fn widen_anchor(body: &mut SetExpr, source: Option<&Source>) {
    let SetExpr::SetOperation { left, .. } = body else {
        return;
    };
    alias_projection(left, source);
    widen_selects(left);
}

fn widen_selects(body: &mut SetExpr) {
    match body {
        SetExpr::Select(select) => {
            for item in &mut select.projection {
                if let SelectItem::ExprWithAlias { expr, .. } = item {
                    let inner = std::mem::replace(expr, Expr::value(sqlparser::ast::Value::Null));
                    *expr = Expr::Function(Function {
                        name: ObjectName::from(vec![Ident::new("snowmock_widen")]),
                        uses_odbc_syntax: false,
                        parameters: FunctionArguments::None,
                        args: FunctionArguments::List(FunctionArgumentList {
                            duplicate_treatment: None,
                            args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(inner))],
                            clauses: vec![],
                        }),
                        filter: None,
                        null_treatment: None,
                        over: None,
                        within_group: vec![],
                    });
                }
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            widen_selects(left);
            widen_selects(right);
        }
        SetExpr::Query(q) => widen_selects(&mut q.body),
        _ => {}
    }
}

/// The parts of a name as written (already canonical).
pub(crate) fn parts(name: &ObjectName) -> Vec<String> {
    name.0
        .iter()
        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
        .collect()
}

/// Turns a wildcard qualifier that names an unaliased table of its own FROM
/// (`t.*`, `s.t.*`) into the table's full name. The engine matches a
/// wildcard's qualifier exactly, unlike a column's, and `render` gives the
/// table its full name. A qualifier that is an alias or a CTE name of that
/// FROM stays. Runs before `render` rewrites the table names.
struct QualifyWildcards<'a> {
    sql: &'a SqlQuery,
    resolve: &'a dyn Fn(&ObjName) -> ObjName,
    columns: &'a ColumnsOf<'a>,
    /// The columns of each CTE seen so far whose SELECT list names them all.
    cte_columns: BTreeMap<String, Vec<String>>,
}

/// The column names of a table, given its full name, when the caller knows it.
pub type ColumnsOf<'a> = dyn Fn(&[String]) -> Option<Vec<String>> + 'a;

/// What one FROM clause exposes to its SELECT list.
#[derive(Default)]
struct Scope {
    /// Aliases and CTE names.
    names: BTreeSet<String>,
    /// Full names of the tables without an alias.
    tables: Vec<Vec<String>>,
    /// Full names of the tables with an alias, by alias.
    aliased: BTreeMap<String, Vec<String>>,
    /// The full name of the one table the FROM reads, when it is one table.
    sole: Option<Vec<String>>,
    /// The engine names of the columns of each subquery or CTE the FROM
    /// reads with a name, when the SELECT list of that query names them all.
    derived: BTreeMap<String, Vec<String>>,
    /// The same for the one subquery or CTE the FROM reads, when it is the
    /// only source: its name (none for an unnamed subquery) and columns.
    sole_derived: Option<(Option<String>, Vec<String>)>,
}

impl QualifyWildcards<'_> {
    /// The name and columns of a subquery, or of a reference to a CTE, when
    /// the columns are known. A column list on it (`d(b, a)`) renames them,
    /// which this doesn't follow.
    fn derived_source(&self, factor: &TableFactor) -> Option<(Option<String>, Vec<String>)> {
        match factor {
            TableFactor::Derived {
                lateral: false,
                subquery,
                alias,
                ..
            } if alias.as_ref().is_none_or(|a| a.columns.is_empty()) => Some((
                alias.as_ref().map(|a| a.name.value.clone()),
                known_columns(&subquery.body)?,
            )),
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } if alias.as_ref().is_none_or(|a| a.columns.is_empty()) => {
                let [ObjectNamePart::Identifier(id)] = name.0.as_slice() else {
                    return None;
                };
                let columns = self.cte_columns.get(&id.value)?.clone();
                Some((
                    Some(alias.as_ref().map_or(&id.value, |a| &a.name.value).clone()),
                    columns,
                ))
            }
            _ => None,
        }
    }

    fn scope(&self, factor: &TableFactor, scope: &mut Scope) {
        if let Some((Some(name), columns)) = self.derived_source(factor) {
            scope.derived.insert(name, columns);
        }
        match factor {
            TableFactor::Table { name, alias, .. } => {
                if let Some(alias) = alias {
                    scope.names.insert(alias.name.value.clone());
                    if !self.sql.is_cte(name) {
                        scope.aliased.insert(
                            alias.name.value.clone(),
                            (self.resolve)(&ObjName(parts(name))).0,
                        );
                    }
                } else if self.sql.is_cte(name) {
                    scope.names.extend(parts(name));
                } else {
                    scope.tables.push((self.resolve)(&ObjName(parts(name))).0);
                }
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                if let Some(alias) = alias {
                    scope.names.insert(alias.name.value.clone());
                }
                self.scope(&table_with_joins.relation, scope);
                for join in &table_with_joins.joins {
                    self.scope(&join.relation, scope);
                }
            }
            TableFactor::Derived {
                alias: Some(alias), ..
            } => {
                scope.names.insert(alias.name.value.clone());
            }
            _ => {}
        }
    }

    /// `* RENAME …` and `t.* RENAME …` as the table's columns, each aliased
    /// with its new name: the engine has no `RENAME`, and only the service
    /// knows a table's columns (#145). Any other item, and a wildcard over
    /// something that isn't a table, stays as it is.
    fn expand_rename(&self, item: SelectItem, scope: &Scope) -> Vec<SelectItem> {
        let has_rename = matches!(&item,
            SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard(_, o) if o.opt_rename.is_some());
        if !has_rename {
            return vec![item];
        }
        self.expand(&item, scope, false)
            .unwrap_or_else(|| vec![item])
    }

    /// The columns of the subquery or CTE a wildcard reads, and the
    /// qualifier to name them by.
    fn derived_columns(
        qualifier: Option<&ObjectName>,
        scope: &Scope,
    ) -> Option<(Vec<String>, Vec<Ident>)> {
        let (name, columns) = match qualifier {
            None => scope.sole_derived.clone()?,
            Some(name) => match parts(name).as_slice() {
                [one] => (Some(one.clone()), scope.derived.get(one)?.clone()),
                _ => return None,
            },
        };
        Some((
            columns,
            name.into_iter()
                .map(|n| Ident::with_quote('"', n))
                .collect(),
        ))
    }

    /// A wildcard as the table's columns (less the excluded ones, with the
    /// renames applied), when the table is one the caller knows the columns
    /// of and the wildcard has no other option. `None` leaves it to the engine.
    /// A subquery or CTE counts only when `derived` is set.
    fn expand(&self, item: &SelectItem, scope: &Scope, derived: bool) -> Option<Vec<SelectItem>> {
        let (qualifier, options) = match item {
            SelectItem::Wildcard(o) => (None, o),
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(n), o) => {
                (Some(n), o)
            }
            _ => return None,
        };
        let named = if derived {
            Self::derived_columns(qualifier, scope)
        } else {
            None
        };
        let table = match qualifier {
            _ if named.is_some() => None,
            None => scope.sole.clone(),
            Some(name) => {
                let written = parts(name);
                match written.as_slice() {
                    [one] if scope.aliased.contains_key(one) => scope.aliased.get(one).cloned(),
                    _ => scope
                        .tables
                        .iter()
                        .find(|full| full.ends_with(&written))
                        .cloned(),
                }
            }
        };
        let (columns, qualifier_ids) = match named {
            Some(named) => named,
            None => (
                table.and_then(|t| (self.columns)(&t))?,
                qualifier
                    .map(|name| {
                        name.0
                            .iter()
                            .filter_map(|p| p.as_ident().cloned())
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
        };
        let renames: Vec<(&Ident, &Ident)> = match &options.opt_rename {
            Some(RenameSelectItem::Single(r)) => vec![(&r.ident, &r.alias)],
            Some(RenameSelectItem::Multiple(rs)) => {
                rs.iter().map(|r| (&r.ident, &r.alias)).collect()
            }
            None => Vec::new(),
        };
        let excluded: Vec<&Ident> = match &options.opt_exclude {
            Some(ExcludeSelectItem::Single(n)) => n.0.iter().filter_map(|p| p.as_ident()).collect(),
            Some(ExcludeSelectItem::Multiple(ns)) => ns
                .iter()
                .flat_map(|n| n.0.iter().filter_map(|p| p.as_ident()))
                .collect(),
            None => Vec::new(),
        };
        // Options this expansion doesn't apply (`REPLACE`, `ILIKE`, `EXCEPT`),
        // and names that aren't columns or are both excluded and renamed, are
        // the engine's to reject.
        if options.opt_replace.is_some()
            || options.opt_ilike.is_some()
            || options.opt_except.is_some()
            || excluded.iter().any(|e| !columns.contains(&e.value))
            || renames
                .iter()
                .any(|(old, _)| excluded.iter().any(|e| e.value == old.value))
        {
            return None;
        }
        if renames.iter().any(|(old, _)| !columns.contains(&old.value)) {
            return None;
        }
        Some(
            columns
                .iter()
                .filter(|c| !excluded.iter().any(|e| e.value == **c))
                .map(|c| {
                    let column = Ident::with_quote('"', c);
                    let expr = if qualifier_ids.is_empty() {
                        Expr::Identifier(column)
                    } else {
                        let mut ids = qualifier_ids.clone();
                        ids.push(column);
                        Expr::CompoundIdentifier(ids)
                    };
                    match renames.iter().find(|(old, _)| old.value == *c) {
                        Some((_, new)) => SelectItem::ExprWithAlias {
                            expr,
                            alias: (*new).clone(),
                        },
                        None => SelectItem::UnnamedExpr(expr),
                    }
                })
                .collect(),
        )
    }

    /// Wildcards that make a result repeat a name (`select *, a from t`):
    /// the engine needs distinct names and a wildcard doesn't say which it
    /// gives, so every wildcard of the SELECT whose columns are known becomes
    /// those columns, and the repeats are aliased as [`column_name`]
    /// describes. A SELECT whose names are distinct stays as it is.
    fn distinct_names(&self, select: &mut Select, scope: &Scope) {
        if !select.projection.iter().any(|i| {
            matches!(
                i,
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
            )
        }) {
            return;
        }
        let items: Vec<SelectItem> = select
            .projection
            .iter()
            .flat_map(|item| {
                self.expand(item, scope, true)
                    .unwrap_or_else(|| vec![item.clone()])
            })
            .collect();
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for item in &items {
            if let Some(name) = result_name(item) {
                *seen.entry(name).or_insert(0) += 1;
            }
        }
        if seen.values().all(|&n| n == 1) {
            return;
        }
        select.projection = number_repeats(items);
    }

    fn qualify(&self, body: &mut SetExpr) {
        match body {
            SetExpr::Select(select) => {
                let mut scope = Scope::default();
                for from in &select.from {
                    self.scope(&from.relation, &mut scope);
                    for join in &from.joins {
                        self.scope(&join.relation, &mut scope);
                    }
                }
                if let [from] = select.from.as_slice()
                    && from.joins.is_empty()
                    && let TableFactor::Table { name, .. } = &from.relation
                    && !self.sql.is_cte(name)
                {
                    scope.sole = Some((self.resolve)(&ObjName(parts(name))).0);
                }
                if let [from] = select.from.as_slice()
                    && from.joins.is_empty()
                {
                    scope.sole_derived = self.derived_source(&from.relation);
                }
                let projection = std::mem::take(&mut select.projection);
                for item in projection {
                    select.projection.extend(self.expand_rename(item, &scope));
                }
                self.distinct_names(select, &scope);
                for item in &mut select.projection {
                    let SelectItem::QualifiedWildcard(
                        SelectItemQualifiedWildcardKind::ObjectName(name),
                        _,
                    ) = item
                    else {
                        continue;
                    };
                    let written = parts(name);
                    if matches!(written.as_slice(), [one] if scope.names.contains(one)) {
                        continue;
                    }
                    if let Some(full) = scope
                        .tables
                        .iter()
                        .find(|full| full.len() > written.len() && full.ends_with(&written))
                    {
                        *name = ObjectName::from(
                            full.iter()
                                .map(|part| Ident::with_quote('"', part))
                                .collect::<Vec<_>>(),
                        );
                    }
                }
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.qualify(left);
                self.qualify(right);
            }
            SetExpr::Query(q) => self.qualify(&mut q.body),
            _ => {}
        }
    }
}

impl VisitorMut for QualifyWildcards<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                if cte.alias.columns.is_empty()
                    && let Some(columns) = known_columns(&cte.query.body)
                {
                    self.cte_columns
                        .insert(cte.alias.name.value.clone(), columns);
                } else {
                    self.cte_columns.remove(&cte.alias.name.value);
                }
            }
        }
        self.qualify(&mut query.body);
        ControlFlow::Continue(())
    }
}

/// Collects the names `WITH` defines anywhere in a query.
struct CteNames(BTreeSet<String>);

impl Visitor for CteNames {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if let Some(with) = &query.with {
            self.0
                .extend(with.cte_tables.iter().map(|c| c.alias.name.value.clone()));
        }
        ControlFlow::Continue(())
    }
}

/// A bind value as a SQL literal. Built from the bind's type and value by the
/// service; rendered by sqlparser, which does the quoting, so a value can never
/// change the statement's structure.
#[derive(Debug, Clone, PartialEq)]
pub enum BindLiteral {
    /// NULL.
    Null,
    /// A number, already validated, as decimal text (`12.50`, `-3`, `1e3`).
    Number(String),
    /// Text (quoted when rendered).
    Text(String),
    /// TRUE / FALSE.
    Boolean(bool),
    /// `CAST('<text>' AS <ty>)`, or `CAST(NULL AS <ty>)` without text: a value
    /// whose type is not one a plain literal has (dates, times, timestamps,
    /// binary). `ty` is a type name the service builds, such as `DATE`.
    Cast {
        /// The value as text.
        text: Option<String>,
        /// The type to cast to.
        ty: String,
    },
}

impl BindLiteral {
    fn into_expr(self) -> snowmock_core::SfResult<Expr> {
        use sqlparser::ast::Value as V;
        Ok(Expr::value(match self {
            Self::Null => V::Null,
            Self::Number(n) => V::Number(n, false),
            Self::Text(t) => string_literal(t),
            Self::Boolean(b) => V::Boolean(b),
            Self::Cast { text, ty } => return cast_expr(text, &ty),
        }))
    }
}

/// A string value as a literal that prints back the same text. sqlparser
/// prints a quoted string with only the quote doubled, and the engine's SQL
/// reader treats a backslash as an escape, so a text with a backslash goes in
/// dollar quotes, which have no escapes.
fn string_literal(text: String) -> sqlparser::ast::Value {
    use sqlparser::ast::{DollarQuotedString, Value as V};
    if !text.contains('\\') {
        return V::SingleQuotedString(text);
    }
    let mut tag = String::new();
    while text.contains(&format!("${tag}$")) {
        tag.push('t');
    }
    V::DollarQuotedString(DollarQuotedString {
        value: text,
        tag: (!tag.is_empty()).then_some(tag),
    })
}

/// `CAST(<text> AS <ty>)`, normalised like any cast in a query. The text is
/// put into the tree as a value, never re-read as SQL, so no character in it
/// (quotes, backslashes) can change its meaning.
fn cast_expr(text: Option<String>, ty: &str) -> snowmock_core::SfResult<Expr> {
    let sql = format!("CAST(NULL AS {ty})");
    let mut expr = sqlparser::parser::Parser::new(&sqlparser::dialect::SnowflakeDialect {})
        .try_with_sql(&sql)
        .and_then(|mut p| p.parse_expr())
        .map_err(|e| snowmock_core::SfError::internal(format!("{sql}: {e}")))?;
    if let (Some(text), Expr::Cast { expr: inner, .. }) = (text, &mut expr) {
        **inner = Expr::value(string_literal(text));
    }
    let _ = VisitMut::visit(
        &mut expr,
        &mut Normalize {
            source: Source::new(&sql),
            values_seen: 0,
        },
    );
    Ok(expr)
}

/// Replaces placeholders in `node` with literals from `value(position,
/// placeholder)`; `?` is numbered in order of appearance, `:n` names `n`.
fn substitute<T: VisitMut>(
    node: &mut T,
    value: &dyn Fn(usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
) -> snowmock_core::SfResult<()> {
    let mut positions = Positions::new();
    let mut failure = None;
    let _ = sqlparser::ast::visit_expressions_mut(node, |e| {
        let Expr::Value(v) = e else {
            return ControlFlow::Continue(());
        };
        let sqlparser::ast::Value::Placeholder(p) = &v.value else {
            return ControlFlow::Continue(());
        };
        let literal = positions
            .position(p)
            .ok_or_else(|| snowmock_core::SfError::not_supported(format!("bind placeholder {p}")))
            .and_then(|pos| value(pos, &Placeholder::new(p, v.span.start)));
        match literal {
            Ok(l) => match l.into_expr() {
                Ok(expr) => {
                    *e = expr;
                    ControlFlow::Continue(())
                }
                Err(err) => {
                    failure = Some(err);
                    ControlFlow::Break(())
                }
            },
            Err(err) => {
                failure = Some(err);
                ControlFlow::Break(())
            }
        }
    });
    failure.map_or(Ok(()), Err)
}

/// A reference to a session variable inside a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariableRef<'a> {
    /// `$name`, with the canonical name.
    Dollar(&'a str),
    /// `GETVARIABLE('name')`, with the name as written.
    Get(&'a str),
    /// `GETVARIABLE(<expression>)`, with the expression as SQL text (any
    /// `$name` in it already replaced). The caller computes the name.
    GetComputed(&'a str),
}

/// Replaces `$name` and `GETVARIABLE('name')` in `node` with literals from
/// `value(reference, placeholder)`.
fn substitute_variables<T: VisitMut>(
    node: &mut T,
    value: &dyn Fn(VariableRef<'_>, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
) -> snowmock_core::SfResult<()> {
    let mut failure = None;
    let _ = sqlparser::ast::visit_expressions_mut(node, |e| {
        let mut computed = None;
        let (name, get, at) = match &*e {
            Expr::Value(v) => {
                let sqlparser::ast::Value::Placeholder(p) = &v.value else {
                    return ControlFlow::Continue(());
                };
                let Some(name) = crate::select::variable_name(p) else {
                    return ControlFlow::Continue(());
                };
                (name, false, Placeholder::new(p, v.span.start))
            }
            Expr::Function(f) => {
                let at = Placeholder {
                    text: "GETVARIABLE".to_string(),
                    line: 1,
                    position: 0,
                };
                if let Some(name) = crate::select::getvariable_literal(f) {
                    (name, true, at)
                } else if let Some(arg) = crate::select::getvariable_computed(f) {
                    computed = Some(arg);
                    (String::new(), true, at)
                } else {
                    return ControlFlow::Continue(());
                }
            }
            _ => return ControlFlow::Continue(()),
        };
        let reference = if let Some(arg) = &computed {
            VariableRef::GetComputed(arg)
        } else if get {
            VariableRef::Get(&name)
        } else {
            VariableRef::Dollar(&name)
        };
        match value(reference, &at).and_then(BindLiteral::into_expr) {
            Ok(expr) => {
                *e = expr;
                ControlFlow::Continue(())
            }
            Err(err) => {
                failure = Some(err);
                ControlFlow::Break(())
            }
        }
    });
    failure.map_or(Ok(()), Err)
}

/// A query over tables, normalised for the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlQuery {
    query: Box<Query>,
    /// Names defined by `WITH` anywhere in the query: not tables.
    ctes: BTreeSet<String>,
}

impl SqlQuery {
    /// Normalises `query`, parsed from `sql` (see the module docs). Computed
    /// items are named from `sql`, the text the client sent.
    #[must_use]
    pub fn new(mut query: Query, sql: &str) -> Self {
        let _ = VisitMut::visit(
            &mut query,
            &mut Normalize {
                source: Source::new(sql),
                values_seen: 0,
            },
        );
        let mut ctes = CteNames(BTreeSet::new());
        let _ = Visit::visit(&query, &mut ctes);
        Self {
            query: Box::new(query),
            ctes: ctes.0,
        }
    }

    pub(crate) fn is_cte(&self, name: &ObjectName) -> bool {
        matches!(name.0.as_slice(), [ObjectNamePart::Identifier(id)] if self.ctes.contains(&id.value))
    }

    /// The tables the query reads, canonical, without duplicates or CTE names.
    #[must_use]
    pub fn tables(&self) -> Vec<ObjName> {
        let mut out: Vec<ObjName> = Vec::new();
        let _ = visit_relations(&self.query, |rel| {
            if !self.is_cte(rel) {
                let name = ObjName(
                    rel.0
                        .iter()
                        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
                        .collect(),
                );
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            ControlFlow::<()>::Continue(())
        });
        out
    }

    /// SQL text for the engine, with every table reference replaced by the
    /// fully qualified name `resolve` returns for it. A `USING` or `NATURAL`
    /// join stays as written, and the engine gives it another key than
    /// Snowflake: queries are run from [`render_checked`](Self::render_checked).
    #[must_use]
    pub fn render(&self, resolve: &dyn Fn(&ObjName) -> ObjName) -> String {
        self.render_with_columns(resolve, &|_| None)
    }

    /// [`render`](Self::render), with the columns of a table (by the full name
    /// `resolve` gives it) so that `* RENAME` can be expanded.
    #[must_use]
    pub fn render_with_columns(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
    ) -> String {
        self.rendered(resolve, columns).to_string()
    }

    /// [`render_with_columns`](Self::render_with_columns), with the keys of
    /// `USING` and `NATURAL` joins as Snowflake has them (`using.rs`), failing
    /// as Snowflake does when the query names a column that a result repeats.
    ///
    /// # Errors
    /// `002028` / `42601` for an ambiguous column name, `002004` / `42601` for
    /// a key that a side of a join doesn't have.
    pub fn render_checked(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
    ) -> snowmock_core::SfResult<String> {
        let mut merged = self.clone();
        crate::using::rewrite(&mut merged.query, self, resolve, columns)?;
        let query = merged.rendered(resolve, columns);
        check_ambiguous(&query, columns)?;
        Ok(query.to_string())
    }

    fn rendered(&self, resolve: &dyn Fn(&ObjName) -> ObjName, columns: &ColumnsOf<'_>) -> Query {
        let mut query = self.query.clone();
        let _ = VisitMut::visit(
            &mut *query,
            &mut QualifyWildcards {
                sql: self,
                resolve,
                columns,
                cte_columns: BTreeMap::new(),
            },
        );
        let _ = sqlparser::ast::visit_relations_mut(&mut *query, |rel| {
            if !self.is_cte(rel) {
                let name = ObjName(
                    rel.0
                        .iter()
                        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
                        .collect(),
                );
                *rel = ObjectName::from(
                    resolve(&name)
                        .0
                        .into_iter()
                        .map(|part| Ident::with_quote('"', part))
                        .collect::<Vec<_>>(),
                );
            }
            ControlFlow::<()>::Continue(())
        });
        crate::unnamed::hide_inner_names(&mut query, columns);
        *query
    }

    /// The query with every session variable (`$name`, `GETVARIABLE('name')`)
    /// replaced by the literal `value` returns for it.
    ///
    /// # Errors
    /// Whatever `value` returns (e.g. `002211` for a variable that is not set).
    pub fn with_variables(
        &self,
        value: &dyn Fn(VariableRef<'_>, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
    ) -> snowmock_core::SfResult<Self> {
        let mut out = self.clone();
        substitute_variables(&mut *out.query, value)?;
        Ok(out)
    }

    /// The query with every placeholder replaced by its bind's literal.
    ///
    /// # Errors
    /// Whatever `value` returns (e.g. `002049` for a missing bind).
    pub fn bind(
        &self,
        value: &dyn Fn(usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
    ) -> snowmock_core::SfResult<Self> {
        let mut out = self.clone();
        substitute(&mut *out.query, value)?;
        Ok(out)
    }

    /// Array binding (bulk INSERT): a one-row `VALUES (?, ...)` repeated
    /// `rows` times, row `r` taking its values from `value(r, position,
    /// placeholder)`.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` unless the query is a one-row `VALUES` list; whatever
    /// `value` returns.
    pub fn bind_rows(
        &self,
        rows: usize,
        value: &dyn Fn(usize, usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
    ) -> snowmock_core::SfResult<Self> {
        let SetExpr::Values(values) = self.query.body.as_ref() else {
            return Err(snowmock_core::SfError::not_supported(
                "array binding outside INSERT ... VALUES",
            ));
        };
        let [template] = values.rows.as_slice() else {
            return Err(snowmock_core::SfError::not_supported(
                "array binding with more than one VALUES row",
            ));
        };
        let mut expanded = Vec::with_capacity(rows);
        for r in 0..rows {
            let mut row = template.clone();
            substitute(&mut row, &|pos, p| value(r, pos, p))?;
            expanded.push(row);
        }
        let mut out = self.clone();
        if let SetExpr::Values(v) = out.query.body.as_mut() {
            v.rows = expanded;
        }
        Ok(out)
    }

    /// For a `VALUES` list: the same rows with every value cast to text.
    ///
    /// Snowflake converts each inserted value to its *target column's* type,
    /// while an engine types each `VALUES` column from its rows (`'12.50'`
    /// next to `7` would make the column an integer). Passing text and letting
    /// the INSERT cast to the target type gives Snowflake's behaviour and
    /// errors. `None` when the query is not a bare `VALUES` list.
    #[must_use]
    pub fn values_as_text(&self) -> Option<String> {
        let SetExpr::Values(values) = self.query.body.as_ref() else {
            return None;
        };
        let rows: Vec<String> = values
            .rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .map(|e| format!("CAST({e} AS VARCHAR)"))
                    .collect();
                format!("({})", cells.join(", "))
            })
            .collect();
        Some(format!("VALUES {}", rows.join(", ")))
    }

    /// Whether the query is a bare `VALUES (...)` list.
    #[must_use]
    pub fn is_values(&self) -> bool {
        matches!(self.query.body.as_ref(), SetExpr::Values(_))
    }

    /// Whether the query is a `VALUES` list with exactly one row (the shape
    /// [`Self::bind_rows`] expands).
    #[must_use]
    pub fn is_single_row_values(&self) -> bool {
        matches!(self.query.body.as_ref(), SetExpr::Values(v) if v.rows.len() == 1)
    }
}

/// Normalises a stand-alone expression (a column DEFAULT, kept as text in the
/// catalog) for the engine, like a query's expressions.
///
/// # Errors
/// `001003` when the text is not an expression.
pub fn engine_expr(text: &str) -> snowmock_core::SfResult<String> {
    let dialect = sqlparser::dialect::SnowflakeDialect {};
    let mut expr = sqlparser::parser::Parser::new(&dialect)
        .try_with_sql(text)
        .and_then(|mut p| p.parse_expr())
        .map_err(|e| {
            snowmock_core::SfError::new(
                "001003",
                "42000",
                format!("SQL compilation error:\nsyntax error in default expression: {e}"),
            )
        })?;
    let _ = VisitMut::visit(
        &mut expr,
        &mut Normalize {
            source: None,
            values_seen: 0,
        },
    );
    Ok(expr.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::parser::Parser;

    use super::*;

    fn query(sql: &str) -> SqlQuery {
        let Statement::Query(q) = Parser::parse_sql(&SnowflakeDialect {}, sql)
            .unwrap()
            .remove(0)
        else {
            panic!("not a query")
        };
        SqlQuery::new(*q, sql)
    }

    fn qualify(name: &ObjName) -> ObjName {
        let mut parts = vec!["DB".to_string(), "S".to_string()];
        parts.extend(name.0.iter().skip(name.0.len().saturating_sub(1)).cloned());
        ObjName(parts)
    }

    #[test]
    fn identifiers_are_canonical_quoted_and_aliased() {
        let q =
            query("select a, t.\"Mixed\", count(*), b + 1 as total from t where a > 1 order by a");
        assert_eq!(q.tables(), [ObjName(vec!["T".into()])]);
        assert_eq!(
            q.render(&qualify),
            r#"SELECT "A" AS "A", "T"."Mixed" AS "Mixed", count(*) AS "COUNT(*)", "B" + 1 AS "TOTAL" FROM "DB"."S"."T" WHERE "A" > 1 ORDER BY "A""#
        );
    }

    #[test]
    fn unary_plus_ceil_and_floor_are_renamed_for_the_engine() {
        let q = query(
            "select +5, +a, ceil(a), floor(a), ceil(a, 1), ceil(a to day), \"CEIL\"(a), ceil(a, -1), floor(a, b::int) from t limit 1 offset +2",
        );
        let sql = q.render(&qualify);
        // The names are as written; only the engine call changes.
        for want in [
            r#"snowmock_plus(5) AS "+5""#,
            r#"snowmock_plus("A") AS "+A""#,
            r#"snowmock_ceil("A") AS "CEIL(A)""#,
            r#"snowmock_floor("A") AS "FLOOR(A)""#,
        ] {
            assert!(sql.contains(want), "{want} in {sql}");
        }
        // A scale is passed on; a date part is left for the engine to refuse;
        // a quoted name is another function.
        assert!(sql.contains("snowmock_ceil(\"A\", 1)"), "{sql}");
        // Any other scale, with the name as written.
        assert!(
            sql.contains(r#"snowmock_ceil("A", -1) AS "CEIL(A, -1)""#),
            "{sql}"
        );
        assert!(
            sql.contains(
                r#"snowmock_floor("A", CAST("B" AS DECIMAL(38,0))::BIGINT) AS "FLOOR(A, B::INT)""#
            ),
            "{sql}"
        );
        assert!(sql.contains("TO DAY"), "{sql}");
        assert!(sql.contains("\"CEIL\"(\"A\")"), "{sql}");
        assert!(sql.ends_with("LIMIT 1 OFFSET 2"), "{sql}");
    }

    #[test]
    fn unary_minus_over_a_non_literal_is_renamed_for_the_engine() {
        let q = query("select -a, -(a + 1), -5, -(2.50), - -a, -'1' from t");
        let sql = q.render(&qualify);
        for want in [r#"snowmock_neg("A") AS "-A""#, "snowmock_neg((\"A\" + 1))"] {
            assert!(sql.contains(want), "{want} in {sql}");
        }
        // A literal keeps its sign for the engine's own constant handling.
        assert!(sql.contains("-5"), "{sql}");
        assert!(!sql.contains("snowmock_neg(5)"), "{sql}");
        assert!(!sql.contains("snowmock_neg('1')"), "{sql}");
    }

    #[test]
    fn cast_types_are_spelled_for_the_engine() {
        let q = query(
            "select a::number(10,2), a::int, cast(a as number), try_cast(a as decimal), a::float, a::varchar(3), try_cast(a as int), a::string, \
             a::char, try_cast(a as binary(4)), a::varbinary from t",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT "A"::DECIMAL(10,2) AS "A::NUMBER(10,2)", CAST("A" AS DECIMAL(38,0))::BIGINT AS "A::INT", CAST("A" AS DECIMAL(38,0)) AS "CAST(A AS NUMBER)", TRY_CAST("A" AS DECIMAL(38,0)) AS "TRY_CAST(A AS DECIMAL)", "A"::DOUBLE AS "A::FLOAT", snowmock_cast_varchar("A", 3, false) AS "A::VARCHAR(3)", TRY_CAST(TRY_CAST("A" AS DECIMAL(38,0)) AS BIGINT) AS "TRY_CAST(A AS INT)", snowmock_cast_varchar("A", 134217728, false) AS "A::STRING", snowmock_cast_varchar("A", 1, false) AS "A::CHAR", snowmock_cast_binary("A", 4, true) AS "TRY_CAST(A AS BINARY(4))", snowmock_cast_binary("A", 67108864, false) AS "A::VARBINARY" FROM "DB"."S"."T""#
        );
    }

    #[test]
    fn case_is_marked_for_the_engine() {
        let q = query(
            "select case when a > 1 then 'x' else b end, case a when 1 then case when b then 2 end end from t group by 1, 2",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT snowmock_case(CASE WHEN "A" > 1 THEN 'x' ELSE "B" END) AS "CASE WHEN A > 1 THEN 'X' ELSE B END", snowmock_case(CASE "A" WHEN 1 THEN snowmock_case(CASE WHEN "B" THEN 2 END) END) AS "CASE A WHEN 1 THEN CASE WHEN B THEN 2 END END" FROM "DB"."S"."T" GROUP BY 1, 2"#
        );
    }

    #[test]
    fn decode_is_a_case_where_null_matches_null() {
        let q = query(
            "select decode(a, 1, 'x', null, 'n', 'z'), decode(a, 1, 'x'), decode(a, 1) from t",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT snowmock_case(CASE WHEN "A" IS NOT DISTINCT FROM 1 THEN 'x' WHEN "A" IS NOT DISTINCT FROM NULL THEN 'n' ELSE 'z' END) AS "DECODE(A, 1, 'X', NULL, 'N', 'Z')", snowmock_case(CASE WHEN "A" IS NOT DISTINCT FROM 1 THEN 'x' END) AS "DECODE(A, 1, 'X')", decode("A", 1) AS "DECODE(A, 1)" FROM "DB"."S"."T""#
        );
    }

    #[test]
    fn casts_to_time_carry_their_scale() {
        let q = query(
            "select a::time(3), cast(a as time), try_cast(a as time(0)), a::time::time(2) from t",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT snowmock_time_scale("A"::TIME, 3) AS "A::TIME(3)", snowmock_time_scale(CAST("A" AS TIME), 9) AS "CAST(A AS TIME)", snowmock_time_scale(TRY_CAST("A" AS TIME), 0) AS "TRY_CAST(A AS TIME(0))", snowmock_time_scale(snowmock_time_scale("A"::TIME, 9)::TIME, 2) AS "A::TIME::TIME(2)" FROM "DB"."S"."T""#
        );
    }

    #[test]
    fn casts_to_timestamps_carry_their_scale() {
        let q = query(
            "select a::timestamp_ntz(3), cast(a as timestamp), try_cast(a as timestamp_ltz), a::timestamp(6) with time zone, a::timestamp_tz from t",
        );
        let sql = q.render(&qualify);
        assert!(
            sql.contains(
                r#"snowmock_timestamp_scale("A"::TIMESTAMP, 3, false) AS "A::TIMESTAMP_NTZ(3)""#
            ),
            "{sql}"
        );
        assert!(
            sql.contains(r#"snowmock_timestamp_scale(CAST("A" AS TIMESTAMP), 9, false)"#),
            "{sql}"
        );
        assert!(
            sql.contains(r#"snowmock_timestamp_scale(snowmock_try_to_ltz("A"), 9, true)"#),
            "{sql}"
        );
        // TIMESTAMP_TZ goes to its own function, which reads the offset.
        assert!(
            sql.contains(r#"snowmock_timestamp_tz("A", 6, false)"#),
            "{sql}"
        );
        assert!(
            sql.contains(r#"snowmock_timestamp_tz("A", 9, false) AS "A::TIMESTAMP_TZ""#),
            "{sql}"
        );
        let sql = query("select try_cast(a as timestamp_tz(3)) from t").render(&qualify);
        assert!(
            sql.contains(r#"snowmock_timestamp_tz("A", 3, true)"#),
            "{sql}"
        );
    }

    /// The Snowflake name of each projected item of the outermost SELECT.
    fn names(sql: &str) -> Vec<String> {
        let SetExpr::Select(select) = query(sql).query.body.as_ref().clone() else {
            panic!("not a SELECT")
        };
        select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => column_name(&alias.value).to_string(),
                other => panic!("not aliased: {other}"),
            })
            .collect()
    }

    /// Recorded on Snowflake in #149.
    #[test]
    fn computed_names_come_from_the_statement_text() {
        assert_eq!(
            names(
                "select a+1, a  +  b, - a, (a+1), ((a)) + 1, 'x'||s, \"a\"+1, \"Mixed\"+1, t.a + 1, \
                 a /* c */ + 1, a\n+\n1, a::number(10,2), a :: int, cast(a as number(4, 2)), abs( a ), \
                 case when a>0 then 'yes' end, count( * ), ?+1, a in (1,2) /* trailing */ from t"
            ),
            [
                "A+1",
                "A  +  B",
                "- A",
                "(A+1)",
                "((A)) + 1",
                "'X'||S",
                "\"A\"+1",
                "\"MIXED\"+1",
                "T.A + 1",
                "A /* C */ + 1",
                "A\n+\n1",
                "A::NUMBER(10,2)",
                "A :: INT",
                "CAST(A AS NUMBER(4, 2))",
                "ABS( A )",
                "CASE WHEN A>0 THEN 'YES' END",
                "COUNT( * )",
                "?+1",
                "A IN (1,2)",
            ]
        );
    }

    #[test]
    fn column_references_and_aliases_keep_their_names() {
        assert_eq!(
            names("select a, t.b, (a), ((t.c)), (\"m\"), a+1 x, a+1 as \"y\", \"Mixed\" from t"),
            ["A", "B", "A", "C", "m", "X", "y", "Mixed"]
        );
    }

    #[test]
    fn computed_names_in_subqueries_ctes_and_set_operations() {
        let sql = query(
            "with c as (select a+1 from t) select b*2 from (select b  +1 b from c) \
             union all select distinct top 2 ?+?, :1 from t",
        )
        .render(&qualify);
        for alias in [
            r#"AS "A+1""#,
            r#"AS "B*2""#,
            r#"AS "B""#,
            r#"AS "?+?""#,
            r#"AS ":1""#,
        ] {
            assert!(sql.contains(alias), "{alias} in {sql}");
        }
    }

    #[test]
    fn computed_names_stop_at_255_characters() {
        let expr = format!("a{}", "+1".repeat(200));
        let name = &names(&format!("select {expr} from t"))[0];
        assert_eq!(name.chars().count(), 255);
        assert!(expr.to_uppercase().starts_with(name.as_str()));
    }

    #[test]
    fn number_literals_are_written_as_snowflake_types_them() {
        let q = query(
            "select 1.50, 007.10, 1.0, 0.000, 1e2, 1.5E-3, .5, 100.250, 12, 1e40, a + 2.50 from t",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT 1.5 AS "1.50", 7.1 AS "007.10", 1 AS "1.0", 0 AS "0.000", 100 AS "1E2", CAST(0.0015 AS DECIMAL(5,4)) AS "1.5E-3", CAST(0.5 AS DECIMAL(2,1)) AS ".5", 100.25 AS "100.250", 12 AS "12", CAST('1e40' AS DOUBLE) AS "1E40", "A" + 2.5 AS "A + 2.50" FROM "DB"."S"."T""#
        );
    }

    #[test]
    fn values_tables_name_their_columns_column1_upwards() {
        let render = |sql: &str| query(sql).render(&qualify);
        // No alias, a bare alias and a derived table all get COLUMN1.. names.
        for sql in [
            "select column1, column2 from values ('a', 1), ('b', 2)",
            "select v.column1 from values ('a', 1) as v",
            "select column1 from (values ('a', 1))",
        ] {
            let out = render(sql);
            assert!(out.contains(r#"("COLUMN1", "COLUMN2")"#), "{sql}: {out}");
        }
        // Two lists without an alias get different made-up aliases.
        let out = render("select * from values (1) cross join values (2)");
        assert!(
            out.contains(r#""$VALUES1""#) && out.contains(r#""$VALUES2""#),
            "{out}"
        );
        // A column list the query wrote is kept.
        let out = render("select x from values (1), (2) as v(x)");
        assert!(
            out.contains(r#"AS "V" ("X")"#) && !out.contains("COLUMN1"),
            "{out}"
        );
    }

    #[test]
    fn recursive_cte_anchors_widen_their_columns() {
        let q = query(
            "with recursive r(n, s) as (select 1, 'a' union all select n + 1, s from r where n < 3) select n from r",
        );
        assert_eq!(
            q.render(&qualify),
            r#"WITH RECURSIVE "R" ("N", "S") AS (SELECT snowmock_widen(1) AS "1", snowmock_widen('a') AS "'A'" UNION ALL SELECT "N" + 1 AS "N + 1", "S" AS "S" FROM "R" WHERE "N" < 3) SELECT "N" AS "N" FROM "R""#
        );
        for sql in [
            "with r as (select 1 n union all select 2) select n from r",
            "with recursive a as (select 1 x union all select 2) select x from a",
        ] {
            assert!(
                !query(sql).render(&qualify).contains("snowmock_widen"),
                "{sql}"
            );
        }
    }

    #[test]
    fn ctes_aliases_and_wildcards() {
        let q = query(
            "with x as (select * from raw.events e) select x.id from x join dim d on d.id = x.id",
        );
        let tables = q.tables();
        assert_eq!(
            tables,
            [
                ObjName(vec!["RAW".into(), "EVENTS".into()]),
                ObjName(vec!["DIM".into()])
            ]
        );
        let sql = q.render(&qualify);
        assert_eq!(
            sql,
            r#"WITH "X" AS (SELECT * FROM "DB"."S"."EVENTS" "E") SELECT "X"."ID" AS "ID" FROM "X" JOIN "DB"."S"."DIM" "D" ON "D"."ID" = "X"."ID""#
        );
    }

    #[test]
    fn default_expressions_are_normalised() {
        assert_eq!(
            engine_expr("CURRENT_TIMESTAMP()").unwrap(),
            "current_timestamp()"
        );
        assert_eq!(engine_expr("'n/a'").unwrap(), "'n/a'");
    }

    #[test]
    fn variables_become_literals_and_casts() {
        let q = query(
            "select a + $x from t where b = $Y and c = getvariable('Z') and d = ? and e = $1",
        );
        let seen = std::cell::RefCell::new(Vec::new());
        let out = q
            .with_variables(&|r, _| {
                seen.borrow_mut().push(format!("{r:?}"));
                Ok(match r {
                    VariableRef::Dollar("X") => BindLiteral::Number("5".into()),
                    VariableRef::Dollar(_) => BindLiteral::Cast {
                        text: Some("2026-12-18".into()),
                        ty: "DATE".into(),
                    },
                    VariableRef::Get(_) | VariableRef::GetComputed(_) => BindLiteral::Cast {
                        text: None,
                        ty: "VARCHAR(134217728)".into(),
                    },
                })
            })
            .unwrap();
        // `?` and `$1` are not variables.
        assert_eq!(
            seen.into_inner(),
            ["Dollar(\"X\")", "Dollar(\"Y\")", "Get(\"Z\")"]
        );
        let sql = out.render(&qualify);
        assert!(sql.contains(r#""A" + 5"#), "{sql}");
        assert!(sql.contains("CAST('2026-12-18' AS DATE)"), "{sql}");
        assert!(sql.contains("CAST(NULL AS VARCHAR(134217728))"), "{sql}");
        assert!(sql.contains('?') && sql.contains("$1"), "{sql}");
    }

    #[test]
    fn getvariable_of_an_expression_is_computed_by_the_caller() {
        let q = query("select getvariable('A' || $x), getvariable('B'), getvariable($x) from t");
        let seen = std::cell::RefCell::new(Vec::new());
        q.with_variables(&|r, _| {
            seen.borrow_mut().push(format!("{r:?}"));
            Ok(match r {
                VariableRef::Dollar(_) => BindLiteral::Text("c".into()),
                _ => BindLiteral::Null,
            })
        })
        .unwrap();
        // The text of a computed argument has its variables replaced; a
        // variable that is a literal by then is looked up by name.
        assert_eq!(
            seen.into_inner(),
            [
                "Dollar(\"X\")",
                "GetComputed(\"'A' || 'c'\")",
                "Get(\"B\")",
                "Dollar(\"X\")",
                "Get(\"c\")"
            ]
        );
    }

    #[test]
    fn binds_become_quoted_literals() {
        let q = query("select a from t where b = ? and c = :1 and d = ?");
        let bound = q
            .bind(&|pos, _| {
                Ok(match pos {
                    1 => BindLiteral::Text("x'); drop table t; --".into()),
                    _ => BindLiteral::Number("42".into()),
                })
            })
            .unwrap();
        assert_eq!(
            bound.render(&qualify),
            r#"SELECT "A" AS "A" FROM "DB"."S"."T" WHERE "B" = 'x''); drop table t; --' AND "C" = 'x''); drop table t; --' AND "D" = 42"#
        );
        let missing = q.bind(&|pos, p| {
            if pos == 2 {
                Err(p.missing_bind())
            } else {
                Ok(BindLiteral::Null)
            }
        });
        let err = missing.unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("002049", "42601")
        );
        // The second `?` is at 0-based column 47 of line 1.
        assert_eq!(
            err.message,
            "SQL compilation error: error line 1 at position 47\nBind variable ? not set."
        );
    }

    #[test]
    fn array_binding_expands_one_values_row() {
        let q = query("values (?, ?, 'k')");
        let bound = q
            .bind_rows(3, &|row, pos, _| {
                Ok(if pos == 1 {
                    BindLiteral::Number(row.to_string())
                } else {
                    BindLiteral::Null
                })
            })
            .unwrap();
        assert_eq!(
            bound.values_as_text().unwrap(),
            "VALUES (CAST(0 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR)), (CAST(1 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR)), (CAST(2 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR))"
        );
        assert_eq!(
            query("select ?")
                .bind_rows(2, &|_, _, _| Ok(BindLiteral::Null))
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
    }

    #[test]
    fn repeated_output_names_get_distinct_engine_aliases() {
        let q =
            query("select 7, 7, 1 as a, 2 as a, 3 as \"a\", 7 union all select 1, 2, 3, 4, 5, 6");
        let sql = q.render(&qualify);
        assert_eq!(
            sql,
            "SELECT 7 AS \"7\", 7 AS \"7\u{1f}2\", 1 AS \"A\", 2 AS \"A\u{1f}2\", 3 AS \"a\", 7 AS \"7\u{1f}3\" \
             UNION ALL SELECT 1 AS \"1\", 2 AS \"2\", 3 AS \"3\", 4 AS \"4\", 5 AS \"5\", 6 AS \"6\""
        );
        for (engine, name) in [("7", "7"), ("7\u{1f}2", "7"), ("A\u{1f}2", "A"), ("a", "a")] {
            assert_eq!(column_name(engine), name);
        }
    }

    #[test]
    fn columns_in_using_are_canonical() {
        for (sql, from) in [
            (
                "select * from t join u using (id, \"k\")",
                r#""DB"."S"."T" JOIN "DB"."S"."U" USING("ID", "k")"#,
            ),
            (
                "select * from t left join u using (Id) full outer join v using (id)",
                r#""DB"."S"."T" LEFT JOIN "DB"."S"."U" USING("ID") FULL JOIN "DB"."S"."V" USING("ID")"#,
            ),
            (
                "select * from t join (u join v using (id)) using (id)",
                r#""DB"."S"."T" JOIN ("DB"."S"."U" JOIN "DB"."S"."V" USING("ID")) USING("ID")"#,
            ),
            (
                "select * from t where exists (select * from u join v using (id))",
                r#""DB"."S"."T" WHERE EXISTS (SELECT * FROM "DB"."S"."U" JOIN "DB"."S"."V" USING("ID"))"#,
            ),
        ] {
            let rendered = format!("SELECT * FROM {from}");
            assert_eq!(query(sql).render(&qualify), rendered, "{sql}");
        }
    }

    #[test]
    fn wildcard_qualifiers_and_exclusions_are_canonical() {
        let q = query(
            "select t.*, \"u\".* exclude (a, \"b\"), * exclude c from t join u \"u\" on t.a = \"u\".a",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT "DB"."S"."T".*, "u".* EXCLUDE ("A", "b"), * EXCLUDE "C" FROM "DB"."S"."T" JOIN "DB"."S"."U" "u" ON "T"."A" = "u"."A""#
        );
        // A qualifier naming an unaliased table becomes the table's full name,
        // which is what the engine matches a wildcard against; aliases and CTE
        // names stay.
        let q = query(
            "with c as (select 1 as a) select s.t.*, c.*, x.* from s.t, c, (select 2 as b) x",
        );
        assert_eq!(
            q.render(&qualify),
            r#"WITH "C" AS (SELECT 1 AS "A") SELECT "DB"."S"."T".*, "C".*, "X".* FROM "DB"."S"."T", "C", (SELECT 2 AS "B") "X""#
        );
        // Only the tables of the wildcard's own FROM count: here `t` is an
        // alias or a CTE, and the table `s.t` is in another scope.
        for (sql, rendered) in [
            (
                "select t.* from (select 1 a from s.t) y, t2 as t",
                r#"SELECT "T".* FROM (SELECT 1 AS "A" FROM "DB"."S"."T") "Y", "DB"."S"."T2" AS "T""#,
            ),
            (
                "with t as (select 1 a) select t.* from t where exists (select 1 from s.t)",
                r#"WITH "T" AS (SELECT 1 AS "A") SELECT "T".* FROM "T" WHERE EXISTS (SELECT 1 AS "1" FROM "DB"."S"."T")"#,
            ),
            (
                "select t.* from a join (b join s.t on true) on true",
                r#"SELECT "DB"."S"."T".* FROM "DB"."S"."A" JOIN ("DB"."S"."B" JOIN "DB"."S"."T" ON true) ON true"#,
            ),
        ] {
            assert_eq!(query(sql).render(&qualify), rendered, "{sql}");
        }
    }

    #[test]
    fn wildcard_rename_expands_to_the_tables_columns() {
        let cols = |t: &[String]| {
            (t.last().map(String::as_str) == Some("T"))
                .then(|| vec!["A".to_string(), "B".to_string(), "C".to_string()])
        };
        let render = |sql: &str| query(sql).render_with_columns(&qualify, &cols);
        assert_eq!(
            render("select * rename a as z from t"),
            r#"SELECT "A" AS "Z", "B", "C" FROM "DB"."S"."T""#
        );
        assert_eq!(
            render(r#"select * rename (a as z, b as "y") from t"#),
            r#"SELECT "A" AS "Z", "B" AS "y", "C" FROM "DB"."S"."T""#
        );
        assert_eq!(
            render("select x.* exclude c rename a as z from t x"),
            r#"SELECT "X"."A" AS "Z", "X"."B" FROM "DB"."S"."T" "X""#
        );
        // Not a table, or not a column: left to the engine to reject.
        for sql in [
            "select * rename a as z from (select 1 a) d",
            "select * rename q as z from t",
            "select * replace (a + 1 as a) rename b as z from t",
            "select * exclude a rename a as z from t",
            "select * exclude q rename a as z from t",
            "select * rename a as z from t join t2 on true",
        ] {
            assert!(render(sql).contains("RENAME"), "{sql}");
        }
    }

    #[test]
    fn a_wildcard_that_repeats_a_name_is_expanded_and_made_distinct() {
        let cols = |t: &[String]| {
            (t.last().map(String::as_str) == Some("T"))
                .then(|| vec!["A".to_string(), "B".to_string()])
        };
        let render = |sql: &str| query(sql).render_with_columns(&qualify, &cols);
        assert_eq!(
            render("select *, a from t"),
            "SELECT \"A\" AS \"A\", \"B\" AS \"B\", \"A\" AS \"A\u{1f}2\" FROM \"DB\".\"S\".\"T\""
        );
        assert_eq!(
            render("select a, * from t"),
            "SELECT \"A\" AS \"A\", \"A\" AS \"A\u{1f}2\", \"B\" AS \"B\" FROM \"DB\".\"S\".\"T\""
        );
        assert_eq!(
            render("select x.*, x.* exclude b from t x"),
            "SELECT \"X\".\"A\" AS \"A\", \"X\".\"B\" AS \"B\", \"X\".\"A\" AS \"A\u{1f}2\" FROM \"DB\".\"S\".\"T\" \"X\""
        );
        // No repeat, or columns not known: the wildcard stays.
        for sql in [
            "select *, 1 from t",
            "select *, a from (select * from t) d",
            "select *, a from (select 1 a) d(x)",
            "select *, a from (select 1 a) d, (select 2 b) e",
        ] {
            assert!(render(sql).contains('*'), "{sql}");
        }
    }

    #[test]
    fn a_wildcard_over_a_subquery_or_cte_that_repeats_a_name_is_expanded() {
        let render = |sql: &str| query(sql).render(&qualify);
        assert_eq!(
            render("select *, a from (select 1 a) d"),
            "SELECT \"D\".\"A\" AS \"A\", \"A\" AS \"A\u{1f}2\" FROM (SELECT 1 AS \"A\") \"D\""
        );
        assert_eq!(
            render("select d.*, a from (select 1 a) d"),
            "SELECT \"D\".\"A\" AS \"A\", \"A\" AS \"A\u{1f}2\" FROM (SELECT 1 AS \"A\") \"D\""
        );
        assert_eq!(
            render("with c as (select 1 a, 2 b) select b, *, a from c"),
            "WITH \"C\" AS (SELECT 1 AS \"A\", 2 AS \"B\") SELECT \"B\" AS \"B\", \"C\".\"A\" AS \"A\", \"C\".\"B\" AS \"B\u{1f}2\", \"A\" AS \"A\u{1f}2\" FROM \"C\""
        );
        // A column the subquery repeats keeps its engine name inside, and its
        // Snowflake name outside.
        assert_eq!(
            render("select *, b from (select 1 a, 2 b, 3 b) d"),
            "SELECT \"D\".\"A\" AS \"A\", \"D\".\"B\" AS \"B\", \"D\".\"B\u{1f}2\" AS \"B\u{1f}2\", \"B\" AS \"B\u{1f}3\" FROM (SELECT 1 AS \"A\", 2 AS \"B\", 3 AS \"B\u{1f}2\") \"D\""
        );
    }

    #[test]
    fn a_reference_to_a_repeated_name_is_ambiguous() {
        let check = |sql: &str| {
            query(sql)
                .render_checked(&qualify, &|_| None)
                .map_err(|e| (e.code, e.sqlstate, e.message))
        };
        for sql in [
            "select a from (select 1 as a, 2 as a)",
            "select x.a from (select 1 as a, 2 as a) x",
            "select 1 from (select 1 as a, 2 as a) where a = 1",
            "with c as (select 1 as a, 2 as a) select a from c",
            "select a from (select 1 as a, 2 as a union all select 3, 4)",
            "select 1 as a, 2 as a order by a",
            "select a, a from t order by a + 1",
            "select a as b, b from t order by b",
            "select a from t, (select 1 as a, 2 as a) x",
            "with c(a, a) as (select 1, 2) select a from c",
            "select a from (select 1 as a, 2 as a) d(b, a)",
            "select a from (select 1 as a, 2 as a) d(x, y)",
            "with c as (select 1 as a, 2 as a) select a from c d(b, a)",
            // Through a wildcard over a subquery or CTE (#236).
            "select a from (select *, a from (select 1 a))",
            "with c as (select 1 a) select a from (select *, a from c)",
            // GROUP BY a repeated alias that no input column has (#236).
            "select 1 as a, 2 as a group by a",
            "select 1 as a, 2 as a group by a + 1",
            "select 1 as a, 2 as a group by a, 1",
            "select a as x, b as x from (select 1 a, 2 b) group by x",
            // A subquery naming the outer query's repeated name (#236).
            "select (select a) from (select 1 a, 2 a)",
            "select (select x.a) from (select 1 a, 2 a) x",
            "select (select 1 where a = 1) from (select 1 a, 2 a)",
            "select (select a + 1) from (select 1 a, 2 a) x",
            "select (select (select a)) from (select 1 a, 2 a) x",
            "select (select a from (select 9 b)) from (select 1 a, 2 a) x",
            "select 1 from (select 1 a, 2 a) x where x.a in (select 1)",
            "with c as (select 1 a, 2 a) select (select a) from c",
        ] {
            let Err(err) = check(sql) else {
                panic!("{sql} should be ambiguous");
            };
            assert_eq!(err.0, "002028", "{sql}");
            assert_eq!(err.1, "42601", "{sql}");
            assert!(
                err.2
                    .starts_with("SQL compilation error:\nambiguous column name '"),
                "{sql}"
            );
        }
        assert_eq!(
            check("select a from (select 1 as a, 2 as a)")
                .unwrap_err()
                .2,
            "SQL compilation error:\nambiguous column name 'A'"
        );
        // Fine: the repeat is never named, or the name is not repeated.
        for sql in [
            "select * from (select 1 as a, 2 as a)",
            "select x.* from (select 1 as a, 2 as a) x",
            "select count(*) from (select 1 as a, 2 as a)",
            "select 1 as a, 2 as a order by 1",
            "select 1 as a, 2 as a from t where a = 1",
            "select b from (select 1 as a, 2 as a, 3 as b)",
            "select t.a from t, (select 1 as a, 2 as a) x",
            "select 1 as a, 2 as b order by a",
            "with c(b, a) as (select 1 as a, 2 as a) select a from c",
            "select a from (select 1 as x, 2 as y) d(a, a)",
            "select b from (select 1 as a, 2 as a) d(b, c)",
            // GROUP BY an input column, an index or an unrepeated alias.
            "select 1 as a, 2 as a from (select 5 a) group by a",
            "select 1 as x, 2 as x from (select 5 a) group by a",
            "select 1 as a, 2 as a group by 1",
            "select 1 as a, 2 as a, 3 as b group by b",
            // The subquery finds the name in its own FROM or qualifier.
            "select (select a from (select 9 a)) from (select 1 a, 2 a) x",
            "select (select y.a from (select 9 a) y) from (select 1 a, 2 a) x",
            "select (select x.a from (select 7 a) x) from (select 1 a, 2 a) x",
            "select (select a) from (select 1 a, 2 b)",
            // The subquery's own alias is the name it means.
            "select (select 5 a order by a) from (select 1 a, 2 a)",
            "select (select 5 a where a = 5) from (select 1 a, 2 a)",
            "select (select 5 a group by a) from (select 1 a, 2 a)",
            "select (select 5 a having a = 5) from (select 1 a, 2 a)",
        ] {
            assert!(check(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn values_lists_are_recognised() {
        assert!(query("values (1, 'a'), (2, null)").is_values());
        assert_eq!(
            query("values (1, 'a'), (2 + x, null)")
                .values_as_text()
                .unwrap(),
            r#"VALUES (CAST(1 AS VARCHAR), CAST('a' AS VARCHAR)), (CAST(2 + "X" AS VARCHAR), CAST(NULL AS VARCHAR))"#
        );
        assert!(!query("select 1").is_values());
    }
}
