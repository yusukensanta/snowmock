//! What a `VALUES` list takes no call of: `002014`.
//!
//! Snowflake folds the constants of a cell first and then looks at what is left, so
//! `LENGTH('a')` is refused and `LENGTH(NULL)`, `ROUND(5)` and `IFF(FALSE, LENGTH('a'), 1)`
//! run. Only what was recorded is refused (2026-12-31, #1585): where it isn't clear what
//! Snowflake folds, the statement runs.

use std::collections::HashSet;
use std::ops::ControlFlow;

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    BinaryOperator, CastKind, CeilFloorKind, DataType, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, Ident, InTarget, ObjectName, ObjectNamePart, Query,
    SetExpr, UnaryOperator, Value, Visitor,
};

use crate::walk::Visit;

mod shape;

/// The functions that give new values: refused wherever they are written, also with a seed.
const GENERATORS: &[&str] = &[
    "NORMAL",
    "RANDOM",
    "RANDSTR",
    "SEQ1",
    "SEQ2",
    "SEQ4",
    "SEQ8",
    "UNIFORM",
    "UUIDV7",
    "UUID_STRING",
    "ZIPF",
];

/// Refused also when an argument is `NULL`.
const WITH_NULL_TOO: &[&str] = &[
    "BOOLAND",
    "BOOLNOT",
    "BOOLOR",
    "BOOLXOR",
    "CHARINDEX",
    "DATEFROMPARTS",
    "DATE_FROM_PARTS",
    "HASH",
    "MD5",
    "MD5_BINARY",
    "MD5_HEX",
    "MD5_NUMBER_LOWER64",
    "MD5_NUMBER_UPPER64",
    "POSITION",
    "REGEXP_COUNT",
    "REGEXP_INSTR",
    "REGEXP_LIKE",
    "REGEXP_REPLACE",
    "REGEXP_SUBSTR",
    "REPLACE",
    "RLIKE",
    "RPAD",
    "SHA1",
    "SHA1_BINARY",
    "SHA1_HEX",
    "SHA2",
    "SHA2_BINARY",
    "SHA2_HEX",
    "TIMEFROMPARTS",
    "TIMESTAMPFROMPARTS",
    "TIMESTAMPLTZFROMPARTS",
    "TIMESTAMPNTZFROMPARTS",
    "TIMESTAMPTZFROMPARTS",
    "TIMESTAMP_FROM_PARTS",
    "TIMESTAMP_LTZ_FROM_PARTS",
    "TIMESTAMP_NTZ_FROM_PARTS",
    "TIMESTAMP_TZ_FROM_PARTS",
    "TIME_FROM_PARTS",
];

/// Refused unless an argument is `NULL`, when the call is folded to `NULL`.
const UNLESS_NULL: &[&str] = &[
    "ACOS",
    "ACOSH",
    "ASCII",
    "ASIN",
    "ASINH",
    "ATAN",
    "ATAN2",
    "ATANH",
    "BASE64_DECODE_BINARY",
    "BASE64_DECODE_STRING",
    "BASE64_ENCODE",
    "BITAND",
    "BITNOT",
    "BITSHIFTLEFT",
    "BITSHIFTRIGHT",
    "BITXOR",
    "BIT_AND",
    "BIT_LENGTH",
    "BIT_NOT",
    "BIT_SHIFTLEFT",
    "BIT_SHIFTRIGHT",
    "BIT_XOR",
    "CBRT",
    "CHAR",
    "CHR",
    "COMPRESS",
    "COS",
    "COSH",
    "COT",
    "DATEDIFF",
    "DAYNAME",
    "EDITDISTANCE",
    "EXP",
    "FACTORIAL",
    "HAVERSINE",
    "HEX_DECODE_BINARY",
    "HEX_DECODE_STRING",
    "HEX_ENCODE",
    "JAROWINKLER_SIMILARITY",
    "LEN",
    "LENGTH",
    "LN",
    "LOG",
    "LPAD",
    "MONTHNAME",
    "MONTHS_BETWEEN",
    "NEXT_DAY",
    "OCTET_LENGTH",
    "POW",
    "POWER",
    "PREVIOUS_DAY",
    "QUARTER",
    "REPEAT",
    "REVERSE",
    "SIGN",
    "SIN",
    "SINH",
    "SOUNDEX",
    "SPACE",
    "SQRT",
    "SQUARE",
    "TAN",
    "TANH",
    "TIMEDIFF",
    "TIMESTAMPDIFF",
    "TRANSLATE",
    "TRY_BASE64_DECODE_BINARY",
    "TRY_BASE64_DECODE_STRING",
    "TRY_HEX_DECODE_BINARY",
    "TRY_HEX_DECODE_STRING",
    "TRY_TO_BOOLEAN",
    "UNICODE",
    "WIDTH_BUCKET",
];

