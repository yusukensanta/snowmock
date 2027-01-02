//! Queries over tables (issue #61): `SELECT ... FROM` and the source of
//! `INSERT`, handed to the execution engine (DataFusion) as SQL text.
//!
//! Snowflake and DataFusion disagree on identifiers: Snowflake upper-cases
//! unquoted identifiers, DataFusion (by default) lower-cases them. Instead of
//! translating rules at run time, the query is normalised once here so that
//! every identifier is canonical *and quoted*: `select a from t` becomes
//! `SELECT "A" AS "A" FROM "DB"."S"."T"`. The engine runs with identifier
//! normalisation off, so quoted names match exactly. Function names are the
//! exception: they are lower-cased, which is how DataFusion registers them.
//!
//! Every projected expression also gets an explicit alias carrying the name
//! Snowflake would give the column. A name repeated within one projection gets
//! a suffix the engine needs and [`column_name`] removes.

use crate::ctes::Ctes;
use crate::default_value::EngineExpr;
use crate::flatten;
use crate::functions;
use crate::getnextval;
use crate::limits::{self, Budget};
use crate::placeholder::{Placeholder, Positions};
use crate::print::sql_text;
use crate::source::{OnDemand, computed_name};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::walk::{Visit, VisitMut, visit_relations};
use snowmock_core::Ident as SfIdent;
use snowmock_core::SfType;
use snowmock_core::types::MAX_NUMBER_PRECISION;

use sqlparser::ast::{
    CaseWhen, CastKind, Cte, DataType, DateTimeField, DuplicateTreatment, ExactNumberInfo,
    ExcludeSelectItem, Expr, Fetch, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList,
    FunctionArguments, GroupByExpr, Ident, InTarget, JoinConstraint, JoinOperator, LambdaFunction,
    LimitClause, ObjectName, ObjectNamePart, Offset, OffsetRows, OneOrManyWithParens, OrderByExpr,
    OrderByKind, Query, RenameSelectItem, Select, SelectItem, SelectItemQualifiedWildcardKind,
    SetExpr, SetOperator, SetQuantifier, TableAlias, TableAliasColumnDef, TableFactor,
    TableWithJoins, TimezoneInfo, Top, TopQuantity, Values, Visitor, VisitorMut,
    WildcardAdditionalOptions, WindowFrameBound, WindowSpec, WindowType,
};

use crate::names::ObjName;

/// What `COLLATE` is planned as.
pub const COLLATE_FUNCTION: &str = "snowmock_collate";

/// `MAX_NUMBER_PRECISION` as a digit count.
const MAX_PRECISION: usize = MAX_NUMBER_PRECISION as usize;

/// Canonical and quoted: unquoted identifiers are upper-cased, then every
/// identifier is double-quoted so the engine matches it exactly.
pub(crate) fn canon_ident(id: &mut Ident) {
    if id.quote_style.is_none() {
        id.value = SfIdent::normalize(&id.value).as_str().to_string();
    }
    id.quote_style = Some('"');
}

fn canon_name(name: &mut ObjectName) {
    for part in &mut name.0 {
        if let ObjectNamePart::Identifier(id) = part {
            canon_ident(id);
        }
    }
}

/// Normalises the column names in the `USING` of each join in `tables`, which a
/// visitor doesn't get to see.
fn canon_using(tables: &mut TableWithJoins) {
    for join in &mut tables.joins {
        let (JoinOperator::Join(constraint)
        | JoinOperator::Inner(constraint)
        | JoinOperator::Left(constraint)
        | JoinOperator::LeftOuter(constraint)
        | JoinOperator::Right(constraint)
        | JoinOperator::RightOuter(constraint)
        | JoinOperator::FullOuter(constraint)
        | JoinOperator::LeftSemi(constraint)
        | JoinOperator::LeftAnti(constraint)
        | JoinOperator::RightSemi(constraint)
        | JoinOperator::RightAnti(constraint)
        | JoinOperator::AsOf { constraint, .. }) = &mut join.join_operator
        else {
            continue;
        };
        if let JoinConstraint::Using(columns) = constraint {
            columns.iter_mut().for_each(canon_name);
        }
    }
}

/// The column an item names when it is a column reference, also in
/// parentheses: Snowflake names `(a)` and `((t.a))` `A` (recorded in #149).
pub(crate) fn column_ref(expr: &Expr) -> Option<&Ident> {
    match expr {
        Expr::Identifier(id) => Some(id),
        Expr::CompoundIdentifier(ids) => ids.last(),
        Expr::Nested(inner) => column_ref(inner),
        _ => None,
    }
}

/// Whether Snowflake names `item` after its text: an unaliased expression
/// that is not a column reference.
fn named_by_text(item: &SelectItem) -> bool {
    matches!(item, SelectItem::UnnamedExpr(expr) if column_ref(expr).is_none())
}

/// Names a projected column the way Snowflake does: the alias, the column
/// name, or the item's `text` as written, upper-cased (see
/// [`computed_name`]). Without the text, the expression is reprinted.
fn output_name(item: &SelectItem, text: Option<&str>) -> Option<String> {
    let canon = |id: &Ident| {
        let mut id = id.clone();
        canon_ident(&mut id);
        id.value
    };
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(canon(alias)),
        SelectItem::UnnamedExpr(expr) => Some(match column_ref(expr) {
            Some(id) => canon(id),
            None => computed_name(&text.map_or_else(|| expr.to_string(), str::to_string)),
        }),
        _ => None,
    }
}

/// Normalises a lambda's parameters as its body's names are. The engine takes no
/// parameter with a type, so one that has a type is cast where it is read.
fn lambda_parameters(lambda: &mut LambdaFunction) {
    let parameters = match &mut lambda.params {
        OneOrManyWithParens::One(parameter) => std::slice::from_mut(parameter),
        OneOrManyWithParens::Many(parameters) => parameters.as_mut_slice(),
    };
    for parameter in parameters {
        canon_ident(&mut parameter.name);
        let Some(data_type) = parameter.data_type.take() else {
            continue;
        };
        let mut reads = TypedReads {
            name: parameter.name.value.clone(),
            data_type,
            hidden: 0,
        };
        let _ = VisitMut::visit(&mut *lambda.body, &mut reads);
    }
}

/// Casts what reads a lambda's typed parameter, which a lambda inside it that
/// has a parameter of the same name hides.
struct TypedReads {
    name: String,
    data_type: DataType,
    /// The lambdas around the current expression that hide the parameter.
    hidden: usize,
}

impl TypedReads {
    fn hides(&self, expr: &Expr) -> bool {
        let Expr::Lambda(lambda) = expr else {
            return false;
        };
        lambda.params.iter().any(|parameter| {
            let mut name = parameter.name.clone();
            canon_ident(&mut name);
            name.value == self.name
        })
    }
}

impl VisitorMut for TypedReads {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        self.hidden += usize::from(self.hides(expr));
        ControlFlow::Continue(())
    }

    /// After what is in it, so that the new cast isn't looked at again.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if self.hides(expr) {
            self.hidden -= 1;
        } else if let Expr::Identifier(id) = expr
            && self.hidden == 0
        {
            let mut read = id.clone();
            canon_ident(&mut read);
            if read.value == self.name {
                *expr = Expr::Cast {
                    kind: CastKind::Cast,
                    expr: Box::new(Expr::Identifier(read)),
                    data_type: self.data_type.clone(),
                    format: None,
                };
            }
        }
        ControlFlow::Continue(())
    }
}

/// Normalises identifiers in place and aliases every projected expression,
/// naming computed items from `source`, the statement text, when there is one.
struct Normalize<'a> {
    source: OnDemand<'a>,
    /// `VALUES` lists given a made-up alias so far; keeps the aliases apart.
    values_seen: usize,
    /// Whether the query reads staged files, so that `$1` is a column.
    staged: bool,
    /// Whether a call can be one of a function that the user made (`calls.rs`).
    calls: bool,
    /// Whether the next call is that of a table function.
    is_table: bool,
    decfloat: Decfloat,
}

/// What becomes of the casts to `DECFLOAT`.
#[derive(Clone, Copy, PartialEq)]
enum Decfloat {
    /// Written as the function that refuses them by the type of their argument.
    Refused,
    /// Left as casts, which the engine refuses for their type's name.
    Kept,
}

impl VisitorMut for Normalize<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if let Some(with) = &mut query.with {
            for cte in &mut with.cte_tables {
                canon_ident(&mut cte.alias.name);
                for col in &mut cte.alias.columns {
                    canon_ident(&mut col.name);
                }
                // Snowflake refuses a limit in a recursive term.
                if refers_to(&cte.query, &cte.alias.name) {
                    keep_tops(&mut cte.query.body);
                }
                if with.recursive && refers_to(&cte.query, &cte.alias.name) {
                    widen_anchor(&mut cte.query.body, &cte.alias, &self.source);
                    alias_itself(&mut cte.query.body, &cte.alias.name);
                }
            }
        }
        // Before a `TOP` makes a query of its branch, which has no columns to count.
        order_by_all(query);
        whole_row_counts(query);
        fetch_as_limit(query);
        top_as_limit(query);
        drop_plus_in_limits(query);
        minus_as_except(&mut query.body);
        alias_projection(&mut query.body, &self.source);
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        getnextval::from(&mut select.from);
        for from in &mut select.from {
            canon_using(from);
            flatten::joins(from);
            crate::calls::joins(from);
        }
        functions::refuse_row(select);
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &mut ObjectName) -> ControlFlow<()> {
        canon_name(relation);
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        // Before it is a list of values that wants its column named.
        crate::dual::factor(factor);
        // Before anything rewrites the values that it is named by.
        crate::pivot_values::name(factor);
        flatten::factor(factor);
        getnextval::factor(factor);
        if let TableFactor::NestedJoin {
            table_with_joins, ..
        } = factor
        {
            canon_using(table_with_joins);
            flatten::joins(table_with_joins);
            crate::calls::joins(table_with_joins);
        }
        name_values_columns(factor, &mut self.values_seen);
        if self.calls {
            crate::calls::mark_table(factor);
        }
        self.is_table = matches!(
            factor,
            TableFactor::TableFunction {
                expr: Expr::Function(_),
                ..
            }
        );
        if let TableFactor::Derived {
            lateral: true,
            subquery,
            ..
        } = factor
        {
            unname_sources(subquery);
        }
        let (TableFactor::Table { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }) = factor
        else {
            return ControlFlow::Continue(());
        };
        if let Some(alias) = alias {
            canon_ident(&mut alias.name);
            for col in &mut alias.columns {
                canon_ident(&mut col.name);
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        crate::session_functions::call_current_user(expr);
        path_access(expr);
        semi_structured_constant(expr);
        if self.decfloat == Decfloat::Refused {
            decfloat_cast(expr);
        }
        sized_cast(expr);
        if self.staged {
            crate::staged::field(expr);
        }
        // The engine's `unnest`, which Snowflake doesn't have, reads what `FLATTEN` became.
        if flatten::is_column(expr) {
            return ControlFlow::Continue(());
        }
        match expr {
            Expr::Identifier(id) => canon_ident(id),
            Expr::CompoundIdentifier(ids) => ids.iter_mut().for_each(canon_ident),
            Expr::Lambda(lambda) => lambda_parameters(lambda),
            Expr::Function(f) => {
                for part in &mut f.name.0 {
                    if let ObjectNamePart::Identifier(id) = part
                        && id.quote_style.is_none()
                    {
                        id.value = id.value.to_ascii_lowercase();
                    }
                }
                // Nor the columns in `f(* EXCLUDE …)`.
                if let FunctionArguments::List(list) = &mut f.args {
                    for arg in &mut list.args {
                        if let FunctionArg::Unnamed(FunctionArgExpr::WildcardWithOptions(o)) = arg {
                            canon_options(o);
                        }
                    }
                }
                // The visitor doesn't reach the name in `f(t.*)`.
                if let Some(crate::star::Star::Of(table)) = crate::star::of_object(f) {
                    canon_name(table);
                }
                let is_table = std::mem::take(&mut self.is_table);
                if crate::calls::is_marked(f) {
                    return ControlFlow::Continue(());
                }
                if is_table || !self.calls || !crate::calls::mark(f) {
                    functions::refuse_unknown(f);
                }
                functions::default_frame(f);
                functions::outer_null_treatment(f);
            }
            Expr::Like {
                escape_char,
                pattern,
                ..
            }
            | Expr::ILike {
                escape_char,
                pattern,
                ..
            } => functions::like_pattern(pattern, escape_char),
            Expr::Cast {
                kind,
                expr: inner,
                data_type,
                ..
            } => engine_cast(kind, inner, data_type),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if let Some(with) = &mut query.with {
            crate::cte_names::keep_clauses(with);
        }
        select_one_rows(&mut query.body);
        crate::distinct_order::rewrite(query);
        if let SetExpr::Values(values) = query.body.as_mut() {
            wrap_cells(values);
        }
        // Last: the others look for the literals.
        crate::literal_columns::items(&mut query.body);
        ControlFlow::Continue(())
    }

    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if let TableFactor::Derived { subquery, .. } = factor {
            crate::literal_columns::cells(&mut subquery.body);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        interval_marker(expr);
        between_intervals(expr);
        number_literal(expr);
        collation(expr);
        unary_plus(expr);
        unary_minus(expr);
        ceil_floor(expr);
        time_cast(expr);
        timestamp_cast(expr);
        timestamp_tz_cast(expr);
        semi_structured_cast(expr);
        uuid_cast(expr);
        crate::aggregates::rename(expr);
        if let Expr::Function(function) = expr {
            crate::literal_columns::argument(function);
        }
        array_unique_agg(expr);
        crate::aggregates::rewrite(expr);
        equal_null(expr);
        ignore_nulls(expr);
        decode_case(expr);
        case_marker(expr);
        functions::regexp_operator(expr);
        extract(expr);
        tuples_of_in(expr);
        // After what reads the operands as they are written.
        condition_marker(expr);
        // After its arguments, whose numbers are in their shortest form.
        if let Expr::Function(function) = expr {
            functions::digits_of_default(function);
        }
        ControlFlow::Continue(())
    }
}

/// `x COLLATE 'c'`, which the engine has no form of, as a call that says what
/// `x` may be: the planner knows its type.
fn collation(expr: &mut Expr) {
    if let Expr::Collate { expr: value, .. } = expr {
        *expr = call(COLLATE_FUNCTION, vec![value.as_ref().clone()]);
    }
}

/// Whether `expr` reads a sequence or a random number.
fn changes_each_time(expr: &Expr) -> bool {
    const RANDOM: [&str; 11] = [
        "random",
        "uniform",
        "zipf",
        "randstr",
        "normal",
        "uuid_string",
        "uuidv7",
        "seq1",
        "seq2",
        "seq4",
        "seq8",
    ];
    crate::walk::visit_expressions(expr, |e| {
        let changes = match e {
            Expr::Function(f) => RANDOM.contains(&f.name.to_string().to_ascii_lowercase().as_str()),
            Expr::CompoundIdentifier(ids) => ids
                .last()
                .is_some_and(|id| id.value.eq_ignore_ascii_case("nextval")),
            _ => false,
        };
        if changes {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// `x BETWEEN INTERVAL … AND …` as its two comparisons, which `snowmock-exec`
/// can read an interval in.
fn between_intervals(expr: &mut Expr) {
    let Expr::Between {
        expr: value,
        negated,
        low,
        high,
    } = expr
    else {
        return;
    };
    let is_interval = |e: &Expr| matches!(e, Expr::Function(f) if f.name.to_string() == INTERVAL);
    // The value is written twice, so it must give the same each time.
    if (!is_interval(low) && !is_interval(high)) || changes_each_time(value) {
        return;
    }
    let compare = |op, bound: &Expr| Expr::BinaryOp {
        left: value.clone(),
        op,
        right: Box::new(bound.clone()),
    };
    let both = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(compare(sqlparser::ast::BinaryOperator::GtEq, low)),
        op: sqlparser::ast::BinaryOperator::And,
        right: Box::new(compare(sqlparser::ast::BinaryOperator::LtEq, high)),
    }));
    *expr = if *negated {
        Expr::UnaryOp {
            op: sqlparser::ast::UnaryOperator::Not,
            expr: Box::new(both),
        }
    } else {
        both
    };
}

/// Writes an `INTERVAL` as `snowmock_interval(value, unit)`, which
/// `snowmock-exec` adds as Snowflake does (`interval.rs`) and refuses elsewhere. The
/// engine's own would lose the time of day beside a `DATE`.
fn interval_marker(expr: &mut Expr) {
    use sqlparser::ast::{UnaryOperator, Value};
    let text = |text: String| Expr::value(Value::SingleQuotedString(text));
    match expr {
        Expr::Interval(interval) => {
            let mut unit = interval
                .leading_field
                .as_ref()
                .map_or_else(String::new, ToString::to_string);
            if let Some(last) = &interval.last_field {
                unit = format!("{unit} TO {last}");
            }
            let value = std::mem::replace(interval.value.as_mut(), Expr::value(Value::Null));
            *expr = call(INTERVAL, vec![value, text(unit)]);
        }
        // What Snowflake does with one isn't recorded; the name of a unit that
        // there isn't makes it fail.
        Expr::Cast {
            expr: inner,
            data_type: DataType::Interval { .. },
            ..
        } => {
            let value = std::mem::replace(inner.as_mut(), Expr::value(Value::Null));
            *expr = call(INTERVAL, vec![value, text("CAST".to_string())]);
        }
        // `-INTERVAL '1' HOUR`; one without a unit can't be negated.
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: inner,
        } => {
            let Some([value, unit]) = marked(inner) else {
                return;
            };
            let (Expr::Value(value), Expr::Value(unit)) = (value, unit) else {
                return;
            };
            let (value, unit) = (text_of(&value.value), text_of(&unit.value));
            if unit.is_empty() {
                return;
            }
            let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
            let negated = if !digits.starts_with(|c: char| c.is_ascii_digit()) {
                // It fails as it is written.
                value.to_string()
            } else if value.starts_with('-') {
                digits.to_string()
            } else {
                format!("-{digits}")
            };
            *expr = call(INTERVAL, vec![text(negated), text(unit.to_string())]);
        }
        Expr::Function(function) => {
            if let Some(WindowType::WindowSpec(spec)) = &mut function.over {
                frame_intervals(spec);
            }
        }
        _ => {}
    }
}

const INTERVAL: &str = "snowmock_interval";

/// The arguments of an [`interval_marker`].
fn marked(expr: &Expr) -> Option<[&Expr; 2]> {
    let mut expr = expr;
    while let Expr::Nested(nested) = expr {
        expr = nested;
    }
    let Expr::Function(function) = expr else {
        return None;
    };
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    match list.args.as_slice() {
        [
            FunctionArg::Unnamed(FunctionArgExpr::Expr(value)),
            FunctionArg::Unnamed(FunctionArgExpr::Expr(unit)),
        ] if function.name.to_string() == INTERVAL => Some([value, unit]),
        _ => None,
    }
}

/// Gives the bounds of a window's frame their intervals back: those are the
/// engine's.
fn frame_intervals(spec: &mut WindowSpec) {
    let Some(frame) = &mut spec.window_frame else {
        return;
    };
    for bound in std::iter::once(&mut frame.start_bound).chain(&mut frame.end_bound) {
        let (WindowFrameBound::Preceding(Some(bound)) | WindowFrameBound::Following(Some(bound))) =
            bound
        else {
            continue;
        };
        if let Some([value, Expr::Value(unit)]) = marked(bound) {
            // The engine reads the unit in the text too.
            let mut value = value.clone();
            if let Expr::Value(value) = &mut value
                && let sqlparser::ast::Value::SingleQuotedString(text) = &mut value.value
            {
                *text = format!("{text} {}", text_of(&unit.value))
                    .trim_end()
                    .to_string();
                if let Some(engine) = crate::window_frames::engine_text(text) {
                    *text = engine;
                }
            }
            *bound.as_mut() = Expr::Interval(sqlparser::ast::Interval {
                value: Box::new(value),
                leading_field: None,
                leading_precision: None,
                last_field: None,
                fractional_seconds_precision: None,
            });
        }
    }
}

/// The text of a string constant, or nothing.
fn text_of(value: &sqlparser::ast::Value) -> &str {
    use sqlparser::ast::Value;
    match value {
        Value::SingleQuotedString(text) => text,
        Value::DollarQuotedString(dollar) => &dollar.value,
        _ => "",
    }
}

/// Takes the alias of a subquery that is all of the `FROM` of `query`, at any depth,
/// if no column is named with it. Below an alias in a `LATERAL` the engine loses the
/// columns that its correlated conditions read (#387), and the alias says nothing.
fn unname_sources(query: &mut Query) {
    let text = query.to_string().to_lowercase();
    let SetExpr::Select(select) = query.body.as_mut() else {
        return;
    };
    let [from] = select.from.as_mut_slice() else {
        return;
    };
    if !from.joins.is_empty() {
        return;
    }
    let TableFactor::Derived {
        lateral: false,
        subquery,
        alias,
        ..
    } = &mut from.relation
    else {
        return;
    };
    if !matches!(subquery.body.as_ref(), SetExpr::Select(_)) {
        return;
    }
    unname_sources(subquery);
    let unused = alias.as_ref().is_some_and(|alias| {
        let name = alias.name.value.to_lowercase();
        alias.columns.is_empty()
            && !text.contains(&format!("{name}."))
            // As a quoted name is printed.
            && !text.contains(&format!("{}\".", name.replace('"', "\"\"")))
    });
    if unused {
        *alias = None;
    }
}

/// A `VALUES` list used as a table names its columns `COLUMN1`, `COLUMN2`, …
/// in Snowflake; the engine uses the lower-case `column1`, which no quoted,
/// upper-cased reference would match. Give the list a column list of the
/// Snowflake names for the columns that the query's own list doesn't name. An alias the query didn't
/// write is made up (`$VALUES1`, `$VALUES2`, …), as the engine needs one to rename columns.
fn name_values_columns(factor: &mut TableFactor, seen: &mut usize) {
    let TableFactor::Derived {
        subquery, alias, ..
    } = factor
    else {
        return;
    };
    let SetExpr::Values(values) = subquery.body.as_ref() else {
        return;
    };
    let width = values.rows.first().map_or(0, |row| row.content.len());
    let named = alias.as_ref().map_or(0, |a| a.columns.len());
    let columns = (named + 1..=width).map(|n| TableAliasColumnDef::from_name(format!("COLUMN{n}")));
    if let Some(alias) = alias {
        alias.columns.extend(columns);
        return;
    }
    let columns = columns.collect();
    *seen += 1;
    *alias = Some(TableAlias {
        explicit: true,
        name: Ident::new(format!("$VALUES{seen}")),
        columns,
        at: None,
    });
}

/// Whether the value of a cell can have no length or scale of its own.
fn is_plain(cell: &Expr) -> bool {
    match cell {
        Expr::Value(value) => !matches!(value.value, sqlparser::ast::Value::Placeholder(_)),
        Expr::Nested(inner) | Expr::UnaryOp { expr: inner, .. } => is_plain(inner),
        Expr::BinaryOp { left, op, right } => {
            *op != sqlparser::ast::BinaryOperator::StringConcat && is_plain(left) && is_plain(right)
        }
        Expr::Cast {
            expr, data_type, ..
        } => {
            use sqlparser::ast::DataType;
            let bare = matches!(
                data_type,
                DataType::Int(_)
                    | DataType::Integer(_)
                    | DataType::BigInt(_)
                    | DataType::Decimal(_)
                    | DataType::Numeric(_)
                    | DataType::Float(_)
                    | DataType::Double(_)
                    | DataType::Boolean
                    | DataType::Date
            );
            bare && is_plain(expr)
        }
        _ => false,
    }
}

/// What the type of a cell is, as far as the text of a statement tells.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Number,
    /// A cast to `FLOAT`: a decimal beside it makes a `FLOAT` column (#934).
    Float,
    Text,
    Boolean,
    Date,
    Other,
}

/// The kind of a cell that [`is_plain`]; `None` for a `NULL`.
fn kind(cell: &Expr) -> Option<Kind> {
    use sqlparser::ast::{DataType, Value};
    Some(match cell {
        Expr::Value(value) => match value.value {
            Value::Null => return None,
            Value::Number(..) => Kind::Number,
            Value::Boolean(_) => Kind::Boolean,
            Value::SingleQuotedString(_) | Value::DollarQuotedString(_) => Kind::Text,
            _ => Kind::Other,
        },
        Expr::Nested(inner) | Expr::UnaryOp { expr: inner, .. } => return kind(inner),
        Expr::Cast { data_type, .. } => match data_type {
            DataType::Boolean => Kind::Boolean,
            DataType::Date => Kind::Date,
            DataType::Float(_) | DataType::Double(_) | DataType::DoublePrecision => Kind::Float,
            _ => Kind::Number,
        },
        Expr::BinaryOp { op, .. } => {
            use sqlparser::ast::BinaryOperator as Op;
            match op {
                Op::Plus | Op::Minus | Op::Multiply | Op::Divide | Op::Modulo => Kind::Number,
                _ => Kind::Other,
            }
        }
        _ => Kind::Other,
    })
}

/// How many lists have a number, see [`wrap_cells`].
static LISTS: AtomicU64 = AtomicU64::new(1);

/// The function around the cells of a `VALUES` list, see [`wrap_cells`].
pub const LIST_CELL: &str = "snowmock_list_cell";

/// The number in [`LIST_CELL`] for a cell of an `INSERT`'s own list, which is cast
/// to text around the function.
pub const OWN_CELL: i64 = 0;

/// Snowflake gives a column of a `VALUES` list one type that depends on all its
/// cells (recorded, #897), and the engine plans the list only if the cells agree
/// in the length or scale that snowmock records for them, and a literal has none
/// (#300). So in a list with several rows, the cells of each column whose cells
/// are of several kinds, or in which one can have a length or scale, go into a
/// function, with a number that stands for the column. The engine crate gives
/// them all one type with it.
fn wrap_cells(values: &mut sqlparser::ast::Values) {
    use sqlparser::ast::Value;
    let [first, _, ..] = values.rows.as_slice() else {
        return;
    };
    // The column of a query around the list.
    let is_column = |cell: &Expr| {
        matches!(cell, Expr::Identifier(_)) && crate::default_value::marked(cell).is_none()
    };
    let typed: Vec<bool> = (0..first.len())
        .map(|at| {
            let mut cells = values.rows.iter().filter_map(|row| row.get(at));
            let mut one = None;
            cells.any(|cell| {
                if is_column(cell) {
                    return false;
                }
                if !is_plain(cell) {
                    return true;
                }
                kind(cell).is_some_and(|kind| *one.get_or_insert(kind) != kind)
            })
        })
        .collect();
    if !typed.contains(&true) {
        return;
    }
    // Two lists of a statement, one of a view perhaps, need different numbers.
    let number = LISTS.fetch_add(1, Ordering::Relaxed) << 12;
    for row in &mut values.rows {
        for (at, cell) in row.iter_mut().enumerate() {
            if !typed.get(at).copied().unwrap_or(false) || is_column(cell) {
                continue;
            }
            let value = std::mem::replace(cell, Expr::value(Value::Null));
            let column = number + u64::try_from(at).unwrap_or(0);
            let column = Expr::value(Value::Number(column.to_string(), false));
            *cell = call(LIST_CELL, vec![value, column]);
        }
    }
}

/// The `VALUES` lists of one row with a subquery in a cell, in `body` and in
/// the branches of its set operations, as the `SELECT` of the row.
fn select_one_rows(body: &mut SetExpr) {
    match body {
        SetExpr::Values(values) => {
            if let Some(select) = one_row_select(values) {
                *body = select;
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            select_one_rows(left);
            select_one_rows(right);
        }
        _ => {}
    }
}

/// A `VALUES` list of one row with a subquery in a cell, as the `SELECT` of
/// that row: the engine can't run a subquery in a list, and Snowflake runs it
/// (recorded 2026-12-27). A list of several rows keeps its form, and fails with
/// `002014` when it is planned. So does one with the keyword `DEFAULT`, which
/// only a list can have, and one with an aggregate, a window function or a name
/// beside the subquery, which a `SELECT` could take and a list doesn't.
fn one_row_select(values: &sqlparser::ast::Values) -> Option<SetExpr> {
    let [row] = values.rows.as_slice() else {
        return None;
    };
    let mut subquery = false;
    for cell in &row.content {
        if crate::default_value::marked(cell).is_some() {
            return None;
        }
        // The cell without its subqueries, which have rules of their own.
        let mut own = cell.clone();
        let _: ControlFlow<()> = crate::walk::visit_expressions_mut(&mut own, |e| {
            if matches!(e, Expr::Subquery(_)) {
                subquery = true;
                *e = Expr::value(sqlparser::ast::Value::Null);
            }
            ControlFlow::Continue(())
        });
        let of_a_select = crate::walk::visit_expressions(&own, |e| match e {
            Expr::Function(f) if f.over.is_some() || crate::aliases::is_aggregate(f) => {
                ControlFlow::Break(())
            }
            Expr::Identifier(_) if names_column(e) => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        });
        if of_a_select.is_break() {
            return None;
        }
    }
    if !subquery {
        return None;
    }
    let mut query = crate::merge::template("SELECT 1").ok()?;
    let SetExpr::Select(select) = query.body.as_mut() else {
        return None;
    };
    select.projection = row
        .content
        .iter()
        .enumerate()
        .map(|(at, cell)| SelectItem::ExprWithAlias {
            expr: cell.clone(),
            alias: Ident::with_quote('"', format!("COLUMN{}", at + 1)),
        })
        .collect();
    Some(*query.body)
}

/// Whether the bare name can be a column: `COLUMN1`, which would be read as
/// the column of the cell before it.
fn names_column(expr: &Expr) -> bool {
    let Expr::Identifier(name) = expr else {
        return false;
    };
    let name = match name.quote_style {
        Some(_) => name.value.clone(),
        None => name.value.to_ascii_uppercase(),
    };
    name.strip_prefix("COLUMN")
        .is_some_and(|n| n.parse::<usize>().is_ok())
}

/// Writes a tuple of an `IN` that begins with an expression as the function
/// that the engine makes of a tuple: its parser takes one only if it begins
/// with a name or a literal (#920).
fn tuples_of_in(expr: &mut Expr) {
    let Expr::In { expr, target, .. } = expr else {
        return;
    };
    match target {
        InTarget::List(list) if matches!(**expr, Expr::Tuple(_)) => {
            tuple_call(expr);
            list.iter_mut().for_each(tuple_call);
        }
        InTarget::Subquery(query) => tuple_of_subquery(expr, query),
        _ => {}
    }
}

/// Whether the engine takes `parts` as a tuple.
fn engine_takes(parts: &[Expr]) -> bool {
    matches!(
        parts.first(),
        None | Some(Expr::Identifier(_) | Expr::Value(_) | Expr::CompoundIdentifier(_))
    )
}

fn tuple_call(expr: &mut Expr) {
    let Expr::Tuple(parts) = expr else {
        return;
    };
    if !engine_takes(parts) {
        *expr = call("struct", std::mem::take(parts));
    }
}

/// The engine compares a subquery of several columns only with a tuple that it
/// takes as written, so one that begins with an expression gets a constant
/// first part, and the subquery the same first column.
fn tuple_of_subquery(expr: &mut Expr, query: &mut Query) {
    let Expr::Tuple(parts) = expr else {
        return;
    };
    let SetExpr::Select(select) = query.body.as_mut() else {
        return;
    };
    // A column's number would mean another column.
    let numbered = |e: &Expr| match e {
        Expr::Value(_) => true,
        Expr::Rollup(sets) | Expr::Cube(sets) | Expr::GroupingSets(sets) => {
            sets.iter().flatten().any(|e| matches!(e, Expr::Value(_)))
        }
        _ => false,
    };
    // `ALL` would group by the constant, so no input would give no row.
    let by_number = match &select.group_by {
        GroupByExpr::Expressions(groups, _) => groups.iter().any(numbered),
        GroupByExpr::All(_) => true,
    };
    if engine_takes(parts) || by_number || query.order_by.is_some() {
        return;
    }
    let one = || Expr::value(sqlparser::ast::Value::Number("1".into(), false));
    parts.insert(0, one());
    select.projection.insert(0, SelectItem::UnnamedExpr(one()));
}

/// The value in a cell that [`wrap_cells`] put into its function; any other cell
/// as it is.
pub(crate) fn cell_value(cell: &Expr) -> &Expr {
    if let Expr::Function(function) = cell
        && let [part] = function.name.0.as_slice()
        && part.as_ident().is_some_and(|name| name.value == LIST_CELL)
        && let FunctionArguments::List(list) = &function.args
        && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(value))) = list.args.first()
    {
        return value;
    }
    cell
}

