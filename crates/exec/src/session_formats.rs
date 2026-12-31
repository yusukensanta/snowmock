//! The `*_INPUT_FORMAT` and `*_OUTPUT_FORMAT` parameters of a session.
//!
//! Recorded on Snowflake 10.44 on 2026-12-25 (#355):
//!
//! - An input format says how text becomes a value of its own type and no
//!   other: `DATE_INPUT_FORMAT` counts for a cast to `DATE`, not for one to a
//!   timestamp. Only that format is read then, no detected one. A format given
//!   to a function comes before it, and `AUTO` there reads both.
//! - An output format says what text a value becomes, in a cast, `||` and
//!   `CONCAT`. An empty one for a kind of timestamp means
//!   `TIMESTAMP_OUTPUT_FORMAT`.
//!
//! With the defaults nothing here changes a statement. Otherwise
//! [`crate::as_text::Rule`] replaces the casts by the functions that take a
//! format ([`crate::format_funcs`]), once the engine has added its implied
//! casts. A value that a column stores is converted after the plan ran
//! ([`Storing`]).
//!
//! snowmock passes some values as text itself, such as the cells of an `INSERT
//! ... VALUES`. They begin with [`OWN_TEXT`], and no session format reads them.

use arrow::array::ArrayRef;
use arrow::array::timezone::Tz;
use arrow::datatypes::{DataType, Field};
use datafusion::error::Result;

use snowmock_core::{SfError, SfResult, SfType};

use crate::format_funcs::{self, Target};
use crate::instants::{is_ltz, is_ntz};
use crate::sized::Encoding;
use crate::variant::typed::Typed;
use crate::{StatementTime, ltz, timestamp_tz};

pub use snowmock_core::civil::OWN_TEXT;

/// Where the texts come from that a statement stores in its columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Texts {
    /// From anywhere but a CSV file: the session says how they are bytes.
    #[default]
    Session,
    /// From a CSV file, whose format says so: as hexadecimal.
    Csv,
    /// Some from a CSV file and some not, and it isn't known which.
    Mixed,
}

/// `DATE_FORMAT`, `TIME_FORMAT`, `TIMESTAMP_FORMAT` and `BINARY_FORMAT` of
/// the file format of an unload; `None` is `AUTO`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileOutput {
    /// `DATE_FORMAT`.
    pub date: Option<String>,
    /// `TIME_FORMAT`.
    pub time: Option<String>,
    /// `TIMESTAMP_FORMAT`, of all three timestamp types.
    pub timestamp: Option<String>,
    /// Whether `BINARY_FORMAT` is `BASE64`. The session's
    /// `BINARY_OUTPUT_FORMAT` doesn't count for a column.
    pub base64: bool,
}

/// The formats of a session; `None` is the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct SessionFormats {
    date_input: Option<String>,
    time_input: Option<String>,
    timestamp_input: Option<String>,
    date_output: Option<String>,
    time_output: Option<String>,
    ntz_output: Option<String>,
    ltz_output: Option<String>,
    tz_output: Option<String>,
    binary_input: Option<Encoding>,
    binary_base64: bool,
    texts: Texts,
}

impl SessionFormats {
    /// Whether text for a column of type `ty` is read without a format of the
    /// session's, as `AUTO` has it.
    #[must_use]
    pub fn reads_auto(&self, ty: SfType) -> bool {
        match ty {
            SfType::Date => self.date_input.is_none(),
            SfType::Time { .. } => self.time_input.is_none(),
            SfType::TimestampNtz { .. }
            | SfType::TimestampLtz { .. }
            | SfType::TimestampTz { .. } => self.timestamp_input.is_none(),
            _ => true,
        }
    }

