//! `DATE_PART(<part>, <value>)` and `EXTRACT(<part> FROM <value>)`, in place
//! of the engine's `date_part`. Recorded on Snowflake 2026-12-23 (#293):
//!
//! - Each part has aliases ([`parse`]); names are taken in any case, with no
//!   spaces around them. `DATE_PART` takes the part as a string or as a word,
//!   quoted or not, which wins over a column of that name; a qualified column
//!   gives its last name.
//! - The results are those of the functions in [`crate::week`], with the same
//!   week rules and session zone. `NANOSECOND` is the fraction of the second
//!   (`NUMBER(9,0)`); the epoch parts count from the instant, rounding toward
//!   the past (`NUMBER(18,0)` in seconds, `NUMBER(38,0)` below). The offset
//!   parts are `NUMBER(9,0)`, 0 for a `TIMESTAMP_NTZ`.
//! - A `NULL` part or an untyped `NULL` value gives a `NULL` `VARCHAR`. An
//!   unknown part, or one the value doesn't have, fails with `001008`.
//!
//! The engine's function stays for what Snowflake rejects and it answers:
//! names such as `MILLISECOND` or `ISODOW`, the hour of a `DATE`, strings,
//! intervals. There too a `TIMESTAMP_LTZ` is read in the session zone. Its
//! failures for unknown and missing parts come when rows are read, so those
//! become `001008` there; a part written as a word fails when planned.

use std::sync::Arc;

use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, lit,
};

use crate::StatementTime;
use crate::week::{Calendar, FUNCTIONS, ISO, Measure, part_error, type_error};

const NAME: &str = "date_part";

/// The field a part name stands for, in any case, and whether it is an ISO
/// form.
fn parse(name: &str) -> Option<(Measure, bool)> {
    use Measure as M;
    let measure = match name.to_ascii_lowercase().as_str() {
        "year" | "y" | "yy" | "yyy" | "yyyy" | "yr" | "years" | "yrs" => M::Year,
        "quarter" | "q" | "qtr" | "qtrs" | "quarters" => M::Quarter,
        "month" | "mm" | "mon" | "mons" | "months" => M::Month,
        "day" | "d" | "dd" | "days" | "dayofmonth" => M::Day,
        "dayofyear" | "yearday" | "doy" | "dy" => M::DayOfYear,
        "dayofweek" | "weekday" | "dow" | "dw" => M::DayOfWeek,
        "dayofweekiso" | "weekday_iso" | "dow_iso" | "dw_iso" | "dayofweek_iso" => {
            return Some((M::DayOfWeek, true));
        }
        "week" | "w" | "wk" | "weekofyear" | "woy" | "wy" | "weeks" => M::Week,
        "weekiso" | "week_iso" => return Some((M::Week, true)),
        "yearofweek" | "year_of_week" => M::YearOfWeek,
        "yearofweekiso" | "year_of_week_iso" => return Some((M::YearOfWeek, true)),
        "hour" | "h" | "hh" | "hr" | "hours" | "hrs" => M::Hour,
        "minute" | "m" | "mi" | "min" | "minutes" | "mins" => M::Minute,
        "second" | "s" | "sec" | "seconds" | "secs" => M::Second,
        "nanosecond" | "ns" | "nsec" | "nanosec" | "nsecond" | "nanoseconds" | "nanosecs"
        | "nsecs" | "nseconds" => M::Nanosecond,
        "epoch" | "epoch_second" | "epoch_seconds" => M::EpochSecond,
        "epoch_millisecond" | "epoch_milliseconds" => M::EpochMillisecond,
        "epoch_microsecond" | "epoch_microseconds" => M::EpochMicrosecond,
        "epoch_nanosecond" | "epoch_nanoseconds" => M::EpochNanosecond,
        "timezone_hour" | "tzh" => M::TimezoneHour,
        "timezone_minute" | "tzm" => M::TimezoneMinute,
        _ => return None,
    };
    Some((measure, false))
}