/// `002014` for what a `VALUES` list takes not, in `values`, which are in one.
pub(crate) fn check(values: &impl Visit) -> ControlFlow<SfError> {
    // What fails to compile fails for that, wherever it is in the list.
    if values.visit(&mut Unfit::default()).is_break() {
        return ControlFlow::Continue(());
    }
    values.visit(&mut Refuse::default())
}

/// Whether `statement` has a `LIKE ALL`, as the parser reads one.
pub(crate) fn has_like_all(statement: &impl Visit) -> bool {
    let found = crate::walk::visit_expressions(statement, |e| match e {
        Expr::Like { pattern, .. } if crate::like_any::of_all(pattern).is_some() => {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    });
    found.is_break()
}

/// `002014` for a `LIKE ALL` in a `VALUES` list of `statement`. It is looked for
/// in the statement before [`crate::like_any`] writes it as its conditions, which
/// are taken.
pub(crate) fn check_like_all(statement: &impl Visit) -> SfResult<()> {
    let found = statement.visit(&mut LikeAll);
    found.break_value().map_or(Ok(()), Err)
}

struct LikeAll;

impl Visitor for LikeAll {
    type Break = SfError;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<SfError> {
        let SetExpr::Values(values) = &*query.body else {
            return ControlFlow::Continue(());
        };
        if values.rows.visit(&mut Unfit::default()).is_break() {
            return ControlFlow::Continue(());
        }
        values.rows.visit(&mut Refuse {
            like_all_only: true,
            ..Refuse::default()
        })
    }
}

/// Breaks at a name that no list knows, or at a call whose arguments don't fit its
/// function: Snowflake reports those first (recorded 2026-12-31).
#[derive(Default)]
struct Unfit {
    /// How many subqueries the walk is in: they have names of their own.
    queries: usize,
}

impl Visitor for Unfit {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.queries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        let unfit = match expr {
            Expr::Identifier(name) => self.queries == 0 && !is_word(&name.value),
            // A sequence's next value is no column.
            Expr::CompoundIdentifier(parts) => {
                let next = parts
                    .last()
                    .is_some_and(|part| part.value.eq_ignore_ascii_case("NEXTVAL"));
                self.queries == 0 && !next
            }
            Expr::Function(f) => name_of(f).is_some_and(|name| {
                let args = arguments(f);
                match name.as_str() {
                    // `TRUNC` also cuts dates, to a part.
                    "CEIL" | "ROUND" => {
                        args.len() > 3 || !args.first().is_some_and(|a| shape::is_number(a))
                    }
                    name => {
                        (WITH_NULL_TOO.contains(&name) || UNLESS_NULL.contains(&name))
                            && !shape::fits(name, &args)
                    }
                }
            }),
            _ => false,
        };
        if unfit {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

/// The functions that are written without brackets.
const BARE_CALLS: &[&str] = &[
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "LOCALTIME",
    "LOCALTIMESTAMP",
];

/// Whether a bare word isn't a column: a call, a part of a date, or the place of a
/// `DEFAULT`.
fn is_word(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    crate::default_value::is_marker(&name)
        || BARE_CALLS.contains(&name.as_str())
        || DATE_PARTS.contains(&name.as_str())
}

/// The parts of a date as the engine reads them (`date_trunc.rs` and `date_part.rs`).
const DATE_PARTS: &[&str] = &[
    "D",
    "DAY",
    "DAYOFMONTH",
    "DAYOFWEEK",
    "DAYOFWEEKISO",
    "DAYOFWEEK_ISO",
    "DAYOFYEAR",
    "DAYS",
    "DD",
    "DOW",
    "DOW_ISO",
    "DOY",
    "DW",
    "DW_ISO",
    "DY",
    "EPOCH",
    "EPOCH_MICROSECOND",
    "EPOCH_MICROSECONDS",
    "EPOCH_MILLISECOND",
    "EPOCH_MILLISECONDS",
    "EPOCH_NANOSECOND",
    "EPOCH_NANOSECONDS",
    "EPOCH_SECOND",
    "EPOCH_SECONDS",
    "H",
    "HH",
    "HOUR",
    "HOURS",
    "HR",
    "HRS",
    "M",
    "MI",
    "MICROSECOND",
    "MICROSECONDS",
    "MILLISECON",
    "MILLISECOND",
    "MILLISECONDS",
    "MIN",
    "MINS",
    "MINUTE",
    "MINUTES",
    "MM",
    "MON",
    "MONS",
    "MONTH",
    "MONTHS",
    "MS",
    "MSEC",
    "MSECONDS",
    "MSECS",
    "NANOSEC",
    "NANOSECOND",
    "NANOSECONDS",
    "NANOSECS",
    "NS",
    "NSEC",
    "NSECOND",
    "NSECONDS",
    "NSECS",
    "Q",
    "QTR",
    "QTRS",
    "QUARTER",
    "QUARTERS",
    "S",
    "SEC",
    "SECOND",
    "SECONDS",
    "SECS",
    "TIMEZONE_HOUR",
    "TIMEZONE_MINUTE",
    "TZH",
    "TZM",
    "US",
    "USEC",
    "USECONDS",
    "USECS",
    "W",
    "WEEK",
    "WEEKDAY",
    "WEEKDAY_ISO",
    "WEEKISO",
    "WEEKOFYEAR",
    "WEEKS",
    "WEEK_ISO",
    "WK",
    "WOY",
    "WY",
    "Y",
    "YEAR",
    "YEARDAY",
    "YEAROFWEEK",
    "YEAROFWEEKISO",
    "YEARS",
    "YEAR_OF_WEEK",
    "YEAR_OF_WEEK_ISO",
    "YR",
    "YRS",
    "YY",
    "YYY",
    "YYYY",
];

#[derive(Default)]
struct Refuse {
    /// Expressions that Snowflake may fold away: only a generator is refused in them.
    folded: HashSet<*const Expr>,
    /// How many of those the walk is in.
    inside: usize,
    /// Only `LIKE ALL` is looked for: the rest is looked at later.
    like_all_only: bool,
}

impl Visitor for Refuse {
    type Break = SfError;

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        if self.folded.contains(&std::ptr::from_ref(expr)) {
            self.inside += 1;
        }
        let looked = !self.like_all_only || matches!(expr, Expr::Like { .. });
        if let Some(shown) = looked.then(|| refused(expr, self.inside > 0)).flatten() {
            return ControlFlow::Break(SfError::new(
                "002014",
                "22000",
                format!("SQL compilation error:\nInvalid expression [{shown}] in VALUES clause"),
            ));
        }
        self.folded.extend(
            maybe_folded(expr)
                .into_iter()
                .map(std::ptr::from_ref::<Expr>),
        );
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        if self.folded.contains(&std::ptr::from_ref(expr)) {
            self.inside -= 1;
        }
        ControlFlow::Continue(())
    }
}

/// The name that `f` calls, in capitals, if it isn't quoted or qualified.
fn name_of(f: &Function) -> Option<String> {
    match f.name.0.as_slice() {
        [ObjectNamePart::Identifier(name)] if name.quote_style.is_none() => {
            Some(name.value.to_ascii_uppercase())
        }
        _ => None,
    }
}

fn arguments(f: &Function) -> Vec<&Expr> {
    let FunctionArguments::List(list) = &f.args else {
        return Vec::new();
    };
    let value = list.args.iter().filter_map(|arg| match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
        _ => None,
    });
    value.collect()
}

/// Whether a `NULL` is written anywhere in `expr`, or can come of a `NULLIF`: Snowflake can
/// then fold the call around it to `NULL`.
fn may_be_null(expr: &Expr) -> bool {
    let found = crate::walk::visit_expressions(expr, |e| {
        let null = match e {
            Expr::Value(v) => v.value == Value::Null,
            Expr::Case { else_result, .. } => else_result.is_none(),
            Expr::Function(f) => name_of(f).is_some_and(|name| {
                matches!(name.as_str(), "DECODE" | "NULLIF" | "NULLIFZERO")
                    || name.starts_with("TRY_")
            }),
            _ => false,
        };
        if null {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    found.is_break()
}

/// Whether a function with this argument may be folded to `NULL` with all it holds. Not for
/// a call that is refused with a `NULL` of its own.
fn folds_a_call(arg: &Expr) -> bool {
    let refused = crate::walk::visit_expressions(arg, |e| match e {
        Expr::Function(f)
            if name_of(f).is_some_and(|name| WITH_NULL_TOO.contains(&name.as_str())) =>
        {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    });
    may_be_null(arg) && !refused.is_break()
}

fn is_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(v) if v.value != Value::Null)
}

fn is_written_null(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(v) if v.value == Value::Null)
}

/// The value of a condition that is written as `TRUE`, `FALSE` or `NULL`; a `NULL` takes
/// the other branch.
fn written(condition: &Expr) -> Option<bool> {
    match condition {
        Expr::Nested(e) => written(e),
        Expr::Value(v) => match v.value {
            Value::Boolean(b) => Some(b),
            Value::Null => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// The parts of `expr` that Snowflake folds away, or may.
fn maybe_folded(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            let mut folded = Vec::new();
            // Whether an earlier `WHEN TRUE` has taken the rows.
            let mut taken = false;
            // Whether every earlier condition is written as not true.
            let mut none = true;
            for when in conditions {
                let condition = operand
                    .is_none()
                    .then(|| written(&when.condition))
                    .flatten();
                if taken {
                    folded.push(&when.condition);
                }
                if taken || condition != Some(true) || !none {
                    folded.push(&when.result);
                }
                taken |= none && condition == Some(true);
                none &= condition == Some(false);
            }
            if !none {
                folded.extend(else_result.as_deref());
            }
            folded
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And | BinaryOperator::Or,
            right,
        } => vec![left, right],
        Expr::BinaryOp { left, right, .. } if may_be_null(left) || may_be_null(right) => {
            vec![left, right]
        }
        // A text compared with a `TRY_CAST`, which can be `NULL`.
        Expr::BinaryOp { left, right, .. }
            if (is_refused_text(left) && has_try_cast(right))
                || (is_refused_text(right) && has_try_cast(left)) =>
        {
            vec![left, right]
        }
        Expr::In {
            expr,
            target: InTarget::List(list),
            ..
        } if may_be_null(expr) || list.iter().all(is_written_null) => {
            std::iter::once(&**expr).chain(list).collect()
        }
        Expr::Function(f) => {
            let args = arguments(f);
            match name_of(f).as_deref() {
                Some("IFF") => match args.first().and_then(|c| written(c)) {
                    Some(true) => args.into_iter().skip(2).collect(),
                    Some(false) => args.into_iter().skip(1).take(1).collect(),
                    None => args.into_iter().skip(1).collect(),
                },
                Some("NVL2") => match args.first().copied() {
                    Some(value) if is_written_null(value) => {
                        args.into_iter().skip(1).take(1).collect()
                    }
                    Some(value) if is_literal(value) => args.into_iter().skip(2).collect(),
                    _ => args.into_iter().skip(1).collect(),
                },
                Some("DECODE") => args.into_iter().skip(1).collect(),
                // Only what follows a written `NULL` is sure to be looked at.
                Some("COALESCE" | "NVL" | "IFNULL") => {
                    let looked = args.iter().take_while(|a| is_written_null(a)).count() + 1;
                    args.into_iter().skip(looked).collect()
                }
                // These look at a `NULL` themselves.
                Some("EQUAL_NULL") => Vec::new(),
                _ if args.iter().any(|a| folds_a_call(a)) => args,
                _ => Vec::new(),
            }
        }
        // The parser reads these as their own kind.
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            let args = [Some(expr), substring_from.as_ref(), substring_for.as_ref()];
            if args.iter().flatten().any(|a| folds_a_call(a)) {
                args.into_iter().flatten().map(|a| &**a).collect()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// Whether `ROUND`, `CEIL` or `TRUNC` of `value` alone stays a call: of a whole number it is
/// the number itself.
fn has_fraction(value: &Expr) -> bool {
    match value {
        Expr::Nested(e)
        | Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: e,
        } => has_fraction(e),
        Expr::Value(v) => match &v.value {
            Value::Number(text, _) => text
                .split_once('.')
                .is_some_and(|(_, part)| part.bytes().any(|b| (b'1'..=b'9').contains(&b))),
            Value::SingleQuotedString(_) => true,
            _ => false,
        },
        Expr::Cast { data_type, .. } => matches!(
            data_type,
            DataType::Float(_) | DataType::Double(_) | DataType::DoublePrecision
        ),
        _ => false,
    }
}

/// Whether `ROUND`, `CEIL`, `FLOOR` or `TRUNC` of these arguments is refused. `FLOOR` of one
/// runs, and a text as the second is a part of a date for `TRUNC`.
fn rounds(floor: bool, args: &[&Expr]) -> bool {
    match args {
        _ if args.len() > 3 || !args.first().is_some_and(|a| shape::is_number(a)) => false,
        [value] => !floor && !may_be_null(value) && has_fraction(value),
        [value, scale, ..] => {
            let part = matches!(scale, Expr::Identifier(_))
                || matches!(scale, Expr::Value(v)
                    if matches!(v.value, Value::SingleQuotedString(_)));
            !part && !may_be_null(value) && !may_be_null(scale) && shape::is_number(scale)
        }
        [] => false,
    }
}

/// Whether `expr` is written as a date: of two such, Snowflake takes no difference
/// (recorded 2026-12-31 and 2027-01-01).
fn is_day(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e) => is_day(e),
        Expr::Identifier(name) => {
            name.quote_style.is_none() && name.value.eq_ignore_ascii_case("CURRENT_DATE")
        }
        Expr::Function(f) => name_of(f).is_some_and(|name| match name.as_str() {
            "CURRENT_DATE" => arguments(f).is_empty(),
            // Of a constant, and with a format.
            "TO_DATE" | "TRY_TO_DATE" => {
                let args = arguments(f);
                (1..=2).contains(&args.len()) && args.iter().all(|a| is_constant(a))
            }
            _ => false,
        }),
        // A cast of a column isn't recorded.
        Expr::Cast {
            data_type, expr, ..
        } => *data_type == DataType::Date && is_constant(expr),
        Expr::TypedString(typed) => typed.data_type == DataType::Date,
        // A date with days added or taken is a date.
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Plus | BinaryOperator::Minus,
            right,
        } => is_day(left) && is_whole(right),
        _ => false,
    }
}

/// Whether `expr` is a value that is written, cast or not, or the time it is now.
fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e) | Expr::Cast { expr: e, .. } => is_constant(e),
        Expr::Value(_) | Expr::TypedString(_) => true,
        Expr::Identifier(name) => {
            name.quote_style.is_none() && BARE_CALLS.contains(&&*name.value.to_ascii_uppercase())
        }
        Expr::Function(f) => name_of(f)
            .is_some_and(|name| BARE_CALLS.contains(&name.as_str()) && arguments(f).is_empty()),
        _ => false,
    }
}

