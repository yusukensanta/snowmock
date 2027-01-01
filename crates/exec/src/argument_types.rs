//! The types of the arguments that a function takes (`001044`).
//!
//! Snowflake refuses a call for the types of its arguments before it looks at a
//! value. The recorded answers (2027-01-01, #1716, `recorded_bulk/binary.txt` and
//! `more.txt`) show one rule for most functions of numbers and texts. A parameter
//! is of one of three kinds:
//!
//! | Kind | Takes |
//! | --- | --- |
//! | [`Kind::Number`] | `NUMBER`, `FLOAT`, text, `VARIANT` and NULL |
//! | [`Kind::Text`] | everything but `BINARY`, `ARRAY` and `OBJECT` |
//! | [`Kind::Bytes`] | that, and `BINARY` |
//!
//! The engine has no such rule: it took a boolean or a date for a number in some
//! places (`REPEAT('a', TRUE)`), and couldn't plan the call in others.
//!
//! [`Planner`] comes before every other planner, so it sees the arguments as they
//! are written. To add a function, give it a line in [`parameters`].

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::Result;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{Expr, lit};

use crate::instants::Stamp;
use crate::mixed_bytes::no_such_arguments;
use crate::typing::TypeOf as _;
use crate::{uuid_type, variant};

/// What a parameter takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Number,
    Text,
    Bytes,
}

use Kind::{Bytes, Number, Text};

/// The parameters of the function with this name in the engine, and how many of
/// them it needs. One alone is that of every argument.
fn parameters(name: &str) -> Option<(usize, &'static [Kind])> {
    Some(match name {
        "round" => (1, &[Number, Number, Text]),
        "snowmock_ceil" | "snowmock_floor" => (1, &[Number, Number]),
        "atan2" | "log" | "power" => (2, &[Number, Number]),
        "date_from_parts" => (3, &[Number, Number, Number]),
        "time_from_parts" => (3, &[Number, Number, Number, Number]),
        "left" | "right" => (2, &[Bytes, Number]),
        "substr" => (2, &[Bytes, Number, Number]),
        "lpad" | "rpad" => (2, &[Bytes, Number, Bytes]),
        "repeat" => (2, &[Text, Number]),
        "position" => (2, &[Bytes, Bytes, Number]),
        "concat" | "concat_ws" => (1, &[Bytes]),
        "replace" => (2, &[Text, Text, Text]),
        "translate" => (3, &[Text, Text, Text]),
        "split_part" => (3, &[Text, Text, Number]),
        "regexp_like" => (2, &[Text, Text, Text]),
        "regexp_count" => (2, &[Text, Text, Number, Text]),
        "regexp_replace" => (2, &[Text, Text, Text, Number, Number, Text]),
        "regexp_substr" => (2, &[Text, Text, Number, Number, Text, Number]),
        "regexp_instr" => (2, &[Text, Text, Number, Number, Number, Text, Number]),
        _ => return None,
    })
}

impl Kind {
    fn takes(self, ty: &DataType) -> bool {
        let semi = variant::Kind::of(ty);
        if matches!(semi, Some(variant::Kind::Array | variant::Kind::Object)) {
            return false;
        }
        match self {
            Self::Bytes => true,
            Self::Text => !is_binary(ty),
            Self::Number => {
                let text = ty.is_string() && !uuid_type::is_uuid(ty);
                semi.is_some() || *ty == DataType::Null || ty.is_numeric() || text
            }
        }
    }
}

fn is_binary(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView
    )
}

/// `001044` for a call of `name` with an argument of a type that it doesn't take.
fn check(name: &str, args: &[Expr], schema: &DFSchema) -> Result<()> {
    let Some((least, parameters)) = parameters(name) else {
        return Ok(());
    };
    let repeats = parameters.len() == 1;
    // The number of arguments comes first on Snowflake, and its error is the
    // function's own.
    if args.len() < least || !repeats && args.len() > parameters.len() {
        return Ok(());
    }
    let times = if repeats { args.len() } else { 1 };
    for (kind, arg) in parameters.repeat(times).into_iter().zip(args) {
        // What has no type here fails with an error of its own.
        if arg.type_of(schema).is_ok_and(|ty| !kind.takes(&ty)) {
            let name = name.trim_start_matches("snowmock_").to_ascii_uppercase();
            return Err(no_such_arguments(&name, args, schema)?);
        }
    }
    Ok(())
}

/// `ADD_MONTHS(value, months)` takes a date, a timestamp, a text or a `VARIANT`
/// and a number. Over NULL months it is NULL, whatever the value is.
fn add_months(args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
    let [value, months] = args else {
        return Ok(None);
    };
    let (Ok(value), Ok(months)) = (value.type_of(schema), months.type_of(schema)) else {
        return Ok(None);
    };
    let is_date = value.is_temporal() || Stamp::of(&value).is_some();
    if months == DataType::Null && !is_date {
        return Ok(Some(lit(ScalarValue::Utf8(None))));
    }
    if value == DataType::Null {
        return Ok(None);
    }
    let number = value.is_numeric() || value == DataType::Boolean;
    if number || !Kind::Text.takes(&value) || !Number.takes(&months) {
        return Err(no_such_arguments("ADD_MONTHS", args, schema)?);
    }
    Ok(None)
}

/// `TRUNC` of a number has places, a number too. Behind a date or a text its
/// second argument is a part of a date, which [`crate::date_trunc`] reads.
fn trunc(args: &[Expr], schema: &DFSchema) -> Result<()> {
    let types: Vec<DataType> = args
        .iter()
        .map(|a| a.type_of(schema))
        .collect::<Result<_>>()?;
    let refused = match types.as_slice() {
        [value] => !Number.takes(value),
        // With a text for the part of a date, the function has an error of its own.
        [value, part] if !Text.takes(value) || *value == DataType::Boolean => {
            *part != DataType::Null && !part.is_string()
        }
        [value, places] if value.is_numeric() => !Number.takes(places),
        [_, part] => !Bytes.takes(part),
        _ => false,
    };
    if refused {
        return Err(no_such_arguments("TRUNC", args, schema)?);
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        match expr.func.name() {
            "add_months" => {
                if let Some(null) = add_months(&expr.args, schema)? {
                    return Ok(PlannerResult::Planned(null));
                }
            }
            "trunc" => trunc(&expr.args, schema)?,
            name => check(name, &expr.args, schema)?,
        }
        Ok(PlannerResult::Original(expr))
    }
}