/// The name without a pair of quotes around it, which the engine also drops
/// (`EXTRACT("year" FROM d)` reaches it with them).
fn unquoted(name: &str) -> &str {
    let quote = ['\'', '"'];
    name.strip_prefix(quote)
        .and_then(|s| s.strip_suffix(quote))
        .unwrap_or(name)
}

/// The text of a string literal.
fn text(value: &ScalarValue) -> Option<&str> {
    value.try_as_str().flatten()
}

/// The `date_part` of a session whose zone is `time_zone` and whose week
/// parameters are `week_start` and `policy`. `EXTRACT` plans to it too.
pub(crate) fn function(time_zone: &str, week_start: u8, policy: u8) -> ScalarUDF {
    let engine = datafusion::functions::datetime::date_part();
    ScalarUDF::from(DatePart {
        aliases: engine.aliases().to_vec(),
        engine,
        time_zone: time_zone.to_string(),
        calendar: Calendar { week_start, policy },
    })
}

/// Checks `DATE_PART` calls when they are planned, and takes a word as the
/// part.
///
/// A part that has a function of its own becomes a call of it: `EXTRACT(yy FROM d)`,
/// `DATE_PART('year', d)` and `YEAR(d)` are one expression in a `GROUP BY`, as are
/// `DAY(d)` and `DAYOFMONTH(d)` (recorded 2026-12-26, #551).
#[derive(Debug)]
pub(crate) struct Planner {
    /// The functions of [`crate::week`], in the order of [`FUNCTIONS`].
    functions: Vec<Arc<ScalarUDF>>,
}

impl Planner {
    pub(crate) fn new(time: &StatementTime) -> Self {
        Self {
            functions: crate::week::functions(time)
                .into_iter()
                .map(Arc::new)
                .collect(),
        }
    }

    /// `measure` of `value`, with the first function that reads it. As a finished
    /// expression: the engine puts the written name around a function that a planner
    /// changes, and two names would make two expressions.
    fn call(&self, measure: Measure, iso: bool, value: &Expr) -> Option<Expr> {
        let at = FUNCTIONS
            .iter()
            .position(|f| (f.1, f.2) == (measure, iso))?;
        let function = Arc::clone(self.functions.get(at)?);
        let call = ScalarFunction::new_udf(function, vec![value.clone()]);
        Some(Expr::ScalarFunction(call))
    }
}

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != NAME {
            let named = FUNCTIONS.iter().find(|f| f.0 == expr.func.name());
            if let Some(&(_, measure, iso)) = named
                && let [value] = expr.args.as_slice()
                && measure.is_of(&value.get_type(schema)?)
                && let Some(call) = self.call(measure, iso, value)
            {
                return Ok(PlannerResult::Planned(call));
            }
            return Ok(PlannerResult::Original(expr));
        }
        let [part, value] = expr.args.as_slice() else {
            return Ok(PlannerResult::Original(expr));
        };
        let word = match part {
            Expr::Column(column) | Expr::OuterReferenceColumn(_, column) => {
                Some(column.name.clone())
            }
            _ => None,
        };
        let ty = value.get_type(schema)?;
        // Types neither Snowflake nor the engine takes.
        if ty.is_numeric()
            || matches!(
                ty,
                DataType::Boolean | DataType::Binary | DataType::Struct(_)
            )
        {
            return Err(type_error("EXTRACT", value, schema));
        }
        if let Some(word) = word {
            // Such a call never reached the engine, so it can fail here.
            let known = parse(&word).is_some_and(|(m, _)| ty == DataType::Null || m.is_of(&ty));
            if !known && ty != DataType::Null {
                return Err(part_error("DATE_PART", &word));
            }
            expr.args[0] = lit(word);
        }
        let part = match &expr.args[0] {
            Expr::Literal(part, _) => text(part).and_then(|part| parse(unquoted(part))),
            _ => None,
        };
        if let Some((measure, iso)) = part.filter(|(measure, _)| measure.is_of(&ty))
            && let Some(call) = self.call(measure, iso, &expr.args[1])
        {
            return Ok(PlannerResult::Planned(call));
        }
        Ok(PlannerResult::Original(expr))
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct DatePart {
    engine: Arc<ScalarUDF>,
    aliases: Vec<String>,
    time_zone: String,
    calendar: Calendar,
}