fn is_whole(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e) => is_whole(e),
        Expr::Value(v) => matches!(&v.value, Value::Number(text, _) if !text.contains('.')),
        Expr::BinaryOp { left, right, .. } => is_whole(left) && is_whole(right),
        _ => false,
    }
}

/// Whether `expr` is written as a number: digits, a cast of a number or of a number's
/// text to a number type, or the sum, difference or product of such. A `TRY_CAST` of
/// other text is `NULL`.
fn is_written_number(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e)
        | Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: e,
        } => is_written_number(e),
        Expr::Value(v) => matches!(v.value, Value::Number(..)),
        Expr::Cast {
            data_type, expr, ..
        } => {
            // `NaN` and infinity are `FLOAT`s only.
            is_number_type(data_type)
                && (is_number_text(expr, is_float_type(data_type)) || is_written_number(expr))
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply,
            right,
        } => is_written_number(left) && is_written_number(right),
        _ => false,
    }
}

fn is_number_type(data_type: &DataType) -> bool {
    let name = data_type.to_string().to_ascii_uppercase();
    let name = name.split('(').next().unwrap_or_default();
    matches!(
        name,
        "NUMBER"
            | "NUMERIC"
            | "DECIMAL"
            | "INT"
            | "INTEGER"
            | "BIGINT"
            | "SMALLINT"
            | "TINYINT"
            | "BYTEINT"
            | "FLOAT"
            | "FLOAT4"
            | "FLOAT8"
            | "DOUBLE"
            | "DOUBLE PRECISION"
            | "REAL"
    )
}

