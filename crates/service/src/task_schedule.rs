//! What a task takes as its `SCHEDULE` (recorded on Snowflake 2026-12-31, #1511).
//! Tasks don't run here: a schedule is only checked, stored and shown.

use snowmock_catalog::parameters::is_time_zone;
use snowmock_core::{SfError, SfResult};

/// The longest and the shortest interval, in seconds.
const LONGEST: i64 = 11_520 * 60;
const SHORTEST: i64 = 10;

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

fn error(code: &str, message: String) -> SfError {
    SfError::new(code, "42601", message)
}

fn invalid() -> SfError {
    error(
        "091086",
        "Invalid schedule was specified. Please refer to the docs on what constitutes a valid \
         schedule."
            .into(),
    )
}

/// Refuses a `SCHEDULE` that Snowflake refuses: `<n> <unit>` or
/// `USING CRON <five fields> <time zone>`.
pub(crate) fn check(text: &str) -> SfResult<()> {
    if text.starts_with(char::is_whitespace) {
        return Err(invalid());
    }
    let mut words = text.split_whitespace();
    let using = words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("USING"));
    if using && words.next().is_some_and(|w| w.eq_ignore_ascii_case("CRON")) {
        return cron(words.collect());
    }
    interval(text.trim_end())
}

/// A number, one blank and a unit.
fn interval(text: &str) -> SfResult<()> {
    let (number, unit) = text.split_once(char::is_whitespace).ok_or_else(invalid)?;
    let scale = match unit.to_ascii_uppercase().as_str() {
        "S" | "SECOND" | "SECONDS" => 1,
        "M" | "MINUTE" | "MINUTES" => 60,
        "H" | "HOUR" | "HOURS" => 3600,
        _ => return Err(invalid()),
    };
    // Snowflake reads the digits of any script, which are not counted here.
    if !number.is_ascii() && number.chars().all(char::is_numeric) {
        return Ok(());
    }
    let number: i64 = number.parse().map_err(|_| invalid())?;
    if number <= 0 {
        return Err(invalid());
    }
    let seconds = number.saturating_mul(scale);
    if seconds > LONGEST {
        let message = "Cannot set schedule greater than 11,520 minutes.";
        return Err(error("091440", message.into()));
    }
    if seconds < SHORTEST {
        let message = "Cannot set schedule less than 10 seconds.";
        return Err(error("091851", message.into()));
    }
    Ok(())
}

