//! `PIVOT` over a list of values: a subquery of conditional aggregates, one per
//! value, grouped by the other columns of the source. (`UNPIVOT` is in
//! `unpivot.rs`.)
//!
//! `using.rs` knows the columns of a source, so it calls [`rewrite`] when it
//! reaches a `PIVOT`. The names of the result's columns and the errors are those
//! of Snowflake (recorded 2026-12-26).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use crate::walk::Visit;
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::helpers::attached_token::AttachedToken;
use sqlparser::ast::{
    CaseWhen, CastKind, DataType, DuplicateTreatment, ExactNumberInfo, Expr, ExprWithAlias,
    Function, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Ident, ObjectName,
    ObjectNamePart, PivotValueSource, Query, SelectItem, SetExpr, TableAlias, TableFactor,
    TableWithJoins, UnaryOperator, Value, Visitor,
};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

use crate::functions::is_function;
use crate::merge::is_volatile;
use crate::pivot_values::{EXPRESSION, unbracketed};
use crate::query::{canon_ident, column_name, repeat_name};
use crate::using::quoted;

/// The aggregates of one argument that skip NULL, so that the rows of another
/// value can be given to them as NULL. With the other names that snowmock has
/// them under.
const AGGREGATES: [&str; 37] = [
    "APPROX_COUNT_DISTINCT",
    "APPROX_PERCENTILE_ACCUMULATE",
    "APPROX_PERCENTILE_COMBINE",
    "APPROX_TOP_K",
    "ARRAY_AGG",
    "ARRAY_UNION_AGG",
    "ARRAY_UNIQUE_AGG",
    "AVG",
    "BITAND_AGG",
    "BITMAP_AND_AGG",
    "BITMAP_CONSTRUCT_AGG",
    "BITMAP_OR_AGG",
    "BITOR_AGG",
    "BITXOR_AGG",
    "BIT_AND_AGG",
    "BIT_OR_AGG",
    "BIT_XOR_AGG",
    "BOOLAND_AGG",
    "BOOLOR_AGG",
    "BOOLXOR_AGG",
    "COUNT",
    "HLL",
    "KURTOSIS",
    "MAX",
    "MEDIAN",
    "MIN",
    "MODE",
    "SKEW",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "SUM",
    "VARIANCE",
    "VARIANCE_POP",
    "VARIANCE_SAMP",
    "VAR_POP",
    "VAR_SAMP",
];

/// The other aggregates that Snowflake has, which snowmock doesn't.
const OTHER_AGGREGATES: [&str; 1] = ["HASH_AGG"];

/// Where the column stands in the call that the engine gets.
#[derive(Clone, Copy)]
enum Form {
    /// Its only argument.
    Plain,
    /// `LISTAGG`: before the empty delimiter.
    Listagg,
    /// `COUNT_IF(c)`, which is `SUM(IFF(c, 1, 0))` by now.
    CountIf,
}

/// Whether `function` is a call of `ARRAY_UNIQUE_AGG`, which `query.rs` has
/// written as [`crate::query::UNIQUE_AGG`] with `DISTINCT`.
fn unique(function: &Function) -> bool {
    matches!(
        function.name.0.as_slice(),
        [ObjectNamePart::Identifier(name)]
            if name.value == crate::query::UNIQUE_AGG && name.quote_style.is_none()
    )
}

/// The parts of the aggregate of a `PIVOT`.
struct Aggregate {
    /// The call as the engine gets it, and which one it is.
    function: Function,
    form: Form,
    /// The column that it reads, as written.
    argument: Expr,
    column: String,
    alias: Option<Ident>,
}

/// One value of the `IN` list.
struct PivotValue {
    expr: Expr,
    /// The name of its column.
    name: String,
    /// It is a column of the source and has no alias.
    is_column: bool,
}