/// Whether the written number `expr` is a `FLOAT`: a cast to one, or computed of one.
fn is_written_float(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e)
        | Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: e,
        } => is_written_float(e),
        Expr::Cast { data_type, .. } => is_float_type(data_type),
        Expr::BinaryOp { left, right, .. } => is_written_float(left) || is_written_float(right),
        _ => false,
    }
}

/// Whether the format is `TM9`, in any case: the one that a number has without a format.
fn is_default_format(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e) => is_default_format(e),
        Expr::Value(v) => matches!(&v.value,
            Value::SingleQuotedString(format) if format.eq_ignore_ascii_case("TM9")),
        _ => false,
    }
}

fn is_float_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Float(_)
            | DataType::Float4
            | DataType::Float8
            | DataType::Double(_)
            | DataType::DoublePrecision
            | DataType::Real
    )
}

/// Whether `expr` is a number's text; of `NaN` or infinity only where `float` takes them.
fn is_number_text(expr: &Expr, float: bool) -> bool {
    matches!(expr, Expr::Value(v) if matches!(&v.value,
        Value::SingleQuotedString(text)
            if text.trim().parse::<f64>().is_ok_and(|number| float || number.is_finite())))
}

fn is_written_text(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e) => is_written_text(e),
        Expr::Value(v) => matches!(v.value, Value::SingleQuotedString(_)),
        _ => false,
    }
}

