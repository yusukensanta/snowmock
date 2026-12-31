//! Whether a call has the number and the kinds of arguments that its function takes.
//! Snowflake checks those before it looks at the `VALUES` list, so a call without them
//! fails as it does elsewhere (`000938`, `000939`, `001044`), not with `002014`.
//!
//! Only what is written is looked at, and only to refuse less: a call that isn't known to
//! fit is left to the checks that come later.

use sqlparser::ast::{DataType, Expr, UnaryOperator, Value};

/// What a written argument is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Number,
    /// Text that reads as a number.
    NumberText,
    Text,
    Boolean,
    Binary,
    /// A date, a time or a timestamp.
    Date,
    SemiStructured,
    /// A column, a call, a `NULL`: not known here.
    Unknown,
}

fn kind(expr: &Expr) -> Kind {
    match expr {
        Expr::Nested(e)
        | Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: e,
        } => kind(e),
        Expr::Value(v) => match &v.value {
            Value::Number(..) => Kind::Number,
            Value::SingleQuotedString(text) if text.trim().parse::<f64>().is_ok() => {
                Kind::NumberText
            }
            Value::SingleQuotedString(_) => Kind::Text,
            Value::Boolean(_) => Kind::Boolean,
            Value::HexStringLiteral(_) => Kind::Binary,
            _ => Kind::Unknown,
        },
        Expr::Cast { data_type, .. } => match data_type {
            DataType::Date
            | DataType::Time(..)
            | DataType::Timestamp(..)
            | DataType::Datetime(_) => Kind::Date,
            DataType::Binary(_) => Kind::Binary,
            DataType::Boolean => Kind::Boolean,
            other => match other.to_string().to_ascii_uppercase().as_str() {
                "VARIANT" | "ARRAY" | "OBJECT" => Kind::SemiStructured,
                name if name.starts_with("TIMESTAMP") => Kind::Date,
                _ => Kind::Unknown,
            },
        },
        Expr::Array(_) | Expr::Dictionary(_) => Kind::SemiStructured,
        Expr::Function(f) => match f.name.to_string().to_ascii_uppercase().as_str() {
            "CURRENT_DATE" | "CURRENT_TIMESTAMP" => Kind::Date,
            "ARRAY_CONSTRUCT" | "OBJECT_CONSTRUCT" => Kind::SemiStructured,
            _ => Kind::Unknown,
        },
        _ => Kind::Unknown,
    }
}

/// Whether `value` passes for a number while the statement is compiled: a text does, and is
/// read later.
pub(super) fn is_number(value: &Expr) -> bool {
    matches!(
        kind(value),
        Kind::Number | Kind::NumberText | Kind::Text | Kind::Unknown
    )
}

/// Whether text can be read of `value`.
pub(super) fn is_text(value: &Expr) -> bool {
    kind(value) != Kind::SemiStructured
}

/// Whether `value` is a part of a date in quotes.
fn is_date_part(value: &Expr) -> bool {
    matches!(value, Expr::Value(v) if matches!(&v.value, Value::SingleQuotedString(part)
        if ["YEAR", "QUARTER", "MONTH", "WEEK", "DAY", "HOUR", "MINUTE", "SECOND",
            "MILLISECOND", "MICROSECOND", "NANOSECOND"]
            .iter()
            .any(|known| part.eq_ignore_ascii_case(known))))
}

/// Whether `value` is written as a date.
fn is_date(value: &Expr) -> bool {
    match value {
        Expr::Function(f) => f.name.to_string().eq_ignore_ascii_case("current_date"),
        Expr::Cast { data_type, .. } => *data_type == DataType::Date,
        _ => false,
    }
}

/// The fewest and the most arguments. Where a function takes more in another form, the
/// form that isn't counted runs.
fn count(name: &str) -> (usize, usize) {
    match name {
        "ATAN2"
        | "BOOLAND"
        | "BOOLOR"
        | "BOOLXOR"
        | "BITSHIFTLEFT"
        | "BITSHIFTRIGHT"
        | "BIT_SHIFTLEFT"
        | "BIT_SHIFTRIGHT"
        | "COMPRESS"
        | "JAROWINKLER_SIMILARITY"
        | "LOG"
        | "MONTHS_BETWEEN"
        | "NEXT_DAY"
        | "POW"
        | "POWER"
        | "PREVIOUS_DAY"
        | "REPEAT" => (2, 2),
        "BITAND" | "BITXOR" | "BIT_AND" | "BIT_XOR" | "CHARINDEX" | "EDITDISTANCE" | "LPAD"
        | "POSITION" | "REGEXP_LIKE" | "REPLACE" | "RLIKE" | "RPAD" => (2, 3),
        "REGEXP_COUNT" => (2, 4),
        "REGEXP_REPLACE" | "REGEXP_SUBSTR" => (2, 6),
        "REGEXP_INSTR" => (2, 7),
        "DATEDIFF" | "TIMEDIFF" | "TIMESTAMPDIFF" | "TRANSLATE" | "DATEFROMPARTS"
        | "DATE_FROM_PARTS" => (3, 3),
        "TIMEFROMPARTS" | "TIME_FROM_PARTS" => (3, 4),
        "HAVERSINE" | "WIDTH_BUCKET" => (4, 4),
        "SHA2"
        | "SHA2_BINARY"
        | "SHA2_HEX"
        | "HEX_ENCODE"
        | "BASE64_DECODE_BINARY"
        | "BASE64_DECODE_STRING"
        | "TRY_BASE64_DECODE_BINARY"
        | "TRY_BASE64_DECODE_STRING" => (1, 2),
        "BASE64_ENCODE" => (1, 3),
        "HASH" => (1, usize::MAX),
        "TIMESTAMPTZFROMPARTS" | "TIMESTAMP_TZ_FROM_PARTS" => (6, 8),
        "TIMESTAMPLTZFROMPARTS" | "TIMESTAMP_LTZ_FROM_PARTS" => (6, 7),
        // Also of a date and a time.
        name if name.starts_with("TIMESTAMP") => (2, 7),
        _ => (1, 1),
    }
}

