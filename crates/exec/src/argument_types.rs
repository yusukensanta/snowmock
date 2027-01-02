//! The types of the arguments that a function takes (`001044`).
//!
//! Snowflake refuses a call for the types of its arguments before it looks at a
//! value, and after it has looked at their number. The engine took a boolean or a
//! date for a number in some functions (`REPEAT('a', TRUE)`), and couldn't plan
//! the call in others.
//!
//! [`parameters`] says what each parameter of a function takes. A type is
//! refused only where Snowflake was seen to refuse it, in that place of that
//! function: each function here was called on 2027-01-01 with a column of each
//! type that its [`Kind`]s leave out (#1716; the list is in `argument_types.rs` of
//! the tests of `snowmock-service`). To add a function, do the same first.
//!
//! [`Planner`] comes before every other planner, so it sees the arguments as they
//! are written.

use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::common::ScalarValue;
use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Case;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{Expr, lit};
use snowmock_core::SfError;

use crate::args::arity;
use crate::instants::Stamp;
use crate::mixed_bytes::{invalid_arguments, type_name, type_names, written};
use crate::typing::{IsBytes as _, TypeOf as _};
use crate::{date_trunc, int_args, uuid_type, variant};

/// What a parameter takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `NUMBER`, `FLOAT`, text, `VARIANT` and NULL.
    Number,
    /// Everything but `BINARY`, `ARRAY` and `OBJECT`.
    Text,
    /// What a [`Text`] takes, and `BINARY`.
    Bytes,
    /// `VARIANT`, `OBJECT`, `ARRAY`, `NUMBER`, `FLOAT`, `BOOLEAN` and NULL.
    Semi,
}

use Kind::{Bytes, Number, Semi, Text};

/// The parameters of the function with this name in the engine, and how many of
/// them it needs.
fn parameters(name: &str) -> Option<(usize, &'static [Kind])> {
    Some(match name {
        "round" => (1, &[Number, Number, Text]),
        "abs" | "chr" => (1, &[Number]),
        "ascii" | "lower" | "upper" => (1, &[Text]),
        "character_length" | "octet_length" | "bit_length" | "reverse" => (1, &[Bytes]),
        "snowmock_ceil" | "snowmock_floor" => (1, &[Number, Number]),
        "atan2" | "log" | "power" => (2, &[Number, Number]),
        "date_from_parts" | "datefromparts" => (3, &[Number, Number, Number]),
        "time_from_parts" | "timefromparts" => (3, &[Number, Number, Number, Number]),
        "repeat" => (2, &[Text, Number]),
        "left" | "right" => (2, &[Bytes, Number]),
        "substr" => (2, &[Bytes, Number, Number]),
        "lpad" | "rpad" => (2, &[Bytes, Number, Bytes]),
        "position" => (2, &[Bytes, Bytes, Number]),
        "xmlget" => (2, &[Semi, Text, Number]),
        "replace" | "regexp_like" => (2, &[Text, Text, Text]),
        "contains" | "startswith" | "endswith" => (2, &[Bytes, Bytes]),
        "jarowinkler_similarity" => (2, &[Text, Text]),
        "editdistance" | "parse_ip" => (2, &[Text, Text, Number]),
        "hex_encode" | "sha2" | "sha2_binary" => (1, &[Bytes, Number]),
        "base64_encode" => (1, &[Bytes, Number, Text]),
        "initcap" | "btrim" | "ltrim" | "rtrim" => (1, &[Text, Text]),
        "translate" => (3, &[Text, Text, Text]),
        "split_part" => (3, &[Text, Text, Number]),
        "regexp_count" => (2, &[Text, Text, Number, Text]),
        "regexp_replace" => (2, &[Text, Text, Text, Number, Number, Text]),
        "regexp_substr" => (2, &[Text, Text, Number, Number, Text, Number]),
        "regexp_instr" => (2, &[Text, Text, Number, Number, Number, Text, Number]),
        _ => return None,
    })
}

fn is_collection(ty: &DataType) -> bool {
    matches!(
        variant::Kind::of(ty),
        Some(variant::Kind::Array | variant::Kind::Object)
    )
}