    /// The formats among the parameters whose effective values `value` gives.
    pub fn new(value: impl Fn(&str) -> String) -> Self {
        let input = |name: &str| Some(value(name)).filter(|v| !v.eq_ignore_ascii_case("auto"));
        let output = |name: &str, default: &str| Some(value(name)).filter(|v| v != default);
        let timestamp = |name: &str, default: &str| {
            let own = Some(value(name)).filter(|v| !v.is_empty());
            Some(own.unwrap_or_else(|| value("TIMESTAMP_OUTPUT_FORMAT"))).filter(|v| v != default)
        };
        let binary = value("BINARY_INPUT_FORMAT").to_ascii_uppercase();
        Self {
            date_input: input("DATE_INPUT_FORMAT"),
            time_input: input("TIME_INPUT_FORMAT"),
            timestamp_input: input("TIMESTAMP_INPUT_FORMAT"),
            date_output: output("DATE_OUTPUT_FORMAT", "YYYY-MM-DD"),
            time_output: output("TIME_OUTPUT_FORMAT", "HH24:MI:SS"),
            ntz_output: timestamp("TIMESTAMP_NTZ_OUTPUT_FORMAT", "YYYY-MM-DD HH24:MI:SS.FF3"),
            ltz_output: timestamp(
                "TIMESTAMP_LTZ_OUTPUT_FORMAT",
                "YYYY-MM-DD HH24:MI:SS.FF3 TZHTZM",
            ),
            tz_output: timestamp(
                "TIMESTAMP_TZ_OUTPUT_FORMAT",
                "YYYY-MM-DD HH24:MI:SS.FF3 TZHTZM",
            ),
            binary_input: match binary.as_str() {
                "BASE64" => Some(Encoding::Base64),
                "UTF-8" | "UTF8" => Some(Encoding::Utf8),
                _ => None,
            },
            binary_base64: value("BINARY_OUTPUT_FORMAT").eq_ignore_ascii_case("base64"),
            texts: Texts::Session,
        }
    }

    /// These formats with those that the file format of an unload names for
    /// its columns; `None` leaves the session's.
    #[must_use]
    pub fn for_file(&self, file: &FileOutput) -> Self {
        let or = |own: &Option<String>, session: &Option<String>| own.clone().or(session.clone());
        Self {
            date_output: or(&file.date, &self.date_output),
            time_output: or(&file.time, &self.time_output),
            ntz_output: or(&file.timestamp, &self.ntz_output),
            ltz_output: or(&file.timestamp, &self.ltz_output),
            tz_output: or(&file.timestamp, &self.tz_output),
            ..self.clone()
        }
    }

    /// These formats for storing `texts`.
    #[must_use]
    pub fn for_texts(self, texts: Texts) -> Self {
        Self { texts, ..self }
    }

    /// Whether a cast reads text as bytes in another way than as hexadecimal.
    #[must_use]
    pub fn reads_binary(&self) -> bool {
        self.binary_input.is_some()
    }

    /// How text is read as bytes, if not as hexadecimal.
    pub(crate) fn binary_input(&self) -> Option<Encoding> {
        self.binary_input
    }

    /// Whether bytes are written as Base64 and not as hexadecimal.
    pub(crate) fn base64(&self) -> bool {
        self.binary_base64
    }

    /// These formats without those for writing.
    pub(crate) fn input_only(&self) -> Self {
        Self {
            date_input: self.date_input.clone(),
            time_input: self.time_input.clone(),
            timestamp_input: self.timestamp_input.clone(),
            binary_input: self.binary_input,
            texts: self.texts,
            ..Self::default()
        }
    }

    /// The format that text is read with as a `target`, if it isn't detected.
    pub(crate) fn input(&self, target: Target) -> Option<&str> {
        match target {
            Target::Date => &self.date_input,
            Target::Time => &self.time_input,
            Target::Ntz | Target::Ltz | Target::Tz => &self.timestamp_input,
        }
        .as_deref()
    }

    /// Whether some text is read in a format of the session.
    pub(crate) fn reads(&self) -> bool {
        self.date_input.is_some() || self.time_input.is_some() || self.timestamp_input.is_some()
    }

