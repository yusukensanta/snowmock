//! `PARSE_URL(url[, permissive])`: the parts of a URL as an `OBJECT`, as
//! Snowflake takes them apart, which is by its marks and not by any standard
//! (recorded 2026-12-26, `recorded_calls/urls.txt`).
//!
//! The scheme is what stands before the first `:`, whatever it is. After `//`
//! comes the network location, up to a `/`, `?` or `#`, whose part after the
//! last `@` has the port after its first `:`. The fragment is taken off first,
//! then the query. A URL that doesn't parse fails, or with a permissive argument
//! other than 0 gives an object that says why.

use crate::typing::IsBytes as _;
use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array, AsArray, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::SfError;

use super::Kind;
use super::json::Json;

pub(super) const NAME: &str = "parse_url";

/// The function to register in every engine session.
pub(super) fn function() -> ScalarUDF {
    ScalarUDF::from(ParseUrl {
        signature: Signature::one_of(
            vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
            Volatility::Immutable,
        ),
    })
}

/// Why a URL has no parts: Snowflake's words, or that it isn't recorded.
#[derive(Debug, PartialEq)]
enum Refused {
    Broken(&'static str),
    Unknown,
}

fn text(value: Option<&str>) -> Json {
    value.map_or(Json::Null, |v| Json::String(v.to_string()))
}

/// The object of the query's parameters; the last one of a name counts.
fn parameters(query: &str) -> Json {
    // Sorted by name, as the keys of an object are.
    let mut object = BTreeMap::new();
    for piece in query.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = piece
            .split_once('=')
            .map_or((piece, Json::Null), |(n, v)| (n, text(Some(v))));
        object.insert(name.to_string(), value);
    }
    Json::Object(object.into_iter().collect())
}

/// The host and port of a network location.
fn location(location: &str) -> std::result::Result<(&str, Option<&str>), Refused> {
    let from = location.rfind('@').map_or(0, |at| at + 1);
    let Some(colon) = location[from..].find(':') else {
        return Ok((location, None));
    };
    let (host, port) = (&location[..from + colon], &location[from + colon + 1..]);
    if port.is_empty() {
        return Err(Refused::Broken("port not specified"));
    }
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Refused::Broken("port must be a number"));
    }
    if host.is_empty() {
        return Err(Refused::Broken("port specified without a host"));
    }
    // A user with no host before the port isn't recorded.
    if colon == 0 {
        return Err(Refused::Unknown);
    }
    Ok((host, Some(port)))
}

/// The parts of `url`, in the order of their names.
fn parts(url: &str) -> std::result::Result<Json, Refused> {
    let mut parts = [None; 4];
    let mut query = None;
    if !url.is_empty() {
        let Some((scheme, rest)) = url.split_once(':') else {
            return Err(Refused::Broken("scheme not specified"));
        };
        if rest.is_empty() {
            return Err(Refused::Broken("only scheme is specified"));
        }
        let (rest, fragment) = rest
            .split_once('#')
            .map_or((rest, None), |(r, f)| (r, Some(f)));
        let (rest, asked) = rest
            .split_once('?')
            .map_or((rest, None), |(r, q)| (r, Some(q)));
        query = asked;
        let (mut host, mut port, mut path) = (None, None, Some(rest).filter(|p| !p.is_empty()));
        if let Some(rest) = rest.strip_prefix("//") {
            let (at, below) = rest
                .split_once('/')
                .map_or((rest, None), |(a, p)| (a, Some(p)));
            path = below;
            if at.is_empty() {
                if below.is_none() && query.is_some() {
                    return Err(Refused::Broken("network location not specified"));
                }
                if below.is_none() && fragment.is_some() {
                    return Err(Refused::Unknown);
                }
            } else {
                let (name, number) = location(at)?;
                (host, port) = (Some(name), number);
            }
        }
        parts = [fragment, host, path, port];
        return Ok(object(parts, query, Some(scheme)));
    }
    Ok(object(parts, query, None))
}