/// Whether a text can be an argument of this type, as its text.
pub(crate) fn is_text(ty: &DataType) -> bool {
    Text.takes(ty)
}

impl Kind {
    fn takes(self, ty: &DataType) -> bool {
        if self == Self::Semi {
            let semi = variant::Kind::of(ty).is_some();
            return semi || ty.is_numeric() || ty.is_null() || *ty == DataType::Boolean;
        }
        if is_collection(ty) {
            return false;
        }
        match self {
            Self::Bytes | Self::Semi => true,
            Self::Text => !matches!(
                ty,
                DataType::Binary | DataType::LargeBinary | DataType::BinaryView
            ),
            Self::Number => {
                let text = ty.is_string() && !uuid_type::is_uuid(ty);
                variant::Kind::of(ty).is_some() || *ty == DataType::Null || ty.is_numeric() || text
            }
        }
    }
}

/// `001044` for `args` of `name`. Snowflake names what it makes of `REPEAT`, and
/// lists the arguments of that: the length of the text, a product with the count,
/// and then a padding with the text.
fn refused(name: &str, args: &[Expr], schema: &DFSchema) -> Result<DataFusionError> {
    let types = |args: &[Expr]| type_names(args, schema);
    if let ("repeat", [text, count]) = (name, args) {
        let (text_type, count_type) = (text.type_of(schema)?, count.type_of(schema)?);
        let text = types(std::slice::from_ref(text))?;
        return Ok(if is_collection(&text_type) {
            invalid_arguments("LENGTH", &text)
        } else if Number.takes(&count_type) {
            invalid_arguments("LPAD", &format!("VARCHAR(1), NUMBER(19,0), {text}"))
        } else {
            let count = types(std::slice::from_ref(count))?;
            invalid_arguments("*", &format!("{count}, NUMBER(18,0)"))
        });
    }
    if let ("left", [text, count]) = (name, args) {
        let (text, count) = (type_name(text, schema)?, type_name(count, schema)?);
        let types = format!("{text}, NUMBER(1,0), {count}");
        return Ok(invalid_arguments("SUBSTR", &types));
    }
    let name = match name {
        "right" => "RIGHT2".to_string(),
        "character_length" => "LENGTH".to_string(),
        // Snowflake counts the bits by the bytes.
        "bit_length" => "OCTET_LENGTH".to_string(),
        "btrim" => "TRIM".to_string(),
        name => name.trim_start_matches("snowmock_").to_ascii_uppercase(),
    };
    Ok(invalid_arguments(&name, &types(args)?))
}

/// Fails a call of `name` with an argument of a type that it doesn't take.
fn check(name: &str, args: &[Expr], schema: &DFSchema) -> Result<()> {
    let Some((least, parameters)) = parameters(name) else {
        return Ok(());
    };
    // The engine has no message of Snowflake's for these.
    if matches!(name, "btrim" | "ltrim" | "rtrim") && args.len() > parameters.len() {
        let written = name.trim_start_matches('b').to_ascii_uppercase();
        let error = arity(&written, parameters.len(), args.len());
        return Err(DataFusionError::External(Box::new(error)));
    }
    if name == "translate" && args.len() != least {
        let error = arity("TRANSLATE", least, args.len());
        return Err(DataFusionError::External(Box::new(error)));
    }
    // A wrong number of arguments is the function's own error, and comes first.
    if !(least..=parameters.len()).contains(&args.len()) {
        return Ok(());
    }
    // What has no type here fails with an error of its own.
    let wrong = |(kind, arg): (&Kind, &Expr)| arg.type_of(schema).is_ok_and(|ty| !kind.takes(&ty));
    if parameters.iter().zip(args).any(wrong) {
        return Err(refused(name, args, schema)?);
    }
    Ok(())
}

/// `CONCAT` and `CONCAT_WS` take any number of texts. The second is made of the
/// first with the separator between the values, so one value has none.
fn concat(name: &str, args: &[Expr], schema: &DFSchema) -> Result<()> {
    let joined: Vec<&Expr> = match (name, args) {
        ("concat_ws", [separator, first, rest @ ..]) => std::iter::once(first)
            .chain(rest.iter().flat_map(|value| [separator, value]))
            .collect(),
        ("concat_ws", _) => return Ok(()),
        _ => args.iter().collect(),
    };
    let wrong = |arg: &&Expr| arg.type_of(schema).is_ok_and(|ty| !Bytes.takes(&ty));
    if joined.iter().any(wrong) {
        let types = type_names(joined, schema)?;
        return Err(invalid_arguments("CONCAT", &types));
    }
    Ok(())
}

