//! Hashes and encodings: `MD5`, `SHA1` and `SHA2` with their `_HEX`, `_BINARY`
//! and `_NUMBER_` forms, `HEX_ENCODE`, `BASE64_ENCODE`, the functions that
//! decode them, and `TO_BINARY`. Recorded on Snowflake 2026-12-26 (#260):
//!
//! - They read a binary value as its bytes and any other value as its text. The
//!   functions that decode take no binary value (`001044`).
//! - `SHA2`'s size has to be a constant (`001015`) and one of 224, 256, 384 and
//!   512 (`100050`); without one it is 256.
//! - `HEX_ENCODE(x, 0)` writes lower case. `BASE64_ENCODE(x, n)` puts a line feed
//!   after each `n` characters, and up to three characters stand for `+`, `/` and
//!   `=`, in this order; the ones left out stay.
//! - Decoding fails with `100115` for hexadecimal text, `100114` for base64 and
//!   `100146` for bytes that aren't UTF-8. The `TRY_` forms give NULL then. Base64
//!   needs its padding; line feeds in it don't count, and nor do bits after the
//!   last byte.
//! - `TO_BINARY` reads `HEX`, `BASE64` or `UTF-8`, in any case, and doesn't count
//!   spaces in the first two. `TO_VARCHAR` of a binary value writes them (recorded
//!   2027-01-02, #1716).
//!
//! The lengths of the results are in [`crate::text_lengths`].

use crate::typing::{IsBytes as _, TypeOf as _};
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BinaryBuilder, Decimal128Builder, StringBuilder};
use arrow::datatypes::{DataType, Int64Type};
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility, lit,
};
use datafusion::scalar::ScalarValue;
use md5::{Digest, Md5};
use sha1::Sha1;
use sha2::{Sha224, Sha256, Sha384, Sha512};
use snowmock_core::{SfError, SfResult};

use crate::byte_funcs::{ARRAY_BYTES, too_much};
use crate::int_args::{MAX_STRING, constant_number};
use crate::mixed_bytes::{invalid_arguments, type_names, written};
use crate::null_args;
use crate::sized::from_hex;
use crate::variant::Kind;
use crate::week::{arity_error, sf};

/// How a function returns bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Form {
    /// As lower-case hexadecimal text.
    Hex,
    Binary,
    /// The first 8 as a number.
    Upper,
    /// The last 8 as a number.
    Lower,
    /// As the text they are in UTF-8.
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Does {
    Md5(Form),
    Sha1(Form),
    Sha2(Form),
    HexEncode,
    HexDecode(Form, Try),
    Base64Encode,
    Base64Decode(Form, Try),
    ToBinary(Try),
    /// `TO_VARCHAR` of a binary value with a format.
    BinaryText,
}

/// Whether a value that can't be read is NULL and not an error.
type Try = bool;

/// Each function: its name, its other name, what it does, and the least and the
/// most arguments it takes.
const FUNCTIONS: [(&str, &[&str], Does, usize, usize); 21] = [
    ("md5", &["md5_hex"], Does::Md5(Form::Hex), 1, 1),
    ("md5_binary", &[], Does::Md5(Form::Binary), 1, 1),
    ("md5_number_upper64", &[], Does::Md5(Form::Upper), 1, 1),
    ("md5_number_lower64", &[], Does::Md5(Form::Lower), 1, 1),
    ("sha1", &["sha1_hex"], Does::Sha1(Form::Hex), 1, 1),
    ("sha1_binary", &[], Does::Sha1(Form::Binary), 1, 1),
    ("sha2", &["sha2_hex"], Does::Sha2(Form::Hex), 1, 2),
    ("sha2_binary", &[], Does::Sha2(Form::Binary), 1, 2),
    ("hex_encode", &[], Does::HexEncode, 1, 2),
    (
        "hex_decode_string",
        &[],
        Does::HexDecode(Form::Text, false),
        1,
        1,
    ),
    (
        "hex_decode_binary",
        &[],
        Does::HexDecode(Form::Binary, false),
        1,
        1,
    ),
    (
        "try_hex_decode_string",
        &[],
        Does::HexDecode(Form::Text, true),
        1,
        1,
    ),
    (
        "try_hex_decode_binary",
        &[],
        Does::HexDecode(Form::Binary, true),
        1,
        1,
    ),
    ("base64_encode", &[], Does::Base64Encode, 1, 3),
    (
        "base64_decode_string",
        &[],
        Does::Base64Decode(Form::Text, false),
        1,
        2,
    ),
    (
        "base64_decode_binary",
        &[],
        Does::Base64Decode(Form::Binary, false),
        1,
        2,
    ),
    (
        "try_base64_decode_string",
        &[],
        Does::Base64Decode(Form::Text, true),
        1,
        2,
    ),
    (
        "try_base64_decode_binary",
        &[],
        Does::Base64Decode(Form::Binary, true),
        1,
        2,
    ),
    ("to_binary", &[], Does::ToBinary(false), 1, 2),
    ("try_to_binary", &[], Does::ToBinary(true), 1, 2),
    (BINARY_TEXT, &[], Does::BinaryText, 2, 2),
];

