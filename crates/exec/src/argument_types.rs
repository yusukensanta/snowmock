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
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::Expr;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};

use crate::mixed_bytes::{invalid_arguments, type_names};
use crate::typing::TypeOf as _;
use crate::{uuid_type, variant};

/// What a parameter takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `NUMBER`, `FLOAT`, text, `VARIANT` and NULL.
    Number,
    /// Everything but `BINARY`, `ARRAY` and `OBJECT`.
    Text,
}

use Kind::{Number, Text};

/// The parameters of the function with this name in the engine, and how many of
/// them it needs.
fn parameters(name: &str) -> Option<(usize, &'static [Kind])> {
    Some(match name {
        "round" => (1, &[Number, Number, Text]),
        "snowmock_ceil" | "snowmock_floor" => (1, &[Number, Number]),
        "atan2" | "log" | "power" => (2, &[Number, Number]),
        "date_from_parts" | "datefromparts" => (3, &[Number, Number, Number]),
        "time_from_parts" | "timefromparts" => (3, &[Number, Number, Number, Number]),
        "repeat" => (2, &[Text, Number]),
        _ => return None,
    })
}

fn is_collection(ty: &DataType) -> bool {
    matches!(
        variant::Kind::of(ty),
        Some(variant::Kind::Array | variant::Kind::Object)
    )
}

impl Kind {
    fn takes(self, ty: &DataType) -> bool {
        if is_collection(ty) {
            return false;
        }
        match self {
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
    let name = name.trim_start_matches("snowmock_").to_ascii_uppercase();
    Ok(invalid_arguments(&name, &types(args)?))
}

/// Fails a call of `name` with an argument of a type that it doesn't take.
fn check(name: &str, args: &[Expr], schema: &DFSchema) -> Result<()> {
    let Some((least, parameters)) = parameters(name) else {
        return Ok(());
    };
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

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        check(expr.func.name(), &expr.args, schema)?;
        Ok(PlannerResult::Original(expr))
    }
}
