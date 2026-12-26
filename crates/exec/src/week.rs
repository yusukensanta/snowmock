//! The fields read off a date, time or timestamp: the functions `YEAR`,
//! `QUARTER`, `MONTH`, `DAY`/`DAYOFMONTH`, `DAYOFYEAR`, `HOUR`, `MINUTE`,
//! `SECOND`, `DAYOFWEEK`, `WEEK`/`WEEKOFYEAR`, `YEAROFWEEK` and their ISO
//! forms, and the reading [`crate::date_part`] shares with them. A
//! `TIMESTAMP_NTZ` is read as it is and a `TIMESTAMP_LTZ` by its wall clock in
//! the session zone. Recorded on Snowflake 2026-12-23 (#255, #293) for
//! `WEEK_START` 0 to 7 with `WEEK_OF_YEAR_POLICY` 0 and 1:
//!
//! - A week starts on the day `WEEK_START` names (1 Monday to 7 Sunday); 0,
//!   the default, starts it on Monday.
//! - `DAYOFWEEK` is 1 on the week's first day and up to 7. With `WEEK_START`
//!   0 it is instead 0 for Sunday to 6 for Saturday.
//! - With `WEEK_OF_YEAR_POLICY` 0 a week belongs to the year of its fourth
//!   day, as ISO 8601 does, and `WEEK` counts from that year's first such
//!   week. With 1 a week is cut at New Year: `YEAROFWEEK` is the date's own
//!   year and week 1 is the one holding January 1, so `WEEK` reaches 54.
//! - The `ISO` forms are those with Monday weeks and policy 0, whatever the
//!   session says.
//! - The results are `NUMBER(2,0)`, and `NUMBER(4,0)` for a year and the day
//!   of the year. An untyped `NULL` gives a `NULL` `VARCHAR`. A field the
//!   value doesn't have (the hour of a `DATE`, the year of a `TIME`) fails
//!   with `001008` and any other type with `002016`, both compile errors.
//! - Snowflake has no `DAYOFWEEK_ISO` or `WEEK_ISO` function: those are part
//!   names of `DATE_PART` only.

use crate::typing::TypeOf as _;
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array};
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{
    DataType, Date32Type, Field, FieldRef, Int16Type, Time64NanosecondType, TimeUnit,
    TimestampNanosecondType,
};
use datafusion::common::{DFSchema, ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::SfError;

use crate::StatementTime;
use crate::date_trunc::{Part, civil_from_days, cut_day, days_from_civil, local};
use crate::timestamp_tz::is_timestamp_tz;

const DAY: i128 = 86_400_000_000_000;
const SECOND: i128 = 1_000_000_000;

/// A field of a date, time or timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Measure {
    Year,
    Quarter,
    Month,
    Day,
    DayOfYear,
    DayOfWeek,
    Week,
    YearOfWeek,
    Hour,
    Minute,
    Second,
    /// The fraction of the second, in nanoseconds.
    Nanosecond,
    EpochSecond,
    EpochMillisecond,
    EpochMicrosecond,
    EpochNanosecond,
    TimezoneHour,
    TimezoneMinute,
}

impl Measure {
    /// The digits of the `NUMBER(p,0)` that holds it.
    pub(crate) fn precision(self) -> u8 {
        match self {
            Self::Year | Self::YearOfWeek | Self::DayOfYear => 4,
            Self::Nanosecond | Self::TimezoneHour | Self::TimezoneMinute => 9,
            Self::EpochSecond => 18,
            Self::EpochMillisecond | Self::EpochMicrosecond | Self::EpochNanosecond => 38,
            _ => 2,
        }
    }

    /// Whether a value of type `ty` has this field.
    pub(crate) fn is_of(self, ty: &DataType) -> bool {
        let clock = matches!(
            self,
            Self::Hour | Self::Minute | Self::Second | Self::Nanosecond
        );
        match ty {
            DataType::Date32 => {
                self == Self::EpochSecond
                    || !(clock
                        || matches!(
                            self,
                            Self::EpochMillisecond
                                | Self::EpochMicrosecond
                                | Self::EpochNanosecond
                                | Self::TimezoneHour
                                | Self::TimezoneMinute
                        ))
            }
            DataType::Time64(TimeUnit::Nanosecond) => clock,
            DataType::Timestamp(..) => true,
            ty => is_timestamp_tz(ty),
        }
    }
}

