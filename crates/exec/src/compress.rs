//! `COMPRESS`, `DECOMPRESS_STRING` and `DECOMPRESS_BINARY` (#1204).
//!
//! What Snowflake does (recorded 2026-12-28): the methods are `zlib`, `snappy`
//! (its raw form), `bz2` and `zstd`, in any case, each with a level in
//! parentheses that may be left out. A level of 0 is the default one, and one
//! past the method's highest is the highest.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BinaryArray, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::args::{self, Texts};
use crate::typing::IsBytes as _;

/// The most bytes that a value can have once it is decompressed.
const MOST: u64 = 134_217_728;

/// The most bytes that the values of one batch of rows can have together.
const MOST_IN_BATCH: usize = i32::MAX as usize;

fn too_much() -> DataFusionError {
    let what = "a batch of rows with more than 2 GiB of values";
    DataFusionError::External(Box::new(SfError::not_supported(what)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    Compress,
    Text,
    Bytes,
}

const NAMES: [(Op, &str); 3] = [
    (Op::Compress, "compress"),
    (Op::Text, "decompress_string"),
    (Op::Bytes, "decompress_binary"),
];

/// The functions, to register.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    NAMES.into_iter().map(|(op, name)| {
        ScalarUDF::from(Function {
            op,
            name,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

fn failed(code: &str, state: &str, message: String) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::new(code, state, message)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Zlib,
    Snappy,
    Bz2,
    Zstd,
}

impl Method {
    const NAMES: [(Self, &str); 4] = [
        (Self::Zlib, "zlib"),
        (Self::Snappy, "snappy"),
        (Self::Bz2, "bz2"),
        (Self::Zstd, "zstd"),
    ];

    /// The method and the level that `written` names; level 0 where it names none.
    fn parse(written: &str) -> Result<(Self, u32)> {
        let unknown = || {
            let message = format!("Unknown compression method '{written}'");
            failed("100194", "42P19", message)
        };
        // Blanks around the name and the level don't count.
        let trimmed = written.trim();
        let (name, level) = match trimmed.strip_suffix(')').and_then(|w| w.split_once('(')) {
            Some((name, level)) => (name, level.trim().parse().map_err(|_| unknown())?),
            None => (trimmed, 0),
        };
        let name = name.trim_end();
        let (method, _) = Self::NAMES
            .into_iter()
            .find(|(_, of)| of.eq_ignore_ascii_case(name))
            .ok_or_else(unknown)?;
        Ok((method, level))
    }

    fn compress(self, level: u32, data: &[u8]) -> std::io::Result<Vec<u8>> {
        Ok(match self {
            Self::Zlib => {
                let level = if level == 0 { 6 } else { level.min(9) };
                let level = flate2::Compression::new(level);
                let mut out = flate2::write::ZlibEncoder::new(Vec::new(), level);
                out.write_all(data)?;
                out.finish()?
            }
            Self::Snappy => snap::raw::Encoder::new()
                .compress_vec(data)
                .map_err(std::io::Error::other)?,
            Self::Bz2 => {
                let level = if level == 0 { 5 } else { level.min(9) };
                let level = bzip2::Compression::new(level);
                let mut out = bzip2::write::BzEncoder::new(Vec::new(), level);
                out.write_all(data)?;
                out.finish()?
            }
            Self::Zstd => {
                let level = i32::try_from(level.min(22)).unwrap_or(0);
                zstd::bulk::compress(data, level)?
            }
        })
    }

    /// `data` decompressed, if it is what this method wrote and not too long.
    fn decompress(self, data: &[u8]) -> Option<Vec<u8>> {
        let read = |from: &mut dyn Read| {
            let mut out = Vec::new();
            from.take(MOST + 1).read_to_end(&mut out).ok()?;
            (out.len() as u64 <= MOST).then_some(out)
        };
        match self {
            Self::Zlib => read(&mut flate2::read::ZlibDecoder::new(data)),
            Self::Snappy => {
                let length = snap::raw::decompress_len(data).ok()?;
                if length as u64 > MOST {
                    return None;
                }
                snap::raw::Decoder::new().decompress_vec(data).ok()
            }
            Self::Bz2 => read(&mut bzip2::read::BzDecoder::new(data)),
            Self::Zstd => read(&mut zstd::stream::read::Decoder::new(data).ok()?),
        }
    }
}

/// The bytes of each row: a binary value's own, or those of the text of a
/// string, a whole or exact number or a boolean.
fn bytes(array: &ArrayRef) -> Result<Vec<Option<Vec<u8>>>> {
    let to = if array.data_type().is_bytes() {
        DataType::Binary
    } else {
        DataType::Utf8
    };
    let array = arrow::compute::cast(array, &to)?;
    let array = if to == DataType::Utf8 {
        arrow::compute::cast(&array, &DataType::Binary)?
    } else {
        array
    };
    let values = array.as_binary::<i32>().iter();
    Ok(values.map(|v| v.map(<[u8]>::to_vec)).collect())
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    op: Op,
    name: &'static str,
    signature: Signature,
}

impl Function {
    fn apply(&self, written: &str, data: &[u8]) -> Result<Vec<u8>> {
        let (method, level) = Method::parse(written)?;
        let done = if self.op == Op::Compress {
            method.compress(level, data).ok()
        } else {
            method.decompress(data)
        };
        // `100195` names the method as the call wrote it.
        done.ok_or_else(|| {
            let message =
                format!("Can't compress data (too large output or invalid), method: '{written}'");
            failed("100195", "22000", message)
        })
    }
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let name = self.name.to_ascii_uppercase();
        let got = args.arg_fields.len();
        if got != 2 {
            return Err(crate::int_args::sf(args::arity(&name, 2, got)));
        }
        let data = args.arg_fields[0].data_type();
        let method = args.arg_fields[1].data_type();
        let takes = if self.op == Op::Compress {
            data.is_bytes()
                || data.is_string()
                || data.is_integer()
                || matches!(
                    data,
                    DataType::Decimal128(..) | DataType::Boolean | DataType::Null
                )
        } else {
            data.is_bytes() || *data == DataType::Null
        };
        if !takes || !(method.is_string() || *method == DataType::Null) {
            return Err(crate::int_args::sf(SfError::new(
                "001044",
                "42P13",
                format!(
                    "SQL compilation error: error line 0 at position 0\nInvalid argument types \
                     for function '{name}': ({}, {})",
                    shown(data),
                    shown(method)
                ),
            )));
        }
        let ty = if self.op == Op::Text {
            DataType::Utf8
        } else {
            DataType::Binary
        };
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(self.name, ty, nullable)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| {
            let data = bytes(&call.args[0].to_array(rows)?)?;
            let method = Texts::new(&call.args[1])?;
            // What a column can hold, which each row adds to.
            let mut left = MOST_IN_BATCH;
            let mut out = Vec::with_capacity(rows);
            for (row, data) in data.into_iter().enumerate() {
                let value = match (data, method.get(row)) {
                    (Some(data), Some(method)) => Some(self.apply(method, &data)?),
                    _ => None,
                };
                let length = value.as_ref().map_or(0, Vec::len);
                left = left.checked_sub(length).ok_or_else(too_much)?;
                out.push(value);
            }
            if self.op != Op::Text {
                let out: BinaryArray = out.iter().map(Option::as_deref).collect();
                return Ok(Arc::new(out) as ArrayRef);
            }
            let texts = out
                .into_iter()
                .map(|bytes| bytes.map(text).transpose())
                .collect::<Result<Vec<Option<String>>>>()?;
            Ok(Arc::new(StringArray::from(texts)))
        })
    }
}

fn shown(ty: &DataType) -> String {
    crate::sf_type_of(ty).map_or_else(|_| ty.to_string(), |t| t.to_string())
}

/// `bytes` as a string, or `100144`.
fn text(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|e| {
        let hex = e.as_bytes().iter().fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02X}");
            hex
        });
        let message = format!("Invalid UTF8 detected in string '0x{hex}'");
        failed("100144", "22000", message)
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn hex(method: &str, data: &str) -> String {
        let (method, level) = Method::parse(method).unwrap();
        let out = method.compress(level, data.as_bytes()).unwrap();
        out.iter().fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02X}");
            hex
        })
    }

    /// Recorded on Snowflake 2026-12-28. Not `snappy` of a short value with a
    /// repeat: see [`each_side_reads_the_others_snappy`].
    #[test]
    fn the_bytes_of_these_values_are_snowflakes() {
        let long = "abcdefgh ".repeat(20);
        for (method, data, recorded) in [
            (
                "ZLIB",
                "hello hello hello",
                "789CCB48CDC9C957C84090003A2E067D",
            ),
            ("zlib(99)", "abc", "78DA4B4C4A0600024D0127"),
            ("zlib(0)", "abc", "789C4B4C4A0600024D0127"),
            ("snappy(3)", "abc", "0308616263"),
            (
                "snappy",
                long.as_str(),
                "B40120616263646566676820FE0900FE0900AA0900",
            ),
            (
                "bz2",
                "hello hello hello",
                "425A68353141592653599E625BFE000002910040000244A000211460668291EF23470BB9229C28484F312DFF00",
            ),
            (
                "zstd",
                "hello hello hello",
                "28B52FFD20116500003068656C6C6F200100314A11",
            ),
            (
                "zstd(1)",
                "hello hello hello",
                "28B52FFD201189000068656C6C6F2068656C6C6F2068656C6C6F",
            ),
            (
                "zlib",
                long.as_str(),
                "789C4B4C4A4E494D4BCF50481C3A0C002AF54151",
            ),
            (
                "zstd",
                long.as_str(),
                "28B52FFD20B48500004861626364656667682001002852E508",
            ),
        ] {
            assert_eq!(hex(method, data), recorded, "{method} {data}");
        }
        assert_eq!(hex("zlib", ""), "789C030000000001");
        assert!(hex("bz2(1)", "abc").starts_with("425A6831"));
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn a_variant_is_read_as_its_string() {
        let engine = crate::Engine::new(snowmock_storage::PartitionStore::in_memory());
        let at = snowmock_core::Timestamp::from_micros(0);
        let sql = "select decompress_string(compress(parse_json('\"abc\"'), \
                   to_variant('zlib')), 'zlib')";
        let rows = engine.query(sql, vec![], at).unwrap().rows;
        assert_eq!(rows[0][0], snowmock_core::Value::Text("abc".into()));
    }

    /// Snowflake's encoder finds repeats in values that the `snap` crate leaves
    /// as they are. It reads ours (recorded), and its bytes are read here.
    #[test]
    fn each_side_reads_the_others_snappy() {
        assert_eq!(
            hex("snappy", "hello hello hello"),
            "114068656C6C6F2068656C6C6F2068656C6C6F"
        );
        let long = "hello ".repeat(10);
        for (snowflakes, data) in [
            ("111468656C6C6F201D06", "hello hello hello"),
            ("1508616263460300", "abcabcabcabcabcabcabc"),
            ("3B1468656C6C6F20D20600", long.trim_end()),
            ("0A146162636465660106", "abcdefabcd"),
            ("10146162636465661906", "abcdefabcdefabcd"),
        ] {
            let bytes: Vec<u8> = (0..snowflakes.len() / 2)
                .map(|i| u8::from_str_radix(&snowflakes[2 * i..2 * i + 2], 16).unwrap())
                .collect();
            let read = Method::Snappy.decompress(&bytes).unwrap();
            assert_eq!(read, data.as_bytes(), "{snowflakes}");
        }
    }

    fn error(sql: &str) -> String {
        let engine = crate::Engine::new(snowmock_storage::PartitionStore::in_memory());
        let at = snowmock_core::Timestamp::from_micros(0);
        engine.query(sql, vec![], at).unwrap_err().to_string()
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn an_error_names_the_method_as_written() {
        for method in ["ZLIB", "zlib", "Zlib(9)", "ZSTD(3)", "BZ2"] {
            let sql = format!("select decompress_binary(x'00', '{method}')");
            let error = error(&sql);
            let named = format!("method: '{method}'");
            assert!(error.contains(&named), "{method}: {error}");
        }
    }

    /// Recorded on Snowflake 2026-12-28.
    #[test]
    fn blanks_around_a_method_and_its_level_are_taken() {
        for written in [" zlib", "zlib (9)", "zlib( 9 )"] {
            assert!(Method::parse(written).is_ok(), "{written}");
        }
    }

    #[test]
    fn what_a_method_writes_it_reads() {
        let data = "some text, some text, some text".repeat(100).into_bytes();
        for method in [Method::Zlib, Method::Snappy, Method::Bz2, Method::Zstd] {
            let written = method.compress(0, &data).unwrap();
            assert_eq!(method.decompress(&written).unwrap(), data, "{method:?}");
            assert_eq!(method.decompress(&[0xff; 8]), None, "{method:?}");
        }
    }

    #[test]
    fn an_unknown_method_is_named_as_written() {
        for written in ["gzip", "zlib(x)", ""] {
            let error = Method::parse(written).unwrap_err().to_string();
            let named = format!("Unknown compression method '{written}'");
            assert!(error.contains(&named), "{error}");
        }
    }
}