/// Puts `value` in the place of [`cell_value`].
pub(crate) fn set_cell_value(cell: &mut Expr, value: Expr) {
    let wrapped = !std::ptr::eq(cell_value(cell), cell);
    if wrapped
        && let Expr::Function(function) = cell
        && let FunctionArguments::List(list) = &mut function.args
        && let Some(first) = list.args.first_mut()
    {
        *first = FunctionArg::Unnamed(FunctionArgExpr::Expr(value));
    } else {
        *cell = value;
    }
}

fn unsigned(text: &str) -> &str {
    text.strip_prefix(['-', '+']).unwrap_or(text)
}

/// Whether a string constant is just a number, but one with more digits than a
/// `NUMBER` has.
#[must_use]
pub fn is_long_number(text: &str) -> bool {
    is_number(unsigned(text)) && canonical_number(unsigned(text)).is_none()
}

/// The digits and the decimal places of the number that a string constant is:
/// `'1.50'` is a `NUMBER(2,1)`. `None` for a string that isn't just a number,
/// or for one that [`is_long_number`].
#[must_use]
pub fn number_in_text(text: &str) -> Option<(u8, u8)> {
    let (digits, scale) = canonical_number(unsigned(text))?;
    let precision = digits.len().max(if scale > 0 { scale + 1 } else { 1 });
    let precision = precision.min(MAX_PRECISION);
    Some((u8::try_from(precision).ok()?, u8::try_from(scale).ok()?))
}

/// A number literal as Snowflake types it: the smallest `NUMBER(p,s)` that
/// holds its value, so `1.50` is `NUMBER(2,1)`, `1e2` is `NUMBER(3,0)` and
/// `0.5` is `NUMBER(2,1)`. The engine reads a number with a point as a
/// `DECIMAL` of the digits written, so the literal is rewritten in its
/// shortest form (`1.5`, `100`); a fraction under one also gets a cast, as
/// the engine doesn't count the zero before the point. A number with more
/// than 38 digits is a `DOUBLE`.
///
/// It runs after the expression's children are visited: the cast it adds
/// holds a literal that would otherwise be visited again.
fn number_literal(expr: &mut Expr) {
    let Expr::Value(value) = expr else {
        return;
    };
    let sqlparser::ast::Value::Number(text, long) = &mut value.value else {
        return;
    };
    let Some((digits, scale)) = canonical_number(text) else {
        if is_number(text) {
            let source = sqlparser::ast::Value::SingleQuotedString(text.clone());
            *expr = Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(Expr::value(source)),
                data_type: DataType::Double(ExactNumberInfo::None),
                format: None,
            };
        }
        return;
    };
    let whole = digits.len().saturating_sub(scale);
    *text = if scale == 0 {
        digits
    } else if whole == 0 {
        format!("0.{digits:0>scale$}")
    } else {
        format!("{}.{}", &digits[..whole], &digits[whole..])
    };
    if whole == 0
        && let (Ok(s), Ok(p)) = (i64::try_from(scale), u64::try_from(scale + 1))
        && (1..i64::from(MAX_NUMBER_PRECISION)).contains(&s)
    {
        let literal = Expr::value(sqlparser::ast::Value::Number(text.clone(), *long));
        *expr = Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(literal),
            data_type: DataType::Decimal(ExactNumberInfo::PrecisionAndScale(p, s)),
            format: None,
        };
    }
}

/// Whether `text` is a number: digits with an optional point and exponent.
fn is_number(text: &str) -> bool {
    let mantissa = text.split(['e', 'E']).next().unwrap_or_default();
    let exponent = text.split_once(['e', 'E']).map(|(_, e)| e);
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    !(whole.is_empty() && fraction.is_empty())
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
        && exponent.is_none_or(|e| e.parse::<i32>().is_ok())
}

/// `text` (`007.10`, `1.5e3`) as the digits of its value, without leading
/// zeros or trailing zeros after the point, and the number of those digits
/// after the point: `("71", 1)`, `("1500", 0)`. `None` unless `text` is a
/// number of at most 38 digits.
pub(crate) fn canonical_number(text: &str) -> Option<(String, usize)> {
    if !is_number(text) {
        return None;
    }
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i64>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = format!("{whole}{fraction}");
    let mut scale = i64::try_from(fraction.len()).ok()? - exponent;
    while scale > 0 && digits.ends_with('0') {
        digits.pop();
        scale -= 1;
    }
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(("0".into(), 0));
    }
    let mut digits = digits.to_string();
    if scale < 0 {
        digits.push_str(
            &"0".repeat(
                usize::try_from(-scale)
                    .ok()
                    .filter(|n| *n <= MAX_PRECISION)?,
            ),
        );
        scale = 0;
    }
    let scale = usize::try_from(scale).ok()?;
    (digits.len().max(scale) <= MAX_PRECISION).then_some((digits, scale))
}

/// A cast as the engine runs it. Snowflake's fixed-point types (`NUMBER`,
/// `DECIMAL` without arguments, `INT` and the other integer names) all mean
/// `NUMBER(p,s)`, `(38,0)` by default: a cast to one rounds half away from
/// zero and fails on a value with too many digits. The engine knows no
/// `NUMBER`, reads `DECIMAL` as `(38,10)` and truncates when it casts to an
/// integer, so each becomes the engine's `DECIMAL(p,s)`, the type tables store
/// numbers as. An integer name then casts on to the engine's 64-bit integer,
/// which its string functions take where they don't take a `DECIMAL`.
///
/// `FLOAT` and its synonyms are 64-bit in Snowflake, where the engine reads
/// `FLOAT` and `REAL` as 32-bit; each becomes `DOUBLE`.
fn engine_cast(kind: &CastKind, inner: &mut Box<Expr>, data_type: &mut DataType) {
    let text = data_type.to_string();
    let name = text.split('(').next().unwrap_or_default().trim();
    let integer = matches!(
        name.to_ascii_uppercase().as_str(),
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT"
    );
    match crate::types::sf_type(&text) {
        Ok(SfType::Number { precision, scale }) => {
            let decimal = DataType::Decimal(ExactNumberInfo::PrecisionAndScale(
                u64::from(precision),
                i64::from(scale),
            ));
            if integer {
                let kind = match kind {
                    CastKind::TryCast | CastKind::SafeCast => kind.clone(),
                    CastKind::Cast | CastKind::DoubleColon => CastKind::Cast,
                };
                let source =
                    std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
                **inner = Expr::Cast {
                    kind,
                    expr: Box::new(source),
                    data_type: decimal,
                    format: None,
                };
                *data_type = DataType::BigInt(None);
            } else {
                *data_type = decimal;
            }
        }
        Ok(SfType::Float) => *data_type = DataType::Double(ExactNumberInfo::None),
        _ => {}
    }
}

/// The length of a cast to `VARCHAR` (or `STRING`, `TEXT`) written without
/// one. A table column declared that way is `VARCHAR(16777216)`.
pub const CAST_VARCHAR_LENGTH: u32 = 134_217_728;

/// The length of a cast to `BINARY` written without one. A table column
/// declared that way is `BINARY(8388608)`.
pub const CAST_BINARY_LENGTH: u32 = 67_108_864;

/// Whether `data_type` is `DECFLOAT`, with no precision or the only one it has.
fn is_decfloat(data_type: &DataType) -> bool {
    let name = data_type.to_string().to_ascii_uppercase().replace(' ', "");
    name == "DECFLOAT" || name == "DECFLOAT(38)"
}

/// Whether some query of `query` sorts by a cast to `DECFLOAT`. The engine drops the
/// `ORDER BY` of a subquery without asking for its types, so a function there would let
/// run what fails: such a statement keeps its casts, which the engine refuses.
fn sorts_by_decfloat(query: &Query) -> bool {
    struct Sorts;
    impl Visitor for Sorts {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            let Some(order_by) = &query.order_by else {
                return ControlFlow::Continue(());
            };
            crate::walk::visit_expressions(order_by, |expr| match expr {
                Expr::Cast { data_type, .. } if is_decfloat(data_type) => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            })
        }
    }
    Visit::visit(query, &mut Sorts).is_break()
}

/// A cast to `DECFLOAT`, which the engine has no type for, as the function that refuses it
/// by the type of its argument (#1819).
fn decfloat_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        ..
    } = expr
    else {
        return;
    };
    if !is_decfloat(data_type) {
        return;
    }
    let function = match kind {
        CastKind::TryCast | CastKind::SafeCast => "snowmock_try_cast_decfloat",
        CastKind::Cast | CastKind::DoubleColon => "snowmock_cast_decfloat",
    };
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    *expr = call(function, vec![source]);
}

/// A cast to a string or binary type, as the engine function that keeps its
/// length (`snowmock_cast_varchar(x, n, try)`, `snowmock_cast_binary(…)`): the
/// engine's own casts to text and bytes have none. `CHAR` without a length is
/// `CHAR(1)`.
fn sized_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        ..
    } = expr
    else {
        return;
    };
    let text = data_type.to_string();
    let (function, length) = match crate::types::sf_type(&text) {
        Ok(SfType::Varchar { length }) if text.contains('(') => ("snowmock_cast_varchar", length),
        Ok(SfType::Varchar { length: 1 }) => ("snowmock_cast_varchar", 1),
        Ok(SfType::Varchar { .. }) => ("snowmock_cast_varchar", CAST_VARCHAR_LENGTH),
        Ok(SfType::Binary { length }) if text.contains('(') => ("snowmock_cast_binary", length),
        Ok(SfType::Binary { .. }) => ("snowmock_cast_binary", CAST_BINARY_LENGTH),
        _ => return,
    };
    let try_ = matches!(kind, CastKind::TryCast | CastKind::SafeCast);
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    *expr = call(
        function,
        vec![
            source,
            Expr::value(sqlparser::ast::Value::Number(length.to_string(), false)),
            Expr::value(sqlparser::ast::Value::Boolean(try_)),
        ],
    );
}

/// A cast to `TIME(n)` (`TIME` is `TIME(9)`), as the engine's cast to `TIME`
/// inside `snowmock_time_scale(…, n)`, which cuts the value to `n` digits and
/// gives the result that scale: the engine's `TIME` has none.
///
/// It runs after the expression's children are visited, so the cast it adds
/// is not rewritten again.
fn time_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        format,
    } = expr
    else {
        return;
    };
    let Ok(SfType::Time { scale }) = crate::types::sf_type(&data_type.to_string()) else {
        return;
    };
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    let cast = Expr::Cast {
        kind: kind.clone(),
        expr: Box::new(source),
        data_type: DataType::Time(None, TimezoneInfo::None),
        format: format.take(),
    };
    *expr = call(
        "snowmock_time_scale",
        vec![
            cast,
            Expr::value(sqlparser::ast::Value::Number(scale.to_string(), false)),
        ],
    );
}

/// A cast to `TIMESTAMP_NTZ(n)` or `TIMESTAMP_LTZ(n)` (`TIMESTAMP` is
/// `TIMESTAMP_NTZ(9)`, a type without a scale is `(9)`), as the engine's cast
/// to `TIMESTAMP` inside `snowmock_timestamp_scale(…, n, ltz)`, which cuts the
/// value to `n` digits and gives the result its scale and zone: the engine
/// does not read Snowflake's spellings and has no scale. A cast to
/// `TIMESTAMP_LTZ` has `snowmock_to_ltz` (or `snowmock_try_to_ltz`) inside
/// instead, which reads the value in the session zone. `TIMESTAMP_TZ` is
/// rewritten by [`timestamp_tz_cast`].
///
/// It runs after the expression's children are visited, so the cast it adds
/// is not rewritten again.
fn timestamp_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        format,
    } = expr
    else {
        return;
    };
    let (scale, ltz) = match crate::types::sf_type(&data_type.to_string()) {
        Ok(SfType::TimestampNtz { scale }) => (scale, false),
        Ok(SfType::TimestampLtz { scale }) => (scale, true),
        _ => return,
    };
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    // A zoneless value is read as a wall clock in the session zone, which the
    // engine's cast doesn't know, and a string's offset is lost in it.
    let cast = if ltz && format.is_none() {
        let function = match kind {
            CastKind::TryCast | CastKind::SafeCast => "snowmock_try_to_ltz",
            CastKind::Cast | CastKind::DoubleColon => "snowmock_to_ltz",
        };
        call(function, vec![source])
    } else {
        Expr::Cast {
            kind: kind.clone(),
            expr: Box::new(source),
            data_type: DataType::Timestamp(None, TimezoneInfo::None),
            format: format.take(),
        }
    };
    *expr = call(
        "snowmock_timestamp_scale",
        vec![
            cast,
            Expr::value(sqlparser::ast::Value::Number(scale.to_string(), false)),
            Expr::value(sqlparser::ast::Value::Boolean(ltz)),
        ],
    );
}

/// A cast to `TIMESTAMP_TZ(n)` (`TIMESTAMP_TZ` is `(9)`), as the engine
/// function `snowmock_timestamp_tz(x, n, try)`: the engine's own cast to a
/// timestamp drops an offset, so the function reads the source itself, keeps
/// the offset and cuts the value to `n` digits.
///
/// It runs after the expression's children are visited, so a cast inside it
/// has already been rewritten.
fn timestamp_tz_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        ..
    } = expr
    else {
        return;
    };
    let Ok(SfType::TimestampTz { scale }) = crate::types::sf_type(&data_type.to_string()) else {
        return;
    };
    let try_ = matches!(kind, CastKind::TryCast | CastKind::SafeCast);
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    *expr = call(
        "snowmock_timestamp_tz",
        vec![
            source,
            Expr::value(sqlparser::ast::Value::Number(scale.to_string(), false)),
            Expr::value(sqlparser::ast::Value::Boolean(try_)),
        ],
    );
}