impl DatePart {
    /// The field of a value of type `ty` that snowmock reads itself.
    fn own(&self, part: &str, ty: &DataType) -> Option<(Measure, Calendar)> {
        let (measure, iso) = parse(unquoted(part))?;
        measure
            .is_of(ty)
            .then_some((measure, if iso { ISO } else { self.calendar }))
    }

    /// The engine's answer, with a `TIMESTAMP_LTZ` in the session zone.
    fn engine(&self, part: &str, mut args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let ty = args.args[1].data_type();
        if let DataType::Timestamp(unit, Some(_)) = ty {
            let zoned = DataType::Timestamp(unit, Some(self.time_zone.as_str().into()));
            args.args[1] = match &args.args[1] {
                ColumnarValue::Array(a) => ColumnarValue::Array(cast(a, &zoned)?),
                ColumnarValue::Scalar(s) => ColumnarValue::Scalar(s.cast_to(&zoned)?),
            };
        }
        let time = matches!(ty, DataType::Time32(_) | DataType::Time64(_));
        self.engine.invoke_with_args(args).map_err(|e| {
            let name = unquoted(part);
            if time || parse(name).is_some() || e.to_string().contains("' not supported") {
                part_error("DATE_PART", part)
            } else {
                e
            }
        })
    }
}

