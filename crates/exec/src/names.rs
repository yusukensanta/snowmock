//! Names that the engine has functions for and Snowflake doesn't, or not in that
//! form.
//!
//! `snowmock-sql` turns a call of an unknown function into one of
//! `snowmock_unknown`, which fails here. A column in its arguments that doesn't exist
//! fails first: `datepart(year, d)` reports `YEAR` (recorded on Snowflake, #384).
//!
//! `BIT_AND`, `BIT_OR` and `BIT_XOR` take two numbers there and are aggregates in
//! the engine.

use arrow::datatypes::DataType;
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawScalarExpr, RawWindowExpr,
};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use snowmock_core::SfError;

use crate::int_args::sf;
use crate::value_windows::written;

/// `002139` for the function `name`.
pub(crate) fn unknown(name: &str) -> SfError {
    let name = name.to_ascii_uppercase();
    SfError::new(
        "002139",
        "02000",
        format!("SQL compilation error:\nUnknown function {name}."),
    )
}

/// `000904` for a column that doesn't exist.
pub(crate) fn invalid_identifier(name: &str) -> SfError {
    SfError::new(
        "000904",
        "42000",
        format!("SQL compilation error: error line 0 at position 0\ninvalid identifier '{name}'"),
    )
}

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(Unknown {
        signature: Signature::variadic_any(Volatility::Volatile),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Unknown {
    signature: Signature,
}

impl ScalarUDFImpl for Unknown {
    fn name(&self) -> &'static str {
        snowmock_sql::UNKNOWN
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        internal_err!("{} fails when it is planned", self.name())
    }

    fn invoke_with_args(&self, _: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{} fails when it is planned", self.name())
    }
}

/// Fails for calls of `name` as an aggregate if it isn't one.
fn check_aggregate(name: &str, args: &[Expr]) -> Result<()> {
    let ("bit_and" | "bit_or" | "bit_xor", [arg]) = (name, args) else {
        return Ok(());
    };
    let name = name.to_ascii_uppercase();
    let call = format!("{name}({})", written(arg));
    Err(sf(SfError::new(
        "000938",
        "22023",
        format!(
            "SQL compilation error: error line 0 at position 0\n\
             not enough arguments for function [{call}], expected 2, got 1"
        ),
    )))
}

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != snowmock_sql::UNKNOWN {
            return Ok(PlannerResult::Original(expr));
        }
        for arg in &expr.args {
            for column in arg.column_refs() {
                if !schema.has_column(column) {
                    return Err(sf(invalid_identifier(&written(&Expr::Column(
                        column.clone(),
                    )))));
                }
            }
        }
        let name = expr.args.first().and_then(crate::arith::string_literal);
        let name = name.unwrap_or_default();
        // Recorded in a select list only.
        if name == "row" {
            return Err(sf(SfError::new(
                "002090",
                "42601",
                "SQL compilation error: error line 0 at position 0\n\
                 Unsupported: SELECT list element with multiple columns.",
            )));
        }
        Err(sf(unknown(name)))
    }

    fn plan_aggregate(&self, expr: RawAggregateExpr) -> Result<PlannerResult<RawAggregateExpr>> {
        check_aggregate(expr.func.name(), &expr.args)?;
        Ok(PlannerResult::Original(expr))
    }

    fn plan_window(&self, expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        check_aggregate(expr.func_def.name(), &expr.args)?;
        Ok(PlannerResult::Original(expr))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use crate::*;

    /// A new version of the engine can bring functions. Each is one that
    /// Snowflake has or fails.
    #[test]
    fn every_function_of_the_engine_is_known_or_refused() {
        /// Recorded on Snowflake as unknown, or in `ROW`'s case as unsupported (#384).
        const REFUSED: [&str; 76] = [
            "approx_distinct",
            "approx_median",
            "approx_percentile_cont",
            "array_length",
            "arrow_cast",
            "arrow_typeof",
            "bool_and",
            "bool_or",
            "btrim",
            "cardinality",
            "char_length",
            "character_length",
            "cosine_distance",
            "covar",
            "date_bin",
            "date_format",
            "datepart",
            "dot_product",
            "empty",
            "encode",
            "ends_with",
            "file_row_index",
            "find_in_set",
            "from_unixtime",
            "gcd",
            "generate_series",
            "get_field",
            "inner_product",
            "input_file_name",
            "instr",
            "isnan",
            "iszero",
            "lcm",
            "levenshtein",
            "list_append",
            "list_sort",
            "log10",
            "log2",
            "make_array",
            "make_date",
            "make_time",
            "map",
            "mean",
            "named_struct",
            "nanvl",
            "now",
            "overlay",
            "quantile_cont",
            "rand",
            "range",
            "regexp_match",
            "row",
            "signum",
            "starts_with",
            "string_agg",
            "string_to_array",
            "string_to_list",
            "strpos",
            "struct",
            "substr_index",
            "substring_index",
            "timezone",
            "to_hex",
            "to_local_time",
            "to_timestamp_micros",
            "to_timestamp_millis",
            "to_timestamp_nanos",
            "to_timestamp_seconds",
            "to_unixtime",
            "today",
            "union_tag",
            "uuid",
            "var",
            "var_population",
            "var_sample",
            "version",
        ];
        let store = PartitionStore::in_memory();
        let time = StatementTime::from(Timestamp::from_micros(0));
        let ctx = context(&store, &[], &Arc::default(), &time).unwrap();
        let state = ctx.state();
        let names = state.scalar_functions().keys();
        let names = names.chain(state.aggregate_functions().keys());
        let names = names.chain(state.window_functions().keys());
        let unknown: BTreeSet<_> = names
            .map(|name| name.to_ascii_lowercase())
            .filter(|name| !snowmock_sql::is_function(name))
            .collect();
        let refused: BTreeSet<_> = REFUSED.map(String::from).into();
        assert_eq!(unknown, refused);
    }
}