/// Replaces `factor`, a `PIVOT`, with the subquery that computes it. `columns`
/// are the engine names of the columns of its source. Returns those of the
/// result.
///
/// # Errors
/// `001085` for a column name that two values give, `001086` for a function that
/// is no aggregate, `001087` for more names in the alias than columns, `001144`
/// for a default that reads a column, and not supported for what isn't written
/// yet.
pub(crate) fn rewrite(factor: &mut TableFactor, columns: &[String]) -> SfResult<Vec<String>> {
    let TableFactor::Pivot {
        table,
        aggregate_functions,
        value_column,
        value_source,
        default_on_null,
        alias,
    } = factor
    else {
        return Err(SfError::internal("no PIVOT"));
    };
    // The service puts the values in the place of `ANY` and of a subquery.
    let PivotValueSource::List(list) = value_source else {
        return Err(SfError::not_supported("PIVOT over ANY or a subquery here"));
    };
    let [aggregate] = aggregate_functions.as_slice() else {
        return Err(SfError::not_supported("PIVOT with several aggregates"));
    };
    let aggregate = read_aggregate(&aggregate.expr, aggregate.alias.as_ref())?;
    let [key] = value_column.as_slice() else {
        return Err(SfError::not_supported("PIVOT over several columns"));
    };
    let Some(key_column) = column_of(key) else {
        return Err(SfError::not_supported("PIVOT over an expression"));
    };
    let default = default_on_null.as_ref().map(constant_default).transpose()?;

    let empty = list.is_empty();
    let mut group = columns.to_vec();
    group.retain(|column| *column != key_column && *column != aggregate.column);
    // Only `ANY` and a subquery can give no values.
    if empty && group.is_empty() {
        return Err(SfError::new(
            "001146",
            "42601",
            "SQL compilation error: Invalid pivot subquery returns empty results with no GROUP BY \
             columns specified.",
        ));
    }
    let mut output = group_names(&group)?;
    let values = read_values(list, aggregate.alias.as_ref())?;
    let grouped = output.clone();
    output.extend(values.iter().map(|value| {
        if value.is_column && grouped.contains(&value.name) {
            format!("{}_1", value.name)
        } else {
            value.name.clone()
        }
    }));
    let mut alias = alias.clone().or_else(|| source_alias(table));
    if let Some(alias) = &mut alias {
        canon_ident(&mut alias.name);
        if alias.columns.len() > output.len() {
            return Err(SfError::new(
                "001087",
                "42601",
                format!(
                    "SQL compilation error:\nMismatch between number of columns produced by '{}' \
                     and the number of aliases specified.",
                    alias.name.value
                ),
            ));
        }
        rename(alias, &mut output);
    }
    number_outputs(&mut output);

    let mut items = Vec::with_capacity(output.len());
    let mut outputs = output.iter();
    for (column, name) in group.iter().zip(&mut outputs) {
        items.push(item(Expr::Identifier(quoted(column)), name));
    }
    for (value, name) in values.into_iter().zip(outputs) {
        let call = conditional(&aggregate, key, value.expr);
        let expr = match &default {
            Some(default) => coalesce(call, default.clone())?,
            None => call,
        };
        items.push(item(expr, name));
    }

    let mut query = template("SELECT 1 FROM t")?;
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(SfError::internal("a PIVOT template that is no SELECT"));
    };
    select.projection = items;
    let source = std::mem::replace(table.as_mut(), empty_table());
    select.from = vec![TableWithJoins {
        relation: source,
        joins: Vec::new(),
    }];
    let by = group.iter().map(|c| Expr::Identifier(quoted(c)));
    select.group_by = GroupByExpr::Expressions(by.collect(), Vec::new());
    *factor = TableFactor::Derived {
        lateral: false,
        subquery: Box::new(query),
        alias,
        sample: None,
    };
    Ok(output)
}