    /// The format that a value of this type is written with, if it isn't the
    /// default one.
    pub(crate) fn output(&self, ty: &DataType) -> Option<&str> {
        match ty {
            DataType::Date32 => &self.date_output,
            DataType::Time64(_) => &self.time_output,
            ty if is_ntz(ty) => &self.ntz_output,
            ty if is_ltz(ty) => &self.ltz_output,
            ty if timestamp_tz::is_timestamp_tz(ty) => &self.tz_output,
            _ => return None,
        }
        .as_deref()
    }

    /// The same for a value in a `VARIANT`.
    pub(crate) fn output_typed(&self, value: &Typed) -> Option<&str> {
        match value {
            Typed::Date(_) => &self.date_output,
            Typed::Time(..) => &self.time_output,
            Typed::Ntz(..) => &self.ntz_output,
            Typed::Ltz(..) => &self.ltz_output,
            Typed::Tz(..) => &self.tz_output,
            Typed::Binary(_) | Typed::Uuid(_) => return None,
        }
        .as_deref()
    }

    /// Whether some value is written in a format of the session.
    pub(crate) fn writes(&self) -> bool {
        *self != self.input_only()
    }
}

/// How a statement converts the values that it stores.
#[derive(Debug)]
pub(crate) struct Storing<'a> {
    tz: Tz,
    formats: &'a SessionFormats,
}

impl<'a> Storing<'a> {
    pub(crate) fn new(time: &'a StatementTime) -> Result<Self> {
        Ok(Self {
            tz: ltz::zone(&time.time_zone)?,
            formats: &time.formats,
        })
    }

    /// The session's zone.
    pub(crate) fn zone(&self) -> Tz {
        self.tz
    }

    /// The session's formats.
    pub(crate) fn formats(&self) -> &SessionFormats {
        self.formats
    }

    /// As [`SessionFormats::binary_input`], for a value that is stored.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` if it depends on where the text comes from, which isn't
    /// known.
    pub(crate) fn binary_input(&self) -> SfResult<Option<Encoding>> {
        let encoding = self.formats.binary_input;
        match self.formats.texts {
            Texts::Session => Ok(encoding),
            Texts::Csv => Ok(None),
            Texts::Mixed if encoding.is_none() => Ok(None),
            Texts::Mixed => Err(SfError::not_supported(
                "text for a BINARY column from a staged CSV file beside another table, with a \
                 BINARY_INPUT_FORMAT other than HEX (a cast to BINARY reads it in that format)",
            )),
        }
    }

    /// As [`SessionFormats::input`].
    pub(crate) fn input(&self, target: Target) -> Option<&str> {
        self.formats.input(target)
    }

    /// `array`, values of `field`, as `to`.
    pub(crate) fn convert(
        &self,
        array: &ArrayRef,
        field: &Field,
        to: &DataType,
    ) -> Result<ArrayRef> {
        if to.is_string()
            && let Some(format) = self.formats.output(array.data_type())
        {
            return format_funcs::write_column(array, field, self.tz, format);
        }
        if array.data_type().is_string()
            && let Some(target) = Target::of(to)
            && let Some(format) = self.formats.input(target)
        {
            return format_funcs::read_column(array, target, self.tz, format);
        }
        // The engine's cast of a text to a boolean takes a part of a word too.
        if array.data_type().is_string() && *to == DataType::Boolean {
            return crate::to_boolean::column(array);
        }
        ltz::convert(array, to, self.tz, false)
    }
}

impl Target {
    /// The kind of value that the engine holds as `ty`.
    pub(crate) fn of(ty: &DataType) -> Option<Self> {
        Some(match ty {
            DataType::Date32 => Self::Date,
            DataType::Time64(_) => Self::Time,
            ty if is_ntz(ty) => Self::Ntz,
            ty if is_ltz(ty) => Self::Ltz,
            ty if timestamp_tz::is_timestamp_tz(ty) => Self::Tz,
            _ => return None,
        })
    }
}
