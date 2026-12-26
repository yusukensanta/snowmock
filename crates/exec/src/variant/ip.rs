//! `PARSE_IP(address, type[, permissive])`: the parts of an IPv4 or IPv6
//! address as an `OBJECT` (recorded on Snowflake 2026-12-26,
//! `crates/service/tests/parse_ip.rs`).
//!
//! The type is `INET`, or `CIDR`, which takes no address bits behind the
//! prefix. A text that doesn't parse fails with `100188`, or with a third
//! argument other than 0 gives an object that says why. Where a text has two
//! faults and it isn't recorded which one Snowflake names, it is refused.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{AsArray, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::SfError;

use super::Kind;
use super::json::{Json, Number};

pub(super) const NAME: &str = "parse_ip";

/// The function to register in every engine session.
pub(super) fn function() -> ScalarUDF {
    ScalarUDF::from(ParseIp {
        signature: Signature::one_of(
            vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
            Volatility::Immutable,
        ),
    })
}

/// Why a text is no address: Snowflake's words, or that it isn't recorded.
#[derive(Debug, PartialEq)]
enum Refused {
    Broken(String),
    Unknown,
}

fn broken(reason: &str) -> Refused {
    Refused::Broken(reason.to_string())
}

fn invalid(version: u8, reason: &str) -> Refused {
    Refused::Broken(format!("Invalid IPv{version} address. {reason}"))
}

const NOT_DECIMAL: &str = "invalid decimal string with non-digital input";

/// A run of digits, which may have leading zeros.
fn decimal(text: &str) -> std::result::Result<u32, Refused> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(broken(NOT_DECIMAL));
    }
    // Past 32 bits it is too large for any place an address has.
    Ok(text.parse().unwrap_or(u32::MAX))
}

fn ipv4(text: &str) -> std::result::Result<u128, Refused> {
    let fields: Vec<&str> = text.split('.').collect();
    if text.contains("..") {
        return Err(invalid(4, "Includes consecutive delimiters."));
    }
    // A point at either end isn't recorded.
    if text.starts_with('.') || text.ends_with('.') {
        return Err(Refused::Unknown);
    }
    let numbers = fields
        .iter()
        .map(|f| decimal(f))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let high = numbers.iter().any(|n| *n > 255);
    let count = match numbers.len() {
        4 => None,
        n if n < 4 => Some("IP address includes too few fields."),
        _ => Some("IP address includes too many fields."),
    };
    match (count, high) {
        (Some(_), true) => Err(Refused::Unknown),
        (Some(reason), false) => Err(invalid(4, reason)),
        (None, true) => Err(invalid(4, "One or more fields is higher than 255.")),
        (None, false) => Ok(numbers.iter().fold(0, |a, n| a << 8 | u128::from(*n))),
    }
}

/// The groups of one side of `::`, or of an address without one.
fn groups(text: &str) -> std::result::Result<Vec<u16>, Refused> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    text.split(':')
        .map(|group| {
            if group.is_empty() {
                // A `:` at one end.
                return Err(invalid(6, "IP address includes too few fields."));
            }
            if group.len() > 4 {
                let reason = "IPv6 address is invalid: more than 4 hex digits in an IPv6 part";
                return Err(broken(reason));
            }
            if !group.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(broken("invalid hex string"));
            }
            u16::from_str_radix(group, 16).map_err(|_| Refused::Unknown)
        })
        .collect()
}

fn ipv6(text: &str) -> std::result::Result<u128, Refused> {
    let ambiguous = || invalid(6, "Includes ambiguous shortened notation.");
    let all = if let Some((head, tail)) = text.split_once("::") {
        if tail.contains("::") || tail.starts_with(':') || head.ends_with(':') {
            return Err(ambiguous());
        }
        let (mut head, tail) = (groups(head)?, groups(tail)?);
        // `::` stands for two groups at least, unlike in the standard.
        if head.len() + tail.len() > 6 {
            return Err(invalid(6, "IP address includes too many fields."));
        }
        head.resize(8 - tail.len(), 0);
        head.extend(tail);
        head
    } else {
        let all = groups(text)?;
        match all.len() {
            8 => all,
            n if n < 8 => return Err(invalid(6, "IP address includes too few fields.")),
            _ => return Err(invalid(6, "IP address includes too many fields.")),
        }
    };
    Ok(all.iter().fold(0, |a, g| a << 16 | u128::from(*g)))
}

fn number(value: u128) -> Json {
    let unscaled = i128::try_from(value).unwrap_or(i128::MAX);
    Json::Number(Number::Fixed { unscaled, scale: 0 })
}