/// A path into a semi-structured value (`v:a.b`, `v['a']`, `v[0]`), as nested
/// calls of the engine function `get`, one for each step: `get(get(v, 'a'), 'b')`.
///
/// It runs before the expression's children are visited: a key keeps the case
/// it is written in, where a name would be put in canonical form, and the
/// calls it makes are visited like any others. A step that is neither a key
/// nor one subscript (a slice) is left to fail in the engine.
fn path_access(expr: &mut Expr) {
    use sqlparser::ast::{AccessExpr, JsonPathElem, Subscript};
    let text = |key: &str| Expr::value(sqlparser::ast::Value::SingleQuotedString(key.into()));
    let keys: Vec<Expr> = match expr {
        Expr::JsonAccess { path, .. } => {
            let keys: Option<Vec<Expr>> = path
                .path
                .iter()
                .map(|step| match step {
                    JsonPathElem::Dot { key, .. } => Some(text(key)),
                    JsonPathElem::Bracket { key } => Some(key.clone()),
                    JsonPathElem::ColonBracket { .. } => None,
                })
                .collect();
            keys.unwrap_or_default()
        }
        Expr::CompoundFieldAccess { root, access_chain } => {
            // `t.v[0]`: the names before the first subscript are the column's
            // qualifiers. A path has no dot before its first colon or bracket.
            let names = access_chain
                .iter()
                .take_while(|step| matches!(step, AccessExpr::Dot(Expr::Identifier(_))))
                .count();
            if !matches!(access_chain.get(names), Some(AccessExpr::Subscript(_))) {
                return;
            }
            if names > 0 {
                let Expr::Identifier(first) = root.as_ref() else {
                    return;
                };
                let mut column = vec![first.clone()];
                for step in access_chain.drain(..names) {
                    if let AccessExpr::Dot(Expr::Identifier(name)) = step {
                        column.push(name);
                    }
                }
                **root = Expr::CompoundIdentifier(column);
            }
            let keys: Option<Vec<Expr>> = access_chain
                .iter()
                .map(|step| match step {
                    AccessExpr::Subscript(Subscript::Index { index }) => Some(index.clone()),
                    AccessExpr::Dot(Expr::Identifier(name)) => Some(text(&name.value)),
                    _ => None,
                })
                .collect();
            keys.unwrap_or_default()
        }
        _ => return,
    };
    if keys.is_empty() {
        return;
    }
    let (Expr::JsonAccess { value: root, .. } | Expr::CompoundFieldAccess { root, .. }) = expr
    else {
        return;
    };
    let mut value = std::mem::replace(&mut **root, Expr::value(sqlparser::ast::Value::Null));
    for key in keys {
        value = call("get", vec![value, key]);
    }
    *expr = value;
}

/// `[a, b]` and `{'k': a}` as the calls that make the same values,
/// `array_construct(a, b)` and `object_construct('k', a)`.
fn semi_structured_constant(expr: &mut Expr) {
    let new = match expr {
        Expr::Array(array) if !array.named => {
            call("array_construct", std::mem::take(&mut array.elem))
        }
        Expr::Dictionary(fields) if fields.iter().all(|f| f.key.quote_style == Some('\'')) => {
            let args = std::mem::take(fields).into_iter().flat_map(|field| {
                let key = sqlparser::ast::Value::SingleQuotedString(field.key.value);
                [Expr::value(key), *field.value]
            });
            call("object_construct", args.collect())
        }
        _ => return,
    };
    *expr = new;
}

/// The name that `ARRAY_UNIQUE_AGG` gets: the engine's `array_agg` in capitals,
/// which tells it from one of the statement's own, whose names are in lower case
/// by now. A `PIVOT` takes the one and not the other.
pub(crate) const UNIQUE_AGG: &str = "ARRAY_AGG";

/// `ARRAY_UNIQUE_AGG(x)` is `ARRAY_AGG(DISTINCT x)`. With a `DISTINCT` written it is
/// that under the name of the statement's own `array_agg`, which a `PIVOT` takes not, as
/// Snowflake takes no such `PIVOT`. It is left as it was before an order, a frame or a
/// `WITHIN GROUP`, which Snowflake refuses (recorded 2027-01-01, #1716).
fn array_unique_agg(expr: &mut Expr) {
    let Expr::Function(f) = expr else {
        return;
    };
    let ordered = !f.within_group.is_empty()
        || match &f.over {
            None => false,
            Some(WindowType::WindowSpec(spec)) => {
                !spec.order_by.is_empty() || spec.window_frame.is_some()
            }
            Some(WindowType::NamedWindow(_)) => true,
        };
    if let [ObjectNamePart::Identifier(name)] = f.name.0.as_mut_slice()
        && name.value == "array_unique_agg"
        && let FunctionArguments::List(list) = &mut f.args
    {
        match list.duplicate_treatment {
            None => name.value = UNIQUE_AGG.into(),
            Some(DuplicateTreatment::Distinct) if !ordered => name.value = "array_agg".into(),
            _ => return,
        }
        list.duplicate_treatment = Some(DuplicateTreatment::Distinct);
    }
}

/// A cast to `VARIANT`, `OBJECT` or `ARRAY`, as the engine function that makes
/// one (`to_variant`, `to_object`, `to_array`): the engine has no such types
/// to cast to. A `TRY_CAST` is `snowmock_try_to_semi(x, type)`, which the engine
/// resolves by the type of `x`.
fn semi_structured_cast(expr: &mut Expr) {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        ..
    } = expr
    else {
        return;
    };
    let (function, name) = match crate::types::sf_type(&data_type.to_string()) {
        Ok(SfType::Variant) => ("to_variant", "VARIANT"),
        Ok(SfType::Object) => ("to_object", "OBJECT"),
        Ok(SfType::Array) => ("to_array", "ARRAY"),
        _ => return,
    };
    let tries = matches!(kind, CastKind::TryCast | CastKind::SafeCast);
    let source = std::mem::replace(&mut **inner, Expr::value(sqlparser::ast::Value::Null));
    *expr = if tries {
        let name = Expr::value(sqlparser::ast::Value::SingleQuotedString(name.into()));
        call("snowmock_try_to_semi", vec![source, name])
    } else {
        call(function, vec![source])
    };
}

/// A cast to `UUID`, also written `UUID '…'`, as the engine function that makes
/// one: the engine has no such type.
fn uuid_cast(expr: &mut Expr) {
    use sqlparser::ast::TypedString;
    let is_uuid =
        |ty: &DataType| matches!(crate::types::sf_type(&ty.to_string()), Ok(SfType::Uuid));
    let (function, source) = match expr {
        Expr::Cast {
            kind,
            expr: inner,
            data_type,
            ..
        } if is_uuid(data_type) => {
            let function = match kind {
                CastKind::TryCast | CastKind::SafeCast => "snowmock_try_uuid",
                CastKind::Cast | CastKind::DoubleColon => "snowmock_uuid",
            };
            let null = Expr::value(sqlparser::ast::Value::Null);
            (function, std::mem::replace(&mut **inner, null))
        }
        Expr::TypedString(TypedString {
            data_type, value, ..
        }) if is_uuid(data_type) => ("snowmock_uuid", Expr::Value(value.clone())),
        _ => return,
    };
    *expr = call(function, vec![source]);
}

/// A row count of `LIMIT`, `OFFSET` or `FETCH` as Snowflake reads it (recorded
/// 2026-12-26): a fraction is cut off, and an empty text is no count, as NULL.
fn whole_row_counts(query: &mut Query) {
    use sqlparser::ast::Value;
    fn whole(expr: &mut Expr) {
        let Expr::Value(count) = expr else {
            return;
        };
        match &count.value {
            Value::SingleQuotedString(text) if text.is_empty() => count.value = Value::Null,
            Value::DollarQuotedString(text) if text.value.is_empty() => count.value = Value::Null,
            Value::Number(digits, long) => {
                let digits = digits.clone();
                if digits.contains(['.', 'e', 'E'])
                    && let Ok(number) = digits.parse::<f64>()
                    && let Ok(cut) = format!("{:.0}", number.trunc()).parse()
                {
                    count.value = Value::Number(cut, *long);
                }
            }
            _ => {}
        }
    }
    if let Some(quantity) = query.fetch.as_mut().and_then(|f| f.quantity.as_mut()) {
        whole(quantity);
    }
    if let Some(LimitClause::LimitOffset { limit, offset, .. }) = &mut query.limit_clause {
        limit.iter_mut().for_each(whole);
        if let Some(offset) = offset {
            whole(&mut offset.value);
        }
    }
}

/// Writes `FETCH n` as the `LIMIT n` of its query, which the engine reads;
/// `FETCH NULL` is no limit. A `FETCH` without a count (a syntax error on
/// Snowflake), with anything but a number, or beside a `LIMIT` stays, and the
/// engine refuses it.
fn fetch_as_limit(query: &mut Query) {
    use sqlparser::ast::Value;
    let Some(Fetch {
        quantity: Some(Expr::Value(count)),
        percent: false,
        with_ties: false,
    }) = &query.fetch
    else {
        return;
    };
    let limit = match &count.value {
        Value::Number(..) => Some(Expr::Value(count.clone())),
        Value::Null => None,
        _ => return,
    };
    let offset = match &query.limit_clause {
        None => None,
        Some(LimitClause::LimitOffset {
            limit: None,
            offset,
            ..
        }) => offset.clone(),
        Some(_) => return,
    };
    query.fetch = None;
    query.limit_clause = Some(LimitClause::LimitOffset {
        limit,
        offset: offset.map(|offset| Offset {
            rows: OffsetRows::None,
            ..offset
        }),
        limit_by: Vec::new(),
    });
}

/// Writes `SELECT TOP n` as the `LIMIT n` of its query, which the engine reads.
/// A branch of a set operation becomes a query of its own for it. A `TOP` with
/// anything but a number stays, and so does one beside a `LIMIT` or a `FETCH`:
/// the engine refuses them, as Snowflake does.
fn top_as_limit(query: &mut Query) {
    if let SetExpr::Select(select) = query.body.as_mut() {
        if query.limit_clause.is_none()
            && query.fetch.is_none()
            && let Some(limit) = taken_top(select)
        {
            query.limit_clause = Some(LimitClause::LimitOffset {
                limit: Some(limit),
                offset: None,
                limit_by: Vec::new(),
            });
        }
        return;
    }
    branch_tops(&mut query.body);
}

/// [`top_as_limit`] for the branches of set operations in `body`.
fn branch_tops(body: &mut SetExpr) {
    let SetExpr::SetOperation { left, right, .. } = body else {
        return;
    };
    for branch in [left, right] {
        let SetExpr::Select(select) = branch.as_mut() else {
            branch_tops(branch);
            continue;
        };
        let Some(limit) = taken_top(select) else {
            continue;
        };
        let body = std::mem::replace(branch.as_mut(), SetExpr::Values(no_rows()));
        **branch = SetExpr::Query(Box::new(Query {
            with: None,
            body: Box::new(body),
            order_by: None,
            limit_clause: Some(LimitClause::LimitOffset {
                limit: Some(limit),
                offset: None,
                limit_by: Vec::new(),
            }),
            fetch: None,
            locks: Vec::new(),
            for_clause: None,
            settings: None,
            format_clause: None,
            pipe_operators: Vec::new(),
        }));
    }
}

/// Writes the `TOP`s of set operations in `body` so that [`top_as_limit`]
/// leaves them, for the engine to refuse.
fn keep_tops(body: &mut SetExpr) {
    let SetExpr::SetOperation { left, right, .. } = body else {
        return;
    };
    for branch in [left, right] {
        let SetExpr::Select(select) = branch.as_mut() else {
            keep_tops(branch);
            continue;
        };
        if let Some(top) = &mut select.top
            && let Some(TopQuantity::Constant(n)) = top.quantity
        {
            let number = sqlparser::ast::Value::Number(n.to_string(), false);
            top.quantity = Some(TopQuantity::Expr(Expr::value(number)));
        }
    }
}

/// The number of a `TOP n`, which is taken out of `select`.
fn taken_top(select: &mut Select) -> Option<Expr> {
    let Some(Top {
        quantity: Some(TopQuantity::Constant(n)),
        percent: false,
        with_ties: false,
    }) = select.top
    else {
        return None;
    };
    select.top = None;
    Some(Expr::value(sqlparser::ast::Value::Number(
        n.to_string(),
        false,
    )))
}

/// A `VALUES` without rows, to stand where a body is moved from.
fn no_rows() -> Values {
    Values {
        explicit_row: false,
        value_keyword: false,
        rows: Vec::new(),
    }
}

/// Writes `MINUS` as `EXCEPT`, which is what it is, for the engine.
fn minus_as_except(body: &mut SetExpr) {
    if let SetExpr::SetOperation {
        op, left, right, ..
    } = body
    {
        if *op == SetOperator::Minus {
            *op = SetOperator::Except;
        }
        minus_as_except(left);
        minus_as_except(right);
    }
}

/// `ORDER BY ALL` sorts by every column, in the order selected. The engine's
/// parser reads `ALL` there as a name, so the columns are numbered here. With a
/// `*` their number isn't known yet: the clause stays, for `order_by_all.rs` in
/// `snowmock-exec`.
fn order_by_all(query: &mut Query) {
    let Some(order_by) = &mut query.order_by else {
        return;
    };
    let OrderByKind::All(options) = &order_by.kind else {
        return;
    };
    let mut first = query.body.as_ref();
    while let SetExpr::SetOperation {
        left,
        set_quantifier,
        ..
    } = first
    {
        // The result of `BY NAME` also has the columns that only a later branch
        // names, which the first branch doesn't count.
        if is_by_name(*set_quantifier) {
            return;
        }
        first = left;
    }
    let SetExpr::Select(select) = first else {
        return;
    };
    let named = |item: &SelectItem| {
        matches!(
            item,
            SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. }
        )
    };
    if !select.projection.iter().all(named) {
        return;
    }
    let column = |position: usize| OrderByExpr {
        expr: Expr::value(sqlparser::ast::Value::Number(position.to_string(), false)),
        options: options.clone(),
        with_fill: None,
    };
    order_by.kind = OrderByKind::Expressions((1..=select.projection.len()).map(column).collect());
}

/// A `+` before a `LIMIT` or `OFFSET` count is dropped before [`unary_plus`]
/// sees it: the engine needs an integer there, and `snowmock_plus` gives a
/// `DECIMAL`. (Snowflake itself rejects such a sign with a syntax error.)
fn drop_plus_in_limits(query: &mut Query) {
    use sqlparser::ast::UnaryOperator;
    fn strip(expr: &mut Expr) {
        while let Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr: inner,
        } = expr
        {
            let inner = std::mem::replace(
                inner.as_mut(),
                Expr::Value(sqlparser::ast::Value::Null.into()),
            );
            *expr = inner;
        }
    }
    match &mut query.limit_clause {
        Some(LimitClause::LimitOffset { limit, offset, .. }) => {
            if let Some(limit) = limit {
                strip(limit);
            }
            if let Some(offset) = offset {
                strip(&mut offset.value);
            }
        }
        Some(LimitClause::OffsetCommaLimit { offset, limit }) => {
            strip(offset);
            strip(limit);
        }
        None => {}
    }
}

/// `+x` as `snowmock_plus(x)`: the engine drops a unary plus, but Snowflake
/// types the result one digit wider, as `ABS` does (`+5` is `NUMBER(2,0)`).
fn unary_plus(expr: &mut Expr) {
    if let Expr::UnaryOp {
        op: sqlparser::ast::UnaryOperator::Plus,
        expr: inner,
    } = expr
    {
        let inner = std::mem::replace(
            inner.as_mut(),
            Expr::Value(sqlparser::ast::Value::Null.into()),
        );
        *expr = call("snowmock_plus", vec![inner]);
    }
}

/// `-x` as `snowmock_neg(x)` for anything but a literal: the engine refuses a
/// minus over a string, which Snowflake reads as a `FLOAT` (#268). A literal
/// (`-5`, `-(2.50)`, `-'1'`) and a stack of signs keep the engine's own
/// handling, and the number literal types and the `001005` check apply.
fn unary_minus(expr: &mut Expr) {
    fn literal_or_sign(e: &Expr) -> bool {
        match e {
            // `-NULL` is a number, which the engine's minus doesn't make it, and
            // `- TRUE` fails with another error there.
            Expr::Value(v) => !matches!(
                v.value,
                sqlparser::ast::Value::Null | sqlparser::ast::Value::Boolean(_)
            ),
            Expr::UnaryOp { .. } => true,
            Expr::Nested(inner) => literal_or_sign(inner),
            _ => false,
        }
    }
    if let Expr::UnaryOp {
        op: sqlparser::ast::UnaryOperator::Minus,
        expr: inner,
    } = expr
        && !literal_or_sign(inner)
    {
        let inner = std::mem::replace(
            inner.as_mut(),
            Expr::Value(sqlparser::ast::Value::Null.into()),
        );
        *expr = call("snowmock_neg", vec![inner]);
    }
}

/// `CEIL(x)` and `FLOOR(x)` as `snowmock_ceil(x)` and `snowmock_floor(x)`: the
/// engine plans them without asking the planners that type the result as
/// Snowflake does. A scale (`CEIL(x, 1)`) is passed on as a second argument.
/// The parser takes only a plain number there; any other scale (a negative
/// number, a cast, a column) makes it a call of an ordinary function, which
/// [`scaled_ceil_floor`] renames (#264).
fn ceil_floor(expr: &mut Expr) {
    if let Expr::Function(f) = expr {
        scaled_ceil_floor(f);
        return;
    }
    let (name, field) = match expr {
        Expr::Ceil { field, .. } => ("snowmock_ceil", field),
        Expr::Floor { field, .. } => ("snowmock_floor", field),
        // The engine asks no planner with the types of the two (`POSITION(a IN b)`).
        Expr::Position { expr: a, r#in: b } => {
            let taken = |e: &mut Box<Expr>| {
                std::mem::replace(e.as_mut(), Expr::Value(sqlparser::ast::Value::Null.into()))
            };
            let args = vec![taken(a), taken(b)];
            *expr = call("position", args);
            return;
        }
        // Nor for `TRIM`, which the parser takes with any number of characters.
        Expr::Trim {
            expr: text,
            trim_where: None,
            trim_what: None,
            trim_characters,
        } => {
            let null = Expr::Value(sqlparser::ast::Value::Null.into());
            let mut args = vec![std::mem::replace(text.as_mut(), null)];
            args.extend(std::mem::take(trim_characters).into_iter().flatten());
            *expr = call("btrim", args);
            return;
        }
        // Nor for `SUBSTR`. In quotes, or the engine's parser makes this form of it again.
        // `FROM … FOR …` stays: without a `FROM` its length would be the start.
        Expr::Substring {
            expr: text,
            substring_from,
            substring_for,
            special: true,
            ..
        } => {
            let taken = |e: &mut Box<Expr>| {
                std::mem::replace(e.as_mut(), Expr::Value(sqlparser::ast::Value::Null.into()))
            };
            let mut args = vec![taken(text)];
            args.extend(substring_from.as_mut().map(taken));
            args.extend(substring_for.as_mut().map(taken));
            let mut substr = call("substr", args);
            if let Expr::Function(f) = &mut substr
                && let [ObjectNamePart::Identifier(name)] = f.name.0.as_mut_slice()
            {
                name.quote_style = Some('"');
            }
            *expr = substr;
            return;
        }
        _ => return,
    };
    let scale = match field {
        sqlparser::ast::CeilFloorKind::DateTimeField(sqlparser::ast::DateTimeField::NoDateTime) => {
            None
        }
        sqlparser::ast::CeilFloorKind::Scale(value) => Some(Expr::Value(value.clone())),
        sqlparser::ast::CeilFloorKind::DateTimeField(_) => return,
    };
    if let Expr::Ceil { expr: inner, .. } | Expr::Floor { expr: inner, .. } = expr {
        let inner = std::mem::replace(
            inner.as_mut(),
            Expr::Value(sqlparser::ast::Value::Null.into()),
        );
        let mut args = vec![inner];
        args.extend(scale);
        *expr = call(name, args);
    }
}

/// `CEIL(x, k)` and `FLOOR(x, k)` with a scale that is not a plain number
/// (`-1`, `y::int`, a column) are read as calls of a function named `ceil` or
/// `floor`, and so is a quoted name (`"CEIL"(x)`): rename them like the form with a
/// plain number.
fn scaled_ceil_floor(f: &mut Function) {
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
        return;
    };
    let engine = match name.value.to_ascii_lowercase().as_str() {
        "ceil" if name.quote_style.is_none() => "snowmock_ceil",
        "floor" if name.quote_style.is_none() => "snowmock_floor",
        _ => return,
    };
    let FunctionArguments::List(list) = &f.args else {
        return;
    };
    let plain = f.over.is_none()
        && f.filter.is_none()
        && f.within_group.is_empty()
        && list.clauses.is_empty()
        && list.duplicate_treatment.is_none()
        && (1..=2).contains(&list.args.len())
        && list
            .args
            .iter()
            .all(|arg| matches!(arg, FunctionArg::Unnamed(FunctionArgExpr::Expr(_))));
    if plain {
        f.name = ObjectName::from(vec![Ident::new(engine)]);
    }
}

/// A call to the engine function `name` with `args`.
pub(crate) fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function(Function {
        name: ObjectName::from(vec![Ident::new(name)]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: args
                .into_iter()
                .map(|e| FunctionArg::Unnamed(FunctionArgExpr::Expr(e)))
                .collect(),
            clauses: Vec::new(),
        }),
        within_group: Vec::new(),
        filter: None,
        null_treatment: None,
        over: None,
    })
}

/// `EXTRACT(YEAR FROM d)` as `DATE_PART('YEAR', d)`, which it is: the engine plans the two
/// apart, and a `GROUP BY` would take them for two expressions (#551).
fn extract(expr: &mut Expr) {
    if let Expr::Extract {
        field, expr: value, ..
    } = expr
    {
        let part = match field {
            DateTimeField::Custom(name) => name.value.clone(),
            field => field.to_string(),
        };
        let value = std::mem::replace(value.as_mut(), Expr::value(sqlparser::ast::Value::Null));
        let part = Expr::value(sqlparser::ast::Value::SingleQuotedString(part));
        *expr = call("date_part", vec![part, value]);
    }
}

/// Functions that give another value each time they are called.
pub(crate) const NEW_VALUES: &[&str] = &[
    "NORMAL",
    "RANDOM",
    "RANDSTR",
    "UNIFORM",
    "UUID",
    "UUIDV7",
    "UUID_STRING",
    "ZIPF",
    "SNOWMOCK_CHANGING_BLOCK_FUNCTION",
];

/// Whether `expr` can have another value when it is evaluated again: it calls
/// one of [`NEW_VALUES`] or reads a sequence.
pub(crate) fn has_new_values(expr: &Expr) -> bool {
    let calls = crate::walk::visit_expressions(expr, |e| match e {
        Expr::Function(f)
            if f.name.0.last().is_some_and(|name| {
                name.as_ident()
                    .is_some_and(|id| NEW_VALUES.contains(&id.value.to_uppercase().as_str()))
            }) =>
        {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    });
    calls.is_break() || !crate::sequence::candidates(expr).is_empty()
}

/// Whether `expr` is a literal other than NULL.
fn is_plain_literal(expr: &Expr) -> bool {
    match expr {
        Expr::UnaryOp {
            op: sqlparser::ast::UnaryOperator::Minus,
            expr,
        } => is_plain_literal(expr),
        Expr::Value(v) => !matches!(
            v.value,
            sqlparser::ast::Value::Null | sqlparser::ast::Value::Placeholder(_)
        ),
        _ => false,
    }
}

/// How many expressions the first argument of a `DECODE` can hold and still be
/// written once for each search value.
const REPEATED: usize = 40;

/// Whether `expr` holds a `CASE`, a `DECODE` that is one among them, and more
/// than [`REPEATED`] expressions.
fn is_long_conditional(expr: &Expr) -> bool {
    let (mut length, mut conditional) = (0, false);
    let long = crate::walk::visit_expressions(expr, |e| {
        length += 1;
        conditional |= match e {
            Expr::Case { .. } => true,
            Expr::Function(f) => f.name.0.last().is_some_and(|name| {
                name.as_ident()
                    .is_some_and(|id| id.value == "snowmock_decode")
            }),
            _ => false,
        };
        if conditional && length > REPEATED {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    long.is_break()
}

/// The most arguments for which `GREATEST_IGNORE_NULLS` is written out, and the
/// longest they can be together: the text grows with the square of their number,
/// and with each level of calls inside calls.
const MOST_IGNORING: usize = 16;
const LONGEST_IGNORING: usize = 500;

/// `GREATEST_IGNORE_NULLS(a, b, c)` as `GREATEST(COALESCE(a, b, c),
/// COALESCE(b, c, a), COALESCE(c, a, b))`, and `LEAST_IGNORE_NULLS` with
/// `LEAST`: each NULL gives way to the next value, so the result is that of the
/// values there are, with the type and errors of `GREATEST`. A call that can't
/// be written so stays, and is an unknown function: with no arguments, too many
/// or too long ones, or with one that gives a new value each time it is read or
/// is a `?`, whose copies would each take a value of their own.
fn ignore_nulls(expr: &mut Expr) {
    let Expr::Function(f) = expr else {
        return;
    };
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
        return;
    };
    let engine = match name.value.to_ascii_lowercase().as_str() {
        "greatest_ignore_nulls" => "GREATEST",
        "least_ignore_nulls" => "LEAST",
        _ => return,
    };
    if name.quote_style.is_some()
        || f.over.is_some()
        || f.filter.is_some()
        || !f.within_group.is_empty()
    {
        return;
    }
    let FunctionArguments::List(list) = &f.args else {
        return;
    };
    if !list.clauses.is_empty() || list.duplicate_treatment.is_some() {
        return;
    }
    let values: Option<Vec<Expr>> = list
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e.clone()),
            _ => None,
        })
        .collect();
    let Some(mut values) = values else {
        return;
    };
    let count = values.len();
    if count == 0 || count > MOST_IGNORING {
        return;
    }
    if count == 1 {
        *expr = call(engine, values);
        return;
    }
    let length: usize = values.iter().map(|v| v.to_string().len()).sum();
    let unrepeatable = |v: &Expr| has_new_values(v) || has_anonymous_bind(v);
    if length > LONGEST_IGNORING || values.iter().any(unrepeatable) {
        return;
    }
    let turns = (0..count).map(|_| {
        let value = call("COALESCE", values.clone());
        values.rotate_left(1);
        value
    });
    *expr = call(engine, turns.collect());
}