/// `null`, or another constant, in place of a call of `args`, which aren't read. Those that hold an aggregate
/// or a window function stay in the plan: they decide which rows there are, and the
/// engine looks for them only after the planners. A column doesn't stay, so it can be
/// missing in the `GROUP BY`, as on Snowflake in `TRUNC(s, NULL)` (recorded 2027-01-01,
/// #1716).
pub(crate) fn unread(args: &[Expr], null: ScalarValue) -> Expr {
    instead(args, null, false)
}

/// [`unread`] for a function that needs its columns in the `GROUP BY` all the same, as
/// `MOD(s, NULL)`.
pub(crate) fn unread_columns(args: &[Expr], null: ScalarValue) -> Expr {
    instead(args, null, true)
}

/// Whether an aggregate is in `expr`, and not in a window function there.
pub(crate) fn holds_aggregate(expr: &Expr) -> bool {
    let mut found = false;
    let searched = expr.apply(|e| {
        found |= matches!(e, Expr::AggregateFunction(_));
        Ok(match e {
            Expr::AggregateFunction(_) => TreeNodeRecursion::Stop,
            Expr::WindowFunction(_) => TreeNodeRecursion::Jump,
            _ => TreeNodeRecursion::Continue,
        })
    });
    found || searched.is_err()
}

fn instead(args: &[Expr], null: ScalarValue, columns: bool) -> Expr {
    let counts = |expr: &&Expr| {
        let found = expr.exists(|e| {
            Ok(match e {
                Expr::AggregateFunction(_) | Expr::WindowFunction(_) => true,
                Expr::Column(_) => columns,
                _ => false,
            })
        });
        found.unwrap_or(true)
    };
    let kept: Vec<_> = args.iter().filter(counts).collect();
    if kept.is_empty() {
        return lit(null);
    }
    // A NULL written as a text has no type beside other values, which a column of texts
    // has.
    let null = lit(if !columns && matches!(null, ScalarValue::Utf8(None)) {
        ScalarValue::Null
    } else {
        null
    });
    let branch = |expr: &Expr| {
        let when = Expr::IsNull(Box::new(expr.clone()));
        (Box::new(when), Box::new(null.clone()))
    };
    let branches = kept.into_iter().map(branch).collect();
    Expr::Case(Case::new(None, branches, Some(Box::new(null))))
}

/// `ADD_MONTHS(value, months)` takes a date, a timestamp, a text or a `VARIANT`
/// and a number. Where one of them is NULL it is NULL, whatever the other is.
fn add_months(args: &[Expr], schema: &DFSchema) -> Result<Option<Expr>> {
    let [value, months] = args else {
        return Ok(None);
    };
    let (Ok(value_type), Ok(months_type)) = (value.type_of(schema), months.type_of(schema)) else {
        return Ok(None);
    };
    let is_date = value_type.is_temporal() || Stamp::of(&value_type).is_some();
    let takes_value = is_date
        || Text.takes(&value_type) && !value_type.is_numeric() && value_type != DataType::Boolean;
    let takes_months = Number.takes(&months_type);
    // A date beside a NULL keeps its type, and a time is taken only there.
    let keeps = is_date && !matches!(value_type, DataType::Time64(_));
    let has_null =
        value_type == DataType::Null && !takes_months || months_type == DataType::Null && !keeps;
    if has_null {
        return Ok(Some(unread(args, ScalarValue::Utf8(None))));
    }
    if takes_value && takes_months {
        return Ok(None);
    }
    let function = match value_type {
        DataType::Date32 => "DATE_ADDMONTHSEOMTODATE",
        _ => "DATE_ADDMONTHSEOMTOTIMESTAMP",
    };
    let types = type_names([months, value], schema)?;
    Err(invalid_arguments(function, &types))
}