/// The names of the columns that are grouped by.
fn group_names(group: &[String]) -> SfResult<Vec<String>> {
    group
        .iter()
        .map(|column| {
            if column.contains('"') {
                return Err(SfError::not_supported(
                    "PIVOT over a source with a double quote in a column name",
                ));
            }
            // Snowflake puts a name with a quote in quotes (recorded).
            Ok(if column.contains('\'') {
                format!("\"{column}\"")
            } else {
                column.clone()
            })
        })
        .collect()
}

/// The values of the list, each with the name of its column.
fn read_values(list: &[ExprWithAlias], suffix: Option<&Ident>) -> SfResult<Vec<PivotValue>> {
    let mut values = Vec::new();
    // A value can be named like a grouped column, but not like another value.
    let mut names = BTreeSet::new();
    for item in list {
        let value = read_value(&item.expr, item.alias.as_ref(), suffix)?;
        if !names.insert(value.name.clone()) {
            return Err(SfError::new(
                "001085",
                "42601",
                format!(
                    "SQL compilation error:\nThe column '{}' was specified multiple times for \
                     'from'",
                    value.name
                ),
            ));
        }
        values.push(value);
    }
    Ok(values)
}

/// Gives the repeats of a name other names for the engine, which [`column_name`]
/// turns back.
pub(crate) fn number_outputs(output: &mut [String]) {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for name in output {
        let shown = column_name(name).to_string();
        let count = seen.entry(shown.clone()).or_insert(0);
        *count += 1;
        *name = repeat_name(shown, *count);
    }
}

/// Gives the first columns the names that `alias` lists, and takes them off it.
pub(crate) fn rename(alias: &mut TableAlias, output: &mut [String]) {
    canon_ident(&mut alias.name);
    for (name, mut column) in output.iter_mut().zip(std::mem::take(&mut alias.columns)) {
        canon_ident(&mut column.name);
        *name = column.name.value;
    }
}

pub(crate) fn item(expr: Expr, name: &str) -> SelectItem {
    SelectItem::ExprWithAlias {
        expr,
        alias: quoted(name),
    }
}

/// A table factor to leave behind while the source moves.
pub(crate) fn empty_table() -> TableFactor {
    TableFactor::Table {
        name: ObjectName::from(Vec::<Ident>::new()),
        alias: None,
        args: None,
        with_hints: Vec::new(),
        version: None,
        with_ordinality: false,
        partitions: Vec::new(),
        json_path: None,
        sample: None,
        index_directives: Vec::new(),
        inheritance: None,
    }
}

pub(crate) fn template(sql: &str) -> SfResult<Query> {
    let statements = Parser::parse_sql(&SnowflakeDialect {}, sql).ok();
    match statements.and_then(|mut statements| statements.pop()) {
        Some(sqlparser::ast::Statement::Query(query)) => Ok(*query),
        _ => Err(SfError::internal("a template that is no query")),
    }
}

/// The call in `SELECT <name>(1)`, to fill in.
pub(crate) fn call_of(sql: &str) -> SfResult<Function> {
    let query = template(sql)?;
    let SetExpr::Select(select) = *query.body else {
        return Err(SfError::internal("a template that is no SELECT"));
    };
    match select.projection.into_iter().next() {
        Some(SelectItem::UnnamedExpr(Expr::Function(function))) => Ok(function),
        _ => Err(SfError::internal("a template that is no call")),
    }
}

pub(crate) fn set_arguments(function: &mut Function, args: Vec<Expr>) {
    if let FunctionArguments::List(list) = &mut function.args {
        list.args = args
            .into_iter()
            .map(|arg| FunctionArg::Unnamed(FunctionArgExpr::Expr(arg)))
            .collect();
    }
}

fn coalesce(value: Expr, default: Expr) -> SfResult<Expr> {
    let mut function = call_of("SELECT coalesce(1, 1)")?;
    set_arguments(&mut function, vec![value, default]);
    Ok(Expr::Function(function))
}

