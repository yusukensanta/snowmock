//! Expressions of a block that need no engine: a loop would plan `i < 10` and `i + 1`
//! in each round. Whatever isn't here goes to the engine, which has Snowflake's rules.
//! A test runs both ways and compares.

use std::cmp::Ordering;

use snowmock_core::{SfType, Value};
use snowmock_sql::script::{Operator, Simple};

use super::{TEXT, whole};

/// The largest whole number that a `NUMBER` has.
const LARGEST: i128 = 10_i128.pow(38) - 1;

/// The longest text, in bytes: one of more bytes can have fewer characters.
pub(super) const LONGEST: usize = 134_217_728;

/// What an operand holds.
enum Held<T> {
    Null,
    Is(T),
}

impl<T> Held<T> {
    fn get(self) -> Option<T> {
        match self {
            Self::Null => None,
            Self::Is(value) => Some(value),
        }
    }
}

/// The value and type of `simple`, with the variables from `name`; `None` if the
/// engine has to compute it.
pub(super) fn value(
    simple: &Simple,
    name: &dyn Fn(usize) -> Option<(Value, SfType)>,
) -> Option<(Value, SfType)> {
    let boolean = |yes: Option<bool>| {
        let value = yes.map_or(Value::Null, Value::Boolean);
        Some((value, SfType::Boolean))
    };
    match simple {
        Simple::Name(at) => name(*at),
        Simple::Number(number) => {
            let value = whole(*number);
            let ty = value.literal_type()?;
            Some((value, ty))
        }
        Simple::Text(text) => Some((Value::text(text.as_str()), TEXT)),
        Simple::Boolean(yes) => boolean(Some(*yes)),
        Simple::Not(inner) => boolean(truth(value(inner, name)?)?.get().map(|yes| !yes)),
        Simple::IsNull(inner, negated) => {
            let (value, _) = value(inner, name)?;
            boolean(Some((value == Value::Null) != *negated))
        }
        Simple::Two(left, op, right) => {
            let (left, right) = (value(left, name)?, value(right, name)?);
            match op {
                Operator::And | Operator::Or => {
                    let decides = *op == Operator::Or;
                    let (left, right) = (truth(left)?.get(), truth(right)?.get());
                    boolean(match (left, right) {
                        (Some(yes), _) | (_, Some(yes)) if yes == decides => Some(decides),
                        (Some(_), Some(_)) => Some(!decides),
                        _ => None,
                    })
                }
                Operator::Plus | Operator::Minus | Operator::Times => computed(left, *op, right),
                // The engine doesn't take two numbers.
                Operator::Concat
                    if !matches!(left.1, SfType::Varchar { .. })
                        && !matches!(right.1, SfType::Varchar { .. }) =>
                {
                    None
                }
                Operator::Concat => match (text(left)?.get(), text(right)?.get()) {
                    // The engine has the error for a text that is too long.
                    (Some(left), Some(right)) => (left.len() + right.len() <= LONGEST)
                        .then(|| (Value::Text(left + &right), TEXT)),
                    _ => Some((Value::Null, TEXT)),
                },
                _ => boolean(compared(left, right)?.get().map(|order| match op {
                    Operator::Eq => order == Ordering::Equal,
                    Operator::NotEq => order != Ordering::Equal,
                    Operator::Less => order == Ordering::Less,
                    Operator::LessEq => order != Ordering::Greater,
                    Operator::Greater => order == Ordering::Greater,
                    _ => order != Ordering::Less,
                })),
            }
        }
    }
}

/// The text that `value` adds to a text it is concatenated to; `None` for a NULL and
/// for what the engine has to compute.
pub(super) fn appendable(value: (Value, SfType)) -> Option<String> {
    text(value)?.get()
}

/// A boolean, which can be NULL; `None` for anything else.
fn truth((value, ty): (Value, SfType)) -> Option<Held<bool>> {
    match (value, ty) {
        (Value::Boolean(yes), _) => Some(Held::Is(yes)),
        (Value::Null, SfType::Boolean) => Some(Held::Null),
        _ => None,
    }
}

/// A text, or a whole number as one.
fn text((value, ty): (Value, SfType)) -> Option<Held<String>> {
    match (value, ty) {
        (Value::Text(text), SfType::Varchar { .. }) => Some(Held::Is(text)),
        (Value::Number { unscaled, .. }, SfType::Number { scale: 0, .. }) => {
            Some(Held::Is(unscaled.to_string()))
        }
        (Value::Null, SfType::Varchar { .. } | SfType::Number { scale: 0, .. }) => Some(Held::Null),
        _ => None,
    }
}

/// A whole number with the number of digits that its type has.
fn number((value, ty): (Value, SfType)) -> Option<(Option<i128>, u8)> {
    let SfType::Number {
        precision,
        scale: 0,
    } = ty
    else {
        return None;
    };
    match value {
        Value::Number { unscaled, scale: 0 } => Some((Some(unscaled), precision)),
        Value::Null => Some((None, precision)),
        _ => None,
    }
}

fn compared(left: (Value, SfType), right: (Value, SfType)) -> Option<Held<Ordering>> {
    if let (SfType::Varchar { .. }, SfType::Varchar { .. }) = (left.1, right.1) {
        return match (left.0, right.0) {
            (Value::Text(left), Value::Text(right)) => Some(Held::Is(left.cmp(&right))),
            (Value::Null, _) | (_, Value::Null) => Some(Held::Null),
            _ => None,
        };
    }
    let ((left, _), (right, _)) = (number(left)?, number(right)?);
    Some(match left.zip(right) {
        Some((left, right)) => Held::Is(left.cmp(&right)),
        None => Held::Null,
    })
}

fn computed(
    left: (Value, SfType),
    op: Operator,
    right: (Value, SfType),
) -> Option<(Value, SfType)> {
    let ((left, a), (right, b)) = (number(left)?, number(right)?);
    let precision = if op == Operator::Times {
        a.checked_add(b)?
    } else {
        a.max(b) + 1
    };
    let ty = SfType::Number {
        precision: precision.min(38),
        scale: 0,
    };
    let Some((left, right)) = left.zip(right) else {
        return Some((Value::Null, ty));
    };
    let value = match op {
        Operator::Plus => left.checked_add(right)?,
        Operator::Minus => left.checked_sub(right)?,
        _ => left.checked_mul(right)?,
    };
    // Out of range is an error, which the engine words.
    (value.abs() <= LARGEST).then(|| (whole(value), ty))
}
