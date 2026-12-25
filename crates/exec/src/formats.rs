//! Snowflake's date and time format strings, read and applied to text.
//!
//! [`Format::new`] takes a format string apart and [`Format::parse`] reads a
//! text with it. All of it was recorded on Snowflake 10.44 on 2026-12-25 (#355,
//! #428):
//!
//! - Elements match in any case and the longest one wins, so `MMM` is `MM` and
//!   the letter `M`. What is no element stands for itself, as does a text in
//!   double quotes.
//! - A number of up to two digits may have fewer, and spaces before it. A year
//!   has up to four digits and no space before it.
//! - A space in the format stands for any number of spaces, also none. Spaces at
//!   the end of the text are skipped.
//! - What the format doesn't name is taken from 1970-01-01 00:00:00, and an
//!   element that comes twice counts the second time.

use crate::date_trunc::{civil_from_days, days_from_civil};

/// An element of a format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Element {
    /// `YYYY` and `UUUU`.
    Year,
    /// `YY` and `Y`: two digits, from 1970 to 2069.
    ShortYear,
    /// `MM`.
    Month,
    /// `MON` and `MMMM`, which read the same names. True for the full one.
    MonthName(bool),
    /// `DD` and `D`.
    Day,
    /// `DY`. The name must be a day's, not that of the date.
    Weekday,
    /// `HH24`, `HH` and `H`.
    Hour,
    /// `HH12`.
    HalfDayHour,
    /// `AM` and `PM`, which mean the same.
    HalfDay,
    /// `MI`.
    Minute,
    /// `SS` and `S`.
    Second,
    /// `FF` and `FF0` to `FF9`, which read any number of digits.
    Fraction,
    /// `TZH`: hours, maybe with a sign, or `Z`.
    OffsetHour,
    /// `TZM`, also after a `:` that belongs to it.
    OffsetMinute { colon: bool },
    /// Spaces.
    Space,
    /// Any other character.
    Char(char),
}

/// Element names, a longer one before any that it starts with.
const NAMES: [(&str, Element); 28] = [
    ("YYYY", Element::Year),
    ("UUUU", Element::Year),
    ("YY", Element::ShortYear),
    ("Y", Element::ShortYear),
    ("MMMM", Element::MonthName(true)),
    ("MON", Element::MonthName(false)),
    ("MM", Element::Month),
    ("MI", Element::Minute),
    ("DD", Element::Day),
    ("DY", Element::Weekday),
    ("D", Element::Day),
    ("HH24", Element::Hour),
    ("HH12", Element::HalfDayHour),
    ("HH", Element::Hour),
    ("H", Element::Hour),
    ("AM", Element::HalfDay),
    ("PM", Element::HalfDay),
    ("SS", Element::Second),
    ("S", Element::Second),
    ("TZH", Element::OffsetHour),
    ("FF0", Element::Fraction),
    ("FF1", Element::Fraction),
    ("FF2", Element::Fraction),
    ("FF3", Element::Fraction),
    ("FF6", Element::Fraction),
    ("FF9", Element::Fraction),
    ("FF", Element::Fraction),
    (" ", Element::Space),
];

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// The date and time that a text names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Moment {
    /// Days since 1970.
    pub days: i64,
    /// Nanoseconds since midnight.
    pub nanos: i64,
    /// Minutes east of UTC, if the text names an offset.
    pub offset: Option<i32>,
    /// Whether the offset has neither a sign nor is it `Z`.
    pub bare: bool,
}

/// A format string, taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Format(Vec<Element>);

impl Format {
    pub(crate) fn new(format: &str) -> Self {
        let mut elements = Vec::new();
        let mut rest = format;
        let mut quoted = false;
        while let Some(c) = rest.chars().next() {
            let after = &rest[c.len_utf8()..];
            if c == '"' {
                quoted = !quoted;
                rest = after;
                continue;
            }
            if quoted {
                elements.push(Element::Char(c));
                rest = after;
                continue;
            }
            if elements.last() == Some(&Element::OffsetHour) {
                let names = [("TZM", false), (":TZM", true)];
                let found = names.iter().find(|(name, _)| starts_with(rest, name));
                if let Some((name, colon)) = found {
                    elements.push(Element::OffsetMinute { colon: *colon });
                    rest = &rest[name.len()..];
                    continue;
                }
            }
            if let Some((name, element)) = NAMES.iter().find(|(name, _)| starts_with(rest, name)) {
                elements.push(element.clone());
                rest = &rest[name.len()..];
            } else {
                elements.push(Element::Char(c));
                rest = after;
            }
        }
        Self(elements)
    }

    /// What `text` names, `None` if it doesn't have this format.
    pub(crate) fn parse(&self, text: &str) -> Option<Moment> {
        let mut cursor = Cursor {
            text: text.trim_end(),
            before: None,
        };
        let mut found = Found::default();
        let mut elements = self.0.iter().peekable();
        while let Some(element) = elements.next() {
            // A fraction may be missing with its point.
            if *element == Element::Char('.')
                && elements.peek() == Some(&&Element::Fraction)
                && !cursor.text.starts_with('.')
            {
                elements.next();
                continue;
            }
            found.read(element, &mut cursor)?;
        }
        if !cursor.text.is_empty() {
            return None;
        }
        found.moment()
    }
}

/// Whether `text` starts with `name` in any case.
fn starts_with(text: &str, name: &str) -> bool {
    text.get(..name.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(name))
}

struct Cursor<'a> {
    text: &'a str,
    /// The last character read.
    before: Option<char>,
}