fn object(
    [fragment, host, path, port]: [Option<&str>; 4],
    query: Option<&str>,
    scheme: Option<&str>,
) -> Json {
    let fields = [
        ("fragment", text(fragment)),
        ("host", text(host)),
        ("parameters", query.map_or(Json::Null, parameters)),
        ("path", text(path)),
        ("port", text(port)),
        ("query", text(query)),
        ("scheme", text(scheme)),
    ];
    Json::Object(fields.map(|(k, v)| (k.to_string(), v)).into())
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ParseUrl {
    signature: Signature,
}

fn sf(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

fn compilation(code: &str, message: &str) -> DataFusionError {
    let message = format!("SQL compilation error:\n{message}");
    sf(SfError::new(code, "22023", message))
}

/// Whether the constant second argument asks for an object in place of an error;
/// `None` for NULL.
fn permissive(value: &ScalarValue) -> Result<Option<bool>> {
    if value.is_null() {
        return Ok(None);
    }
    let number = match value.try_as_str().flatten() {
        Some(text) => text.trim().parse::<f64>().ok(),
        None => match value.cast_to(&DataType::Float64) {
            Ok(ScalarValue::Float64(number)) => number,
            _ => None,
        },
    };
    let unknown = || sf(SfError::not_supported("this second argument of PARSE_URL"));
    Ok(Some(number.ok_or_else(unknown)? != 0.0))
}

impl ScalarUDFImpl for ParseUrl {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(Kind::Object.data_type())
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let got = args.arg_fields.len();
        if !(1..=2).contains(&got) {
            let name = "PARSE_URL";
            return Err(sf(crate::args::arity(name, got.clamp(1, 2), got)));
        }
        let url = args.arg_fields[0].data_type();
        let flag = args.arg_fields.get(1).map(|f| f.data_type());
        let semi = matches!(Kind::of(url), Some(Kind::Object | Kind::Array));
        if semi || url.is_bytes() || flag == Some(&DataType::Boolean) {
            return Err(sf(crate::variant::invalid_types("PARSE_URL", &args)));
        }
        if got == 2 && args.scalar_arguments[1].is_none() {
            let found = args.arg_fields[1].name().to_uppercase();
            let message =
                format!("argument 2 to function PARSE_URL needs to be constant, found '{found}'");
            return Err(compilation("001015", &message));
        }
        let ty = Kind::Object.data_type();
        Ok(Arc::new(Field::new(NAME, ty, true)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let Some(url) = call.args.first() else {
            return internal_err!("PARSE_URL takes a URL");
        };
        let flag = match call.args.get(1) {
            Some(ColumnarValue::Scalar(value)) => permissive(value)?,
            Some(ColumnarValue::Array(_)) => return internal_err!("PARSE_URL takes a constant"),
            None => Some(false),
        };
        let url = url.to_array(call.number_rows)?;
        let url = arrow::compute::cast(&url, &DataType::Utf8)?;
        let mut stored = Vec::with_capacity(url.len());
        for url in url.as_string::<i32>() {
            let (Some(url), Some(permissive)) = (url, flag) else {
                stored.push(None);
                continue;
            };
            let value = match parts(url) {
                Ok(value) => value,
                Err(Refused::Broken(reason)) if permissive => {
                    Json::Object(vec![("error".to_string(), text(Some(reason)))])
                }
                Err(Refused::Broken(reason)) => {
                    let message = format!("Error parsing URL: {reason}");
                    return Err(sf(SfError::new("100139", "22000", message)));
                }
                Err(Refused::Unknown) => {
                    let what = format!("PARSE_URL of '{url}'");
                    return Err(sf(SfError::not_supported(what)));
                }
            };
            stored.push(Some(value.stored()));
        }
        let column = Kind::Object.column(StringArray::from(stored));
        Ok(ColumnarValue::Array(column))
    }
}