/// Each function's name, what it reads and whether it is an ISO form.
pub(crate) const FUNCTIONS: [(&str, Measure, bool); 16] = [
    ("year", Measure::Year, false),
    ("quarter", Measure::Quarter, false),
    ("month", Measure::Month, false),
    ("day", Measure::Day, false),
    ("dayofmonth", Measure::Day, false),
    ("dayofyear", Measure::DayOfYear, false),
    ("hour", Measure::Hour, false),
    ("minute", Measure::Minute, false),
    ("second", Measure::Second, false),
    ("dayofweek", Measure::DayOfWeek, false),
    ("week", Measure::Week, false),
    ("weekofyear", Measure::Week, false),
    ("yearofweek", Measure::YearOfWeek, false),
    ("dayofweekiso", Measure::DayOfWeek, true),
    ("weekiso", Measure::Week, true),
    ("yearofweekiso", Measure::YearOfWeek, true),
];

/// The session's `WEEK_START` and `WEEK_OF_YEAR_POLICY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Calendar {
    pub(crate) week_start: u8,
    pub(crate) policy: u8,
}

/// What the ISO forms use whatever the session says.
pub(crate) const ISO: Calendar = Calendar {
    week_start: 1,
    policy: 0,
};

impl Calendar {
    /// `measure`, one of the week fields, of a day since the epoch.
    fn of_week(self, days: i64, measure: Measure) -> i64 {
        // 0 is Monday: 1970-01-01 was a Thursday.
        let weekday = (days + 3).rem_euclid(7);
        let first = cut_day(days, Part::Week, self.week_start);
        if measure == Measure::DayOfWeek {
            return if self.week_start == 0 {
                (weekday + 1) % 7
            } else {
                days - first + 1
            };
        }
        // The day whose year the week belongs to.
        let anchor = if self.policy == 0 { first + 3 } else { days };
        let (year, _, _) = civil_from_days(anchor);
        if measure == Measure::YearOfWeek {
            return year;
        }
        let new_year = days_from_civil(year, 1, 1);
        if self.policy == 0 {
            (anchor - new_year) / 7 + 1
        } else {
            (days - cut_day(new_year, Part::Week, self.week_start)) / 7 + 1
        }
    }

    /// `measure` of a value whose wall clock is `wall` and whose instant is
    /// `instant`, both in nanoseconds since the epoch.
    fn read(self, measure: Measure, wall: i128, instant: i128) -> Option<i128> {
        let of_day = wall.rem_euclid(DAY);
        let offset = (wall - instant) / SECOND;
        Some(match measure {
            Measure::Hour => of_day / (3_600 * SECOND),
            Measure::Minute => of_day / (60 * SECOND) % 60,
            Measure::Second => of_day / SECOND % 60,
            Measure::Nanosecond => of_day % SECOND,
            // The epoch counts from the instant, rounding toward the past.
            Measure::EpochSecond => instant.div_euclid(SECOND),
            Measure::EpochMillisecond => instant.div_euclid(1_000_000),
            Measure::EpochMicrosecond => instant.div_euclid(1_000),
            Measure::EpochNanosecond => instant,
            // Both carry the offset's sign.
            Measure::TimezoneHour => offset / 3_600,
            Measure::TimezoneMinute => offset % 3_600 / 60,
            _ => {
                let days = i64::try_from(wall.div_euclid(DAY)).ok()?;
                let (year, month, day) = civil_from_days(days);
                i128::from(match measure {
                    Measure::Year => year,
                    Measure::Quarter => (month - 1) / 3 + 1,
                    Measure::Month => month,
                    Measure::Day => day,
                    Measure::DayOfYear => days - days_from_civil(year, 1, 1) + 1,
                    _ => self.of_week(days, measure),
                })
            }
        })
    }