/// Whether `expr` has a `?`, which takes its number from where it stands.
fn has_anonymous_bind(expr: &Expr) -> bool {
    let binds = crate::walk::visit_expressions(expr, |e| match e {
        Expr::Value(value) if matches!(&value.value, sqlparser::ast::Value::Placeholder(p) if p == "?") => {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    });
    binds.is_break()
}

/// `EQUAL_NULL(a, b)`, `a IS NOT DISTINCT FROM b` and, with a `NOT`, `a IS DISTINCT
/// FROM b` as `a <=> b`, the engine's `IS NOT DISTINCT FROM` that it asks its planners
/// about. A call with another number of arguments stays, for
/// the engine to fail it (`snowmock-exec`, `bool_funcs.rs`).
fn equal_null(expr: &mut Expr) {
    let nested = |e: &Expr| Box::new(Expr::Nested(Box::new(e.clone())));
    let null_safe = |left: &Expr, right: &Expr| {
        let (left, right) = (nested(left), nested(right));
        let op = sqlparser::ast::BinaryOperator::Spaceship;
        Expr::Nested(Box::new(Expr::BinaryOp { left, op, right }))
    };
    match expr {
        Expr::IsNotDistinctFrom(left, right) => {
            *expr = null_safe(left, right);
            return;
        }
        Expr::IsDistinctFrom(left, right) => {
            let op = sqlparser::ast::UnaryOperator::Not;
            let equal = Expr::UnaryOp {
                op,
                expr: Box::new(null_safe(left, right)),
            };
            *expr = Expr::Nested(Box::new(equal));
            return;
        }
        _ => {}
    }
    let Expr::Function(f) = expr else {
        return;
    };
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
        return;
    };
    if name.quote_style.is_some()
        || !name.value.eq_ignore_ascii_case("equal_null")
        || f.over.is_some()
        || f.filter.is_some()
        || !f.within_group.is_empty()
    {
        return;
    }
    let FunctionArguments::List(list) = &f.args else {
        return;
    };
    if !list.clauses.is_empty() || list.duplicate_treatment.is_some() {
        return;
    }
    let [
        FunctionArg::Unnamed(FunctionArgExpr::Expr(left)),
        FunctionArg::Unnamed(FunctionArgExpr::Expr(right)),
    ] = list.args.as_slice()
    else {
        return;
    };
    *expr = null_safe(left, right);
}

/// `DECODE(e, s1, r1, …[, default])` as `CASE WHEN e IS NOT DISTINCT FROM s1
/// THEN r1 … ELSE default END`: Snowflake's `DECODE` is that conditional (a
/// NULL matches a NULL), typed like a `CASE`; the name is otherwise the
/// engine's two-argument decoding function. It runs before [`case_marker`],
/// which then wraps the `CASE`. A call with fewer than three arguments is left
/// for the engine, which fails it as Snowflake does (`snowmock-exec`,
/// `decode.rs`).
fn decode_case(expr: &mut Expr) {
    let Expr::Function(f) = expr else {
        return;
    };
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else {
        return;
    };
    if name.quote_style.is_some()
        || !name.value.eq_ignore_ascii_case("decode")
        || f.over.is_some()
        || f.filter.is_some()
        || !f.within_group.is_empty()
    {
        return;
    }
    let FunctionArguments::List(list) = &mut f.args else {
        return;
    };
    if list.args.len() < 3 || !list.clauses.is_empty() || list.duplicate_treatment.is_some() {
        return;
    }
    let Some(args) = list
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e.clone()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let mut args = args.into_iter();
    let Some(subject) = args.next() else {
        return;
    };
    let mut rest: Vec<Expr> = args.collect();
    // The subject is written once for each search value. One with a new value
    // each time can't be, and one that holds a conditional would make the
    // statement grow with each level. `CASE <subject> WHEN` evaluates it once,
    // but there a NULL matches nothing, so this is for searches that aren't
    // NULL. Otherwise `snowmock-exec` evaluates it once (`decode.rs`).
    let several = rest.len() > 3;
    let new_values = several && has_new_values(&subject);
    let once = new_values
        && rest
            .iter()
            .take(rest.len() / 2 * 2)
            .step_by(2)
            .all(is_plain_literal);
    if several && !once && (new_values || is_long_conditional(&subject)) {
        rest.insert(0, subject);
        *expr = call("snowmock_decode", rest);
        return;
    }
    let else_result = if rest.len() % 2 == 1 {
        rest.pop().map(Box::new)
    } else {
        None
    };
    // With several searches the conditions are marked: one `BOOLEAN` among the
    // values makes them all one, which only their types can tell.
    let marked = !once && rest.len() > 2;
    let mut conditions = Vec::with_capacity(rest.len() / 2);
    let mut pairs = rest.into_iter();
    while let (Some(search), Some(result)) = (pairs.next(), pairs.next()) {
        let condition = if once {
            search
        } else {
            Expr::IsNotDistinctFrom(
                Box::new(grouped(subject.clone())),
                Box::new(grouped(search)),
            )
        };
        conditions.push(CaseWhen { condition, result });
    }
    *expr = Expr::Case {
        case_token: sqlparser::tokenizer::TokenWithSpan::wrap(sqlparser::tokenizer::Token::EOF)
            .into(),
        end_token: sqlparser::tokenizer::TokenWithSpan::wrap(sqlparser::tokenizer::Token::EOF)
            .into(),
        operand: once.then(|| Box::new(subject)),
        conditions,
        else_result,
    };
    if marked {
        let case = std::mem::replace(expr, Expr::value(sqlparser::ast::Value::Null));
        let decode = Expr::value(sqlparser::ast::Value::Boolean(true));
        *expr = call("snowmock_case", vec![case, decode]);
    }
}

/// `expr` in parentheses if it has an operator that binds less tightly than
/// `IS`. The rewritten statement is parsed again from its text, where `NOT a IS
/// NOT DISTINCT FROM b` would be `NOT (a IS NOT DISTINCT FROM b)` (#1523).
fn grouped(expr: Expr) -> Expr {
    use sqlparser::ast::{BinaryOperator as Binary, UnaryOperator as Unary};
    let loose = matches!(
        expr,
        Expr::BinaryOp {
            op: Binary::And | Binary::Or | Binary::Xor,
            ..
        } | Expr::UnaryOp { op: Unary::Not, .. }
            | Expr::Exists { negated: true, .. }
            | Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::IsTrue(_)
            | Expr::IsNotTrue(_)
            | Expr::IsFalse(_)
            | Expr::IsNotFalse(_)
            | Expr::IsUnknown(_)
            | Expr::IsNotUnknown(_)
            | Expr::IsDistinctFrom(..)
            | Expr::IsNotDistinctFrom(..)
    );
    if loose {
        Expr::Nested(Box::new(expr))
    } else {
        expr
    }
}

/// The operands of `NOT`, `AND` and `OR` that may not be a `BOOLEAN`, each
/// inside `snowmock_condition(…)`: the engine refuses a number or a string
/// there, which snowmock's planner reads as Snowflake does (`snowmock-exec`,
/// `boolean_operands.rs`).
fn condition_marker(expr: &mut Expr) {
    use sqlparser::ast::{BinaryOperator as Binary, UnaryOperator as Unary};
    match expr {
        Expr::UnaryOp {
            op: Unary::Not,
            expr,
        } => mark_condition(expr),
        Expr::BinaryOp {
            left,
            op: Binary::And | Binary::Or,
            right,
        } => {
            mark_condition(left);
            mark_condition(right);
        }
        _ => {}
    }
}

/// Marks `expr` unless the way it is written makes it a `BOOLEAN`.
fn mark_condition(expr: &mut Expr) {
    use sqlparser::ast::{BinaryOperator as Binary, UnaryOperator as Unary, Value};
    match expr {
        Expr::Nested(inner) => mark_condition(inner),
        Expr::BinaryOp {
            op:
                Binary::And
                | Binary::Or
                | Binary::Eq
                | Binary::NotEq
                | Binary::Lt
                | Binary::LtEq
                | Binary::Gt
                | Binary::GtEq
                | Binary::Spaceship,
            ..
        }
        | Expr::UnaryOp { op: Unary::Not, .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsDistinctFrom(..)
        | Expr::IsNotDistinctFrom(..)
        | Expr::In { .. }
        | Expr::Exists { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::RLike { .. }
        | Expr::AnyOp { .. }
        | Expr::AllOp { .. } => {}
        Expr::Value(v) if matches!(v.value, Value::Boolean(_)) => {}
        _ => {
            let operand = std::mem::replace(expr, Expr::value(Value::Null));
            *expr = call("snowmock_condition", vec![operand]);
        }
    }
}

/// A `CASE`, inside `snowmock_case(…)`: the engine plans `CASE` without
/// asking a planner, and snowmock's (`snowmock-exec`, `branches.rs`) gives the
/// result the longest length or largest scale of its branches, as Snowflake
/// does.
///
/// It runs after the expression's children are visited, so the `CASE` it
/// wraps is not wrapped again.
fn case_marker(expr: &mut Expr) {
    if !matches!(expr, Expr::Case { .. }) {
        return;
    }
    let case = std::mem::replace(expr, Expr::value(sqlparser::ast::Value::Null));
    *expr = call("snowmock_case", vec![case]);
}

/// A wildcard's qualifier (`t.*`) and `EXCLUDE` names, which the visitor
/// doesn't reach, made canonical like every other identifier (#143).
fn canon_wildcard(item: &mut SelectItem) {
    let options = match item {
        SelectItem::QualifiedWildcard(kind, options) => {
            if let SelectItemQualifiedWildcardKind::ObjectName(name) = kind {
                canon_name(name);
            }
            options
        }
        SelectItem::Wildcard(options) => options,
        _ => return,
    };
    canon_options(options);
}

/// Normalises the column names in the options of a wildcard.
fn canon_options(options: &mut WildcardAdditionalOptions) {
    match &mut options.opt_exclude {
        Some(ExcludeSelectItem::Single(name)) => canon_name(name),
        Some(ExcludeSelectItem::Multiple(names)) => names.iter_mut().for_each(canon_name),
        None => {}
    }
    match &mut options.opt_rename {
        Some(RenameSelectItem::Single(r)) => {
            canon_ident(&mut r.ident);
            canon_ident(&mut r.alias);
        }
        Some(RenameSelectItem::Multiple(renames)) => {
            for r in renames {
                canon_ident(&mut r.ident);
                canon_ident(&mut r.alias);
            }
        }
        None => {}
    }
}

/// Separates a column name from the number that keeps a repeat of it
/// distinct in the engine (see [`column_name`]).
pub(crate) const REPEAT: char = '\u{1f}';

/// The Snowflake name of an engine result column. Snowflake lets a result
/// repeat a name (`select 7, 7`; recorded in #139) but the engine does not, so
/// within one projection the second `A` is aliased `A` + U+001F + `2`, the
/// third `A` + U+001F + `3`, and so on. The separator is a control character
/// so that it can't clash with a name someone wrote.
#[must_use]
pub fn column_name(engine: &str) -> &str {
    engine.split_once(REPEAT).map_or(engine, |(name, _)| name)
}

/// Gives every projected expression of every SELECT in `body` an alias with
/// its Snowflake column name, made distinct within the projection as
/// [`column_name`] describes. Wildcards keep the table's column names.
fn alias_projection(body: &mut SetExpr, source: &OnDemand) {
    match body {
        SetExpr::Select(select) => {
            // Only parsed again when an item needs it: a SELECT already
            // aliased here (a recursive CTE's anchor) has no unaliased items.
            let texts = select
                .projection
                .iter()
                .any(named_by_text)
                .then(|| source.get())
                .flatten()
                .and_then(|source| source.items(select));
            let mut seen: BTreeMap<String, usize> = BTreeMap::new();
            for (i, item) in select.projection.iter_mut().enumerate() {
                canon_wildcard(item);
                let text = texts.as_ref().and_then(|t| t.get(i)).copied();
                let Some(name) = output_name(item, text) else {
                    continue;
                };
                let count = seen.entry(name.clone()).or_insert(0);
                *count += 1;
                let alias = Ident::with_quote('"', repeat_name(name, *count));
                *item = match std::mem::replace(
                    item,
                    SelectItem::Wildcard(WildcardAdditionalOptions::default()),
                ) {
                    SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                        SelectItem::ExprWithAlias { expr, alias }
                    }
                    other => other,
                };
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            alias_projection(left, source);
            alias_projection(right, source);
        }
        SetExpr::Query(q) => alias_projection(&mut q.body, source),
        _ => {}
    }
}

/// The number in the name of a key that `using::Rewriter::hide_keys` renamed;
/// repeats count from 1.
pub(crate) const HIDDEN: usize = 0;

/// The engine name of the `count`th column called `name` in a projection.
pub(crate) fn repeat_name(name: String, count: usize) -> String {
    if count == 1 {
        name
    } else {
        format!("{name}{REPEAT}{count}")
    }
}

/// Aliases every named item, the repeats as [`column_name`] describes.
pub(crate) fn number_repeats(items: Vec<SelectItem>) -> Vec<SelectItem> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    items
        .into_iter()
        .map(|item| {
            let Some(name) = result_name(&item) else {
                return item;
            };
            let count = seen.entry(name.clone()).or_insert(0);
            *count += 1;
            let alias = Ident::with_quote('"', repeat_name(name, *count));
            match item {
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    SelectItem::ExprWithAlias { expr, alias }
                }
                other => other,
            }
        })
        .collect()
}

/// The Snowflake name of a projected item that is a column or has an alias:
/// what [`column_name`] gives for its engine name.
fn result_name(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(column_name(&alias.value).to_string()),
        SelectItem::UnnamedExpr(expr) => {
            column_ref(expr).map(|id| column_name(&id.value).to_string())
        }
        _ => None,
    }
}

/// The engine names of the columns a query gives, when its SELECT list
/// names them all (no wildcard).
pub(crate) fn known_columns(body: &SetExpr) -> Option<Vec<String>> {
    match body {
        SetExpr::Select(select) => select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
                SelectItem::UnnamedExpr(expr) => column_ref(expr).map(|id| id.value.clone()),
                _ => None,
            })
            .collect(),
        SetExpr::SetOperation {
            left,
            right,
            set_quantifier,
            ..
        } => names_of_both(*set_quantifier, known_columns(left)?, || {
            known_columns(right)
        }),
        SetExpr::Query(q) => known_columns(&q.body),
        _ => None,
    }
}

/// The most columns that [`wildcard_columns`] lists.
const WIDEST_WILDCARD: usize = 10_000;

/// The columns of the CTE or table that a name means, when they are known,
/// and whether it is a CTE. A CTE whose columns aren't known has none.
type NamedColumns<'a> = dyn Fn(&ObjectName) -> Option<(Vec<String>, bool)> + 'a;

/// [`wildcard_columns`] of a query. A `WITH` of its own gives names to CTEs,
/// each of which can read those before it.
fn query_columns(query: &Query, lookup: &NamedColumns<'_>) -> Option<Vec<String>> {
    let Some(with) = &query.with else {
        return wildcard_columns(&query.body, lookup);
    };
    let mut own: Vec<(&str, Option<Vec<String>>)> = Vec::new();
    for cte in &with.cte_tables {
        let columns = query_columns(&cte.query, &|name| with_own(name, &own, lookup));
        own.push((
            &cte.alias.name.value,
            after_list(columns, &cte.alias.columns),
        ));
    }
    wildcard_columns(&query.body, &|name| with_own(name, &own, lookup))
}

/// What `name` means where the CTEs `own` can be read too. A CTE further out
/// counts, as on Snowflake (#360).
fn with_own(
    name: &ObjectName,
    own: &[(&str, Option<Vec<String>>)],
    lookup: &NamedColumns<'_>,
) -> Option<(Vec<String>, bool)> {
    let outer = lookup(name);
    if !matches!(outer, Some((_, true)))
        && let [ObjectNamePart::Identifier(id)] = name.0.as_slice()
        && let Some((_, columns)) = own.iter().rev().find(|(of, _)| *of == id.value)
    {
        return Some((columns.clone().unwrap_or_default(), true));
    }
    outer
}

/// The columns of a CTE with `list` after its name, which names all of them:
/// another number of names is an error.
fn after_list(columns: Option<Vec<String>>, list: &[TableAliasColumnDef]) -> Option<Vec<String>> {
    if list.is_empty() {
        return columns;
    }
    columns
        .filter(|columns| columns.len() == list.len())
        .map(|_| list.iter().map(|c| c.name.value.clone()).collect())
}

/// [`known_columns`], also for a SELECT with a plain `*` over one subquery,
/// CTE or table whose columns are known. A repeated name is numbered, as the expansion
/// of the `*` numbers it.
fn wildcard_columns(body: &SetExpr, lookup: &NamedColumns<'_>) -> Option<Vec<String>> {
    if let Some(columns) = known_columns(body) {
        return Some(columns);
    }
    let select = match body {
        SetExpr::Select(select) => select,
        SetExpr::Query(q) => return query_columns(q, lookup),
        // The first branch names the columns, unless they are matched by name.
        SetExpr::SetOperation {
            left,
            right,
            set_quantifier,
            ..
        } => {
            let left = wildcard_columns(left, lookup)?;
            return names_of_both(*set_quantifier, left, || wildcard_columns(right, lookup));
        }
        _ => return None,
    };
    let [from] = select.from.as_slice() else {
        return None;
    };
    if !from.joins.is_empty() {
        return None;
    }
    let source = match &from.relation {
        TableFactor::Derived {
            lateral: false,
            subquery,
            alias,
            ..
        } => {
            // A `VALUES` in a `FROM` has been given a list of its names. A bare one elsewhere
            // has the engine's, so it isn't known.
            let columns =
                query_columns(subquery, lookup).or_else(|| values_columns(&subquery.body))?;
            listed(alias.as_ref(), columns)?
        }
        // Not a table as it was at another time, whose columns may differ.
        TableFactor::Table {
            name,
            alias,
            args: None,
            version: None,
            ..
        } => match lookup(name)? {
            // Snowflake ignores a list after a reference to a CTE.
            (columns, true) if !columns.is_empty() => columns,
            (_, true) => return None,
            (columns, false) => listed(alias.as_ref(), columns)?,
        },
        _ => return None,
    };
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut columns = Vec::new();
    for item in &select.projection {
        let names = match item {
            SelectItem::Wildcard(o) if *o == WildcardAdditionalOptions::default() => source.clone(),
            item => vec![result_name(item)?],
        };
        // Nested `*, *` would double the list at every level.
        if columns.len() + names.len() > WIDEST_WILDCARD {
            return None;
        }
        for name in names {
            let name = column_name(&name).to_string();
            let count = seen.entry(name.clone()).or_insert(0);
            *count += 1;
            columns.push(repeat_name(name, *count));
        }
    }
    Some(columns)
}

/// Whether a set operation matches the columns of its sides by their names.
pub(crate) fn is_by_name(quantifier: SetQuantifier) -> bool {
    matches!(
        quantifier,
        SetQuantifier::ByName | SetQuantifier::AllByName | SetQuantifier::DistinctByName
    )
}

/// The columns of a `VALUES` list: `COLUMN1` and so on.
fn values_columns(body: &SetExpr) -> Option<Vec<String>> {
    match body {
        SetExpr::Values(values) => {
            let width = values.rows.first()?.len();
            Some((1..=width).map(|i| format!("COLUMN{i}")).collect())
        }
        _ => None,
    }
}

/// `columns` under the names of the list after `alias`, which renames the first
/// ones. A list that names too many is left to the engine.
fn listed(alias: Option<&TableAlias>, mut columns: Vec<String>) -> Option<Vec<String>> {
    let list = alias.map_or(&[][..], |alias| &alias.columns);
    if list.len() > columns.len() {
        return None;
    }
    for (column, listed) in columns.iter_mut().zip(list) {
        column.clone_from(&listed.name.value);
    }
    Some(columns)
}

/// The names of a set operation: those of its left side, and after them the ones
/// that only the right side has if it is one `BY NAME` (recorded 2026-12-26).
pub(crate) fn names_of_both(
    quantifier: SetQuantifier,
    mut left: Vec<String>,
    right: impl FnOnce() -> Option<Vec<String>>,
) -> Option<Vec<String>> {
    if is_by_name(quantifier) {
        for name in right()? {
            if !left.contains(&name) {
                left.push(name);
            }
        }
    }
    Some(left)
}

/// Whether `query` reads the table `name` (canonical) unqualified: a CTE
/// under `WITH RECURSIVE` is recursive only if it reads itself.
pub(crate) fn refers_to(query: &Query, name: &Ident) -> bool {
    visit_relations(query, |rel| {
        let mut rel = rel.clone();
        canon_name(&mut rel);
        match rel.0.as_slice() {
            [ObjectNamePart::Identifier(id)] if id.value == name.value => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        }
    })
    .is_break()
}

/// Gives the reference of a recursive CTE to itself its own name as an alias.
/// The engine lower-cases the name of the table such a reference reads, so
/// without the alias `r.id` in the recursive part doesn't find it (#352).
fn alias_itself(body: &mut SetExpr, name: &Ident) {
    let SetExpr::SetOperation { right, .. } = body else {
        return;
    };
    let _ = VisitMut::visit(&mut **right, &mut AliasItself(name));
}

struct AliasItself<'a>(&'a Ident);

impl VisitorMut for AliasItself<'_> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table {
            name,
            alias: alias @ None,
            args: None,
            ..
        } = factor
            && let [ObjectNamePart::Identifier(id)] = name.0.as_slice()
        {
            let mut id = id.clone();
            canon_ident(&mut id);
            if id.value == self.0.value {
                *alias = Some(TableAlias {
                    explicit: true,
                    name: Ident::with_quote('"', id.value),
                    columns: Vec::new(),
                    at: None,
                });
            }
        }
        ControlFlow::Continue(())
    }
}