/// The aggregate over the rows that have `value` in the column `key`.
fn conditional(aggregate: &Aggregate, key: &Expr, value: Expr) -> Expr {
    // A string or boolean value decides how the column is read, as Snowflake
    // does in a `PIVOT` (recorded 2026-12-26, #768): a `BOOLEAN` column beside
    // a string is its text, and a string column beside a boolean is read as one.
    // Any other value is read as the column's type.
    let decides = matches!(
        unbracketed(&value),
        Expr::Value(v) if matches!(
            v.value,
            sqlparser::ast::Value::SingleQuotedString(_) | sqlparser::ast::Value::Boolean(_)
        )
    );
    let (first, second) = if decides {
        (value, key.clone())
    } else {
        (key.clone(), value)
    };
    let condition = Expr::IsNotDistinctFrom(Box::new(first), Box::new(second));
    let case = Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![CaseWhen {
            condition,
            result: aggregate.argument.clone(),
        }],
        else_result: None,
    };
    let mut function = aggregate.function.clone();
    match (aggregate.form, first_argument(&mut function)) {
        (Form::CountIf, Some(Expr::Function(iff))) => {
            if let Some(condition) = first_argument(iff) {
                *condition = case;
            }
        }
        (_, Some(argument)) => *argument = case,
        (_, None) => {}
    }
    Expr::Function(function)
}

fn first_argument(function: &mut Function) -> Option<&mut Expr> {
    match &mut function.args {
        FunctionArguments::List(list) => match list.args.first_mut() {
            Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))) => Some(expr),
            _ => None,
        },
        _ => None,
    }
}

/// The arguments of a call that has only expressions.
fn expressions(function: &Function) -> Option<Vec<&Expr>> {
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    // The `DISTINCT` of the statement's own is a syntax error on Snowflake. (That
    // of `ARRAY_UNION_AGG`, which changes nothing, is gone by now.)
    let distinct =
        list.duplicate_treatment == Some(DuplicateTreatment::Distinct) && !unique(function);
    if distinct || !list.clauses.is_empty() {
        return None;
    }
    list.args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
            _ => None,
        })
        .collect()
}

/// The column that `expr` names, without its qualifier.
fn column_of(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(id) => Some(id.value.clone()),
        Expr::CompoundIdentifier(ids) => ids.last().map(|id| id.value.clone()),
        _ => None,
    }
}

/// Whether `iff` is `IFF(c, 1, 0)`, as `COUNT_IF(c)` is written.
fn counts(iff: &Function) -> bool {
    let number = |expr: &Expr, digit: &str| matches!(expr, Expr::Value(value) if matches!(&value.value, Value::Number(n, _) if n == digit));
    iff.name.to_string().eq_ignore_ascii_case("iff")
        && matches!(
            expressions(iff).as_deref(),
            Some([_, one, zero]) if number(one, "1") && number(zero, "0")
        )
}

fn is_text(expr: &Expr, text: &str) -> bool {
    matches!(expr, Expr::Value(value) if matches!(&value.value, Value::SingleQuotedString(s) if s == text))
}