/// `TRUNC` of a number has places, a number too. Behind a date or a text its
/// second argument is a part of a date, which [`crate::date_trunc`] reads: with a
/// text there, the function has an error of its own.
fn trunc(args: &[Expr], schema: &DFSchema) -> Result<()> {
    let types: Vec<DataType> = args
        .iter()
        .map(|a| a.type_of(schema))
        .collect::<Result<_>>()?;
    let refused = match types.as_slice() {
        [value] => !Number.takes(value),
        [value, part] if *value == DataType::Null || *part == DataType::Null => false,
        [value, part]
            if !Text.takes(value) || *value == DataType::Boolean || uuid_type::is_uuid(value) =>
        {
            !part.is_string()
        }
        [value, places] if value.is_numeric() => !Number.takes(places),
        [_, part] => !Bytes.takes(part),
        _ => false,
    };
    if refused {
        return Err(invalid_arguments("TRUNC", &type_names(args, schema)?));
    }
    // Only a number has places, and a text beside a number: anything else has to be the
    // part of a date, and the value is looked at last (recorded 2027-01-02, #1716).
    if let ([value, part], [of, by]) = (args, types.as_slice()) {
        let places =
            of.is_numeric() || of.is_string() && !uuid_type::is_uuid(of) && by.is_numeric();
        let null = [of, by].contains(&&DataType::Null);
        if !places && !null && !date_trunc::takes(of) {
            return Err(date_trunc::no_date(value, part, schema)?);
        }
    }
    Ok(())
}

/// Fails `POSITION` of a binary value and one of another type, but NULL (recorded
/// 2027-01-02, #1716).
fn of_one_kind(args: &[Expr], schema: &DFSchema) -> Result<()> {
    let [part, text, ..] = args else {
        return Ok(());
    };
    let (part, text) = (part.type_of(schema)?, text.type_of(schema)?);
    if part.is_bytes() == text.is_bytes() || part.is_null() || text.is_null() {
        return Ok(());
    }
    Err(invalid_arguments("POSITION", &type_names(args, schema)?))
}

/// The third argument of `PARSE_IP` as a whole number, which has to be a constant
/// (recorded 2027-01-02, #1716).
fn constant_flag(args: &mut [Expr]) -> Result<()> {
    let [_, _, flag] = args else {
        return Ok(());
    };
    if matches!(flag, Expr::Literal(value, _) if value.is_null()) {
        return Ok(());
    }
    let Some(constant) = int_args::constant_integer(flag)? else {
        let message = format!(
            "SQL compilation error:\nargument 3 to function PARSE_IP needs to be constant, \
             found '{}'",
            written(flag)
        );
        let error = SfError::new("001015", "22023", message);
        return Err(DataFusionError::External(Box::new(error)));
    };
    *flag = lit(constant);
    Ok(())
}

/// `COLLATE` is `001045` on a value that is no string (recorded 2027-01-02, #1716).
/// A string has no collations here yet.
fn collated(args: &[Expr], schema: &DFSchema) -> Result<()> {
    let [value] = args else {
        return Ok(());
    };
    let ty = value.type_of(schema)?;
    let error = if ty.is_string() || ty.is_null() || uuid_type::is_uuid(&ty) {
        SfError::not_supported("COLLATE")
    } else {
        let message = format!(
            "SQL compilation error:\nargument needs to be a string: '{}'",
            written(value).to_ascii_uppercase()
        );
        SfError::new("001045", "22023", message)
    };
    Err(DataFusionError::External(Box::new(error)))
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        match expr.func.name() {
            snowmock_sql::COLLATE_FUNCTION => collated(&expr.args, schema)?,
            name @ ("concat" | "concat_ws") => concat(name, &expr.args, schema)?,
            "trunc" => trunc(&expr.args, schema)?,
            "add_months" => {
                if let Some(null) = add_months(&expr.args, schema)? {
                    return Ok(PlannerResult::Planned(null));
                }
            }
            name => check(name, &expr.args, schema)?,
        }
        match expr.func.name() {
            "position" => of_one_kind(&expr.args, schema)?,
            "parse_ip" => constant_flag(&mut expr.args)?,
            _ => {}
        }
        Ok(PlannerResult::Original(expr))
    }
}