/// Wraps each column of a recursive CTE's anchor (the left side of its
/// `UNION`) in `snowmock_widen`, which types a number as `NUMBER(38,s)`, as
/// Snowflake types the CTE's column. A column that every step only copies keeps
/// the anchor's type (recorded 2026-12-27, #231), and so does one that every step
/// writes as a number or a `NULL` ([`crate::recursive_literals`]). The columns are
/// aliased first, so their names are those of the expressions as written.
fn widen_anchor(body: &mut SetExpr, cte: &TableAlias, source: &OnDemand) {
    let SetExpr::SetOperation { left, right, .. } = body else {
        return;
    };
    alias_projection(left, source);
    alias_projection(right, source);
    let columns: Vec<String> = if cte.columns.is_empty() {
        output_names(left)
    } else {
        cte.columns.iter().map(|c| c.name.value.clone()).collect()
    };
    let mut copied = vec![true; columns.len()];
    let mut steps = 0;
    copies(left, false, &cte.name, &columns, &mut copied, &mut steps);
    copies(right, true, &cte.name, &columns, &mut copied, &mut steps);
    if steps == 0 {
        copied.clear();
    }
    let kept = crate::recursive_literals::settle(left, right, columns.len());
    copied.resize(columns.len(), false);
    for (copied, kept) in copied.iter_mut().zip(kept) {
        *copied |= kept;
    }
    widen_selects(left, &copied);
}

/// The names of the columns of the first branch of `body`.
fn output_names(body: &SetExpr) -> Vec<String> {
    match body {
        SetExpr::Select(select) => select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => alias.value.clone(),
                _ => String::new(),
            })
            .collect(),
        SetExpr::SetOperation { left, .. } => output_names(left),
        SetExpr::Query(q) => output_names(&q.body),
        _ => Vec::new(),
    }
}

/// Clears `copied` where a step in `body` may give something else than the
/// column of that place, and counts the steps that copy in `steps`. Every branch
/// of the last part is a `step`; before it, one that reads the CTE `name`.
fn copies(
    body: &SetExpr,
    step: bool,
    name: &Ident,
    columns: &[String],
    copied: &mut [bool],
    steps: &mut usize,
) {
    let canon = |ident: &Ident| {
        let mut ident = ident.clone();
        canon_ident(&mut ident);
        ident.value
    };
    match body {
        SetExpr::Select(select) => {
            // What the SELECT calls the CTE, if it reads it.
            let factors = select.from.iter().flat_map(|from| {
                std::iter::once(&from.relation).chain(from.joins.iter().map(|j| &j.relation))
            });
            let called = factors.into_iter().find_map(|factor| match factor {
                TableFactor::Table {
                    name: table, alias, ..
                } => match table.0.as_slice() {
                    [ObjectNamePart::Identifier(id)] if canon(id) == name.value => Some(
                        alias
                            .as_ref()
                            .map_or_else(|| name.value.clone(), |a| canon(&a.name)),
                    ),
                    _ => None,
                },
                _ => None,
            });
            let Some(called) = called else {
                // A step that reads the CTE another way, or not at all, can
                // give anything.
                let read = visit_relations(&**select, |rel| {
                    let mut rel = rel.clone();
                    canon_name(&mut rel);
                    match rel.0.as_slice() {
                        [ObjectNamePart::Identifier(id)] if id.value == name.value => {
                            ControlFlow::Break(())
                        }
                        _ => ControlFlow::Continue(()),
                    }
                })
                .is_break();
                if step || read {
                    copied.fill(false);
                }
                // An anchor's `*` puts the columns after it at places of their own.
                let wildcard = |item: &SelectItem| {
                    matches!(
                        item,
                        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
                    )
                };
                if select.projection.iter().any(wildcard) {
                    copied.fill(false);
                }
                return;
            };
            *steps += 1;
            // The column of a `USING` or `NATURAL` join is of either side.
            let merged = select.from.iter().flat_map(|f| &f.joins).any(|j| {
                matches!(
                    crate::using::constraint(&j.join_operator),
                    Some(JoinConstraint::Using(_) | JoinConstraint::Natural)
                )
            });
            // A `*` puts the columns at places of its own.
            let plain = select.projection.len() == columns.len();
            for (i, (column, copy)) in columns.iter().zip(copied).enumerate() {
                let Some(
                    SelectItem::UnnamedExpr(item) | SelectItem::ExprWithAlias { expr: item, .. },
                ) = select.projection.get(i).filter(|_| plain)
                else {
                    *copy = false;
                    continue;
                };
                *copy &= match item {
                    Expr::Identifier(id) => !merged && canon(id) == *column,
                    Expr::CompoundIdentifier(parts) => matches!(
                        parts.as_slice(),
                        [table, id] if canon(table) == called && canon(id) == *column
                    ),
                    _ => false,
                };
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            copies(left, step, name, columns, copied, steps);
            copies(right, step, name, columns, copied, steps);
        }
        SetExpr::Query(q) => copies(&q.body, step, name, columns, copied, steps),
        _ if step => copied.fill(false),
        _ => {}
    }
}

fn widen_selects(body: &mut SetExpr, copied: &[bool]) {
    match body {
        SetExpr::Select(select) => {
            for (i, item) in select.projection.iter_mut().enumerate() {
                if copied.get(i) == Some(&true) {
                    continue;
                }
                if let SelectItem::ExprWithAlias { expr, .. } = item {
                    let inner = std::mem::replace(expr, Expr::value(sqlparser::ast::Value::Null));
                    *expr = Expr::Function(Function {
                        name: ObjectName::from(vec![Ident::new("snowmock_widen")]),
                        uses_odbc_syntax: false,
                        parameters: FunctionArguments::None,
                        args: FunctionArguments::List(FunctionArgumentList {
                            duplicate_treatment: None,
                            args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(inner))],
                            clauses: vec![],
                        }),
                        filter: None,
                        null_treatment: None,
                        over: None,
                        within_group: vec![],
                    });
                }
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            widen_selects(left, copied);
            widen_selects(right, copied);
        }
        SetExpr::Query(q) => widen_selects(&mut q.body, copied),
        _ => {}
    }
}

/// The parts of a name as written (already canonical).
pub(crate) fn parts(name: &ObjectName) -> Vec<String> {
    name.0
        .iter()
        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
        .collect()
}

/// Turns a wildcard qualifier that names an unaliased table of its own FROM
/// (`t.*`, `s.t.*`) into the table's full name. The engine matches a
/// wildcard's qualifier exactly, unlike a column's, and `render` gives the
/// table its full name. A qualifier that is an alias or a CTE name of that
/// FROM stays. Runs before `render` rewrites the table names.
struct QualifyWildcards<'a> {
    sql: &'a SqlQuery,
    resolve: &'a dyn Fn(&ObjName) -> ObjName,
    columns: &'a ColumnsOf<'a>,
    /// The columns of each CTE, when its SELECT list names them all.
    ctes: Ctes<Option<Vec<String>>>,
    budget: &'a Budget,
}

/// What a column of a source is qualified by, and the source's columns.
type Qualified = (Vec<String>, Vec<String>);

/// The column names of a table, given its full name, when the caller knows it.
pub type ColumnsOf<'a> = dyn Fn(&[String]) -> Option<Vec<String>> + 'a;

/// What one FROM clause exposes to its SELECT list.
#[derive(Default)]
struct Scope {
    /// Aliases and CTE names.
    names: BTreeSet<String>,
    /// Full names of the tables without an alias.
    tables: Vec<Vec<String>>,
    /// Full names of the tables with an alias, by alias.
    aliased: BTreeMap<String, Vec<String>>,
    /// The full name of the one table the FROM reads, when it is one table.
    sole: Option<Vec<String>>,
    /// The engine names of the columns of each subquery or CTE the FROM
    /// reads with a name, when the SELECT list of that query names them all.
    derived: BTreeMap<String, Vec<String>>,
    /// The same for the one subquery or CTE the FROM reads, when it is the
    /// only source: its name (none for an unnamed subquery) and columns.
    sole_derived: Option<(Option<String>, Vec<String>)>,
    /// The qualifier and columns of every source, in order, when the FROM reads
    /// several tables, subqueries or CTEs that all have both, joined by no
    /// column names.
    all_sources: Option<Vec<Qualified>>,
}

impl QualifyWildcards<'_> {
    /// The name and columns of a subquery, of a reference to a CTE, or of a
    /// table with a column list after its alias, when the columns are known.
    fn derived_source(&self, factor: &TableFactor) -> Option<(Option<String>, Vec<String>)> {
        match factor {
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let named = |name: &ObjectName| self.named_columns(name, &[]);
                let columns =
                    query_columns(subquery, &named).or_else(|| values_columns(&subquery.body))?;
                Some((
                    alias.as_ref().map(|a| a.name.value.clone()),
                    listed(alias.as_ref(), columns)?,
                ))
            }
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => {
                let list = alias.as_ref().filter(|a| !a.columns.is_empty());
                if !self.sql.is_cte(name) {
                    let list = list?;
                    let full = (self.resolve)(&ObjName(parts(name))).0;
                    let columns = listed(Some(list), (self.columns)(&full)?)?;
                    return Some((Some(list.name.value.clone()), columns));
                }
                // Snowflake ignores a list after a reference to a CTE.
                let [ObjectNamePart::Identifier(id)] = name.0.as_slice() else {
                    return None;
                };
                let columns = self.ctes.get(&id.value)?.clone()?;
                let name = alias.as_ref().map_or(&id.value, |a| &a.name.value);
                Some((Some(name.clone()), columns))
            }
            _ => None,
        }
    }

    /// A source as one of several: a subquery or CTE by its name, a table by
    /// its alias or else its full name.
    fn source(&self, factor: &TableFactor) -> Option<Qualified> {
        // A `GENERATOR` has rows and no columns.
        if crate::aggregates::is_generator(factor) {
            return Some((Vec::new(), Vec::new()));
        }
        if let Some((name, columns)) = self.derived_source(factor) {
            return Some((name.into_iter().collect(), columns));
        }
        match factor {
            // Not a table as it was at another time, whose columns may differ.
            TableFactor::Table {
                name,
                alias,
                args: None,
                version: None,
                ..
            } if !self.sql.is_cte(name) => {
                let full = (self.resolve)(&ObjName(parts(name))).0;
                let columns = (self.columns)(&full)?;
                let qualifier = alias.as_ref().map(|a| vec![a.name.value.clone()]);
                Some((qualifier.unwrap_or(full), columns))
            }
            _ => None,
        }
    }

    /// The sources of `from`, when there are several and all are known.
    fn all_sources(&self, from: &[TableWithJoins]) -> Option<Vec<Qualified>> {
        let by_column = |join: &sqlparser::ast::Join| {
            !matches!(
                crate::using::constraint(&join.join_operator),
                Some(JoinConstraint::On(_) | JoinConstraint::None) | None
            ) || matches!(
                join.join_operator,
                JoinOperator::LeftSemi(_)
                    | JoinOperator::LeftAnti(_)
                    | JoinOperator::RightSemi(_)
                    | JoinOperator::RightAnti(_)
            )
        };
        if from.iter().flat_map(|f| &f.joins).any(by_column) {
            return None;
        }
        let sources = from
            .iter()
            .flat_map(|f| std::iter::once(&f.relation).chain(f.joins.iter().map(|j| &j.relation)))
            .map(|factor| self.source(factor))
            .collect::<Option<Vec<_>>>()?;
        // A subquery without a name has columns that only their names tell.
        let nameless_is_apart = sources
            .iter()
            .enumerate()
            .all(|(at, (qualifier, columns))| {
                let mut others = sources.iter().enumerate().filter(|(other, _)| *other != at);
                !qualifier.is_empty()
                    || others.all(|(_, (_, theirs))| columns.iter().all(|c| !theirs.contains(c)))
            });
        (sources.len() > 1 && nameless_is_apart).then_some(sources)
    }

    fn scope(&self, factor: &TableFactor, scope: &mut Scope) {
        if let Some((Some(name), columns)) = self.derived_source(factor) {
            scope.derived.insert(name, columns);
        }
        match factor {
            TableFactor::Table { name, alias, .. } => {
                if let Some(alias) = alias {
                    scope.names.insert(alias.name.value.clone());
                    if !self.sql.is_cte(name) {
                        scope.aliased.insert(
                            alias.name.value.clone(),
                            (self.resolve)(&ObjName(parts(name))).0,
                        );
                    }
                } else if self.sql.is_cte(name) {
                    scope.names.extend(parts(name));
                } else {
                    scope.tables.push((self.resolve)(&ObjName(parts(name))).0);
                }
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                if let Some(alias) = alias {
                    scope.names.insert(alias.name.value.clone());
                }
                self.scope(&table_with_joins.relation, scope);
                for join in &table_with_joins.joins {
                    self.scope(&join.relation, scope);
                }
            }
            TableFactor::Derived {
                alias: Some(alias), ..
            } => {
                scope.names.insert(alias.name.value.clone());
            }
            _ => {}
        }
    }

    /// `* RENAME …` and `t.* RENAME …` as the table's columns, each aliased
    /// with its new name: the engine has no `RENAME`, and only the service
    /// knows a table's columns (#145). Any other item, and a wildcard over
    /// something that isn't a table, stays as it is.
    fn expand_rename(&self, item: SelectItem, scope: &Scope) -> Vec<SelectItem> {
        let has_rename = matches!(&item,
            SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard(_, o) if o.opt_rename.is_some());
        if !has_rename {
            return vec![item];
        }
        match self.expand(&item, scope, false) {
            Some(items) if self.budget.renames(items.len()) => items,
            _ => vec![item],
        }
    }

    /// The columns of the subquery or CTE a wildcard reads, and the
    /// qualifier to name them by.
    fn derived_columns(
        qualifier: Option<&ObjectName>,
        scope: &Scope,
    ) -> Option<(Vec<String>, Vec<Ident>)> {
        let (name, columns) = match qualifier {
            None => scope.sole_derived.clone()?,
            Some(name) => match parts(name).as_slice() {
                [one] => (Some(one.clone()), scope.derived.get(one)?.clone()),
                _ => return None,
            },
        };
        Some((
            columns,
            name.into_iter()
                .map(|n| Ident::with_quote('"', n))
                .collect(),
        ))
    }

    /// A plain `*` as the columns of all the sources of the FROM, each under its
    /// source, when they are several.
    fn of_all(&self, item: &SelectItem, scope: &Scope) -> Option<Vec<SelectItem>> {
        let plain =
            matches!(item, SelectItem::Wildcard(o) if *o == WildcardAdditionalOptions::default());
        let sources = scope.all_sources.as_ref().filter(|_| plain)?;
        let count = sources.iter().map(|(_, columns)| columns.len()).sum();
        self.budget.reads(count).then_some(())?;
        let quoted = |name: &String| Ident::with_quote('"', name);
        let items = sources.iter().flat_map(|(qualifier, columns)| {
            columns.iter().map(move |column| {
                let mut ids: Vec<Ident> = qualifier.iter().chain([column]).map(quoted).collect();
                SelectItem::UnnamedExpr(match ids.pop() {
                    Some(column) if ids.is_empty() => Expr::Identifier(column),
                    Some(column) => {
                        ids.push(column);
                        Expr::CompoundIdentifier(ids)
                    }
                    None => Expr::CompoundIdentifier(ids),
                })
            })
        });
        Some(items.collect())
    }

    /// A wildcard as the table's columns (less the excluded ones, with the
    /// renames applied), when the table is one the caller knows the columns
    /// of and the wildcard has no other option. `None` leaves it to the engine.
    /// A subquery or CTE counts only when `derived` is set.
    fn expand(&self, item: &SelectItem, scope: &Scope, derived: bool) -> Option<Vec<SelectItem>> {
        let (qualifier, options) = match item {
            SelectItem::Wildcard(o) => (None, o),
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(n), o) => {
                (Some(n), o)
            }
            _ => return None,
        };
        let named = if derived {
            Self::derived_columns(qualifier, scope)
        } else {
            None
        };
        let table = match qualifier {
            _ if named.is_some() => None,
            None => scope.sole.clone(),
            Some(name) => {
                let written = parts(name);
                match written.as_slice() {
                    [one] if scope.aliased.contains_key(one) => scope.aliased.get(one).cloned(),
                    _ => scope
                        .tables
                        .iter()
                        .find(|full| full.ends_with(&written))
                        .cloned(),
                }
            }
        };
        let (columns, qualifier_ids) = match named {
            Some(named) => named,
            None => (
                table.and_then(|t| (self.columns)(&t))?,
                qualifier
                    .map(|name| {
                        name.0
                            .iter()
                            .filter_map(|p| p.as_ident().cloned())
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
        };
        self.budget.reads(columns.len()).then_some(())?;
        let renames: Vec<(&Ident, &Ident)> = match &options.opt_rename {
            Some(RenameSelectItem::Single(r)) => vec![(&r.ident, &r.alias)],
            Some(RenameSelectItem::Multiple(rs)) => {
                rs.iter().map(|r| (&r.ident, &r.alias)).collect()
            }
            None => Vec::new(),
        };
        let excluded: Vec<&Ident> = match &options.opt_exclude {
            Some(ExcludeSelectItem::Single(n)) => n.0.iter().filter_map(|p| p.as_ident()).collect(),
            Some(ExcludeSelectItem::Multiple(ns)) => ns
                .iter()
                .flat_map(|n| n.0.iter().filter_map(|p| p.as_ident()))
                .collect(),
            None => Vec::new(),
        };
        let mut changed = excluded.iter().chain(renames.iter().map(|(old, _)| old));
        let is_repeated = |name: &Ident| {
            let mut found = columns.iter().filter(|c| column_name(c) == name.value);
            found.nth(1).is_some()
        };
        if changed.any(|name| is_repeated(name)) {
            // An error, which needs the option.
            return None;
        }
        // Options this expansion doesn't apply (`REPLACE`, `ILIKE`, `EXCEPT`),
        // and names that aren't columns or are both excluded and renamed, are
        // the engine's to reject.
        if options.opt_replace.is_some()
            || options.opt_ilike.is_some()
            || options.opt_except.is_some()
            || excluded.iter().any(|e| !columns.contains(&e.value))
            || renames
                .iter()
                .any(|(old, _)| excluded.iter().any(|e| e.value == old.value))
            || renames.iter().any(|(old, _)| !columns.contains(&old.value))
        {
            return None;
        }
        Some(
            columns
                .iter()
                .filter(|c| !excluded.iter().any(|e| e.value == **c))
                .map(|c| {
                    let column = Ident::with_quote('"', c);
                    let expr = if qualifier_ids.is_empty() {
                        Expr::Identifier(column)
                    } else {
                        let mut ids = qualifier_ids.clone();
                        ids.push(column);
                        Expr::CompoundIdentifier(ids)
                    };
                    match renames.iter().find(|(old, _)| old.value == *c) {
                        Some((_, new)) => SelectItem::ExprWithAlias {
                            expr,
                            alias: (*new).clone(),
                        },
                        None => SelectItem::UnnamedExpr(expr),
                    }
                })
                .collect(),
        )
    }

    /// Wildcards that make a result repeat a name (`select *, a from t`):
    /// the engine needs distinct names and a wildcard doesn't say which it
    /// gives, so every wildcard of the SELECT whose columns are known becomes
    /// those columns, and the repeats are aliased as [`column_name`]
    /// describes. A SELECT whose names are distinct stays as it is.
    fn distinct_names(&self, select: &mut Select, scope: &Scope) {
        if !select.projection.iter().any(|i| {
            matches!(
                i,
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
            )
        }) {
            return;
        }
        let items: Vec<SelectItem> = select
            .projection
            .iter()
            .flat_map(|item| {
                self.of_all(item, scope)
                    .or_else(|| self.expand(item, scope, true))
                    .unwrap_or_else(|| vec![item.clone()])
            })
            .collect();
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for item in &items {
            if let Some(name) = result_name(item) {
                *seen.entry(name).or_insert(0) += 1;
            }
        }
        if seen.values().all(|&n| n == 1) || !self.budget.repeats(items.len()) {
            return;
        }
        select.projection = number_repeats(items);
    }

    fn qualify(&self, body: &mut SetExpr) {
        match body {
            SetExpr::Select(select) => {
                let mut scope = Scope::default();
                for from in &select.from {
                    self.scope(&from.relation, &mut scope);
                    for join in &from.joins {
                        self.scope(&join.relation, &mut scope);
                    }
                }
                if let [from] = select.from.as_slice()
                    && from.joins.is_empty()
                    && let TableFactor::Table { name, .. } = &from.relation
                    && !self.sql.is_cte(name)
                {
                    scope.sole = Some((self.resolve)(&ObjName(parts(name))).0);
                }
                if let [from] = select.from.as_slice()
                    && from.joins.is_empty()
                {
                    // A lone `*` over a subquery with a `*` of its own works
                    // as it is.
                    let lone_over_wildcard = select.projection.len() == 1
                        && matches!(&from.relation, TableFactor::Derived { subquery, .. }
                            if known_columns(&subquery.body).is_none()
                                && values_columns(&subquery.body).is_none());
                    if !lone_over_wildcard {
                        scope.sole_derived = self.derived_source(&from.relation);
                    }
                }
                // Only a `*` beside another item can repeat a name that the
                // engine doesn't keep apart by its source.
                if select.projection.len() > 1 {
                    scope.all_sources = self.all_sources(&select.from);
                }
                let projection = std::mem::take(&mut select.projection);
                for item in projection {
                    select.projection.extend(self.expand_rename(item, &scope));
                }
                self.distinct_names(select, &scope);
                // `t.*` as the engine knows the table: with its full name.
                let in_full = |name: &mut ObjectName| {
                    let written = parts(name);
                    if matches!(written.as_slice(), [one] if scope.names.contains(one)) {
                        return;
                    }
                    let mut tables = scope.tables.iter();
                    if let Some(full) =
                        tables.find(|t| t.len() > written.len() && t.ends_with(&written))
                    {
                        let idents = full.iter().map(|part| Ident::with_quote('"', part));
                        *name = ObjectName::from(idents.collect::<Vec<_>>());
                    }
                };
                for item in &mut select.projection {
                    if let SelectItem::QualifiedWildcard(
                        SelectItemQualifiedWildcardKind::ObjectName(name),
                        _,
                    ) = item
                    {
                        in_full(name);
                    }
                    crate::star::each_table(item, &in_full);
                }
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.qualify(left);
                self.qualify(right);
            }
            // Another query to the visitor, with CTEs of its own.
            _ => {}
        }
    }
}

impl QualifyWildcards<'_> {
    /// What `name` means where the CTEs `earlier` of the same `WITH` can be
    /// read too: the columns of a CTE, or of a table.
    fn named_columns(
        &self,
        name: &ObjectName,
        earlier: &[(*const Cte, String, Option<Vec<String>>)],
    ) -> Option<(Vec<String>, bool)> {
        if let [ObjectNamePart::Identifier(id)] = name.0.as_slice() {
            let found = match earlier.iter().rev().find(|d| d.1 == id.value) {
                Some(cte) => Some(&cte.2),
                None => self.ctes.get(&id.value),
            };
            if let Some(columns) = found {
                return Some((columns.clone().unwrap_or_default(), true));
            }
        }
        // A CTE of that name elsewhere in the statement: what it is here isn't told.
        if self.sql.is_cte(name) {
            return None;
        }
        let full = (self.resolve)(&ObjName(parts(name))).0;
        (self.columns)(&full).map(|columns| (columns, false))
    }

    /// The name and columns of each CTE of the `WITH` of `query`, each of which
    /// can read those before it.
    fn cte_columns(&self, query: &Query) -> Vec<(*const Cte, String, Option<Vec<String>>)> {
        let mut defined: Vec<(*const Cte, String, Option<Vec<String>>)> = Vec::new();
        for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
            let visible = |name: &ObjectName| self.named_columns(name, &defined);
            let columns = after_list(query_columns(&cte.query, &visible), &cte.alias.columns);
            let name = cte.alias.name.value.clone();
            defined.push((std::ptr::from_ref(cte), name, columns));
        }
        defined
    }
}