/// The name that the message gives a conversion between numbers and texts by a format,
/// if `name` of these arguments is one that the list takes not (recorded 2027-01-01).
/// With arguments that don't fit, the call fails for those, as elsewhere.
fn by_format(name: &str, args: &[&Expr]) -> Option<&'static str> {
    let shown = match name {
        "TO_CHAR" | "TO_VARCHAR" => "TO_CHAR",
        "TO_NUMBER" | "TO_DECIMAL" | "TO_NUMERIC" => "TO_NUMBER",
        "TRY_TO_NUMBER" | "TRY_TO_DECIMAL" | "TRY_TO_NUMERIC" => "TRY_TO_NUMBER",
        "TO_DOUBLE" => "TO_DOUBLE",
        "TRY_TO_DOUBLE" => "TRY_TO_DOUBLE",
        _ => return None,
    };
    let [value, format, digits @ ..] = args else {
        return None;
    };
    let written = if shown == "TO_CHAR" {
        // With `TM9` only a `FLOAT` is refused, as without a format.
        is_written_number(value) && (!is_default_format(format) || is_written_float(value))
    } else {
        is_written_text(value)
    };
    // The precision and the scale of a number.
    let fits = match digits {
        [] => true,
        _ if !shown.ends_with("NUMBER") => false,
        [precision] => whole(precision).is_some_and(|p| (1..=38).contains(&p)),
        [precision, scale] => whole(precision)
            .zip(whole(scale))
            .is_some_and(|(p, s)| (1..=38).contains(&p) && s < p),
        _ => false,
    };
    (written && is_written_text(format) && fits).then_some(shown)
}

