//! `UNICODE`, `RTRIMMED_LENGTH`, `JAROWINKLER_SIMILARITY` and `HAVERSINE`, as
//! recorded on Snowflake 2026-12-26 (`recorded_calls/measures.txt`).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, Decimal128Array, Float64Array};
use arrow::datatypes::{DataType, Field, FieldRef, Float64Type};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::args::{self, Texts};

/// The Earth's radius that `HAVERSINE` takes, in kilometres.
const RADIUS: f64 = 6371.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Unicode,
    Trimmed,
    Similarity,
    Haversine,
}

impl Kind {
    fn arguments(self) -> usize {
        match self {
            Self::Unicode | Self::Trimmed => 1,
            Self::Similarity => 2,
            Self::Haversine => 4,
        }
    }

    /// The type that an argument of type `ty` is read as, if it is taken.
    fn reads(self, ty: &DataType) -> Option<DataType> {
        if self != Self::Haversine {
            return args::text_type(ty);
        }
        let number = ty.is_integer()
            || ty.is_floating()
            || ty.is_string()
            || matches!(ty, DataType::Decimal128(..) | DataType::Null);
        number.then_some(DataType::Float64)
    }

    fn result(self) -> DataType {
        match self {
            Self::Unicode | Self::Trimmed => DataType::Decimal128(18, 0),
            Self::Similarity => DataType::Decimal128(4, 0),
            Self::Haversine => DataType::Float64,
        }
    }
}