    /// `measure` of each value of `array`, a `DATE`, `TIME` or timestamp that
    /// has it ([`Measure::is_of`]).
    pub(crate) fn read_array(
        self,
        measure: Measure,
        array: &dyn Array,
        time_zone: &str,
    ) -> Result<ArrayRef> {
        let read = |wall: i128, instant: i128| {
            self.read(measure, wall, instant)
                .ok_or_else(|| DataFusionError::Internal(format!("{measure:?} of {wall}")))
        };
        // The engine has timestamps in other units, which may not fit.
        if let DataType::Timestamp(unit, zone) = array.data_type()
            && *unit != TimeUnit::Nanosecond
        {
            let nanos = DataType::Timestamp(TimeUnit::Nanosecond, zone.clone());
            let strict = CastOptions {
                safe: false,
                ..CastOptions::default()
            };
            let cast = cast_with_options(array, &nanos, &strict).map_err(|_| {
                sf(SfError::not_supported(
                    "a timestamp this far from the epoch",
                ))
            })?;
            return self.read_array(measure, cast.as_ref(), time_zone);
        }
        let out: Decimal128Array = match array.data_type() {
            DataType::Date32 => array.as_primitive::<Date32Type>().try_unary(|v| {
                let at = i128::from(v) * DAY;
                read(at, at)
            })?,
            DataType::Time64(TimeUnit::Nanosecond) => array
                .as_primitive::<Time64NanosecondType>()
                .try_unary(|v| read(i128::from(v), i128::from(v)))?,
            DataType::Timestamp(TimeUnit::Nanosecond, zone) => {
                let tz: Option<Tz> = zone
                    .as_ref()
                    .map(|_| {
                        time_zone
                            .parse()
                            .map_err(|e| DataFusionError::Internal(format!("{e}")))
                    })
                    .transpose()?;
                array
                    .as_primitive::<TimestampNanosecondType>()
                    .try_unary(|v| {
                        let wall = local(v, tz.as_ref()).ok_or_else(|| {
                            DataFusionError::Internal(format!("no local time for {v}"))
                        })?;
                        read(wall, i128::from(v))
                    })?
            }
            ty if is_timestamp_tz(ty) => {
                let parts = array.as_struct();
                let instants = parts.column(0).as_primitive::<TimestampNanosecondType>();
                let offsets = parts.column(1).as_primitive::<Int16Type>();
                (0..array.len())
                    .map(|i| {
                        (array.is_valid(i) && instants.is_valid(i))
                            .then(|| {
                                let instant = i128::from(instants.value(i));
                                let offset = i128::from(offsets.value(i)) * 60 * SECOND;
                                read(instant + offset, instant)
                            })
                            .transpose()
                    })
                    .collect::<Result<_>>()?
            }
            other => return internal_err!("{measure:?} of a {other}"),
        };
        Ok(Arc::new(
            out.with_precision_and_scale(measure.precision(), 0)?,
        ))
    }
}

/// `function` asked for a field its argument doesn't have.
pub(crate) fn part_error(function: &str, part: &str) -> DataFusionError {
    sf(SfError::new(
        "001008",
        "22023",
        format!(
            "SQL compilation error: invalid value [{part}] for parameter '{function} date/time part'"
        ),
    ))
}

/// An [`SfError`] as the engine carries it to the client.
pub(crate) fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

/// A call of `function` with other than `expected` arguments.
pub(crate) fn arity_error(function: &str, expected: usize, got: usize) -> DataFusionError {
    let (code, message) = if got < expected {
        (
            "000938",
            format!(
                "not enough arguments for function [{function}], expected {expected}, got {got}"
            ),
        )
    } else {
        (
            "000939",
            format!("too many arguments for function [{function}] expected {expected}, got {got}"),
        )
    };
    sf(SfError::new(
        code,
        "22023",
        format!("SQL compilation error: error line 0 at position 0\n{message}"),
    ))
}