/// The object of `text`, read as `ip_type` (`inet` or `cidr`).
fn parts(text: &str, ip_type: &str) -> std::result::Result<Json, Refused> {
    let mut object = BTreeMap::from([
        ("ip_type", Json::String(ip_type.to_string())),
        ("netmask_prefix_length", Json::Null),
        ("snowflake$type", Json::String("ip_address".to_string())),
    ]);
    if text.is_empty() {
        // Recorded for `INET` only.
        if ip_type != "inet" {
            return Err(Refused::Unknown);
        }
        object.extend(["family", "host", "ip_fields"].map(|k| (k, Json::Null)));
        return Ok(sorted(object));
    }
    let (host, prefix) = text
        .split_once('/')
        .map_or((text, None), |(h, p)| (h, Some(p)));
    let version: u8 = if host.contains(':') { 6 } else { 4 };
    let bits: u32 = if version == 6 { 128 } else { 32 };
    if prefix.is_some_and(|p| p.contains('/')) {
        return Err(invalid(
            version,
            "Includes multiple network range prefixes.",
        ));
    }
    // A prefix without an address isn't recorded.
    if host.is_empty() {
        return Err(Refused::Unknown);
    }
    let address = if version == 6 {
        ipv6(host)
    } else {
        ipv4(host)
    };
    // A `/` with nothing behind it is no prefix.
    let prefix = prefix.filter(|p| !p.is_empty()).map(decimal).transpose();
    let prefix = prefix.and_then(|prefix| {
        if prefix.is_some_and(|p| p > bits) {
            return Err(invalid(version, "Network range prefix is too large."));
        }
        Ok(prefix)
    });
    // Which of two faults Snowflake names isn't recorded.
    let (address, prefix) = match (address, prefix) {
        (Ok(address), Ok(prefix)) => (address, prefix),
        (Err(_), Err(_)) => return Err(Refused::Unknown),
        (Err(e), _) | (_, Err(e)) => return Err(e),
    };
    // The bits behind the prefix.
    let range = prefix.map(|p| {
        let all = u128::MAX >> (128 - bits);
        let behind = all.checked_shr(p).unwrap_or(0);
        (address & !behind, address | behind, behind)
    });
    if ip_type == "cidr" && range.is_some_and(|(_, _, behind)| address & behind != 0) {
        return Err(invalid(version, "Address does not conform to cidr format."));
    }

    object.insert("family", number(u128::from(version)));
    object.insert("host", Json::String(host.to_string()));
    if let Some(prefix) = prefix {
        object.insert("netmask_prefix_length", number(u128::from(prefix)));
    }
    let fields = if version == 6 {
        [96, 64, 32, 0].map(|at| number(address >> at & u128::from(u32::MAX)))
    } else {
        [number(address), number(0), number(0), number(0)]
    };
    object.insert("ip_fields", Json::Array(fields.into()));
    if version == 6 {
        let hex = |v: u128| Json::String(format!("{v:032X}"));
        object.insert("hex_ipv6", hex(address));
        if let Some((start, end, _)) = range {
            object.insert("hex_ipv6_range_start", hex(start));
            object.insert("hex_ipv6_range_end", hex(end));
        }
    } else {
        object.insert("ipv4", number(address));
        if let Some((start, end, _)) = range {
            object.insert("ipv4_range_start", number(start));
            object.insert("ipv4_range_end", number(end));
        }
    }
    Ok(sorted(object))
}

/// An object with its keys in their order.
fn sorted(object: BTreeMap<&str, Json>) -> Json {
    Json::Object(
        object
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ParseIp {
    signature: Signature,
}

fn sf(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

/// Whether the third argument asks for an object in place of an error; `None`
/// for NULL.
fn permissive(value: &ScalarValue) -> Result<Option<bool>> {
    if value.is_null() {
        return Ok(None);
    }
    // 0, 1 and 2 are recorded.
    match value.cast_to(&DataType::Int64) {
        Ok(ScalarValue::Int64(Some(number))) if value.data_type().is_integer() && number >= 0 => {
            Ok(Some(number != 0))
        }
        _ => Err(sf(SfError::not_supported(
            "this third argument of PARSE_IP",
        ))),
    }
}

impl ScalarUDFImpl for ParseIp {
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
        if !(2..=3).contains(&got) {
            return Err(sf(crate::args::arity("PARSE_IP", got.clamp(2, 3), got)));
        }
        // What Snowflake does with other types isn't recorded.
        let text = |t: &DataType| t.is_string() || t.is_null() || t.is_integer();
        let types = args.arg_fields.iter().take(2).map(|f| f.data_type());
        if !types.into_iter().all(text) {
            return Err(sf(SfError::not_supported("PARSE_IP of this type")));
        }
        Ok(Arc::new(Field::new(NAME, Kind::Object.data_type(), true)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let rows = call.number_rows;
        let [address, ip_type, rest @ ..] = call.args.as_slice() else {
            return internal_err!("PARSE_IP takes an address and a type");
        };
        let text = |value: &ColumnarValue| -> Result<_> {
            let value = value.to_array(rows)?;
            Ok(arrow::compute::cast(&value, &DataType::Utf8)?)
        };
        let (address, ip_type) = (text(address)?, text(ip_type)?);
        let flags = rest.first().map(|f| f.to_array(rows)).transpose()?;
        let mut stored = Vec::with_capacity(rows);
        for (row, (address, ip_type)) in address
            .as_string::<i32>()
            .iter()
            .zip(ip_type.as_string::<i32>())
            .enumerate()
        {
            let flag = match &flags {
                Some(flags) => permissive(&ScalarValue::try_from_array(flags, row)?)?,
                None => Some(false),
            };
            let (Some(address), Some(ip_type), Some(permissive)) = (address, ip_type, flag) else {
                stored.push(None);
                continue;
            };
            let lower = ip_type.to_ascii_lowercase();
            if lower != "inet" && lower != "cidr" {
                let message =
                    format!("Wrong argument provided as ip type when parsing IP: {ip_type}");
                return Err(sf(SfError::new("100187", "42P19", message)));
            }
            let value = match parts(address, &lower) {
                Ok(value) => value,
                Err(Refused::Broken(reason)) if permissive => {
                    Json::Object(vec![("error".to_string(), Json::String(reason))])
                }
                Err(Refused::Broken(reason)) => {
                    let message = format!("Error parsing IP: {reason}");
                    return Err(sf(SfError::new("100188", "22000", message)));
                }
                Err(Refused::Unknown) => {
                    let what = format!("PARSE_IP of '{address}'");
                    return Err(sf(SfError::not_supported(what)));
                }
            };
            stored.push(Some(value.stored()));
        }
        let column = Kind::Object.column(StringArray::from(stored));
        Ok(ColumnarValue::Array(column))
    }
}