fn whole(expr: &Expr) -> Option<u32> {
    match expr {
        Expr::Value(v) => match &v.value {
            Value::Number(text, _) => text.parse().ok(),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `expr` is a `BOOLEAN` that is written, and not `NULL`: `TRUE` or `FALSE`, a
/// comparison of two constants, or a constant made one.
fn is_written_boolean(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e)
        | Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr: e,
        } => is_written_boolean(e),
        Expr::Value(v) => matches!(v.value, Value::Boolean(_)),
        Expr::BinaryOp {
            left,
            op:
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq,
            right,
        } => is_literal(left) && is_literal(right),
        // With `ESCAPE NULL` it is `NULL`.
        Expr::Like {
            expr: value,
            pattern,
            escape_char,
            ..
        } => {
            let null = escape_char.as_deref().is_some_and(is_written_null);
            !null && is_literal(value) && is_literal(pattern)
        }
        Expr::Cast {
            data_type: DataType::Boolean | DataType::Bool,
            expr,
            ..
        } => is_boolean_value(expr),
        Expr::Function(f) => {
            name_of(f).as_deref() == Some("TO_BOOLEAN")
                && matches!(arguments(f).as_slice(), [value] if is_boolean_value(value))
        }
        _ => false,
    }
}

/// Whether `expr` is a constant that a `BOOLEAN` can be made of.
fn is_boolean_value(expr: &Expr) -> bool {
    match expr {
        Expr::Value(v) => match &v.value {
            Value::Boolean(_) | Value::Number(..) => true,
            Value::SingleQuotedString(text) => [
                "true", "false", "t", "f", "yes", "no", "y", "n", "on", "off", "1", "0",
            ]
            .iter()
            .any(|word| text.trim().eq_ignore_ascii_case(word)),
            _ => false,
        },
        _ => false,
    }
}