/// An argument of a type `function` doesn't take. A timestamp, which
/// Snowflake's date and time functions take, is a feature snowmock lacks.
pub(crate) fn type_error(function: &str, value: &Expr, schema: &DFSchema) -> DataFusionError {
    match crate::iff::type_name(value, schema) {
        Err(e) => e,
        Ok(ty) if ty.starts_with("TIMESTAMP") => {
            sf(SfError::not_supported(format!("{function} over {ty}")))
        }
        Ok(ty) => sf(SfError::new(
            "002016",
            "22000",
            format!(
                "SQL compilation error: Function {function} does not support {ty} argument type"
            ),
        )),
    }
}

/// Checks the arguments of these functions when the call is planned.
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        let Some(&(_, measure, _)) = FUNCTIONS.iter().find(|f| f.0 == expr.func.name()) else {
            return Ok(PlannerResult::Original(expr));
        };
        let function = expr.func.name().to_ascii_uppercase();
        let [value] = expr.args.as_slice() else {
            return Err(arity_error(&function, 1, expr.args.len()));
        };
        match value.type_of(schema)? {
            DataType::Null => Ok(PlannerResult::Original(expr)),
            ty if measure.is_of(&ty) => Ok(PlannerResult::Original(expr)),
            DataType::Date32 | DataType::Time64(_) => Err(part_error(&function, &function)),
            // `EXTRACT` is what Snowflake's message names.
            _ => Err(type_error("EXTRACT", value, schema)),
        }
    }
}

