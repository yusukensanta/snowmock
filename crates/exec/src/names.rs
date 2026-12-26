//! Calls that Snowflake refuses for the name of the function, or for its name in that
//! form, whether the engine has such a function or not.
//!
//! `snowmock-sql` turns such a call into one of `snowmock_unknown`, which fails here. A column in its arguments that doesn't exist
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
use crate::value_windows::{missing_window, written};

/// `002141` for the function `name` of a schema.
pub(crate) fn unknown_in_schema(name: &str) -> SfError {
    let name = name.to_ascii_uppercase();
    SfError::new(
        "002141",
        "42601",
        format!("SQL compilation error:\nUnknown user-defined function {name}."),
    )
}

/// `002060` for the function `name` with an `OVER`.
fn no_window_function(name: &str) -> SfError {
    let name = name.to_ascii_uppercase();
    SfError::new(
        "002060",
        "42601",
        format!("SQL compilation error:\nInvalid function type [{name}] for window function."),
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

/// Whether the engine has `name` as an aggregate and Snowflake as a function of two
/// numbers.
fn takes_two_numbers(name: &str) -> bool {
    ["bit_and", "bit_or", "bit_xor"].contains(&name)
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
        let text = |at: usize| {
            let text = expr.args.get(at).and_then(crate::arith::string_literal);
            text.unwrap_or_default()
        };
        let name = text(0);
        Err(sf(match text(1) {
            snowmock_sql::WINDOW => no_window_function(name),
            snowmock_sql::NO_WINDOW => missing_window(name, &expr.args[2..]),
            snowmock_sql::ITEM => SfError::new(
                "002090",
                "42601",
                "SQL compilation error: error line 0 at position 0\n\
                 Unsupported: SELECT list element with multiple columns.",
            ),
            _ => snowmock_sql::unknown_function(name),
        }))
    }

    fn plan_aggregate(&self, expr: RawAggregateExpr) -> Result<PlannerResult<RawAggregateExpr>> {
        let ([arg], true) = (expr.args.as_slice(), takes_two_numbers(expr.func.name())) else {
            return Ok(PlannerResult::Original(expr));
        };
        let name = expr.func.name().to_ascii_uppercase();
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

    fn plan_window(&self, expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        if takes_two_numbers(expr.func_def.name()) {
            return Err(sf(no_window_function(expr.func_def.name())));
        }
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
    #[allow(clippy::too_many_lines)] // a list of names
    fn every_function_of_the_engine_is_known_or_refused() {
        /// Recorded on Snowflake as unknown (#384).
        const REFUSED: [&str; 167] = [
            "approx_distinct",
            "approx_median",
            "approx_percentile_cont",
            "approx_percentile_cont_with_weight",
            "array_add",
            "array_any_value",
            "array_avg",
            "array_concat",
            "array_dims",
            "array_distance",
            "array_element",
            "array_empty",
            "array_extract",
            "array_has",
            "array_has_all",
            "array_has_any",
            "array_indexof",
            "array_intersect",
            "array_join",
            "array_length",
            "array_ndims",
            "array_normalize",
            "array_pop_back",
            "array_pop_front",
            "array_positions",
            "array_product",
            "array_push_back",
            "array_push_front",
            "array_remove_all",
            "array_remove_n",
            "array_replace",
            "array_replace_all",
            "array_replace_n",
            "array_resize",
            "array_scale",
            "array_subtract",
            "array_union",
            "arrow_cast",
            "arrow_field",
            "arrow_metadata",
            "arrow_try_cast",
            "arrow_typeof",
            "bool_and",
            "bool_or",
            "btrim",
            "cardinality",
            "cast_to_type",
            "char_length",
            "character_length",
            "cosine_distance",
            "covar",
            "date_bin",
            "date_format",
            "datepart",
            "dot_product",
            "element_at",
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
            "list_add",
            "list_any_value",
            "list_append",
            "list_avg",
            "list_cat",
            "list_compact",
            "list_concat",
            "list_contains",
            "list_dims",
            "list_distance",
            "list_distinct",
            "list_element",
            "list_empty",
            "list_except",
            "list_extract",
            "list_has",
            "list_has_all",
            "list_has_any",
            "list_indexof",
            "list_intersect",
            "list_join",
            "list_length",
            "list_max",
            "list_ndims",
            "list_normalize",
            "list_pop_back",
            "list_pop_front",
            "list_position",
            "list_positions",
            "list_prepend",
            "list_product",
            "list_push_back",
            "list_push_front",
            "list_remove",
            "list_remove_all",
            "list_remove_n",
            "list_repeat",
            "list_replace",
            "list_replace_all",
            "list_replace_n",
            "list_resize",
            "list_reverse",
            "list_scale",
            "list_slice",
            "list_sort",
            "list_subtract",
            "list_sum",
            "list_to_string",
            "list_union",
            "list_zip",
            "log10",
            "log2",
            "make_array",
            "make_date",
            "make_list",
            "make_time",
            "map",
            "map_extract",
            "map_values",
            "mean",
            "named_struct",
            "nanvl",
            "now",
            "overlay",
            "quantile_cont",
            "rand",
            "range",
            "regexp_match",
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
            "try_cast_to_type",
            "union_extract",
            "union_tag",
            "uuid",
            "var",
            "var_population",
            "var_sample",
            "version",
            "with_metadata",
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