/// Whether making a text of `expr` is refused (recorded 2027-01-01): it is a written
/// `FLOAT` or `BOOLEAN`.
fn is_float_or_boolean(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(e) => is_float_or_boolean(e),
        Expr::Function(f) if name_of(f).as_deref() == Some("TO_DOUBLE") => {
            matches!(arguments(f).as_slice(),
                [value] if is_number_text(value, true) || is_written_number(value))
        }
        _ => is_written_boolean(expr) || (is_written_number(expr) && is_written_float(expr)),
    }
}

fn is_string_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Varchar(_)
            | DataType::String(_)
            | DataType::Text
            | DataType::Char(_)
            | DataType::Character(_)
            | DataType::CharacterVarying(_)
            | DataType::Nvarchar(_)
    )
}

/// Whether a `TRY_CAST` is written in `expr`, which can be `NULL`.
fn has_try_cast(expr: &Expr) -> bool {
    let found = crate::walk::visit_expressions(expr, |e| match e {
        Expr::Cast {
            kind: CastKind::TryCast,
            ..
        } => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    });
    found.is_break()
}

/// Whether `expr` makes a text of a `FLOAT` or a `BOOLEAN`, other than with a format.
fn is_refused_text(expr: &Expr) -> bool {
    match expr {
        Expr::Cast {
            data_type, expr, ..
        } => is_string_type(data_type) && is_float_or_boolean(expr),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::StringConcat,
            right,
        } => {
            let null = |e: &Expr| may_be_null(e) || has_try_cast(e);
            !null(left) && !null(right) && (is_float_or_boolean(left) || is_float_or_boolean(right))
        }
        Expr::Function(f) => {
            let args = arguments(f);
            match name_of(f).as_deref() {
                Some("TO_CHAR" | "TO_VARCHAR") => {
                    matches!(args.as_slice(), [value] if is_float_or_boolean(value))
                }
                Some("CONCAT") => {
                    !args.iter().any(|a| may_be_null(a) || has_try_cast(a))
                        && args.iter().any(|a| is_float_or_boolean(a))
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// How the message shows `expr`, if the list takes it not.
fn refused(expr: &Expr, folded: bool) -> Option<String> {
    if !folded && is_refused_text(expr) {
        return Some(expr.to_string());
    }
    if let Expr::Function(f) = expr {
        let name = name_of(f)?;
        let args = arguments(f);
        let converted = by_format(&name, &args).filter(|_| !folded);
        let no = match name.as_str() {
            name if GENERATORS.contains(&name) => true,
            _ if folded => false,
            _ if converted.is_some() => true,
            "ROUND" | "TRUNC" | "TRUNCATE" => rounds(false, &args),
            name if !shape::fits(name, &args) => false,
            name if WITH_NULL_TOO.contains(&name) => true,
            name if UNLESS_NULL.contains(&name) => !args.iter().any(|a| may_be_null(a)),
            _ => false,
        };
        return no.then(|| {
            // Snowflake shows the name in capitals and the strings as written.
            let mut shown = f.clone();
            let name = converted.map_or(name, String::from);
            shown.name = ObjectName::from(vec![Ident::new(name)]);
            shown.to_string()
        });
    }
    if folded {
        return None;
    }
    if let Expr::BinaryOp {
        left,
        op: BinaryOperator::Minus,
        right,
    } = expr
        && is_day(left)
        && is_day(right)
    {
        return Some(expr.to_string());
    }
    if let Expr::Like {
        negated: false,
        expr: value,
        pattern,
        escape_char,
        ..
    } = expr
        && let Some(patterns) = crate::like_any::of_all(pattern)
    {
        // As Snowflake shows it: the escape between the value and the patterns.
        let escape = escape_char
            .as_deref()
            .map_or_else(|| "null".into(), ToString::to_string);
        return Some(format!("{value} LIKE_ALL {escape} LIKE_ALL {patterns}"));
    }
    let no = match expr {
        Expr::Ceil { expr: value, field } => match field {
            CeilFloorKind::Scale(scale) => scale.value != Value::Null && !may_be_null(value),
            CeilFloorKind::DateTimeField(_) => rounds(false, &[value]),
        },
        Expr::Floor {
            expr: value,
            field: CeilFloorKind::Scale(scale),
        } => scale.value != Value::Null && !may_be_null(value),
        Expr::Position { expr, r#in } => shape::is_text(expr) && shape::is_text(r#in),
        Expr::RLike { expr, pattern, .. } => shape::is_text(expr) && shape::is_text(pattern),
        Expr::ILike {
            expr: value,
            pattern,
            any: false,
            ..
        } => !may_be_null(value) && !may_be_null(pattern),
        _ => false,
    };
    no.then(|| expr.to_string())
}