/// The functions to register in an engine session whose zone is `time_zone`
/// and whose week parameters are `week_start` and `policy`.
pub(crate) fn functions(time: &StatementTime) -> Vec<ScalarUDF> {
    FUNCTIONS
        .into_iter()
        .map(|(name, measure, iso)| {
            ScalarUDF::from(FieldFunction {
                name,
                measure,
                calendar: if iso {
                    ISO
                } else {
                    Calendar {
                        week_start: time.week_start,
                        policy: time.week_of_year_policy,
                    }
                },
                signature: Signature::one_of(
                    vec![TypeSignature::Nullary, TypeSignature::VariadicAny],
                    Volatility::Immutable,
                ),
                time_zone: time.time_zone.clone(),
            })
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct FieldFunction {
    name: &'static str,
    measure: Measure,
    calendar: Calendar,
    signature: Signature,
    time_zone: String,
}

impl ScalarUDFImpl for FieldFunction {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let [input] = args.arg_fields else {
            return internal_err!("{} takes one argument", self.name);
        };
        let (ty, nullable) = match input.data_type() {
            DataType::Null => (DataType::Utf8, true),
            _ => (
                DataType::Decimal128(self.measure.precision(), 0),
                input.is_nullable(),
            ),
        };
        Ok(Arc::new(Field::new(self.name, ty, nullable)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("{} takes one argument", self.name);
        };
        if value.data_type() == DataType::Null {
            return Ok(ColumnarValue::Scalar(ScalarValue::Utf8(None)));
        }
        let array = value.to_array(args.number_rows)?;
        let out = self
            .calendar
            .read_array(self.measure, array.as_ref(), &self.time_zone)?;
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

    fn time(week_start: u8, week_of_year_policy: u8) -> crate::StatementTime {
        crate::StatementTime {
            start: snowmock_core::Timestamp::from_micros(1_709_296_496_789_012),
            time_zone: "America/Los_Angeles".into(),
            week_start,
            week_of_year_policy,
            formats: crate::SessionFormats::default(),
        }
    }

    fn engine() -> crate::Engine {
        crate::Engine::new(snowmock_storage::PartitionStore::in_memory())
    }

    /// The first row of `sql` as text, and the column types.
    fn row(sql: &str, t: crate::StatementTime) -> (Vec<String>, Vec<(SfType, bool)>) {
        let engine = engine();
        let res = engine.query(sql, vec![], t.clone()).unwrap();
        assert_eq!(
            engine.describe(sql, vec![], t).unwrap(),
            res.columns,
            "{sql}"
        );
        let row = res.rows[0].iter().map(|v| match v {
            Value::Null => "NULL".to_string(),
            Value::Text(s) => s.clone(),
            Value::Number { unscaled, .. } => unscaled.to_string(),
            other => format!("{other:?}"),
        });
        (
            row.collect(),
            res.columns.iter().map(|c| (c.ty, c.nullable)).collect(),
        )
    }

    fn error(sql: &str) -> (String, String, String) {
        let e = engine().query(sql, vec![], time(0, 0)).unwrap_err();
        (e.code, e.sqlstate, e.message)
    }

    const DATES: [&str; 4] = ["2021-01-01", "2023-12-31", "2024-12-31", "2026-01-01"];

    #[test]
    #[allow(clippy::too_many_lines)]
    fn the_session_parameters_number_days_and_weeks() {
        // Recorded on Snowflake (#255). Per date: DAYOFWEEK / WEEK /
        // YEAROFWEEK / the month and day DATE_TRUNC to the week gives.
        for (week_start, policy, want) in [
            (
                0,
                0,
                "5/53/2020/12-28 0/52/2023/12-25 2/1/2025/12-30 4/1/2026/12-29",
            ),
            (
                0,
                1,
                "5/1/2021/12-28 0/53/2023/12-25 2/53/2024/12-30 4/1/2026/12-29",
            ),
            (
                1,
                0,
                "5/53/2020/12-28 7/52/2023/12-25 2/1/2025/12-30 4/1/2026/12-29",
            ),
            (
                1,
                1,
                "5/1/2021/12-28 7/53/2023/12-25 2/53/2024/12-30 4/1/2026/12-29",
            ),
            (
                2,
                0,
                "4/1/2021/12-29 6/52/2023/12-26 1/1/2025/12-31 3/1/2026/12-30",
            ),
            (
                2,
                1,
                "4/1/2021/12-29 6/53/2023/12-26 1/54/2024/12-31 3/1/2026/12-30",
            ),
            (
                3,
                0,
                "3/1/2021/12-30 5/52/2023/12-27 7/52/2024/12-25 2/1/2026/12-31",
            ),
            (
                3,
                1,
                "3/1/2021/12-30 5/53/2023/12-27 7/53/2024/12-25 2/1/2026/12-31",
            ),
            (
                4,
                0,
                "2/1/2021/12-31 4/53/2023/12-28 6/52/2024/12-26 1/1/2026/01-01",
            ),
            (
                4,
                1,
                "2/1/2021/12-31 4/53/2023/12-28 6/53/2024/12-26 1/1/2026/01-01",
            ),
            (
                5,
                0,
                "1/1/2021/01-01 3/1/2024/12-29 5/53/2024/12-27 7/52/2025/12-26",
            ),
            (
                5,
                1,
                "1/1/2021/01-01 3/53/2023/12-29 5/53/2024/12-27 7/1/2026/12-26",
            ),
            (
                6,
                0,
                "7/52/2020/12-26 2/1/2024/12-30 4/53/2024/12-28 6/52/2025/12-27",
            ),
            (
                6,
                1,
                "7/1/2021/12-26 2/53/2023/12-30 4/53/2024/12-28 6/1/2026/12-27",
            ),
            (
                7,
                0,
                "6/53/2020/12-27 1/1/2024/12-31 3/1/2025/12-29 5/53/2025/12-28",
            ),
            (
                7,
                1,
                "6/1/2021/12-27 1/53/2023/12-31 3/53/2024/12-29 5/1/2026/12-28",
            ),
        ] {
            let got: Vec<String> = DATES
                .iter()
                .map(|d| {
                    let d = format!("CAST('{d}' AS DATE)");
                    let sql = format!(
                        "SELECT dayofweek({d}), week({d}), yearofweek({d}), \
                         date_trunc('week', {d})::VARCHAR AS \"T\", weekofyear({d}) AS b, trunc({d}, 'week')::VARCHAR AS \"U\""
                    );
                    let (r, _) = row(&sql, time(week_start, policy));
                    assert_eq!(r[4], r[1], "WEEKOFYEAR is WEEK");
                    assert_eq!(r[5], r[3], "TRUNC is DATE_TRUNC");
                    format!("{}/{}/{}/{}", r[0], r[1], r[2], &r[3][5..])
                })
                .collect();
            assert_eq!(
                got.join(" "),
                want,
                "WEEK_START {week_start}, WEEK_OF_YEAR_POLICY {policy}"
            );
        }
    }

    #[test]
    fn iso_forms_ignore_both_parameters() {
        for (week_start, policy) in [(0, 0), (7, 1), (3, 1)] {
            let got: Vec<String> = DATES
                .iter()
                .map(|d| {
                    let d = format!("CAST('{d}' AS DATE)");
                    let sql = format!("SELECT dayofweekiso({d}), weekiso({d}), yearofweekiso({d})");
                    row(&sql, time(week_start, policy)).0.join("/")
                })
                .collect();
            assert_eq!(got.join(" "), "5/53/2020 7/52/2023 2/1/2025 4/1/2026");
        }
    }

    #[test]
    fn result_types_follow_the_argument() {
        let ntz = "CAST('2024-01-01 23:00:00' AS TIMESTAMP)";
        // 05:00 UTC on New Year's Day is still 2023 in Los Angeles.
        let ltz = "snowmock_timestamp_scale(CAST('2024-01-01 05:00:00' AS TIMESTAMP), 9, true)";
        let small = SfType::Number {
            precision: 2,
            scale: 0,
        };
        let year = SfType::Number {
            precision: 4,
            scale: 0,
        };
        let sql = format!(
            "SELECT dayofweek({ntz}), yearofweek({ntz}), dayofweek({ltz}), yearofweek({ltz}), week({ltz})"
        );
        let (values, types) = row(&sql, time(0, 0));
        assert_eq!(values, ["1", "2024", "0", "2023", "52"]);
        assert_eq!(
            types,
            [
                (small, false),
                (year, false),
                (small, false),
                (year, false),
                (small, false)
            ]
        );
        let (values, types) = row(
            r#"SELECT week("D"), date_trunc('week', "D")::VARCHAR FROM (VALUES (CAST('2024-05-17' AS DATE)), (NULL)) AS t("D")"#,
            time(0, 0),
        );
        assert_eq!(values, ["20", "2024-05-13"]);
        assert!(types.iter().all(|t| t.1), "{types:?}");
        assert_eq!(
            row(r#"SELECT dayofweek(NULL) AS "A", date_trunc('week', NULL) AS "B", date_trunc(NULL, CAST('2024-05-17' AS DATE)) AS "C""#, time(0, 0)).0,
            ["NULL", "NULL", "NULL"]
        );
    }

    #[test]
    fn date_trunc_takes_trunc_parts_in_any_spelling() {
        let d = "CAST('2024-05-17' AS DATE)";
        for part in [r#""MM""#, r#""MONTH""#, r#""mon""#, "'Month'", "'mons'"] {
            let got = row(
                &format!("SELECT date_trunc({part}, {d})::VARCHAR"),
                time(0, 0),
            );
            assert_eq!(got.0, ["2024-05-01"], "{part}");
        }
        let ts = "CAST('2024-05-17 13:14:15.123456789' AS TIMESTAMP)";
        let (values, types) = row(
            &format!(
                "SELECT date_trunc('hour', {ts})::VARCHAR, date_trunc(\"WEEK\", {ts}), \
                 date_trunc('hour', {d}), date_trunc('second', CAST('13:14:15.5' AS TIME))"
            ),
            time(0, 0),
        );
        assert_eq!(values[0], "2024-05-17 13:00:00.000");
        assert_eq!(
            types,
            [
                (types[0].0, false),
                (SfType::TimestampNtz { scale: 9 }, false),
                (SfType::Date, false),
                (SfType::Time { scale: 9 }, false),
            ]
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn bad_calls_fail_as_on_snowflake() {
        let d = "CAST('2024-05-17' AS DATE)";
        let t = "CAST('13:14:15' AS TIME)";
        for (expr, code, state, message) in [
            (
                "dayofweek()".to_string(),
                "000938",
                "22023",
                "not enough arguments for function [DAYOFWEEK], expected 1, got 0",
            ),
            (
                format!("week({d}, 1)"),
                "000939",
                "22023",
                "too many arguments for function [WEEK] expected 1, got 2",
            ),
            (
                "weekofyear('2024-01-01')".to_string(),
                "002016",
                "22000",
                "Function EXTRACT does not support VARCHAR(10) argument type",
            ),
            (
                "yearofweek(5)".to_string(),
                "002016",
                "22000",
                "Function EXTRACT does not support NUMBER(1,0) argument type",
            ),
            (
                "dayofweekiso(TRUE)".to_string(),
                "002016",
                "22000",
                "Function EXTRACT does not support BOOLEAN argument type",
            ),
            (
                format!("weekiso({t})"),
                "001008",
                "22023",
                "invalid value [WEEKISO] for parameter 'WEEKISO date/time part'",
            ),
            (
                "date_trunc('week')".to_string(),
                "000938",
                "22023",
                "not enough arguments for function [DATE_TRUNC], expected 2, got 1",
            ),
            (
                format!("date_trunc('week', {d}, 1)"),
                "000939",
                "22023",
                "too many arguments for function [DATE_TRUNC] expected 2, got 3",
            ),
            (
                format!("date_trunc('bogus', {d})"),
                "002151",
                "22023",
                "['bogus'] is not a valid date/time component for function DATE_TRUNC.",
            ),
            (
                format!("date_trunc(\"BOGUS\", {d})"),
                "002151",
                "22023",
                "['BOGUS'] is not a valid date/time component for function DATE_TRUNC.",
            ),
            (
                "date_trunc('bogus', 'abc')".to_string(),
                "002151",
                "22023",
                "['bogus']",
            ),
            (
                format!("date_trunc({d}, 'week')"),
                "002150",
                "42601",
                "for function DATE_TRUNC needs to be an identifier or a string literal.",
            ),
            (
                format!("date_trunc(1, {d})"),
                "002150",
                "42601",
                "for function DATE_TRUNC",
            ),
            (
                "date_trunc('week', '2024-05-17')".to_string(),
                "002016",
                "22000",
                "Function DATE_TRUNC does not support VARCHAR(10) argument type",
            ),
            (
                format!("date_trunc('day', {t})"),
                "002152",
                "22023",
                "[DAY] is not a valid date/time component for function DATE_TRUNC and type TIME.",
            ),
        ] {
            // A compile error, so no row is needed to raise it.
            let got = error(&format!("SELECT {expr} WHERE FALSE"));
            assert_eq!(
                (got.0.as_str(), got.1.as_str()),
                (code, state),
                "{expr}: {got:?}"
            );
            assert!(got.2.contains(message), "{expr}: {got:?}");
        }
    }

    #[test]
    fn the_first_instants_of_the_range_have_a_week() {
        // In Los Angeles the wall clock of this instant is before the range.
        let ltz = "snowmock_timestamp_scale(CAST('1677-09-21 00:12:44' AS TIMESTAMP), 9, true)";
        let ntz = "CAST('1677-09-21 00:12:44' AS TIMESTAMP)";
        let sql = format!("SELECT week({ltz}), dayofweek({ltz}), yearofweek({ltz}), week({ntz})");
        assert_eq!(row(&sql, time(0, 0)).0, ["38", "1", "1677", "38"]);
    }

    #[test]
    fn a_timestamp_tz_is_cut_by_its_own_offset() {
        // The call is made again as text in tests/recorded_dates/date_part.txt.
        let tz = "snowmock_timestamp_tz('1969-12-31 23:59:59.5 +09:00', 9, false)";
        let sql = format!("SELECT dayofweekiso({tz}), week(date_trunc('week', {tz}))");
        assert_eq!(row(&sql, time(0, 0)).0, ["3", "1"]);
    }

    #[test]
    fn names_snowflake_has_no_function_for_are_unknown() {
        for name in ["dayofweek_iso", "week_iso", "datetrunc"] {
            let got = error(&format!("SELECT {name}(CAST('2024-05-17' AS DATE))"));
            assert_eq!(got.0, "002139", "{name}: {got:?}");
        }
    }
}