/// The functions to register in every engine session.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    [
        ("unicode", Kind::Unicode),
        ("rtrimmed_length", Kind::Trimmed),
        ("jarowinkler_similarity", Kind::Similarity),
        ("haversine", Kind::Haversine),
    ]
    .into_iter()
    .map(|(name, kind)| {
        ScalarUDF::from(Measure {
            name,
            kind,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Measure {
    name: &'static str,
    kind: Kind,
    signature: Signature,
}

fn failed(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

/// The Jaro-Winkler similarity of `a` and `b` in percent, letters in any case,
/// cut to a whole number.
fn similarity(a: &str, b: &str) -> i128 {
    // One character for one, so that a length stays what it was.
    let lower = |s: &str| {
        s.chars()
            .map(|c| c.to_lowercase().next().unwrap_or(c))
            .collect::<Vec<_>>()
    };
    let (a, b) = (lower(a), lower(b));
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    // How far apart two characters can be and still match.
    let window = (a.len().max(b.len()) / 2).saturating_sub(1);
    // Where each character of `b` stands, first place first. A place that is too
    // far back for one character of `a` is so for all that follow, so each is
    // looked at once.
    let mut places: HashMap<char, VecDeque<usize>> = HashMap::new();
    for (j, c) in b.iter().enumerate() {
        places.entry(*c).or_default().push_back(j);
    }
    let mut taken = vec![false; b.len()];
    let mut of_a = Vec::new();
    for (i, c) in a.iter().enumerate() {
        let Some(places) = places.get_mut(c) else {
            continue;
        };
        while places.front().is_some_and(|&j| j + window < i) {
            places.pop_front();
        }
        if let Some(j) = places.pop_front_if(|j| *j <= i + window) {
            taken[j] = true;
            of_a.push(*c);
        }
    }
    if of_a.is_empty() {
        return 0;
    }
    let of_b = b.iter().zip(&taken).filter_map(|(c, t)| t.then_some(c));
    let out_of_order = of_a.iter().zip(of_b).filter(|(x, y)| x != y).count();
    #[allow(clippy::cast_precision_loss)]
    let count = |n: usize| n as f64;
    let matched = count(of_a.len());
    let jaro = (matched / count(a.len())
        + matched / count(b.len())
        + (matched - count(out_of_order / 2)) / matched)
        / 3.0;
    let prefix = a.iter().zip(&b).take(4).take_while(|(x, y)| x == y).count();
    // A common beginning counts only for texts that are alike.
    let score = if jaro > 0.7 {
        jaro + count(prefix) * 0.1 * (1.0 - jaro)
    } else {
        jaro
    };
    // A whole number of percent stays one, though its float is a little less.
    #[allow(clippy::cast_possible_truncation)]
    let percent = (score * 100.0 + 1e-9).floor() as i128;
    percent
}

/// The kilometres between two places given as latitude and longitude in degrees.
fn haversine([lat1, lon1, lat2, lon2]: [f64; 4]) -> f64 {
    let half = |from: f64, to: f64| ((to - from).to_radians() / 2.0).sin().powi(2);
    let along = lat1.to_radians().cos() * lat2.to_radians().cos() * half(lon1, lon2);
    2.0 * RADIUS * (half(lat1, lat2) + along).sqrt().asin()
}

impl Measure {
    fn numbers(&self, values: Vec<Option<i128>>) -> ArrayRef {
        let values: Decimal128Array = values.into();
        Arc::new(values.with_data_type(self.kind.result()))
    }
}

impl ScalarUDFImpl for Measure {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        // Arguments that aren't all taken are refused with the result's type,
        // which names them as they are.
        let read: Option<Vec<_>> = types.iter().map(|t| self.kind.reads(t)).collect();
        Ok(read.unwrap_or_else(|| types.to_vec()))
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(self.kind.result())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let name = self.name.to_ascii_uppercase();
        let (expected, got) = (self.kind.arguments(), args.arg_fields.len());
        if expected != got {
            return Err(failed(args::arity(&name, expected, got)));
        }
        // Their text isn't Snowflake's ([`args::text_type`]).
        let zoned = |f: &FieldRef| {
            matches!(f.data_type(), DataType::Timestamp(_, Some(_)))
                || crate::timestamp_tz::is_timestamp_tz(f.data_type())
        };
        if self.kind != Kind::Haversine && args.arg_fields.iter().any(zoned) {
            let what = format!("a TIMESTAMP_LTZ or TIMESTAMP_TZ as text in {name}");
            return Err(failed(SfError::not_supported(what)));
        }
        let taken = |f: &FieldRef| self.kind.reads(f.data_type()).is_some();
        if !args.arg_fields.iter().all(taken) {
            // Snowflake names the function that it is made of.
            let name = if self.kind == Kind::Trimmed {
                "RTRIM"
            } else {
                &name
            };
            return Err(failed(crate::variant::invalid_types(name, &args)));
        }
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(
            self.name,
            self.kind.result(),
            nullable,
        )))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| {
            if self.kind == Kind::Haversine {
                let columns = call
                    .args
                    .iter()
                    .map(|a| {
                        Ok(arrow::compute::cast(
                            &a.to_array(rows)?,
                            &DataType::Float64,
                        )?)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let distances = (0..rows).map(|row| {
                    let mut place = [0.0; 4];
                    for (value, column) in place.iter_mut().zip(&columns) {
                        let column = column.as_primitive::<Float64Type>();
                        *value = arrow::array::Array::is_valid(column, row)
                            .then(|| column.value(row))?;
                    }
                    Some(haversine(place))
                });
                return Ok(Arc::new(distances.collect::<Float64Array>()) as ArrayRef);
            }
            let texts = call.args.iter().map(Texts::new);
            let texts = texts.collect::<Result<Vec<_>>>()?;
            let values = (0..rows).map(|row| {
                let text = texts[0].get(row)?;
                let value = match self.kind {
                    Kind::Unicode => text.chars().next().map_or(0, u32::from).into(),
                    Kind::Trimmed => {
                        i128::try_from(text.trim_end_matches(' ').chars().count()).ok()?
                    }
                    _ => similarity(text, texts[1].get(row)?),
                };
                Some(value)
            });
            Ok(self.numbers(values.collect()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{haversine, similarity};

    #[test]
    fn long_texts_are_compared_in_one_pass() {
        let a = "a".repeat(1_000_000);
        assert_eq!(similarity(&a, &a), 100);
        assert_eq!(similarity(&a, &"b".repeat(1_000_000)), 0);
    }

    /// Snowflake's values, to the last places that trigonometry agrees on.
    #[test]
    fn distances_are_as_recorded() {
        for (places, kilometres) in [
            ([0.0, 0.0, 0.0, 1.0], 111.194_926_644_558_73),
            ([40.7127, -74.0059, 34.05, -118.25], 3_936.385_096_389_293_7),
            ([0.0, 0.0, 0.0, 180.0], 20_015.086_796_020_572),
            ([91.0, 0.0, -91.0, 400.0], 19_806.109_933_180_94),
            ([0.001, 0.0, 0.0, 0.001], 0.157_253_373_323_824_58),
            ([45.5, -122.6, 47.6, -122.3], 234.633_039_033_342_6),
        ] {
            let got: f64 = haversine(places);
            assert!(
                (got - kilometres).abs() <= kilometres * 1e-13,
                "{places:?}: {got}"
            );
        }
    }
}