impl VisitorMut for QualifyWildcards<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        let defined = self.cte_columns(query);
        self.ctes.enter(query, |cte| {
            let at = std::ptr::from_ref(cte);
            let mut found = defined.iter();
            found.find(|(of, ..)| *of == at).and_then(|d| d.2.clone())
        });
        self.qualify(&mut query.body);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.ctes.leave(query);
        ControlFlow::Continue(())
    }
}

/// Collects the names `WITH` defines anywhere in a query.
struct CteNames(BTreeSet<String>);

impl Visitor for CteNames {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if let Some(with) = &query.with {
            self.0
                .extend(with.cte_tables.iter().map(|c| c.alias.name.value.clone()));
        }
        ControlFlow::Continue(())
    }
}

/// A bind value as a SQL literal. Built from the bind's type and value by the
/// service; rendered by sqlparser, which does the quoting, so a value can never
/// change the statement's structure.
#[derive(Debug, Clone, PartialEq)]
pub enum BindLiteral {
    /// NULL.
    Null,
    /// A number, already validated, as decimal text (`12.50`, `-3`, `1e3`).
    Number(String),
    /// Text (quoted when rendered).
    Text(String),
    /// TRUE / FALSE.
    Boolean(bool),
    /// `CAST('<text>' AS <ty>)`, or `CAST(NULL AS <ty>)` without text: a value
    /// whose type is not one a plain literal has (dates, times, timestamps,
    /// binary). `ty` is a type name the service builds, such as `DATE`.
    Cast {
        /// The value as text.
        text: Option<String>,
        /// The type to cast to.
        ty: String,
    },
    /// A VARIANT, ARRAY or OBJECT, as its JSON.
    Json {
        /// The value as text.
        text: String,
        /// The type to cast to.
        ty: String,
    },
}

impl BindLiteral {
    pub(crate) fn into_expr(self) -> snowmock_core::SfResult<Expr> {
        use sqlparser::ast::Value as V;
        Ok(Expr::value(match self {
            Self::Null => V::Null,
            Self::Number(n) => V::Number(n, false),
            Self::Text(t) => string_literal(t),
            Self::Boolean(b) => V::Boolean(b),
            Self::Cast { text, ty } => {
                // Bytes are read alike whatever BINARY_INPUT_FORMAT is.
                let literal = if ty.starts_with("BINARY") {
                    V::HexStringLiteral
                } else {
                    string_literal
                };
                return cast_expr(text.map(literal), &ty);
            }
            Self::Json { text, ty } => return json_expr(text, &ty),
        }))
    }
}

/// A string value as a literal that prints back the same text. sqlparser
/// prints a quoted string with only the quote doubled, and the engine's SQL
/// reader treats a backslash as an escape, so a text with a backslash goes in
/// dollar quotes, which have no escapes.
pub(crate) fn string_literal(text: String) -> sqlparser::ast::Value {
    use sqlparser::ast::{DollarQuotedString, Value as V};
    if !text.contains('\\') {
        return V::SingleQuotedString(text);
    }
    let mut tag = String::new();
    while text.contains(&format!("${tag}$")) {
        tag.push('t');
    }
    V::DollarQuotedString(DollarQuotedString {
        value: text,
        tag: (!tag.is_empty()).then_some(tag),
    })
}

/// `PARSE_JSON(<text>)` as a `ty`, with the text put in as a value.
fn json_expr(text: String, ty: &str) -> snowmock_core::SfResult<Expr> {
    let sql = format!("CAST(PARSE_JSON('') AS {ty})");
    let mut expr = engine_expr_of(limits::parse_expr(&sql)?).0;
    let mut literal = Some(string_literal(text));
    let _ = crate::walk::visit_expressions_mut(&mut expr, |e| {
        if let Expr::Value(v) = e
            && matches!(&v.value, sqlparser::ast::Value::SingleQuotedString(s) if s.is_empty())
            && let Some(literal) = literal.take()
        {
            v.value = literal;
        }
        ControlFlow::<()>::Continue(())
    });
    Ok(expr)
}

/// `CAST(<text> AS <ty>)`, normalised like any cast in a query. The text is
/// put into the tree as a value, never re-read as SQL, so no character in it
/// (quotes, backslashes) can change its meaning.
fn cast_expr(value: Option<sqlparser::ast::Value>, ty: &str) -> snowmock_core::SfResult<Expr> {
    let sql = format!("CAST(NULL AS {ty})");
    let mut expr = sqlparser::parser::Parser::new(&sqlparser::dialect::SnowflakeDialect {})
        .try_with_sql(&sql)
        .and_then(|mut p| p.parse_expr())
        .map_err(|e| snowmock_core::SfError::internal(format!("{sql}: {e}")))?;
    if let (Some(value), Expr::Cast { expr: inner, .. }) = (value, &mut expr) {
        **inner = Expr::value(value);
    }
    let _ = VisitMut::visit(
        &mut expr,
        &mut Normalize {
            source: OnDemand::of(&sql),
            values_seen: 0,
            staged: false,
            calls: false,
            is_table: false,
            decfloat: Decfloat::Refused,
        },
    );
    Ok(expr)
}