impl ScalarUDFImpl for DatePart {
    fn name(&self) -> &'static str {
        NAME
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        self.engine.signature()
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let ([_, value], [part, _]) = (args.arg_fields, args.scalar_arguments) else {
            return internal_err!("{NAME} takes two arguments");
        };
        if value.data_type() == &DataType::Null || part.is_some_and(ScalarValue::is_null) {
            return Ok(Arc::new(Field::new(NAME, DataType::Utf8, true)));
        }
        match part.and_then(text) {
            Some("") => Err(part_error("DATE_PART", "")),
            Some(name) => match self.own(name, value.data_type()) {
                Some((measure, _)) => Ok(Arc::new(Field::new(
                    NAME,
                    DataType::Decimal128(measure.precision(), 0),
                    value.is_nullable(),
                ))),
                None => self.engine.inner().return_field_from_args(args),
            },
            None => self.engine.inner().return_field_from_args(args),
        }
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [part, value] = args.args.as_slice() else {
            return internal_err!("{NAME} takes two arguments");
        };
        let part = match part {
            ColumnarValue::Scalar(part) => text(part).map(str::to_string),
            ColumnarValue::Array(_) => None,
        };
        let (Some(part), false) = (part, value.data_type() == DataType::Null) else {
            return Ok(ColumnarValue::Scalar(ScalarValue::Utf8(None)));
        };
        let Some((measure, calendar)) = self.own(&part, &value.data_type()) else {
            return self.engine(&part, args);
        };
        let array = value.to_array(args.number_rows)?;
        let out = calendar.read_array(measure, array.as_ref(), &self.time_zone)?;
        Ok(match value {
            ColumnarValue::Scalar(_) => {
                ColumnarValue::Scalar(ScalarValue::try_from_array(out.as_ref(), 0)?)
            }
            ColumnarValue::Array(_) => ColumnarValue::Array(out),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use snowmock_core::{SfType, Value};

    // 2024-01-01 02:15:56.123456789 in Kolkata, 2023-12-31 in UTC.
    const LTZ: &str =
        "snowmock_timestamp_scale(CAST('2023-12-31 20:45:56.123456789' AS TIMESTAMP), 9, true)";
    const NTZ: &str = "CAST('2023-12-31 23:45:56.123456789' AS TIMESTAMP)";
    const DATE: &str = "CAST('2023-12-31' AS DATE)";
    const TIME: &str = "CAST('13:14:15.987654321' AS TIME)";

    fn time(zone: &str, week_start: u8, week_of_year_policy: u8) -> crate::StatementTime {
        crate::StatementTime {
            start: snowmock_core::Timestamp::from_micros(1_709_296_496_789_012),
            time_zone: zone.into(),
            week_start,
            week_of_year_policy,
            formats: crate::SessionFormats::default(),
        }
    }

    fn engine() -> crate::Engine {
        crate::Engine::new(snowmock_storage::PartitionStore::in_memory())
    }

    fn query(sql: &str, t: crate::StatementTime) -> snowmock_core::SfResult<crate::QueryResult> {
        engine().query(sql, vec![], t)
    }

    /// The first row of `sql` as text.
    fn row_at(sql: &str, t: crate::StatementTime) -> Vec<String> {
        let res = query(sql, t).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        res.rows[0]
            .iter()
            .map(|v| match v {
                Value::Null => "NULL".to_string(),
                Value::Text(s) => s.clone(),
                Value::Number { unscaled, .. } => unscaled.to_string(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn row(sql: &str) -> Vec<String> {
        row_at(sql, time("Asia/Kolkata", 0, 0))
    }

    /// `DATE_PART` of each of `parts` of `value`.
    fn parts(parts: &[&str], value: &str) -> String {
        let list: Vec<String> = parts
            .iter()
            .map(|p| format!("date_part('{p}', {value})"))
            .collect();
        row(&format!("SELECT {}", list.join(", "))).join(" ")
    }

    fn number(precision: u8) -> SfType {
        SfType::Number {
            precision,
            scale: 0,
        }
    }

    const PARTS: [&str; 14] = [
        "year",
        "quarter",
        "month",
        "day",
        "dayofyear",
        "dayofweek",
        "dayofweekiso",
        "week",
        "weekiso",
        "yearofweek",
        "yearofweekiso",
        "hour",
        "minute",
        "second",
    ];

    #[test]
    fn each_part_of_each_type() {
        assert_eq!(
            parts(&PARTS[..11], DATE),
            "2023 4 12 31 365 0 7 52 52 2023 2023"
        );
        assert_eq!(
            parts(&PARTS, NTZ),
            "2023 4 12 31 365 0 7 52 52 2023 2023 23 45 56"
        );
        assert_eq!(parts(&PARTS, LTZ), "2024 1 1 1 1 1 1 1 1 2024 2024 2 15 56");
        assert_eq!(
            parts(&["hour", "minute", "second", "nanosecond"], TIME),
            "13 14 15 987654321"
        );
        let epochs = [
            "nanosecond",
            "epoch",
            "epoch_second",
            "epoch_millisecond",
            "epoch_microseconds",
            "epoch_nanosecond",
            "timezone_hour",
            "tzm",
        ];
        assert_eq!(
            parts(&epochs, NTZ),
            "123456789 1704066356 1704066356 1704066356123 1704066356123456 1704066356123456789 0 0"
        );
        assert_eq!(
            parts(&epochs, LTZ),
            "123456789 1704055556 1704055556 1704055556123 1704055556123456 1704055556123456789 5 30"
        );
        assert_eq!(parts(&["epoch_second"], DATE), "1703980800");
    }

    #[test]
    fn every_name_snowflake_takes() {
        for (names, want) in [
            ("year y yy yyy yyyy yr years yrs YeAr", "2023"),
            ("quarter q qtr qtrs quarters", "4"),
            ("month mm mon mons months", "12"),
            ("day d dd days dayofmonth", "31"),
            ("dayofyear yearday doy dy", "365"),
            ("dayofweek weekday dow dw", "0"),
            ("dayofweekiso weekday_iso dow_iso dw_iso dayofweek_iso", "7"),
            ("week w wk weekofyear woy wy weeks weekiso week_iso", "52"),
            (
                "yearofweek year_of_week yearofweekiso year_of_week_iso",
                "2023",
            ),
            ("hour h hh hr hours hrs", "23"),
            ("minute m mi min minutes mins", "45"),
            ("second s sec seconds secs", "56"),
            (
                "nanosecond ns nsec nanosec nsecond nanoseconds nanosecs nsecs nseconds",
                "123456789",
            ),
            ("epoch epoch_second epoch_seconds", "1704066356"),
            ("epoch_millisecond epoch_milliseconds", "1704066356123"),
            ("epoch_microsecond epoch_microseconds", "1704066356123456"),
            ("epoch_nanosecond epoch_nanoseconds", "1704066356123456789"),
            ("timezone_hour tzh timezone_minute tzm", "0"),
        ] {
            for name in names.split(' ') {
                // As a string, a word, a quoted word and in `EXTRACT`.
                let sql = format!(
                    r#"SELECT date_part('{name}', {NTZ}) AS "A", date_part({name}, {NTZ}) AS "B", date_part("{name}", {NTZ}) AS "C", datepart('{name}', {NTZ}) AS "D", extract({name} FROM {NTZ}) AS "E""#
                );
                assert_eq!(row(&sql), [want; 5], "{name}");
            }
        }
    }

    #[test]
    fn result_types_and_nullability() {
        let sql = format!(
            "SELECT date_part('year', {DATE}), extract(month FROM {DATE}), date_part('doy', {DATE}), date_part('nanosecond', {NTZ}), date_part('epoch_second', {NTZ}), date_part('epoch_nanosecond', {NTZ}), date_part('tzh', {NTZ})"
        );
        let res = query(&sql, time("UTC", 0, 0)).unwrap();
        let types: Vec<_> = res.columns.iter().map(|c| (c.ty, c.nullable)).collect();
        assert_eq!(types, [4, 2, 4, 9, 18, 38, 9].map(|p| (number(p), false)));
        let res = query(
            r#"SELECT date_part('year', "D"), extract(hour FROM CAST("D" AS TIMESTAMP)) FROM (VALUES (CAST('2024-05-17' AS DATE)), (NULL)) AS t("D")"#,
            time("UTC", 0, 0),
        )
        .unwrap();
        assert!(res.columns.iter().all(|c| c.nullable));
        assert_eq!(res.rows[1], [Value::Null, Value::Null]);
    }

    #[test]
    fn the_epoch_rounds_toward_the_past() {
        for (value, want) in [
            ("1969-12-31 23:59:59.999999999", "-1 -1 -1 -1 999999999"),
            (
                "1969-12-31 23:59:58.5",
                "-2 -1500 -1500000 -1500000000 500000000",
            ),
        ] {
            let got = parts(
                &[
                    "epoch_second",
                    "epoch_millisecond",
                    "epoch_microsecond",
                    "epoch_nanosecond",
                    "nanosecond",
                ],
                &format!("CAST('{value}' AS TIMESTAMP)"),
            );
            assert_eq!(got, want, "{value}");
        }
    }

    #[test]
    fn a_timestamp_ltz_is_read_in_the_session_zone() {
        // Recorded on Snowflake: offset hour and minute, then the wall clock.
        let ltz = "snowmock_timestamp_scale(CAST('1960-01-01 00:00:00' AS TIMESTAMP), 9, true)";
        for (zone, want) in [
            ("Asia/Kolkata", "5 30 1960 1 1 5 30 1"),
            ("America/St_Johns", "-3 -30 1959 12 31 20 30 365"),
            ("America/Los_Angeles", "-8 0 1959 12 31 16 0 365"),
            ("Africa/Monrovia", "0 -44 1959 12 31 23 15 365"),
            ("UTC", "0 0 1960 1 1 0 0 1"),
        ] {
            let sql = format!(
                "SELECT date_part('timezone_hour', {ltz}), extract(timezone_minute FROM {ltz}), year({ltz}), month({ltz}), day({ltz}), hour({ltz}), minute({ltz}), dayofyear({ltz})"
            );
            assert_eq!(row_at(&sql, time(zone, 0, 0)).join(" "), want, "{zone}");
        }
        // The names Snowflake rejects, which the engine answers, too.
        assert_eq!(
            parts(&["millisecond", "isodow", "isoyear", "timezone"], LTZ),
            "56123 1 2024 19800"
        );
    }

    #[test]
    fn date_part_follows_the_week_parameters() {
        for week_start in 0..=7 {
            for policy in [0, 1] {
                for date in ["2021-01-01", "2023-12-31", "2024-12-31", "2026-01-01"] {
                    let d = format!("CAST('{date}' AS DATE)");
                    let names = [
                        "dayofweek",
                        "week",
                        "yearofweek",
                        "dayofweekiso",
                        "weekiso",
                        "yearofweekiso",
                    ];
                    let calls: Vec<String> = names
                        .iter()
                        .map(|n| {
                            format!(
                                r#"{n}({d}) AS "{n}", date_part('{n}', {d}) AS "{n}1", extract({n} FROM {d}) AS "{n}2""#
                            )
                        })
                        .collect();
                    let got = row_at(
                        &format!("SELECT {}", calls.join(", ")),
                        time("UTC", week_start, policy),
                    );
                    for three in got.chunks(3) {
                        assert_eq!(three[0], three[1], "{date} {week_start} {policy}");
                        assert_eq!(three[0], three[2], "{date} {week_start} {policy}");
                    }
                }
            }
        }
        // Recorded for 2023-12-31 with `WEEK_START` 7 and policy 1 (#293).
        let got = row_at(
            &format!(
                "SELECT date_part('dayofweek', {DATE}), date_part('week', {DATE}), date_part('yearofweek', {DATE})"
            ),
            time("UTC", 7, 1),
        );
        assert_eq!(got, ["1", "53", "2023"]);
    }

    #[test]
    fn the_year_family() {
        let calls = |value: &str| {
            format!(
                "SELECT year({value}), quarter({value}), month({value}), day({value}), dayofmonth({value}) AS b, dayofyear({value})"
            )
        };
        assert_eq!(row(&calls(DATE)), ["2023", "4", "12", "31", "31", "365"]);
        assert_eq!(row(&calls(LTZ)), ["2024", "1", "1", "1", "1", "1"]);
        let sql = format!(
            "SELECT hour({NTZ}), minute({LTZ}), second({TIME}), year({DATE}), month({DATE}), dayofyear({DATE})"
        );
        let res = query(&sql, time("Asia/Kolkata", 0, 0)).unwrap();
        let types: Vec<_> = res.columns.iter().map(|c| (c.ty, c.nullable)).collect();
        assert_eq!(types, [2, 2, 2, 4, 2, 4].map(|p| (number(p), false)));
        assert_eq!(row(&sql), ["23", "15", "15", "2023", "12", "365"]);
        assert_eq!(row("SELECT year(NULL), hour(NULL)"), ["NULL", "NULL"]);
    }

    #[test]
    fn a_word_wins_over_a_column_and_null_gives_null() {
        assert_eq!(
            row(
                r#"SELECT date_part(year, "D"), date_part(t.month, "D"), date_part(NULL, "D"), date_part('year', NULL), extract(year FROM NULL), date_part('bogus', NULL), date_part(hour, NULL) FROM (SELECT CAST('2024-05-17' AS DATE) AS "D", 'month' AS "year") AS t"#
            ),
            ["2024", "5", "NULL", "NULL", "NULL", "NULL", "NULL"]
        );
    }

    #[test]
    fn what_ran_on_the_engine_still_runs() {
        for (expr, want) in [
            (format!("date_part('hour', {DATE})"), "0"),
            (format!("extract(minute FROM {DATE})"), "0"),
            ("date_part('year', '2024-01-01')".to_string(), "2024"),
            (format!("extract('year' FROM {DATE})"), "2023"),
            (format!(r#"extract("year" FROM {DATE})"#), "2023"),
            (format!("date_part('millisecond', {NTZ})"), "56123"),
            (format!("date_part('us', {NTZ})"), "56123456"),
        ] {
            assert_eq!(row(&format!("SELECT {expr}")), [want], "{expr}");
        }
        // Grouped by another spelling of the same expression.
        assert_eq!(
            row(&format!(
                r#"SELECT date_part('yy', "D") FROM (SELECT {DATE} AS "D") AS t GROUP BY year("D")"#
            )),
            ["2023"]
        );
        // Without a row the engine never looked at the part.
        for expr in [
            format!("date_part('bogus', {DATE})"),
            format!("date_part('year', {TIME})"),
        ] {
            let sql = format!(r#"SELECT {expr} FROM (VALUES (1)) AS t("A") WHERE "A" > 1"#);
            assert!(
                query(&sql, time("UTC", 0, 0)).unwrap().rows.is_empty(),
                "{expr}"
            );
        }
    }

    #[test]
    fn bad_calls_fail_as_on_snowflake() {
        for (expr, code, message) in [
            (
                format!("date_part('bogus', {DATE})"),
                "001008",
                "invalid value [bogus] for parameter 'DATE_PART date/time part'",
            ),
            (format!("date_part(' year', {DATE})"), "001008", "[ year]"),
            (format!("date_part('', {DATE})"), "001008", "[]"),
            (format!("date_part(bogus, {DATE})"), "001008", "[bogus]"),
            (format!("date_part(hour, {DATE})"), "001008", "[hour]"),
            (
                format!("extract(century FROM {DATE})"),
                "001008",
                "[CENTURY]",
            ),
            (format!("date_part('year', {TIME})"), "001008", "[year]"),
            (
                format!("date_part('dayofweek', {TIME})"),
                "001008",
                "[dayofweek]",
            ),
            (
                format!("date_part('epoch_millisecond', {DATE})"),
                "001008",
                "[epoch_millisecond]",
            ),
            (format!("date_part('tzh', {DATE})"), "001008", "[tzh]"),
            (
                "date_part('year', 5)".to_string(),
                "002016",
                "Function EXTRACT does not support NUMBER(1,0) argument type",
            ),
            (
                "date_part('bogus', TRUE)".to_string(),
                "002016",
                "does not support BOOLEAN argument type",
            ),
            (
                format!("hour({DATE})"),
                "001008",
                "invalid value [HOUR] for parameter 'HOUR date/time part'",
            ),
            (
                format!("year({TIME})"),
                "001008",
                "invalid value [YEAR] for parameter 'YEAR date/time part'",
            ),
            (
                "year('2024-01-01')".to_string(),
                "002016",
                "Function EXTRACT does not support VARCHAR(10) argument type",
            ),
            ("month(5)".to_string(), "002016", "NUMBER(1,0)"),
            (
                "day()".to_string(),
                "000938",
                "not enough arguments for function [DAY], expected 1, got 0",
            ),
            (
                format!("quarter({DATE}, 1)"),
                "000939",
                "too many arguments for function [QUARTER] expected 1, got 2",
            ),
        ] {
            let got = query(&format!("SELECT {expr}"), time("UTC", 0, 0)).unwrap_err();
            assert_eq!(got.code, code, "{expr}: {got:?}");
            assert!(got.message.contains(message), "{expr}: {got:?}");
        }
        for name in ["yearday", "doy", "nanosecond", "years"] {
            let got = query(&format!("SELECT {name}({DATE})"), time("UTC", 0, 0)).unwrap_err();
            assert_eq!(got.code, "002140", "{name}: {got:?}");
        }
    }
}