impl Cursor<'_> {
    fn skip(&mut self, bytes: usize) {
        self.before = self.text[..bytes].chars().next_back().or(self.before);
        self.text = &self.text[bytes..];
    }

    fn char(&mut self, c: char) -> Option<()> {
        self.text.starts_with(c).then(|| self.skip(c.len_utf8()))
    }

    /// Spaces, if any. Two numbers need one between them.
    fn spaces(&mut self) -> Option<()> {
        let spaces = self.text.len() - self.text.trim_start().len();
        let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
        if spaces == 0 && digit(self.before) && digit(self.text.chars().next()) {
            return None;
        }
        self.skip(spaces);
        Some(())
    }

    /// A number of one to `most` digits.
    fn digits(&mut self, most: usize) -> Option<i64> {
        let digits = self.text.bytes().take(most);
        let length = digits.take_while(u8::is_ascii_digit).count();
        let number = self.text[..length].parse().ok()?;
        self.skip(length);
        Some(number)
    }

    /// A number of one or two digits, maybe after spaces, within `range`.
    fn two(&mut self, range: std::ops::RangeInclusive<i64>) -> Option<i64> {
        self.skip(self.text.len() - self.text.trim_start().len());
        self.digits(2).filter(|n| range.contains(n))
    }

    /// The position of the name that comes next, in full or its first three
    /// letters.
    fn name(&mut self, names: &[&str]) -> Option<i64> {
        let found = |length: fn(&str) -> usize| {
            let at = names
                .iter()
                .position(|name| starts_with(self.text, &name[..length(name)]))?;
            Some((at, length(names[at])))
        };
        let (at, length) = found(str::len).or_else(|| found(|_| 3))?;
        self.skip(length);
        i64::try_from(at).ok()
    }
}

/// What the elements read so far have given.
#[derive(Default)]
struct Found {
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    hour: Option<i64>,
    /// Whether the hour was read as one of twelve.
    twelve: bool,
    afternoon: Option<bool>,
    minute: i64,
    second: i64,
    fraction: i64,
    /// Whether the offset is west, its hours and its minutes.
    offset: Option<(bool, i64, i64)>,
    zulu: bool,
    /// Whether the offset has no sign.
    bare: bool,
}

impl Found {
    fn read(&mut self, element: &Element, cursor: &mut Cursor<'_>) -> Option<()> {
        match element {
            Element::Year => self.year = Some(cursor.digits(4)?),
            Element::ShortYear => {
                let year = cursor.digits(2)?;
                self.year = Some(year + if year < 70 { 2000 } else { 1900 });
            }
            Element::Month => self.month = Some(cursor.two(1..=12)?),
            Element::MonthName(_) => self.month = Some(cursor.name(&MONTHS)? + 1),
            Element::Day => self.day = Some(cursor.two(1..=31)?),
            Element::Weekday => {
                cursor.name(&DAYS)?;
            }
            Element::Hour => {
                self.hour = Some(cursor.two(0..=23)?);
                self.twelve = false;
            }
            Element::HalfDayHour => {
                self.hour = Some(cursor.two(1..=12)?);
                self.twelve = true;
            }
            Element::HalfDay => {
                self.afternoon = Some(starts_with(cursor.text, "PM"));
                if !starts_with(cursor.text, "AM") && self.afternoon != Some(true) {
                    return None;
                }
                cursor.skip(2);
            }
            Element::Minute => self.minute = cursor.two(0..=59)?,
            Element::Second => self.second = cursor.two(0..=59)?,
            Element::Fraction => {
                let digits = cursor.text.bytes().take_while(u8::is_ascii_digit).count();
                self.fraction = 0;
                for at in 0..9 {
                    let digit = cursor.text.as_bytes()[..digits].get(at);
                    self.fraction = self.fraction * 10 + digit.map_or(0, |d| i64::from(d - b'0'));
                }
                cursor.skip(digits);
            }
            Element::OffsetHour => {
                self.zulu = cursor.char('Z').is_some();
                let west = !self.zulu && cursor.char('-').is_some();
                let east = !self.zulu && !west && cursor.char('+').is_some();
                self.bare = !self.zulu && !west && !east;
                let hours = if self.zulu { 0 } else { cursor.digits(2)? };
                self.offset = Some((west, hours, 0));
            }
            Element::OffsetMinute { colon } if !self.zulu => {
                if *colon {
                    cursor.char(':')?;
                }
                let minutes = cursor.digits(2)?;
                self.offset.as_mut()?.2 = minutes;
            }
            Element::OffsetMinute { .. } => {}
            Element::Space => cursor.spaces()?,
            Element::Char(c) => cursor.char(*c)?,
        }
        Some(())
    }

    fn moment(&self) -> Option<Moment> {
        let (month, day) = (self.month.unwrap_or(1), self.day.unwrap_or(1));
        let days = days_from_civil(self.year.unwrap_or(1970), month, day);
        // There is no February 30.
        let (_, back, same) = civil_from_days(days);
        if (back, same) != (month, day) {
            return None;
        }
        let hour = match (self.hour, self.afternoon) {
            (None, afternoon) => i64::from(afternoon == Some(true)) * 12,
            (Some(hour), None) if self.twelve => hour % 12,
            (Some(hour), None) => hour,
            (Some(1..=12), Some(afternoon)) => {
                self.hour.unwrap_or(0) % 12 + i64::from(afternoon) * 12
            }
            _ => return None,
        };
        let seconds = (hour * 60 + self.minute) * 60 + self.second;
        let offset = self.offset.map(|(west, hours, minutes)| {
            let minutes = i32::try_from(hours * 60 + minutes).unwrap_or(0);
            if west { -minutes } else { minutes }
        });
        Some(Moment {
            days,
            nanos: seconds * 1_000_000_000 + self.fraction,
            offset,
            bare: self.bare,
        })
    }
}
