//! What a `VALUES` list takes no call of: `002014`.
//!
//! Snowflake folds the constants of a cell first and then looks at what is left, so
//! `LENGTH('a')` is refused and `LENGTH(NULL)`, `ROUND(5)` and `IFF(FALSE, LENGTH('a'), 1)`
//! run. Only what was recorded is refused (2026-12-31, #1585): where it isn't clear what
//! Snowflake folds, the statement runs.

use std::collections::HashSet;
use std::ops::ControlFlow;

use snowmock_core::SfError;
use sqlparser::ast::{
    BinaryOperator, CeilFloorKind, DataType, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArguments, Ident, InTarget, ObjectName, ObjectNamePart, UnaryOperator, Value, Visitor,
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
    values.visit(&mut Refuse::default())
}

#[derive(Default)]
struct Refuse {
    /// Expressions that Snowflake may fold away: only a generator is refused in them.
    folded: HashSet<*const Expr>,
    /// How many of those the walk is in.
    inside: usize,
}

impl Visitor for Refuse {
    type Break = SfError;

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<SfError> {
        if self.folded.contains(&std::ptr::from_ref(expr)) {
            self.inside += 1;
        }
        if let Some(shown) = refused(expr, self.inside > 0) {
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

/// How the message shows `expr`, if the list takes it not.
fn refused(expr: &Expr, folded: bool) -> Option<String> {
    if let Expr::Function(f) = expr {
        let name = name_of(f)?;
        let args = arguments(f);
        let no = match name.as_str() {
            name if GENERATORS.contains(&name) => true,
            _ if folded => false,
            "ROUND" | "TRUNC" | "TRUNCATE" => rounds(false, &args),
            name if !shape::fits(name, &args) => false,
            name if WITH_NULL_TOO.contains(&name) => true,
            name if UNLESS_NULL.contains(&name) => !args.iter().any(|a| may_be_null(a)),
            _ => false,
        };
        return no.then(|| {
            // Snowflake shows the name in capitals and the strings as written.
            let mut shown = f.clone();
            shown.name = ObjectName::from(vec![Ident::new(name)]);
            shown.to_string()
        });
    }
    if folded {
        return None;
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