/// Whether the function `name` takes these arguments, as far as they are written.
pub(super) fn fits(name: &str, args: &[&Expr]) -> bool {
    let (least, most) = count(name);
    if !(least..=most).contains(&args.len()) {
        return false;
    }
    let all = |of: fn(Kind) -> bool| args.iter().all(|a| of(kind(a)));
    let number = |k| {
        matches!(
            k,
            Kind::Number | Kind::NumberText | Kind::Text | Kind::Unknown
        )
    };
    let date = |k| {
        matches!(
            k,
            Kind::Date | Kind::Text | Kind::NumberText | Kind::Unknown
        )
    };
    let text = |k| matches!(k, Kind::Text | Kind::NumberText | Kind::Unknown);
    // The number of digits, the alphabet or the like after the first argument.
    let then_number = || args.iter().skip(1).all(|a| number(kind(a)));
    let not_binary = |k| !matches!(k, Kind::Binary | Kind::SemiStructured);
    match name {
        "DAYNAME" | "MONTHNAME" => all(date),
        // A text is `002016` for these (recorded 2026-12-31).
        "QUARTER" | "MONTHS_BETWEEN" => all(|k| matches!(k, Kind::Date | Kind::Unknown)),
        "NEXT_DAY" | "PREVIOUS_DAY" => args.first().is_some_and(|a| date(kind(a))),
        "DATEDIFF" | "TIMEDIFF" | "TIMESTAMPDIFF" => {
            matches!(args, [part, rest @ ..]
                if (matches!(part, Expr::Identifier(_)) || is_date_part(part))
                    && rest.iter().all(|a| !matches!(kind(a), Kind::Number | Kind::Boolean)))
        }
        "TRY_TO_BOOLEAN" => all(text),
        "COMPRESS" => {
            matches!(args, [value, method]
                if matches!(kind(value), Kind::Text | Kind::Binary | Kind::Unknown)
                    && text(kind(method)))
        }
        "SHA2" | "SHA2_BINARY" | "SHA2_HEX" => all(|k| k != Kind::SemiStructured) && then_number(),
        "BASE64_ENCODE" => {
            // Then the length of a line and the alphabet.
            all(|k| k != Kind::SemiStructured) && args.get(1).is_none_or(|a| number(kind(a)))
        }
        "BASE64_DECODE_BINARY"
        | "BASE64_DECODE_STRING"
        | "TRY_BASE64_DECODE_BINARY"
        | "TRY_BASE64_DECODE_STRING" => all(not_binary) && then_number(),
        "HEX_DECODE_BINARY"
        | "HEX_DECODE_STRING"
        | "TRY_HEX_DECODE_BINARY"
        | "TRY_HEX_DECODE_STRING"
        | "SOUNDEX"
        | "UNICODE" => all(not_binary),
        "BITAND" | "BITXOR" | "BIT_AND" | "BIT_XOR" | "BITNOT" | "BIT_NOT" | "BITSHIFTLEFT"
        | "BITSHIFTRIGHT" | "BIT_SHIFTLEFT" | "BIT_SHIFTRIGHT" => {
            // Numbers, or binary values, then with the side to pad the shorter one on.
            let values = || args.iter().take(2).map(|a| kind(a));
            (args.len() < 3 && values().all(number))
                || values().all(|k| matches!(k, Kind::Binary | Kind::Unknown))
        }
        "ACOS" | "ACOSH" | "ASIN" | "ASINH" | "ATAN" | "ATAN2" | "ATANH" | "BOOLAND"
        | "BOOLNOT" | "BOOLOR" | "BOOLXOR" | "CBRT" | "CHAR" | "CHR" | "COS" | "COSH" | "COT"
        | "EXP" | "FACTORIAL" | "HAVERSINE" | "LN" | "LOG" | "POW" | "POWER" | "SIGN" | "SIN"
        | "SINH" | "SPACE" | "SQRT" | "SQUARE" | "TAN" | "TANH" | "WIDTH_BUCKET" => all(number),
        // A date and a time of the clock are `001044` (recorded 2026-12-31).
        name if name.starts_with("TIMESTAMP") => match args {
            [day, time] => date(kind(day)) && !is_date(time) && kind(time) != Kind::Number,
            _ => args.len() >= 6 && all(number),
        },
        _ => all(|k| k != Kind::SemiStructured),
    }
}
