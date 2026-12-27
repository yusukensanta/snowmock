//! `STARTSWITH`, `ENDSWITH`, `CONTAINS` and `EDITDISTANCE`.
//!
//! What Snowflake does (recorded 2026-12-26, #569):
//!
//! - The first three compare two texts or two binary values, byte by byte. One of
//!   each fails with `001044`.
//! - `EDITDISTANCE(a, b[, max])` is the Levenshtein distance in characters, as a
//!   `NUMBER(9,0)`. It gives `max` at most, and a negative one is 0.
//!
//! The engine has `contains` with other types, and lacks the other names.

use std::sync::Arc;

use arrow::array::{Array, AsArray, BooleanArray, Decimal128Array};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::args::{self, Integers, Texts, text_type};
use crate::typing::IsBytes as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Starts,
    Ends,
    Contains,
    Distance,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Starts => "startswith",
            Self::Ends => "endswith",
            Self::Contains => "contains",
            Self::Distance => "editdistance",
        }
    }

    /// The fewest and the most arguments.
    const fn arguments(self) -> (usize, usize) {
        match self {
            Self::Distance => (2, 3),
            _ => (2, 2),
        }
    }
}

/// The functions, to register beside and in place of the engine's.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    [Kind::Starts, Kind::Ends, Kind::Contains, Kind::Distance]
        .into_iter()
        .map(|kind| {
            ScalarUDF::from(Matching {
                kind,
                signature: Signature::user_defined(Volatility::Immutable),
            })
        })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Matching {
    kind: Kind,
    signature: Signature,
}

/// The types in which the first two arguments are read: both as text, or both as
/// bytes, where a NULL goes with the other one. `None` for any other pair.
fn pair(kind: Kind, a: &DataType, b: &DataType) -> Option<[DataType; 2]> {
    if a.is_bytes() || b.is_bytes() {
        let fits = |ty: &DataType| ty.is_bytes() || *ty == DataType::Null;
        let binary = kind != Kind::Distance && fits(a) && fits(b);
        return binary.then_some([DataType::Binary, DataType::Binary]);
    }
    Some([text_type(a)?, text_type(b)?])
}

/// The Levenshtein distance of `a` and `b`, or `most` if it is at least that.
fn distance(a: &str, b: &str, most: usize) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (long, short) = if a.len() < b.len() { (b, a) } else { (a, b) };
    if long.len() - short.len() >= most {
        return most;
    }
    // The distances of a part of `long` to each part of `short`.
    let mut row: Vec<usize> = (0..=short.len()).collect();
    for (i, x) in long.iter().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        let mut least = row[0];
        for (j, y) in short.iter().enumerate() {
            let replaced = before + usize::from(x != y);
            before = row[j + 1];
            row[j + 1] = replaced.min(before + 1).min(row[j] + 1);
            least = least.min(row[j + 1]);
        }
        // No later one can be less.
        if least >= most {
            return most;
        }
    }
    row[short.len()].min(most)
}

impl ScalarUDFImpl for Matching {
    fn name(&self) -> &'static str {
        self.kind.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        // Other arguments are refused with the result's type, which names them.
        let [a, b, rest @ ..] = types else {
            return Ok(types.to_vec());
        };
        let Some(pair) = pair(self.kind, a, b) else {
            return Ok(types.to_vec());
        };
        Ok(pair.into_iter().chain(rest.iter().cloned()).collect())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(match self.kind {
            Kind::Distance => DataType::Decimal128(9, 0),
            _ => DataType::Boolean,
        })
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let name = self.name().to_ascii_uppercase();
        let got = args.arg_fields.len();
        let (least, most) = self.kind.arguments();
        if !(least..=most).contains(&got) {
            let expected = if got < least { least } else { most };
            return Err(failed(args::arity(&name, expected, got)));
        }
        let ty = |at: usize| args.arg_fields[at].data_type();
        // Their text isn't Snowflake's ([`text_type`]).
        let zoned = |ty: &DataType| {
            matches!(ty, DataType::Timestamp(_, Some(_)))
                || crate::timestamp_tz::is_timestamp_tz(ty)
        };
        if zoned(ty(0)) || zoned(ty(1)) {
            let what = format!("a TIMESTAMP_LTZ or TIMESTAMP_TZ as text in {name}");
            return Err(failed(SfError::not_supported(what)));
        }
        let fits = pair(self.kind, ty(0), ty(1)).is_some()
            && (got < 3 || matches!(ty(2), DataType::Int64 | DataType::Null));
        if !fits {
            return Err(failed(crate::variant::invalid_types(&name, &args)));
        }
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        let result = self.return_type(&[])?;
        Ok(Arc::new(Field::new(self.name(), result, nullable)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let kind = self.kind;
        if call.args[0].data_type().is_bytes() {
            let arrays = [&call.args[0], &call.args[1]].map(|a| {
                let array = a.to_array(call.number_rows)?;
                Ok::<_, DataFusionError>(arrow::compute::cast(&array, &DataType::Binary)?)
            });
            let [a, b] = arrays;
            let (a, b) = (a?, b?);
            let (a, b) = (a.as_binary::<i32>(), b.as_binary::<i32>());
            let found: BooleanArray = (0..call.number_rows)
                .map(|row| {
                    if a.is_null(row) || b.is_null(row) {
                        return None;
                    }
                    let (a, b) = (a.value(row), b.value(row));
                    Some(match kind {
                        Kind::Starts => a.starts_with(b),
                        Kind::Ends => a.ends_with(b),
                        _ => b.is_empty() || a.windows(b.len()).any(|part| part == b),
                    })
                })
                .collect();
            return Ok(ColumnarValue::Array(Arc::new(found)));
        }
        let a = Texts::new(&call.args[0])?;
        let b = Texts::new(&call.args[1])?;
        let most = call.args.get(2).map(Integers::new).transpose()?;
        args::result(&call.args, call.number_rows, |rows| {
            let texts = |row| Some((a.get(row)?, b.get(row)?));
            if kind != Kind::Distance {
                let found = (0..rows).map(|row| {
                    let (a, b) = texts(row)?;
                    Some(match kind {
                        Kind::Starts => a.starts_with(b),
                        Kind::Ends => a.ends_with(b),
                        _ => a.contains(b),
                    })
                });
                return Ok(Arc::new(found.collect::<BooleanArray>()));
            }
            let distances = (0..rows).map(|row| {
                let (a, b) = texts(row)?;
                let most = match &most {
                    None => usize::MAX,
                    Some(most) => usize::try_from(most.get(row)?.max(0)).unwrap_or(usize::MAX),
                };
                i128::try_from(distance(a, b, most)).ok()
            });
            let distances: Decimal128Array = distances.collect();
            Ok(Arc::new(distances.with_precision_and_scale(9, 0)?))
        })
    }
}

fn failed(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

#[cfg(test)]
mod tests {
    use super::distance;

    #[test]
    fn a_distance_is_at_most_the_limit() {
        for (a, b, whole) in [
            ("kitten", "sitting", 3),
            ("", "abc", 3),
            ("é", "e", 1),
            ("abcdef", "uvwxyz", 6),
            ("abc", "abc", 0),
        ] {
            assert_eq!(distance(a, b, usize::MAX), whole, "{a} {b}");
            assert_eq!(distance(b, a, usize::MAX), whole, "{b} {a}");
            for most in 0..8 {
                assert_eq!(distance(a, b, most), whole.min(most), "{a} {b} {most}");
            }
        }
    }
}