/// Reads `<aggregate>(<column>)`, the only form that Snowflake's grammar has.
fn read_aggregate(expr: &Expr, alias: Option<&Ident>) -> SfResult<Aggregate> {
    let unsupported = || SfError::not_supported("this form of aggregate in a PIVOT");
    let Expr::Function(function) = expr else {
        return Err(unsupported());
    };
    let name = function.name.to_string().to_ascii_uppercase();
    let plain = function.over.is_none()
        && function.filter.is_none()
        && function.within_group.is_empty()
        && function.null_treatment.is_none();
    let arguments = expressions(function).filter(|_| plain);
    // `aggregates.rs` has rewritten these two by now.
    let (form, argument) = match (name.as_str(), arguments.as_deref()) {
        // With the delimiter and what says how it is ordered, both empty.
        ("SNOWMOCK_LISTAGG", Some([argument, delimiter, how]))
            if is_text(delimiter, "") && is_text(how, " ") =>
        {
            (Form::Listagg, Some(*argument))
        }
        ("SNOWMOCK_LISTAGG", _) => return Err(unsupported()),
        // Only that form: a `SUM(IFF(c, x, y))` of the statement's own is a
        // syntax error on Snowflake.
        ("SUM", Some([Expr::Function(iff)])) if counts(iff) => {
            let condition = expressions(iff).and_then(|all| all.first().copied());
            (Form::CountIf, condition)
        }
        (_, arguments) => {
            if !AGGREGATES.contains(&name.as_str()) {
                let known = is_function(&name.to_ascii_lowercase());
                // Snowflake's `PIVOT` takes no `ANY_VALUE` (recorded).
                if name != "ANY_VALUE" && (OTHER_AGGREGATES.contains(&name.as_str()) || !known) {
                    return Err(SfError::not_supported(format!(
                        "the function {name} in a PIVOT"
                    )));
                }
                return Err(SfError::new(
                    "001086",
                    "42601",
                    format!(
                        "SQL compilation error:\n'{name}' is not a recognized aggregate function"
                    ),
                ));
            }
            match arguments {
                Some([argument]) => (Form::Plain, Some(*argument)),
                _ => return Err(unsupported()),
            }
        }
    };
    let Some(argument) = argument else {
        return Err(unsupported());
    };
    let Some(column) = column_of(argument) else {
        return Err(unsupported());
    };
    let alias = alias.map(|alias| {
        let mut alias = alias.clone();
        canon_ident(&mut alias);
        alias
    });
    Ok(Aggregate {
        function: function.clone(),
        form,
        argument: argument.clone(),
        column,
        alias,
    })
}

/// What in an expression isn't constant.
#[derive(Default)]
struct Reads {
    column: Option<String>,
    query: bool,
}