/// Replaces placeholders in `node` with literals from `value(position,
/// placeholder)`; `?` is numbered in order of appearance, `:n` names `n`.
fn substitute<T: Visit + VisitMut>(
    node: &mut T,
    value: &dyn Fn(usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
) -> snowmock_core::SfResult<()> {
    let mut positions = Positions::new();
    let mut failure = None;
    let mut counts = crate::row_counts::Placed::default();
    counts.find(node);
    let _ = crate::walk::visit_expressions_mut(node, |e| {
        let Expr::Value(v) = e else {
            return ControlFlow::Continue(());
        };
        let sqlparser::ast::Value::Placeholder(p) = &v.value else {
            return ControlFlow::Continue(());
        };
        let (at, written) = (v.span.start, p);
        let literal = positions
            .position(p)
            .ok_or_else(|| snowmock_core::SfError::not_supported(format!("bind placeholder {p}")))
            .and_then(|pos| value(pos, &Placeholder::new(p, at)))
            .and_then(BindLiteral::into_expr)
            .and_then(|expr| counts.check(at, written, &expr).map(|()| expr));
        match literal {
            Ok(expr) => {
                *e = expr;
                ControlFlow::Continue(())
            }
            Err(err) => {
                failure = Some(err);
                ControlFlow::Break(())
            }
        }
    });
    failure.map_or(Ok(()), Err)
}

/// A constant of a `VALUES` list, as [`SqlQuery::constant_rows`] gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Constant<'a> {
    /// `NULL`.
    Null,
    /// A string, without its quotes.
    Text(&'a str),
    /// A number as written, after `-` if `negative`.
    Number {
        /// Its digits, with a point or without.
        digits: &'a str,
        /// Whether a `-` stands before it.
        negative: bool,
    },
    /// `TRUE` or `FALSE`.
    Boolean(bool),
    /// The digits of `X'..'`, as written.
    Hex(&'a str),
}

/// Whether an expression of `query` names `alias`.
fn reads(query: &sqlparser::ast::Query, alias: &sqlparser::ast::Ident) -> bool {
    let name = &alias.value;
    let mut read = false;
    let _ = crate::walk::visit_expressions(query, |e| {
        if let Expr::Identifier(ident) = e
            && ident.value.eq_ignore_ascii_case(name)
        {
            read = true;
        }
        ControlFlow::<()>::Continue(())
    });
    read
}

/// The constant that `e` is, if it is one.
fn constant(e: &Expr) -> Option<Constant<'_>> {
    use sqlparser::ast::{UnaryOperator, Value as V};
    let signed = match e {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => Some((expr.as_ref(), true)),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => Some((expr.as_ref(), false)),
        _ => None,
    };
    if let Some((inner, negative)) = signed {
        let digits = plain_number(inner)?;
        return Some(Constant::Number { digits, negative });
    }
    let number = |digits| Constant::Number {
        digits,
        negative: false,
    };
    let Expr::Value(v) = e else {
        return plain_number(e).map(number);
    };
    match &v.value {
        V::Null => Some(Constant::Null),
        V::Boolean(b) => Some(Constant::Boolean(*b)),
        V::SingleQuotedString(text) => Some(Constant::Text(text)),
        V::DollarQuotedString(text) => Some(Constant::Text(&text.value)),
        V::Number(..) => plain_number(e).map(number),
        V::HexStringLiteral(digits) => Some(Constant::Hex(digits)),
        _ => None,
    }
}

/// The digits of `e`, if it is a number without an exponent.
fn plain_number(e: &Expr) -> Option<&str> {
    // The compiler casts a number below 1 to the decimal type of its digits,
    // which changes nothing in its value. No other cast is a constant.
    if let Expr::Cast {
        kind: CastKind::Cast,
        expr,
        data_type: DataType::Decimal(ExactNumberInfo::PrecisionAndScale(p, s)),
        format: None,
        ..
    } = e
    {
        let digits = plain_number(expr)?;
        let places = digits.strip_prefix("0.")?.len();
        let own = u64::try_from(places).is_ok_and(|places| *p == places + 1)
            && i64::try_from(places).is_ok_and(|places| *s == places);
        return own.then_some(digits);
    }
    let Expr::Value(v) = e else {
        return None;
    };
    match &v.value {
        sqlparser::ast::Value::Number(digits, false)
            if digits.bytes().all(|b| b.is_ascii_digit() || b == b'.') =>
        {
            Some(digits)
        }
        _ => None,
    }
}

/// A reference to a session variable inside a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariableRef<'a> {
    /// `$name`, with the canonical name.
    Dollar(&'a str),
    /// `GETVARIABLE('name')`, with the name as written.
    Get(&'a str),
    /// `GETVARIABLE(<expression>)`, with the expression as SQL text (any
    /// `$name` in it already replaced). The caller computes the name.
    GetComputed(&'a str),
}

/// Replaces `$name` and `GETVARIABLE('name')` in `node` with literals from
/// `value(reference, placeholder)`.
fn substitute_variables<T: Visit + VisitMut>(
    node: &mut T,
    value: &dyn Fn(VariableRef<'_>, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
) -> snowmock_core::SfResult<()> {
    let mut failure = None;
    let mut counts = crate::row_counts::Placed::default();
    counts.find(node);
    let _ = crate::walk::visit_expressions_mut(node, |e| {
        let mut computed = None;
        let (name, get, at) = match &*e {
            Expr::Value(v) => {
                let sqlparser::ast::Value::Placeholder(p) = &v.value else {
                    return ControlFlow::Continue(());
                };
                let Some(name) = crate::select::variable_name(p) else {
                    return ControlFlow::Continue(());
                };
                (name, false, Placeholder::new(p, v.span.start))
            }
            Expr::Function(f) => {
                let at = Placeholder {
                    text: "GETVARIABLE".to_string(),
                    line: 1,
                    position: 0,
                };
                if let Some(name) = crate::select::getvariable_literal(f) {
                    (name, true, at)
                } else if let Some(arg) = crate::select::getvariable_computed(f) {
                    computed = Some(arg);
                    (String::new(), true, at)
                } else {
                    return ControlFlow::Continue(());
                }
            }
            _ => return ControlFlow::Continue(()),
        };
        let reference = if let Some(arg) = &computed {
            VariableRef::GetComputed(arg)
        } else if get {
            VariableRef::Get(&name)
        } else {
            VariableRef::Dollar(&name)
        };
        let counted = |expr| match e {
            Expr::Value(v) => match &v.value {
                sqlparser::ast::Value::Placeholder(p) => {
                    counts.check(v.span.start, p, &expr).map(|()| expr)
                }
                _ => Ok(expr),
            },
            _ => Ok(expr),
        };
        match value(reference, &at)
            .and_then(BindLiteral::into_expr)
            .and_then(counted)
        {
            Ok(expr) => {
                *e = expr;
                ControlFlow::Continue(())
            }
            Err(err) => {
                failure = Some(err);
                ControlFlow::Break(())
            }
        }
    });
    failure.map_or(Ok(()), Err)
}

/// What a query has that makes its text longer when it is rendered.
#[derive(Debug, Default)]
struct WrittenOut {
    needed: bool,
    relations: usize,
    wildcards: usize,
}

impl Visitor for WrittenOut {
    type Break = ();

    fn pre_visit_relation(&mut self, _: &ObjectName) -> ControlFlow<()> {
        self.relations += 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        for item in &select.projection {
            if let SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) = item
            {
                self.wildcards += 1;
                self.needed |= *options != WildcardAdditionalOptions::default();
            }
        }
        self.needed |= select.from.iter().any(crate::using::merges);
        ControlFlow::Continue(())
    }
}

/// A query over tables, normalised for the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlQuery {
    pub(crate) query: Box<Query>,
    /// Names defined by `WITH` anywhere in the query: not tables.
    pub(crate) ctes: BTreeSet<String>,
    /// Tables' names in the statement and what the query calls them instead.
    short: Vec<(ObjName, String)>,
    /// The query, or a view put into it, has `$n`. Told before
    /// normalisation, which writes it like a column named `"$n"`.
    pub(crate) places: bool,
    /// The same for a quoted `"$n"`.
    pub(crate) quoted_places: bool,
}

impl SqlQuery {
    /// The columns that are a string constant, or `NULL`, in every `SELECT` of
    /// the query, up to the first `*`.
    #[must_use]
    pub fn string_constants(&self) -> Vec<usize> {
        constant_columns(&self.query.body)
    }

    /// Normalises `query`, parsed from `sql` (see the module docs). Computed
    /// items are named from `sql`, the text the client sent.
    #[must_use]
    pub fn new(mut query: Query, sql: &str) -> Self {
        flatten::number_binds(&mut query, sql);
        crate::cte_names::settle(&mut query);
        let places = crate::staged::has_places(&query);
        let quoted_places = crate::staged::has_quoted_places(&query);
        let staged = places || crate::staged::reads(&query);
        let decfloat = if sorts_by_decfloat(&query) {
            Decfloat::Kept
        } else {
            Decfloat::Refused
        };
        let _ = VisitMut::visit(
            &mut query,
            &mut Normalize {
                source: OnDemand::of(sql),
                values_seen: 0,
                staged,
                calls: true,
                is_table: false,
                decfloat,
            },
        );
        crate::cte_names::drop_lists(&mut query);
        let mut query = Self {
            query: Box::new(query),
            ctes: BTreeSet::new(),
            short: Vec::new(),
            places,
            quoted_places,
        };
        query.note_ctes();
        query
    }

    /// Notes the names that its `WITH` clauses define.
    pub(crate) fn note_ctes(&mut self) {
        let mut ctes = CteNames(std::mem::take(&mut self.ctes));
        let _ = Visit::visit(&self.query, &mut ctes);
        self.ctes = ctes.0;
    }

    /// Notes that the query has the alias on the right for the table on the
    /// left. The statement doesn't, so `<table>.NEXTVAL` can still be in it.
    pub(crate) fn with_short_names(mut self, names: &[(ObjectName, Ident)]) -> Self {
        self.short = names
            .iter()
            .map(|(name, alias)| {
                (
                    crate::sequence::table_name(name),
                    crate::names::canon(alias),
                )
            })
            .collect();
        self
    }

    /// The tables that the query calls by another name than its statement:
    /// that of the statement, and the query's.
    #[must_use]
    pub fn short_names(&self) -> &[(ObjName, String)] {
        &self.short
    }

    pub(crate) fn query(&self) -> &Query {
        &self.query
    }

    pub(crate) fn query_mut(&mut self) -> &mut Query {
        &mut self.query
    }

    pub(crate) fn is_cte(&self, name: &ObjectName) -> bool {
        matches!(name.0.as_slice(), [ObjectNamePart::Identifier(id)] if self.ctes.contains(&id.value))
    }

    /// The tables the query reads, canonical, without duplicates or CTE names.
    #[must_use]
    pub fn tables(&self) -> Vec<ObjName> {
        let mut out: Vec<ObjName> = Vec::new();
        let _ = visit_relations(&self.query, |rel| {
            if !self.is_cte(rel) {
                let name = ObjName(
                    rel.0
                        .iter()
                        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
                        .collect(),
                );
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            ControlFlow::<()>::Continue(())
        });
        out
    }

    /// About how many columns the `USING` and `NATURAL` joins and the wildcards with
    /// options take, here or in the engine, if no table has more than `widest`. Rather too
    /// many: as if each wildcard read all tables. `WITH` queries can be wider than any
    /// table, and other wildcards are written out too: a [`Budget`] counts all of that.
    fn written_columns(&self, widest: usize) -> usize {
        let mut names = WrittenOut::default();
        let _ = Visit::visit(&self.query, &mut names);
        if names.needed {
            widest
                .saturating_mul(names.relations)
                .saturating_mul(names.wildcards.max(1))
        } else {
            0
        }
    }

    /// SQL text for the engine, with every table reference replaced by the
    /// fully qualified name `resolve` returns for it. A `USING` or `NATURAL`
    /// join stays as written, and the engine gives it another key than
    /// Snowflake: queries are run from [`render_checked`](Self::render_checked).
    #[must_use]
    pub fn render(&self, resolve: &dyn Fn(&ObjName) -> ObjName) -> String {
        self.render_with_columns(resolve, &|_| None)
    }

    /// [`render`](Self::render), with the columns of a table (by the full name
    /// `resolve` gives it) so that `* RENAME` can be expanded.
    #[must_use]
    pub fn render_with_columns(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
    ) -> String {
        // Too many columns are an error only for `render_checked`.
        let budget = Budget::full();
        let mut sampled = self.clone();
        // A sample that Snowflake refuses stays, and fails in the engine.
        let _ = crate::sample::rewrite(&mut sampled.query, &self.ctes);
        let mut query = sampled.rendered(resolve, columns, &budget);
        let _ = crate::unnamed::hide_inner_names(&mut query, columns, &budget);
        sql_text(query)
    }

    /// [`render_with_columns`](Self::render_with_columns), with the keys of
    /// `USING` and `NATURAL` joins as Snowflake has them (`using.rs`), failing
    /// as Snowflake does when the query names a column that a result repeats.
    ///
    /// # Errors
    /// `002028` / `42601` for an ambiguous column name, `002004` / `42601` for
    /// a key that a side of a join doesn't have.
    pub fn render_checked(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
    ) -> snowmock_core::SfResult<String> {
        self.render_within(resolve, columns, &Budget::full())
    }

    /// [`render_checked`](Self::render_checked) for a statement that stays short: `None`,
    /// before the memory is used, when it would be written out to many columns. No table
    /// that it reads has more than `widest`.
    ///
    /// # Errors
    /// Those of `render_checked`.
    pub fn render_short(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
        widest: usize,
    ) -> snowmock_core::SfResult<Option<String>> {
        let budget = Budget::short();
        if !budget.fits(self.written_columns(widest)) {
            return Ok(None);
        }
        let rendered = self.render_within(resolve, columns, &budget);
        if budget.check().is_err() {
            return Ok(None);
        }
        rendered.map(Some)
    }

    fn render_within(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
        budget: &Budget,
    ) -> snowmock_core::SfResult<String> {
        // The engine would read the table as it is now.
        if self.has_versions() {
            return Err(snowmock_core::SfError::not_supported(
                "AT or BEFORE in this place",
            ));
        }
        let mut merged = self.clone();
        crate::sample::rewrite(&mut merged.query, &self.ctes)?;
        // A sample is a random choice by now.
        crate::computed_once::mark(&mut merged.query)?;
        crate::using::rewrite(&mut merged.query, self, resolve, columns, budget)?;
        let mut query = merged.rendered(resolve, columns, budget);
        budget.check()?;
        crate::unnamed::hide_inner_names(&mut query, columns, budget)?;
        crate::aliases::expand(&mut query, columns)?;
        crate::group_keys::resolve_positions(&mut query)?;
        crate::group_keys::name_apart(&mut query, columns);
        crate::group_keys::write_out_sets(&mut query, columns);
        crate::group_keys::check_sorted(&query)?;
        crate::group_keys::sort_by_alias(&mut query);
        crate::one_key::rename_further_in(&mut query, self, resolve);
        crate::one_key::uncover_full_names(&mut query, self, resolve);
        crate::one_key::check_changed_names(&query, self, resolve)?;
        for name in crate::ambiguous::check(&query, columns)? {
            crate::one_key::rename_table(&mut query, &name);
        }
        Ok(sql_text(query))
    }

    /// When the columns are too many for `budget`, some wildcards stay as they are.
    fn rendered(
        &self,
        resolve: &dyn Fn(&ObjName) -> ObjName,
        columns: &ColumnsOf<'_>,
        budget: &Budget,
    ) -> Query {
        let mut query = self.query.clone();
        crate::calls::unmark(&mut *query);
        let _ = VisitMut::visit(
            &mut *query,
            &mut QualifyWildcards {
                sql: self,
                resolve,
                columns,
                ctes: Ctes::new(),
                budget,
            },
        );
        let _ = crate::walk::visit_relations_mut(&mut *query, |rel| {
            if !self.is_cte(rel) {
                let name = ObjName(
                    rel.0
                        .iter()
                        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
                        .collect(),
                );
                *rel = ObjectName::from(
                    resolve(&name)
                        .0
                        .into_iter()
                        .map(|part| Ident::with_quote('"', part))
                        .collect::<Vec<_>>(),
                );
            }
            ControlFlow::<()>::Continue(())
        });
        *query
    }

    /// The query with every session variable (`$name`, `GETVARIABLE('name')`)
    /// replaced by the literal `value` returns for it.
    ///
    /// # Errors
    /// Whatever `value` returns (e.g. `002211` for a variable that is not set).
    pub fn with_variables(
        &self,
        value: &dyn Fn(VariableRef<'_>, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
    ) -> snowmock_core::SfResult<Self> {
        let mut out = self.clone();
        substitute_variables(&mut *out.query, value)?;
        Ok(out)
    }

    /// The names the query reads `.NEXTVAL` of: sequences, or tables with a
    /// column of that name (`sequence.rs`).
    #[must_use]
    pub fn sequence_candidates(&self) -> Vec<ObjName> {
        crate::sequence::candidates(&*self.query)
    }

    /// The sequences of the query's `TABLE(GETNEXTVAL(…))`, each with the
    /// place of its name: each has to be a sequence.
    #[must_use]
    pub fn required_sequences(&self) -> Vec<(ObjName, sqlparser::tokenizer::Location)> {
        getnextval::required(&*self.query)
    }

    /// The query with the sequences of its `TABLE(GETNEXTVAL(…))` for which
    /// `resolve` gives one.
    #[must_use]
    pub fn with_required_sequences(
        &self,
        resolve: &dyn Fn(&ObjName) -> Option<crate::sequence::SequenceName>,
    ) -> Self {
        let mut out = self.clone();
        getnextval::replace(&mut *out.query, resolve);
        out
    }

    /// The relations of the query's FROM clauses, whose columns `<name>.NEXTVAL`
    /// can mean instead of a sequence. `table` tells whether the table of a
    /// name has a column `NEXTVAL`.
    #[must_use]
    pub fn relations(&self, table: &dyn Fn(&ObjName) -> bool) -> Vec<crate::sequence::Relation> {
        crate::sequence::relations(&self.query, table)
    }

    /// The query with each `<name>.NEXTVAL` for which `resolve` gives a
    /// sequence replaced by a call of the engine's function for it. Any other
    /// is a column; `short` gives the query's name of its table, if that is
    /// one of [`Self::short_names`].
    #[must_use]
    pub fn with_sequences(
        &self,
        resolve: &dyn Fn(&ObjName) -> Option<crate::sequence::SequenceName>,
        short: &dyn Fn(&ObjName) -> Option<String>,
    ) -> Self {
        let mut out = self.clone();
        crate::sequence::replace(&mut *out.query, resolve);
        if !self.short.is_empty() {
            crate::sequence::shorten(&mut *out.query, short);
        }
        out
    }

    /// The query with every placeholder replaced by its bind's literal.
    ///
    /// # Errors
    /// Whatever `value` returns (e.g. `002049` for a missing bind).
    pub fn bind(
        &self,
        value: &dyn Fn(usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
    ) -> snowmock_core::SfResult<Self> {
        let mut out = self.clone();
        substitute(&mut *out.query, value)?;
        Ok(out)
    }

    /// Array binding (bulk INSERT): a one-row `VALUES (?, ...)` repeated
    /// `rows` times, row `r` taking its values from `value(r, position,
    /// placeholder)`.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` unless the query is a one-row `VALUES` list; whatever
    /// `value` returns.
    pub fn bind_rows(
        &self,
        rows: usize,
        value: &dyn Fn(usize, usize, &Placeholder) -> snowmock_core::SfResult<BindLiteral>,
    ) -> snowmock_core::SfResult<Self> {
        let SetExpr::Values(values) = self.query.body.as_ref() else {
            return Err(snowmock_core::SfError::not_supported(
                "array binding outside INSERT ... VALUES",
            ));
        };
        let [template] = values.rows.as_slice() else {
            return Err(snowmock_core::SfError::not_supported(
                "array binding with more than one VALUES row",
            ));
        };
        let mut expanded = Vec::with_capacity(rows);
        for r in 0..rows {
            let mut row = template.clone();
            substitute(&mut row, &|pos, p| value(r, pos, p))?;
            expanded.push(row);
        }
        let mut out = self.clone();
        if let SetExpr::Values(v) = out.query.body.as_mut() {
            v.rows = expanded;
        }
        Ok(out)
    }

    /// The positions of the placeholders whose every use is a whole value of a
    /// column for which `wanted` answers, counted from 0: a cell of a `VALUES`
    /// list or an item of a `SELECT` list without `*`. None where the column
    /// that a placeholder lands in can't be told.
    #[must_use]
    pub fn placeholders_only_in(&self, wanted: &dyn Fn(usize) -> bool) -> BTreeSet<usize> {
        // Each use stands for its position, so the numbering is that of a bind.
        const MARK: &str = "\u{1}placeholder ";
        let uses = RefCell::new(BTreeMap::<usize, usize>::new());
        let Ok(marked) = self.bind(&|position, _| {
            *uses.borrow_mut().entry(position).or_default() += 1;
            Ok(BindLiteral::Text(format!("{MARK}{position}")))
        }) else {
            return BTreeSet::new();
        };
        let marked_at = |cell: &Expr| match cell_value(cell) {
            Expr::Value(v) => match &v.value {
                sqlparser::ast::Value::SingleQuotedString(text) => text
                    .strip_prefix(MARK)
                    .and_then(|p| p.parse::<usize>().ok()),
                _ => None,
            },
            _ => None,
        };
        let rows: Vec<Vec<&Expr>> = match marked.query.body.as_ref() {
            SetExpr::Values(values) => values.rows.iter().map(|row| row.iter().collect()).collect(),
            SetExpr::Select(select) => {
                let items = select.projection.iter().map(|item| match item {
                    SelectItem::UnnamedExpr(e) => Some(e),
                    // Read by its alias, the value goes to another place too.
                    SelectItem::ExprWithAlias { expr, alias } => {
                        (!reads(&marked.query, alias)).then_some(expr)
                    }
                    _ => None,
                });
                items.collect::<Option<Vec<_>>>().into_iter().collect()
            }
            _ => Vec::new(),
        };
        let mut found = BTreeMap::<usize, usize>::new();
        for row in &rows {
            for (column, cell) in row.iter().enumerate() {
                // Rows of a list share the column's type: all of them or none.
                if wanted(column)
                    && let Some(position) = marked_at(cell)
                    && rows
                        .iter()
                        .all(|other| other.get(column).is_some_and(|c| marked_at(c).is_some()))
                {
                    *found.entry(position).or_default() += 1;
                }
            }
        }
        let uses = uses.into_inner();
        found
            .into_iter()
            .filter(|(position, count)| uses.get(position) == Some(count))
            .map(|(position, _)| position)
            .collect()
    }

    /// For a `VALUES` list: the same rows with every value cast to text.
    ///
    /// Snowflake converts each inserted value to its *target column's* type,
    /// while an engine types each `VALUES` column from its rows (`'12.50'`
    /// next to `7` would make the column an integer). Passing text and letting
    /// the INSERT cast to the target type gives Snowflake's behaviour and
    /// errors. `None` when the query is not a bare `VALUES` list.
    #[must_use]
    pub fn values_as_text(&self) -> Option<String> {
        self.values_for_columns(&[], "", true)
    }

    /// [`Self::values_as_text`] for an INSERT of which some target columns are
    /// `VARIANT`, `OBJECT` or `ARRAY`: `semi_structured` has their names and
    /// types, by the position of the value in a row, and `table` is the name
    /// that errors give the table. Without `as_text` the other values keep
    /// their type too.
    ///
    /// A value for such a column keeps its type, because a number is a
    /// `VARIANT` value and a string can't be written to the column. Each cell
    /// is `snowmock_cell(x, column, type, table)`, which the engine's plan takes the
    /// types and the errors from.
    #[must_use]
    pub fn values_for_columns(
        &self,
        semi_structured: &[Option<(String, SfType)>],
        table: &str,
        as_text: bool,
    ) -> Option<String> {
        let quoted =
            |text: &str| Expr::value(sqlparser::ast::Value::SingleQuotedString(text.into()));
        if !self.is_values() {
            return None;
        }
        let plain = self.without_calls();
        let SetExpr::Values(values) = plain.query().body.as_ref() else {
            return None;
        };
        let rows: Vec<String> = values
            .rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let own = cell_value(e);
                        let mut text = sql_text(if as_text { own } else { e }.clone());
                        if as_text && !std::ptr::eq(own, e) {
                            // The cells are text, but a cast keeps the metadata
                            // of its source, which the function hides.
                            text = format!("{LIST_CELL}({text}, {OWN_CELL})");
                        }
                        if let Some(Some((name, ty))) = semi_structured.get(i) {
                            format!(
                                "snowmock_cell({text}, {}, '{ty}', {})",
                                sql_text(quoted(name)),
                                sql_text(quoted(table))
                            )
                        } else if !as_text {
                            text
                        } else {
                            format!("CAST({text} AS VARCHAR)")
                        }
                    })
                    .collect();
                format!("({})", cells.join(", "))
            })
            .collect();
        Some(format!("VALUES {}", rows.join(", ")))
    }

    /// The bind positions of a `VALUES` list of one row that holds nothing
    /// but placeholders, in the row's order. `None` for any other query.
    #[must_use]
    pub fn placeholder_row(&self) -> Option<Vec<usize>> {
        let SetExpr::Values(values) = self.query.body.as_ref() else {
            return None;
        };
        let [row] = values.rows.as_slice() else {
            return None;
        };
        // Nothing around the list, such as `ORDER BY` or `LIMIT`.
        if self.query.to_string() != self.query.body.to_string() {
            return None;
        }
        let mut positions = Positions::new();
        row.iter()
            .map(|e| match e {
                Expr::Value(v) => match &v.value {
                    sqlparser::ast::Value::Placeholder(p) => positions.position(p),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    /// The rows of a `VALUES` list that holds nothing but constants: `NULL`,
    /// strings, numbers without an exponent and booleans. `None` for any other
    /// query, such as one with `ORDER BY`, a cast or `DEFAULT`.
    #[must_use]
    pub fn constant_rows(&self) -> Option<Vec<Vec<Constant<'_>>>> {
        let query = &self.query;
        let around = query.with.is_some()
            || query.order_by.is_some()
            || query.limit_clause.is_some()
            || query.fetch.is_some();
        let SetExpr::Values(values) = query.body.as_ref() else {
            return None;
        };
        if around {
            return None;
        }
        let rows = values.rows.iter();
        // The constant may be in the function of [`wrap_cells`].
        let constant = |cell| constant(cell_value(cell));
        rows.map(|row| row.iter().map(constant).collect()).collect()
    }

    /// Whether the query is a bare `VALUES (...)` list.
    #[must_use]
    pub fn is_values(&self) -> bool {
        matches!(self.query.body.as_ref(), SetExpr::Values(_))
    }

    /// Whether the query is a `VALUES` list with exactly one row (the shape
    /// [`Self::bind_rows`] expands).
    #[must_use]
    pub fn is_single_row_values(&self) -> bool {
        matches!(self.query.body.as_ref(), SetExpr::Values(v) if v.rows.len() == 1)
    }
}

/// Normalises a stand-alone expression (a column DEFAULT, kept as text in the
/// catalog) for the engine, like a query's expressions.
///
/// # Errors
/// `001003` when the text is not an expression.
pub fn engine_expr(text: &str) -> snowmock_core::SfResult<EngineExpr> {
    Ok(engine_expr_of(limits::parse_expr(text)?))
}

/// The string constant that is all of the expression `text`, but for a cast to
/// `VARCHAR`.
#[must_use]
pub fn string_constant(text: &str) -> Option<String> {
    let expr = limits::parse_expr(text).ok()?;
    constant_text(&expr).map(str::to_string)
}

/// Whether `text` is a `NULL` of no type, also as an expression whose results
/// are all the bare word: `(NULL)`, `COALESCE(NULL, NULL)`, `IFF(c, NULL,
/// NULL)`, `DECODE`, a `CASE` and the like. The engine types some of these as a text.
#[must_use]
pub fn is_untyped_null(text: &str) -> bool {
    limits::parse_expr(text).is_ok_and(|expr| untyped_null(&expr))
}

fn untyped_null(expr: &Expr) -> bool {
    match expr {
        Expr::Value(v) => v.value == sqlparser::ast::Value::Null,
        Expr::Nested(inner) => untyped_null(inner),
        Expr::Case {
            conditions,
            else_result,
            ..
        } => {
            conditions.iter().all(|when| untyped_null(&when.result))
                && else_result.as_deref().is_none_or(untyped_null)
        }
        Expr::Function(f) => {
            let FunctionArguments::List(list) = &f.args else {
                return false;
            };
            let name = f.name.to_string().to_ascii_uppercase();
            // Which arguments can be what the call returns.
            let count = list.args.len();
            let result = |at: usize| match name.as_str() {
                "COALESCE" | "NVL" | "IFNULL" | "NULLIF" | "GREATEST" | "LEAST" => Some(true),
                // What comes first is a condition.
                "IFF" | "NVL2" => Some(at > 0),
                // A value, pairs of one to compare and a result, and perhaps
                // a last result.
                "DECODE" => {
                    Some(at > 1 && at.is_multiple_of(2) || at + 1 == count && !at.is_multiple_of(2))
                }
                _ => None,
            };
            list.args
                .iter()
                .enumerate()
                .all(|(at, arg)| match result(at) {
                    Some(false) => true,
                    Some(true) => matches!(
                        arg,
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) if untyped_null(e)
                    ),
                    None => false,
                })
                && count > 0
        }
        _ => false,
    }
}

/// [`SqlQuery::string_constants`].
fn constant_columns(body: &SetExpr) -> Vec<usize> {
    match body {
        SetExpr::Select(select) => select
            .projection
            .iter()
            .map_while(|item| match item {
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    Some(expr)
                }
                _ => None,
            })
            .enumerate()
            .filter(|(_, expr)| {
                constant_text(expr).is_some()
                    || matches!(expr, Expr::Value(v) if v.value == sqlparser::ast::Value::Null)
            })
            .map(|(at, _)| at)
            .collect(),
        SetExpr::Query(query) => constant_columns(&query.body),
        // `BY NAME` matches the columns by their names, not by their places.
        SetExpr::SetOperation { set_quantifier, .. } if is_by_name(*set_quantifier) => Vec::new(),
        SetExpr::SetOperation { left, right, .. } => {
            let right = constant_columns(right);
            let mut left = constant_columns(left);
            left.retain(|at| right.contains(at));
            left
        }
        _ => Vec::new(),
    }
}

/// [`string_constant`] for an expression that is parsed already.
pub(crate) fn constant_text(expr: &Expr) -> Option<&str> {
    use sqlparser::ast::Value;
    match expr {
        Expr::Nested(inner) => constant_text(inner),
        Expr::Cast {
            expr, data_type, ..
        } => {
            let ty = crate::types::sf_type(&data_type.to_string());
            constant_text(expr).filter(|_| matches!(ty, Ok(SfType::Varchar { .. })))
        }
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(text) => Some(text),
            Value::DollarQuotedString(text) => Some(&text.value),
            _ => None,
        },
        _ => None,
    }
}

/// An expression over staged files, normalised like [`engine_expr`]'s.
pub(crate) fn engine_tree(text: &str) -> snowmock_core::SfResult<Expr> {
    let mut expr = limits::parse_expr(text)?;
    let _ = VisitMut::visit(
        &mut expr,
        &mut Normalize {
            source: OnDemand::none(),
            values_seen: 0,
            staged: true,
            calls: false,
            is_table: false,
            decfloat: Decfloat::Refused,
        },
    );
    Ok(expr)
}

/// [`engine_expr`] for an expression that is parsed already.
pub(crate) fn engine_expr_of(mut expr: Expr) -> EngineExpr {
    let _ = VisitMut::visit(
        &mut expr,
        &mut Normalize {
            source: OnDemand::none(),
            values_seen: 0,
            staged: false,
            calls: false,
            is_table: false,
            decfloat: Decfloat::Refused,
        },
    );
    EngineExpr(expr)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::SnowflakeDialect;
    use sqlparser::parser::Parser;

    use super::*;

    fn query(sql: &str) -> SqlQuery {
        let Statement::Query(q) = Parser::parse_sql(&SnowflakeDialect {}, sql)
            .unwrap()
            .remove(0)
        else {
            panic!("not a query")
        };
        SqlQuery::new(*q, sql)
    }

    fn qualify(name: &ObjName) -> ObjName {
        let mut parts = vec!["DB".to_string(), "S".to_string()];
        parts.extend(name.0.iter().skip(name.0.len().saturating_sub(1)).cloned());
        ObjName(parts)
    }

    #[test]
    fn identifiers_are_canonical_quoted_and_aliased() {
        let q =
            query("select a, t.\"Mixed\", count(*), b + 1 as total from t where a > 1 order by a");
        assert_eq!(q.tables(), [ObjName(vec!["T".into()])]);
        assert_eq!(
            q.render(&qualify),
            r#"SELECT "A" AS "A", "T"."Mixed" AS "Mixed", count(*) AS "COUNT(*)", "B" + 1 AS "TOTAL" FROM "DB"."S"."T" WHERE "A" > 1 ORDER BY "A""#
        );
    }

    #[test]
    fn unary_plus_ceil_and_floor_are_renamed_for_the_engine() {
        let q = query(
            "select +5, +a, ceil(a), floor(a), ceil(a, 1), ceil(a to day), \"CEIL\"(a), ceil(a, -1), floor(a, b::int) from t limit 1 offset +2",
        );
        let sql = q.render(&qualify);
        // The names are as written; only the engine call changes.
        for want in [
            r#"snowmock_plus(5) AS "+5""#,
            r#"snowmock_plus("A") AS "+A""#,
            r#"snowmock_ceil("A") AS "CEIL(A)""#,
            r#"snowmock_floor("A") AS "FLOOR(A)""#,
        ] {
            assert!(sql.contains(want), "{want} in {sql}");
        }
        // A scale is passed on; a date part is left for the engine to refuse;
        // a quoted name in upper case is the same function.
        assert!(sql.contains("snowmock_ceil(\"A\", 1)"), "{sql}");
        // Any other scale, with the name as written.
        assert!(
            sql.contains(r#"snowmock_ceil("A", -1) AS "CEIL(A, -1)""#),
            "{sql}"
        );
        assert!(
            sql.contains(
                r#"snowmock_floor("A", CAST("B" AS DECIMAL(38,0))::BIGINT) AS "FLOOR(A, B::INT)""#
            ),
            "{sql}"
        );
        assert!(sql.contains("TO DAY"), "{sql}");
        assert!(
            sql.contains(r#"snowmock_ceil("A") AS """CEIL""(A)""#),
            "{sql}"
        );
        assert!(sql.ends_with("LIMIT 1 OFFSET 2"), "{sql}");
    }

    #[test]
    fn unary_minus_over_a_non_literal_is_renamed_for_the_engine() {
        let q = query("select -a, -(a + 1), -5, -(2.50), - -a, -'1' from t");
        let sql = q.render(&qualify);
        for want in [r#"snowmock_neg("A") AS "-A""#, "snowmock_neg((\"A\" + 1))"] {
            assert!(sql.contains(want), "{want} in {sql}");
        }
        // A literal keeps its sign for the engine's own constant handling.
        assert!(sql.contains("-5"), "{sql}");
        assert!(!sql.contains("snowmock_neg(5)"), "{sql}");
        assert!(!sql.contains("snowmock_neg('1')"), "{sql}");
    }

    #[test]
    fn cast_types_are_spelled_for_the_engine() {
        let q = query(
            "select a::number(10,2), a::int, cast(a as number), try_cast(a as decimal), a::float, a::varchar(3), try_cast(a as int), a::string, \
             a::char, try_cast(a as binary(4)), a::varbinary from t",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT "A"::DECIMAL(10,2) AS "A::NUMBER(10,2)", CAST("A" AS DECIMAL(38,0))::BIGINT AS "A::INT", CAST("A" AS DECIMAL(38,0)) AS "CAST(A AS NUMBER)", TRY_CAST("A" AS DECIMAL(38,0)) AS "TRY_CAST(A AS DECIMAL)", "A"::DOUBLE AS "A::FLOAT", snowmock_cast_varchar("A", 3, false) AS "A::VARCHAR(3)", TRY_CAST(TRY_CAST("A" AS DECIMAL(38,0)) AS BIGINT) AS "TRY_CAST(A AS INT)", snowmock_cast_varchar("A", 134217728, false) AS "A::STRING", snowmock_cast_varchar("A", 1, false) AS "A::CHAR", snowmock_cast_binary("A", 4, true) AS "TRY_CAST(A AS BINARY(4))", snowmock_cast_binary("A", 67108864, false) AS "A::VARBINARY" FROM "DB"."S"."T""#
        );
    }

    #[test]
    fn case_is_marked_for_the_engine() {
        let q = query(
            "select case when a > 1 then 'x' else b end, case a when 1 then case when b then 2 end end from t group by 1, 2",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT snowmock_case(CASE WHEN "A" > 1 THEN 'x' ELSE "B" END) AS "CASE WHEN A > 1 THEN 'X' ELSE B END", snowmock_case(CASE "A" WHEN 1 THEN snowmock_case(CASE WHEN "B" THEN 2 END) END) AS "CASE A WHEN 1 THEN CASE WHEN B THEN 2 END END" FROM "DB"."S"."T" GROUP BY 1, 2"#
        );
    }

    #[test]
    fn decode_is_a_case_where_null_matches_null() {
        let q = query(
            "select decode(a, 1, 'x', null, 'n', 'z'), decode(a, 1, 'x'), decode(a, 1) from t",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT snowmock_case(CASE WHEN "A" IS NOT DISTINCT FROM 1 THEN 'x' WHEN "A" IS NOT DISTINCT FROM NULL THEN 'n' ELSE 'z' END, true) AS "DECODE(A, 1, 'X', NULL, 'N', 'Z')", snowmock_case(CASE WHEN "A" IS NOT DISTINCT FROM 1 THEN 'x' END) AS "DECODE(A, 1, 'X')", decode("A", 1) AS "DECODE(A, 1)" FROM "DB"."S"."T""#
        );
    }

    #[test]
    fn decode_writes_a_long_or_new_value_once() {
        let inner = "decode(decode(decode(a, 1, 2, 2, b, c), 1, 2, 2, b, c), 1, 2, 2, b, c)";
        let sql = query(&format!("select decode({inner}, 1, 'x', 2, 'y') from t")).render(&qualify);
        assert!(sql.starts_with("SELECT snowmock_decode("), "{sql}");
        let sql = query("select decode(random(), a, 'x', 2, 'y') from t").render(&qualify);
        assert!(
            sql.starts_with("SELECT snowmock_decode(random(), "),
            "{sql}"
        );
        // A short value is planned as a `CASE` that repeats it.
        let sql = query("select decode(decode(a, 1, 2), 1, 'x', 2, 'y') from t").render(&qualify);
        assert!(!sql.contains("snowmock_decode"), "{sql}");
    }

    #[test]
    fn casts_to_time_carry_their_scale() {
        let q = query(
            "select a::time(3), cast(a as time), try_cast(a as time(0)), a::time::time(2) from t",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT snowmock_time_scale("A"::TIME, 3) AS "A::TIME(3)", snowmock_time_scale(CAST("A" AS TIME), 9) AS "CAST(A AS TIME)", snowmock_time_scale(TRY_CAST("A" AS TIME), 0) AS "TRY_CAST(A AS TIME(0))", snowmock_time_scale(snowmock_time_scale("A"::TIME, 9)::TIME, 2) AS "A::TIME::TIME(2)" FROM "DB"."S"."T""#
        );
    }

    #[test]
    fn casts_to_timestamps_carry_their_scale() {
        let q = query(
            "select a::timestamp_ntz(3), cast(a as timestamp), try_cast(a as timestamp_ltz), a::timestamp(6) with time zone, a::timestamp_tz from t",
        );
        let sql = q.render(&qualify);
        assert!(
            sql.contains(
                r#"snowmock_timestamp_scale("A"::TIMESTAMP, 3, false) AS "A::TIMESTAMP_NTZ(3)""#
            ),
            "{sql}"
        );
        assert!(
            sql.contains(r#"snowmock_timestamp_scale(CAST("A" AS TIMESTAMP), 9, false)"#),
            "{sql}"
        );
        assert!(
            sql.contains(r#"snowmock_timestamp_scale(snowmock_try_to_ltz("A"), 9, true)"#),
            "{sql}"
        );
        // TIMESTAMP_TZ goes to its own function, which reads the offset.
        assert!(
            sql.contains(r#"snowmock_timestamp_tz("A", 6, false)"#),
            "{sql}"
        );
        assert!(
            sql.contains(r#"snowmock_timestamp_tz("A", 9, false) AS "A::TIMESTAMP_TZ""#),
            "{sql}"
        );
        let sql = query("select try_cast(a as timestamp_tz(3)) from t").render(&qualify);
        assert!(
            sql.contains(r#"snowmock_timestamp_tz("A", 3, true)"#),
            "{sql}"
        );
    }

    /// The Snowflake name of each projected item of the outermost SELECT.
    fn names(sql: &str) -> Vec<String> {
        let SetExpr::Select(select) = query(sql).query.body.as_ref().clone() else {
            panic!("not a SELECT")
        };
        select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => column_name(&alias.value).to_string(),
                other => panic!("not aliased: {other}"),
            })
            .collect()
    }

    /// Recorded on Snowflake in #149.
    #[test]
    fn computed_names_come_from_the_statement_text() {
        assert_eq!(
            names(
                "select a+1, a  +  b, - a, (a+1), ((a)) + 1, 'x'||s, \"a\"+1, \"Mixed\"+1, t.a + 1, \
                 a /* c */ + 1, a\n+\n1, a::number(10,2), a :: int, cast(a as number(4, 2)), abs( a ), \
                 case when a>0 then 'yes' end, count( * ), ?+1, a in (1,2) /* trailing */ from t"
            ),
            [
                "A+1",
                "A  +  B",
                "- A",
                "(A+1)",
                "((A)) + 1",
                "'X'||S",
                "\"A\"+1",
                "\"MIXED\"+1",
                "T.A + 1",
                "A /* C */ + 1",
                "A\n+\n1",
                "A::NUMBER(10,2)",
                "A :: INT",
                "CAST(A AS NUMBER(4, 2))",
                "ABS( A )",
                "CASE WHEN A>0 THEN 'YES' END",
                "COUNT( * )",
                "?+1",
                "A IN (1,2)",
            ]
        );
    }

    #[test]
    fn column_references_and_aliases_keep_their_names() {
        assert_eq!(
            names("select a, t.b, (a), ((t.c)), (\"m\"), a+1 x, a+1 as \"y\", \"Mixed\" from t"),
            ["A", "B", "A", "C", "m", "X", "y", "Mixed"]
        );
    }

    #[test]
    fn computed_names_in_subqueries_ctes_and_set_operations() {
        let sql = query(
            "with c as (select a+1 from t) select b*2 from (select b  +1 b from c) \
             union all select distinct top 2 ?+?, :1 from t",
        )
        .render(&qualify);
        for alias in [
            r#"AS "A+1""#,
            r#"AS "B*2""#,
            r#"AS "B""#,
            r#"AS "?+?""#,
            r#"AS ":1""#,
        ] {
            assert!(sql.contains(alias), "{alias} in {sql}");
        }
    }

    #[test]
    fn computed_names_stop_at_255_characters() {
        let expr = format!("a{}", "+1".repeat(200));
        let name = &names(&format!("select {expr} from t"))[0];
        assert_eq!(name.chars().count(), 255);
        assert!(expr.to_uppercase().starts_with(name.as_str()));
    }

    #[test]
    fn number_literals_are_written_as_snowflake_types_them() {
        let q = query(
            "select 1.50, 007.10, 1.0, 0.000, 1e2, 1.5E-3, .5, 100.250, 12, 1e40, a + 2.50 from t",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT 1.5 AS "1.50", 7.1 AS "007.10", snowmock_digits(1, 1) AS "1.0", snowmock_digits(0, 1) AS "0.000", snowmock_digits(100, 3) AS "1E2", CAST(0.0015 AS DECIMAL(5,4)) AS "1.5E-3", CAST(0.5 AS DECIMAL(2,1)) AS ".5", 100.25 AS "100.250", snowmock_digits(12, 2) AS "12", CAST('1e40' AS DOUBLE) AS "1E40", "A" + 2.5 AS "A + 2.50" FROM "DB"."S"."T""#
        );
    }

    #[test]
    fn values_tables_name_their_columns_column1_upwards() {
        let render = |sql: &str| query(sql).render(&qualify);
        // No alias, a bare alias and a derived table all get COLUMN1.. names.
        for sql in [
            "select column1, column2 from values ('a', 1), ('b', 2)",
            "select v.column1 from values ('a', 1) as v",
            "select column1 from (values ('a', 1))",
        ] {
            let out = render(sql);
            assert!(out.contains(r#"("COLUMN1", "COLUMN2")"#), "{sql}: {out}");
        }
        // Two lists without an alias get different made-up aliases.
        let out = render("select * from values (1) cross join values (2)");
        assert!(
            out.contains(r#""$VALUES1""#) && out.contains(r#""$VALUES2""#),
            "{out}"
        );
        // A column list the query wrote is kept.
        let out = render("select x from values (1), (2) as v(x)");
        assert!(
            out.contains(r#"AS "V" ("X")"#) && !out.contains("COLUMN1"),
            "{out}"
        );
    }

    #[test]
    fn recursive_cte_anchors_widen_their_columns() {
        let q = query(
            "with recursive r(n, s) as (select 1, 'a' union all select n + 1, s from r where n < 3) select n from r",
        );
        assert_eq!(
            q.render(&qualify),
            r#"WITH RECURSIVE "R" ("N", "S") AS (SELECT snowmock_widen(1) AS "1", 'a' AS "'A'" UNION ALL SELECT "N" + 1 AS "N + 1", "S" AS "S" FROM "R" AS "R" WHERE "N" < 3) SELECT "N" AS "N" FROM "R""#
        );
        for sql in [
            "with r as (select 1 n union all select 2) select n from r",
            "with recursive a as (select 1 x union all select 2) select x from a",
        ] {
            assert!(
                !query(sql).render(&qualify).contains("snowmock_widen"),
                "{sql}"
            );
        }
    }

    #[test]
    fn ctes_aliases_and_wildcards() {
        let q = query(
            "with x as (select * from raw.events e) select x.id from x join dim d on d.id = x.id",
        );
        let tables = q.tables();
        assert_eq!(
            tables,
            [
                ObjName(vec!["RAW".into(), "EVENTS".into()]),
                ObjName(vec!["DIM".into()])
            ]
        );
        let sql = q.render(&qualify);
        assert_eq!(
            sql,
            r#"WITH "X" AS (SELECT * FROM "DB"."S"."EVENTS" "E") SELECT "X"."ID" AS "ID" FROM "X" JOIN "DB"."S"."DIM" "D" ON "D"."ID" = "X"."ID""#
        );
    }

    #[test]
    fn default_expressions_are_normalised() {
        assert_eq!(
            engine_expr("CURRENT_TIMESTAMP()").unwrap().sql(),
            "current_timestamp()"
        );
        assert_eq!(engine_expr("'n/a'").unwrap().sql(), "'n/a'");
    }

    #[test]
    fn variables_become_literals_and_casts() {
        let q = query(
            "select a + $x from t where b = $Y and c = getvariable('Z') and d = ? and e = $1",
        );
        let seen = std::cell::RefCell::new(Vec::new());
        let out = q
            .with_variables(&|r, _| {
                seen.borrow_mut().push(format!("{r:?}"));
                Ok(match r {
                    VariableRef::Dollar("X") => BindLiteral::Number("5".into()),
                    VariableRef::Dollar(_) => BindLiteral::Cast {
                        text: Some("2026-12-18".into()),
                        ty: "DATE".into(),
                    },
                    VariableRef::Get(_) | VariableRef::GetComputed(_) => BindLiteral::Cast {
                        text: None,
                        ty: "VARCHAR(134217728)".into(),
                    },
                })
            })
            .unwrap();
        // `?` and `$1` are not variables.
        assert_eq!(
            seen.into_inner(),
            ["Dollar(\"X\")", "Dollar(\"Y\")", "Get(\"Z\")"]
        );
        let sql = out.render(&qualify);
        assert!(sql.contains(r#""A" + 5"#), "{sql}");
        assert!(sql.contains("CAST('2026-12-18' AS DATE)"), "{sql}");
        assert!(
            sql.contains("snowmock_cast_varchar(NULL, 134217728, false)"),
            "{sql}"
        );
        assert!(sql.contains('?') && sql.contains("$1"), "{sql}");
    }

    #[test]
    fn getvariable_of_an_expression_is_computed_by_the_caller() {
        let q = query("select getvariable('A' || $x), getvariable('B'), getvariable($x) from t");
        let seen = std::cell::RefCell::new(Vec::new());
        q.with_variables(&|r, _| {
            seen.borrow_mut().push(format!("{r:?}"));
            Ok(match r {
                VariableRef::Dollar(_) => BindLiteral::Text("c".into()),
                _ => BindLiteral::Null,
            })
        })
        .unwrap();
        // The text of a computed argument has its variables replaced; a
        // variable that is a literal by then is looked up by name.
        assert_eq!(
            seen.into_inner(),
            [
                "Dollar(\"X\")",
                "GetComputed(\"'A' || 'c'\")",
                "Get(\"B\")",
                "Dollar(\"X\")",
                "Get(\"c\")"
            ]
        );
    }

    #[test]
    fn binds_become_quoted_literals() {
        let q = query("select a from t where b = ? and c = :1 and d = ?");
        let bound = q
            .bind(&|pos, _| {
                Ok(match pos {
                    1 => BindLiteral::Text("x'); drop table t; --".into()),
                    _ => BindLiteral::Number("42".into()),
                })
            })
            .unwrap();
        assert_eq!(
            bound.render(&qualify),
            r#"SELECT "A" AS "A" FROM "DB"."S"."T" WHERE "B" = 'x''); drop table t; --' AND "C" = 'x''); drop table t; --' AND "D" = 42"#
        );
        let missing = q.bind(&|pos, p| {
            if pos == 2 {
                Err(p.missing_bind())
            } else {
                Ok(BindLiteral::Null)
            }
        });
        let err = missing.unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("002049", "42601")
        );
        // The second `?` is at 0-based column 47 of line 1.
        assert_eq!(
            err.message,
            "SQL compilation error: error line 1 at position 47\nBind variable ? not set."
        );
    }

    #[test]
    fn array_binding_expands_one_values_row() {
        let q = query("values (?, ?, 'k')");
        let bound = q
            .bind_rows(3, &|row, pos, _| {
                Ok(if pos == 1 {
                    BindLiteral::Number(row.to_string())
                } else {
                    BindLiteral::Null
                })
            })
            .unwrap();
        assert_eq!(
            bound.values_as_text().unwrap(),
            "VALUES (CAST(0 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR)), (CAST(1 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR)), (CAST(2 AS VARCHAR), CAST(NULL AS VARCHAR), CAST('k' AS VARCHAR))"
        );
        assert_eq!(
            query("select ?")
                .bind_rows(2, &|_, _, _| Ok(BindLiteral::Null))
                .unwrap_err()
                .code,
            "SNOWMOCK-0001"
        );
    }

    #[test]
    fn repeated_output_names_get_distinct_engine_aliases() {
        let q =
            query("select 7, 7, 1 as a, 2 as a, 3 as \"a\", 7 union all select 1, 2, 3, 4, 5, 6");
        let sql = q.render(&qualify);
        assert_eq!(
            sql,
            "SELECT snowmock_digits(7, 1) AS \"7\", snowmock_digits(7, 1) AS \"7\u{1f}2\", snowmock_digits(1, 1) AS \"A\", snowmock_digits(2, 1) AS \"A\u{1f}2\", snowmock_digits(3, 1) AS \"a\", snowmock_digits(7, 1) AS \"7\u{1f}3\" \
             UNION ALL SELECT snowmock_digits(1, 1) AS \"1\", snowmock_digits(2, 1) AS \"2\", snowmock_digits(3, 1) AS \"3\", snowmock_digits(4, 1) AS \"4\", snowmock_digits(5, 1) AS \"5\", snowmock_digits(6, 1) AS \"6\""
        );
        for (engine, name) in [("7", "7"), ("7\u{1f}2", "7"), ("A\u{1f}2", "A"), ("a", "a")] {
            assert_eq!(column_name(engine), name);
        }
    }

    #[test]
    fn columns_in_using_are_canonical() {
        for (sql, from) in [
            (
                "select * from t join u using (id, \"k\")",
                r#""DB"."S"."T" JOIN "DB"."S"."U" USING("ID", "k")"#,
            ),
            (
                "select * from t left join u using (Id) full outer join v using (id)",
                r#""DB"."S"."T" LEFT JOIN "DB"."S"."U" USING("ID") FULL JOIN "DB"."S"."V" USING("ID")"#,
            ),
            (
                "select * from t join (u join v using (id)) using (id)",
                r#""DB"."S"."T" JOIN ("DB"."S"."U" JOIN "DB"."S"."V" USING("ID")) USING("ID")"#,
            ),
            (
                "select * from t where exists (select * from u join v using (id))",
                r#""DB"."S"."T" WHERE EXISTS (SELECT * FROM "DB"."S"."U" JOIN "DB"."S"."V" USING("ID"))"#,
            ),
        ] {
            let rendered = format!("SELECT * FROM {from}");
            assert_eq!(query(sql).render(&qualify), rendered, "{sql}");
        }
    }

    #[test]
    fn wildcard_qualifiers_and_exclusions_are_canonical() {
        let q = query(
            "select t.*, \"u\".* exclude (a, \"b\"), * exclude c from t join u \"u\" on t.a = \"u\".a",
        );
        assert_eq!(
            q.render(&qualify),
            r#"SELECT "DB"."S"."T".*, "u".* EXCLUDE ("A", "b"), * EXCLUDE "C" FROM "DB"."S"."T" JOIN "DB"."S"."U" "u" ON "T"."A" = "u"."A""#
        );
        // A qualifier naming an unaliased table becomes the table's full name,
        // which is what the engine matches a wildcard against; aliases and CTE
        // names stay.
        let q = query(
            "with c as (select 1 as a) select s.t.*, c.*, x.* from s.t, c, (select 2 as b) x",
        );
        assert_eq!(
            q.render(&qualify),
            r#"WITH "C" AS (SELECT snowmock_digits(1, 1) AS "A") SELECT "DB"."S"."T".*, "C".*, "X".* FROM "DB"."S"."T", "C", (SELECT snowmock_digits(2, 1) AS "B") "X""#
        );
        // Only the tables of the wildcard's own FROM count: here `t` is an
        // alias or a CTE, and the table `s.t` is in another scope.
        for (sql, rendered) in [
            (
                "select t.* from (select 1 a from s.t) y, t2 as t",
                r#"SELECT "T".* FROM (SELECT snowmock_digits(1, 1) AS "A" FROM "DB"."S"."T") "Y", "DB"."S"."T2" AS "T""#,
            ),
            (
                "with t as (select 1 a) select t.* from t where exists (select 1 from s.t)",
                r#"WITH "T" AS (SELECT snowmock_digits(1, 1) AS "A") SELECT "T".* FROM "T" WHERE EXISTS (SELECT snowmock_digits(1, 1) AS "1" FROM "DB"."S"."T")"#,
            ),
            (
                "select t.* from a join (b join s.t on true) on true",
                r#"SELECT "DB"."S"."T".* FROM "DB"."S"."A" JOIN ("DB"."S"."B" JOIN "DB"."S"."T" ON true) ON true"#,
            ),
        ] {
            assert_eq!(query(sql).render(&qualify), rendered, "{sql}");
        }
    }

    #[test]
    fn wildcard_rename_expands_to_the_tables_columns() {
        let cols = |t: &[String]| {
            (t.last().map(String::as_str) == Some("T"))
                .then(|| vec!["A".to_string(), "B".to_string(), "C".to_string()])
        };
        let render = |sql: &str| query(sql).render_with_columns(&qualify, &cols);
        assert_eq!(
            render("select * rename a as z from t"),
            r#"SELECT "A" AS "Z", "B", "C" FROM "DB"."S"."T""#
        );
        assert_eq!(
            render(r#"select * rename (a as z, b as "y") from t"#),
            r#"SELECT "A" AS "Z", "B" AS "y", "C" FROM "DB"."S"."T""#
        );
        assert_eq!(
            render("select x.* exclude c rename a as z from t x"),
            r#"SELECT "X"."A" AS "Z", "X"."B" FROM "DB"."S"."T" "X""#
        );
        // Not a table, or not a column: left to the engine to reject.
        for sql in [
            "select * rename a as z from (select 1 a) d",
            "select * rename q as z from t",
            "select * replace (a + 1 as a) rename b as z from t",
            "select * exclude a rename a as z from t",
            "select * exclude q rename a as z from t",
            "select * rename a as z from t join t2 on true",
        ] {
            assert!(render(sql).contains("RENAME"), "{sql}");
        }
    }

    #[test]
    fn a_wildcard_that_repeats_a_name_is_expanded_and_made_distinct() {
        let cols = |t: &[String]| {
            (t.last().map(String::as_str) == Some("T"))
                .then(|| vec!["A".to_string(), "B".to_string()])
        };
        let render = |sql: &str| query(sql).render_with_columns(&qualify, &cols);
        assert_eq!(
            render("select *, a from t"),
            "SELECT \"A\" AS \"A\", \"B\" AS \"B\", \"A\" AS \"A\u{1f}2\" FROM \"DB\".\"S\".\"T\""
        );
        assert_eq!(
            render("select a, * from t"),
            "SELECT \"A\" AS \"A\", \"A\" AS \"A\u{1f}2\", \"B\" AS \"B\" FROM \"DB\".\"S\".\"T\""
        );
        assert_eq!(
            render("select x.*, x.* exclude b from t x"),
            "SELECT \"X\".\"A\" AS \"A\", \"X\".\"B\" AS \"B\", \"X\".\"A\" AS \"A\u{1f}2\" FROM \"DB\".\"S\".\"T\" \"X\""
        );
        // No repeat, or columns not known: the wildcard stays.
        for sql in [
            "select *, 1 from t",
            "select *, a from (select * from t) d",
            "select *, a from (select 1 a) d(x)",
        ] {
            assert!(render(sql).contains('*'), "{sql}");
        }
        // Several sources whose columns are known (#249).
        assert!(!render("select *, a from (select 1 a) d, (select 2 b) e").contains('*'));
    }

    #[test]
    fn a_wildcard_over_a_subquery_or_cte_that_repeats_a_name_is_expanded() {
        let render = |sql: &str| query(sql).render(&qualify);
        assert_eq!(
            render("select *, a from (select 1 a) d"),
            "SELECT \"D\".\"A\" AS \"A\", \"A\" AS \"A\u{1f}2\" FROM (SELECT snowmock_digits(1, 1) AS \"A\") \"D\""
        );
        assert_eq!(
            render("select d.*, a from (select 1 a) d"),
            "SELECT \"D\".\"A\" AS \"A\", \"A\" AS \"A\u{1f}2\" FROM (SELECT snowmock_digits(1, 1) AS \"A\") \"D\""
        );
        assert_eq!(
            render("with c as (select 1 a, 2 b) select b, *, a from c"),
            "WITH \"C\" AS (SELECT snowmock_digits(1, 1) AS \"A\", snowmock_digits(2, 1) AS \"B\") SELECT \"B\" AS \"B\", \"C\".\"A\" AS \"A\", \"C\".\"B\" AS \"B\u{1f}2\", \"A\" AS \"A\u{1f}2\" FROM \"C\""
        );
        // A column the subquery repeats keeps its engine name inside, and its
        // Snowflake name outside.
        assert_eq!(
            render("select *, b from (select 1 a, 2 b, 3 b) d"),
            "SELECT \"D\".\"A\" AS \"A\", \"D\".\"B\" AS \"B\", \"D\".\"B\u{1f}2\" AS \"B\u{1f}2\", \"B\" AS \"B\u{1f}3\" FROM (SELECT snowmock_digits(1, 1) AS \"A\", snowmock_digits(2, 1) AS \"B\", snowmock_digits(3, 1) AS \"B\u{1f}2\") \"D\""
        );
        // The CTE that the wildcard reads is the outer one.
        let sql = render(
            "with w as (select 1 a), v as (with w as (select 2 b) select b from w), \
             u as (select w.*, a from w) select 1 from u",
        );
        assert!(
            sql.ends_with("(SELECT \"W\".\"A\" AS \"A\", \"A\" AS \"A\u{1f}2\" FROM \"W\") SELECT snowmock_digits(1, 1) AS \"1\" FROM \"U\""),
            "{sql}"
        );
    }

    #[test]
    fn a_reference_to_a_repeated_name_is_ambiguous() {
        let check = |sql: &str| {
            query(sql)
                .render_checked(&qualify, &|_| None)
                .map_err(|e| (e.code, e.sqlstate, e.message))
        };
        for sql in [
            "select a from (select 1 as a, 2 as a)",
            "select x.a from (select 1 as a, 2 as a) x",
            "select 1 from (select 1 as a, 2 as a) where a = 1",
            "with c as (select 1 as a, 2 as a) select a from c",
            "select a from (select 1 as a, 2 as a union all select 3, 4)",
            "select 1 as a, 2 as a order by a",
            "select a, a from t order by a + 1",
            "select a as b, b from t order by b",
            "select a from t, (select 1 as a, 2 as a) x",
            "with c(a, a) as (select 1, 2) select a from c",
            "select a from (select 1 as a, 2 as a) d(b, a)",
            "select a from (select 1 as a, 2 as a) d(x, y)",
            "with c as (select 1 as a, 2 as a) select a from c d(b, a)",
            // Through a wildcard over a subquery or CTE (#236).
            "select a from (select *, a from (select 1 a))",
            "with c as (select 1 a) select a from (select *, a from c)",
            // GROUP BY a repeated alias that no input column has (#236).
            "select 1 as a, 2 as a group by a",
            "select 1 as a, 2 as a group by a + 1",
            "select 1 as a, 2 as a group by a, 1",
            "select a as x, b as x from (select 1 a, 2 b) group by x",
            // A subquery naming the outer query's repeated name (#236).
            "select (select a) from (select 1 a, 2 a)",
            "select (select x.a) from (select 1 a, 2 a) x",
            "select (select 1 where a = 1) from (select 1 a, 2 a)",
            "select (select a + 1) from (select 1 a, 2 a) x",
            "select (select (select a)) from (select 1 a, 2 a) x",
            "select (select a from (select 9 b)) from (select 1 a, 2 a) x",
            "select 1 from (select 1 a, 2 a) x where x.a in (select 1)",
            "with c as (select 1 a, 2 a) select (select a) from c",
        ] {
            let Err(err) = check(sql) else {
                panic!("{sql} should be ambiguous");
            };
            assert_eq!(err.0, "002028", "{sql}");
            assert_eq!(err.1, "42601", "{sql}");
            assert!(
                err.2
                    .starts_with("SQL compilation error:\nambiguous column name '"),
                "{sql}"
            );
        }
        assert_eq!(
            check("select a from (select 1 as a, 2 as a)")
                .unwrap_err()
                .2,
            "SQL compilation error:\nambiguous column name 'A'"
        );
        // Fine: the repeat is never named, or the name is not repeated.
        for sql in [
            "select * from (select 1 as a, 2 as a)",
            "select x.* from (select 1 as a, 2 as a) x",
            "select count(*) from (select 1 as a, 2 as a)",
            "select 1 as a, 2 as a order by 1",
            "select 1 as a, 2 as a from t where a = 1",
            "select b from (select 1 as a, 2 as a, 3 as b)",
            "select t.a from t, (select 1 as a, 2 as a) x",
            "select 1 as a, 2 as b order by a",
            "with c(b, a) as (select 1 as a, 2 as a) select a from c",
            "select a from (select 1 as x, 2 as y) d(a, a)",
            "select b from (select 1 as a, 2 as a) d(b, c)",
            // GROUP BY an input column, an index or an unrepeated alias.
            "select 1 as a, 2 as a from (select 5 a) group by a",
            "select 1 as x, 2 as x from (select 5 a) group by a",
            "select 1 as a, 2 as a group by 1",
            "select 1 as a, 2 as a, 3 as b group by b",
            // The subquery finds the name in its own FROM or qualifier.
            "select (select a from (select 9 a)) from (select 1 a, 2 a) x",
            "select (select y.a from (select 9 a) y) from (select 1 a, 2 a) x",
            "select (select x.a from (select 7 a) x) from (select 1 a, 2 a) x",
            "select (select a) from (select 1 a, 2 b)",
            // The subquery's own alias is the name it means.
            "select (select 5 a order by a) from (select 1 a, 2 a)",
            "select (select 5 a where a = 5) from (select 1 a, 2 a)",
            "select (select 5 a group by a) from (select 1 a, 2 a)",
            "select (select 5 a having a = 5) from (select 1 a, 2 a)",
        ] {
            assert!(check(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn values_lists_are_recognised() {
        assert!(query("values (1, 'a'), (2, null)").is_values());
        let text = query("values (1, 'a'), (2 + x, null)")
            .values_as_text()
            .unwrap();
        // The number of the first column, which isn't all literals.
        let (_, rest) = text.split_once("snowmock_list_cell(1, ").unwrap();
        let (column, _) = rest.split_once(')').unwrap();
        assert_eq!(
            text.replace(column, "#"),
            r#"VALUES (CAST(snowmock_list_cell(1, #) AS VARCHAR), CAST('a' AS VARCHAR)), (CAST(snowmock_list_cell(2 + "X", #) AS VARCHAR), CAST(NULL AS VARCHAR))"#
        );
        assert!(!query("select 1").is_values());
    }
}