const BINARY_TEXT: &str = "snowmock_binary_text";

/// `value`, which is binary, as the text that `format` says, for `TO_VARCHAR`.
pub(crate) fn binary_text(value: Expr, format: Expr) -> Result<Expr> {
    let Some(function) = functions().find(|f| f.name() == BINARY_TEXT) else {
        return internal_err!("{BINARY_TEXT} is unknown");
    };
    Ok(null_args::wrap(Arc::new(function)).call(vec![value, format]))
}

/// The functions to register in every engine session.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    FUNCTIONS.iter().map(|&(name, aliases, does, _, _)| {
        ScalarUDF::from(Encoding {
            name,
            aliases: aliases.iter().map(ToString::to_string).collect(),
            does,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

fn is_text(ty: &DataType) -> bool {
    ty.is_string() || ty.is_null()
}

/// Checks the arguments of these functions when a call is planned.
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let found = FUNCTIONS.iter().find(|f| f.0 == expr.func.name());
        let Some(&(name, _, does, least, most)) = found else {
            return Ok(PlannerResult::Original(expr));
        };
        let name = name.to_ascii_uppercase();
        let given = expr.args.len();
        if given < least {
            return Err(arity_error(&name, least, given));
        }
        if given > most {
            return Err(arity_error(&name, most, given));
        }
        let value = &expr.args[0];
        let ty = value.type_of(schema)?;
        if let Some(kind @ (Kind::Object | Kind::Array)) = Kind::of(&ty) {
            if matches!(does, Does::ToBinary(_)) {
                return Err(no_binary(&name, &expr.args));
            }
            return Err(invalid_arguments(&name, &kind.sf_type().to_string()));
        }
        match does {
            Does::HexDecode(..) | Does::Base64Decode(..) if ty.is_bytes() => {
                let types = type_names(&expr.args, schema)?;
                return Err(invalid_arguments(&name, &types));
            }
            Does::Sha2(_) => {
                if let Some(size) = expr.args.get(1) {
                    // Whether there is such a size is seen when a row is computed:
                    // no row, no error (recorded).
                    let size = constant(size, &name, 2)?;
                    expr.args[1] = lit(ScalarValue::Int64(size));
                }
            }
            Does::Base64Encode => {
                if let Some(length) = expr.args.get(1) {
                    let length = constant(length, &name, 2)?;
                    if length.is_some_and(|n| n < 0) {
                        return Err(sf(SfError::new(
                            "000937",
                            "22023",
                            format!(
                                "SQL compilation error: error line 0 at position 0\ninvalid \
                                 argument for function [{name}] unexpected argument [maximum \
                                 line length] at position 2,"
                            ),
                        )));
                    }
                    expr.args[1] = lit(ScalarValue::Int64(length));
                }
            }
            Does::ToBinary(true) if Kind::of(&ty).is_some() || ty.is_null() => {
                let source = if ty.is_null() { "NULL" } else { "VARIANT" };
                let length = snowmock_sql::CAST_BINARY_LENGTH;
                return Err(sf(SfError::new(
                    "001065",
                    "22023",
                    format!(
                        "SQL compilation error:\nFunction TRY_CAST cannot be used with arguments \
                         of types {source} and BINARY({length})"
                    ),
                )));
            }
            Does::ToBinary(false) if Kind::of(&ty).is_some() && given == 1 => {
                // As the cast, which knows the kinds of values.
                let length = lit(i64::from(snowmock_sql::CAST_BINARY_LENGTH));
                let cast = Arc::new(crate::sized::binary_cast());
                let value = expr.args.remove(0);
                return Ok(PlannerResult::Planned(cast.call(vec![
                    value,
                    length,
                    lit(false),
                ])));
            }
            Does::ToBinary(_)
                if (ty.is_bytes() || ty.is_null() || Kind::of(&ty).is_some()) && given > 1 =>
            {
                return Err(arity_error(&name, 1, given));
            }
            Does::ToBinary(_) if !ty.is_bytes() && !is_text(&ty) => {
                return Err(no_binary(&name, &expr.args));
            }
            _ => {}
        }
        Ok(PlannerResult::Original(expr))
    }
}