impl Visitor for Reads {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.query = true;
        ControlFlow::Break(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Some(column) = column_of(expr) {
            self.column = Some(column);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

fn reads(expr: &Expr) -> Reads {
    let mut found = Reads::default();
    let _ = expr.visit(&mut found);
    found
}

fn constant_default(expr: &Expr) -> SfResult<Expr> {
    let found = reads(expr);
    if let Some(column) = found.column {
        return Err(SfError::new(
            "001144",
            "42601",
            format!(
                "SQL compilation error: Invalid pivot default on null expression due to \
                 dependency on column {column}."
            ),
        ));
    }
    if found.query || is_volatile(expr) {
        return Err(SfError::not_supported(
            "a PIVOT default that isn't a constant",
        ));
    }
    Ok(expr.clone())
}

/// A value of the list and the name of its column: the alias, or else the value
/// as Snowflake writes it, followed by `_` and the alias of the aggregate.
fn read_value(expr: &Expr, alias: Option<&Ident>, suffix: Option<&Ident>) -> SfResult<PivotValue> {
    let found = reads(expr);
    if found.query || is_volatile(expr) {
        return Err(SfError::not_supported(
            "a value of a PIVOT that isn't a constant",
        ));
    }
    // A value that was read from the data comes with how it is written.
    let expression = alias.is_some_and(|alias| alias.quote_style == Some(EXPRESSION));
    let written_already =
        alias.filter(|alias| expression || alias.quote_style == Some(crate::dynamic::WRITTEN));
    let alias = alias.filter(|_| written_already.is_none());
    let name = if let Some(alias) = alias {
        let mut alias = alias.clone();
        canon_ident(&mut alias);
        let mut name = alias.value;
        if let Some(suffix) = suffix {
            name = format!("{name}_{}", suffix.value);
        }
        name
    } else {
        let written = written_already.map(|alias| alias.value.clone());
        let Some(mut name) = written.or_else(|| self::written(unbracketed(expr))) else {
            return Err(SfError::not_supported(
                "this form of a PIVOT value without an alias",
            ));
        };
        if let Some(suffix) = suffix {
            // Inside the quotes of a string.
            let quote = if !expression && name.ends_with('\'') {
                name.pop()
            } else {
                None
            };
            name = format!("{name}_{}", suffix.value);
            name.extend(quote);
        }
        name
    };
    // A column itself, whose name a grouped column can have.
    let column = matches!(
        unbracketed(expr),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_)
    );
    Ok(PivotValue {
        expr: expr.clone(),
        name,
        is_column: column && written_already.is_some(),
    })
}

/// How Snowflake writes a literal in the name of a column.
pub(crate) fn written(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::SingleQuotedString(s)
            | Value::DollarQuotedString(sqlparser::ast::DollarQuotedString { value: s, .. }) => {
                Some(string_name(s))
            }
            Value::Number(digits, _) => number(digits),
            Value::Boolean(b) => Some(if *b { "TRUE" } else { "FALSE" }.to_string()),
            Value::Null => Some("NULL".to_string()),
            _ => None,
        },
        // How a number under one is written for the engine (`query.rs`).
        Expr::Cast {
            kind: CastKind::Cast,
            expr,
            data_type: DataType::Decimal(ExactNumberInfo::PrecisionAndScale(precision, scale)),
            ..
        } if u64::try_from(*scale).is_ok_and(|scale| *precision == scale + 1) => written(expr),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Value(value) => match &value.value {
                Value::Number(digits, _) => {
                    number(digits).map(|n| if n == "0" { n } else { format!("-{n}") })
                }
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// A string as Snowflake writes it.
pub(crate) fn string_name(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
}

/// A number as Snowflake writes it: `1.50` is `1.5`, `1e2` is `100`.
pub(crate) fn number(digits: &str) -> Option<String> {
    let (mantissa, exponent) = match digits.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (digits, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all = format!("{whole}{fraction}");
    if !all.bytes().all(|b| b.is_ascii_digit()) || exponent.unsigned_abs() > 38 {
        return None;
    }
    // Where the point is, counted from the start of the digits.
    let point = i64::try_from(whole.len()).ok()? + exponent;
    let (whole, fraction) = match usize::try_from(point) {
        Ok(point) if point >= all.len() => (
            format!("{all}{}", "0".repeat(point - all.len())),
            String::new(),
        ),
        Ok(point) => (all[..point].to_string(), all[point..].to_string()),
        Err(_) => {
            let zeros = usize::try_from(point.unsigned_abs()).ok()?;
            (String::new(), format!("{}{all}", "0".repeat(zeros)))
        }
    };
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    Some(if fraction.is_empty() {
        whole.to_string()
    } else {
        format!("{whole}.{fraction}")
    })
}

/// The alias of the result when the `PIVOT` has none: the name that reaches the
/// source.
pub(crate) fn source_alias(table: &TableFactor) -> Option<TableAlias> {
    match table {
        TableFactor::Table {
            alias: Some(alias), ..
        }
        | TableFactor::Derived {
            alias: Some(alias), ..
        } => Some(crate::using::new_alias(&alias.name.value)),
        TableFactor::Table { name, .. } => {
            let last = name.0.last().and_then(|part| part.as_ident());
            last.map(|id| crate::using::new_alias(&id.value))
        }
        TableFactor::Pivot { table, .. } | TableFactor::Unpivot { table, .. } => {
            source_alias(table)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn numbers_are_written_as_snowflake_writes_them() {
        for (digits, written) in [
            ("1.50", "1.5"),
            ("0.5", "0.5"),
            (".5", "0.5"),
            ("1.", "1"),
            ("007", "7"),
            ("1e2", "100"),
            ("1.5e-1", "0.15"),
            ("0.00", "0"),
            ("100.00", "100"),
        ] {
            assert_eq!(super::number(digits).as_deref(), Some(written), "{digits}");
        }
    }
}