/// The words behind `USING CRON`. The time zone, the last one, is looked at first.
fn cron(mut fields: Vec<&str>) -> SfResult<()> {
    let zone = fields.pop().ok_or_else(invalid)?;
    if !zone.eq_ignore_ascii_case("UTC") && !is_time_zone(zone) {
        return Err(error(
            "091404",
            format!(
                "Invalid schedule was specified. \"{zone}\" is not a recognized time zone. \
                 Please specify time zones accepted by the TIMEZONE parameter."
            ),
        ));
    }
    let [minute, hour, day, month, weekday] = fields[..] else {
        return Err(invalid());
    };
    values(minute, Field::Number(0, 59))?;
    values(hour, Field::Number(0, 23))?;
    let days = values(day, Field::Day)?;
    let months = values(month, Field::Month)?;
    values(weekday, Field::Weekday)?;
    // With any day of the week, a day has to be in one of the months.
    let longest = (1..=12)
        .filter(|m| months & (1 << m) != 0)
        .map(|m| match m {
            2 => 29,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        })
        .max()
        .unwrap_or(0);
    // Bit 0 is `L`, the last day of each month.
    if weekday == "*" && days & 1 == 0 && days.trailing_zeros() > longest {
        let message = "No valid time could be found under the schedule and/or interval specified";
        return Err(error("091087", message.into()));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Field {
    Number(u32, u32),
    Day,
    Month,
    Weekday,
}

/// The values of one field of a cron expression, a bit for each.
fn values(field: &str, kind: Field) -> SfResult<u64> {
    let (first, last) = match kind {
        Field::Number(first, last) => (first, last),
        Field::Day => (1, 31),
        Field::Month => (1, 12),
        Field::Weekday => (0, 6),
    };
    let value = |text: &str| -> SfResult<u32> {
        let named = |names: &[&str]| names.iter().position(|n| n.eq_ignore_ascii_case(text));
        // A month can also be written as a day of the week, which counts as its number.
        let number = match kind {
            Field::Month => named(&MONTHS).map(|at| at + 1).or_else(|| named(&DAYS)),
            Field::Weekday => named(&DAYS),
            Field::Number(..) | Field::Day => None,
        };
        let number = match number {
            Some(number) => u32::try_from(number).map_err(|_| invalid())?,
            None if text.bytes().all(|b| b.is_ascii_digit()) => {
                text.parse().map_err(|_| invalid())?
            }
            None => return Err(invalid()),
        };
        if (first..=last).contains(&number) {
            Ok(number)
        } else {
            Err(invalid())
        }
    };
    let mut set = 0_u64;
    for item in field.split(',') {
        let (base, step) = match item.split_once('/') {
            Some((base, step)) if step.bytes().all(|b| b.is_ascii_digit()) => {
                let step: u32 = step.parse().map_err(|_| invalid())?;
                if step == 0 {
                    return Err(invalid());
                }
                (base, Some(step))
            }
            Some(_) => return Err(invalid()),
            None => (item, None),
        };
        if matches!(kind, Field::Day) && base == "L" && step.is_none() {
            set |= 1;
            continue;
        }
        // `5L`, the last Friday of a month.
        if matches!(kind, Field::Weekday)
            && let Some(day) = base.strip_suffix('L')
        {
            set |= 1 << value(day)?;
            continue;
        }
        let (from, to) = if base == "*" {
            (first, last)
        } else if let Some((from, to)) = base.split_once('-') {
            (value(from)?, value(to)?)
        } else {
            let from = value(base)?;
            (from, if step.is_some() { last } else { from })
        };
        if from > to {
            return Err(invalid());
        }
        for number in (from..=to).step_by(step.unwrap_or(1) as usize) {
            set |= 1 << number;
        }
    }
    Ok(set)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Each as recorded on Snowflake, 2026-12-31.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn schedules_answer_as_recorded() {
        let taken = [
            "1 MINUTE",
            "1 minutes",
            "5 M",
            "11520 MINUTE",
            "192 HOURS",
            "1 h",
            "10 SECONDS",
            "60 s",
            "691200 SECONDS",
            "01 MINUTE",
            "+5 MINUTE",
            "1 MINUTE   ",
            "1\tMINUTE",
            "1\nMINUTE",
            "１ MINUTE",
            "using cron * * * * * utc",
            "USING CRON * * * * * Utc ",
            "USING  CRON  *  *  *  *  *  UTC",
            "USING CRON */5 0-5,7 * * 1-5 America/Los_Angeles",
        ];
        for text in taken {
            assert!(check(text).is_ok(), "{text:?}: {:?}", check(text));
        }
        let fields = [
            "* * * * MON-FRI",
            "* * * * mon",
            "* * * * 1-1",
            "*/70 * * * *",
            "1-10/3 * * * *",
            "5/10 * * * *",
            "059 * * * *",
            "0-59/100 * * * *",
            "* * 1,L * *",
            "* * L,15 * *",
            "* * * * 1L,2L",
            "* * * * 1,MONL",
            "* * * * 0L",
            "* * * * SUN-SAT",
            "* * * * MON-FRI/2",
            "* * * JAN-DEC *",
            "* * * jan,feb *",
            "* * * MON *",
            "* * * SAT *",
            "* * * JAN-MAR/2 *",
            "00 01 01 01 0",
            "* * 31 4,5 *",
            "* * 29 2 *",
            "* * L 2 *",
            "* * 31 2 1",
            "* * 31 2 */1",
            "* * 31 2 0-6",
            "* * */40 2 *",
            "* * 5/30 2 *",
        ];
        for fields in fields {
            let text = format!("USING CRON {fields} UTC");
            assert!(check(&text).is_ok(), "{text}: {:?}", check(&text));
        }
        for zone in [
            "Etc/UTC",
            "GMT",
            "EST",
            "PST8PDT",
            "US/Pacific",
            "Factory",
            "Zulu",
            "CET",
        ] {
            assert!(
                check(&format!("USING CRON * * * * * {zone}")).is_ok(),
                "{zone}"
            );
        }
        for (text, code) in [
            ("bad", "091086"),
            ("", "091086"),
            (" 1 MINUTE", "091086"),
            ("5M", "091086"),
            ("5  minute", "091086"),
            ("0 MINUTE", "091086"),
            ("-1 MINUTE", "091086"),
            ("1.5 MINUTE", "091086"),
            ("1 SEC", "091086"),
            ("1 MIN", "091086"),
            ("1 DAY", "091086"),
            ("1 MINUTE x", "091086"),
            ("99999999999999999999 MINUTE", "091086"),
            ("2147483648 MINUTE", "091440"),
            ("11521 MINUTE", "091440"),
            ("691201 SECONDS", "091440"),
            ("9 SECONDS", "091851"),
            ("1 S", "091851"),
            ("USING CRON", "091086"),
            ("USINGCRON * * * * * UTC", "091086"),
            ("USING CRON * * * * UTC", "091086"),
            ("USING CRON * * * * * * UTC", "091086"),
            ("USING CRON * * * * *", "091404"),
            ("USING CRON * * * * * UTC;", "091404"),
            ("USING CRON * * * * * UTC extra", "091404"),
            ("USING CRON */0 * * * * Nowhere", "091404"),
            ("USING CRON * * * * * gmt", "091404"),
            ("USING CRON * * * * * asia/tokyo", "091404"),
            ("USING CRON * * * * * +09:00", "091404"),
            ("USING CRON 0 0 31 2 * UTC", "091087"),
            ("USING CRON * * 30-31 2 * UTC", "091087"),
            ("USING CRON * * 30/1 2 * UTC", "091087"),
            ("USING CRON * * 31 4 * UTC", "091087"),
        ] {
            assert_eq!(check(text).unwrap_err().code, code, "{text:?}");
        }
        for fields in [
            "* * * * MONDAY",
            "* * * * 5-1",
            "5-1 * * * *",
            "*/0 * * * *",
            "1,,2 * * * *",
            "1,2, * * * *",
            "- * * * *",
            "* * L-3 * *",
            "* * LW * *",
            "* * 15W * *",
            "* * 1-L * *",
            "* * L/2 * *",
            "* * l * *",
            "* * * L *",
            "L * * * *",
            "* L * * *",
            "* * * * L",
            "* * * * 1-5L",
            "* * * * 3-3L",
            "* * * * 1l",
            "* * * * sunl",
            "* * * * */2L",
            "* * * * 0-7",
            "* * * DEC-JAN *",
            "* * * 0 *",
            "* * * JANUARY *",
            "* * * SUN *",
            "* * * sat-SUN *",
            "* * * * JAN",
            "* * * * JAN-MAR",
            "* * MON * *",
            "JAN * * * *",
            "* * 0 * *",
            "61 * * * *",
            "* 24 * * *",
            "* * 32 * *",
            "* * * 13 *",
            "* * ? * *",
            "* * * * MON#2",
            "*/5/5 * * * *",
            "** * * * *",
            "5/0 * * * *",
            "/5 * * * *",
            "*-5 * * * *",
        ] {
            let text = format!("USING CRON {fields} UTC");
            assert_eq!(check(&text).unwrap_err().code, "091086", "{text}");
        }
    }
}