/// `001007` for `name`, `TO_BINARY` or its `TRY_` form, of a value of another type.
fn no_binary(name: &str, args: &[Expr]) -> DataFusionError {
    let args: Vec<String> = args.iter().map(written).collect();
    let call = format!("{name}({})", args.join(", "));
    let message =
        format!("SQL compilation error:\ninvalid type [{call}] for parameter 'TO_BINARY'");
    sf(SfError::new("001007", "22023", message))
}

/// `SHA2` with a size it doesn't have.
fn no_size(size: i64) -> DataFusionError {
    sf(SfError::new(
        "100050",
        "22023",
        format!("Invalid parameter value: {size}. Reason: invalid SHA2 digest size"),
    ))
}

/// `text`, or what `function` makes of it, is longer than the longest string.
pub(crate) fn too_long(text: &str, function: &str) -> DataFusionError {
    let start: String = text.chars().take(200).collect();
    sf(SfError::new(
        "100078",
        "22000",
        format!("String '{start}...' is too long and would be truncated in '{function}'"),
    ))
}

/// The number that the argument at `place` is, which has to be a constant.
/// `None` for NULL.
fn constant(arg: &Expr, function: &str, place: usize) -> Result<Option<i64>> {
    if matches!(arg, Expr::Literal(value, _) if value.is_null()) {
        return Ok(None);
    }
    let Some(value) = constant_number(arg) else {
        return Err(sf(SfError::new(
            "001015",
            "22023",
            format!(
                "SQL compilation error:\nargument {place} to function {function} needs to be \
                 constant, found '{}'",
                written(arg)
            ),
        )));
    };
    match crate::int_args::rounded(&value)? {
        ScalarValue::Int64(n) => Ok(n),
        other => internal_err!("{other} is no whole number"),
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Encoding {
    name: &'static str,
    aliases: Vec<String>,
    does: Does,
    signature: Signature,
}

impl ScalarUDFImpl for Encoding {
    fn name(&self) -> &str {
        self.name
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types
            .iter()
            .enumerate()
            .map(|(i, ty)| match (i, self.does) {
                (0, _) if ty.is_bytes() => DataType::Binary,
                (1, Does::Sha2(_) | Does::HexEncode | Does::Base64Encode) => DataType::Int64,
                _ => DataType::Utf8,
            })
            .collect())
    }

    fn return_type(&self, _types: &[DataType]) -> Result<DataType> {
        Ok(match self.does {
            Does::Md5(form)
            | Does::Sha1(form)
            | Does::Sha2(form)
            | Does::HexDecode(form, _)
            | Does::Base64Decode(form, _) => match form {
                Form::Hex | Form::Text => DataType::Utf8,
                Form::Binary => DataType::Binary,
                Form::Upper | Form::Lower => DataType::Decimal128(38, 0),
            },
            Does::HexEncode | Does::Base64Encode | Does::BinaryText => DataType::Utf8,
            Does::ToBinary(_) => DataType::Binary,
        })
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let ty = args.return_field.data_type().clone();
        let args = Args::new(&args)?;
        let mut out = Out::new(&ty)?;
        for row in 0..args.rows {
            match self.row(&args, row)? {
                Some(value) => out.push(value)?,
                None => out.push_null(),
            }
        }
        args.finish(out.finish())
    }
}

/// The arguments of a call. A constant is there once, for all rows.
pub(crate) struct Args {
    arrays: Vec<ArrayRef>,
    pub(crate) rows: usize,
    all_constant: bool,
}

impl Args {
    pub(crate) fn new(args: &ScalarFunctionArgs) -> Result<Self> {
        let is_constant = |a: &ColumnarValue| matches!(a, ColumnarValue::Scalar(_));
        let all_constant = args.args.iter().all(is_constant);
        let arrays = args.args.iter().map(|a| match a {
            ColumnarValue::Scalar(_) => a.to_array(1),
            ColumnarValue::Array(_) => a.to_array(args.number_rows),
        });
        Ok(Self {
            arrays: arrays.collect::<Result<_>>()?,
            rows: if all_constant { 1 } else { args.number_rows },
            all_constant,
        })
    }

    /// The argument at `i` and its place in `row`, unless there is none.
    fn at(&self, i: usize, row: usize) -> Option<(&ArrayRef, usize)> {
        let array = self.arrays.get(i)?;
        Some((array, if array.len() == 1 { 0 } else { row }))
    }

    /// Whether one of the arguments of `row` is NULL.
    pub(crate) fn any_null(&self, row: usize) -> bool {
        (0..self.arrays.len()).any(|i| self.is_null(i, row))
    }

    /// Whether there is an argument at `i` that is NULL.
    fn is_null(&self, i: usize, row: usize) -> bool {
        self.at(i, row).is_some_and(|(a, at)| a.is_null(at))
    }

    /// Fails when the text for `row` would have `length` characters and that is
    /// more than a string can have.
    fn check(&self, row: usize, length: usize, function: &str) -> Result<()> {
        if length > MAX_STRING as usize {
            return Err(too_long(self.text(0, row).unwrap_or_default(), function));
        }
        Ok(())
    }

    pub(crate) fn text(&self, i: usize, row: usize) -> Option<&str> {
        let (array, at) = self.at(i, row)?;
        Some(array.as_string_opt::<i32>()?.value(at))
    }

    /// The bytes of a binary value or of a text.
    pub(crate) fn bytes(&self, i: usize, row: usize) -> Option<&[u8]> {
        let (array, at) = self.at(i, row)?;
        match array.as_binary_opt::<i32>() {
            Some(bytes) => Some(bytes.value(at)),
            None => self.text(i, row).map(str::as_bytes),
        }
    }

    pub(crate) fn number(&self, i: usize, row: usize) -> Option<i64> {
        let (array, at) = self.at(i, row)?;
        Some(array.as_primitive_opt::<Int64Type>()?.value(at))
    }

    /// The result of the call, which has the value for each row.
    pub(crate) fn finish(&self, out: ArrayRef) -> Result<ColumnarValue> {
        Ok(if self.all_constant {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

/// A row's result.
pub(crate) enum Value {
    Text(String),
    Bytes(Vec<u8>),
    Number(u64),
}

/// The results so far.
pub(crate) enum Out {
    Text(StringBuilder, usize),
    Bytes(BinaryBuilder, usize),
    Numbers(Decimal128Builder),
}

impl Out {
    pub(crate) fn new(ty: &DataType) -> Result<Self> {
        Ok(match ty {
            DataType::Utf8 => Self::Text(StringBuilder::new(), ARRAY_BYTES),
            DataType::Binary => Self::Bytes(BinaryBuilder::new(), ARRAY_BYTES),
            DataType::Decimal128(p, s) => {
                Self::Numbers(Decimal128Builder::new().with_precision_and_scale(*p, *s)?)
            }
            other => return internal_err!("no results of type {other}"),
        })
    }

    pub(crate) fn push(&mut self, value: Value) -> Result<()> {
        let left = |room: usize, needs: usize, what: &str| {
            room.checked_sub(needs).ok_or_else(|| too_much(what))
        };
        match (self, value) {
            (Self::Text(out, room), Value::Text(text)) => {
                *room = left(*room, text.len(), "text")?;
                out.append_value(text);
            }
            (Self::Bytes(out, room), Value::Bytes(bytes)) => {
                *room = left(*room, bytes.len(), "binary values")?;
                out.append_value(bytes);
            }
            (Self::Numbers(out), Value::Number(n)) => out.append_value(n.into()),
            _ => return internal_err!("a result of another type"),
        }
        Ok(())
    }

    pub(crate) fn push_null(&mut self) {
        match self {
            Self::Text(out, _) => out.append_null(),
            Self::Bytes(out, _) => out.append_null(),
            Self::Numbers(out) => out.append_null(),
        }
    }

    pub(crate) fn finish(self) -> ArrayRef {
        match self {
            Self::Text(mut out, _) => Arc::new(out.finish()),
            Self::Bytes(mut out, _) => Arc::new(out.finish()),
            Self::Numbers(mut out) => Arc::new(out.finish()),
        }
    }
}

/// Why a value can't be read.
enum Unread {
    Hex,
    Base64,
    /// The text of the format.
    Format(String),
    /// More characters than there are to choose, which `TRY_` doesn't forgive.
    Alphabet(String),
}

impl Encoding {
    fn row(&self, args: &Args, row: usize) -> Result<Option<Value>> {
        if matches!(self.does, Does::Sha2(_)) {
            known_size(args, row)?;
        }
        if args.any_null(row) {
            return Ok(None);
        }
        let Some(value) = args.bytes(0, row) else {
            return internal_err!("{} of a value of another type", self.name);
        };
        let read = match self.does {
            Does::Md5(form) => return hashed(&Md5::digest(value), form).map(Some),
            Does::Sha1(form) => return hashed(&Sha1::digest(value), form).map(Some),
            Does::Sha2(form) => {
                let hash = sha2(value, args.number(1, row).unwrap_or(256));
                return hashed(&hash, form).map(Some);
            }
            Does::HexEncode => {
                args.check(row, value.len() * 2, "HEX_ENCODE")?;
                let text = match args.number(1, row).unwrap_or(1) {
                    0 => snowmock_core::civil::hex_text(value).to_lowercase(),
                    1 => snowmock_core::civil::hex_text(value),
                    other => {
                        return Err(sf(SfError::new(
                            "100045",
                            "22003",
                            format!("Numeric value is out of range, error: {other}"),
                        )));
                    }
                };
                return Ok(Some(Value::Text(text)));
            }
            Does::Base64Encode => {
                let line = usize::try_from(args.number(1, row).unwrap_or(0)).unwrap_or(0);
                let plain = value.len().div_ceil(3) * 4;
                // With a line feed between each two lines.
                let feeds = plain.saturating_sub(1).checked_div(line).unwrap_or(0);
                args.check(row, plain + feeds, "BASE64_ENCODE")?;
                match Alphabet::new(args.text(2, row)) {
                    Ok(alphabet) => {
                        return Ok(Some(Value::Text(alphabet.encode(value, line))));
                    }
                    Err(e) => Err(e),
                }
            }
            Does::HexDecode(..) => {
                from_hex(args.text(0, row).unwrap_or_default()).ok_or(Unread::Hex)
            }
            Does::Base64Decode(..) => Alphabet::new(args.text(1, row))
                .and_then(|a| a.decode(args.text(0, row).unwrap_or_default())),
            Does::BinaryText => {
                let text = written_as(value, args.text(1, row).unwrap_or_default());
                return text.map(|text| Some(Value::Text(text))).map_err(sf);
            }
            Does::ToBinary(_) => match args.text(0, row) {
                // A binary value.
                None => Ok(value.to_vec()),
                Some(text) => to_binary(text, args.text(1, row).unwrap_or("HEX")),
            },
        };
        let (form, tries) = match self.does {
            Does::HexDecode(form, tries) | Does::Base64Decode(form, tries) => (form, tries),
            Does::ToBinary(tries) => (Form::Binary, tries),
            _ => (Form::Binary, false),
        };
        let text = args.text(0, row).unwrap_or_default();
        let error = match read {
            Ok(bytes) if form == Form::Text => match String::from_utf8(bytes) {
                Ok(text) => return Ok(Some(Value::Text(text))),
                Err(_) => SfError::new(
                    "100146",
                    "22000",
                    format!("Invalid UTF8 detected while decoding '{text}'"),
                ),
            },
            Ok(bytes) if bytes.len() <= snowmock_sql::CAST_BINARY_LENGTH as usize => {
                return Ok(Some(Value::Bytes(bytes)));
            }
            Ok(bytes) => SfError::new(
                "100145",
                "22000",
                format!(
                    "Binary value '{}' is too long and would be truncated",
                    snowmock_core::civil::hex_text(&bytes)
                ),
            ),
            Err(Unread::Alphabet(characters)) => {
                return Err(sf(SfError::new(
                    "100078",
                    "22000",
                    format!(
                        "String '{characters}' is too long and would be truncated in 'Base64 \
                         custom characters'"
                    ),
                )));
            }
            Err(Unread::Hex) => illegal("100115", "hex", text),
            Err(Unread::Base64) => illegal("100114", "base64", text),
            Err(Unread::Format(format)) => no_format(&format),
        };
        if tries { Ok(None) } else { Err(sf(error)) }
    }
}

/// `bytes` as the text that `format` says.
fn written_as(bytes: &[u8], format: &str) -> SfResult<String> {
    match format.to_ascii_uppercase().as_str() {
        "HEX" => Ok(snowmock_core::civil::hex_text(bytes)),
        "BASE64" => Ok(to_base64(bytes)),
        "UTF-8" | "UTF8" => String::from_utf8(bytes.to_vec()).map_err(|_| {
            let bytes = snowmock_core::civil::hex_text(bytes);
            let message = format!("Invalid UTF8 detected in binary value '{bytes}'");
            SfError::new("100146", "22000", message)
        }),
        _ => Err(no_format(format)),
    }
}

fn no_format(format: &str) -> SfError {
    let message = format!("Invalid binary format string '{format}'");
    SfError::new("100153", "22013", message)
}

/// Fails when `SHA2` has no hash of the size in its second argument.
fn known_size(args: &Args, row: usize) -> Result<()> {
    let size = if args.is_null(1, row) {
        0
    } else {
        args.number(1, row).unwrap_or(256)
    };
    if [224, 256, 384, 512].contains(&size) {
        Ok(())
    } else {
        Err(no_size(size))
    }
}

/// The SHA-2 hash of `size` bits, which is one that there is.
fn sha2(value: &[u8], size: i64) -> Vec<u8> {
    match size {
        224 => Sha224::digest(value).to_vec(),
        384 => Sha384::digest(value).to_vec(),
        512 => Sha512::digest(value).to_vec(),
        _ => Sha256::digest(value).to_vec(),
    }
}

fn illegal(code: &str, encoding: &str, text: &str) -> SfError {
    SfError::new(
        code,
        "22000",
        format!("The following string is not a legal {encoding}-encoded value: '{text}'"),
    )
}

/// A hash in the form that the function returns.
fn hashed(hash: &[u8], form: Form) -> Result<Value> {
    let number = |bytes: Option<&[u8]>| -> Result<Value> {
        let bytes = bytes.and_then(|b| b.try_into().ok());
        bytes.map_or_else(
            || internal_err!("a hash of {} bytes", hash.len()),
            |bytes| Ok(Value::Number(u64::from_be_bytes(bytes))),
        )
    };
    match form {
        Form::Binary => Ok(Value::Bytes(hash.to_vec())),
        Form::Hex | Form::Text => Ok(Value::Text(
            snowmock_core::civil::hex_text(hash).to_lowercase(),
        )),
        Form::Upper => number(hash.get(..8)),
        Form::Lower => number(hash.get(8..16)),
    }
}

/// `TO_BINARY(text, format)`.
fn to_binary(text: &str, format: &str) -> Result<Vec<u8>, Unread> {
    let without_spaces = || text.replace(' ', "");
    match format.to_ascii_uppercase().as_str() {
        "HEX" => from_hex(&without_spaces()).ok_or(Unread::Hex),
        "BASE64" => Alphabet::new(None)?.decode(&without_spaces()),
        "UTF-8" | "UTF8" => Ok(text.as_bytes().to_vec()),
        _ => Err(Unread::Format(format.to_string())),
    }
}

/// The bytes that `text` is in base64; `None` if it is illegal.
pub(crate) fn from_base64(text: &str) -> Option<Vec<u8>> {
    to_binary(text, "BASE64").ok()
}

/// `bytes` as base64, in one line.
pub(crate) fn to_base64(bytes: &[u8]) -> String {
    Alphabet(STANDARD).encode(bytes, 0)
}

/// What stands for the last two of the 64 characters, and for the padding.
const STANDARD: [char; 3] = ['+', '/', '='];

/// The characters of base64: the letters and digits, two more, and the padding.
struct Alphabet([char; 3]);

const LETTERS: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

impl Alphabet {
    /// With the characters that `chosen` has for `+`, `/` and `=`.
    fn new(chosen: Option<&str>) -> Result<Self, Unread> {
        let chosen = chosen.unwrap_or_default();
        let mut characters = STANDARD;
        for (i, c) in chosen.chars().enumerate() {
            match characters.get_mut(i) {
                Some(character) => *character = c,
                None => return Err(Unread::Alphabet(chosen.to_string())),
            }
        }
        Ok(Self(characters))
    }

    /// The character for 6 bits.
    fn character(&self, bits: u32) -> char {
        let at = usize::try_from(bits & 63).unwrap_or_default();
        match LETTERS.get(at) {
            Some(letter) => char::from(*letter),
            None => self.0[at - LETTERS.len()],
        }
    }

    /// The 6 bits that `c` stands for.
    fn bits(&self, c: char) -> Option<u32> {
        let at = match c {
            c if c == self.0[0] => 62,
            c if c == self.0[1] => 63,
            c => LETTERS.iter().position(|l| char::from(*l) == c)?,
        };
        u32::try_from(at).ok()
    }

    /// `bytes` in lines of `line` characters, or in one if that is 0.
    fn encode(&self, bytes: &[u8], line: usize) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        let mut written = 0;
        for group in bytes.chunks(3) {
            let byte = |i: usize| u32::from(group.get(i).copied().unwrap_or(0));
            let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
            for i in 0..4 {
                if line > 0 && written > 0 && written % line == 0 {
                    out.push('\n');
                }
                out.push(if i <= group.len() {
                    self.character(bits >> (18 - 6 * i))
                } else {
                    self.0[2]
                });
                written += 1;
            }
        }
        out
    }

    fn decode(&self, text: &str) -> Result<Vec<u8>, Unread> {
        let characters: Vec<char> = text.chars().filter(|c| *c != '\n').collect();
        if !characters.len().is_multiple_of(4) {
            return Err(Unread::Base64);
        }
        let padding = characters.iter().rev().take_while(|c| **c == self.0[2]);
        let padding = padding.count();
        if padding > 2 {
            return Err(Unread::Base64);
        }
        let mut out = Vec::with_capacity(characters.len() / 4 * 3);
        for group in characters[..characters.len() - padding].chunks(4) {
            let mut bits = 0;
            for i in 0..4 {
                let of = |c: &char| self.bits(*c).ok_or(Unread::Base64);
                bits = bits << 6 | group.get(i).map_or(Ok(0), of)?;
            }
            let [_, bytes @ ..] = u32::to_be_bytes(bits);
            out.extend_from_slice(&bytes[..group.len() - 1]);
        }
        Ok(out)
    }
}

/// The length of the result of a function of this module, `None` for another.
/// `bytes` is how many bytes the first argument can have, `characters` how many
/// characters, and `line` the length of a line of base64, if one is given.
pub(crate) fn length(name: &str, bytes: u64, characters: u64, line: Option<u64>) -> Option<u64> {
    Some(match name {
        "md5" => 32,
        "md5_binary" => 16,
        "sha1" => 40,
        "sha1_binary" => 20,
        "sha2" => 128,
        "sha2_binary" => 64,
        "hex_encode" => bytes * 2,
        "hex_decode_string"
        | "hex_decode_binary"
        | "try_hex_decode_string"
        | "try_hex_decode_binary" => characters / 2,
        "base64_encode" => {
            let plain = bytes.div_ceil(3) * 4;
            // A line feed between each two lines.
            plain + line.map_or(0, |line| plain.saturating_sub(1) / line.max(1))
        }
        "base64_decode_string"
        | "base64_decode_binary"
        | "try_base64_decode_string"
        | "try_base64_decode_binary" => characters / 4 * 3,
        BINARY_TEXT => u64::from(snowmock_sql::CAST_VARCHAR_LENGTH),
        "to_binary" | "try_to_binary" => u64::from(snowmock_sql::CAST_BINARY_LENGTH),
        _ => return None,
    })
}
